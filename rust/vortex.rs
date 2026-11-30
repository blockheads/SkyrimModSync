//! A game folder Vortex deployed, converted into a pack. Vortex already ran the installers, the conflict
//! rules and the load order; sms only matches each finished file, by BLAKE3, to a member of a downloaded
//! archive (installers rename and move files, never change their bytes). Files no archive holds are the
//! host's only when the host lists them; deployed files that differ from every member are reviewed.
use crate::{
    archive,
    files::{self, fold},
    hash,
    host::Host,
    ini,
    pack::{self, Archive, Entry, From, Origin, Pack},
    peer::Published,
    rules, Error, Result,
};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    io::Read,
    path::{Path, PathBuf},
    time::{Instant, UNIX_EPOCH},
};

/// What `sms host vortex` reads.
#[derive(Clone, Debug, Default)]
pub struct Options {
    /// The game folder Vortex deployed into.
    pub game: PathBuf,
    /// Vortex's staging folder (one folder per mod): names the archive each mod came from.
    pub mods: Option<PathBuf>,
    /// Vortex's downloads: the archives.
    pub downloads: PathBuf,
    /// AppData/Local/Skyrim Special Edition (Plugins.txt, loadorder.txt).
    pub local: PathBuf,
    /// Documents/My Games/Skyrim Special Edition (the INIs as they are now).
    pub documents: PathBuf,
    /// The INIs from before the mods: only keys that differ are shared.
    pub ini_before: Option<PathBuf>,
    /// Nexus collection manifests (collection.json): an archive's MD5 → its Nexus mod and file.
    pub collections: Vec<PathBuf>,
    /// Paths or patterns (`*`, `?`) of files the host sends itself, one per line.
    pub host_files: Option<PathBuf>,
    /// Mod archives (files relative to Data/) put on top of the Vortex install: the host sends them.
    pub add: Vec<PathBuf>,
    pub name: Option<String>,
    /// The archive index and hash cache.
    pub work: PathBuf,
    /// Archives read at once (each holds at most one 256 MB RAR member in memory).
    pub threads: usize,
}

/// One archive as indexed: remembered by name, size and modification time.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Indexed {
    pub name: String,
    pub size: u64,
    pub modified: u128,
    /// BLAKE3 of the whole archive (the pack's archive id).
    pub hash: String,
    pub md5: String,
    pub members: Vec<archive::Member>,
    /// Why it could not be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

fn stamp(path: &Path) -> Result<(u64, u128)> {
    let m = std::fs::metadata(path)?;
    let t = m
        .modified()?
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Ok((m.len(), t))
}

/// BLAKE3 and MD5 of a file in one read.
fn digests(path: &Path) -> Result<(String, String)> {
    use md5::Digest;
    let mut f = std::fs::File::open(path)?;
    let (mut b, mut m) = (blake3::Hasher::new(), md5::Md5::new());
    let mut buf = vec![0; 1 << 20];
    loop {
        crate::check_cancel()?;
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        b.update(&buf[..n]);
        m.update(&buf[..n]);
    }
    let md5: String = m.finalize().iter().map(|x| format!("{x:02x}")).collect();
    Ok((b.finalize().to_hex().to_string(), md5))
}

fn index_one(path: &Path, name: &str) -> Result<Indexed> {
    let (size, modified) = stamp(path)?;
    let (hash, md5) = digests(path)?;
    let listed = std::panic::catch_unwind(|| archive::members(path))
        .unwrap_or_else(|_| Err(Error::new("invalid_archive", "the reader crashed")));
    let (members, error) = match listed {
        Ok(m) => (m, None),
        Err(e) if e.code == "cancelled" => return Err(e),
        Err(e) => (vec![], Some(e.message)),
    };
    Ok(Indexed {
        name: name.to_owned(),
        size,
        modified,
        hash,
        md5,
        members,
        error,
    })
}

/// Every archive in `downloads`, each listed (members by BLAKE3) once: `work/archives/<name>.json`
/// stays valid while the archive's size and time do. Biggest first, `threads` at a time; members are
/// streamed (a solid 7z in one pass), nothing is unpacked to disk except RAR members over 256 MB.
pub fn index(downloads: &Path, work: &Path, threads: usize) -> Result<Vec<Indexed>> {
    let dir = work.join("archives");
    std::fs::create_dir_all(&dir)?;
    let mut all: Vec<(String, PathBuf, u64)> = vec![];
    for e in std::fs::read_dir(downloads)? {
        let e = e?;
        let name = e.file_name().to_string_lossy().into_owned();
        let n = fold(&name);
        if e.file_type()?.is_file() && [".zip", ".7z", ".rar"].iter().any(|x| n.ends_with(x)) {
            all.push((name, e.path(), e.metadata()?.len()));
        }
    }
    all.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)));
    let cached = |name: &str, path: &Path| -> Option<Indexed> {
        let i: Indexed = files::read_json(&dir.join(format!("{name}.json"))).ok()?;
        let (size, modified) = stamp(path).ok()?;
        (i.size == size && i.modified == modified).then_some(i)
    };
    let todo: Vec<&(String, PathBuf, u64)> = all
        .iter()
        // One that failed is read again (a newer sms may read it).
        .filter(|(n, p, _)| cached(n, p).is_none_or(|i| i.error.is_some()))
        .collect();
    let bytes: u64 = todo.iter().map(|t| t.2).sum();
    if !todo.is_empty() {
        crate::say(
            "indexing",
            &format!(
                "Listing {} of {} archives ({}), only the first time",
                todo.len(),
                all.len(),
                crate::size(bytes)
            ),
            json!({"archives": todo.len(), "bytes": bytes}),
        );
    }
    let meter = (bytes > 0).then(|| crate::Meter::new("Listing archives", bytes));
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads.max(1))
        .build()
        .map_err(|e| Error::new("crashed", e.to_string()))?;
    pool.install(|| {
        todo.par_iter()
            .with_max_len(1)
            .map(|(name, path, size)| {
                let i = index_one(path, name)?;
                files::write_json(&dir.join(format!("{name}.json")), &i)?;
                if let Some(m) = &meter {
                    m.add(*size);
                }
                Ok(())
            })
            .collect::<Result<Vec<()>>>()
    })?;
    if let Some(m) = &meter {
        m.finish();
    }
    all.iter()
        .map(|(n, p, _)| {
            cached(n, p).ok_or_else(|| Error::new("io_error", format!("{n}: index missing")))
        })
        .collect()
}

/// Nexus ids by archive MD5, from collection manifests; `direct` sources by MD5 too, as URLs.
fn origins(collections: &[PathBuf]) -> Result<HashMap<String, Origin>> {
    let mut out = HashMap::new();
    for c in collections {
        let v: Value = files::read_json(c)?;
        let game = v["info"]["domainName"]
            .as_str()
            .unwrap_or("skyrimspecialedition")
            .to_owned();
        for m in v["mods"].as_array().into_iter().flatten() {
            let s = &m["source"];
            let Some(md5) = s["md5"].as_str() else {
                continue;
            };
            let origin = match s["type"].as_str() {
                Some("nexus") => match (s["modId"].as_u64(), s["fileId"].as_u64()) {
                    (Some(r#mod), Some(file)) => Origin::Nexus {
                        game: m["domainName"].as_str().unwrap_or(&game).to_owned(),
                        r#mod,
                        file,
                    },
                    _ => continue,
                },
                Some("direct") => match s["url"].as_str() {
                    Some(url) => Origin::Url {
                        url: url.to_owned(),
                    },
                    None => continue,
                },
                _ => continue,
            };
            out.insert(md5.to_ascii_lowercase(), origin);
        }
    }
    Ok(out)
}

/// Vortex's deployment manifests: folded game path → the mod folder it came from.
fn manifests(game: &Path) -> Result<HashMap<String, String>> {
    let mut out = HashMap::new();
    for (dir, prefix) in [(game.join("Data"), "Data/"), (game.to_path_buf(), "")] {
        for e in std::fs::read_dir(&dir)? {
            let e = e?;
            let n = fold(&e.file_name().to_string_lossy());
            if !(n.starts_with("vortex.deployment") && n.ends_with(".json")) {
                continue;
            }
            let v: Value = files::read_json(&e.path())?;
            for f in v["files"].as_array().into_iter().flatten() {
                if let (Some(rel), Some(source)) = (f["relPath"].as_str(), f["source"].as_str()) {
                    let rel = rel.replace('\\', "/");
                    out.insert(fold(&format!("{prefix}{rel}")), source.to_owned());
                }
            }
        }
    }
    Ok(out)
}

/// A host-files pattern: `*` any run of characters (`/` too), `?` one; without case.
pub fn matches(pattern: &str, path: &str) -> bool {
    fn go(p: &[char], s: &[char]) -> bool {
        match p.split_first() {
            None => s.is_empty(),
            Some(('*', rest)) => (0..=s.len()).any(|i| go(rest, &s[i..])),
            Some(('?', rest)) => !s.is_empty() && go(rest, &s[1..]),
            Some((c, rest)) => s.first() == Some(c) && go(rest, &s[1..]),
        }
    }
    let p: Vec<char> = fold(&pattern.replace('\\', "/")).chars().collect();
    let s: Vec<char> = fold(path).chars().collect();
    go(&p, &s)
}

fn vortex_file(path: &str) -> bool {
    let n = fold(path);
    let name = n.rsplit('/').next().unwrap_or(&n);
    name == "__folder_managed_by_vortex"
        || (name.starts_with("vortex.deployment") && name.ends_with(".json"))
}

/// The INI keys the mods changed (current vs before), minus the player's own: (shared, excluded).
pub fn ini_changes(before: &Path, now: &Path) -> Result<(pack::Ini, Vec<String>)> {
    let mut shared = pack::Ini::new();
    let mut excluded = vec![];
    for name in rules::DOCUMENTS {
        let read = |dir: &Path| -> Result<ini::Sections> {
            Ok(match files::find(dir, name) {
                Some(p) => ini::parse(&String::from_utf8_lossy(&std::fs::read(p)?)),
                None => ini::Sections::new(),
            })
        };
        let (old, new) = (read(before)?, read(now)?);
        let old_value = |s: &str, k: &str| {
            old.iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(s))
                .and_then(|(_, keys)| keys.iter().find(|(n, _)| n.eq_ignore_ascii_case(k)))
                .map(|(_, v)| v.clone())
        };
        for (section, keys) in &new {
            for (key, value) in keys {
                if old_value(section, key).as_deref() == Some(value.as_str()) {
                    continue;
                }
                let label = format!("{name} [{section}] {key}={value}");
                if section.is_empty() || personal(name, section, key) {
                    excluded.push(label);
                    continue;
                }
                shared
                    .entry(name.to_owned())
                    .or_default()
                    .entry(section.clone())
                    .or_default()
                    .insert(key.clone(), value.clone());
            }
        }
        // A key the mods took out cannot be shared (a pack only sets keys): reported.
        for (section, keys) in &old {
            for (key, value) in keys {
                let gone = !new.iter().any(|(s, k)| {
                    s.eq_ignore_ascii_case(section) && k.keys().any(|n| n.eq_ignore_ascii_case(key))
                });
                if gone {
                    excluded.push(format!("{name} [{section}] {key}={value} (removed)"));
                }
            }
        }
    }
    Ok((shared, excluded))
}

/// The player's own INI settings: the screen, quality and controls (`ini::personal`), volumes, account
/// and store state.
fn personal(file: &str, section: &str, key: &str) -> bool {
    let (s, k) = (fold(section), fold(key));
    ini::personal(file, section)
        || ["audiomenu", "bethesda.net", "creationsmenu"].contains(&s.as_str())
        || [
            "bfreebiesseen",
            "bupsellowned",
            "uimarketplaceupdatedhash",
            "busekinect",
            "slanguage",
            "bfull screen",
            "bborderless",
            "isize w",
            "isize h",
            "ilocation x",
            "ilocation y",
        ]
        .contains(&k.as_str())
}

/// One deployed file the converter could not take as is.
#[derive(Clone, Debug, Serialize)]
pub struct Review {
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub size: u64,
    pub hash: String,
    /// "archive_version" (the pack names the archive's version), "no_archive_version",
    /// "ambiguous" (several members at this path differ), "no_archive" (no archive for its mod).
    pub outcome: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archive: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub member: Option<String>,
}

/// What the conversion found, for the host to review.
#[derive(Debug, Default, Serialize)]
pub struct Report {
    pub matched: usize,
    pub matched_bytes: u64,
    /// Matched files Vortex's manifests don't name (placed by hand), by folder.
    pub matched_unmanaged: BTreeMap<String, usize>,
    pub base: usize,
    /// Licensed files a mod deployed over (the pack names them as base; the host sends the BSAs/cc ones).
    pub base_from_mods: Vec<String>,
    pub host_listed: Vec<String>,
    /// Files of the archives put on top (`add`).
    pub added: Vec<String>,
    /// Host-file patterns that named nothing.
    pub host_patterns_unused: Vec<String>,
    /// Skipped files: reason → folder → count.
    pub skipped: BTreeMap<String, BTreeMap<String, usize>>,
    pub skipped_total: usize,
    pub differs: Vec<Review>,
    pub unreadable_archives: Vec<Value>,
    /// Archives the pack uses without Nexus ids or URL: their files come from the host.
    pub archives_without_ids: Vec<Value>,
    /// Archives in the downloads the pack does not use.
    pub archives_unused: usize,
    /// Mod folders in the manifests with no archive.
    pub mods_without_archive: Vec<String>,
    pub plugins_missing: Vec<String>,
    pub ini_shared: Vec<String>,
    pub ini_excluded: Vec<String>,
    pub runtime_swap: Value,
    /// Downgraded game files a friend on the Steam version gets as a patch: how many, and the
    /// patches' bytes against the files' own.
    pub patches: usize,
    pub patch_bytes: u64,
    pub patched_bytes: u64,
    pub seconds: BTreeMap<String, f64>,
}

fn folder_of(path: &str, depth: usize) -> String {
    let parts: Vec<&str> = path.split('/').collect();
    if parts.len() <= 1 {
        return "(game folder)".into();
    }
    parts[..(parts.len() - 1).min(depth)].join("/")
}

/// The downgraded game files of a game with Skyrim Runtime Swapper, copied to `keep` (the swapper
/// only has them in the game while Skyrim runs, or after its persistent downgrade): folded path -> the
/// copy. Each is checked against the swapper's manifest; a copy from an earlier run serves when the game
/// is back on its installed version. None without the swapper.
type Downgraded = HashMap<String, PathBuf>;
fn downgraded(game: &Path, keep: &Path) -> Result<Option<(Value, Downgraded)>> {
    use sha2::Digest;
    let Some(manifest) =
        files::find(game, "RuntimeSwap").and_then(|d| files::find(&d, "manifest.json"))
    else {
        return Ok(None);
    };
    let sha256 = |p: &Path| -> Result<String> {
        let mut h = sha2::Sha256::new();
        std::io::copy(&mut std::fs::File::open(p)?, &mut h)?;
        Ok(h.finalize().iter().map(|x| format!("{x:02x}")).collect())
    };
    let v: Value = files::read_json(&manifest)?;
    let mut states = BTreeMap::new();
    let mut copies = Downgraded::new();
    let mut lacking = vec![];
    for f in v["files"].as_array().into_iter().flatten() {
        let (Some(rel), Some(target)) = (f["path"].as_str(), f["targetSha256"].as_str()) else {
            continue;
        };
        if !rules::protected(rel) || f["sourceSha256"].as_str() == Some(target) {
            continue;
        }
        files::relative(rel)?;
        let copy = keep.join(rel);
        let in_game = match find_path(game, rel) {
            Some(p) if sha256(&p)? == target => Some(p),
            _ => None,
        };
        let state = if let Some(p) = in_game {
            if let Some(dir) = copy.parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::copy(&p, &copy)?;
            // The game may have closed (and the swapper restored the file) while it was read.
            if sha256(&copy)? == target {
                "downgraded"
            } else {
                "changed while copying"
            }
        } else if copy.is_file() && sha256(&copy)? == target {
            "downgraded (kept from an earlier run)"
        } else {
            "not downgraded"
        };
        if state.starts_with("downgraded") {
            copies.insert(fold(rel), copy);
        } else {
            lacking.push(rel.to_owned());
        }
        states.insert(rel.to_owned(), state.to_owned());
    }
    if !lacking.is_empty() {
        return Err(Error::new(
            "runtime_not_downgraded",
            format!(
                "This game uses Skyrim Runtime Swapper, and the pack needs its Skyrim {} files, which are only in the game while Skyrim runs: start Skyrim (stay in the main menu), run this again, then quit. Not downgraded now: {}.",
                v["targetVersion"].as_str().unwrap_or("downgraded"),
                lacking.join(", ")
            ),
        ));
    }
    Ok(Some((
        json!({
            "from": v["sourceVersion"],
            "to": v["targetVersion"],
            "files": states,
            "note": "The pack carries these downgraded files; the swapper itself stays out.",
        }),
        copies,
    )))
}

/// A patch from the game's own `rel` (the version Steam installs) to its downgraded copy `target`,
/// made once in `dir` and kept; where the game holds the downgraded file just now (Skyrim is
/// running), the patch kept from an earlier run. None where neither is to be had, the files are too
/// large, or a patch would save under a fifth.
fn patch_for(
    game: &Path,
    rel: &str,
    target: &Path,
    hash: &str,
    size: u64,
    dir: &Path,
) -> Result<Option<(PathBuf, crate::pack::Patch)>> {
    let (file, about) = (
        dir.join(format!("{hash}.zst")),
        dir.join(format!("{hash}.json")),
    );
    let kept = || -> Option<String> {
        let v: Value = files::read_json(&about).ok()?;
        file.is_file()
            .then(|| v["base"].as_str().map(str::to_owned))?
    };
    let own = find_path(game, rel).filter(|p| p.is_file());
    let own = match own {
        Some(p) => Some((crate::hash::file(&p)?, p)),
        None => None,
    };
    let base = match own {
        Some(((n, base), p)) if base != hash => {
            if n > crate::patch::LARGEST || size > crate::patch::LARGEST {
                return Ok(None);
            }
            if kept().as_deref() != Some(base.as_str()) {
                std::fs::create_dir_all(dir)?;
                crate::patch::make(&p, target, &file)?;
                files::write_atomic(&about, json!({"base": base}).to_string().as_bytes())?;
            }
            base
        }
        _ => match kept() {
            Some(base) => base,
            None => return Ok(None),
        },
    };
    let (n, patch) = crate::hash::file(&file)?;
    if n.saturating_mul(5) > size.saturating_mul(4) {
        return Ok(None);
    }
    Ok(Some((
        file,
        crate::pack::Patch {
            file: hash.to_owned(),
            base,
            hash: patch,
            size: n,
        },
    )))
}

/// A '/'-path under `root`, each part matched without case.
fn find_path(root: &Path, rel: &str) -> Option<PathBuf> {
    rel.split('/')
        .try_fold(root.to_path_buf(), |at, part| files::find(&at, part))
        .filter(|p| p.is_file())
}

/// A candidate archive member for a file: (archive index, member index).
type Hit = (u32, u32);

fn key(hex: &str) -> [u8; 32] {
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(hex.get(2 * i..2 * i + 2).unwrap_or("00"), 16).unwrap_or(0);
    }
    out
}

/// A member's path ends with the file's path inside its mod (Data/ or not): the same file of the mod.
fn same_place(member: &str, rel: &str) -> bool {
    let m = fold(member);
    let r = fold(rel);
    let r = r.strip_prefix("data/").unwrap_or(&r);
    let tail = |m: &str| m == r || m.ends_with(&format!("/{r}"));
    tail(&m) || tail(m.strip_prefix("data/").unwrap_or(&m))
}

/// Converts: the published pack (also written to `host`'s published.json) and the review.
pub fn convert(opts: &Options, host: &Host) -> Result<(Published, Report)> {
    let game = files::root(&opts.game)?;
    files::require(&game, "SkyrimSE.exe")?;
    let mut report = Report::default();
    let mut clock = Instant::now();
    let mut lap = |report: &mut Report, what: &str| {
        report
            .seconds
            .insert(what.to_owned(), clock.elapsed().as_secs_f64());
        clock = Instant::now();
    };

    let swapper = downgraded(&game, &host.dir.join("runtime"))?;
    let runtime = match swapper {
        Some((state, copies)) => {
            report.runtime_swap = state;
            Some(copies)
        }
        None => None,
    };

    let manifest = manifests(&game)?;
    let patterns = rules::lines(opts.host_files.as_deref())?;
    let mut used_patterns = vec![false; patterns.len()];

    // Every file of the game folder, sorted out before anything is read.
    enum Kind {
        Base,
        Host,
        Candidate,
    }
    let mut keep: Vec<(String, PathBuf, Kind)> = vec![];
    let skip = |report: &mut Report, reason: &str, rel: &str| {
        *report
            .skipped
            .entry(reason.to_owned())
            .or_default()
            .entry(folder_of(rel, 2))
            .or_default() += 1;
        report.skipped_total += 1;
    };
    for (rel, path) in files::walk(&game)? {
        let listed = patterns.iter().position(|p| matches(p, &rel));
        if let Some(i) = listed {
            used_patterns[i] = true;
        }
        if vortex_file(&rel) {
            skip(&mut report, "Vortex's own files", &rel);
        } else if runtime.is_some() && (rules::runtime_swapper(&rel) || fold(&rel) == "version.dll")
        {
            skip(
                &mut report,
                "Skyrim Runtime Swapper (the pack has the downgraded game instead)",
                &rel,
            );
        } else if rules::ignored(&rel) {
            skip(&mut report, "logs, saves, crash dumps, sms's state", &rel);
        } else if rules::stays(&rel) {
            skip(
                &mut report,
                "the game's own, each player's (rules::stays)",
                &rel,
            );
        } else if rules::protected(&rel) {
            if manifest.contains_key(&fold(&rel)) {
                report.base_from_mods.push(rel.clone());
            }
            // A downgraded game file: its kept copy is what the pack names and the host sends.
            let path = runtime
                .as_ref()
                .and_then(|r| r.get(&fold(&rel)).cloned())
                .unwrap_or(path);
            keep.push((rel, path, Kind::Base));
        } else if listed.is_some() {
            keep.push((rel, path, Kind::Host));
        } else if rules::executable(&rel) {
            skip(&mut report, "game executables (never in a pack)", &rel);
        } else {
            keep.push((rel, path, Kind::Candidate));
        }
    }
    report.host_patterns_unused = patterns
        .iter()
        .zip(&used_patterns)
        .filter(|(_, u)| !**u)
        .map(|(p, _)| p.clone())
        .collect();
    lap(&mut report, "walk");

    // The archives, listed once.
    let indexed = index(&opts.downloads, &opts.work, opts.threads)?;
    lap(&mut report, "index_archives");

    // The game's files, hashed once (remembered by path, size and time); 10,000 at a time so a cut
    // run keeps what it read.
    let mut cache = hash::Cache::open(&opts.work.join("hashes.json"));
    let paths: Vec<PathBuf> = keep.iter().map(|k| k.1.clone()).collect();
    let mut sums = Vec::with_capacity(paths.len());
    for chunk in paths.chunks(10_000) {
        sums.extend(cache.many(chunk)?);
    }
    drop(paths);
    lap(&mut report, "hash_game");

    // Member hash → where; archive ids by MD5.
    let ids = origins(&opts.collections)?;
    let mut by_hash: HashMap<[u8; 32], Vec<Hit>> = HashMap::new();
    for (a, i) in indexed.iter().enumerate() {
        match &i.error {
            Some(e) => report
                .unreadable_archives
                .push(json!({"archive": i.name, "size": i.size, "error": e})),
            None => {
                for (m, member) in i.members.iter().enumerate() {
                    by_hash
                        .entry(key(&member.hash))
                        .or_default()
                        .push((a as u32, m as u32));
                }
            }
        }
    }
    let origin_of = |a: usize| ids.get(&indexed[a].md5);

    // Each mod folder's own archive: the one that holds most of its files (its name breaks ties).
    let stem = |n: &str| fold(n.rsplit_once('.').map(|(s, _)| s).unwrap_or(n));
    let mut votes: HashMap<&str, HashMap<u32, usize>> = HashMap::new();
    for ((rel, _, kind), (_, h)) in keep.iter().zip(&sums) {
        let (Kind::Candidate, Some(source)) = (kind, manifest.get(&fold(rel))) else {
            continue;
        };
        let mut seen = HashSet::new();
        for (a, _) in by_hash.get(&key(h)).into_iter().flatten() {
            if seen.insert(*a) {
                *votes
                    .entry(source.as_str())
                    .or_default()
                    .entry(*a)
                    .or_default() += 1;
            }
        }
    }
    let mut primary: HashMap<&str, u32> = votes
        .iter()
        .filter_map(|(source, v)| {
            let best = v.iter().max_by(|x, y| {
                let named = |a: u32| stem(&indexed[a as usize].name) == fold(source);
                x.1.cmp(y.1)
                    .then(named(*x.0).cmp(&named(*y.0)))
                    .then(
                        indexed[*y.0 as usize]
                            .size
                            .cmp(&indexed[*x.0 as usize].size),
                    )
                    .then(
                        indexed[*y.0 as usize]
                            .name
                            .cmp(&indexed[*x.0 as usize].name),
                    )
            })?;
            Some((*source, *best.0))
        })
        .collect();
    let sources: BTreeSet<&str> = manifest.values().map(String::as_str).collect();
    // A mod none of whose files match (all edited): the archive named like its folder, if any.
    let by_stem: HashMap<String, u32> = indexed
        .iter()
        .enumerate()
        .filter(|(_, i)| i.error.is_none())
        .map(|(a, i)| (stem(&i.name), a as u32))
        .collect();
    for s in &sources {
        if !primary.contains_key(s) {
            if let Some(a) = by_stem.get(&fold(s)) {
                primary.insert(s, *a);
            }
        }
    }
    report.mods_without_archive = sources
        .iter()
        .filter(|s| !primary.contains_key(*s))
        .map(|s| s.to_string())
        .collect();

    // Each file to its source.
    let mut chosen: Vec<Entry> = vec![];
    let mut local: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut patches: Vec<crate::pack::Patch> = vec![];
    let mut members: BTreeMap<String, (PathBuf, String)> = BTreeMap::new();
    let mut used: BTreeMap<u32, usize> = BTreeMap::new();
    let mut take =
        |a: u32, m: u32, path: String, source: Option<&String>, chosen: &mut Vec<Entry>| {
            let i = &indexed[a as usize];
            let member = &i.members[m as usize];
            *used.entry(a).or_default() += 1;
            let from = match origin_of(a as usize) {
                Some(_) => From::Archive {
                    archive: i.hash.clone(),
                    member: member.name.clone(),
                },
                None => From::Host,
            };
            members
                .entry(member.hash.clone())
                .or_insert_with(|| (opts.downloads.join(&i.name), member.name.clone()));
            chosen.push(Entry {
                path,
                size: member.size,
                hash: member.hash.clone(),
                r#mod: source.cloned(),
                from,
            });
        };
    for ((rel, path, kind), (size, h)) in keep.into_iter().zip(sums) {
        let folded = fold(&rel);
        let source = manifest.get(&folded);
        match kind {
            Kind::Base => {
                if rules::host_sends(&rel) {
                    // A downgraded file: also as a patch from the version Steam installs, which
                    // is what the game folder holds while Skyrim is not running.
                    let kept = runtime.as_ref().is_some_and(|r| r.contains_key(&folded));
                    if let Some(p) = kept
                        .then(|| patch_for(&game, &rel, &path, &h, size, &host.dir.join("patches")))
                        .transpose()?
                        .flatten()
                    {
                        report.patches += 1;
                        report.patch_bytes += p.1.size;
                        report.patched_bytes += size;
                        local.insert(p.1.hash.clone(), p.0);
                        patches.push(p.1);
                    }
                    local.insert(h.clone(), path);
                }
                report.base += 1;
                chosen.push(Entry {
                    path: rel,
                    size,
                    hash: h,
                    r#mod: None,
                    from: From::Base,
                });
            }
            Kind::Host => {
                local.insert(h.clone(), path);
                report.host_listed.push(rel.clone());
                chosen.push(Entry {
                    path: rel,
                    size,
                    hash: h,
                    r#mod: source.cloned(),
                    from: From::Host,
                });
            }
            Kind::Candidate => {
                let own = source.and_then(|s| primary.get(s.as_str())).copied();
                let hits = by_hash.get(&key(&h)).map(Vec::as_slice).unwrap_or_default();
                // Archives with Nexus ids first, then the mod's own archive, then the smallest.
                let best = hits.iter().min_by_key(|(a, m)| {
                    let i = &indexed[*a as usize];
                    (
                        origin_of(*a as usize).is_none(),
                        Some(*a) != own,
                        !same_place(&i.members[*m as usize].name, &rel),
                        i.size,
                        &i.name,
                        *m,
                    )
                });
                if let Some((a, m)) = best {
                    report.matched += 1;
                    report.matched_bytes += size;
                    if source.is_none() {
                        *report
                            .matched_unmanaged
                            .entry(folder_of(&rel, 2))
                            .or_default() += 1;
                    }
                    take(*a, *m, rel, source, &mut chosen);
                    continue;
                }
                let Some(source) = source else {
                    skip(&mut report, "not deployed by Vortex, in no archive", &rel);
                    continue;
                };
                // Deployed by Vortex, but no archive has these bytes: the archive's version, if its
                // mod's archive has exactly one at this path.
                let mut review = Review {
                    path: rel.clone(),
                    source: Some(source.clone()),
                    size,
                    hash: h,
                    outcome: "no_archive",
                    archive: None,
                    member: None,
                };
                if let Some(a) = own {
                    let i = &indexed[a as usize];
                    let at: Vec<u32> = (0..i.members.len() as u32)
                        .filter(|m| same_place(&i.members[*m as usize].name, &rel))
                        .collect();
                    let versions: BTreeSet<&str> = at
                        .iter()
                        .map(|m| i.members[*m as usize].hash.as_str())
                        .collect();
                    review.archive = Some(i.name.clone());
                    review.outcome = match versions.len() {
                        0 => "no_archive_version",
                        1 => {
                            // The shortest such path: the least nested option folder.
                            let m = *at
                                .iter()
                                .min_by_key(|m| i.members[**m as usize].name.len())
                                .unwrap();
                            review.member = Some(i.members[m as usize].name.clone());
                            take(a, m, rel, Some(source), &mut chosen);
                            "archive_version"
                        }
                        _ => "ambiguous",
                    };
                }
                report.differs.push(review);
            }
        }
    }
    lap(&mut report, "match");

    // Archives: their ids; the ones without any are named in the review (their files come from the host).
    let mut archives = vec![];
    for (a, n) in &used {
        let i = &indexed[*a as usize];
        match origin_of(*a as usize) {
            Some(origin) => archives.push({
                // The archive itself too: a friend it fails to download for gets it whole.
                local.insert(i.hash.clone(), opts.downloads.join(&i.name));
                Archive {
                    hash: i.hash.clone(),
                    size: i.size,
                    name: i.name.clone(),
                    origin: origin.clone(),
                }
            }),
            None => report
                .archives_without_ids
                .push(json!({"archive": i.name, "md5": i.md5, "files": n})),
        }
    }
    report.archives_unused = indexed.len() - used.len();

    // Plugins and load order, as the game has them.
    let plugins_txt = files::find(&opts.local, "Plugins.txt").ok_or_else(|| {
        Error::new(
            "missing_file",
            format!("No Plugins.txt in {}.", opts.local.display()),
        )
    })?;
    let mut plugins = rules::lines(Some(&plugins_txt))?;
    let mut loadorder = match files::find(&opts.local, "loadorder.txt") {
        Some(p) => rules::lines(Some(&p))?,
        None => plugins
            .iter()
            .map(|p| p.trim_start_matches('*').to_owned())
            .collect(),
    };
    // Mod archives on top (a mod that is not in Vortex): their files win, their plugins load last,
    // and the host sends them.
    for extra in &opts.add {
        let archive = std::fs::canonicalize(extra)?;
        let label = archive
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned());
        for m in archive::members(&archive)? {
            let path = format!("Data/{}", m.name);
            files::relative(&path)?;
            if rules::ignored(&path) || rules::protected(&path) || rules::executable(&path) {
                continue;
            }
            chosen.retain(|e| fold(&e.path) != fold(&path));
            members.insert(m.hash.clone(), (archive.clone(), m.name.clone()));
            let plugin = !m.name.contains('/') && rules::plugin_name(&m.name).is_ok();
            if plugin && !loadorder.iter().any(|p| fold(p) == fold(&m.name)) {
                plugins.retain(|p| fold(p.trim_start_matches('*')) != fold(&m.name));
                plugins.push(format!("*{}", m.name));
                loadorder.push(m.name.clone());
            }
            report.added.push(path.clone());
            chosen.push(Entry {
                path,
                size: m.size,
                hash: m.hash,
                r#mod: label.clone(),
                from: From::Host,
            });
        }
    }
    let present: HashSet<String> = chosen
        .iter()
        .filter_map(|e| e.path.strip_prefix("Data/").map(fold))
        .collect();
    for p in plugins
        .iter()
        .map(|p| p.trim_start_matches('*'))
        .chain(loadorder.iter().map(String::as_str))
    {
        rules::plugin_name(p)?;
        if !present.contains(&fold(p)) && !report.plugins_missing.iter().any(|q| fold(q) == fold(p))
        {
            report.plugins_missing.push(p.to_owned());
        }
    }

    // Shared INI settings: only what the mods changed.
    let ini = match &opts.ini_before {
        Some(before) => {
            let (shared, excluded) = ini_changes(before, &opts.documents)?;
            for (f, sections) in &shared {
                for (s, keys) in sections {
                    for (k, v) in keys {
                        report.ini_shared.push(format!("{f} [{s}] {k}={v}"));
                    }
                }
            }
            report.ini_excluded = excluded;
            shared
        }
        None => pack::Ini::new(),
    };

    let name = opts.name.clone().unwrap_or_else(|| {
        opts.collections
            .first()
            .and_then(|c| files::read_json::<Value>(c).ok())
            .and_then(|v| v["info"]["name"].as_str().map(str::to_owned))
            .unwrap_or_else(|| "Vortex pack".into())
    });
    chosen.sort_by(|a, b| a.path.cmp(&b.path));
    let pack = Pack {
        schema: pack::SCHEMA,
        name,
        host: host.key()?.public().to_string(),
        plugins,
        loadorder,
        ini,
        archives,
        files: chosen,
        reports: vec![],
        patches,
    };
    pack.validate()?;
    let wanted: HashSet<&str> = pack.files.iter().map(|e| e.hash.as_str()).collect();
    members.retain(|h, _| wanted.contains(h.as_str()));
    let published = Published {
        pack,
        local,
        members,
        extracted: host.dir.join("cache/extracted"),
    };
    lap(&mut report, "pack");
    Ok((published, report))
}

/// `sms host vortex`: converts, writes published.json (what `sms host --published` serves) and
/// `output`, and returns the review.
pub fn run(opts: &Options, host: &Host, output: Option<&Path>) -> Result<Value> {
    let (published, mut report) = convert(opts, host)?;
    let start = Instant::now();
    files::write_json(&host.dir.join("published.json"), &published)?;
    if let Some(out) = output {
        crate::pack::write(out, &published.pack)?;
    }
    report
        .seconds
        .insert("write".into(), start.elapsed().as_secs_f64());
    files::write_json(&opts.work.join("review.json"), &report)?;
    let pack = &published.pack;
    let by_outcome = |o: &str| report.differs.iter().filter(|r| r.outcome == o).count();
    Ok(json!({
        "state": "converted",
        "pack": pack.name,
        "pack_file": output,
        "pack_gz_bytes": crate::pack::encode(&published.pack)?.len(),
        "files": pack.files.len(),
        "bytes": pack.bytes(),
        "archives": pack.archives.len(),
        "plugins": pack.plugins.len(),
        "from_host": pack.files.iter().filter(|e| e.from == From::Host).count(),
        "review_file": opts.work.join("review.json"),
        "differs": {
            "archive_version": by_outcome("archive_version"),
            "no_archive_version": by_outcome("no_archive_version"),
            "ambiguous": by_outcome("ambiguous"),
            "no_archive": by_outcome("no_archive"),
        },
        "review": report,
    }))
}
