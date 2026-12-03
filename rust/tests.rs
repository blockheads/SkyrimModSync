//! Whole flows on fake games: a host publishes a mod list (a fake Nexus and GitHub serve its archives),
//! a friend syncs it (from those, or from the host over a local iroh connection), loads, unloads.
use crate::{
    deploy::{self, Game},
    host::Host,
    net::Net,
    pack::{Entry, From, Origin, Pack},
    peer,
    store::Store,
    sync,
};
use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead, BufReader, Write},
    net::{SocketAddr, TcpListener, UdpSocket},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc, Arc, Mutex,
    },
};

fn write(root: &Path, rel: &str, bytes: &[u8]) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, bytes).unwrap();
}

fn zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut z = zip::ZipWriter::new(std::io::Cursor::new(vec![]));
    for (n, b) in entries {
        z.start_file(*n, zip::write::SimpleFileOptions::default())
            .unwrap();
        z.write_all(b).unwrap();
    }
    z.finish().unwrap().into_inner()
}

/// Every file under the folders: relative path -> bytes.
fn tree(roots: &[&Path]) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    for (i, r) in roots.iter().enumerate() {
        for (rel, path) in crate::files::walk(r).unwrap() {
            out.insert(format!("{i}:{rel}"), fs::read(path).unwrap());
        }
    }
    out
}

/// A fake Nexus and GitHub on plain HTTP. Nexus mod 100 file 200 is A.zip; fake/skse's newest release
/// has skse.zip; fake/pack's has pack.json (whatever the test puts in `pack`).
fn fake_api(pack: Arc<Mutex<Vec<u8>>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let a = zip(&[
        ("A.esp", b"a-plugin"),
        ("textures/shared.dds", b"from-a"),
        ("fomod/info.xml", b"x"),
    ]);
    let skse = zip(&[
        ("skse64_2/skse64_loader.exe", b"loader"),
        ("skse64_2/Data/Scripts/a.pex", b"script"),
        ("skse64_2/src/x.cpp", b"source"),
    ]);
    let b = base.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { continue };
            let mut reader = BufReader::new(s.try_clone().unwrap());
            let mut first = String::new();
            reader.read_line(&mut first).unwrap();
            let (mut line, mut free, mut token, mut length) = (String::new(), false, false, 0);
            while reader.read_line(&mut line).unwrap() > 2 {
                let lower = line.to_lowercase();
                free |= lower.starts_with("apikey: free");
                token |= lower.starts_with("authorization: bearer gh-token");
                if let Some(n) = lower.strip_prefix("content-length:") {
                    length = n.trim().parse().unwrap();
                }
                line.clear();
            }
            let mut body = vec![0; length];
            std::io::Read::read_exact(&mut reader, &mut body).unwrap();
            let method = first.split_whitespace().next().unwrap_or("").to_owned();
            // A gist save: its pack.json becomes what /gists/abc123 serves.
            let save = || {
                let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(v["public"], false);
                *pack.lock().unwrap() = v["files"]["pack.json"]["content"]
                    .as_str()
                    .unwrap()
                    .as_bytes()
                    .to_vec();
                ("200 OK", br#"{"id":"abc123"}"#.to_vec())
            };
            let release = |name: &str| {
                format!(r#"[{{"draft":false,"assets":[{{"name":"notes.txt"}},{{"name":"{name}","browser_download_url":"{b}/dl/{name}"}}]}}]"#).into_bytes()
            };
            let path = first.split_whitespace().nth(1).unwrap_or("");
            let (status, body): (&str, Vec<u8>) = match path {
                "/gists" | "/gists/abc123" if method != "GET" && !token => {
                    ("401 Unauthorized", b"{}".to_vec())
                }
                "/gists" if method == "POST" => save(),
                "/gists/abc123" if method == "PATCH" => save(),
                "/gists/gone" if method == "PATCH" => ("404 Not Found", b"{}".to_vec()),
                "/v1/games/skyrimspecialedition/mods/100/files/200/download_link.json" if free => {
                    ("403 Forbidden", b"{}".to_vec())
                }
                "/v1/games/skyrimspecialedition/mods/100/files/200.json" => {
                    ("200 OK", br#"{"file_name":"A-100-1-0.zip"}"#.to_vec())
                }
                "/v1/games/skyrimspecialedition/mods/100/files/200/download_link.json" => (
                    "200 OK",
                    format!(r#"[{{"URI":"{b}/dl/A.zip"}}]"#).into_bytes(),
                ),
                "/v1/games/skyrimspecialedition/mods/100.json" => {
                    ("200 OK", br#"{"name":"Mod A"}"#.to_vec())
                }
                "/repos/fake/skse/releases?per_page=10" => ("200 OK", release("skse.zip")),
                "/repos/fake/pack/releases?per_page=10" => ("200 OK", release("pack.json")),
                "/dl/A.zip" => ("200 OK", a.clone()),
                "/dl/skse.zip" => ("200 OK", skse.clone()),
                "/dl/pack.json" => ("200 OK", pack.lock().unwrap().clone()),
                "/gists/abc123" => (
                    "200 OK",
                    format!(r#"{{"files":{{"pack.json":{{"raw_url":"{b}/dl/pack.json"}}}}}}"#)
                        .into_bytes(),
                ),
                _ => ("404 Not Found", b"{}".to_vec()),
            };
            let _ = write!(
                s,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = s.write_all(&body);
        }
    });
    base
}

const LIST: &str = r#"{
  "name": "Test",
  "mods": [
    { "name": "SKSE", "github": { "repo": "fake/skse" }, "folder": "skse64_2", "root": ["skse64_loader.exe"] },
    { "name": "A", "nexus": { "mod": 100, "file": 200 } },
    { "name": "B", "local": "B", "root": ["d3dx9_42.dll"] }
  ],
  "plugins": ["A.esp", "B.esp"],
  "ini": { "Skyrim.ini": { "General": { "uGridsToLoad": "5" } } }
}"#;

/// A host (its game with private files that must never be shared, a mod list) and a friend's game.
struct World {
    _dir: tempfile::TempDir,
    root: PathBuf,
    host: Host,
    api: String,
    pack: Arc<Mutex<Vec<u8>>>,
    friend: Game,
}

fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    write(&root, "game/SkyrimSE.exe", b"exe");
    write(&root, "game/Data/Skyrim.esm", b"esm");
    for p in [
        "game/SkyrimSE_1.7.104.exe",
        "game/Data/HandInstalled.esp",
        "game/Data/SKSE/Plugins/logs/x.log",
    ] {
        write(&root, p, b"private");
    }
    write(&root, "list/modlist.json", LIST.as_bytes());
    write(&root, "list/B/B.esp", b"b-plugin");
    write(&root, "list/B/textures/shared.dds", b"from-b");
    write(&root, "list/B/d3dx9_42.dll", b"root-file");
    let f = root.join("friend");
    write(&f, "game/SkyrimSE.exe", b"exe");
    write(&f, "game/Data/Skyrim.esm", b"esm");
    write(&f, "game/Data/Friend.esp", b"mine");
    write(&f, "game/Data/Textures/shared.dds", b"friend's");
    write(&f, "game/SkyrimSELauncher.exe", b"bethesda");
    write(
        &f,
        "game/Skyrim_Default.ini",
        b"[General]\nsLanguage=ENGLISH\n",
    );
    write(&f, "local/Plugins.txt", b"*Friend.esp\n");
    write(
        &f,
        "docs/Skyrim.ini",
        b"[General]\nuGridsToLoad=9\nsLanguage=ENGLISH\n",
    );
    write(&f, "docs/SkyrimPrefs.ini", b"[Display]\niSize W=1920\n");
    let friend = Game {
        root: f.join("game"),
        local: f.join("local"),
        documents: f.join("docs"),
        keep_yours: vec![],
    };
    let pack = Arc::new(Mutex::new(vec![]));
    let api = fake_api(pack.clone());
    World {
        _dir: dir,
        host: Host {
            dir: root.join("host"),
        },
        root,
        api,
        pack,
        friend,
    }
}

impl World {
    fn net(&self, key: Option<&str>) -> Net {
        Net::with(&self.api, &self.api, false, key.map(str::to_owned)).unwrap()
    }
    fn store(&self) -> Store {
        Store::open(&self.root.join("friend/store")).unwrap()
    }
    /// Publishes (the host has a key) and puts the pack on the fake GitHub.
    fn publish(&self) -> serde_json::Value {
        let out = self.root.join("pack.json");
        let r = self
            .host
            .publish(
                &self.root.join("list/modlist.json"),
                &self.root.join("game"),
                &self.net(Some("host")),
                Some(&out),
            )
            .unwrap();
        *self.pack.lock().unwrap() = fs::read(out).unwrap();
        r
    }
    /// Serves on a local port until the returned flag is set.
    fn serve(&self) -> (SocketAddr, Arc<AtomicBool>) {
        self.serve_with(None)
    }
    fn serve_with(&self, inbox: Option<peer::Inbox>) -> (SocketAddr, Arc<AtomicBool>) {
        let addr: SocketAddr = UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let (key, published, flag) = (
            self.host.key().unwrap(),
            self.host.published().unwrap().unwrap(),
            stop.clone(),
        );
        std::thread::spawn(move || {
            peer::serve(
                key,
                published,
                inbox,
                Some(addr),
                None,
                |_| tx.send(()).unwrap(),
                || flag.load(Ordering::Relaxed),
            )
            .unwrap()
        });
        rx.recv().unwrap();
        (addr, stop)
    }
    fn sync(&self, source: &str, key: Option<&str>, addr: Option<SocketAddr>) -> serde_json::Value {
        let net = self.net(key);
        let pack = sync::fetch_pack(source, &net, addr).unwrap();
        sync::sync(&pack, &self.friend, &self.store(), &net, addr, None).unwrap()
    }
    fn load(&self) -> serde_json::Value {
        let st = self.store();
        let pack = st.pack().unwrap().unwrap();
        let plan = deploy::plan(&pack, &self.friend, &mut st.hashes(), |e| {
            st.has(&e.hash, e.size).then(|| st.object(&e.hash))
        })
        .unwrap();
        deploy::load(&self.friend, &plan, &pack.name).unwrap()
    }
    fn friend_tree(&self) -> BTreeMap<String, Vec<u8>> {
        tree(&[
            &self.friend.root,
            &self.friend.local,
            &self.friend.documents,
        ])
    }
    fn read(&self, rel: &str) -> Vec<u8> {
        let real = crate::files::walk(&self.friend.root)
            .unwrap()
            .into_iter()
            .find(|(r, _)| r.eq_ignore_ascii_case(rel));
        fs::read(real.unwrap_or_else(|| panic!("no {rel}")).1).unwrap()
    }
}

#[test]
fn a_list_resolves_by_its_install_rules_and_never_shares_private_files() {
    let w = world();
    w.publish();
    let pack = w.host.published().unwrap().unwrap().pack;
    let from = |p: &str| {
        pack.files
            .iter()
            .find(|e| e.path.eq_ignore_ascii_case(p))
            .map(|e| e.from.clone())
    };
    assert!(matches!(from("Data/A.esp"), Some(From::Archive { .. })));
    assert_eq!(
        from("Data/textures/shared.dds"),
        Some(From::Host),
        "B comes later and wins"
    );
    assert!(
        matches!(from("skse64_loader.exe"), Some(From::Archive { .. })),
        "root file"
    );
    assert!(
        matches!(from("Data/Scripts/a.pex"), Some(From::Archive { .. })),
        "SKSE's Data/"
    );
    assert_eq!(from("d3dx9_42.dll"), Some(From::Host));
    assert_eq!(from("Data/Skyrim.esm"), Some(From::Base));
    for skipped in [
        "Data/src/x.cpp",
        "src/x.cpp",
        "Data/fomod/info.xml",
        "Data/HandInstalled.esp",
        "SkyrimSE_1.7.104.exe",
    ] {
        assert_eq!(from(skipped), None, "{skipped}");
    }
    assert_eq!(pack.plugins, ["*A.esp", "*B.esp"]);
    assert_eq!(pack.loadorder, ["Skyrim.esm", "A.esp", "B.esp"]);
    assert!(pack
        .archives
        .iter()
        .any(|a| matches!(&a.origin, Origin::Url { url } if url.ends_with("/dl/skse.zip"))));
}

#[test]
fn a_friend_with_a_key_plays_from_a_github_link_with_no_host_and_unloads_to_the_same_bytes() {
    let w = world();
    let before = w.friend_tree();
    w.publish();
    // Only B's files come from the host: give them its own copy as if served, then the rest by link.
    let (addr, stop) = w.serve();
    let synced = w.sync("github:fake/pack", Some("friend"), Some(addr));
    stop.store(true, Ordering::Relaxed);
    assert_eq!(synced["archives"], 2, "SKSE from GitHub, A from Nexus");
    assert_eq!(synced["host_files"], 3, "B's files only");

    let loaded = w.load();
    assert!(loaded["placed"].as_u64().unwrap() >= 6);
    assert_eq!(w.read("Data/A.esp"), b"a-plugin");
    assert_eq!(w.read("Data/textures/shared.dds"), b"from-b");
    assert_eq!(
        w.read("SkyrimSELauncher.exe"),
        b"loader",
        "SKSE in Steam's launcher slot"
    );
    assert!(
        !w.friend.root.join("Data/Friend.esp").exists(),
        "the friend's own mod is set aside"
    );
    assert_eq!(
        fs::read_to_string(w.friend.local.join("Plugins.txt")).unwrap(),
        "*A.esp\r\n*B.esp\r\n"
    );
    let ini =
        crate::ini::parse(&fs::read_to_string(w.friend.documents.join("Skyrim.ini")).unwrap());
    assert_eq!(
        (
            ini["General"]["uGridsToLoad"].as_str(),
            ini["General"]["sLanguage"].as_str()
        ),
        ("5", "ENGLISH")
    );

    deploy::unload(&w.friend).unwrap();
    assert_eq!(w.friend_tree(), before);
}

#[test]
fn a_pack_without_host_files_needs_no_host() {
    let w = world();
    let list = LIST
        .replace(
            r#",
    { "name": "B", "local": "B", "root": ["d3dx9_42.dll"] }"#,
            "",
        )
        .replace(r#", "B.esp""#, "");
    write(&w.root, "list/modlist.json", list.as_bytes());
    w.publish();
    let synced = w.sync("gist:abc123", Some("friend"), None);
    assert_eq!(synced["host_files"], 0);
    w.load();
    assert_eq!(w.read("Data/A.esp"), b"a-plugin");
}

#[test]
fn a_local_build_archive_newest_first_comes_from_the_host() {
    let w = world();
    let list = LIST.replace(r#""local": "B""#, r#""local": "pkg/B-*.zip""#);
    write(&w.root, "list/modlist.json", list.as_bytes());
    write(&w.root, "list/pkg/B-old.zip", &zip(&[("B.esp", b"old")]));
    let newest = zip(&[("B.esp", b"new-build"), ("d3dx9_42.dll", b"root-file")]);
    write(&w.root, "list/pkg/B-new.zip", &newest);
    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
    fs::File::options()
        .write(true)
        .open(w.root.join("list/pkg/B-new.zip"))
        .unwrap()
        .set_modified(later)
        .unwrap();
    w.publish();
    let (addr, stop) = w.serve();
    let code = w.host.key().unwrap().public().to_string();
    let synced = w.sync(&code, Some("friend"), Some(addr));
    stop.store(true, Ordering::Relaxed);
    assert_eq!(synced["host_files"], 2, "the newest build's two files");
    w.load();
    assert_eq!(w.read("Data/B.esp"), b"new-build");
    assert_eq!(w.read("d3dx9_42.dll"), b"root-file", "root rule applies");
}

#[test]
fn without_a_key_nexus_mods_come_from_the_host() {
    let w = world();
    w.publish();
    let (addr, stop) = w.serve();
    let code = w.host.key().unwrap().public().to_string();
    let synced = w.sync(&code, None, Some(addr));
    stop.store(true, Ordering::Relaxed);
    assert_eq!(synced["archives"], 1, "GitHub needs no key");
    assert_eq!(
        synced["archives_from_host"].as_array().unwrap().len(),
        1,
        "the Nexus one"
    );
    w.load();
    assert_eq!(
        w.read("Data/A.esp"),
        b"a-plugin",
        "extracted by the host from its archive"
    );
    assert_eq!(w.read("Data/Scripts/a.pex"), b"script");
    let pack = w.host.published().unwrap().unwrap().pack;
    let whole = pack
        .archives
        .iter()
        .filter(|a| w.store().downloads().join(&a.hash).is_file())
        .count();
    assert_eq!(whole, 2, "the host sent the Nexus archive whole");
}

#[test]
fn game_bsas_and_cc_plugins_missing_or_another_version_come_from_the_host_and_go_back_on_unload() {
    let w = world();
    write(&w.root, "game/Data/Skyrim - Textures0.bsa", b"textures-1.7");
    write(&w.root, "game/Data/ccBGSSSE001-Fish.bsa", b"fish");
    write(&w.root, "game/Data/ccBGSSSE001-Fish.esm", b"fish-plugin");
    write(
        &w.root,
        "game/Skyrim.ccc",
        b"ccBGSSSE001-Fish.esm\r\nccQDRSSE001-SurvivalMode.esl\r\n",
    );
    write(
        &w.friend.root,
        "Skyrim.ccc",
        b"ccQDRSSE001-SurvivalMode.esl\r\n",
    );
    write(
        &w.friend.root,
        "Data/Skyrim - Textures0.bsa",
        b"textures-1.6",
    );
    let before = w.friend_tree();
    w.publish();
    let (addr, stop) = w.serve();
    let synced = w.sync("github:fake/pack", Some("friend"), Some(addr));
    stop.store(true, Ordering::Relaxed);
    assert_eq!(
        synced["host_files"], 7,
        "B's 3 files, 2 BSAs, the cc plugin and Skyrim.ccc"
    );
    w.load();
    assert_eq!(w.read("Data/Skyrim - Textures0.bsa"), b"textures-1.7");
    assert_eq!(w.read("Data/ccBGSSSE001-Fish.bsa"), b"fish");
    assert_eq!(w.read("Data/ccBGSSSE001-Fish.esm"), b"fish-plugin");
    assert_eq!(
        w.read("Skyrim.ccc"),
        b"ccBGSSSE001-Fish.esm\r\nccQDRSSE001-SurvivalMode.esl\r\n"
    );
    deploy::unload(&w.friend).unwrap();
    assert_eq!(
        w.friend_tree(),
        before,
        "the friend's own BSA is back, the added one gone"
    );
}

#[test]
fn check_lists_what_is_out_of_sync_and_downloads_nothing() {
    let w = world();
    write(&w.root, "game/Data/Skyrim - Textures0.bsa", b"textures-1.7");
    write(&w.root, "game/Data/ccBGSSSE001-Fish.esm", b"fish-plugin");
    write(
        &w.friend.root,
        "Data/Skyrim - Textures0.bsa",
        b"textures-1.6",
    );
    let before = w.friend_tree();
    w.publish();
    let net = w.net(Some("friend"));
    let pack = sync::fetch_pack("github:fake/pack", &net, None).unwrap();
    let c = sync::check(&pack, &w.friend, &w.store()).unwrap();
    let from = |name: &str| c.mods.iter().find(|m| m.name == name).map(|m| m.from);
    assert_eq!((from("A"), from("B")), (Some("nexus"), Some("host")));
    assert_eq!(c.mods.iter().find(|m| m.name == "B").unwrap().files, 3);
    let state = |p: &str| c.game_files.iter().find(|f| f.path == p).map(|f| f.state);
    assert_eq!(state("Data/Skyrim - Textures0.bsa"), Some("different"));
    assert_eq!(state("Data/ccBGSSSE001-Fish.esm"), Some("missing"));
    // Every path, the totals, and for a different game file both hashes.
    let b = c.mods.iter().find(|m| m.name == "B").unwrap();
    assert_eq!(b.paths.len(), 3);
    assert!(b
        .paths
        .iter()
        .all(|p| pack.files.iter().any(|e| &e.path == p)));
    let listed = c.game_files.len() + c.mods.iter().map(|m| m.files).sum::<usize>();
    assert_eq!(c.files, listed);
    let sizes = c.game_files.iter().map(|f| f.bytes).sum::<u64>()
        + c.mods.iter().map(|m| m.bytes).sum::<u64>();
    assert_eq!(c.bytes, sizes);
    let tex = c
        .game_files
        .iter()
        .find(|f| f.path == "Data/Skyrim - Textures0.bsa")
        .unwrap();
    assert_eq!(tex.host_hash, hash_of(b"textures-1.7"));
    assert_eq!(
        tex.your_hash.as_deref(),
        Some(hash_of(b"textures-1.6").as_str())
    );
    let fish = c
        .game_files
        .iter()
        .find(|f| f.path == "Data/ccBGSSSE001-Fish.esm");
    assert_eq!(fish.unwrap().your_hash, None);
    let json = serde_json::to_value(&c).unwrap();
    assert!(json["mods"][0]["paths"].is_array() && json["files"].is_u64());
    assert!(c.set_aside.iter().any(|p| p == "Data/Friend.esp"));
    assert!(c.download_bytes > 0);
    assert_eq!(w.friend_tree(), before, "the game is untouched");
    assert!(
        !pack
            .files
            .iter()
            .any(|e| e.from != From::Base && w.store().has(&e.hash, e.size)),
        "nothing downloaded"
    );

    let (addr, stop) = w.serve();
    w.sync("github:fake/pack", Some("friend"), Some(addr));
    stop.store(true, Ordering::Relaxed);
    let c = sync::check(&pack, &w.friend, &w.store()).unwrap();
    assert!(!c.needs_download(), "synced: nothing left to get");
}

#[test]
fn game_files_the_friend_unticks_stay_theirs_and_the_rest_still_sync() {
    let mut w = world();
    write(&w.root, "game/Data/Skyrim - Textures0.bsa", b"textures-1.7");
    write(&w.root, "game/Data/Skyrim - Meshes0.bsa", b"meshes-1.7");
    write(
        &w.root,
        "game/Data/Skyrim - Interface.bsa",
        b"interface-1.7",
    );
    write(&w.root, "game/Data/ccBGSSSE001-Fish.esm", b"fish-plugin");
    write(
        &w.friend.root,
        "Data/Skyrim - Textures0.bsa",
        b"textures-1.6",
    );
    write(&w.friend.root, "Data/Skyrim - Meshes0.bsa", b"meshes-1.6");
    write(
        &w.friend.root,
        "Data/Skyrim - Interface.bsa",
        b"interface-1.6",
    );
    let before = w.friend_tree();
    w.publish();
    let net = w.net(Some("friend"));
    let pack = sync::fetch_pack("github:fake/pack", &net, None).unwrap();
    // By default everything that differs syncs.
    let c = sync::check(&pack, &w.friend, &w.store()).unwrap();
    assert_eq!(c.game_files.len(), 4);
    assert!(c.yours.is_empty());

    // Kept: a pattern and an exact path. A missing file still comes, kept or not.
    w.friend.keep_yours = vec![
        "data/skyrim - textures*.bsa".into(),
        "Data/Skyrim - Meshes0.bsa".into(),
        "Data/ccBGSSSE001-Fish.esm".into(),
    ];
    let c = sync::check(&pack, &w.friend, &w.store()).unwrap();
    let mut yours: Vec<&str> = c.yours.iter().map(|f| f.path.as_str()).collect();
    yours.sort();
    assert_eq!(
        yours,
        ["Data/Skyrim - Meshes0.bsa", "Data/Skyrim - Textures0.bsa"]
    );
    let tex = c
        .yours
        .iter()
        .find(|f| f.path.contains("Textures0"))
        .unwrap();
    assert_eq!(
        (tex.state, tex.your_hash.as_deref()),
        ("yours", Some(hash_of(b"textures-1.6").as_str()))
    );
    let mut game: Vec<(&str, &str)> = c
        .game_files
        .iter()
        .map(|f| (f.path.as_str(), f.state))
        .collect();
    game.sort();
    assert_eq!(
        game,
        [
            ("Data/Skyrim - Interface.bsa", "different"),
            ("Data/ccBGSSSE001-Fish.esm", "missing")
        ]
    );

    let (addr, stop) = w.serve();
    let synced = w.sync("github:fake/pack", Some("friend"), Some(addr));
    stop.store(true, Ordering::Relaxed);
    assert_eq!(
        synced["host_files"], 5,
        "B's 3 files, Interface and the fish"
    );
    w.load();
    assert_eq!(w.read("Data/Skyrim - Textures0.bsa"), b"textures-1.6");
    assert_eq!(w.read("Data/Skyrim - Meshes0.bsa"), b"meshes-1.6");
    assert_eq!(w.read("Data/Skyrim - Interface.bsa"), b"interface-1.7");

    // Ticked again while the pack is on: an update takes the host's, unload gives theirs back.
    w.friend.keep_yours.clear();
    let (addr, stop) = w.serve();
    let synced = w.sync("github:fake/pack", Some("friend"), Some(addr));
    stop.store(true, Ordering::Relaxed);
    assert_eq!(synced["host_files"], 2, "the two BSAs");
    w.load();
    assert_eq!(w.read("Data/Skyrim - Textures0.bsa"), b"textures-1.7");
    assert_eq!(w.read("Data/Skyrim - Meshes0.bsa"), b"meshes-1.7");
    deploy::unload(&w.friend).unwrap();
    assert_eq!(w.friend_tree(), before, "the friend's game is as it was");
}

#[test]
fn keep_and_sync_yours_edit_the_settings_list() {
    let mut s = crate::config::Settings::default();
    s.keep(
        &[],
        &["Data/Skyrim - Textures*.bsa".into(), "SkyrimSE.exe".into()],
    );
    s.keep(&[], &["skyrimse.EXE".into()]);
    assert_eq!(
        s.keep_yours,
        ["Data/Skyrim - Textures*.bsa", "SkyrimSE.exe"]
    );
    // Ticking one file the pattern covers takes the pattern out.
    s.keep(&["Data/Skyrim - Textures3.bsa".into()], &[]);
    assert_eq!(s.keep_yours, ["SkyrimSE.exe"]);
    s.keep(&["all".into()], &["Data/Update.esm".into()]);
    assert_eq!(s.keep_yours, ["Data/Update.esm"]);
}

#[test]
fn each_player_keeps_their_own_language_voices() {
    let w = world();
    write(&w.root, "game/Data/Skyrim - Voices_en0.bsa", b"english");
    write(&w.friend.root, "Data/Skyrim - Voices_de0.bsa", b"german");
    w.publish();
    let pack = w.host.published().unwrap().unwrap().pack;
    assert!(!pack.files.iter().any(|e| e.path.contains("Voices")));
    let (addr, stop) = w.serve();
    let synced = w.sync("github:fake/pack", Some("friend"), Some(addr));
    stop.store(true, Ordering::Relaxed);
    assert_eq!(synced["host_files"], 3, "B's files only");
    w.load();
    assert_eq!(w.read("Data/Skyrim - Voices_de0.bsa"), b"german");
    assert!(!w.friend.root.join("Data/Skyrim - Voices_en0.bsa").exists());
}

#[test]
fn steams_own_dlls_that_differ_still_stop_the_sync() {
    let w = world();
    write(&w.root, "game/steam_api64.dll", b"steam");
    write(&w.friend.root, "steam_api64.dll", b"another version");
    w.publish();
    let net = w.net(Some("friend"));
    let pack = sync::fetch_pack("github:fake/pack", &net, None).unwrap();
    let err = sync::sync(&pack, &w.friend, &w.store(), &net, None, None).unwrap_err();
    assert_eq!(err.code, "game_differs");
}

#[test]
fn a_friend_on_another_game_version_gets_the_hosts_and_gets_their_own_back() {
    let w = world();
    write(&w.friend.root, "Data/Skyrim.esm", b"esm 1.7");
    write(&w.friend.root, "SkyrimSE.exe", b"exe 1.7");
    let before = w.friend_tree();
    w.publish();
    let (addr, stop) = w.serve();
    w.sync("github:fake/pack", Some("friend"), Some(addr));
    stop.store(true, Ordering::Relaxed);
    w.load();
    assert_eq!(w.read("Data/Skyrim.esm"), b"esm");
    assert_eq!(w.read("SkyrimSE.exe"), b"exe");
    deploy::unload(&w.friend).unwrap();
    assert_eq!(w.read("Data/Skyrim.esm"), b"esm 1.7");
    assert_eq!(w.read("SkyrimSE.exe"), b"exe 1.7");
    assert_eq!(w.friend_tree(), before);
}

#[test]
fn a_load_cut_short_is_undone() {
    let w = world();
    let before = w.friend_tree();
    w.publish();
    let (addr, stop) = w.serve();
    w.sync("github:fake/pack", Some("friend"), Some(addr));
    stop.store(true, Ordering::Relaxed);
    w.load();
    fs::remove_file(w.friend.root.join(".skyrim-mod-sync/loaded")).unwrap();
    assert_eq!(w.friend.state(), deploy::State::Interrupted);
    deploy::unload(&w.friend).unwrap();
    assert_eq!(w.friend_tree(), before);
}

#[test]
fn a_cut_host_transfer_resumes() {
    let w = world();
    w.publish();
    let (addr, stop) = w.serve();
    let pack = w.host.published().unwrap().unwrap().pack;
    let shared = pack
        .files
        .iter()
        .find(|e| e.path.eq_ignore_ascii_case("Data/textures/shared.dds"))
        .unwrap();
    let st = w.store();
    let part = st.object(&shared.hash).with_extension("part");
    write(
        part.parent().unwrap(),
        part.file_name().unwrap().to_str().unwrap(),
        b"fro",
    );
    peer::fetch_files(
        &pack.host,
        Some(addr),
        &st,
        &[(shared.hash.clone(), shared.size)],
    )
    .unwrap();
    stop.store(true, Ordering::Relaxed);
    assert_eq!(fs::read(st.object(&shared.hash)).unwrap(), b"from-b");
    assert!(!part.exists());
}

#[test]
fn the_host_plays_its_own_pack_from_its_own_files() {
    let w = world();
    w.publish();
    let own = w.host.published().unwrap().unwrap();
    let game = Game {
        root: w.root.join("game"),
        local: w.root.join("host-local"),
        documents: w.root.join("host-docs"),
        keep_yours: vec![],
    };
    let before = tree(&[&game.root]);
    let st = Store::open(&w.root.join("host-store")).unwrap();
    let synced = sync::sync(&own.pack, &game, &st, &w.net(None), None, Some(&own)).unwrap();
    assert!(synced["files_local"].as_u64().unwrap() >= 6);
    let plan = deploy::plan(&own.pack, &game, &mut st.hashes(), |e| {
        st.has(&e.hash, e.size).then(|| st.object(&e.hash))
    })
    .unwrap();
    deploy::load(&game, &plan, "Test").unwrap();
    assert_eq!(fs::read(game.root.join("Data/A.esp")).unwrap(), b"a-plugin");
    assert_eq!(
        w.host
            .publish(
                &w.root.join("list/modlist.json"),
                &game.root,
                &w.net(Some("k")),
                None
            )
            .unwrap_err()
            .code,
        "pack_loaded"
    );
    deploy::unload(&game).unwrap();
    assert_eq!(tree(&[&game.root]), before);
}

#[test]
fn without_premium_the_host_downloads_nexus_archives_by_hand() {
    let w = world();
    let list = w.root.join("list/modlist.json");
    let game = w.root.join("game");
    let err = w
        .host
        .publish(&list, &game, &w.net(Some("free")), None)
        .unwrap_err();
    assert_eq!(err.code, "manual_download");
    assert!(
        err.message.contains("A-100-1-0.zip") && err.message.contains("file_id=200"),
        "{}",
        err.message
    );
    let a = zip(&[
        ("A.esp", b"a-plugin"),
        ("textures/shared.dds", b"from-a"),
        ("fomod/info.xml", b"x"),
    ]);
    write(&w.root, "list/downloads/A-100-1-0.zip", &a);
    w.host
        .publish(&list, &game, &w.net(Some("free")), None)
        .unwrap();
    let pack = w.host.published().unwrap().unwrap().pack;
    let a = pack
        .archives
        .iter()
        .find(|a| matches!(a.origin, Origin::Nexus { r#mod: 100, .. }))
        .unwrap();
    assert_eq!(a.name, "A-100-1-0.zip");
}

#[test]
fn add_appends_a_nexus_mod_from_its_link() {
    let w = world();
    let list = w.root.join("new.json");
    let r = w
        .host
        .add(
            &list,
            "https://www.nexusmods.com/skyrimspecialedition/mods/100?tab=files&file_id=200",
            &w.net(Some("k")),
        )
        .unwrap();
    assert_eq!(r["mod"], "Mod A");
    let read = crate::list::ModList::read(&list).unwrap();
    assert_eq!(
        read.mods[0].nexus.as_ref().map(|n| (n.r#mod, n.file)),
        Some((100, 200))
    );
}

#[test]
fn add_and_remove_take_a_mods_plugins_with_it() {
    let w = world();
    let list = w.root.join("new.json");
    let net = w.net(Some("host"));
    let link = "https://www.nexusmods.com/skyrimspecialedition/mods/100?tab=files&file_id=200";
    // A Nexus mod (its archive is downloaded and listed), a folder next to the list, a RAR elsewhere.
    assert_eq!(
        w.host.add(&list, link, &net).unwrap()["plugins"][0],
        "A.esp"
    );
    let folder = w.root.join("list/B");
    let r = w.host.add(&list, folder.to_str().unwrap(), &net).unwrap();
    assert_eq!(r["plugins"][0], "B.esp");
    let rar = Path::new(env!("CARGO_MANIFEST_DIR")).join("rust/testdata/solid.rar");
    let r = w.host.add(&list, rar.to_str().unwrap(), &net).unwrap();
    assert_eq!(
        (r["mod"].as_str(), r["plugins"].as_array().map(Vec::len)),
        (Some("solid"), Some(0))
    );
    // The same mod again replaces its entry; a plugin already listed is not listed twice.
    assert_eq!(w.host.add(&list, link, &net).unwrap()["state"], "updated");
    let read = crate::list::ModList::read(&list).unwrap();
    assert_eq!(read.mods.len(), 3);
    assert_eq!(read.mods[1].local.as_deref(), Some("list/B")); // under the list's folder: relative
    assert_eq!(read.plugins, ["A.esp", "B.esp"]);
    // Removed by name (any case) or by its link, with its plugins.
    assert_eq!(
        w.host.remove(&list, "o", &net).unwrap_err().code,
        "mod_ambiguous"
    );
    assert_eq!(
        w.host.remove(&list, "mod a", &net).unwrap()["plugins"][0],
        "A.esp"
    );
    w.host
        .remove(&list, folder.to_str().unwrap(), &net)
        .unwrap();
    assert_eq!(
        w.host.remove(&list, link, &net).unwrap_err().code,
        "mod_not_found"
    );
    let read = crate::list::ModList::read(&list).unwrap();
    assert_eq!((read.mods.len(), read.plugins.len()), (1, 0));
}

#[test]
fn reports_go_to_the_host_only_once_it_accepts() {
    let w = world();
    w.publish();
    let received = w.root.join("received");
    let answer = Arc::new(AtomicBool::new(false));
    let asked = Arc::new(Mutex::new(vec![]));
    let (a, log) = (answer.clone(), asked.clone());
    let (addr, stop) = w.serve_with(Some(peer::Inbox {
        dir: received.clone(),
        ask: Box::new(move |offer| {
            log.lock().unwrap().push(offer.describe());
            a.load(Ordering::Relaxed)
        }),
    }));
    let code = w.host.key().unwrap().public().to_string();
    write(&w.root, "docs/SkyrimCoop/Report-1.zip", b"first report");
    write(&w.root, "docs/SkyrimCoop/Report-2.zip", &vec![7u8; 3 << 20]);
    let paths = crate::reports::pick(
        &["Documents/SkyrimCoop/Report-*.zip".into()],
        &w.root.join("docs"),
        &w.friend.root,
    );
    let offer = crate::reports::offer(&paths).unwrap();
    let from = received.join(&offer.from);
    // Refused: nothing lands.
    assert!(!peer::send_reports(&code, Some(addr), &offer, &paths, || {}).unwrap());
    assert!(!from.exists());
    // Accepted: both arrive whole, and the host saw who and what.
    answer.store(true, Ordering::Relaxed);
    assert!(peer::send_reports(&code, Some(addr), &offer, &paths, || {}).unwrap());
    assert_eq!(
        fs::read(from.join("Report-1.zip")).unwrap(),
        b"first report"
    );
    assert_eq!(fs::read(from.join("Report-2.zip")).unwrap().len(), 3 << 20);
    let seen = asked.lock().unwrap().clone();
    assert!(
        seen[1].contains(&offer.from) && seen[1].contains("Report-2.zip"),
        "{seen:?}"
    );
    // Sent again: the host has them, nothing doubles.
    assert!(peer::send_reports(&code, Some(addr), &offer, &paths, || {}).unwrap());
    assert_eq!(fs::read_dir(&from).unwrap().count(), 2);
    stop.store(true, Ordering::Relaxed);
}

#[test]
fn clean_keeps_only_what_the_pack_uses() {
    let w = world();
    w.publish();
    let (addr, stop) = w.serve();
    w.sync("github:fake/pack", Some("friend"), Some(addr));
    stop.store(true, Ordering::Relaxed);
    let st = w.store();
    write(&st.root, "objects/ff/ffff", b"stale");
    assert_eq!(st.clean(false).unwrap(), 5);
    let pack = st.pack().unwrap().unwrap();
    assert!(pack
        .files
        .iter()
        .filter(|e| e.from != From::Base)
        .all(|e| st.has(&e.hash, e.size)));
}

#[test]
fn clean_with_downloads_deletes_only_fully_unpacked_archives() {
    let w = world();
    w.publish();
    let (addr, stop) = w.serve();
    w.sync("github:fake/pack", Some("friend"), Some(addr));
    stop.store(true, Ordering::Relaxed);
    let st = w.store();
    let pack = st.pack().unwrap().unwrap();
    let kept = |st: &crate::store::Store| {
        pack.archives
            .iter()
            .filter(|a| st.downloads().join(&a.hash).is_file())
            .count()
    };
    let before = kept(&st);
    assert!(before > 0, "the sync kept no archive");
    // One archive's file missing from the store: that archive stays.
    let (e, archive) = pack
        .files
        .iter()
        .find_map(|e| match &e.from {
            From::Archive { archive, .. } if st.downloads().join(archive).is_file() => {
                Some((e, archive.clone()))
            }
            _ => None,
        })
        .unwrap();
    let object = st.object(&e.hash);
    let bytes = fs::read(&object).unwrap();
    fs::remove_file(&object).unwrap();
    st.clean(true).unwrap();
    assert!(st.downloads().join(&archive).is_file());
    fs::write(&object, bytes).unwrap();
    assert!(st.clean(true).unwrap() > 0);
    assert_eq!(kept(&st), 0);
    assert!(pack
        .files
        .iter()
        .filter(|e| e.from != From::Base)
        .all(|e| st.has(&e.hash, e.size)));
}

#[test]
fn a_pasted_code_or_gist_link_is_a_gist() {
    let id = "eb7eca10402bc5788401577d47262f3d";
    for input in [
        id.to_owned(),
        format!(" {id}\n"),
        format!("https://gist.github.com/someone/{id}"),
        format!("gist:{id}"),
    ] {
        assert_eq!(sync::source(&input), format!("gist:{id}"));
    }
    assert_eq!(sync::source("github:a/b"), "github:a/b");
    assert_eq!(sync::source("abc"), "abc");
}

#[test]
fn the_host_shares_its_pack_in_a_secret_gist() {
    let w = world();
    w.publish();
    let pack = serde_json::to_string(&w.host.published().unwrap().unwrap().pack).unwrap();
    *w.pack.lock().unwrap() = vec![];
    let net = w.net(Some("host"));
    let files = [("pack.json", pack.clone())];
    let refused = net.gist_save("wrong", None, "Test", &files).unwrap_err();
    assert_eq!(refused.code, "github_token");
    assert_eq!(
        net.gist_save("gh-token", None, "Test", &files).unwrap(),
        "abc123"
    );
    assert_eq!(*w.pack.lock().unwrap(), pack.as_bytes());
    assert_eq!(
        net.gist_save("gh-token", Some("abc123"), "Test", &files)
            .unwrap(),
        "abc123"
    );
    let gone = net
        .gist_save("gh-token", Some("gone"), "Test", &files)
        .unwrap_err();
    assert_eq!(gone.code, "gist_missing");
    let (addr, stop) = w.serve();
    w.sync("gist:abc123", Some("friend"), Some(addr));
    stop.store(true, Ordering::Relaxed);
    w.load();
    assert_eq!(w.read("Data/A.esp"), b"a-plugin");
}

// Keeping what the player and the game make, and updating in place: hand-built packs, every file in
// the store, a game with the player's own old mods in it.

struct Rig {
    _dir: tempfile::TempDir,
    game: Game,
    store: Store,
}

fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let r = dir.path().to_path_buf();
    write(&r, "game/SkyrimSE.exe", b"exe");
    write(&r, "game/Data/Skyrim.esm", b"esm");
    write(&r, "game/Data/Old.esp", b"the player's old mod");
    write(
        &r,
        "game/Data/MCM/Settings/Old.ini",
        b"the player's old mod's settings",
    );
    write(&r, "game/dinput8.dll", b"the player's own dll");
    write(&r, "game/d3dx9_42.dll", b"the player's other dll");
    write(&r, "docs/Skyrim.ini", b"[General]\nuGridsToLoad=9\n");
    fs::create_dir_all(r.join("local")).unwrap();
    Rig {
        game: Game {
            root: r.join("game"),
            local: r.join("local"),
            documents: r.join("docs"),
            keep_yours: vec![],
        },
        store: Store::open(&r.join("store")).unwrap(),
        _dir: dir,
    }
}

impl Rig {
    /// A pack "Big" of these files, all in the store.
    fn pack(&self, files: &[(&str, &[u8])]) -> Pack {
        let files = files
            .iter()
            .map(|(path, bytes)| {
                let hash = blake3::hash(bytes).to_hex().to_string();
                self.store.put(&mut &bytes[..], &hash).unwrap();
                Entry {
                    path: path.to_string(),
                    size: bytes.len() as u64,
                    hash,
                    r#mod: None,
                    from: From::Host,
                }
            })
            .collect();
        Pack {
            schema: crate::pack::SCHEMA,
            name: "Big".into(),
            host: String::new(),
            plugins: vec!["*Mod.esp".into()],
            loadorder: vec!["Skyrim.esm".into(), "Mod.esp".into()],
            ini: Default::default(),
            archives: vec![],
            files,
            reports: vec![],
            patches: vec![],
        }
    }
    fn plan(&self, pack: &Pack) -> deploy::Plan {
        deploy::plan(pack, &self.game, &mut self.store.hashes(), |e| {
            self.store
                .has(&e.hash, e.size)
                .then(|| self.store.object(&e.hash))
        })
        .unwrap()
    }
    /// What `sms enable` does after the sync: another pack out; this one in, or updated when it is on.
    fn enable(&self, pack: &Pack) -> (deploy::Plan, serde_json::Value) {
        if self.game.state() != deploy::State::Loaded(pack.name.clone()) {
            deploy::unload(&self.game).unwrap();
        }
        let mut cache = self.store.hashes();
        let plan = deploy::plan(pack, &self.game, &mut cache, |e| {
            self.store
                .has(&e.hash, e.size)
                .then(|| self.store.object(&e.hash))
        })
        .unwrap();
        let done = deploy::load(&self.game, &plan, &pack.name).unwrap();
        deploy::remember(&self.game, &plan, &mut cache).unwrap();
        (plan, done)
    }
    fn read(&self, rel: &str) -> Vec<u8> {
        fs::read(self.game.root.join(rel)).unwrap_or_else(|_| panic!("no {rel}"))
    }
    /// What the player or the game writes: a new file (as editors and games do), never into the
    /// store object a pack file is linked to.
    fn put(&self, rel: &str, bytes: &[u8]) {
        let _ = fs::remove_file(self.game.root.join(rel));
        write(&self.game.root, rel, bytes);
    }
    /// The game folders without our own folder (which holds what is kept while no pack is on).
    fn vanilla(&self) -> BTreeMap<String, Vec<u8>> {
        tree(&[&self.game.root, &self.game.local, &self.game.documents])
            .into_iter()
            .filter(|(k, _)| !k.starts_with("0:.skyrim-mod-sync/"))
            .collect()
    }
}

const INI: &str = "Data/SKSE/Plugins/";

#[test]
fn config_files_follow_the_three_way_rule_across_updates_and_disable() {
    let r = rig();
    let before = r.vanilla();
    let v1 = r.pack(&[
        ("Data/Mod.esp", b"esp"),
        ("Data/SKSE/Plugins/a.ini", b"a1"),
        ("Data/SKSE/Plugins/b.ini", b"b1"),
        ("Data/SKSE/Plugins/c.ini", b"c1"),
        ("Data/SKSE/Plugins/d.json", b"d1"),
    ]);
    r.enable(&v1);
    // a: untouched; b, c: the player's settings; d: rewritten with the pack's exact text.
    r.put(&format!("{INI}b.ini"), b"b mine");
    r.put(&format!("{INI}c.ini"), b"c mine");
    r.put(&format!("{INI}d.json"), b"d1");
    let v2 = r.pack(&[
        ("Data/Mod.esp", b"esp"),
        ("Data/SKSE/Plugins/a.ini", b"a2"),
        ("Data/SKSE/Plugins/b.ini", b"b1"),
        ("Data/SKSE/Plugins/c.ini", b"c2"),
        ("Data/SKSE/Plugins/d.json", b"d2"),
    ]);
    let (plan, done) = r.enable(&v2);
    assert!(plan.update.is_some(), "the pack stays on: updated in place");
    assert_eq!(
        r.read(&format!("{INI}a.ini")),
        b"a2",
        "untouched: the pack's new version"
    );
    assert_eq!(
        r.read(&format!("{INI}b.ini")),
        b"b mine",
        "the pack didn't change it: theirs"
    );
    assert_eq!(
        r.read(&format!("{INI}c.ini")),
        b"c mine",
        "both changed: theirs stays"
    );
    assert_eq!(
        r.read(&format!("{INI}c.ini.sms-new")),
        b"c2",
        "the pack's beside it"
    );
    assert_eq!(r.read(&format!("{INI}d.json")), b"d2");
    assert_eq!(plan.conflicts, ["Data/SKSE/Plugins/c.ini"]);
    assert_eq!(done["kept_yours"][0], "Data/SKSE/Plugins/c.ini");

    // Disable gives the folder back; the player's settings wait for the next enable.
    deploy::unload(&r.game).unwrap();
    assert_eq!(r.vanilla(), before);
    let (plan, _) = r.enable(&v2);
    assert!(plan.update.is_none());
    assert!(plan.conflicts.is_empty(), "reported once");
    assert_eq!(r.read(&format!("{INI}a.ini")), b"a2");
    assert_eq!(r.read(&format!("{INI}b.ini")), b"b mine");
    assert_eq!(r.read(&format!("{INI}c.ini")), b"c mine");
    assert_eq!(
        r.read(&format!("{INI}c.ini.sms-new")),
        b"c2",
        "still beside it"
    );

    // Disabled, the host changes b: the player's edit still wins, now as a conflict.
    deploy::unload(&r.game).unwrap();
    assert_eq!(r.vanilla(), before);
    let v3 = r.pack(&[
        ("Data/Mod.esp", b"esp"),
        ("Data/SKSE/Plugins/a.ini", b"a2"),
        ("Data/SKSE/Plugins/b.ini", b"b3"),
        ("Data/SKSE/Plugins/c.ini", b"c2"),
        ("Data/SKSE/Plugins/d.json", b"d2"),
    ]);
    let (plan, _) = r.enable(&v3);
    assert_eq!(plan.conflicts, ["Data/SKSE/Plugins/b.ini"]);
    assert_eq!(r.read(&format!("{INI}b.ini")), b"b mine");
    assert_eq!(r.read(&format!("{INI}b.ini.sms-new")), b"b3");
    deploy::unload(&r.game).unwrap();
    assert_eq!(r.vanilla(), before);
}

#[test]
fn a_pack_file_the_player_changed_goes_back_to_the_packs_version() {
    let r = rig();
    let before = r.vanilla();
    let v1 = r.pack(&[("Data/Mod.esp", b"esp"), ("Data/meshes/m.nif", b"mesh")]);
    r.enable(&v1);
    r.put("Data/meshes/m.nif", b"mesh, edited");
    let (plan, _) = r.enable(&v1);
    assert!(plan.update.is_some());
    assert_eq!(r.read("Data/meshes/m.nif"), b"mesh");
    r.put("Data/meshes/m.nif", b"mesh, edited");
    deploy::unload(&r.game).unwrap();
    assert_eq!(
        r.vanilla(),
        before,
        "not kept: only configs are the player's"
    );
    r.enable(&v1);
    assert_eq!(r.read("Data/meshes/m.nif"), b"mesh");
}

#[test]
fn files_the_game_makes_stay_and_come_back_while_the_players_old_mods_stay_aside() {
    let r = rig();
    let before = r.vanilla();
    let v1 = r.pack(&[
        ("Data/Mod.esp", b"esp"),
        ("Data/SKSE/Plugins/po3_Tweaks.dll", b"dll"),
    ]);
    let (_, done) = r.enable(&v1);
    assert_eq!(done["set_aside"], 3, "Old.esp, its settings, Skyrim.esm");
    assert!(!r.game.root.join("Data/Old.esp").exists());
    // The game and its plugins write their own files while the pack is on.
    r.put("Data/SKSE/Plugins/po3_Tweaks.ini", b"generated");
    r.put("Data/SKSE/Plugins/Foo_ImGui.ini", b"layout");
    r.put("Data/NewDir/plugin data.json", b"{}");
    r.put("Data/MCM/Settings/Old.ini", b"written again by the game");

    let v2 = r.pack(&[
        ("Data/Mod.esp", b"esp 2"),
        ("Data/SKSE/Plugins/po3_Tweaks.dll", b"dll"),
    ]);
    let (plan, _) = r.enable(&v2);
    assert!(plan.update.is_some());
    assert_eq!(r.read("Data/SKSE/Plugins/po3_Tweaks.ini"), b"generated");
    assert_eq!(r.read("Data/NewDir/plugin data.json"), b"{}");
    assert!(!r.game.root.join("Data/Old.esp").exists(), "still aside");

    deploy::unload(&r.game).unwrap();
    assert_eq!(r.vanilla(), before, "the game's files leave with the pack");
    assert_eq!(
        r.read("Data/MCM/Settings/Old.ini"),
        b"the player's old mod's settings"
    );

    let (_, done) = r.enable(&v2);
    assert_eq!(done["kept"], 4);
    assert_eq!(r.read("Data/SKSE/Plugins/po3_Tweaks.ini"), b"generated");
    assert_eq!(r.read("Data/SKSE/Plugins/Foo_ImGui.ini"), b"layout");
    assert_eq!(r.read("Data/NewDir/plugin data.json"), b"{}");
    assert_eq!(
        r.read("Data/MCM/Settings/Old.ini"),
        b"written again by the game"
    );
    assert!(
        !r.game.root.join("Data/Old.esp").exists(),
        "the old mod is aside again"
    );
    deploy::unload(&r.game).unwrap();
    assert_eq!(r.vanilla(), before);
}

#[test]
fn an_update_touches_only_what_changed_and_disable_restores_the_folder() {
    use deploy::Step;
    let r = rig();
    let before = r.vanilla();
    let v1 = r.pack(&[
        ("Data/Mod.esp", b"esp"),
        ("Data/textures/same.dds", b"same"),
        ("Data/textures/changed.dds", b"changed 1"),
        ("Data/textures/dropped.dds", b"dropped"),
        ("dinput8.dll", b"the pack's dll"),
    ]);
    r.enable(&v1);
    let same = r.game.root.join("Data/textures/same.dds");
    let hashes: serde_json::Value =
        serde_json::from_slice(&fs::read(r.store.root.join("hashes.json")).unwrap()).unwrap();
    assert!(
        hashes.get(same.to_string_lossy().as_ref()).is_some(),
        "what enable linked in is remembered, not read again by the update"
    );
    let stamp = fs::metadata(&same).unwrap().modified().unwrap();
    let v2 = r.pack(&[
        ("Data/Mod.esp", b"esp"),
        ("Data/textures/same.dds", b"same"),
        ("Data/textures/changed.dds", b"changed 2"),
        ("Data/textures/added.dds", b"added"),
        ("d3dx9_42.dll", b"the pack's other dll"),
    ]);
    let (plan, done) = r.enable(&v2);
    let steps = &plan.update.as_ref().unwrap().steps;
    let names = |f: fn(&Step) -> Option<&String>| -> Vec<&str> {
        let mut v: Vec<&str> = steps.iter().filter_map(f).map(String::as_str).collect();
        v.sort();
        v
    };
    assert_eq!(
        names(|s| match s {
            Step::Place { path, .. } => Some(path),
            _ => None,
        }),
        [
            "Data/textures/added.dds",
            "Data/textures/changed.dds",
            "d3dx9_42.dll"
        ]
    );
    assert_eq!(
        names(|s| match s {
            Step::Remove { path } => Some(path),
            _ => None,
        }),
        ["Data/textures/dropped.dds"]
    );
    assert_eq!(
        names(|s| match s {
            Step::Restore { path } | Step::Backup { path } => Some(path),
            _ => None,
        }),
        ["d3dx9_42.dll", "dinput8.dll"],
        "the player's dll back, their other one into the backup"
    );
    assert_eq!(steps.len(), 6, "nothing else: no folders, no settings");
    assert_eq!(
        (done["updated"].as_u64(), done["removed"].as_u64()),
        (Some(3), Some(2))
    );
    assert_eq!(fs::metadata(&same).unwrap().modified().unwrap(), stamp);
    assert_eq!(r.read("Data/textures/changed.dds"), b"changed 2");
    assert!(!r.game.root.join("Data/textures/dropped.dds").exists());
    assert_eq!(r.read("dinput8.dll"), b"the player's own dll");
    assert_eq!(r.read("d3dx9_42.dll"), b"the pack's other dll");
    // Again with nothing new: nothing to do.
    let (plan, _) = r.enable(&v2);
    assert!(plan.update.unwrap().steps.is_empty());

    deploy::unload(&r.game).unwrap();
    assert_eq!(r.vanilla(), before);
    assert!(
        !r.game.root.join(".skyrim-mod-sync").exists(),
        "nothing kept: no folder left"
    );
}

#[test]
fn an_update_cut_short_is_undone_by_the_next_command_and_loses_nothing() {
    let r = rig();
    let before = r.vanilla();
    let v1 = r.pack(&[
        ("Data/Mod.esp", b"esp"),
        ("Data/SKSE/Plugins/a.ini", b"a1"),
        ("Data/SKSE/Plugins/b.ini", b"b1"),
        ("Data/textures/dropped.dds", b"dropped"),
    ]);
    r.enable(&v1);
    r.put("Data/SKSE/Plugins/b.ini", b"b mine");
    r.put("Data/SKSE/Plugins/made.ini", b"by the game");
    let v2 = r.pack(&[
        ("Data/Mod.esp", b"esp 2"),
        ("Data/SKSE/Plugins/a.ini", b"a2"),
        ("Data/SKSE/Plugins/b.ini", b"b1"),
        ("Data/textures/zz last.dds", b"last"),
    ]);
    let plan = r.plan(&v2);
    // The last file's source goes missing: the update stops after the others.
    fs::remove_file(r.store.object(&v2.files[3].hash)).unwrap();
    assert!(deploy::load(&r.game, &plan, "Big").is_err());
    assert_eq!(r.read("Data/SKSE/Plugins/a.ini"), b"a2", "it got that far");
    assert_eq!(r.game.state(), deploy::State::Interrupted);

    deploy::unload(&r.game).unwrap();
    assert_eq!(r.vanilla(), before);
    r.pack(&[("Data/textures/zz last.dds", b"last")]);
    r.enable(&v2);
    assert_eq!(r.read("Data/SKSE/Plugins/b.ini"), b"b mine");
    assert_eq!(r.read("Data/SKSE/Plugins/made.ini"), b"by the game");
    assert_eq!(r.read("Data/SKSE/Plugins/a.ini"), b"a2");
    assert_eq!(r.read("Data/textures/zz last.dds"), b"last");
    deploy::unload(&r.game).unwrap();
    assert_eq!(r.vanilla(), before);
}

#[test]
fn a_journal_from_before_v0_11_still_updates_and_unloads() {
    let r = rig();
    let before = r.vanilla();
    let v1 = r.pack(&[("Data/Mod.esp", b"esp"), ("Data/SKSE/Plugins/b.ini", b"b1")]);
    r.enable(&v1);
    // Written again the way v0.10 wrote it: the bare list, no hashes, no backup names.
    let path = r.game.root.join(".skyrim-mod-sync/journal.json");
    let mut j: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let mut ops = j["ops"].take();
    for op in ops.as_array_mut().unwrap() {
        let op = op.as_object_mut().unwrap();
        op.remove("hash");
        op.remove("backup");
    }
    fs::write(&path, serde_json::to_vec(&ops).unwrap()).unwrap();
    r.put("Data/SKSE/Plugins/b.ini", b"b mine");
    let v2 = r.pack(&[
        ("Data/Mod.esp", b"esp 2"),
        ("Data/SKSE/Plugins/b.ini", b"b1"),
    ]);
    let (plan, _) = r.enable(&v2);
    assert!(plan.update.is_some());
    assert_eq!(r.read("Data/Mod.esp"), b"esp 2");
    assert_eq!(r.read("Data/SKSE/Plugins/b.ini"), b"b mine");
    deploy::unload(&r.game).unwrap();
    assert_eq!(r.vanilla(), before);
    r.enable(&v2);
    assert_eq!(r.read("Data/SKSE/Plugins/b.ini"), b"b mine");
}

/// A pack with the player's own Skyrim.esm as a base file (not in the store: only theirs has it).
fn with_base(r: &Rig, files: &[(&str, &[u8])]) -> Pack {
    let mut pack = r.pack(files);
    let esm = blake3::hash(b"esm").to_hex().to_string();
    pack.files.push(Entry {
        path: "Data/Skyrim.esm".into(),
        size: 3,
        hash: esm,
        r#mod: None,
        from: From::Base,
    });
    pack
}

/// The journal as v0.10 wrote it: the bare list, no hashes, backup names or `same` ops.
fn as_v0_10(r: &Rig) {
    let path = r.game.root.join(".skyrim-mod-sync/journal.json");
    let mut j: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let mut ops = j["ops"].take();
    let ops: Vec<serde_json::Value> = ops
        .as_array_mut()
        .unwrap()
        .drain(..)
        .filter(|op| op["op"] != "same")
        .map(|mut op| {
            let o = op.as_object_mut().unwrap();
            o.remove("hash");
            o.remove("backup");
            op
        })
        .collect();
    fs::write(&path, serde_json::to_vec(&ops).unwrap()).unwrap();
}

#[test]
fn disable_after_a_v0_10_enable_leaves_the_players_own_game_files_in_place() {
    let r = rig();
    let before = r.vanilla();
    let pack = with_base(&r, &[("Data/Mod.esp", b"esp")]);
    r.enable(&pack);
    as_v0_10(&r);
    deploy::unload(&r.game).unwrap();
    assert_eq!(r.read("Data/Skyrim.esm"), b"esm", "not swept into kept/");
    assert_eq!(r.vanilla(), before);
    let plan = r.plan(&pack);
    assert!(plan.missing.is_empty(), "nothing to download again");
}

#[test]
fn an_update_over_a_v0_10_journal_never_takes_the_players_game_files() {
    let r = rig();
    let before = r.vanilla();
    r.enable(&with_base(&r, &[("Data/Mod.esp", b"esp")]));
    as_v0_10(&r);
    let (plan, _) = r.enable(&with_base(&r, &[("Data/Mod.esp", b"esp 2")]));
    assert!(plan.update.is_some());
    deploy::unload(&r.game).unwrap();
    assert_eq!(r.read("Data/Skyrim.esm"), b"esm", "not deleted");
    assert_eq!(r.vanilla(), before);
}

/// A pack whose Skyrim.esm is the host's other version (a base file the store has).
fn with_host_esm(r: &Rig, files: &[(&str, &[u8])], esm: &[u8]) -> Pack {
    let mut all = files.to_vec();
    all.push(("Data/Skyrim.esm", esm));
    let mut pack = r.pack(&all);
    for e in &mut pack.files {
        if e.path == "Data/Skyrim.esm" {
            e.from = From::Base;
        }
    }
    pack
}

#[test]
fn an_update_over_a_v0_10_journal_that_replaces_a_game_file_backs_up_the_players() {
    let r = rig();
    let before = r.vanilla();
    r.enable(&with_base(&r, &[("Data/Mod.esp", b"esp")]));
    as_v0_10(&r);
    let (plan, _) = r.enable(&with_host_esm(&r, &[("Data/Mod.esp", b"esp")], b"esm 2"));
    assert!(plan.update.is_some());
    assert_eq!(r.read("Data/Skyrim.esm"), b"esm 2");
    deploy::unload(&r.game).unwrap();
    assert_eq!(r.read("Data/Skyrim.esm"), b"esm", "the player's own back");
    assert_eq!(r.vanilla(), before);
}

#[test]
fn a_v0_10_players_own_mod_file_the_next_version_drops_stays_theirs() {
    let r = rig();
    write(&r.game.root, "Data/Shared.esp", b"shared");
    let before = r.vanilla();
    r.enable(&with_base(
        &r,
        &[("Data/Mod.esp", b"esp"), ("Data/Shared.esp", b"shared")],
    ));
    as_v0_10(&r);
    let (plan, _) = r.enable(&with_base(&r, &[("Data/Mod.esp", b"esp 2")]));
    assert!(plan.update.is_some());
    deploy::unload(&r.game).unwrap();
    assert_eq!(r.read("Data/Shared.esp"), b"shared", "not swept into kept/");
    assert_eq!(r.vanilla(), before);
}

#[test]
fn a_kept_game_file_in_another_version_is_the_original_the_hosts_goes_over() {
    let r = rig();
    let before = r.vanilla();
    let pack = with_host_esm(&r, &[("Data/Mod.esp", b"esp")], b"esm 2");
    let key = blake3::hash(b"Big").to_hex().to_string();
    let kept = r.game.root.join(".skyrim-mod-sync/kept").join(&key[..16]);
    fs::create_dir_all(kept.join("files/Data")).unwrap();
    fs::rename(
        r.game.root.join("Data/Skyrim.esm"),
        kept.join("files/Data/Skyrim.esm"),
    )
    .unwrap();
    fs::write(kept.join("kept.json"), br#"{"pack":"Big"}"#).unwrap();
    r.enable(&pack);
    assert_eq!(r.read("Data/Skyrim.esm"), b"esm 2");
    deploy::unload(&r.game).unwrap();
    assert_eq!(r.vanilla(), before, "the player's own Skyrim.esm is back");
}

#[test]
fn game_files_an_earlier_disable_kept_come_back_instead_of_downloading() {
    let r = rig();
    let before = r.vanilla();
    let pack = with_base(&r, &[("Data/Mod.esp", b"esp")]);
    // What v0.11.0-0.11.3 did to a v0.10 friend: their Skyrim.esm moved into kept/.
    let key = blake3::hash(b"Big").to_hex().to_string();
    let kept = r.game.root.join(".skyrim-mod-sync/kept").join(&key[..16]);
    fs::create_dir_all(kept.join("files/Data")).unwrap();
    fs::rename(
        r.game.root.join("Data/Skyrim.esm"),
        kept.join("files/Data/Skyrim.esm"),
    )
    .unwrap();
    fs::write(kept.join("kept.json"), br#"{"pack":"Big"}"#).unwrap();
    let plan = r.plan(&pack);
    assert!(plan.missing.is_empty(), "{:?}", plan.missing);
    r.enable(&pack);
    assert_eq!(r.read("Data/Skyrim.esm"), b"esm");
    deploy::unload(&r.game).unwrap();
    assert_eq!(r.vanilla(), before, "theirs again, in the game");
}

// A game folder Vortex deployed (`sms host vortex`).

fn md5_hex(bytes: &[u8]) -> String {
    use md5::Digest;
    md5::Md5::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn hash_of(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

fn manifest(files: &[(&str, &str)]) -> Vec<u8> {
    let files: Vec<serde_json::Value> = files
        .iter()
        .map(|(rel, source)| serde_json::json!({"relPath": rel, "source": source, "target": ""}))
        .collect();
    serde_json::to_vec(&serde_json::json!({"version": 1, "files": files})).unwrap()
}

/// A Vortex install: archives in downloads/, the deployed game, its manifests, settings, a collection.
struct Vortex {
    _dir: tempfile::TempDir,
    root: PathBuf,
    opts: crate::vortex::Options,
    host: Host,
}

fn vortex_world() -> Vortex {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    // ModA: a FOMOD-style archive (its files under an option folder, renamed by the installer).
    let mod_a = zip(&[
        ("fomod/ModuleConfig.xml", b"<config/>"),
        ("00 Core/A.esp", b"a-plugin"),
        ("00 Core/textures/a.dds", b"a-texture"),
        ("00 Core/textures/shared.dds", b"shared"),
        ("01 Option/A - Option.esp", b"a-option"),
    ]);
    // Other: holds the same shared bytes (its own mod), Nexus ids too.
    let other = zip(&[("textures/shared.dds", b"shared"), ("Other.esp", b"other")]);
    // NoIds: in no collection, so its files come from the host.
    let no_ids = zip(&[("NoIds.esp", b"no-ids")]);
    // The Runtime Swapper's root files, in a 7z.
    let srs_src = root.join("srs-src");
    write(&srs_src, "SkyrimRuntimeSwapper.exe", b"swapper");
    write(&srs_src, "version.dll", b"proxy");
    write(&srs_src, "RuntimeSwap/manifest.json", br#"{"files": []}"#);
    let downloads = root.join("downloads");
    fs::create_dir_all(&downloads).unwrap();
    sevenz_rust2::compress_to_path(&srs_src, downloads.join("SRS-189855-1-4-0.7z")).unwrap();
    let srs = fs::read(downloads.join("SRS-189855-1-4-0.7z")).unwrap();
    fs::write(downloads.join("ModA-100-1-0-1700000000.zip"), &mod_a).unwrap();
    fs::write(downloads.join("Other-200-1-0.zip"), &other).unwrap();
    fs::write(downloads.join("NoIds-300-1.zip"), &no_ids).unwrap();
    // Edited: its only file was changed after install; its archive is known by its name alone.
    fs::write(
        downloads.join("Edited-500-1.zip"),
        zip(&[("Edited.ini", b"x=1")]),
    )
    .unwrap();
    fs::write(
        downloads.join("Broken-400-1.zip"),
        b"PK\x03\x04 not really a zip",
    )
    .unwrap();
    let collection = serde_json::json!({
        "info": {"name": "Fake Collection", "domainName": "skyrimspecialedition"},
        "mods": [
            {"name": "ModA", "source": {"type": "nexus", "modId": 100, "fileId": 1001, "md5": md5_hex(&mod_a)}},
            {"name": "Other", "source": {"type": "nexus", "modId": 200, "fileId": 2001, "md5": md5_hex(&other)}},
            {"name": "SRS", "source": {"type": "nexus", "modId": 189855, "fileId": 9, "md5": md5_hex(&srs)}},
        ]
    });
    write(
        &root,
        "collection.json",
        &serde_json::to_vec(&collection).unwrap(),
    );

    let g = root.join("game");
    write(&g, "SkyrimSE.exe", b"exe");
    write(&g, "SkyrimSELauncher.exe", b"launcher");
    write(&g, "Data/Skyrim.esm", b"esm");
    write(&g, "Data/A.esp", b"a-plugin");
    write(&g, "Data/textures/a.dds", b"a-texture, edited by hand");
    write(&g, "Data/textures/shared.dds", b"shared");
    write(&g, "Data/Other.esp", b"other");
    write(&g, "Data/NoIds.esp", b"no-ids");
    write(&g, "Data/meshes/lost.nif", b"in no archive");
    write(&g, "Data/Edited.ini", b"x=2");
    write(&g, "Data/__folder_managed_by_vortex", b"");
    write(&g, "Data/SKSE/Plugins/cache.bin", b"generated");
    write(&g, "Data/ShaderCache/x.bin", b"generated");
    write(&g, "Data/SKSE/Plugins/x.log", b"log");
    write(&g, "d3dcompiler_47.dll", b"compiler");
    write(&g, "SkyrimRuntimeSwapper.exe", b"swapper");
    write(&g, "version.dll", b"proxy");
    write(&g, "RuntimeSwap/manifest.json", br#"{"files": []}"#);
    write(
        &g,
        "Data/vortex.deployment.json",
        &manifest(&[
            ("A.esp", "ModA-100-1-0-1700000000"),
            ("textures\\a.dds", "ModA-100-1-0-1700000000"),
            ("textures\\shared.dds", "ModA-100-1-0-1700000000"),
            ("Other.esp", "Other mod 200 1.0 tag"),
            ("NoIds.esp", "NoIds-300-1"),
            ("meshes\\lost.nif", "ModA-100-1-0-1700000000"),
            ("Edited.ini", "Edited-500-1"),
        ]),
    );
    write(
        &g,
        "vortex.deployment.dinput.json",
        &manifest(&[
            ("SkyrimRuntimeSwapper.exe", "SRS 189855 v1.4.0 tag"),
            ("version.dll", "SRS 189855 v1.4.0 tag"),
            ("RuntimeSwap\\manifest.json", "SRS 189855 v1.4.0 tag"),
        ]),
    );
    write(
        &root,
        "local/Plugins.txt",
        b"# comment\n*A.esp\n*Other.esp\n*NoIds.esp\n",
    );
    write(
        &root,
        "before/Skyrim.ini",
        b"[General]\nuGridsToLoad=5\nsLanguage=ENGLISH\n[Display]\nfShadowDistance=8000\n",
    );
    write(
        &root,
        "docs/Skyrim.ini",
        b"[General]\nuGridsToLoad=7\nsLanguage=ENGLISH\nbAlwaysActive=1\n[Display]\nfShadowDistance=8000\n",
    );
    write(
        &root,
        "before/SkyrimPrefs.ini",
        b"[Display]\niSize W=1920\n[Grass]\nfGrassFadeRange=3000\n[AudioMenu]\nfVal0=1.0\n",
    );
    write(
        &root,
        "docs/SkyrimPrefs.ini",
        b"[Display]\niSize W=2560\n[Grass]\nfGrassFadeRange=6144\n[AudioMenu]\nfVal0=0.3\n[Bethesda.net]\nuPersistentUuidData0=123\n",
    );
    write(
        &root,
        "host-files.txt",
        b"# mine\nd3dcompiler_47.dll\nnothing/*.dll\n",
    );
    let opts = crate::vortex::Options {
        game: g,
        mods: None,
        downloads,
        local: root.join("local"),
        documents: root.join("docs"),
        ini_before: Some(root.join("before")),
        collections: vec![root.join("collection.json")],
        host_files: Some(root.join("host-files.txt")),
        add: vec![],
        name: None,
        work: root.join("work"),
        threads: 2,
    };
    Vortex {
        host: Host {
            dir: root.join("host"),
        },
        _dir: dir,
        root,
        opts,
    }
}

#[test]
fn vortex_files_match_archive_members_by_content_and_the_rest_is_reviewed() {
    let v = vortex_world();
    let (published, report) = crate::vortex::convert(&v.opts, &v.host).unwrap();
    let pack = &published.pack;
    pack.validate().unwrap();
    assert_eq!(pack.name, "Fake Collection");
    let entry = |p: &str| pack.files.iter().find(|e| e.path == p);
    let archive_of = |p: &str| match &entry(p).unwrap().from {
        From::Archive { archive, member } => {
            (pack.archive(archive).unwrap().name.clone(), member.clone())
        }
        other => panic!("{p}: {other:?}"),
    };
    // Renamed and moved by the installer: matched by content.
    assert_eq!(
        archive_of("Data/A.esp"),
        ("ModA-100-1-0-1700000000.zip".into(), "00 Core/A.esp".into())
    );
    // The same bytes in two archives: the mod's own wins.
    assert_eq!(
        archive_of("Data/textures/shared.dds").0,
        "ModA-100-1-0-1700000000.zip"
    );
    // A mod folder named otherwise still finds its archive by what it holds.
    assert_eq!(archive_of("Data/Other.esp").0, "Other-200-1-0.zip");
    // Edited by hand: reviewed, and the pack names the archive's version.
    let edited = report
        .differs
        .iter()
        .find(|r| r.path == "Data/textures/a.dds")
        .unwrap();
    assert_eq!(edited.outcome, "archive_version");
    assert_eq!(
        entry("Data/textures/a.dds").unwrap().hash,
        hash_of(b"a-texture")
    );
    assert_eq!(
        archive_of("Data/textures/a.dds").1,
        "00 Core/textures/a.dds"
    );
    let edited = report
        .differs
        .iter()
        .find(|r| r.path == "Data/Edited.ini")
        .unwrap();
    assert_eq!(edited.outcome, "archive_version");
    assert_eq!(entry("Data/Edited.ini").unwrap().hash, hash_of(b"x=1"));
    // Deployed, in no archive at all: reviewed, not shipped.
    let lost = report
        .differs
        .iter()
        .find(|r| r.path == "Data/meshes/lost.nif")
        .unwrap();
    assert_eq!(lost.outcome, "no_archive_version");
    assert!(entry("Data/meshes/lost.nif").is_none());
    // No Nexus ids: the host sends it (from the archive), and the review names the archive.
    assert_eq!(entry("Data/NoIds.esp").unwrap().from, From::Host);
    assert!(published.members.contains_key(&hash_of(b"no-ids")));
    assert!(report
        .archives_without_ids
        .iter()
        .any(|a| a["archive"] == "NoIds-300-1.zip"));
    assert_eq!(report.unreadable_archives[0]["archive"], "Broken-400-1.zip");
    // Host-listed: from the host's own file. A pattern naming nothing is reported.
    assert_eq!(entry("d3dcompiler_47.dll").unwrap().from, From::Host);
    assert!(published.local.contains_key(&hash_of(b"compiler")));
    assert_eq!(
        report.host_patterns_unused,
        vec!["nothing/*.dll".to_owned()]
    );
    // Generated files, logs, Vortex's markers and the launcher: skipped, by reason and folder.
    for p in [
        "Data/SKSE/Plugins/cache.bin",
        "Data/ShaderCache/x.bin",
        "Data/SKSE/Plugins/x.log",
        "Data/__folder_managed_by_vortex",
        "Data/vortex.deployment.json",
        "SkyrimSELauncher.exe",
    ] {
        assert!(entry(p).is_none(), "{p}");
    }
    let skipped = &report.skipped["not deployed by Vortex, in no archive"];
    assert_eq!(skipped["Data/SKSE"], 1);
    assert_eq!(skipped["Data/ShaderCache"], 1);
    assert_eq!(
        report.skipped["Vortex's own files"].values().sum::<usize>(),
        3
    );
    assert_eq!(
        report.skipped["game executables (never in a pack)"]["(game folder)"],
        1
    );
    // The base files as base.
    assert_eq!(entry("Data/Skyrim.esm").unwrap().from, From::Base);
    assert_eq!(entry("SkyrimSE.exe").unwrap().from, From::Base);
    // The Runtime Swapper stays out: the pack carries the game as it is downgraded.
    for p in [
        "SkyrimRuntimeSwapper.exe",
        "version.dll",
        "RuntimeSwap/manifest.json",
    ] {
        assert!(entry(p).is_none(), "{p}");
    }
    // Plugins as the game has them; INI keys the mods changed, without the player's own.
    assert_eq!(pack.plugins, vec!["*A.esp", "*Other.esp", "*NoIds.esp"]);
    assert_eq!(pack.ini["Skyrim.ini"]["General"]["uGridsToLoad"], "7");
    assert_eq!(pack.ini["Skyrim.ini"]["General"]["bAlwaysActive"], "1");
    assert!(!pack.ini["Skyrim.ini"]["General"].contains_key("sLanguage"));
    assert!(!pack.ini["Skyrim.ini"].contains_key("Display"));
    assert_eq!(
        pack.ini["SkyrimPrefs.ini"]["Grass"]["fGrassFadeRange"],
        "6144"
    );
    assert_eq!(pack.ini["SkyrimPrefs.ini"].len(), 1);
    assert_eq!(report.ini_excluded.len(), 3);
    // Archives the pack uses only: ModA and Other (with ids); the Runtime Swapper's is left out.
    let mut names: Vec<&str> = pack.archives.iter().map(|a| a.name.as_str()).collect();
    names.sort();
    assert_eq!(names, ["ModA-100-1-0-1700000000.zip", "Other-200-1-0.zip"]);
    assert!(matches!(
        &pack.archive(&hash_of(&mod_a_bytes(&v))).unwrap().origin,
        Origin::Nexus {
            r#mod: 100,
            file: 1001,
            ..
        }
    ));
}

fn mod_a_bytes(v: &Vortex) -> Vec<u8> {
    fs::read(v.opts.downloads.join("ModA-100-1-0-1700000000.zip")).unwrap()
}

#[test]
fn a_mod_archive_put_on_top_is_sent_by_the_host_and_loads_last() {
    let mut v = vortex_world();
    let coop = zip(&[
        ("Coop.esp", b"coop-plugin"),
        ("SKSE/Plugins/Coop.dll", b"coop-dll"),
        ("textures/a.dds", b"coop-texture"),
    ]);
    write(&v.root, "Coop-1.0.zip", &coop);
    v.opts.add = vec![v.root.join("Coop-1.0.zip")];
    let (published, report) = crate::vortex::convert(&v.opts, &v.host).unwrap();
    let pack = &published.pack;
    for (path, bytes) in [
        ("Data/Coop.esp", &b"coop-plugin"[..]),
        ("Data/SKSE/Plugins/Coop.dll", b"coop-dll"),
        // It wins over the Vortex mod's file at the same path.
        ("Data/textures/a.dds", b"coop-texture"),
    ] {
        let e: Vec<_> = pack.files.iter().filter(|e| e.path == path).collect();
        assert_eq!(e.len(), 1, "{path}");
        assert_eq!(
            (&e[0].from, e[0].hash.clone()),
            (&From::Host, hash_of(bytes))
        );
        let on_disk = published.file(&e[0].hash).unwrap().unwrap();
        assert_eq!(fs::read(on_disk).unwrap(), bytes, "{path}");
    }
    assert_eq!(pack.plugins.last().unwrap(), "*Coop.esp");
    assert_eq!(pack.loadorder.last().unwrap(), "Coop.esp");
    assert_eq!(report.added.len(), 3);
}

#[test]
fn a_vortex_file_the_host_lists_is_a_host_file_and_a_second_run_reads_no_archive() {
    let v = vortex_world();
    crate::vortex::convert(&v.opts, &v.host).unwrap();
    let index = v
        .opts
        .work
        .join("archives/ModA-100-1-0-1700000000.zip.json");
    let listed = fs::metadata(&index).unwrap().modified().unwrap();
    write(
        &v.root,
        "host-files.txt",
        b"d3dcompiler_47.dll\nData/textures/a.dds\n",
    );
    let (published, report) = crate::vortex::convert(&v.opts, &v.host).unwrap();
    assert_eq!(fs::metadata(&index).unwrap().modified().unwrap(), listed);
    let e = published
        .pack
        .files
        .iter()
        .find(|e| e.path == "Data/textures/a.dds")
        .unwrap();
    assert_eq!(
        (&e.from, e.hash.as_str()),
        (&From::Host, hash_of(b"a-texture, edited by hand").as_str())
    );
    assert!(!report
        .differs
        .iter()
        .any(|r| r.path == "Data/textures/a.dds"));
}

#[test]
fn a_swapper_game_gives_its_downgraded_files_once_they_are_there() {
    let v = vortex_world();
    let game = &v.opts.game;
    let installed = fs::read(game.join("Data/Skyrim.esm")).unwrap();
    let manifest = serde_json::json!({"sourceVersion": "1.7.104", "targetVersion": "1.6.1170", "files": [
        {"path": "Data/Skyrim.esm", "sourceSha256": sha256_hex(&installed), "targetSha256": sha256_hex(b"esm 1.6")},
        {"path": "SkyrimSELauncher.exe", "sourceSha256": "0".repeat(64), "targetSha256": "1".repeat(64)},
    ]});
    write(
        game,
        "RuntimeSwap/manifest.json",
        &serde_json::to_vec(&manifest).unwrap(),
    );
    // As installed: refused, and it says to start Skyrim.
    let e = crate::vortex::convert(&v.opts, &v.host).err().unwrap();
    assert_eq!(e.code, "runtime_not_downgraded");
    assert!(e.message.contains("Data/Skyrim.esm") && !e.message.contains("Launcher"));
    // While Skyrim runs the file is the downgraded one: the pack names it, the host sends the copy.
    write(game, "Data/Skyrim.esm", b"esm 1.6");
    let (published, _) = crate::vortex::convert(&v.opts, &v.host).unwrap();
    let esm = |p: &crate::peer::Published| {
        p.pack
            .files
            .iter()
            .find(|e| e.path == "Data/Skyrim.esm")
            .unwrap()
            .clone()
    };
    assert_eq!(esm(&published).hash, hash_of(b"esm 1.6"));
    assert_eq!(esm(&published).from, From::Base);
    let copy = &published.local[&hash_of(b"esm 1.6")];
    assert!(copy.starts_with(&v.host.dir) && fs::read(copy).unwrap() == b"esm 1.6");
    // Skyrim closed, the game is as installed again: the kept copy still serves.
    write(game, "Data/Skyrim.esm", &installed);
    let (again, _) = crate::vortex::convert(&v.opts, &v.host).unwrap();
    assert_eq!(esm(&again).hash, hash_of(b"esm 1.6"));
}

#[test]
fn a_friend_on_the_steam_version_gets_a_downgraded_file_as_a_small_patch() {
    let v = vortex_world();
    let game = &v.opts.game;
    // Bytes that do not compress; the downgraded version differs in a few places.
    let mut x = 7u64;
    let installed: Vec<u8> = (0..300_000)
        .map(|_| {
            x = x
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (x >> 33) as u8
        })
        .collect();
    let mut downgraded = installed.clone();
    for i in (0..downgraded.len()).step_by(50_000) {
        downgraded[i] ^= 0xff;
    }
    let manifest = serde_json::json!({"sourceVersion": "1.7.104", "targetVersion": "1.6.1170", "files": [
        {"path": "Data/Skyrim.esm", "sourceSha256": sha256_hex(&installed), "targetSha256": sha256_hex(&downgraded)},
    ]});
    write(
        game,
        "RuntimeSwap/manifest.json",
        &serde_json::to_vec(&manifest).unwrap(),
    );
    // While Skyrim runs the game only has the downgraded file: no patch can be made yet.
    write(game, "Data/Skyrim.esm", &downgraded);
    let (running, _) = crate::vortex::convert(&v.opts, &v.host).unwrap();
    assert!(running.pack.patches.is_empty());
    // As installed again: a patch from the installed file to the kept downgraded copy.
    write(game, "Data/Skyrim.esm", &installed);
    let (mut published, report) = crate::vortex::convert(&v.opts, &v.host).unwrap();
    let patch = published.pack.patches[0].clone();
    assert_eq!(
        (patch.file.clone(), patch.base.clone()),
        (hash_of(&downgraded), hash_of(&installed))
    );
    assert!(patch.size < 5_000, "{}", patch.size);
    assert_eq!((report.patches, report.patched_bytes), (1, 300_000));
    // Running again the patch from before serves.
    write(game, "Data/Skyrim.esm", &downgraded);
    let (again, _) = crate::vortex::convert(&v.opts, &v.host).unwrap();
    assert_eq!(again.pack.patches, vec![patch.clone()]);
    // A file of the host's that compresses, for the transfer below.
    let text: Vec<u8> = b"the same line again and again\n".repeat(10_000);
    write(&v.root, "big.txt", &text);
    published
        .local
        .insert(hash_of(&text), v.root.join("big.txt"));
    let extracted = published.extracted.clone();

    let addr: SocketAddr = {
        let l = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap()
    };
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = std::sync::mpsc::channel();
    let (key, flag, pack) = (v.host.key().unwrap(), stop.clone(), published.pack.clone());
    std::thread::spawn(move || {
        peer::serve(
            key,
            published,
            None,
            Some(addr),
            None,
            |_| tx.send(()).unwrap(),
            || flag.load(Ordering::Relaxed),
        )
        .unwrap()
    });
    rx.recv().unwrap();

    // A friend with the game as Steam installs it.
    let f = v.root.join("friend");
    for e in &pack.files {
        if e.from == From::Base && e.path != "Data/Skyrim.esm" {
            write(
                &f,
                &format!("game/{}", e.path),
                &fs::read(game.join(&e.path)).unwrap(),
            );
        }
    }
    write(&f, "game/Data/Skyrim.esm", &installed);
    fs::create_dir_all(f.join("local")).unwrap();
    fs::create_dir_all(f.join("docs")).unwrap();
    let friend = Game {
        root: f.join("game"),
        local: f.join("local"),
        documents: f.join("docs"),
        keep_yours: vec![],
    };
    let store = Store::open(&f.join("store")).unwrap();
    let net = Net::with("http://127.0.0.1:1", "http://127.0.0.1:1", false, None).unwrap();
    let synced = sync::sync(&pack, &friend, &store, &net, Some(addr), None).unwrap();
    assert!(store.has(&hash_of(&downgraded), 300_000));
    let from_host = synced["host_bytes"].as_u64().unwrap();
    assert!(from_host < 300_000, "the patch, not the file: {synced}");

    // A large file that compresses travels compressed, and arrives as it was.
    peer::fetch_files(
        &pack.host,
        Some(addr),
        &store,
        &[(hash_of(&text), text.len() as u64)],
    )
    .unwrap();
    stop.store(true, Ordering::Relaxed);
    assert!(fs::read(store.object(&hash_of(&text))).unwrap() == text);
    assert!(extracted.join(format!("{}.zst", hash_of(&text))).is_file());
    assert!(!store
        .object(&hash_of(&text))
        .with_extension("zpart")
        .exists());
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[test]
fn a_converted_pack_syncs_from_the_hosts_archives_and_loads_the_vortex_files() {
    let v = vortex_world();
    let (published, _) = crate::vortex::convert(&v.opts, &v.host).unwrap();
    // A clean copy of the game: only its base files.
    let f = v.root.join("friend");
    write(&f, "game/SkyrimSE.exe", b"exe");
    write(&f, "game/Data/Skyrim.esm", b"esm");
    fs::create_dir_all(f.join("local")).unwrap();
    fs::create_dir_all(f.join("docs")).unwrap();
    let friend = Game {
        root: f.join("game"),
        local: f.join("local"),
        documents: f.join("docs"),
        keep_yours: vec![],
    };
    let store = Store::open(&f.join("store")).unwrap();
    let net = Net::new(None).unwrap();
    sync::sync(
        &published.pack,
        &friend,
        &store,
        &net,
        None,
        Some(&published),
    )
    .unwrap();
    let plan = deploy::plan(&published.pack, &friend, &mut store.hashes(), |e| {
        store.has(&e.hash, e.size).then(|| store.object(&e.hash))
    })
    .unwrap();
    deploy::load(&friend, &plan, &published.pack.name).unwrap();
    for e in &published.pack.files {
        let got = fs::read(friend.root.join(&e.path)).unwrap();
        assert_eq!(hash_of(&got), e.hash, "{}", e.path);
    }
    assert_eq!(
        fs::read(friend.root.join("Data/A.esp")).unwrap(),
        b"a-plugin"
    );
    // The Runtime Swapper is not in the pack.
    assert!(!friend.root.join("SkyrimRuntimeSwapper.exe").exists());
    let ini = String::from_utf8(fs::read(friend.documents.join("Skyrim.ini")).unwrap()).unwrap();
    assert!(ini.contains("uGridsToLoad=7"));
}

/// The end-to-end check on a real converted install (run by hand: `cargo test --release -- --ignored
/// real_vortex`). SMS_E2E_PUBLISHED: published.json; SMS_E2E_DIR: a folder with game/ (a copy of the
/// base game only), local/, docs/; SMS_E2E_VORTEX: the Vortex-deployed game; SMS_E2E_HASHES: the
/// converter's hashes.json. Host files are copied into the store (never linked to the host's files),
/// archive members come from the host's downloads, nothing from the network. Writes e2e.json.
#[test]
#[ignore]
fn real_vortex_pack_enables_into_a_clean_copy() {
    use rayon::prelude::*;
    use std::time::Instant;
    let env = |k: &str| PathBuf::from(std::env::var(k).unwrap_or_else(|_| panic!("{k}")));
    let dir = env("SMS_E2E_DIR");
    let vortex = env("SMS_E2E_VORTEX");
    let mut published: peer::Published =
        crate::files::read_json(&env("SMS_E2E_PUBLISHED")).unwrap();
    let game = Game {
        root: dir.join("game"),
        local: dir.join("local"),
        documents: dir.join("docs"),
        keep_yours: vec![],
    };
    let store = Store::open(&dir.join("store")).unwrap();
    let mut times = serde_json::Map::new();
    let t = Instant::now();
    let local = std::mem::take(&mut published.local);
    let wanted: std::collections::HashSet<&str> = published
        .pack
        .files
        .iter()
        .filter(|e| e.from != From::Base || !game.root.join(&e.path).is_file())
        .map(|e| e.hash.as_str())
        .collect();
    for (hash, path) in &local {
        if wanted.contains(hash.as_str()) && !store.object(hash).is_file() {
            store.put(&mut fs::File::open(path).unwrap(), hash).unwrap();
        }
    }
    times.insert("copy_host_files".into(), t.elapsed().as_secs_f64().into());
    let t = Instant::now();
    let net = Net::new(None).unwrap();
    let synced = sync::sync(&published.pack, &game, &store, &net, None, Some(&published)).unwrap();
    times.insert("sync".into(), t.elapsed().as_secs_f64().into());
    let t = Instant::now();
    let mut cache = store.hashes();
    let plan = deploy::plan(&published.pack, &game, &mut cache, |e| {
        store.has(&e.hash, e.size).then(|| store.object(&e.hash))
    })
    .unwrap();
    times.insert("plan".into(), t.elapsed().as_secs_f64().into());
    let t = Instant::now();
    let loaded = deploy::load(&game, &plan, &published.pack.name).unwrap();
    deploy::remember(&game, &plan, &mut cache).unwrap();
    times.insert("load".into(), t.elapsed().as_secs_f64().into());
    let journal = fs::metadata(game.root.join(".skyrim-mod-sync/journal.json"))
        .map(|m| m.len())
        .unwrap_or(0);

    // Every pack path present with the pack's bytes; against the Vortex folder's bytes.
    let t = Instant::now();
    let real: BTreeMap<String, PathBuf> = crate::files::walk(&game.root)
        .unwrap()
        .into_iter()
        .map(|(rel, p)| (rel.to_lowercase(), p))
        .collect();
    let checks: Vec<(String, Option<String>, String)> = published
        .pack
        .files
        .par_iter()
        .map(|e| {
            let got = real
                .get(&e.path.to_lowercase())
                .map(|p| crate::hash::file(p).unwrap().1);
            (e.path.clone(), got, e.hash.clone())
        })
        .collect();
    let missing: Vec<&String> = checks
        .iter()
        .filter(|c| c.1.is_none())
        .map(|c| &c.0)
        .collect();
    let wrong: Vec<&String> = checks
        .iter()
        .filter(|c| c.1.as_ref().is_some_and(|h| *h != c.2))
        .map(|c| &c.0)
        .collect();
    let mut deployed = crate::hash::Cache::open(&env("SMS_E2E_HASHES"));
    let vortex_files = crate::files::walk(&vortex).unwrap();
    let by_fold: BTreeMap<String, (&String, &PathBuf)> = vortex_files
        .iter()
        .map(|(rel, p)| (rel.to_lowercase(), (rel, p)))
        .collect();
    let mut differs_from_vortex = vec![];
    let mut not_in_vortex = vec![];
    let in_both: Vec<(&String, &PathBuf, &String)> = checks
        .iter()
        .filter_map(|(path, _, hash)| match by_fold.get(&path.to_lowercase()) {
            Some((_, p)) => Some((path, *p, hash)),
            None => {
                not_in_vortex.push(path.clone());
                None
            }
        })
        .collect();
    let sums = deployed
        .many(&in_both.iter().map(|x| x.1.clone()).collect::<Vec<_>>())
        .unwrap();
    for ((path, _, hash), (_, h)) in in_both.iter().zip(sums) {
        if **hash != h {
            differs_from_vortex.push((*path).clone());
        }
    }
    let pack_paths: std::collections::HashSet<String> = published
        .pack
        .files
        .iter()
        .map(|e| e.path.to_lowercase())
        .collect();
    let mut lacks: BTreeMap<String, usize> = BTreeMap::new();
    let mut lacks_all = vec![];
    for (fold, (rel, _)) in &by_fold {
        if !pack_paths.contains(fold) {
            let parts: Vec<&str> = rel.split('/').collect();
            let folder = if parts.len() == 1 {
                "(game folder)".to_owned()
            } else {
                parts[..(parts.len() - 1).min(2)].join("/")
            };
            *lacks.entry(folder).or_default() += 1;
            lacks_all.push((*rel).clone());
        }
    }
    times.insert("compare".into(), t.elapsed().as_secs_f64().into());
    let out = serde_json::json!({
        "pack_files": published.pack.files.len(),
        "synced": synced,
        "loaded": loaded,
        "journal_bytes": journal,
        "ops": plan.ops.len(),
        "seconds": times,
        "missing_in_copy": missing,
        "wrong_bytes_in_copy": wrong,
        "differs_from_vortex": differs_from_vortex,
        "pack_paths_not_in_vortex": not_in_vortex,
        "vortex_files_the_pack_lacks": lacks,
        "vortex_files_the_pack_lacks_all": lacks_all,
    });
    fs::write(
        dir.join("e2e.json"),
        serde_json::to_vec_pretty(&out).unwrap(),
    )
    .unwrap();
    assert!(missing.is_empty() && wrong.is_empty(), "see e2e.json");
}

#[test]
fn host_file_patterns() {
    use crate::vortex::matches;
    assert!(matches("d3dcompiler_47.dll", "D3DCompiler_47.dll"));
    assert!(matches(
        "Data/SKSE/Plugins/*.ini",
        "Data/SKSE/Plugins/a.ini"
    ));
    assert!(matches("Data/*.esp", "Data/x/y.esp"));
    assert!(matches("Data\\Occ_?.esp", "Data/Occ_1.esp"));
    assert!(!matches("Data/*.esp", "Data/a.esm"));
}

/// A web server with one file at any path; with `ranges` it answers Range requests (206), else it
/// always sends the whole file. Returns its address and the Range header of each request so far.
fn file_server(body: Vec<u8>, ranges: bool) -> (String, Arc<Mutex<Vec<Option<String>>>>) {
    file_server_after(body, ranges, std::time::Duration::ZERO)
}

/// A file server that waits before each answer, like a far or busy one.
fn file_server_after(
    body: Vec<u8>,
    ranges: bool,
    wait: std::time::Duration,
) -> (String, Arc<Mutex<Vec<Option<String>>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let asked = Arc::new(Mutex::new(vec![]));
    let seen = asked.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { continue };
            let mut reader = BufReader::new(s.try_clone().unwrap());
            let (mut line, mut range) = (String::new(), None);
            while reader.read_line(&mut line).unwrap_or(0) > 2 {
                if let Some(r) = line.to_lowercase().strip_prefix("range: bytes=") {
                    range = Some(r.trim().to_owned());
                }
                line.clear();
            }
            seen.lock().unwrap().push(range.clone());
            std::thread::sleep(wait);
            let (status, part, extra) = match range.filter(|_| ranges) {
                Some(r) => {
                    let (from, to) = r.split_once('-').unwrap();
                    let from: usize = from.parse().unwrap();
                    let to = to
                        .parse::<usize>()
                        .map_or(body.len(), |t| (t + 1).min(body.len()));
                    (
                        "206 Partial Content",
                        &body[from.min(to)..to],
                        format!(
                            "Content-Range: bytes {from}-{}/{}\r\n",
                            to.saturating_sub(1),
                            body.len()
                        ),
                    )
                }
                None => ("200 OK", &body[..], String::new()),
            };
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n",
                part.len()
            );
            // A reader that stops early (a limit set mid-file) closes the connection: not an error.
            let _ = s
                .write_all(head.as_bytes())
                .and_then(|()| s.write_all(part));
        }
    });
    (base, asked)
}

fn limited_net(bytes_per_second: u64) -> Net {
    let mut net = Net::with("http://unused", "http://unused", false, None).unwrap();
    net.throttle = Arc::new(crate::throttle::Throttle::default());
    net.throttle.set(bytes_per_second);
    net
}

fn some_bytes(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i * 31 % 251) as u8).collect()
}

#[test]
fn a_speed_limit_asks_for_pieces_no_faster_than_the_limit() {
    let body = some_bytes(400_000);
    let (base, asked) = file_server(body.clone(), true);
    let dir = tempfile::tempdir().unwrap();
    let net = limited_net(200_000);
    let start = std::time::Instant::now();
    let path = net
        .download(&format!("{base}/f"), dir.path(), None, None)
        .unwrap();
    let took = start.elapsed().as_secs_f64();
    assert_eq!(fs::read(path).unwrap(), body);
    // 400 KB at 200 KB a second: two seconds, each piece waited for before it is asked.
    assert!((1.8..3.5).contains(&took), "{took}");
    let asked = asked.lock().unwrap();
    assert!(asked.len() >= 12, "{asked:?}");
    for r in asked.iter() {
        let (from, to) = r
            .as_deref()
            .expect("every request names a piece")
            .split_once('-')
            .unwrap();
        let size = to.parse::<u64>().unwrap() + 1 - from.parse::<u64>().unwrap();
        assert!(size <= 32 << 10, "{r:?}");
    }
}

#[test]
fn a_speed_limit_is_reached_where_the_server_is_slow_to_answer() {
    // Each piece costs a wait for the server: pieces grow and the time waited is not lost.
    let body = some_bytes(6_000_000);
    let (base, asked) =
        file_server_after(body.clone(), true, std::time::Duration::from_millis(200));
    let net = limited_net(2_000_000);
    let dir = tempfile::tempdir().unwrap();
    let start = std::time::Instant::now();
    let path = net.download(&base, dir.path(), None, None).unwrap();
    let took = start.elapsed().as_secs_f64();
    assert_eq!(fs::read(path).unwrap(), body);
    assert!((2.6..4.0).contains(&took), "3 seconds at the limit: {took}");
    assert!(asked.lock().unwrap().len() <= 12, "{asked:?}");
}

#[test]
fn a_speed_limit_changed_mid_download_takes_effect_at_once() {
    // Lifted: 2 MB at 100 KB a second would take 20 seconds.
    let body = some_bytes(2_000_000);
    let (base, _) = file_server(body.clone(), true);
    let dir = tempfile::tempdir().unwrap();
    let net = limited_net(100_000);
    let throttle = net.throttle.clone();
    let lift = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(700));
        throttle.set(0);
    });
    let start = std::time::Instant::now();
    let path = net
        .download(&format!("{base}/f"), dir.path(), None, None)
        .unwrap();
    let took = start.elapsed().as_secs_f64();
    lift.join().unwrap();
    assert_eq!(fs::read(path).unwrap(), body);
    assert!((0.6..4.0).contains(&took), "{took}");

    // Set: a download with no limit gets one while it runs, and slows down to it.
    let body = some_bytes(40_000_000);
    let (base, asked) = file_server(body.clone(), true);
    let net = limited_net(0);
    let throttle = net.throttle.clone();
    let (dir2, url) = (tempfile::tempdir().unwrap(), format!("{base}/f"));
    let worker =
        std::thread::spawn(move || net.download(&url, dir2.path(), None, None).map(|_| dir2));
    // Limited before it can finish; then it must be asking for small pieces.
    throttle.set(1_000_000);
    std::thread::sleep(std::time::Duration::from_millis(1500));
    let so_far = asked.lock().unwrap().clone();
    assert!(
        !worker.is_finished(),
        "40 MB cannot be done at 1 MB a second"
    );
    assert!(
        so_far
            .iter()
            .skip(1)
            .all(|r| r.as_deref().is_some_and(|r| !r.ends_with('-'))),
        "{so_far:?}"
    );
    throttle.set(0);
    worker.join().unwrap().unwrap();
}

#[test]
fn a_server_without_ranges_is_slowed_by_reading_slowly() {
    let body = some_bytes(300_000);
    let (base, asked) = file_server(body.clone(), false);
    let dir = tempfile::tempdir().unwrap();
    let net = limited_net(300_000);
    let start = std::time::Instant::now();
    let path = net
        .download(&format!("{base}/f"), dir.path(), None, None)
        .unwrap();
    let took = start.elapsed().as_secs_f64();
    assert_eq!(fs::read(path).unwrap(), body);
    assert!((0.8..3.0).contains(&took), "{took}");
    assert_eq!(
        asked.lock().unwrap().len(),
        1,
        "one request: the whole file"
    );
}

#[test]
fn a_gate_lets_as_many_run_as_its_limit_says_now() {
    let gate = Arc::new(sync::Gate::new(2));
    let (most, stop) = (
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicBool::new(false)),
    );
    let workers: Vec<_> = (0..6)
        .map(|_| {
            let (gate, most, stop) = (gate.clone(), most.clone(), stop.clone());
            std::thread::spawn(move || {
                let _pass = gate.enter();
                most.fetch_max(gate.running(), Ordering::Relaxed);
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            })
        })
        .collect();
    std::thread::sleep(std::time::Duration::from_millis(150));
    assert_eq!((gate.running(), most.load(Ordering::Relaxed)), (2, 2));
    // Raised while they run: more get in.
    gate.set(5);
    std::thread::sleep(std::time::Duration::from_millis(150));
    assert_eq!(gate.running(), 5);
    // Lowered: those running go on, the sixth still waits.
    gate.set(1);
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert_eq!(gate.running(), 5);
    gate.set(6);
    stop.store(true, Ordering::Relaxed);
    for w in workers {
        w.join().unwrap();
    }
    assert_eq!(gate.running(), 0);
}
