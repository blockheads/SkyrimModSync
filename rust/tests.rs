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
        atomic::{AtomicBool, Ordering},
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
fn a_runtime_swapper_pack_leaves_steams_launcher_bethesdas() {
    let w = world();
    let swapper = [
        "version.dll",
        "SkyrimRuntimeSwapper.exe",
        "SkyrimRuntimeSwapper.Native",
        "RuntimeSwap/manifest.json",
    ];
    for f in swapper {
        write(&w.root, &format!("list/B/{f}"), b"swapper");
    }
    let root = swapper.map(|f| format!(r#", "{f}""#)).concat();
    let list = LIST.replace(r#""d3dx9_42.dll""#, &format!(r#""d3dx9_42.dll"{root}"#));
    write(&w.root, "list/modlist.json", list.as_bytes());
    let before = w.friend_tree();
    w.publish();
    let (addr, stop) = w.serve();
    w.sync("github:fake/pack", Some("friend"), Some(addr));
    stop.store(true, Ordering::Relaxed);

    w.load();
    for f in swapper {
        assert_eq!(w.read(f), b"swapper", "{f} at the game root");
    }
    assert_eq!(w.read("skse64_loader.exe"), b"loader");
    assert_eq!(
        w.read("SkyrimSELauncher.exe"),
        b"bethesda",
        "the swapper checks Steam's launcher is Bethesda's"
    );
    let journal = fs::read_to_string(w.friend.root.join(".skyrim-mod-sync/journal.json")).unwrap();
    assert!(!journal.to_lowercase().contains("skyrimselauncher"));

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
fn other_game_files_that_differ_still_stop_the_sync() {
    let w = world();
    write(&w.friend.root, "Data/Skyrim.esm", b"another version");
    w.publish();
    let net = w.net(Some("friend"));
    let pack = sync::fetch_pack("github:fake/pack", &net, None).unwrap();
    let err = sync::sync(&pack, &w.friend, &w.store(), &net, None, None).unwrap_err();
    assert_eq!(err.code, "game_differs");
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
    assert_eq!(st.clean().unwrap(), 5);
    let pack = st.pack().unwrap().unwrap();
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
