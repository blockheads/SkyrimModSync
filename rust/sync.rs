//! Sync: the store gets every pack file the game lacks. Archives come from Nexus (a Premium key) or
//! their URL, several at a time and unpacked while others download, keeping only the files needed;
//! anything else, or any archive that fails, comes from the host.
use crate::{
    archive,
    deploy::{self, Game},
    files,
    net::Net,
    pack::{Archive, Entry, From, Origin, Pack},
    peer::{self, Published},
    store::Store,
    Error, Result,
};
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    net::SocketAddr,
    path::{Path, PathBuf},
};

/// Archives the host unpacks at once for its own pack.
const OWN_ARCHIVES: usize = 6;

/// What a player pastes, as a source: a bare gist id or gist link becomes `gist:ID`.
pub fn source(input: &str) -> String {
    let s = input.trim();
    let id = s
        .strip_prefix("https://gist.github.com/")
        .map(|rest| rest.trim_end_matches('/').rsplit('/').next().unwrap_or(""))
        .unwrap_or(s);
    let hex = |t: &str| matches!(t.len(), 20 | 32) && t.chars().all(|c| c.is_ascii_hexdigit());
    if hex(id) {
        format!("gist:{id}")
    } else {
        s.to_owned()
    }
}

/// Fetches a pack from wherever `source` names.
pub fn fetch_pack(source: &str, net: &Net, direct: Option<SocketAddr>) -> Result<Pack> {
    let source = &self::source(source);
    let from = if let Some(id) = source.strip_prefix("gist:") {
        format!("gist {id}")
    } else if let Some(repo) = source.strip_prefix("github:") {
        format!("the {repo} release")
    } else if source.contains("://") || Path::new(source).is_file() {
        source.clone()
    } else {
        "the host".into()
    };
    crate::say(
        "fetching_pack",
        &format!("Getting the pack from {from}..."),
        json!({"source": source}),
    );
    let bytes = if let Some(id) = source.strip_prefix("gist:") {
        net.gist_file(id, "pack.json")?
    } else if let Some(repo) = source.strip_prefix("github:") {
        net.get(&net.github_asset(repo, Some("pack.json"))?)?
    } else if source.starts_with("https://") || source.starts_with("http://") {
        net.get(source)?
    } else if Path::new(source).is_file() {
        std::fs::read(source)?
    } else {
        return peer::fetch_pack(source, direct);
    };
    let pack = crate::pack::decode(&bytes)?;
    pack.validate()?;
    said_pack(&pack);
    Ok(pack)
}

fn said_pack(pack: &Pack) {
    crate::say(
        "pack",
        &format!(
            "Pack \"{}\": {} files, {} plugins.",
            pack.name,
            pack.files.len(),
            pack.plugins.len()
        ),
        json!({"pack": pack.name, "files": pack.files.len()}),
    );
}

fn comparing() {
    crate::say(
        "comparing",
        "Comparing your game and downloads with the pack...",
        json!({}),
    );
}

/// One mod's files the store still needs.
#[derive(Debug, Serialize)]
pub struct ModChange {
    pub name: String,
    pub files: usize,
    pub bytes: u64,
    /// "nexus", "download" (a URL) or "host".
    pub from: &'static str,
    /// Every path, as the pack names it.
    pub paths: Vec<String>,
}

/// A licensed game file the host sends.
#[derive(Debug, Serialize)]
pub struct GameFile {
    pub path: String,
    pub bytes: u64,
    /// "missing", "different" (another version) or "yours" (differs, and the player keeps theirs).
    pub state: &'static str,
    /// BLAKE3 of the host's copy, and of the player's when it differs.
    pub host_hash: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub your_hash: Option<String>,
}

/// What a player's game and store lack for a pack: shown before anything downloads.
#[derive(Debug, Serialize)]
pub struct Check {
    pub pack: String,
    pub mods: Vec<ModChange>,
    pub game_files: Vec<GameFile>,
    /// The player's own art BSAs that differ from the host's and stay, downloading nothing
    /// (`sms setup --host-bsas true` takes the host's).
    pub yours: Vec<GameFile>,
    /// Every file to sync (mods and game files) and their size.
    pub files: usize,
    pub bytes: u64,
    /// About what downloads: whole archives not cached yet, and the host's files.
    pub download_bytes: u64,
    /// The player's own Data/ files moved aside while the pack is on.
    pub set_aside: Vec<String>,
}

impl Check {
    pub fn needs_download(&self) -> bool {
        !self.mods.is_empty() || !self.game_files.is_empty()
    }
}

fn differs(plan: &deploy::Plan) -> Result<()> {
    match plan.differs.first() {
        Some(p) => Err(Error::new("game_differs", format!("Your game's {p} differs from the host's: same Skyrim version and edition? Verify the game's files in Steam."))),
        None => Ok(()),
    }
}

/// Lists what is out of sync, downloading nothing.
pub fn check(pack: &Pack, game: &Game, store: &Store) -> Result<Check> {
    comparing();
    let plan = deploy::plan(pack, game, &mut store.hashes(), |e| {
        store.has(&e.hash, e.size).then(|| store.object(&e.hash))
    })?;
    differs(&plan)?;
    let changed: BTreeSet<String> = plan.changed.iter().map(|p| files::fold(p)).collect();
    let mut mods: Vec<ModChange> = vec![];
    let mut game_files = vec![];
    let mut archives = BTreeSet::new();
    let mut download_bytes = 0;
    // By hash and by name: a 175,000-file pack names thousands of archives and mods.
    let known: std::collections::HashMap<&str, &Archive> =
        pack.archives.iter().map(|a| (a.hash.as_str(), a)).collect();
    let mut row: std::collections::HashMap<String, usize> = Default::default();
    for e in &plan.missing {
        let from = match &e.from {
            From::Base => {
                let theirs = plan.theirs.get(&files::fold(&e.path)).cloned();
                game_files.push(GameFile {
                    path: e.path.clone(),
                    bytes: e.size,
                    state: if changed.contains(&files::fold(&e.path)) {
                        "different"
                    } else {
                        "missing"
                    },
                    host_hash: e.hash.clone(),
                    your_hash: theirs,
                });
                download_bytes += e.size;
                continue;
            }
            From::Host => {
                download_bytes += e.size;
                "host"
            }
            From::Archive { archive, .. } => match known.get(archive.as_str()) {
                Some(a) => {
                    if archives.insert(a.hash.clone()) && !store.downloads().join(&a.hash).is_file()
                    {
                        download_bytes += a.size;
                    }
                    match a.origin {
                        Origin::Nexus { .. } => "nexus",
                        Origin::Url { .. } => "download",
                    }
                }
                None => "host",
            },
        };
        let name = e.r#mod.clone().unwrap_or_else(|| "(other)".into());
        match row.get(&name) {
            Some(&i) => {
                mods[i].files += 1;
                mods[i].bytes += e.size;
                mods[i].paths.push(e.path.clone());
            }
            None => {
                row.insert(name.clone(), mods.len());
                mods.push(ModChange {
                    name,
                    files: 1,
                    bytes: e.size,
                    from,
                    paths: vec![e.path.clone()],
                })
            }
        }
    }
    let set_aside = plan
        .ops
        .iter()
        .filter_map(|op| match op {
            deploy::Op::Aside { path } => Some(path.clone()),
            _ => None,
        })
        .collect();
    let yours = plan
        .yours
        .iter()
        .filter_map(|p| pack.files.iter().find(|e| &e.path == p))
        .map(|e| GameFile {
            path: e.path.clone(),
            bytes: e.size,
            state: "yours",
            host_hash: e.hash.clone(),
            your_hash: plan.theirs.get(&files::fold(&e.path)).cloned(),
        })
        .collect();
    Ok(Check {
        pack: pack.name.clone(),
        yours,
        files: plan.missing.len(),
        bytes: plan.missing.iter().map(|e| e.size).sum(),
        mods,
        game_files,
        download_bytes,
        set_aside,
    })
}

/// `own`: the host syncing its own pack, every file taken from this machine.
pub fn sync(
    pack: &Pack,
    game: &Game,
    store: &Store,
    net: &Net,
    direct: Option<SocketAddr>,
    own: Option<&Published>,
) -> Result<Value> {
    let _lock = files::Lock::take(&store.root.join("lock"))?;
    let settings = crate::config::Settings::load()?;
    crate::throttle::set(settings.speed_limit_bytes());
    comparing();
    let mut cache = store.hashes();
    let plan = deploy::plan(pack, game, &mut cache, |e| {
        store.has(&e.hash, e.size).then(|| store.object(&e.hash))
    })?;
    differs(&plan)?;
    if let Some(own) = own {
        // The host's own files linked in; archive members taken out one pass per archive (a solid
        // archive read once, not once per member).
        let mut by_archive: BTreeMap<&Path, BTreeMap<String, &str>> = BTreeMap::new();
        for e in &plan.missing {
            if let Some(path) = own.local.get(&e.hash) {
                store.take(path, &e.hash)?;
            } else if let Some((archive, member)) = own.members.get(&e.hash) {
                by_archive
                    .entry(archive)
                    .or_default()
                    .insert(files::fold(member), &e.hash);
            } else {
                return Err(Error::new(
                    "not_published",
                    format!("{} is not in your published files: publish again.", e.path),
                ));
            }
        }
        // A few archives at a time (each may hold a 256 MB RAR member in memory).
        let jobs: Vec<(&Path, BTreeMap<String, &str>)> = by_archive.into_iter().collect();
        let next = std::sync::atomic::AtomicUsize::new(0);
        let results: Vec<Result<()>> = std::thread::scope(|s| {
            let workers: Vec<_> = (0..OWN_ARCHIVES)
                .map(|_| {
                    s.spawn(|| -> Result<()> {
                        loop {
                            let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let Some((path, members)) = jobs.get(i) else {
                                return Ok(());
                            };
                            let wanted: BTreeSet<String> = members.keys().cloned().collect();
                            archive::extract(path, &wanted, |name, r| {
                                store.put(r, members[&files::fold(name)])
                            })?;
                        }
                    })
                })
                .collect();
            workers
                .into_iter()
                .map(|w| {
                    w.join().unwrap_or_else(|_| {
                        Err(Error::new("crashed", "An unpacking thread failed."))
                    })
                })
                .collect()
        });
        results.into_iter().collect::<Result<Vec<()>>>()?;
        store.set_pack(pack)?;
        return Ok(
            json!({"state": "synced", "pack": pack.name, "files_local": plan.missing.len()}),
        );
    }
    let mut by_archive: BTreeMap<&str, Vec<&Entry>> = BTreeMap::new();
    let mut from_host: Vec<&Entry> = vec![];
    for e in &plan.missing {
        match &e.from {
            From::Archive { archive, .. } => by_archive.entry(archive).or_default().push(e),
            _ => from_host.push(e),
        }
    }
    let jobs: Vec<(&Archive, Vec<&Entry>)> = by_archive
        .into_iter()
        .filter_map(|(h, es)| pack.archive(h).map(|a| (a, es)))
        .collect();
    let to_download: u64 = jobs
        .iter()
        .filter(|(a, _)| !store.downloads().join(&a.hash).is_file())
        .map(|(a, _)| a.size)
        .sum();
    let meter = (to_download > 0).then(|| crate::Meter::new("Downloading mods", to_download));
    let mut failed = vec![];
    // Downloaders take the next archive from the queue and hand each finished one to the unpackers.
    // An unpacker may hold a 256 MB RAR member in memory, so those are fewer. How many of each run,
    // and the speed limit, follow the settings while this runs (`sms setup ...` or the window).
    let (downloads, unpacks) = settings.parallel();
    let (downloading, unpacking) = (Gate::new(downloads), Gate::new(unpacks));
    let finished = std::sync::atomic::AtomicBool::new(false);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let (done, to_unpack) = std::sync::mpsc::channel::<(usize, Result<PathBuf>)>();
    let to_unpack = std::sync::Mutex::new(to_unpack);
    let results: Vec<(usize, Result<()>)> = std::thread::scope(|s| {
        s.spawn(|| {
            let path = crate::config::directory().map(|d| d.join("settings.json"));
            while !finished.load(std::sync::atomic::Ordering::Relaxed) {
                std::thread::sleep(std::time::Duration::from_millis(250));
                // A file that cannot be read just now changes nothing.
                let now = path
                    .as_ref()
                    .ok()
                    .and_then(|p| files::read_json::<crate::config::Settings>(p).ok());
                if let Some(now) = now {
                    crate::throttle::set(now.speed_limit_bytes());
                    downloading.set(now.parallel().0);
                    unpacking.set(now.parallel().1);
                }
            }
        });
        for _ in 0..jobs.len().min(MOST_AT_ONCE) {
            let done = done.clone();
            let (next, jobs, meter, downloading) = (&next, &jobs, meter.as_ref(), &downloading);
            s.spawn(move || loop {
                let _pass = downloading.enter();
                let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some((a, _)) = jobs.get(i) else { return };
                if done
                    .send((i, download_with_retries(a, store, net, meter)))
                    .is_err()
                {
                    return;
                }
            });
        }
        drop(done);
        let unpackers: Vec<_> = (0..jobs.len().min(MOST_AT_ONCE))
            .map(|_| {
                let (to_unpack, jobs, unpacking) = (&to_unpack, &jobs, &unpacking);
                s.spawn(move || {
                    let mut out = vec![];
                    loop {
                        let got = to_unpack.lock().map(|r| r.recv());
                        let Ok(Ok((i, path))) = got else { return out };
                        let _pass = unpacking.enter();
                        out.push((i, path.and_then(|p| unpack_archive(&p, &jobs[i].1, store))));
                    }
                })
            })
            .collect();
        let results = unpackers
            .into_iter()
            .flat_map(|u| u.join().unwrap_or_default())
            .collect();
        finished.store(true, std::sync::atomic::Ordering::Relaxed);
        results
    });
    // Cancelled: nothing failed, and the host is not asked for what was not downloaded.
    crate::check_cancel()?;
    let mut ok = vec![false; jobs.len()];
    let mut why: BTreeMap<usize, String> = BTreeMap::new();
    for (i, r) in results {
        match r {
            Ok(()) => ok[i] = true,
            Err(e) => {
                why.insert(i, e.message);
            }
        }
    }
    // What Nexus (or a link) would not give comes from the host: the archive whole where that is
    // about as small as the files wanted from it, else those files one by one.
    let mut whole: Vec<usize> = vec![];
    for (i, (a, es)) in jobs.iter().enumerate() {
        if ok[i] {
            continue;
        }
        let message = why
            .remove(&i)
            .unwrap_or_else(|| "A download thread failed.".into());
        crate::say(
            "archive_from_host",
            &format!("{}: {} The host sends it instead.", a.name, message),
            json!({"archive": a.name, "why": message}),
        );
        failed.push(a.name.clone());
        let needed: u64 = es.iter().map(|e| e.size).sum();
        // (A megabyte more is still better than a request for each small file.)
        if a.size <= needed.saturating_add(needed / 2).saturating_add(1 << 20) {
            whole.push(i);
        } else {
            from_host.extend(es.iter().copied());
        }
    }
    if let Some(m) = &meter {
        m.finish();
    }
    let mut host_bytes = 0;
    if !whole.is_empty() {
        let wants: Vec<peer::Want> = whole
            .iter()
            .map(|&i| peer::Want {
                hash: jobs[i].0.hash.clone(),
                size: jobs[i].0.size,
                dest: store.downloads().join(&jobs[i].0.hash),
                compress: false,
            })
            .collect();
        std::fs::create_dir_all(store.downloads())?;
        let lacking = peer::fetch(&pack.host, direct, &wants, true)?;
        for &i in &whole {
            let (a, es) = &jobs[i];
            let path = store.downloads().join(&a.hash);
            // An older host has no whole archives, and one that does not unpack is no use.
            if !lacking.contains(&a.hash) && unpack_archive(&path, es, store).is_ok() {
                host_bytes += a.size;
            } else {
                from_host.extend(es.iter().copied());
            }
        }
    }
    // Downgraded game files as patches, where this game has the version the patch starts from.
    let mut patched: Vec<(&Entry, &crate::pack::Patch, PathBuf)> = vec![];
    for e in &from_host {
        let Some(patch) = pack.patches.iter().find(|p| p.file == e.hash) else {
            continue;
        };
        let Some(own) = game_file(&game.root, &e.path) else {
            continue;
        };
        if cache.one(&own).is_ok_and(|(_, h)| h == patch.base) {
            patched.push((e, patch, own));
        }
    }
    if !patched.is_empty() {
        let wants: Vec<peer::Want> = patched
            .iter()
            .map(|(_, p, _)| peer::Want {
                hash: p.hash.clone(),
                size: p.size,
                dest: store.object(&p.hash),
                compress: false,
            })
            .collect();
        let lacking = peer::fetch(&pack.host, direct, &wants, true)?;
        crate::say(
            "patching",
            "Making the host's version of your game files from yours...",
            json!({"files": patched.len()}),
        );
        for (e, p, own) in &patched {
            if lacking.contains(&p.hash) {
                continue;
            }
            let made = crate::patch::apply(own, &store.object(&p.hash), |r| store.put(r, &e.hash));
            let _ = std::fs::remove_file(store.object(&p.hash));
            if made.is_ok() {
                host_bytes += p.size;
            }
        }
    }
    let wanted: BTreeSet<(String, u64)> = from_host
        .iter()
        .filter(|e| !store.has(&e.hash, e.size))
        .map(|e| (e.hash.clone(), e.size))
        .collect();
    let wanted: Vec<(String, u64)> = wanted.into_iter().collect();
    host_bytes += wanted.iter().map(|w| w.1).sum::<u64>();
    peer::fetch_files(&pack.host, direct, store, &wanted)?;
    store.set_pack(pack)?;
    Ok(json!({
        "state": "synced",
        "pack": pack.name,
        "files_fetched": plan.missing.len(),
        "archives": jobs.len() - failed.len(),
        "archives_from_host": failed,
        "host_files": wanted.len(),
        "host_bytes": host_bytes,
    }))
}

/// The settings allow 1 to 64 at once; that many workers wait at the gates.
const MOST_AT_ONCE: usize = 64;

/// How many may run at once, a number that can change while they run: one over the limit finishes,
/// and no new one starts until there is room.
pub struct Gate {
    limit: std::sync::atomic::AtomicUsize,
    running: std::sync::Mutex<usize>,
    room: std::sync::Condvar,
}
/// One running; dropping it makes room.
pub struct Pass<'a>(&'a Gate);

impl Gate {
    pub fn new(limit: usize) -> Self {
        Self {
            limit: limit.max(1).into(),
            running: 0.into(),
            room: std::sync::Condvar::new(),
        }
    }
    pub fn set(&self, limit: usize) {
        let limit = limit.max(1);
        if self.limit.swap(limit, std::sync::atomic::Ordering::Relaxed) != limit {
            self.room.notify_all();
        }
    }
    /// Waits for room.
    pub fn enter(&self) -> Pass<'_> {
        let mut running = self.running.lock().unwrap();
        while *running >= self.limit.load(std::sync::atomic::Ordering::Relaxed) {
            running = self.room.wait(running).unwrap();
        }
        *running += 1;
        Pass(self)
    }
    pub fn running(&self) -> usize {
        *self.running.lock().unwrap()
    }
}
impl Drop for Pass<'_> {
    fn drop(&mut self) {
        *self.0.running.lock().unwrap() -= 1;
        self.0.room.notify_all();
    }
}

/// A game file by its pack path, each part matched without case.
fn game_file(root: &Path, rel: &str) -> Option<PathBuf> {
    let mut at = root.to_owned();
    for part in rel.split('/') {
        at = files::find(&at, part)?;
    }
    at.is_file().then_some(at)
}

/// A download that fails on the way (the network, the server) is tried three times.
fn download_with_retries(
    a: &Archive,
    store: &Store,
    net: &Net,
    meter: Option<&crate::Meter>,
) -> Result<PathBuf> {
    let mut tries = 0;
    loop {
        match download_archive(a, store, net, meter) {
            Err(e) if tries < 2 && ["network_error", "io_error"].contains(&e.code.as_str()) => {
                tries += 1;
                crate::say(
                    "download_retry",
                    &format!("{}: {} Trying again...", a.name, e.message),
                    json!({"archive": a.name, "why": e.message, "try": tries + 1}),
                );
                for _ in 0..tries * 15 {
                    crate::check_cancel()?;
                    std::thread::sleep(std::time::Duration::from_millis(200));
                }
            }
            done => return done,
        }
    }
}

/// One archive's file: from the store's downloads, else downloaded there.
fn download_archive(
    a: &Archive,
    store: &Store,
    net: &Net,
    meter: Option<&crate::Meter>,
) -> Result<PathBuf> {
    let cached: PathBuf = store.downloads().join(&a.hash);
    if cached.is_file() {
        return Ok(cached);
    }
    let (url, from) = match &a.origin {
        Origin::Url { url } => (url.clone(), "its link"),
        Origin::Nexus { game, r#mod, file } => (net.nexus_link(game, *r#mod, *file)?, "Nexus"),
    };
    crate::say(
        "downloading",
        &format!(
            "Downloading {} ({}) from {from}",
            a.name,
            crate::size(a.size)
        ),
        json!({"archive": a.name, "size": a.size}),
    );
    net.download(&url, &store.downloads(), Some((a.size, &a.hash)), meter)
}

/// The needed members of a downloaded archive into the store.
fn unpack_archive(path: &Path, entries: &[&Entry], store: &Store) -> Result<()> {
    let members: BTreeMap<String, &str> = entries
        .iter()
        .filter_map(|e| match &e.from {
            From::Archive { member, .. } => Some((files::fold(member), e.hash.as_str())),
            _ => None,
        })
        .collect();
    let wanted: BTreeSet<String> = members.keys().cloned().collect();
    archive::extract(path, &wanted, |name, r| {
        store.put(r, members[&files::fold(name)])
    })
}
