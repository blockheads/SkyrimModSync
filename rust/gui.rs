//! The players' window: the same steps as the terminal (setup, pack code, check, enable, disable), each
//! run on a worker thread, showing the same lines the terminal prints. Hosts use the command line.
use crate::{
    check_pack, describe, disable, enable, game, offer_text, report_offer, result_text, send_offer,
    setup,
};
use eframe::egui;
use skyrim_mod_sync::{
    config::{self, Settings},
    deploy,
    reports::Offer,
    rules, size, steam,
    sync::{Check, GameFile},
    update, Result, CANCELLED,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{atomic::Ordering, Arc, Mutex},
};

/// What the worker threads report back.
#[derive(Default)]
struct Shared {
    busy: Option<&'static str>,
    /// A check found something (or nothing) to get: the enable button shows.
    enable: bool,
    /// The last check, shown as a tree; `keep`: its game files the player unticked (keeps theirs).
    check: Option<Check>,
    keep: BTreeSet<String>,
    /// What the terminal would print for the step under way.
    log: Vec<String>,
    /// The download under way: its line and how far along.
    progress: Option<(String, f32)>,
    error: Option<String>,
    status: String,
    /// A pack is in the game (Disable has something to do).
    enabled: bool,
    /// Reports listed and ready to send: the offer, its files, the host's code.
    offer: Option<(Offer, Vec<PathBuf>, String)>,
    /// A newer sms, offered at the top.
    release: Option<update::Release>,
}

struct App {
    game: String,
    store: String,
    key: String,
    key_saved: bool,
    /// Archives to download and to unpack at once.
    downloads: usize,
    unpacks: usize,
    /// MB a second; 0 for no limit.
    speed_limit: f64,
    /// The three as last saved: a change is saved at once, and a running download follows it.
    saved_limits: (usize, usize, f64),
    code: String,
    shared: Arc<Mutex<Shared>>,
}

pub fn run() -> Result<serde_json::Value> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(concat!("SkyrimModSync ", env!("CARGO_PKG_VERSION")))
            .with_inner_size([640.0, 560.0]),
        ..Default::default()
    };
    #[cfg(target_os = "linux")]
    let options = {
        let mut options = options;
        let set = |v: &str| std::env::var_os(v).is_some_and(|v| !v.is_empty());
        if prefers_x11(set("DISPLAY"), set("WAYLAND_DISPLAY")) {
            options.event_loop_builder = Some(Box::new(|b| {
                winit::platform::x11::EventLoopBuilderExtX11::with_x11(b);
            }));
        }
        options
    };
    eframe::run_native(
        "SkyrimModSync",
        options,
        Box::new(|cc| Ok(Box::new(App::new(&cc.egui_ctx)))),
    )
    .map_err(|e| skyrim_mod_sync::Error::new("gui", format!("The window could not open ({e}).")))?;
    Ok(serde_json::json!({"state": "closed"}))
}

/// X11 (XWayland on a Wayland desktop) wherever there is one; Wayland itself only without it.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn prefers_x11(display: bool, wayland: bool) -> bool {
    display || !wayland
}

fn is_enabled(s: &Settings) -> bool {
    game(s).is_ok_and(|g| g.state() != deploy::State::Clean)
}

/// Enabled or not, in a sentence.
fn status_text(s: &Settings) -> String {
    match game(s).map(|g| g.state()) {
        Ok(deploy::State::Loaded(name)) => {
            format!("Enabled: {name}. Start Skyrim from Steam; Disable puts your game back.")
        }
        Ok(deploy::State::Interrupted) => {
            "An enable was cut short: the next step undoes it.".into()
        }
        Ok(deploy::State::Clean) => "Not enabled: your game is as it was.".into(),
        Err(_) => "Not set up yet.".into(),
    }
}

impl App {
    fn new(ctx: &egui::Context) -> Self {
        let s = Settings::load().unwrap_or_default();
        let game = s.game.clone().or_else(crate::beside_game).or_else(|| {
            let found = steam::installs(&steam::steam_roots());
            (found.len() == 1).then(|| found[0].game.clone())
        });
        let store = s.store.clone().or_else(|| {
            let g = game.as_ref()?;
            Some(
                steam::library_of(g)
                    .or_else(|| g.parent().map(PathBuf::from))?
                    .join("SkyrimModSync"),
            )
        });
        let code = s
            .store
            .as_ref()
            .and_then(|st| std::fs::read_to_string(st.join("source.txt")).ok())
            .map(|c| c.trim_start_matches("gist:").to_owned())
            .unwrap_or_default();
        let shared = Arc::new(Mutex::new(Shared {
            status: status_text(&s),
            enabled: is_enabled(&s),
            ..Default::default()
        }));
        if update::enabled() {
            let (sink, repaint) = (shared.clone(), ctx.clone());
            std::thread::spawn(move || {
                if let Ok(Some(r)) = update::check(crate::GITHUB) {
                    sink.lock().unwrap().release = Some(r);
                    repaint.request_repaint();
                }
            });
        }
        let (sink, repaint) = (shared.clone(), ctx.clone());
        skyrim_mod_sync::set_event_sink(move |line| {
            let mut sh = sink.lock().unwrap();
            sh.log.push(line.to_owned());
            let excess = sh.log.len().saturating_sub(200);
            sh.log.drain(..excess);
            repaint.request_repaint();
        });
        let (sink, repaint) = (shared.clone(), ctx.clone());
        skyrim_mod_sync::set_progress_sink(move |text, part| {
            sink.lock().unwrap().progress = Some((text.to_owned(), part));
            repaint.request_repaint();
        });
        let show = |p: Option<PathBuf>| p.map(|p| p.display().to_string()).unwrap_or_default();
        Self {
            game: show(game),
            store: show(store),
            key: String::new(),
            key_saved: config::nexus_key().ok().flatten().is_some(),
            downloads: s.parallel().0,
            unpacks: s.parallel().1,
            speed_limit: s.speed_limit.unwrap_or(0.0),
            saved_limits: (s.parallel().0, s.parallel().1, s.speed_limit.unwrap_or(0.0)),
            code,
            shared,
        }
    }

    /// Saves the folders and key (setup), then runs `work` on a thread.
    fn start(
        &self,
        ctx: &egui::Context,
        busy: &'static str,
        work: impl FnOnce(&Settings, &Arc<Mutex<Shared>>) -> Result<()> + Send + 'static,
    ) {
        {
            let mut sh = self.shared.lock().unwrap();
            sh.busy = Some(busy);
            sh.error = None;
            sh.progress = None;
            sh.log.clear();
        }
        CANCELLED.store(false, Ordering::Relaxed);
        let path = |s: &str| Some(s.trim()).filter(|s| !s.is_empty()).map(PathBuf::from);
        let (game, store, key) = (
            path(&self.game),
            path(&self.store),
            self.key.trim().to_owned(),
        );
        let parallel = (
            Some(self.downloads),
            Some(self.unpacks),
            Some(self.speed_limit),
        );
        let (shared, ctx) = (self.shared.clone(), ctx.clone());
        std::thread::spawn(move || {
            let result = (|| -> Result<()> {
                if !key.is_empty() {
                    config::save_key(&key)?;
                }
                // Keep the settings folders already found (setup finds them only for a new game).
                let saved = Settings::load()?;
                let same = game.is_none() || game == saved.game;
                let (local, documents) = if same {
                    (saved.local, saved.documents)
                } else {
                    (None, None)
                };
                setup(game, store, local, documents, false, false, parallel)?;
                let s = Settings::load()?;
                work(&s, &shared)?;
                let mut sh = shared.lock().unwrap();
                sh.status = status_text(&s);
                sh.enabled = is_enabled(&s);
                Ok(())
            })();
            let mut sh = shared.lock().unwrap();
            sh.busy = None;
            sh.progress = None;
            if let Err(e) = result {
                sh.error = Some(format!("error: {}", e.message));
            }
            ctx.request_repaint();
        });
    }

    fn check(&self, ctx: &egui::Context) {
        let code = self.code.trim().to_owned();
        self.start(ctx, "Checking...", move |s, shared| {
            let c = check_pack(Some(code), None, s)?;
            let mut sh = shared.lock().unwrap();
            sh.log
                .extend(describe(&c, false).lines().map(str::to_owned));
            sh.keep = c.yours.iter().map(|f| f.path.clone()).collect();
            sh.check = Some(c);
            sh.enable = true;
            Ok(())
        });
    }

    fn enable(&self, ctx: &egui::Context) {
        let code = self.code.trim().to_owned();
        // The tree's choices: its game files with a choice, and the ones unticked.
        let (shown, kept) = {
            let sh = self.shared.lock().unwrap();
            let shown: Vec<String> = sh
                .check
                .iter()
                .flat_map(|c| c.game_files.iter().chain(&c.yours))
                .map(|f| f.path.clone())
                .collect();
            (shown, sh.keep.iter().cloned().collect::<Vec<_>>())
        };
        self.start(ctx, "Downloading and enabling...", move |_, shared| {
            let mut s = Settings::load()?;
            s.keep(&shown, &kept);
            s.save()?;
            // The person saw the list and pressed the button: that is the yes.
            let done = enable(Some(code), None, &s, &|_| Ok(true))?;
            let mut sh = shared.lock().unwrap();
            sh.log.extend(result_text(done).lines().map(str::to_owned));
            sh.enable = false;
            sh.check = None;
            Ok(())
        });
    }

    /// First press: lists the reports; the second (the button then names them) sends them.
    fn send(&self, ctx: &egui::Context) {
        let ready = self.shared.lock().unwrap().offer.take();
        match ready {
            None => self.start(ctx, "Finding reports...", |s, shared| {
                let (offer, paths, host) = report_offer(&[], s)?;
                let mut sh = shared.lock().unwrap();
                sh.log
                    .extend(offer_text(&offer, &paths).lines().map(str::to_owned));
                sh.offer = Some((offer, paths, host));
                Ok(())
            }),
            Some((offer, paths, host)) => {
                self.start(ctx, "Sending reports...", move |_, shared| {
                    let done = send_offer(&host, None, &offer, &paths)?;
                    let mut sh = shared.lock().unwrap();
                    sh.log.extend(result_text(done).lines().map(str::to_owned));
                    Ok(())
                })
            }
        }
    }

    /// Installs the newer release and starts it in place of this window.
    fn update_sms(&self, ctx: &egui::Context, release: update::Release) {
        self.start(ctx, "Updating sms...", move |_, shared| {
            // Resolved before the swap: once renamed over, Linux names this program "<path> (deleted)".
            let again = update::relaunch();
            // Swapped after this window closes: the helper starts the new sms itself.
            if update::install(&release, true)? == update::Replaced::Now {
                let started = again.and_then(|mut c| c.args(std::env::args_os().skip(1)).spawn());
                if started.is_err() {
                    // Never on in the old program: it stays busy until the person closes it.
                    shared.lock().unwrap().busy =
                        Some("sms is updated: close this window and start sms again.");
                    loop {
                        std::thread::park();
                    }
                }
            }
            std::process::exit(0);
        });
    }

    fn disable(&self, ctx: &egui::Context) {
        self.start(ctx, "Disabling...", |s, shared| {
            let done = disable(s)?;
            let mut sh = shared.lock().unwrap();
            sh.log.extend(result_text(done).lines().map(str::to_owned));
            sh.enable = false;
            sh.check = None;
            Ok(())
        });
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let (busy, enable_label, log, error, status, enabled, progress, offer, release) = {
            let sh = self.shared.lock().unwrap();
            (
                sh.busy,
                sh.enable.then(|| match &sh.check {
                    Some(c) if download(c, &sh.keep) > 0 => {
                        format!("Download about {} and enable", size(download(c, &sh.keep)))
                    }
                    _ => "Enable".into(),
                }),
                sh.log.clone(),
                sh.error.clone(),
                sh.status.clone(),
                sh.enabled,
                sh.progress.clone(),
                sh.offer.as_ref().map(|o| (o.0.files.len(), o.0.bytes())),
                sh.release.clone(),
            )
        };
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.heading("SkyrimModSync");
                ui.weak(concat!("v", env!("CARGO_PKG_VERSION")));
            });
            if let Some(r) = release {
                ui.horizontal(|ui| {
                    ui.label(format!(
                        "sms {} is out (you have {}).",
                        r.version,
                        env!("CARGO_PKG_VERSION")
                    ));
                    if ui
                        .add_enabled(busy.is_none(), egui::Button::new("Update and restart"))
                        .clicked()
                    {
                        self.update_sms(ctx, r.clone());
                    }
                });
            }
            ui.add_space(6.0);
            fn wide(text: &mut String) -> egui::TextEdit<'_> {
                egui::TextEdit::singleline(text).desired_width(f32::INFINITY)
            }
            let set_up = !self.game.trim().is_empty() && !self.store.trim().is_empty();
            egui::CollapsingHeader::new("Setup")
                .default_open(!set_up)
                .show(ui, |ui| {
                    egui::Grid::new("setup")
                        .num_columns(2)
                        .spacing([10.0, 6.0])
                        .show(ui, |ui| {
                            ui.label("Skyrim folder");
                            ui.add(wide(&mut self.game).hint_text("the folder with SkyrimSE.exe"));
                            ui.end_row();
                            ui.label("Mods folder");
                            ui.add(wide(&mut self.store).hint_text("on the same drive as Skyrim"));
                            ui.end_row();
                            ui.label("Nexus API key");
                            let hint = if self.key_saved {
                                "saved (type to replace)"
                            } else {
                                "optional: Premium downloads from Nexus"
                            };
                            ui.add(wide(&mut self.key).password(true).hint_text(hint));
                            ui.end_row();
                            ui.label("Download at once");
                            ui.add(egui::DragValue::new(&mut self.downloads).range(1..=64))
                                .on_hover_text("Mods downloading at the same time. More is faster on a fast connection.");
                            ui.end_row();
                            ui.label("Unpack at once");
                            ui.add(egui::DragValue::new(&mut self.unpacks).range(1..=64))
                                .on_hover_text("Mods unpacking at the same time. Each can use a few hundred MB of memory.");
                            ui.end_row();
                            ui.label("Speed limit");
                            ui.add(
                                egui::DragValue::new(&mut self.speed_limit)
                                    .range(0.0..=10_000.0)
                                    .speed(0.5)
                                    .suffix(" MB/s"),
                            )
                            .on_hover_text("The most to download, in megabytes a second. 0 is no limit. Changing it takes effect at once, also while downloading.");
                            ui.end_row();
                        });
                });
            ui.add_space(6.0);
            // Saved as they change (once setup has run), so a download under way follows them.
            let limits = (self.downloads, self.unpacks, self.speed_limit);
            if limits != self.saved_limits && !ctx.input(|i| i.pointer.any_down()) {
                self.saved_limits = limits;
                if let Ok(mut s) = Settings::load() {
                    if s.game.is_some() {
                        s.downloads = Some(limits.0);
                        s.unpacks = Some(limits.1);
                        s.speed_limit = Some(limits.2);
                        let _ = s.save();
                    }
                }
            }
            let before = self.code.clone();
            ui.horizontal(|ui| {
                ui.label("Pack code");
                ui.add(wide(&mut self.code).hint_text("paste the code your host gave you"));
            });
            if self.code != before {
                // Another pack: check it again before enabling.
                let mut sh = self.shared.lock().unwrap();
                sh.enable = false;
                sh.check = None;
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let idle = busy.is_none();
                let has_code = !self.code.trim().is_empty();
                if ui
                    .add_enabled(idle && has_code, egui::Button::new("Check"))
                    .clicked()
                {
                    self.check(ctx);
                }
                if let Some(label) = &enable_label {
                    if ui.add_enabled(idle, egui::Button::new(label)).clicked() {
                        self.enable(ctx);
                    }
                }
                if ui
                    .add_enabled(idle && enabled, egui::Button::new("Disable"))
                    .clicked()
                {
                    self.disable(ctx);
                }
                let send = match offer {
                    Some((n, bytes)) => format!("Send these {n} files ({}) to the host", size(bytes)),
                    None => "Send reports".into(),
                };
                if ui
                    .add_enabled(idle, egui::Button::new(send))
                    .on_hover_text("Your game's exported reports, to your host (they accept first).")
                    .clicked()
                {
                    self.send(ctx);
                }
                if let Some(text) = busy {
                    ui.spinner();
                    ui.label(text);
                    if ui.button("Cancel").clicked() {
                        CANCELLED.store(true, Ordering::Relaxed);
                    }
                }
            });
            if let Some((text, part)) = &progress {
                ui.add(egui::ProgressBar::new(*part).text(text));
            }
            ui.add_space(4.0);
            ui.label(&status);
            ui.separator();
            if busy.is_none() {
                let mut sh = self.shared.lock().unwrap();
                let sh = &mut *sh;
                if let Some(c) = &sh.check {
                    if c.needs_download() || !c.yours.is_empty() {
                        egui::ScrollArea::vertical()
                            .id_salt("tree")
                            .max_height(220.0)
                            .show(ui, |ui| tree(ui, c, &mut sh.keep));
                        ui.separator();
                    }
                }
            }
            egui::ScrollArea::vertical()
                .stick_to_bottom(true)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    if log.is_empty() && error.is_none() {
                        ui.weak("Check lists what your game lacks for the pack before anything downloads.");
                    }
                    for line in &log {
                        ui.monospace(line);
                    }
                    if let Some(e) = &error {
                        ui.colored_label(ui.visuals().error_fg_color, egui::RichText::new(e).monospace());
                    }
                });
        });
    }
}

/// What enable would download with the tree's choices: the check's figure, less the game files
/// unticked, plus the player's own that were kept and are ticked now.
fn download(c: &Check, keep: &BTreeSet<String>) -> u64 {
    let less: u64 = c
        .game_files
        .iter()
        .filter(|f| keep.contains(&f.path))
        .map(|f| f.bytes)
        .sum();
    let more: u64 = c
        .yours
        .iter()
        .filter(|f| !keep.contains(&f.path))
        .map(|f| f.bytes)
        .sum();
    c.download_bytes.saturating_sub(less) + more
}

/// What a check found, as a tree: the mods (needed), then the game files by kind. A game file the
/// player has their own copy of can be unticked: theirs stays and nothing downloads for it.
fn tree(ui: &mut egui::Ui, c: &Check, keep: &mut BTreeSet<String>) {
    ui.strong("What to sync (untick game files to keep your own copy)");
    if !c.mods.is_empty() {
        let files: usize = c.mods.iter().map(|m| m.files).sum();
        let bytes: u64 = c.mods.iter().map(|m| m.bytes).sum();
        egui::CollapsingHeader::new(format!("Mods: {files} files, {}", size(bytes)))
            .id_salt("mods")
            .show(ui, |ui| {
                for m in &c.mods {
                    let from = match m.from {
                        "nexus" => "Nexus",
                        "download" => "download",
                        _ => "host",
                    };
                    egui::CollapsingHeader::new(format!(
                        "{}: {} files, {}, from {from}",
                        m.name,
                        m.files,
                        size(m.bytes)
                    ))
                    .id_salt(("mod", &m.name))
                    .show(ui, |ui| {
                        // Only the rows in view: a mod can have tens of thousands of files.
                        let row = ui.text_style_height(&egui::TextStyle::Monospace);
                        egui::ScrollArea::vertical()
                            .id_salt(("paths", &m.name))
                            .max_height(160.0)
                            .show_rows(ui, row, m.paths.len(), |ui, rows| {
                                for p in &m.paths[rows] {
                                    ui.monospace(p);
                                }
                            });
                    });
                }
            })
            .header_response
            .on_hover_text("The pack's mods: needed for it to load.");
    }
    let mut groups: BTreeMap<&str, Vec<&GameFile>> = BTreeMap::new();
    for f in c.game_files.iter().chain(&c.yours) {
        groups
            .entry(rules::game_group(&f.path))
            .or_default()
            .push(f);
    }
    for (name, files) in groups {
        let choosable: Vec<&GameFile> = files
            .iter()
            .copied()
            .filter(|f| f.state != "missing")
            .collect();
        let ticked = files.iter().filter(|f| !keep.contains(&f.path)).count();
        let bytes: u64 = files
            .iter()
            .filter(|f| !keep.contains(&f.path))
            .map(|f| f.bytes)
            .sum();
        let id = ui.make_persistent_id(("game", name));
        egui::collapsing_header::CollapsingState::load_with_default_open(ui.ctx(), id, false)
            .show_header(ui, |ui| {
                if !choosable.is_empty() {
                    let mut all = ticked == files.len();
                    let partly = ticked > 0 && ticked < files.len();
                    if ui
                        .add(egui::Checkbox::without_text(&mut all).indeterminate(partly))
                        .changed()
                    {
                        for f in &choosable {
                            if all {
                                keep.remove(&f.path);
                            } else {
                                keep.insert(f.path.clone());
                            }
                        }
                    }
                }
                ui.label(format!(
                    "{name}: {ticked} of {} files, {}",
                    files.len(),
                    size(bytes)
                ));
            })
            .body(|ui| {
                for f in files {
                    let line = format!("{}  {}", f.path, size(f.bytes));
                    if f.state == "missing" {
                        ui.add_enabled(false, egui::Checkbox::new(&mut true, line))
                            .on_disabled_hover_text("Your game lacks it: needed.");
                        continue;
                    }
                    let mut on = !keep.contains(&f.path);
                    let hover = format!(
                        "Yours differs from the host's. Unticked: yours stays, nothing downloads.\nhost's {}\nyours  {}",
                        f.host_hash,
                        f.your_hash.as_deref().unwrap_or("?")
                    );
                    if ui.checkbox(&mut on, line).on_hover_text(hover).changed() {
                        if on {
                            keep.remove(&f.path);
                        } else {
                            keep.insert(f.path.clone());
                        }
                    }
                }
            });
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn x11_first_wayland_without_it() {
        use super::prefers_x11;
        assert!(prefers_x11(true, true));
        assert!(prefers_x11(true, false));
        assert!(!prefers_x11(false, true));
    }
}
