//! Load and unload, Vortex-style. A load is planned in full, written to a journal, then carried out;
//! unload walks the journal backwards, each step tolerating one that never ran, so a crash mid-load is
//! undone by the next command and the game folder always comes back as it was.
//!
//! What the player and the game make while a pack is on outlives the pack: config files it placed that
//! the player changed (three-way, like dpkg's conffiles) and `Data/` files nobody set aside at load (the
//! game's and its plugins' own output). Unload keeps both under `.skyrim-mod-sync/kept/<pack>/`; the next
//! load of that pack puts them back. The pack, enabled again while it is on, is updated in place.
use crate::{
    files::{self, fold},
    hash, ini,
    pack::{Entry, From, Pack},
    rules, Error, Result,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

const DIR: &str = ".skyrim-mod-sync";
const LAUNCHER: &str = "SkyrimSELauncher.exe";
const LOADER: &str = "skse64_loader.exe";
/// Files a mod or the game may rewrite: copied, never hardlinked (ccc: Skyrim.ccc).
const COPY: [&str; 9] = [
    "ini", "json", "toml", "txt", "yaml", "yml", "xml", "cfg", "ccc",
];
/// The pack's version of a config file the player changed, put beside theirs.
pub const NEW: &str = ".sms-new";

/// The folders a load touches.
#[derive(Clone, Debug)]
pub struct Game {
    pub root: PathBuf,
    /// AppData/Local/Skyrim Special Edition.
    pub local: PathBuf,
    /// Documents/My Games/Skyrim Special Edition.
    pub documents: PathBuf,
    /// Game files the player keeps their own copy of where it differs from the host's: patterns
    /// (`rules::matches`).
    pub keep_yours: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    /// A folder made for the pack (game-relative).
    Dir { path: String },
    /// A file of the friend's moved out of the way.
    Aside { path: String },
    /// A pack file put in place; `original` when a file of the friend's was there. `hash`: the pack's
    /// contents for it (journals before v0.11 lack it: read from `source`, a store object's name).
    Place {
        path: String,
        original: bool,
        source: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hash: Option<String>,
    },
    /// A settings file outside the game folder rewritten. `backup`: its copy's name under `user/`
    /// (none: the op's index, as before v0.11).
    User {
        file: PathBuf,
        original: bool,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        backup: Option<String>,
    },
    /// A pack file the game already had with the pack's contents: the friend's own, left alone.
    Same { path: String },
    /// A file kept from the last time this pack was on, moved back in (unload's sweep takes it out).
    Keep { path: String, source: PathBuf },
}

/// What journal.json holds.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Journal {
    pub pack: String,
    pub ops: Vec<Op>,
    /// Started from v0.10's bare list: it names no `Same` file, so a file in Data/ it does not name
    /// may be the friend's own. Kept through updates, until the pack comes out.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub legacy: bool,
}

#[derive(Serialize)]
struct JournalRef<'a> {
    pack: &'a str,
    ops: &'a [Op],
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    legacy: bool,
}

/// journal.json before v0.11: the bare list of ops (the pack's name only in `loaded`).
#[derive(Deserialize)]
#[serde(untagged)]
enum Stored {
    Now(Journal),
    Old(Vec<Op>),
}

/// What unload kept of a pack for its next load: `kept/<pack>/kept.json`, the files under `files/`.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Kept {
    pack: String,
    /// Config files the player changed: path -> the pack's hash for it when it was taken out.
    #[serde(default)]
    configs: BTreeMap<String, String>,
    /// Those whose `.sms-new` was still beside them.
    #[serde(default)]
    pending: BTreeSet<String>,
}

#[derive(Debug, PartialEq)]
pub enum State {
    Clean,
    /// A load that did not finish: undone before anything else.
    Interrupted,
    Loaded(String),
}

/// What a load would do, and what stops it.
#[derive(Debug, Default)]
pub struct Plan {
    pub ops: Vec<Op>,
    /// Pack files neither the game nor a source has (licensed files `rules::host_sends` that the game lacks or has another version of).
    pub missing: Vec<Entry>,
    /// Other licensed files whose own copy differs (another Skyrim version or edition).
    pub differs: Vec<String>,
    /// Pack paths the game has with other contents (the rest it lacks or already matches).
    pub changed: Vec<String>,
    /// Those paths' contents in the game: folded path -> BLAKE3.
    pub theirs: HashMap<String, String>,
    /// The player's own game files that differ from the host's and stay (`Game::keep_yours`).
    pub yours: Vec<String>,
    /// Config files the player changed where the pack changed too: theirs stays, the pack's goes beside
    /// it as `<name>.sms-new`.
    pub conflicts: Vec<String>,
    /// The pack is on already: only the differences. `ops` is then the journal the update ends with.
    pub update: Option<Update>,
    /// The kept folder this load empties.
    kept: Option<PathBuf>,
}

/// An update in place.
#[derive(Debug)]
pub struct Update {
    pub steps: Vec<Step>,
    /// The old journal with the update's new ops after it, journaled while the steps run: undone
    /// backwards, it undoes the old load and any part of the update.
    combined: Vec<Op>,
    /// The journal started from v0.10's (`Journal::legacy`).
    legacy: bool,
}

/// One change an update makes to the game folder.
#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    Dir {
        path: String,
    },
    /// A file taken out (the pack dropped it, or ships its own there now).
    Remove {
        path: String,
    },
    /// The friend's own file back from the backup (a root file the pack no longer names).
    Restore {
        path: String,
    },
    /// The friend's own file into the backup (the pack names its path now, or it went back to `Data/`).
    Backup {
        path: String,
    },
    /// A pack file (re)placed.
    Place {
        path: String,
        source: PathBuf,
        hash: Option<String>,
    },
    /// A settings file rewritten; its original saved to `save` first when the journal had no copy.
    User {
        file: PathBuf,
        text: String,
        save: Option<PathBuf>,
    },
    /// A settings file the pack no longer sets: its original back (none: there was none).
    UserBack {
        file: PathBuf,
        from: Option<PathBuf>,
    },
}

impl Game {
    /// The player keeps their own copy of this game file (`keep_yours`).
    pub fn keeps(&self, path: &str) -> bool {
        self.keep_yours.iter().any(|p| rules::matches(p, path))
    }
    fn dir(&self) -> PathBuf {
        self.root.join(DIR)
    }
    fn backup(&self, rel: &str) -> PathBuf {
        self.dir().join("backup").join(rel)
    }
    fn user_backup(&self, name: &Option<String>, i: usize) -> PathBuf {
        let name = name.clone().unwrap_or_else(|| i.to_string());
        self.dir().join("user").join(name)
    }
    /// Where unload keeps what the player and the game made while `pack` was on.
    fn kept(&self, pack: &str) -> PathBuf {
        let key = blake3::hash(pack.as_bytes()).to_hex();
        self.dir().join("kept").join(&key[..16])
    }
    /// The journal (either format); `None` when clean.
    pub fn journal(&self) -> Result<Option<Journal>> {
        let path = self.dir().join("journal.json");
        if !path.is_file() {
            return Ok(None);
        }
        Ok(Some(match files::read_json(&path)? {
            Stored::Now(j) => j,
            Stored::Old(ops) => Journal {
                pack: fs::read_to_string(self.dir().join("loaded")).unwrap_or_default(),
                ops: ops.into_iter().map(upgrade).collect(),
                legacy: true,
            },
        }))
    }
    pub fn state(&self) -> State {
        match (
            self.dir().join("journal.json").is_file(),
            fs::read_to_string(self.dir().join("loaded")),
        ) {
            (false, _) => State::Clean,
            (true, Ok(name)) => State::Loaded(name),
            (true, Err(_)) => State::Interrupted,
        }
    }
}

/// The hash a store object is named by.
fn object_hash(source: &Path) -> Option<String> {
    let name = source.file_name()?.to_string_lossy();
    (name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit())).then(|| name.into_owned())
}

/// An op from a journal before v0.11: a place's hash from its source (always a store object then).
fn upgrade(op: Op) -> Op {
    match op {
        Op::Place {
            path,
            original,
            source,
            hash: None,
        } => Op::Place {
            hash: object_hash(&source),
            path,
            original,
            source,
        },
        op => op,
    }
}

/// Files a mod or the game may rewrite (`COPY`): copied, and the player's changes are theirs.
fn is_config(path: &str) -> bool {
    let name = fold(path);
    let ext = name.rsplit_once('.').map(|(_, e)| e).unwrap_or_default();
    COPY.contains(&ext)
}

/// Plans putting `pack` into a clean game folder, or updating it in place when it is on already;
/// `source` says where a file the game lacks comes from.
pub fn plan(
    pack: &Pack,
    game: &Game,
    cache: &mut hash::Cache,
    source: impl Fn(&Entry) -> Option<PathBuf>,
) -> Result<Plan> {
    // One walk: folded path -> real path, for files and the folders above them.
    let mut index: HashMap<String, String> = HashMap::new();
    let mut dirs: HashMap<String, String> = HashMap::new();
    for rel in files::walk(&game.root)?
        .into_keys()
        .filter(|r| !fold(r).starts_with(DIR))
    {
        let mut at = 0;
        while let Some(i) = rel[at..].find('/') {
            at += i;
            dirs.insert(fold(&rel[..at]), rel[..at].to_owned());
            at += 1;
        }
        index.insert(fold(&rel), rel);
    }
    let wanted: HashMap<String, &Entry> = pack.files.iter().map(|e| (fold(&e.path), e)).collect();
    let present: Vec<(&String, &String)> = index
        .iter()
        .filter(|(k, _)| wanted.contains_key(*k))
        .collect();
    let paths: Vec<PathBuf> = present.iter().map(|(_, rel)| game.root.join(rel)).collect();
    let disk: HashMap<&str, String> = present
        .iter()
        .zip(cache.many(&paths)?)
        .map(|((k, _), (_, h))| (k.as_str(), h))
        .collect();
    let same: BTreeMap<&str, bool> = disk
        .iter()
        .map(|(k, h)| (*k, *h == wanted[*k].hash))
        .collect();

    let mut plan = Plan::default();
    let mut places = vec![];
    let back = kept_pack_files(pack, game, cache, &wanted, &index)?;
    for e in &pack.files {
        let key = fold(&e.path);
        match same.get(key.as_str()) {
            Some(true) => continue,
            Some(false) => {
                plan.theirs.insert(key.clone(), disk[key.as_str()].clone());
                if e.from == From::Base && game.keeps(&e.path) {
                    plan.yours.push(e.path.clone());
                    continue;
                }
                plan.changed.push(e.path.clone());
            }
            None if back.contains_key(&key) => continue,
            None => {}
        }
        match (&e.from, source(e)) {
            (From::Base, _) if !rules::host_sends(&e.path) => plan.differs.push(e.path.clone()),
            (_, None) => plan.missing.push(e.clone()),
            (_, Some(src)) => places.push((e.path.clone(), src)),
        }
    }
    if let Some(loader) = pack.files.iter().find(|e| fold(&e.path) == LOADER) {
        let own = (same.get(LOADER) == Some(&true)).then(|| game.root.join(&index[LOADER]));
        if let Some(src) = source(loader).or(own) {
            places.push((LAUNCHER.to_owned(), src));
        }
    }
    if game.state() == State::Loaded(pack.name.clone()) {
        if let Some(before) = game.journal()? {
            let on = On {
                pack,
                game,
                index: &index,
                disk: &disk,
            };
            update(&mut plan, &on, cache, &mut dirs, places, before)?;
            return Ok(plan);
        }
    }

    // What was kept when this pack last came out: the player's changed configs, the game's files.
    let kept_dir = game.kept(&pack.name);
    let kept: Kept = files::read_json(&kept_dir.join("kept.json")).unwrap_or_default();
    let records: HashMap<String, &String> =
        kept.configs.iter().map(|(p, h)| (fold(p), h)).collect();
    let pending: HashSet<String> = kept.pending.iter().map(|p| fold(p)).collect();
    let (mut restore, mut beside, mut keep) = (HashMap::new(), vec![], vec![]);
    // Licensed files kept/ holds in another version than the pack's: back in, then to the backup
    // under the pack's (the friend's original, restored on unload).
    let mut originals: HashSet<String> = HashSet::new();
    if kept_dir.is_dir() {
        plan.kept = Some(kept_dir.clone());
    }
    for (rel, file) in files::walk(&kept_dir.join("files"))? {
        let key = fold(&rel);
        if back.contains_key(&key) {
            // The friend's own copy of a pack file (an earlier unload swept it): back, and theirs.
            plan.ops.push(Op::Same { path: rel.clone() });
            keep.push((rel, file));
            continue;
        }
        match wanted.get(&key) {
            None if key.starts_with("data/") && !rules::stays(&rel) => keep.push((rel, file)),
            // Theirs, unless it is the pack's version now. The pack changed it since (or ships a file
            // the game made): theirs stays, the pack's goes beside it.
            Some(e) if is_config(&e.path) => {
                if hash::file(&file)?.1 == e.hash {
                    continue;
                }
                match records.get(&key) {
                    Some(base) if **base == e.hash => {
                        if pending.contains(&key) {
                            beside.push(key.clone());
                        }
                    }
                    _ => {
                        beside.push(key.clone());
                        plan.conflicts.push(e.path.clone());
                    }
                }
                restore.insert(key, file);
            }
            Some(_) if rules::protected(&key) && !index.contains_key(&key) => {
                originals.insert(key);
                keep.push((rel, file));
            }
            // The pack's own version wins (or a root file it no longer has).
            _ => {}
        }
    }

    for (key, rel) in &index {
        if key.starts_with("data/") && !wanted.contains_key(key) && !rules::stays(rel) {
            plan.ops.push(Op::Aside { path: rel.clone() });
        }
    }
    let mut sources = HashMap::new();
    for (path, source) in places {
        let key = fold(&path);
        let (real, made) = resolve(&path, &index, &mut dirs);
        plan.ops
            .extend(made.into_iter().map(|path| Op::Dir { path }));
        let original = index.contains_key(&key) || originals.contains(&key);
        let hash = wanted
            .get(&key)
            .map(|e| e.hash.clone())
            .or_else(|| object_hash(&source));
        if beside.contains(&key) {
            sources.insert(key.clone(), source.clone());
        }
        plan.ops.push(Op::Place {
            path: real,
            original,
            source: restore.remove(&key).unwrap_or(source),
            hash,
        });
    }
    // A kept config whose path the game has with the pack's contents (the friend's own copy).
    let mut over = HashSet::new();
    for (key, file) in restore {
        let Some(e) = wanted.get(&key) else { continue };
        if same.get(key.as_str()) != Some(&true) {
            continue; // not synced: the load stops
        }
        if let Some(s) = source(e) {
            sources.insert(key.clone(), s);
        }
        plan.ops.push(Op::Place {
            path: index[&key].clone(),
            original: true,
            source: file,
            hash: Some(e.hash.clone()),
        });
        over.insert(key);
    }
    for (key, is_same) in &same {
        let yours = plan.yours.iter().any(|p| fold(p) == *key);
        if (*is_same || yours) && !over.contains(*key) {
            plan.ops.push(Op::Same {
                path: index[*key].clone(),
            });
        }
    }
    for key in &beside {
        let (Some(e), Some(src)) = (wanted.get(key), sources.get(key)) else {
            continue;
        };
        let path = format!("{}{NEW}", e.path);
        let (real, made) = resolve(&path, &index, &mut dirs);
        plan.ops
            .extend(made.into_iter().map(|path| Op::Dir { path }));
        plan.ops.push(Op::Place {
            path: real,
            original: index.contains_key(&fold(&path)),
            source: src.clone(),
            hash: Some(e.hash.clone()),
        });
    }
    for (rel, file) in keep {
        let (real, made) = resolve(&rel, &index, &mut dirs);
        plan.ops
            .extend(made.into_iter().map(|path| Op::Dir { path }));
        plan.ops.push(Op::Keep {
            path: real,
            source: file,
        });
    }
    // Folders first, then asides, then what was kept; places keep their order after.
    plan.ops.sort_by_key(|op| match op {
        Op::Dir { .. } => 0,
        Op::Aside { .. } | Op::Same { .. } => 1,
        Op::Keep { .. } => 2,
        _ => 3,
    });
    plan.ops
        .extend(settings(pack, game, &|dir, name| files::find(dir, name))?);
    Ok(plan)
}

/// Pack files (not configs) the game lacks whose copy in `kept/<pack>/` has the pack's contents: folded
/// path -> that copy. Unload before v0.11.4 swept the friend's own game files there.
fn kept_pack_files(
    pack: &Pack,
    game: &Game,
    cache: &mut hash::Cache,
    wanted: &HashMap<String, &Entry>,
    index: &HashMap<String, String>,
) -> Result<HashMap<String, PathBuf>> {
    if game.state() == State::Loaded(pack.name.clone()) {
        return Ok(HashMap::new());
    }
    let found: Vec<(String, PathBuf)> = files::walk(&game.kept(&pack.name).join("files"))?
        .into_iter()
        .map(|(rel, file)| (fold(&rel), file))
        .filter(|(k, _)| wanted.contains_key(k) && !index.contains_key(k) && !is_config(k))
        .collect();
    let paths: Vec<PathBuf> = found.iter().map(|(_, f)| f.clone()).collect();
    Ok(found
        .into_iter()
        .zip(cache.many(&paths)?)
        .filter(|((k, _), (_, h))| *h == wanted[k].hash)
        .map(|(kf, _)| kf)
        .collect())
}

/// Plugins.txt, loadorder.txt and the INIs the pack sets; `own` finds the friend's own copy of an INI.
fn settings(
    pack: &Pack,
    game: &Game,
    own: &dyn Fn(&Path, &str) -> Option<PathBuf>,
) -> Result<Vec<Op>> {
    let mut ops = vec![];
    let lines = |l: &[String]| l.join("\r\n") + "\r\n";
    ops.push(user(&game.local, "Plugins.txt", lines(&pack.plugins)));
    ops.push(user(&game.local, "loadorder.txt", lines(&pack.loadorder)));
    for name in rules::DOCUMENTS {
        let values = pack
            .ini
            .iter()
            .find(|(f, _)| f.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone());
        let mine = own(&game.documents, name);
        if values.is_some() || (mine.is_none() && name != "SkyrimCustom.ini") {
            ops.push(user(
                &game.documents,
                name,
                ini_text(game, name, &values.unwrap_or_default(), mine)?,
            ));
        }
    }
    Ok(ops)
}

/// What `update` reads of the game and the new pack.
struct On<'a> {
    pack: &'a Pack,
    game: &'a Game,
    index: &'a HashMap<String, String>,
    /// Hashes of the pack paths the game has.
    disk: &'a HashMap<&'a str, String>,
}

/// The pack is on (`before`): plans only what differs. Pack files take the new version; config files
/// follow the three-way rule; files the game made stay; the friend's set-aside files stay aside.
/// `need`: the pack paths whose contents differ or are missing, with their sources.
fn update(
    plan: &mut Plan,
    on: &On,
    cache: &mut hash::Cache,
    dirs: &mut HashMap<String, String>,
    need: Vec<(String, PathBuf)>,
    before: Journal,
) -> Result<()> {
    let (game, index) = (on.game, on.index);
    let old = &before.ops;
    // The old journal by folded path: its last place there (and every hash it placed), its asides.
    let mut placed: HashMap<String, usize> = HashMap::new();
    let mut hashes: HashMap<String, Vec<String>> = HashMap::new();
    let mut asides: HashSet<String> = HashSet::new();
    let mut sames: HashSet<String> = HashSet::new();
    let mut users = vec![];
    for (i, op) in old.iter().enumerate() {
        match op {
            Op::Place { path, hash, .. } => {
                let k = fold(path);
                placed.insert(k.clone(), i);
                hashes.entry(k).or_default().extend(hash.clone());
            }
            Op::Aside { path } => {
                asides.insert(fold(path));
            }
            Op::Same { path } => {
                sames.insert(fold(path));
            }
            Op::User { .. } => users.push(i),
            _ => {}
        }
    }
    let mut need: HashMap<String, (String, PathBuf)> =
        need.into_iter().map(|(p, s)| (fold(&p), (p, s))).collect();
    let mut paths: Vec<(String, Option<String>)> = on
        .pack
        .files
        .iter()
        .map(|e| (e.path.clone(), Some(e.hash.clone())))
        .collect();
    if let Some((_, src)) = need.get(&fold(LAUNCHER)) {
        paths.push((LAUNCHER.to_owned(), object_hash(src)));
    }
    let (mut new_dirs, mut new_asides, mut new_places) = (vec![], vec![], vec![]);
    let (mut out, mut steps) = (vec![], vec![]);
    let mut named: HashSet<String> = HashSet::new();
    let made_dirs = |made: Vec<String>, steps: &mut Vec<Step>, new_dirs: &mut Vec<Op>| {
        for path in made {
            steps.push(Step::Dir { path: path.clone() });
            new_dirs.push(Op::Dir { path });
        }
    };
    for (path, n) in paths {
        let key = fold(&path);
        let here = index.get(&key);
        let was = placed.get(&key).map(|&i| &old[i]);
        let Some((path, src)) = need.remove(&key) else {
            // The game has the pack's contents there (or it is not synced: the load stops).
            let Some(real) = here else { continue };
            named.insert(key.clone());
            new_places.push(match was {
                Some(Op::Place {
                    path,
                    original,
                    source,
                    ..
                }) => Op::Place {
                    path: path.clone(),
                    original: *original,
                    source: source.clone(),
                    hash: n,
                },
                _ if sames.contains(&key)
                    || !key.starts_with("data/")
                    || before.legacy
                    || rules::protected(&key) =>
                {
                    Op::Same { path: real.clone() }
                }
                // A file the game made with the pack's contents: the pack's now.
                _ => Op::Place {
                    path: real.clone(),
                    original: asides.contains(&key),
                    source: game.root.join(real),
                    hash: n,
                },
            });
            continue;
        };
        named.insert(key.clone());
        let (real, made) = resolve(&path, index, dirs);
        made_dirs(made, &mut steps, &mut new_dirs);
        let config = is_config(&real);
        let d = on.disk.get(key.as_str());
        let (mut put, mut backup, mut beside) = (true, false, false);
        let original = match was {
            Some(Op::Place { original, hash, .. }) => {
                let known = hashes.get(&key).filter(|h| !h.is_empty());
                if here.is_some() && d.is_none() && hash.is_some() && *hash == n {
                    put = false; // the launcher slot, unchanged
                } else if let (true, Some(known), Some(d)) = (config && here.is_some(), known, d) {
                    if !known.contains(d) {
                        // Theirs. A conflict when the pack changed too; an old .sms-new stays.
                        put = false;
                        let fresh = !n.as_ref().is_some_and(|n| known.contains(n));
                        if fresh {
                            plan.conflicts.push(path.clone());
                        }
                        beside = fresh || placed.contains_key(&fold(&format!("{real}{NEW}")));
                    }
                }
                *original
            }
            // The friend's own file, the pack's before: the pack changed it, so it goes to the backup.
            // So does a licensed file, and under a v0.10 journal (no Same ops) any Data/ file but a config.
            _ if sames.contains(&key)
                || here.is_some()
                    && (rules::protected(&key)
                        || before.legacy && key.starts_with("data/") && !config) =>
            {
                backup = here.is_some();
                backup
            }
            // A file the game made where the pack now has one: a config stays theirs.
            _ if here.is_some() && key.starts_with("data/") => {
                if config {
                    put = false;
                    beside = true;
                    plan.conflicts.push(path.clone());
                }
                asides.contains(&key)
            }
            _ if asides.contains(&key) => true,
            _ => {
                backup = here.is_some();
                backup
            }
        };
        if backup {
            steps.push(Step::Backup { path: real.clone() });
        }
        if put {
            steps.push(Step::Place {
                path: real.clone(),
                source: src.clone(),
                hash: n.clone(),
            });
        }
        if beside {
            let (new, made) = resolve(&format!("{real}{NEW}"), index, dirs);
            made_dirs(made, &mut steps, &mut new_dirs);
            named.insert(fold(&new));
            steps.push(Step::Place {
                path: new.clone(),
                source: src.clone(),
                hash: None,
            });
            new_places.push(Op::Place {
                path: new,
                original: false,
                source: src.clone(),
                hash: n.clone(),
            });
        }
        new_places.push(Op::Place {
            path: real,
            original,
            source: src,
            hash: n,
        });
    }

    // What the new version dropped. A config the player changed in Data/ stays (as if the game made
    // it); the friend's own file that was under it goes aside (Data/) or back (root).
    for (i, op) in old.iter().enumerate() {
        match op {
            Op::Place { path, original, .. } => {
                let key = fold(path);
                if named.contains(&key) || placed[&key] != i {
                    continue;
                }
                let data = key.starts_with("data/");
                let here = index.get(&key);
                let theirs = match (here, &hashes[&key]) {
                    (Some(real), known) if data && is_config(path) && !known.is_empty() => {
                        !known.contains(&cache.one(&game.root.join(real))?.1)
                    }
                    _ => false,
                };
                if *original && data {
                    new_asides.push(Op::Aside { path: path.clone() });
                }
                if *original && !data {
                    out.push(Step::Restore { path: path.clone() });
                } else if let (Some(real), false) = (here, theirs) {
                    out.push(Step::Remove { path: real.clone() });
                }
            }
            Op::Same { path } => {
                let key = fold(path);
                if let (false, true, Some(real)) = (
                    named.contains(&key),
                    key.starts_with("data/"),
                    index.get(&key),
                ) {
                    out.push(Step::Backup { path: real.clone() });
                    new_asides.push(Op::Aside { path: real.clone() });
                }
            }
            _ => {}
        }
    }

    // Settings: written again only when the pack's text for them changed, onto the friend's originals.
    let find = |file: &Path| {
        users
            .iter()
            .copied()
            .find(|&i| matches!(&old[i], Op::User { file: f, .. } if f == file))
    };
    let own = |dir: &Path, name: &str| match find(&files::find(dir, name).unwrap_or(dir.join(name)))
    {
        Some(i) => match &old[i] {
            Op::User {
                original: true,
                backup,
                ..
            } => Some(game.user_backup(backup, i)),
            _ => None,
        },
        None => files::find(dir, name),
    };
    let (mut new_users, mut fresh_users, mut matched) = (vec![], vec![], HashSet::new());
    for op in settings(on.pack, game, &own)? {
        let Op::User {
            file,
            original,
            text,
            ..
        } = op
        else {
            continue;
        };
        if let Some(i) = find(&file) {
            let Op::User {
                original,
                text: was,
                backup,
                ..
            } = &old[i]
            else {
                continue;
            };
            matched.insert(i);
            if *was != text {
                steps.push(Step::User {
                    file: file.clone(),
                    text: text.clone(),
                    save: None,
                });
            }
            new_users.push(Op::User {
                file,
                original: *original,
                text,
                backup: Some(backup.clone().unwrap_or_else(|| i.to_string())),
            });
        } else {
            let name = file.file_name().unwrap_or_default().to_string_lossy();
            let backup = Some(format!("{name}"));
            steps.push(Step::User {
                file: file.clone(),
                text: text.clone(),
                save: original.then(|| game.user_backup(&backup, 0)),
            });
            let op = Op::User {
                file,
                original,
                text,
                backup,
            };
            fresh_users.push(op.clone());
            new_users.push(op);
        }
    }
    for &i in &users {
        if let (
            false,
            Op::User {
                file,
                original,
                backup,
                ..
            },
        ) = (matched.contains(&i), &old[i])
        {
            out.push(Step::UserBack {
                file: file.clone(),
                from: original.then(|| game.user_backup(backup, i)),
            });
        }
    }

    // The journal while the steps run: the old one, then every op that is new. The journal after.
    let fresh = |op: &&Op| match op {
        Op::Place { path, .. } => placed.get(&fold(path)).is_none_or(|&i| old[i] != **op),
        Op::Same { path } => !sames.contains(&fold(path)),
        _ => true,
    };
    let mut combined = old.clone();
    combined.extend(new_dirs.iter().cloned());
    combined.extend(new_asides.iter().cloned());
    combined.extend(new_places.iter().filter(fresh).cloned());
    combined.extend(fresh_users);
    let mut ops: Vec<Op> = old
        .iter()
        .filter(|op| match op {
            Op::Dir { .. } => true,
            Op::Aside { path } => !named.contains(&fold(path)),
            _ => false,
        })
        .cloned()
        .collect();
    ops.extend(new_dirs);
    ops.extend(new_asides);
    ops.extend(new_places);
    ops.extend(new_users);
    out.extend(steps);
    plan.ops = ops;
    plan.update = Some(Update {
        steps: out,
        combined,
        legacy: before.legacy,
    });
    Ok(())
}

/// `path` with the game folder's own casing for folders that exist, and the folders to make.
fn resolve(
    path: &str,
    index: &HashMap<String, String>,
    dirs: &mut HashMap<String, String>,
) -> (String, Vec<String>) {
    if let Some(real) = index.get(&fold(path)) {
        return (real.clone(), vec![]);
    }
    let mut real = String::new();
    let mut made = vec![];
    let parts: Vec<&str> = path.split('/').collect();
    for (i, part) in parts.iter().enumerate() {
        let next = if real.is_empty() {
            part.to_string()
        } else {
            format!("{real}/{part}")
        };
        if i + 1 == parts.len() {
            return (next, made);
        }
        real = match dirs.get(&fold(&next)) {
            Some(existing) => existing.clone(),
            None => {
                dirs.insert(fold(&next), next.clone());
                made.push(next.clone());
                next
            }
        };
    }
    (real, made)
}

fn user(dir: &Path, name: &str, text: String) -> Op {
    let file = files::find(dir, name).unwrap_or_else(|| dir.join(name));
    Op::User {
        original: file.is_file(),
        file,
        text,
        backup: None,
    }
}

/// The friend's INI (`mine`) with the pack's settings written in (the game's defaults if they have none).
fn ini_text(
    game: &Game,
    name: &str,
    values: &ini::Sections,
    mine: Option<PathBuf>,
) -> Result<String> {
    let default = match fold(name).as_str() {
        "skyrim.ini" => files::find(&game.root, "Skyrim_Default.ini"),
        "skyrimprefs.ini" => files::find(&game.root, "High.ini"),
        _ => None,
    };
    let text = match mine.or(default) {
        Some(p) => String::from_utf8_lossy(&fs::read(p)?).into_owned(),
        None => String::new(),
    };
    Ok(ini::merge(&text, values))
}

fn move_file(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to.parent().unwrap())?;
    fs::rename(from, to)?;
    Ok(())
}

fn link_or_copy(source: &Path, dest: &Path) -> Result<()> {
    let name = dest.to_string_lossy();
    if is_config(&name) || fold(&name).ends_with(NEW) || fs::hard_link(source, dest).is_err() {
        fs::copy(source, dest)?;
    }
    Ok(())
}

fn remove(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

fn conflicts(plan: &Plan) {
    for p in &plan.conflicts {
        crate::say(
            "kept_yours",
            &format!(
                "Kept your {p}: the pack changed it too; its version is beside it as {p}{NEW}."
            ),
            json!({"path": p, "pack_version": format!("{p}{NEW}")}),
        );
    }
}

/// Carries out a plan on a clean game folder, or an update on the pack it updates.
pub fn load(game: &Game, plan: &Plan, name: &str) -> Result<Value> {
    let ready = match plan.update {
        Some(_) => game.state() == State::Loaded(name.to_owned()),
        None => game.state() == State::Clean,
    };
    if !ready {
        return Err(Error::new(
            "not_clean",
            "A pack is loaded: `sms disable` first.",
        ));
    }
    if let Some(e) = plan.missing.first() {
        return Err(Error::new(
            "pack_incomplete",
            format!(
                "{} files are not synced yet (first: {}).",
                plan.missing.len(),
                e.path
            ),
        ));
    }
    if let Some(p) = plan.differs.first() {
        return Err(Error::new(
            "game_differs",
            format!("Your game's {p} differs from the host's: same Skyrim version and edition?"),
        ));
    }
    if let Some(up) = &plan.update {
        return apply(game, plan, up, name);
    }
    let count = |f: fn(&Op) -> bool| plan.ops.iter().filter(|o| f(o)).count();
    let (places, asides, keeps) = (
        count(|o| matches!(o, Op::Place { .. })),
        count(|o| matches!(o, Op::Aside { .. })),
        count(|o| matches!(o, Op::Keep { .. })),
    );
    let mut steps = vec![format!("putting {places} files into the game")];
    if asides > 0 {
        steps.push(format!("setting {asides} of yours aside"));
    }
    if keeps > 0 {
        steps.push(format!("bringing back {keeps} the game made"));
    }
    if plan.ops.iter().any(|o| matches!(o, Op::User { .. })) {
        steps.push("writing the load order and INI settings".into());
    }
    crate::say(
        "enabling",
        &format!("Enabling \"{name}\": {}...", steps.join(", ")),
        json!({"place": places, "aside": asides, "kept": keeps}),
    );
    let journal = JournalRef {
        pack: name,
        ops: &plan.ops,
        legacy: false,
    };
    files::write_json(&game.dir().join("journal.json"), &journal)?;
    let (mut placed, mut aside) = (0, 0);
    for (i, op) in plan.ops.iter().enumerate() {
        crate::check_cancel()?;
        match op {
            Op::Dir { path } => fs::create_dir_all(game.root.join(path))?,
            Op::Aside { path } => {
                move_file(&game.root.join(path), &game.backup(path))?;
                aside += 1;
            }
            Op::Place {
                path,
                original,
                source,
                ..
            } => {
                let dest = game.root.join(path);
                if *original {
                    move_file(&dest, &game.backup(path))?;
                }
                link_or_copy(source, &dest)?;
                placed += 1;
            }
            Op::User {
                file,
                original,
                text,
                backup,
            } => {
                if *original {
                    files::write_atomic(&game.user_backup(backup, i), &fs::read(file)?)?;
                }
                files::write_atomic(file, text.as_bytes())?;
            }
            Op::Same { .. } => {}
            Op::Keep { path, source } => {
                if source.exists() {
                    move_file(source, &game.root.join(path))?;
                }
            }
        }
    }
    // Everything kept is in the game now (or was the pack's version anyway).
    if let Some(kept) = &plan.kept {
        if kept.exists() {
            fs::remove_dir_all(kept)?;
        }
    }
    files::write_atomic(&game.dir().join("loaded"), name.as_bytes())?;
    conflicts(plan);
    Ok(
        json!({"state": "loaded", "pack": name, "placed": placed, "set_aside": aside, "kept": keeps, "kept_yours": plan.conflicts}),
    )
}

/// Carries out an update in place. The combined journal is written first and `loaded` taken away: a
/// crash leaves an interrupted load, undone by the next command like any other.
fn apply(game: &Game, plan: &Plan, up: &Update, name: &str) -> Result<Value> {
    let count = |f: fn(&Step) -> bool| up.steps.iter().filter(|s| f(s)).count();
    let (puts, outs) = (
        count(|s| matches!(s, Step::Place { .. })),
        count(|s| matches!(s, Step::Remove { .. } | Step::Restore { .. })),
    );
    crate::say(
        "updating",
        &format!("Updating \"{name}\" in place: putting in {puts} files, taking out {outs}..."),
        json!({"place": puts, "remove": outs}),
    );
    let journal = game.dir().join("journal.json");
    let combined = JournalRef {
        pack: name,
        ops: &up.combined,
        legacy: up.legacy,
    };
    files::write_json(&journal, &combined)?;
    fs::remove_file(game.dir().join("loaded"))?;
    for step in &up.steps {
        crate::check_cancel()?;
        match step {
            Step::Dir { path } => fs::create_dir_all(game.root.join(path))?,
            Step::Remove { path } => remove(&game.root.join(path))?,
            Step::Restore { path } => {
                if game.backup(path).exists() {
                    move_file(&game.backup(path), &game.root.join(path))?;
                }
            }
            Step::Backup { path } => move_file(&game.root.join(path), &game.backup(path))?,
            Step::Place { path, source, .. } => {
                let dest = game.root.join(path);
                remove(&dest)?;
                link_or_copy(source, &dest)?;
            }
            Step::User { file, text, save } => {
                if let Some(save) = save {
                    files::write_atomic(save, &fs::read(file)?)?;
                }
                files::write_atomic(file, text.as_bytes())?;
            }
            Step::UserBack { file, from } => match from {
                Some(b) if b.is_file() => files::write_atomic(file, &fs::read(b)?)?,
                Some(_) => {}
                None => remove(file)?,
            },
        }
    }
    let done = JournalRef {
        pack: name,
        ops: &plan.ops,
        legacy: up.legacy,
    };
    files::write_json(&journal, &done)?;
    files::write_atomic(&game.dir().join("loaded"), name.as_bytes())?;
    conflicts(plan);
    Ok(
        json!({"state": "loaded", "pack": name, "updated": puts, "removed": outs, "kept_yours": plan.conflicts}),
    )
}

/// Tells the hash cache what a load or update just wrote from the store, so the next plan (an update
/// months later, 175,000 files) reads none of it again.
pub fn remember(game: &Game, plan: &Plan, cache: &mut hash::Cache) -> Result<()> {
    let written = |path: &str, source: &Path, hash: &Option<String>| match hash {
        Some(h) if object_hash(source).as_ref() == Some(h) => {
            Some((game.root.join(path), h.clone()))
        }
        _ => None,
    };
    let files: Vec<(PathBuf, String)> = match &plan.update {
        Some(up) => up
            .steps
            .iter()
            .filter_map(|s| match s {
                Step::Place { path, source, hash } => written(path, source, hash),
                _ => None,
            })
            .collect(),
        None => plan
            .ops
            .iter()
            .filter_map(|o| match o {
                Op::Place {
                    path, source, hash, ..
                } => written(path, source, hash),
                _ => None,
            })
            .collect(),
    };
    cache.remember(files)
}

/// Before an unload: what the player and the game made while the pack was on goes to `kept/<pack>/`.
/// A config the pack placed counts as changed when it holds none of the hashes placed there; a `Data/`
/// file as the game's when no op names it (a set-aside path only once its own file is in the backup,
/// so a load cut short before its asides ran keeps nothing of the friend's). Returns the paths kept.
fn keep_back(game: &Game, journal: &Journal) -> Result<Vec<String>> {
    struct Placed<'a> {
        path: &'a str,
        original: bool,
        hashes: Vec<&'a str>,
        last: Option<&'a str>,
    }
    let dir = game.kept(&journal.pack);
    let mut placed: HashMap<String, Placed> = HashMap::new();
    let mut asides: HashMap<String, &str> = HashMap::new();
    let mut sames: HashSet<String> = HashSet::new();
    for op in &journal.ops {
        match op {
            Op::Place {
                path,
                original,
                hash,
                ..
            } => {
                let p = placed.entry(fold(path)).or_insert(Placed {
                    path,
                    original: false,
                    hashes: vec![],
                    last: None,
                });
                p.path = path;
                p.original |= *original;
                if let Some(h) = hash {
                    p.hashes.push(h);
                    p.last = Some(h);
                }
            }
            Op::Aside { path } => {
                asides.insert(fold(path), path);
            }
            Op::Same { path } => {
                sames.insert(fold(path));
            }
            _ => {}
        }
    }
    let mut kept: Kept = files::read_json(&dir.join("kept.json")).unwrap_or_default();
    kept.pack = journal.pack.clone();
    let mut swept = vec![];
    for p in placed.values() {
        let dest = game.root.join(p.path);
        let (Some(last), true) = (p.last, is_config(p.path) && dest.is_file()) else {
            continue;
        };
        // The friend's own file, never moved to the backup: still theirs, unload leaves it.
        if p.original && !game.backup(p.path).exists() {
            continue;
        }
        if p.hashes.contains(&hash::file(&dest)?.1.as_str()) {
            continue;
        }
        move_file(&dest, &dir.join("files").join(p.path))?;
        kept.configs.insert(p.path.to_owned(), last.to_owned());
        let new = format!("{}{NEW}", p.path);
        if placed.contains_key(&fold(&new)) && game.root.join(&new).is_file() {
            kept.pending.insert(p.path.to_owned());
        } else {
            kept.pending.remove(p.path);
        }
        swept.push(p.path.to_owned());
    }
    if let Some(data) = files::find(&game.root, "Data") {
        let top = data.file_name().unwrap_or_default().to_string_lossy();
        for (rel, file) in files::walk(&data)? {
            let rel = format!("{top}/{rel}");
            let key = fold(&rel);
            // Licensed files are never the game's output; v0.10 named no file the friend had.
            if rules::stays(&rel)
                || rules::protected(&rel)
                || journal.legacy
                || placed.contains_key(&key)
                || sames.contains(&key)
            {
                continue;
            }
            if asides.get(&key).is_some_and(|a| !game.backup(a).exists()) {
                continue;
            }
            move_file(&file, &dir.join("files").join(&rel))?;
            swept.push(rel);
        }
    }
    if !swept.is_empty() {
        files::write_json(&dir.join("kept.json"), &kept)?;
        crate::say(
            "keeping",
            &format!(
                "Keeping {} files you changed or the game made for the next time this pack is on.",
                swept.len()
            ),
            json!({"kept": swept.len()}),
        );
    }
    Ok(swept)
}

/// Takes a loaded or half-loaded pack out, putting back everything of the friend's.
pub fn unload(game: &Game) -> Result<Value> {
    let Some(journal) = game.journal()? else {
        return Ok(json!({"state": "clean"}));
    };
    let ops = &journal.ops;
    let back = ops
        .iter()
        .filter(|o| matches!(o, Op::Aside { .. } | Op::Place { original: true, .. }))
        .count();
    let name = fs::read_to_string(game.dir().join("loaded"))
        .map(|n| format!(" \"{n}\""))
        .unwrap_or_else(|_| " an enable that was cut short".into());
    crate::say(
        "disabling",
        &format!(
            "Taking out{name}: removing its files, putting back {back} of yours and your load order and INI settings..."
        ),
        json!({"restore": back}),
    );
    // An old journal cut short has no pack name: nothing the game made can be there yet.
    let swept = if journal.pack.is_empty() {
        vec![]
    } else {
        keep_back(game, &journal)?
    };
    for (i, op) in ops.iter().enumerate().rev() {
        match op {
            Op::Place {
                path,
                original,
                source,
                ..
            } => {
                let (dest, backup) = (game.root.join(path), game.backup(path));
                // A licensed file an update of v0.11.0-0.11.3 adopted in place is the friend's own.
                if !*original && rules::protected(path) && *source == dest {
                    continue;
                }
                // An original with no backup was never moved: it is still in place.
                if !*original || backup.exists() {
                    let _ = fs::remove_file(&dest);
                }
                if backup.exists() {
                    fs::rename(&backup, &dest)?;
                }
            }
            Op::Aside { path } => {
                if game.backup(path).exists() {
                    move_file(&game.backup(path), &game.root.join(path))?;
                }
            }
            Op::Dir { path } => {
                let _ = fs::remove_dir(game.root.join(path));
            }
            Op::User {
                file,
                original,
                backup,
                ..
            } => match (*original, game.user_backup(backup, i)) {
                (true, b) if b.is_file() => files::write_atomic(file, &fs::read(b)?)?,
                (true, _) => {}
                (false, _) => {
                    let _ = fs::remove_file(file);
                }
            },
            // The sweep took kept files out already; a same file is the friend's.
            Op::Same { .. } | Op::Keep { .. } => {}
        }
    }
    // Folders the game made for what was kept, empty now (never Data/ itself or the game root).
    for rel in &swept {
        let mut dir = Path::new(rel).parent();
        while let Some(d) = dir {
            if d.components().count() < 2 || fs::remove_dir(game.root.join(d)).is_err() {
                break;
            }
            dir = d.parent();
        }
    }
    // Our folder goes, except what was kept for this pack's next load (and other packs').
    for entry in fs::read_dir(game.dir())? {
        let path = entry?.path();
        if path.file_name().is_some_and(|n| n == "kept") {
            continue;
        }
        if path.is_dir() {
            fs::remove_dir_all(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
    }
    if !journal.pack.is_empty() {
        let _ = fs::remove_dir(game.kept(&journal.pack));
    }
    let _ = fs::remove_dir(game.dir().join("kept"));
    let _ = fs::remove_dir(game.dir());
    Ok(json!({"state": "clean", "restored": ops.len(), "kept": swept.len()}))
}
