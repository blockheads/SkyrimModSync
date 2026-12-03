mod gui;

use clap::{Parser, Subcommand};
use serde_json::{json, Value};
use skyrim_mod_sync::{
    config::{self, Settings},
    deploy::{self, Game},
    files,
    host::Host,
    launch,
    net::Net,
    pack::Pack,
    peer::{self, Inbox, Published},
    reports::{self, Offer},
    size, steam,
    store::Store,
    sync, update, vortex, Error, Result,
};
use std::{
    io::{self, IsTerminal},
    net::SocketAddr,
    path::{Path, PathBuf},
    process::ExitCode,
};

#[derive(Parser)]
#[command(
    version,
    about = "Play Skyrim with your friends' exact mod setup. Run without a command: set up, paste a pack code, play."
)]
struct Cli {
    /// Machine-readable output: one JSON result on stdout, progress on stderr; never prompts.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

const PACK: &str =
    "A pack code (gist id or link), github:OWNER/REPO, a pack URL or file, or a host's code";

#[derive(Subcommand)]
// Parsed once: the size of the biggest command does not matter.
#[allow(clippy::large_enum_variant)]
enum Command {
    /// Choose the game, the folder for mods and your Nexus API key (the first run asks by itself).
    Setup {
        #[arg(long)]
        game: Option<PathBuf>,
        #[arg(long)]
        store: Option<PathBuf>,
        /// The game's AppData/Local/Skyrim Special Edition (found automatically).
        #[arg(long)]
        local: Option<PathBuf>,
        /// The game's Documents/My Games/Skyrim Special Edition (found automatically).
        #[arg(long)]
        documents: Option<PathBuf>,
        /// Read the Nexus API key from one line of standard input.
        #[arg(long)]
        key_stdin: bool,
        /// Archives to download at once (default 16).
        #[arg(long)]
        downloads: Option<usize>,
        /// Archives to unpack at once (default: half the processor's threads, 2 to 8). Each can use
        /// a few hundred MB of memory.
        #[arg(long)]
        unpacks: Option<usize>,
        /// The most to download, in MB a second (megabytes; 0 for no limit).
        #[arg(long, value_name = "MB_PER_SECOND")]
        speed_limit: Option<f64>,
        /// Keep your own copy of these game files where it differs from the host's, downloading
        /// nothing for them: paths or patterns ("Data/Skyrim - Textures*.bsa"). Missing ones still come.
        #[arg(long, value_name = "PATH")]
        keep_yours: Vec<String>,
        /// Sync these again (paths or patterns as given to --keep-yours; "all" for every one).
        #[arg(long, value_name = "PATH")]
        sync_yours: Vec<String>,
    },
    /// Sync a pack and put it in the game; then start Skyrim from Steam. Without a code: the last one.
    /// Lists what is out of sync and asks before downloading.
    Enable {
        #[arg(help = PACK)]
        code: Option<String>,
        /// Download without asking.
        #[arg(long, short)]
        yes: bool,
        /// List every file to sync, and for game files yours and the host's hash.
        #[arg(long)]
        files: bool,
        /// Reach the host at this address directly (local tests).
        #[arg(long, hide = true)]
        peer_address: Option<SocketAddr>,
    },
    /// A window for players: setup, pack code, check, enable, disable (double-clicking opens it on Windows).
    Gui,
    /// List what your game lacks for a pack, downloading nothing. Without a code: the last one.
    Check {
        #[arg(help = PACK)]
        code: Option<String>,
        /// List every file to sync, and for game files yours and the host's hash.
        #[arg(long)]
        files: bool,
        #[arg(long, hide = true)]
        peer_address: Option<SocketAddr>,
    },
    /// Take the pack out of the game: it is back as it was.
    Disable,
    /// Send the host your reports (the files their list names, from the last week), or FILES. Lists
    /// them and asks first; the host accepts or refuses.
    Send {
        files: Vec<PathBuf>,
        /// Send without asking (the host still accepts or refuses).
        #[arg(long, short)]
        yes: bool,
        #[arg(long, hide = true)]
        peer_address: Option<SocketAddr>,
    },
    /// Update sms to the newest release (asks first).
    Update {
        #[arg(long, short)]
        yes: bool,
    },
    /// What is set up, synced and enabled.
    Status,
    /// Delete synced files the current pack no longer uses.
    Clean {
        /// Also delete the pack's downloaded archives that are fully unpacked (a big pack's are tens
        /// of GB). The pack still works; a later change to one of those mods downloads it again.
        #[arg(long)]
        downloads: bool,
    },
    /// Share a mod list: publish it, upload the pack to your secret gist, enable it here, and send files
    /// to friends until Ctrl-C.
    #[command(args_conflicts_with_subcommands = true)]
    Host {
        /// The mod list (default: modlist.json in this folder).
        list: Option<PathBuf>,
        /// Also write the pack to a file.
        #[arg(long)]
        output: Option<PathBuf>,
        /// Don't upload the pack to a gist.
        #[arg(long)]
        no_upload: bool,
        /// Share the pack published already (`sms host vortex`) instead of a mod list.
        #[arg(long, conflicts_with = "list")]
        published: bool,
        /// Listen on this address without relays (local tests).
        #[arg(long, hide = true)]
        bind: Option<SocketAddr>,
        /// Listen on this UDP port: forward it on your router and friends connect directly
        /// even where their router would not (without it, such friends get a slow relay).
        #[arg(long)]
        port: Option<u16>,
        #[command(subcommand)]
        command: Option<HostCommand>,
    },
}

#[derive(Subcommand)]
// Parsed once: the size of the biggest command does not matter.
#[allow(clippy::large_enum_variant)]
enum HostCommand {
    /// Add a mod to the list: a Nexus file link, or a folder or archive on this PC (`add LIST SOURCE`
    /// also works). Adding the same mod again replaces it; its plugins are added too.
    Add {
        #[arg(num_args = 1..=2, required = true, value_name = "SOURCE")]
        args: Vec<String>,
        /// The mod list (default: modlist.json in this folder).
        #[arg(long)]
        list: Option<PathBuf>,
    },
    /// Convert a game folder Vortex deployed into a pack: each file matched by content to a member of
    /// a downloaded archive. Writes published.json (`sms host --published` serves it) and the review.
    Vortex {
        /// The game folder Vortex deployed into (with SkyrimSE.exe).
        #[arg(long)]
        game: PathBuf,
        /// Vortex's downloads folder for the game (the archives).
        #[arg(long)]
        downloads: PathBuf,
        /// Vortex's staging folder (one folder per mod).
        #[arg(long)]
        mods: Option<PathBuf>,
        /// AppData/Local/Skyrim Special Edition (Plugins.txt, loadorder.txt); found from the game if left out.
        #[arg(long)]
        local: Option<PathBuf>,
        /// Documents/My Games/Skyrim Special Edition (the INIs now); found from the game if left out.
        #[arg(long)]
        documents: Option<PathBuf>,
        /// A folder with the INIs from before the mods: the keys that differ are shared.
        #[arg(long)]
        ini_before: Option<PathBuf>,
        /// A Nexus collection's collection.json (archive MD5 → Nexus mod and file); repeatable.
        #[arg(long = "collection")]
        collections: Vec<PathBuf>,
        /// A file of paths or patterns (`*`, `?`), one per line, of files you send yourself.
        #[arg(long)]
        host_files: Option<PathBuf>,
        /// A mod archive (its files relative to Data/) to put on top of the Vortex install; you send
        /// its files yourself. Repeatable.
        #[arg(long)]
        add: Vec<PathBuf>,
        /// The pack's name (default: the first collection's).
        #[arg(long)]
        name: Option<String>,
        /// Also write the pack to this file.
        #[arg(long)]
        output: Option<PathBuf>,
        /// Where the archive index and hash cache go (default: the host's cache folder).
        #[arg(long)]
        work: Option<PathBuf>,
        /// Archives read at once.
        #[arg(long, default_value_t = 8)]
        threads: usize,
    },
    /// Take a mod out of the list, with its plugins: its name, Nexus link or local path.
    Remove {
        what: String,
        /// The mod list (default: modlist.json in this folder).
        #[arg(long)]
        list: Option<PathBuf>,
    },
}

fn game(s: &Settings) -> Result<Game> {
    Ok(Game {
        root: config::require(&s.game, "game folder")?,
        local: config::require(&s.local, "settings folder")?,
        documents: config::require(&s.documents, "documents folder")?,
        keep_yours: s.keep_yours.clone(),
    })
}
fn store(s: &Settings) -> Result<Store> {
    Store::open(&config::require(&s.store, "store folder")?)
}
fn net() -> Result<Net> {
    Net::new(config::nexus_key()?)
}

/// An enabled or half-enabled pack comes out first (the game must not be running).
fn disable(s: &Settings) -> Result<Value> {
    let g = game(s)?;
    launch::refuse_if_running(&g.root)?;
    if g.state() == deploy::State::Clean {
        return Ok(json!({"state": "disabled", "note": "No pack is on: your game is as it was."}));
    }
    deploy::unload(&g)?;
    Ok(
        json!({"state": "disabled", "note": "Your game is back as it was. Enable turns the pack on again."}),
    )
}

fn clean_game(g: &Game) -> Result<()> {
    if g.state() != deploy::State::Clean {
        launch::refuse_if_running(&g.root)?;
        deploy::unload(g)?;
    }
    Ok(())
}

const NO_KEY: &str = "Without a Premium Nexus key every mod comes from the host, who must have `sms host` running while you sync.";

/// The folder this program sits in, when it is a Skyrim folder.
fn beside_game() -> Option<PathBuf> {
    let dir = update::program().ok()?.parent()?.to_path_buf();
    dir.join("SkyrimSE.exe").is_file().then_some(dir)
}

fn setup(
    game: Option<PathBuf>,
    store: Option<PathBuf>,
    local: Option<PathBuf>,
    documents: Option<PathBuf>,
    key_stdin: bool,
    interactive: bool,
    parallel: (Option<usize>, Option<usize>, Option<f64>),
) -> Result<Value> {
    let mut s = Settings::load()?;
    let game = match game.or_else(beside_game).or(s.game.clone()) {
        Some(g) => g,
        None => {
            let found = steam::installs(&steam::steam_roots());
            match found.len() {
                1 => found[0].game.clone(),
                0 => config::ask(
                    "Skyrim not found in Steam. Its folder (with SkyrimSE.exe)?",
                    None,
                    interactive,
                )?
                .into(),
                _ => {
                    return Err(Error::new(
                        "game_ambiguous",
                        format!(
                        "Several Skyrim installs: {}. Put sms in the one to use, or pass --game.",
                        steam::describe(&found)
                    ),
                    ))
                }
            }
        }
    };
    let game = files::root(&game)?;
    files::require(&game, "SkyrimSE.exe")?;
    let store = match store.or(s.store.clone()) {
        Some(p) => p,
        None => {
            let near = steam::library_of(&game)
                .or_else(|| game.parent().map(Path::to_path_buf))
                .unwrap_or_else(|| game.clone())
                .join("SkyrimModSync");
            config::ask(
                "Folder for mods (on the same drive as Skyrim)?",
                Some(&near.to_string_lossy()),
                interactive,
            )?
            .into()
        }
    };
    std::fs::create_dir_all(&store)?;
    let store = files::root(&store)?;
    files::separate(&game, &store)?;
    let (found_local, found_docs) = match (&local, &documents) {
        (Some(l), Some(d)) => (l.clone(), d.clone()),
        _ => steam::user_folders(&game)?,
    };
    s.game = Some(game);
    s.store = Some(store);
    s.local = Some(local.unwrap_or(found_local));
    s.documents = Some(documents.unwrap_or(found_docs));
    // How many archives at once: given, saved, or asked once at a terminal (Enter takes the default).
    let (default_downloads, default_unpacks) = s.parallel();
    let asking = interactive && std::io::IsTerminal::is_terminal(&std::io::stdin());
    let count =
        |given: Option<usize>, saved: Option<usize>, question: &str, default: usize| match given
            .or(saved)
        {
            Some(n) => Ok(Some(n)),
            None if asking => config::ask(question, Some(&default.to_string()), true)?
                .trim()
                .parse::<usize>()
                .ok()
                .filter(|n| (1..=64).contains(n))
                .map(Some)
                .ok_or_else(|| Error::new("invalid_number", "Expected a number from 1 to 64.")),
            None => Ok(None),
        };
    s.downloads = count(
        parallel.0,
        s.downloads,
        "Mods to download at once (more is faster on a fast connection)?",
        default_downloads,
    )?;
    s.unpacks = count(
        parallel.1,
        s.unpacks,
        "Mods to unpack at once (each can use a few hundred MB of memory)?",
        default_unpacks,
    )?;
    // 0 is "no limit", saved so the question comes once.
    s.speed_limit = match parallel.2.or(s.speed_limit) {
        Some(mb) if mb.is_finite() && mb >= 0.0 => Some(mb),
        Some(_) => {
            return Err(Error::new(
                "invalid_number",
                "The speed limit is a number of MB a second, 0 for none.",
            ))
        }
        None if asking => Some(
            config::ask(
                "Download speed limit in MB a second (0 for none)?",
                Some("0"),
                true,
            )?
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|mb| mb.is_finite() && *mb >= 0.0)
            .ok_or_else(|| {
                Error::new(
                    "invalid_number",
                    "Expected a number of MB a second, 0 for none.",
                )
            })?,
        ),
        None => None,
    };
    s.save()?;

    let nexus = match config::nexus_key()? {
        Some(key) if !key_stdin => Net::new(Some(key))?
            .nexus_user()
            .map(|u| u.1)
            .unwrap_or(false),
        _ => match config::read_key(key_stdin, interactive)? {
            Some(key) => {
                let (_, premium) = Net::new(Some(key.clone()))?.nexus_user()?;
                config::save_key(&key)?;
                premium
            }
            None => false,
        },
    };
    let mut note = if nexus {
        "Nexus mods download from Nexus.".to_owned()
    } else {
        NO_KEY.to_owned()
    };
    let (g, st) = (
        s.game.clone().unwrap_or_default(),
        s.store.clone().unwrap_or_default(),
    );
    if !files::same_drive(&g, &st) {
        let warning = format!(
            "The mods folder {} is on another drive than Skyrim: mods will be copied (twice the space, slower). Pick one on Skyrim's drive with `sms setup --store <folder>`.",
            st.display()
        );
        eprintln!("warning: {warning}");
        note = format!("{note}\n{warning}");
    }
    Ok(json!({"state": "ready", "settings": s, "nexus_premium": nexus, "note": note}))
}

/// The settings, asking for what is missing first (the first run).
fn ready(interactive: bool) -> Result<Settings> {
    let s = Settings::load()?;
    let moved = beside_game()
        .and_then(|b| files::root(&b).ok())
        .is_some_and(|b| Some(b) != s.game);
    if s.game.is_none() || s.store.is_none() || moved {
        let r = setup(
            None,
            None,
            None,
            None,
            false,
            interactive,
            (None, None, None),
        )?;
        if r["nexus_premium"] != true {
            eprintln!("{NO_KEY}");
        }
        return Settings::load();
    }
    Ok(s)
}

/// Where a pack comes from: a code (given or the last one), or this machine's published pack (host).
enum Chosen {
    Code(String, Pack),
    Own(Published),
}

fn choose(
    source: Option<String>,
    direct: Option<SocketAddr>,
    st: &Store,
    net: &Net,
) -> Result<Chosen> {
    let source = source.filter(|s| !s.trim().is_empty());
    match source.or_else(|| std::fs::read_to_string(st.root.join("source.txt")).ok()) {
        Some(s) => {
            let source = sync::source(&s);
            let pack = sync::fetch_pack(&source, net, direct)?;
            Ok(Chosen::Code(source, pack))
        }
        None => match Host::open()?.published()? {
            Some(own) => Ok(Chosen::Own(own)),
            None => Err(Error::new(
                "pack_required",
                "Which pack? `sms enable <code>` with the code your host gave you.",
            )),
        },
    }
}

/// What is out of sync, for a person to read; `every`: each path, and game files' hashes.
fn describe(c: &sync::Check, every: bool) -> String {
    let mut out = format!("Pack \"{}\":\n", c.pack);
    if !c.needs_download() {
        out.push_str("  Everything is synced.\n");
    } else {
        out.push_str(&format!(
            "  To sync: {} files, {}.\n",
            c.files,
            size(c.bytes)
        ));
    }
    if !c.mods.is_empty() {
        let files: usize = c.mods.iter().map(|m| m.files).sum();
        out.push_str(&format!("\nMods to get ({files} files):\n"));
        let width = c.mods.iter().map(|m| m.name.len()).max().unwrap_or(0);
        for m in &c.mods {
            let from = match m.from {
                "nexus" => "Nexus",
                "download" => "download",
                _ => "host",
            };
            out.push_str(&format!(
                "  {:width$}  {:>5} files  {:>8}  {from}\n",
                m.name,
                m.files,
                size(m.bytes)
            ));
            if every {
                for p in &m.paths {
                    out.push_str(&format!("      {p}\n"));
                }
            }
        }
    }
    if !c.game_files.is_empty() {
        out.push_str("\nGame files from the host (yours come back when you disable the pack):\n");
        let width = c.game_files.iter().map(|f| f.path.len()).max().unwrap_or(0);
        for f in &c.game_files {
            out.push_str(&format!(
                "  {:width$}  {:9}  {:>8}\n",
                f.path,
                f.state,
                size(f.bytes)
            ));
            if every {
                out.push_str(&format!("      host's {}\n", f.host_hash));
                if let Some(h) = &f.your_hash {
                    out.push_str(&format!("      yours  {h}\n"));
                }
            }
        }
        let (n, bytes) = c
            .game_files
            .iter()
            .filter(|f| f.state == "different")
            .fold((0, 0), |(n, b), f| (n + 1, b + f.bytes));
        if n > 0 {
            out.push_str(&format!(
                "  {n} of your game files ({}) differ from the host's: another Skyrim version, edition or language? Steam's \"Verify integrity of game files\" puts yours back to Steam's. To keep yours: untick them in the window, or `sms setup --keep-yours <path>` (patterns: \"Data/Skyrim - Textures*.bsa\").\n",
                size(bytes)
            ));
        }
    }
    if !c.yours.is_empty() {
        let bytes: u64 = c.yours.iter().map(|f| f.bytes).sum();
        out.push_str(&format!(
            "\nYour own game files kept though they differ from the host's ({} files, {}; nothing to download):\n",
            c.yours.len(),
            size(bytes)
        ));
        let width = c.yours.iter().map(|f| f.path.len()).max().unwrap_or(0);
        for f in &c.yours {
            out.push_str(&format!("  {:width$}  {:>8}\n", f.path, size(f.bytes)));
            if every {
                out.push_str(&format!("      host's {}\n", f.host_hash));
                if let Some(h) = &f.your_hash {
                    out.push_str(&format!("      yours  {h}\n"));
                }
            }
        }
        out.push_str(
            "  To take the host's: `sms setup --sync-yours all` (the window: tick them).\n",
        );
    }
    if c.needs_download() && !every {
        out.push_str("\nEvery file: `sms check --files` (the window: open a mod in the list).\n");
    }
    if !c.set_aside.is_empty() {
        let plugins: Vec<&str> = c
            .set_aside
            .iter()
            .map(|p| p.rsplit('/').next().unwrap_or(p))
            .filter(|n| {
                let n = n.to_ascii_lowercase();
                n.ends_with(".esp") || n.ends_with(".esm") || n.ends_with(".esl")
            })
            .collect();
        out.push_str(&format!(
            "\nYour own Data files set aside while the pack is on: {}",
            c.set_aside.len()
        ));
        if !plugins.is_empty() {
            out.push_str(&format!(" (plugins: {})", plugins.join(", ")));
        }
        out.push('\n');
    }
    out
}

/// Yes unless the person answers no.
fn confirm(question: &str) -> Result<bool> {
    if !io::stdin().is_terminal() {
        return Err(Error::new(
            "confirm_required",
            "Nobody to ask: pass --yes to download without asking.",
        ));
    }
    eprint!("{question} [Y/n] ");
    io::Write::flush(&mut io::stderr())?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    Ok(!line.trim().to_ascii_lowercase().starts_with('n'))
}

/// What the game lacks for a pack, downloading nothing.
fn check_pack(
    code: Option<String>,
    direct: Option<SocketAddr>,
    s: &Settings,
) -> Result<sync::Check> {
    let (g, st) = (game(s)?, store(s)?);
    let pack = match choose(code, direct, &st, &net()?)? {
        Chosen::Code(_, pack) => pack,
        Chosen::Own(own) => own.pack,
    };
    let mut c = sync::check(&pack, &g, &st)?;
    if g.state() != deploy::State::Clean {
        // Your own files are aside already; what downloads is still right.
        c.set_aside.clear();
    }
    Ok(c)
}

fn check(
    code: Option<String>,
    direct: Option<SocketAddr>,
    s: &Settings,
    every: bool,
    json_mode: bool,
) -> Result<Value> {
    let c = check_pack(code, direct, s)?;
    if json_mode {
        return Ok(serde_json::to_value(&c)?);
    }
    Ok(json!({ "note": check_text(&c, every) }))
}

/// The check's list and what it comes to.
fn check_text(c: &sync::Check, every: bool) -> String {
    let mut out = describe(c, every);
    if c.needs_download() {
        out.push_str(&format!("\nAbout {} to download.", size(c.download_bytes)));
    }
    out
}

/// Another pack (or a load cut short) comes out first; the same pack stays on and is updated in place.
fn clean_unless(g: &Game, pack: &str) -> Result<()> {
    if g.state() == deploy::State::Loaded(pack.to_owned()) {
        return Ok(());
    }
    clean_game(g)
}

fn do_load(g: &Game, st: &Store) -> Result<Value> {
    let pack = st
        .pack()?
        .ok_or_else(|| Error::new("not_synced", "Nothing synced yet: `sms enable <code>`."))?;
    clean_unless(g, &pack.name)?;
    let mut cache = st.hashes();
    let plan = deploy::plan(&pack, g, &mut cache, |e| {
        st.has(&e.hash, e.size).then(|| st.object(&e.hash))
    })?;
    let loaded = deploy::load(g, &plan, &pack.name)?;
    deploy::remember(g, &plan, &mut cache)?;
    Ok(loaded)
}

const PLAY: &str = "Start Skyrim from Steam. Disable puts your game back as it was.";

/// The CLI's question before downloading: the list, then yes or no (JSON: the list as an event, yes).
fn ask_cli(c: &sync::Check, yes: bool, every: bool, json_mode: bool) -> Result<bool> {
    if json_mode {
        skyrim_mod_sync::event("out_of_sync", serde_json::to_value(c)?);
        return Ok(true);
    }
    eprintln!("\n{}", describe(c, every));
    Ok(!c.needs_download()
        || yes
        || confirm(&format!("Download about {}?", size(c.download_bytes)))?)
}

/// `ask` sees what is out of sync and says whether to download it.
fn enable(
    code: Option<String>,
    direct: Option<SocketAddr>,
    s: &Settings,
    ask: &dyn Fn(&sync::Check) -> Result<bool>,
) -> Result<Value> {
    let (g, st) = (game(s)?, store(s)?);
    launch::refuse_if_running(&g.root)?;
    let net = net()?;
    let chosen = choose(code, direct, &st, &net)?;
    clean_unless(
        &g,
        match &chosen {
            Chosen::Own(own) => &own.pack.name,
            Chosen::Code(_, pack) => &pack.name,
        },
    )?;
    let synced = match chosen {
        Chosen::Own(own) => sync::sync(&own.pack, &g, &st, &net, None, Some(&own))?,
        Chosen::Code(source, pack) => {
            if !ask(&sync::check(&pack, &g, &st)?)? {
                return Ok(
                    json!({"state": "declined", "note": "Nothing downloaded; your game is unchanged."}),
                );
            }
            let synced = sync::sync(&pack, &g, &st, &net, direct, None)?;
            files::write_atomic(&st.root.join("source.txt"), source.as_bytes())?;
            synced
        }
    };
    let loaded = do_load(&g, &st)?;
    Ok(json!({
        "state": "enabled",
        "pack": loaded["pack"],
        "kept_yours": loaded["kept_yours"].as_array().filter(|a| !a.is_empty()),
        "downloaded_archives": synced["archives"],
        "from_host": format!(
            "{} files, {}",
            synced["host_files"].as_u64().unwrap_or(0),
            size(synced["host_bytes"].as_u64().unwrap_or(0))
        ),
        "note": PLAY
    }))
}

/// No command: set up if needed, ask for the pack code, enable it.
fn guided(interactive: bool) -> Result<Value> {
    if !interactive {
        return Err(Error::new(
            "command_required",
            "Name a command (see --help).",
        ));
    }
    let s = ready(interactive)?;
    let last = std::fs::read_to_string(store(&s)?.root.join("source.txt")).ok();
    let code = config::ask("Pack code (paste it here)?", last.as_deref(), interactive)?;
    enable(Some(code), None, &s, &|c| ask_cli(c, false, false, false))
}

/// The mod list `sms host` reads by default.
fn default_list() -> Result<PathBuf> {
    let here = PathBuf::from("modlist.json");
    let beside = update::program()
        .ok()
        .and_then(|e| e.parent().map(|d| d.join("modlist.json")));
    std::iter::once(here)
        .chain(beside)
        .find(|p| p.is_file())
        .ok_or_else(|| {
            Error::new(
                "list_required",
                "No modlist.json here: name your mod list, or start one with `sms host add <nexus file link or mod folder/archive>`.",
            )
        })
}

pub(crate) const GITHUB: &str = "https://api.github.com";

fn update_question(r: &update::Release) -> String {
    format!(
        "sms {} is out (you have {}). Update now?",
        r.version,
        env!("CARGO_PKG_VERSION")
    )
}

/// What `sms send` offers: the given files, or the host list's reports from the last week; and the
/// host's code (from the host's current pack, or the synced one offline).
pub(crate) fn report_offer(
    given: &[PathBuf],
    s: &Settings,
) -> Result<(Offer, Vec<PathBuf>, String)> {
    // The host's current pack (its reports may be newer than the one enabled here), else the enabled one.
    let st = store(s)?;
    let latest = std::fs::read_to_string(st.root.join("source.txt"))
        .ok()
        .and_then(|src| sync::fetch_pack(src.trim(), &net().ok()?, None).ok());
    let pack = match latest {
        Some(p) => p,
        None => st.pack()?.ok_or_else(|| {
            Error::new("not_synced", "No pack yet: enable your host's pack first.")
        })?,
    };
    let paths = if given.is_empty() {
        if pack.reports.is_empty() {
            return Err(Error::new(
                "no_reports",
                "Your host's list names no reports: `sms send FILE...` sends files you choose.",
            ));
        }
        let found = reports::pick(
            &pack.reports,
            &config::require(&s.documents, "documents folder")?,
            &game(s)?.root,
        );
        if found.is_empty() {
            return Err(Error::new(
                "no_reports",
                format!(
                    "No reports from the last week ({}).",
                    pack.reports.join(", ")
                ),
            ));
        }
        found
    } else {
        given.to_vec()
    };
    Ok((reports::offer(&paths)?, paths, pack.host))
}

/// The offer for the person sending it: each file with its size and folder.
pub(crate) fn offer_text(offer: &Offer, paths: &[PathBuf]) -> String {
    let mut out = format!("To send as {}:", offer.from);
    for (f, p) in offer.files.iter().zip(paths) {
        let dir = p
            .parent()
            .map(|d| d.display().to_string())
            .unwrap_or_default();
        out.push_str(&format!("\n  {}  {}  ({dir})", f.name, size(f.size)));
    }
    out
}

pub(crate) fn send_offer(
    host: &str,
    direct: Option<SocketAddr>,
    offer: &Offer,
    paths: &[PathBuf],
) -> Result<Value> {
    let accepted = peer::send_reports(host, direct, offer, paths, || {
        skyrim_mod_sync::say(
            "waiting",
            "Waiting for the host to accept (their `sms host` asks them)...",
            json!({}),
        )
    })?;
    Ok(if accepted {
        json!({"state": "sent", "files": offer.files.len(), "note": "The host has your reports."})
    } else {
        json!({"state": "refused", "note": "The host said no (or isn't at their `sms host` terminal)."})
    })
}

/// Reports from friends go next to the list, in received/<friend>; each offer is asked at the terminal.
fn inbox(list: &Path, interactive: bool) -> Result<Inbox> {
    let dir = std::path::absolute(list)?
        .parent()
        .map(|d| d.join("received"))
        .ok_or_else(|| Error::new("list_required", "No folder for the list."))?;
    if !interactive || !io::stdin().is_terminal() {
        return Ok(Inbox {
            dir,
            ask: Box::new(|offer| {
                skyrim_mod_sync::say(
                    "offer_refused",
                    &format!(
                        "{}\nRefused: run `sms host` in a terminal to accept reports.",
                        offer.describe()
                    ),
                    json!({"from": offer.from, "files": offer.files.len()}),
                );
                false
            }),
        });
    }
    // One reader of stdin; one question at a time; Ctrl-C or 5 minutes without an answer is a no.
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        for line in io::stdin().lines().map_while(std::result::Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let rx = std::sync::Mutex::new(rx);
    let into = dir.clone();
    Ok(Inbox {
        dir,
        ask: Box::new(move |offer| {
            let rx = rx.lock().unwrap();
            while rx.try_recv().is_ok() {}
            eprint!(
                "\n{}\nThey go to {}. Accept? [y/N] ",
                offer.describe(),
                into.join(&offer.from).display()
            );
            let _ = io::Write::flush(&mut io::stderr());
            let start = std::time::Instant::now();
            let yes = loop {
                match rx.recv_timeout(std::time::Duration::from_millis(200)) {
                    Ok(line) => break line.trim().to_ascii_lowercase().starts_with('y'),
                    Err(_)
                        if skyrim_mod_sync::CANCELLED
                            .load(std::sync::atomic::Ordering::Relaxed)
                            || start.elapsed().as_secs() > 300 =>
                    {
                        break false
                    }
                    Err(_) => {}
                }
            };
            eprintln!("{}", if yes { "Accepted." } else { "Refused." });
            yes
        }),
    })
}

/// The newest release, at every start at a terminal: asks, updates, and runs the same command again.
fn offer_update(command: &Option<Command>) -> Option<ExitCode> {
    if matches!(command, Some(Command::Update { .. }))
        || !io::stdin().is_terminal()
        || !update::enabled()
    {
        return None;
    }
    let release = update::check(GITHUB).ok()??;
    if !confirm(&update_question(&release)).unwrap_or(false) {
        eprintln!("Later, then: `sms update` any time.");
        return None;
    }
    match update::install(&release, false) {
        Err(e) => {
            eprintln!("error: {}", e.message);
            return None;
        }
        // The new sms goes in once this one has closed: nothing more to run now.
        Ok(update::Replaced::AfterExit) => {
            eprintln!("Start sms again in a few seconds.");
            return Some(ExitCode::SUCCESS);
        }
        Ok(update::Replaced::Now) => {}
    }
    let status = update::relaunch()
        .ok()?
        .args(std::env::args_os().skip(1))
        .env("SMS_NO_UPDATE", "1")
        .status()
        .ok()?;
    Some(ExitCode::from(status.code().unwrap_or(2) as u8))
}

/// The list `sms host add` writes to: the default one, or a new modlist.json here.
fn add_list() -> Result<PathBuf> {
    Ok(default_list().unwrap_or_else(|_| PathBuf::from("modlist.json")))
}

/// Saves the pack to this host's gist (a new one the first time); returns the gist id.
fn upload(h: &Host, net: &Net, interactive: bool) -> Result<String> {
    let pack = h
        .published()?
        .ok_or_else(|| Error::new("not_published", "Nothing published."))?
        .pack;
    let files = [("pack.json", serde_json::to_string_pretty(&pack)?)];
    // GitHub serves a gist file whole only up to 10 MB.
    if files[0].1.len() > 10_000_000 {
        return Err(Error::new(
            "pack_too_big",
            "This pack is too big for a gist: friends use your host code instead.",
        ));
    }
    let description = format!("{} (SkyrimModSync pack)", pack.name);
    let token = config::github_token(interactive)?;
    let saved = match net.gist_save(&token, h.gist().as_deref(), &description, &files) {
        Err(e) if e.code == "gist_missing" => net.gist_save(&token, None, &description, &files),
        Err(e) if e.code == "github_token" => {
            config::forget_github_token()?;
            Err(e)
        }
        other => other,
    }?;
    h.set_gist(&saved)?;
    Ok(saved)
}

fn host(
    list: Option<PathBuf>,
    output: Option<PathBuf>,
    no_upload: bool,
    keep_published: bool,
    bind: Option<SocketAddr>,
    port: Option<u16>,
    json_mode: bool,
) -> Result<Value> {
    let interactive = !json_mode;
    let h = Host::open()?;
    let list = match list {
        Some(l) => l,
        None if keep_published => PathBuf::from("modlist.json"),
        None => default_list()?,
    };
    // Checked before the game is touched: a wrong name must not take the pack out.
    if keep_published {
        if h.published()?.is_none() {
            return Err(Error::new(
                "not_published",
                "Nothing published yet: `sms host vortex ...` first.",
            ));
        }
    } else if !list.is_file() {
        return Err(Error::new(
            "list_missing",
            format!("No mod list at {}.", list.display()),
        ));
    }
    let s = ready(interactive)?;
    let (g, st) = (game(&s)?, store(&s)?);
    launch::refuse_if_running(&g.root)?;
    clean_game(&g)?;
    let net = net()?;
    let published = if keep_published {
        let pack = h.published()?.expect("checked above").pack;
        if let Some(out) = &output {
            skyrim_mod_sync::pack::write(out, &pack)?;
        }
        json!({"state": "published", "code": pack.host, "files": pack.files.len(), "bytes": pack.bytes()})
    } else {
        h.publish(&list, &g.root, &net, output.as_deref())?
    };
    let code = if no_upload {
        None
    } else {
        match upload(&h, &net, interactive) {
            Err(e) if e.code == "pack_too_big" => {
                skyrim_mod_sync::say("pack_too_big", &e.message, json!({}));
                None
            }
            other => Some(other?),
        }
    };
    let own = h
        .published()?
        .ok_or_else(|| Error::new("not_published", "Nothing published."))?;
    sync::sync(&own.pack, &g, &st, &net, None, Some(&own))?;
    do_load(&g, &st)?;
    let _ = std::fs::remove_file(st.root.join("source.txt"));
    peer::serve(
        h.key()?,
        own,
        Some(inbox(&list, interactive)?),
        bind,
        port,
        |peer_code| {
            if json_mode {
                println!(
                    "{}",
                    json!({"state": "serving", "code": code, "host_code": peer_code, "published": published})
                );
                return;
            }
            match &code {
                Some(c) => println!("\nPack code: {c}\nFriends: put sms in their Skyrim folder, run it and paste the code."),
                None => println!("\nPack code (no gist): {peer_code}"),
            }
            println!("Your game has the pack too: start Skyrim from Steam.");
            println!("Leave this open while friends sync: it sends them files Nexus can't (Ctrl-C to stop).");
        },
        || skyrim_mod_sync::CANCELLED.load(std::sync::atomic::Ordering::Relaxed),
    )?;
    Ok(
        json!({"state": "stopped", "note": "The pack stays enabled here; `sms disable` takes it out."}),
    )
}

fn status() -> Result<Value> {
    let s = Settings::load()?;
    let mut out = json!({"settings": s, "nexus_key": config::nexus_key()?.is_some()});
    if let (Ok(g), Ok(st)) = (game(&s), store(&s)) {
        out["enabled"] = match g.state() {
            deploy::State::Clean => json!(false),
            deploy::State::Interrupted => json!("interrupted (the next command undoes it)"),
            deploy::State::Loaded(name) => json!(name),
        };
        if let Some(p) = st.pack()? {
            out["synced"] =
                json!({"pack": p.name, "files": p.files.len(), "plugins": p.plugins.len()});
        }
    }
    if let Some(g) = Host::open()?.gist() {
        out["your_pack_code"] = json!(g);
    }
    Ok(out)
}

fn run(command: Option<Command>, json_mode: bool) -> Result<Value> {
    let interactive = !json_mode;
    let Some(command) = command else {
        return guided(interactive);
    };
    match command {
        Command::Setup {
            game,
            store,
            local,
            documents,
            key_stdin,
            downloads,
            unpacks,
            speed_limit,
            keep_yours,
            sync_yours,
        } => {
            let only_keep = game.is_none()
                && store.is_none()
                && local.is_none()
                && documents.is_none()
                && !key_stdin
                && (downloads, unpacks, speed_limit) == (None, None, None);
            if !keep_yours.is_empty() || !sync_yours.is_empty() {
                let mut s = Settings::load()?;
                s.keep(&sync_yours, &keep_yours);
                s.save()?;
                if only_keep {
                    // Only the list: the rest of the setup stays as it is.
                    if interactive {
                        eprintln!("Your own copy kept (where it differs): {:?}", s.keep_yours);
                    }
                    return Ok(json!({"state": "ok", "keep_yours": s.keep_yours}));
                }
            }
            setup(
                game,
                store,
                local,
                documents,
                key_stdin,
                interactive,
                (downloads, unpacks, speed_limit),
            )
        }
        Command::Enable {
            code,
            yes,
            files,
            peer_address,
        } => enable(code, peer_address, &ready(interactive)?, &|c| {
            ask_cli(c, yes, files, json_mode)
        }),
        Command::Gui => gui::run(),
        Command::Check {
            code,
            files,
            peer_address,
        } => check(code, peer_address, &ready(interactive)?, files, json_mode),
        Command::Disable => disable(&Settings::load()?),
        Command::Send {
            files,
            yes,
            peer_address,
        } => {
            let s = ready(interactive)?;
            let (offer, paths, host) = report_offer(&files, &s)?;
            if !json_mode {
                eprintln!("{}", offer_text(&offer, &paths));
            }
            if !yes
                && !json_mode
                && !confirm(&format!(
                    "Send these to the host ({})?",
                    size(offer.bytes())
                ))?
            {
                return Ok(json!({"state": "declined", "note": "Nothing sent."}));
            }
            send_offer(&host, peer_address, &offer, &paths)
        }
        Command::Update { yes } => match update::check(GITHUB)? {
            None => Ok(json!({"state": "current", "version": env!("CARGO_PKG_VERSION")})),
            Some(r) => {
                if !yes && (json_mode || !confirm(&update_question(&r))?) {
                    return Ok(json!({"state": "declined", "latest": r.version}));
                }
                let after_exit = update::install(&r, false)? == update::Replaced::AfterExit;
                Ok(json!({"state": "updated", "version": r.version, "after_exit": after_exit}))
            }
        },
        Command::Status => status(),
        Command::Clean { downloads } => {
            let freed = store(&Settings::load()?)?.clean(downloads)?;
            Ok(json!({"state": "cleaned", "freed_bytes": freed}))
        }
        Command::Host {
            command: Some(HostCommand::Add { args, list }),
            ..
        } => {
            let (list, source) = match &args[..] {
                [list, source] => (PathBuf::from(list), source),
                [source] => (list.map_or_else(add_list, Ok)?, source),
                _ => unreachable!("clap takes one or two"),
            };
            Host::open()?.add(&list, source, &net()?)
        }
        Command::Host {
            command: Some(HostCommand::Remove { what, list }),
            ..
        } => Host::open()?.remove(&list.map_or_else(default_list, Ok)?, &what, &net()?),
        Command::Host {
            command:
                Some(HostCommand::Vortex {
                    game,
                    downloads,
                    mods,
                    local,
                    documents,
                    ini_before,
                    collections,
                    host_files,
                    add,
                    name,
                    output,
                    work,
                    threads,
                }),
            ..
        } => {
            let h = Host::open()?;
            let (found_local, found_docs) = match (&local, &documents) {
                (Some(l), Some(d)) => (l.clone(), d.clone()),
                _ => steam::user_folders(&game)?,
            };
            let opts = vortex::Options {
                work: work.unwrap_or_else(|| h.dir.join("cache/vortex")),
                game,
                mods,
                downloads,
                local: local.unwrap_or(found_local),
                documents: documents.unwrap_or(found_docs),
                ini_before,
                collections,
                host_files,
                add,
                name,
                threads,
            };
            let result = vortex::run(&opts, &h, output.as_deref())?;
            Ok(if json_mode {
                result
            } else {
                json!({ "note": vortex_text(&result) })
            })
        }
        Command::Host {
            list,
            output,
            no_upload,
            published,
            bind,
            port,
            command: None,
        } => host(list, output, no_upload, published, bind, port, json_mode),
    }
}

/// The conversion's review for people: counts, then the lists grouped (all of it is in the review file).
fn vortex_text(r: &Value) -> String {
    let v = &r["review"];
    let count = |x: &Value| x.as_array().map_or(0, Vec::len);
    let mut out = format!(
        "Pack \"{}\": {} files ({} to fetch), {} archives, {} plugins; pack file: {}.\n",
        r["pack"].as_str().unwrap_or(""),
        r["files"],
        size(r["bytes"].as_u64().unwrap_or(0)),
        r["archives"],
        r["plugins"],
        r["pack_file"]
            .as_str()
            .unwrap_or("none (published.json only)"),
    );
    out.push_str(&format!(
        "\nMatched to an archive: {} ({})\nBase (the game's own): {}\nHost files you listed: {}\nSkipped: {}\nDiffer from every archive member: {}\nArchives that could not be read: {}\nArchives used without Nexus ids (sent by you): {}\nArchives not used: {}\n",
        v["matched"],
        size(v["matched_bytes"].as_u64().unwrap_or(0)),
        v["base"],
        count(&v["host_listed"]),
        v["skipped_total"],
        count(&v["differs"]),
        count(&v["unreadable_archives"]),
        count(&v["archives_without_ids"]),
        v["archives_unused"],
    ));
    let section = |out: &mut String, title: &str, items: Vec<String>| {
        if items.is_empty() {
            return;
        }
        out.push_str(&format!("\n{title}:\n"));
        for i in items.iter().take(40) {
            out.push_str(&format!("  {i}\n"));
        }
        if items.len() > 40 {
            out.push_str(&format!("  ... {} more\n", items.len() - 40));
        }
    };
    let mut skipped = vec![];
    for (reason, folders) in v["skipped"].as_object().into_iter().flatten() {
        let mut top: Vec<(&String, u64)> = folders
            .as_object()
            .into_iter()
            .flatten()
            .map(|(f, c)| (f, c.as_u64().unwrap_or(0)))
            .collect();
        let total: u64 = top.iter().map(|t| t.1).sum();
        top.sort_by(|a, b| b.1.cmp(&a.1));
        let list: Vec<String> = top
            .iter()
            .take(6)
            .map(|(f, c)| format!("{f} {c}"))
            .collect();
        let more = if top.len() > 6 { ", ..." } else { "" };
        skipped.push(format!("{reason}: {total} ({}{more})", list.join(", ")));
    }
    section(&mut out, "Skipped", skipped);
    let mut by_mod: std::collections::BTreeMap<(String, String), Vec<String>> = Default::default();
    for d in v["differs"].as_array().into_iter().flatten() {
        let text = |k: &str| d[k].as_str().unwrap_or("").to_owned();
        by_mod
            .entry((text("outcome"), text("source")))
            .or_default()
            .push(text("path"));
    }
    section(
        &mut out,
        "Differ from every archive member (outcome, Vortex mod: files)",
        by_mod
            .iter()
            .map(|((o, m), p)| {
                let more = if p.len() > 3 {
                    format!(" (+{})", p.len() - 3)
                } else {
                    String::new()
                };
                format!("{o}, {m}: {}{more}", p[..p.len().min(3)].join(", "))
            })
            .collect(),
    );
    let names = |x: &Value| -> Vec<String> {
        x.as_array()
            .into_iter()
            .flatten()
            .map(|i| match i {
                Value::String(s) => s.clone(),
                o => format!(
                    "{} ({})",
                    o["archive"].as_str().unwrap_or(""),
                    o.get("error")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("{} files", o["files"]))
                ),
            })
            .collect()
    };
    section(
        &mut out,
        "Archives that could not be read",
        names(&v["unreadable_archives"]),
    );
    section(
        &mut out,
        "Archives used without Nexus ids",
        names(&v["archives_without_ids"]),
    );
    section(
        &mut out,
        "Vortex mods with no archive",
        names(&v["mods_without_archive"]),
    );
    section(
        &mut out,
        "Licensed files a mod deployed over (base)",
        names(&v["base_from_mods"]),
    );
    section(&mut out, "Host files", names(&v["host_listed"]));
    section(
        &mut out,
        "Host-file patterns that named nothing",
        names(&v["host_patterns_unused"]),
    );
    section(
        &mut out,
        "Plugins listed but not in the pack",
        names(&v["plugins_missing"]),
    );
    section(&mut out, "INI settings shared", names(&v["ini_shared"]));
    section(
        &mut out,
        "INI settings left to each player",
        names(&v["ini_excluded"]),
    );
    out.push_str(&format!(
        "\nRuntime Swapper: {}\nPatches for friends on the installed game version: {} ({} of game files as {})\nSeconds: {}\nThe whole review: {}\n",
        v["runtime_swap"],
        v["patches"],
        size(v["patched_bytes"].as_u64().unwrap_or(0)),
        size(v["patch_bytes"].as_u64().unwrap_or(0)),
        v["seconds"],
        r["review_file"].as_str().unwrap_or("")
    ));
    out
}

/// Plain-text output: one `key: value` line per field, lists indented.
/// A command's result for people: its fields, then its note.
fn result_text(mut v: Value) -> String {
    let note = v.as_object_mut().and_then(|m| m.remove("note"));
    let mut out = String::new();
    human(&v, 0, &mut out);
    if let Some(Value::String(n)) = note {
        out.push_str(&format!("\n{n}\n"));
    }
    out
}

fn human(v: &Value, indent: usize, out: &mut String) {
    let pad = " ".repeat(indent);
    match v {
        Value::Object(m) => {
            for (k, v) in m {
                match v {
                    Value::Object(_) | Value::Array(_) => {
                        out.push_str(&format!("{pad}{k}:\n"));
                        human(v, indent + 2, out);
                    }
                    Value::Null => {}
                    Value::String(s) => out.push_str(&format!("{pad}{k}: {s}\n")),
                    _ => out.push_str(&format!("{pad}{k}: {v}\n")),
                }
            }
        }
        Value::Array(a) => {
            for item in a {
                match item {
                    Value::Object(m) => {
                        let line = m
                            .iter()
                            .filter(|(_, v)| !v.is_null())
                            .map(|(k, v)| match v {
                                Value::String(s) => format!("{k}={s}"),
                                _ => format!("{k}={v}"),
                            })
                            .collect::<Vec<_>>()
                            .join("  ");
                        out.push_str(&format!("{pad}- {line}\n"));
                    }
                    Value::String(s) => out.push_str(&format!("{pad}- {s}\n")),
                    _ => out.push_str(&format!("{pad}- {item}\n")),
                }
            }
        }
        Value::String(s) => out.push_str(&format!("{pad}{s}\n")),
        _ => out.push_str(&format!("{pad}{v}\n")),
    }
}

/// Started by a double-click on Windows: keep the window open to read the result.
fn pause() {
    if io::stdin().is_terminal() {
        eprintln!("\nPress Enter to close.");
        let _ = io::stdin().read_line(&mut String::new());
    }
}

/// Started from a file manager rather than a terminal: Windows gives the program a console of its own
/// (closed here, the window replaces it); elsewhere there is no terminal, and a desktop to open on.
fn double_clicked() -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Console::{FreeConsole, GetConsoleProcessList};
        let mut ids = [0u32; 2];
        // SAFETY: the buffer holds the 2 entries passed as its length.
        let own = unsafe { GetConsoleProcessList(ids.as_mut_ptr(), 2) } == 1;
        if own {
            // SAFETY: detaching from our own console; nothing holds its handles.
            unsafe { FreeConsole() };
        }
        own
    }
    #[cfg(not(windows))]
    {
        let set = |v: &str| std::env::var_os(v).is_some_and(|v| !v.is_empty());
        opens_window(
            io::stdin().is_terminal(),
            set("DISPLAY") || set("WAYLAND_DISPLAY"),
        )
    }
}

/// Linux and the rest: no terminal and a desktop session. Without a desktop (ssh, cron, a pipe on
/// a server) the command line runs as before.
#[cfg_attr(windows, allow(dead_code))]
fn opens_window(terminal: bool, desktop: bool) -> bool {
    !terminal && desktop
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let json_mode = cli.json;
    update::tidy();
    if cli.command.is_none() && !json_mode && double_clicked() {
        return match gui::run() {
            Ok(_) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("error: {}", e.message);
                ExitCode::from(2)
            }
        };
    }
    if !json_mode {
        if let Some(code) = offer_update(&cli.command) {
            return code;
        }
    }
    let hold = cfg!(windows) && cli.command.is_none() && !json_mode;
    skyrim_mod_sync::JSON.store(json_mode, std::sync::atomic::Ordering::Relaxed);
    let _ = ctrlc::set_handler(|| {
        skyrim_mod_sync::CANCELLED.store(true, std::sync::atomic::Ordering::Relaxed)
    });
    let code = match run(cli.command, json_mode) {
        Ok(v) => {
            if json_mode {
                println!("{v}");
            } else {
                print!("{}", result_text(v));
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            if json_mode {
                println!(
                    "{}",
                    json!({"state": "error", "code": e.code, "message": e.message})
                );
            } else {
                eprintln!("error: {}", e.message);
            }
            ExitCode::from(if e.code == "cancelled" { 130 } else { 2 })
        }
    };
    if hold {
        pause();
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn no_terminal_on_a_desktop_opens_the_window() {
        assert!(opens_window(false, true));
        assert!(!opens_window(true, true));
        assert!(!opens_window(false, false));
        assert!(!opens_window(true, false));
    }
}
