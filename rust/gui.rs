//! The players' window: the same steps as the terminal (setup, pack code, check, enable, disable), each
//! run on a worker thread, showing the same lines the terminal prints. Hosts use the command line.
use crate::{
    check_pack, check_text, disable, enable, game, offer_text, report_offer, result_text,
    send_offer, setup,
};
use eframe::egui;
use skyrim_mod_sync::{
    config::{self, Settings},
    deploy,
    reports::Offer,
    size, steam, update, Result, CANCELLED,
};
use std::{
    path::PathBuf,
    sync::{atomic::Ordering, Arc, Mutex},
};

/// What the worker threads report back.
#[derive(Default)]
struct Shared {
    busy: Option<&'static str>,
    /// The enable button's label once a check found something (or nothing) to get.
    enable: Option<String>,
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
    /// Check lists every path (and game files' hashes).
    every: bool,
    /// Take the host's art BSAs where yours differ (saved in the settings).
    host_bsas: bool,
    shared: Arc<Mutex<Shared>>,
}

pub fn run() -> Result<serde_json::Value> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(concat!("SkyrimModSync ", env!("CARGO_PKG_VERSION")))
            .with_inner_size([640.0, 560.0]),
        ..Default::default()
    };
    eframe::run_native(
        "SkyrimModSync",
        options,
        Box::new(|cc| Ok(Box::new(App::new(&cc.egui_ctx)))),
    )
    .map_err(|e| skyrim_mod_sync::Error::new("gui", format!("The window could not open ({e}).")))?;
    Ok(serde_json::json!({"state": "closed"}))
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
            every: false,
            host_bsas: s.host_bsas.unwrap_or(false),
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
        let (shared, ctx, host_bsas) = (self.shared.clone(), ctx.clone(), self.host_bsas);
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
                let mut s = Settings::load()?;
                if s.host_bsas.unwrap_or(false) != host_bsas {
                    s.host_bsas = Some(host_bsas);
                    s.save()?;
                }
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
        let (code, every) = (self.code.trim().to_owned(), self.every);
        self.start(ctx, "Checking...", move |s, shared| {
            let c = check_pack(Some(code), None, s)?;
            let mut sh = shared.lock().unwrap();
            sh.log
                .extend(check_text(&c, every).lines().map(str::to_owned));
            sh.enable = Some(if c.needs_download() {
                format!("Download about {} and enable", size(c.download_bytes))
            } else {
                "Enable".into()
            });
            Ok(())
        });
    }

    fn enable(&self, ctx: &egui::Context) {
        let code = self.code.trim().to_owned();
        self.start(ctx, "Downloading and enabling...", move |s, shared| {
            // The person saw the list and pressed the button: that is the yes.
            let done = enable(Some(code), None, s, &|_| Ok(true))?;
            let mut sh = shared.lock().unwrap();
            sh.log.extend(result_text(done).lines().map(str::to_owned));
            sh.enable = None;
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
        self.start(ctx, "Updating sms...", move |_, _| {
            // Swapped after this window closes: the helper starts the new sms itself.
            if update::install(&release, true)? == update::Replaced::Now {
                std::process::Command::new(std::env::current_exe()?)
                    .args(std::env::args_os().skip(1))
                    .spawn()?;
            }
            std::process::exit(0);
        });
    }

    fn disable(&self, ctx: &egui::Context) {
        self.start(ctx, "Disabling...", |s, shared| {
            let done = disable(s)?;
            let mut sh = shared.lock().unwrap();
            sh.log.extend(result_text(done).lines().map(str::to_owned));
            sh.enable = None;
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
                sh.enable.clone(),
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
                self.shared.lock().unwrap().enable = None;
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
                ui.checkbox(&mut self.every, "Every file")
                    .on_hover_text("Check lists each file, and for game files yours and the host's hash.");
                if ui
                    .checkbox(&mut self.host_bsas, "Host's BSAs")
                    .on_hover_text("Download the host's texture, mesh and sound BSAs where yours differ. Off: yours stay, and Check lists the ones that differ.")
                    .changed()
                {
                    // What to download changed: check again before enabling.
                    self.shared.lock().unwrap().enable = None;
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
