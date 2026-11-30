//! Share a Skyrim mod setup with friends. The host's mod list is published as a pack (files by hash,
//! load order, shared INI settings); friends sync it, load it into their game, play, and unload it.
pub mod archive;
pub mod config;
pub mod deploy;
pub mod files;
pub mod hash;
pub mod host;
pub mod ini;
pub mod launch;
pub mod list;
pub mod net;
pub mod pack;
pub mod patch;
pub mod peer;
pub mod reports;
pub mod rules;
pub mod steam;
pub mod store;
pub mod sync;
#[cfg(test)]
mod tests;
pub mod update;
pub mod vortex;

use serde::Serialize;
use std::sync::atomic::{AtomicBool, Ordering};

pub type Result<T> = std::result::Result<T, Error>;

/// An error as data: a stable code and one sentence for people.
#[derive(Debug, Serialize)]
pub struct Error {
    pub code: String,
    pub message: String,
}
impl Error {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}
impl std::error::Error for Error {}
impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Self::new(
            if e.raw_os_error() == Some(28) {
                "disk_full"
            } else {
                "io_error"
            },
            e.to_string(),
        )
    }
}
impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Self::new("invalid_json", e.to_string())
    }
}
impl From<zip::result::ZipError> for Error {
    fn from(e: zip::result::ZipError) -> Self {
        Self::new("invalid_archive", e.to_string())
    }
}
impl From<reqwest::Error> for Error {
    fn from(e: reqwest::Error) -> Self {
        Self::new(
            "network_error",
            format!("A download failed ({}).", e.without_url()),
        )
    }
}

pub static CANCELLED: AtomicBool = AtomicBool::new(false);
pub fn check_cancel() -> Result<()> {
    if CANCELLED.load(Ordering::Relaxed) {
        return Err(Error::new(
            "cancelled",
            "Cancelled; finished downloads are kept.",
        ));
    }
    Ok(())
}
/// --json: progress as JSON lines.
pub static JSON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

type Sink = Box<dyn Fn(&str) + Send + Sync>;
static SINK: std::sync::OnceLock<Sink> = std::sync::OnceLock::new();
/// Progress lines go to `sink` instead of stderr (the GUI).
pub fn set_event_sink(sink: impl Fn(&str) + Send + Sync + 'static) {
    let _ = SINK.set(Box::new(sink));
}

/// A progress line on stderr (the result goes to stdout).
pub fn event(state: &str, detail: serde_json::Value) {
    if JSON.load(std::sync::atomic::Ordering::Relaxed) {
        eprintln!("{}", serde_json::json!({"state": state, "detail": detail}));
        return;
    }
    let fields = match &detail {
        serde_json::Value::Object(m) => m
            .iter()
            .map(|(k, v)| match v {
                serde_json::Value::String(s) => format!("{k}: {s}"),
                _ => format!("{k}: {v}"),
            })
            .collect::<Vec<_>>()
            .join(", "),
        other => other.to_string(),
    };
    line(&format!("{}: {fields}", state.replace('_', " ")));
}

fn line(text: &str) {
    match SINK.get() {
        Some(sink) => sink(text),
        None => eprintln!("{text}"),
    }
}

/// A progress line for people (`message`); --json gets `state` and `detail` instead.
pub fn say(state: &str, message: &str, detail: serde_json::Value) {
    if JSON.load(Ordering::Relaxed) {
        eprintln!("{}", serde_json::json!({"state": state, "detail": detail}));
    } else {
        line(message);
    }
}

/// A size for people: 1.2 GB, 340 MB.
pub fn size(bytes: u64) -> String {
    match bytes {
        b if b >= 1 << 30 => format!("{:.1} GB", b as f64 / (1u64 << 30) as f64),
        b if b >= 1 << 20 => format!("{:.0} MB", b as f64 / (1u64 << 20) as f64),
        b if b >= 1 << 10 => format!("{:.0} KB", b as f64 / 1024.0),
        b => format!("{b} B"),
    }
}

type ProgressSink = Box<dyn Fn(&str, f32) + Send + Sync>;
static PROGRESS: std::sync::OnceLock<ProgressSink> = std::sync::OnceLock::new();
/// Progress (the same text the terminal prints, and how far along) goes to `sink` (the GUI's bar).
pub fn set_progress_sink(sink: impl Fn(&str, f32) + Send + Sync + 'static) {
    let _ = PROGRESS.set(Box::new(sink));
}

/// The download speed limit, shared by every download of this process: each reader says how many
/// bytes it takes and sleeps as long as it is told. The limit may change while downloads run.
pub mod throttle {
    use std::sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    };
    use std::time::{Duration, Instant};

    #[derive(Default)]
    pub struct Throttle {
        rate: AtomicU64,
        /// When the bytes taken so far are paid for.
        paid: Mutex<Option<Instant>>,
        /// About how long a server takes to start answering a request for a piece (microseconds).
        overhead: AtomicU64,
    }
    /// Time left unused is kept, up to this much: a download that spent it waiting on a server
    /// still reaches the limit, and no second carries more than one and a half times the limit.
    const SAVED: Duration = Duration::from_millis(500);
    impl Throttle {
        /// Bytes a second; 0 for no limit.
        pub fn set(&self, bytes_per_second: u64) {
            if self.rate.swap(bytes_per_second, Ordering::Relaxed) != bytes_per_second {
                *self.paid.lock().unwrap() = None;
            }
        }
        pub fn rate(&self) -> u64 {
            self.rate.load(Ordering::Relaxed)
        }
        /// A server took this long to start answering a request for a piece.
        pub fn answered(&self, after: Duration) {
            let sample = after.min(Duration::from_secs(2)).as_micros() as u64;
            let old = self.overhead.load(Ordering::Relaxed);
            let new = if old == 0 {
                sample
            } else {
                (3 * old + sample) / 4
            };
            self.overhead.store(new.max(1), Ordering::Relaxed);
        }
        /// How much of a file to ask a server for at once under the limit: an eighth of a second's
        /// worth where servers answer at once, up to half a second's where they are slow to (each
        /// piece costs one wait for the server, so pieces are twice that wait), 32 KB to 16 MB.
        pub fn piece(&self) -> u64 {
            let wait = self.overhead.load(Ordering::Relaxed) as f64 / 1e6;
            let seconds = (2.0 * wait).clamp(0.125, 0.5);
            ((self.rate() as f64 * seconds) as u64).clamp(32 << 10, 16 << 20)
        }
        /// How much to read at once (of at most `max`) from a stream that is slowed by reading it
        /// slowly: a tenth of a second's worth; `max` without a limit.
        pub fn chunk(&self, max: usize) -> usize {
            match self.rate() {
                0 => max,
                rate => ((rate / 10) as usize).clamp(4096, max.max(4096)).min(max),
            }
        }
        /// How long to wait for `bytes`.
        pub fn delay(&self, bytes: usize) -> Duration {
            let rate = self.rate();
            if rate == 0 {
                return Duration::ZERO;
            }
            let now = Instant::now();
            let mut paid = self.paid.lock().unwrap();
            let from = paid.map_or(now, |p| p.max(now.checked_sub(SAVED).unwrap_or(now)));
            let until = from + Duration::from_secs_f64(bytes as f64 / rate as f64);
            *paid = Some(until);
            until.saturating_duration_since(now)
        }
    }

    static GLOBAL: std::sync::OnceLock<std::sync::Arc<Throttle>> = std::sync::OnceLock::new();
    /// The one every download of this process shares.
    pub fn global() -> std::sync::Arc<Throttle> {
        GLOBAL.get_or_init(Default::default).clone()
    }
    pub fn set(bytes_per_second: u64) {
        global().set(bytes_per_second)
    }
    pub fn chunk(max: usize) -> usize {
        global().chunk(max)
    }
    pub fn delay(bytes: usize) -> Duration {
        global().delay(bytes)
    }
}

/// Bytes arriving for one stage of a sync (several downloads at once add to it).
pub struct Meter {
    label: String,
    total: u64,
    done: std::sync::atomic::AtomicU64,
    start: std::time::Instant,
    last: std::sync::Mutex<std::time::Instant>,
}
impl Meter {
    pub fn new(label: &str, total: u64) -> Self {
        let now = std::time::Instant::now();
        let m = Self {
            label: label.into(),
            total,
            done: 0.into(),
            start: now,
            last: std::sync::Mutex::new(now),
        };
        if let Some(sink) = PROGRESS.get() {
            sink(&m.label, 0.0);
        }
        m
    }
    pub fn add(&self, n: u64) {
        let done = self.done.fetch_add(n, Ordering::Relaxed) + n;
        // The bar redraws often; terminal lines every few seconds.
        let every = if PROGRESS.get().is_some() { 200 } else { 3000 };
        let mut last = self.last.lock().unwrap();
        if last.elapsed().as_millis() >= every {
            *last = std::time::Instant::now();
            drop(last);
            self.report(done);
        }
    }
    /// The stage's last line, the same in the terminal and the window's text.
    pub fn finish(&self) {
        if let Some(sink) = PROGRESS.get() {
            sink(&self.label, 1.0);
        }
        let secs = self.start.elapsed().as_secs_f64().max(0.001);
        say(
            "progress",
            &format!(
                "{}: {} done in {:.0}s ({}/s)",
                self.label,
                size(self.total),
                secs,
                size((self.total as f64 / secs) as u64)
            ),
            serde_json::json!({"stage": self.label, "done": self.total}),
        );
    }
    fn report(&self, done: u64) {
        let done = done.min(self.total);
        let part = if self.total == 0 {
            1.0
        } else {
            done as f32 / self.total as f32
        };
        let mut text = format!(
            "{}: {} of {} ({:.0}%)",
            self.label,
            size(done),
            size(self.total),
            part * 100.0
        );
        let secs = self.start.elapsed().as_secs_f64();
        if done > 0 && done < self.total && secs >= 1.0 {
            let rate = done as f64 / secs;
            let left = ((self.total - done) as f64 / rate) as u64;
            let left = match left {
                s if s >= 3600 => format!("{}h {}m", s / 3600, s % 3600 / 60),
                s if s >= 60 => format!("{}m {}s", s / 60, s % 60),
                s => format!("{s}s"),
            };
            text.push_str(&format!(", {}/s, about {left} left", size(rate as u64)));
        }
        if let Some(sink) = PROGRESS.get() {
            return sink(&text, part);
        }
        say(
            "progress",
            &text,
            serde_json::json!({"stage": self.label, "done": done, "total": self.total}),
        );
    }
}

#[cfg(test)]
mod throttle_tests {
    #[test]
    fn readers_share_one_speed_limit() {
        let t = super::throttle::Throttle::default();
        assert_eq!(t.chunk(1 << 20), 1 << 20);
        assert!(t.delay(1 << 20).is_zero());
        t.set(1_000_000_000);
        assert_eq!(
            t.chunk(1 << 20),
            1 << 20,
            "a tenth of a second is over the buffer"
        );
        let (first, second) = (t.delay(50_000_000), t.delay(50_000_000));
        assert!((0.04..0.06).contains(&first.as_secs_f64()), "{first:?}");
        assert!((0.09..0.11).contains(&second.as_secs_f64()), "{second:?}");
        t.set(100_000);
        assert_eq!((t.chunk(1 << 20), t.piece()), (10_000, 32 << 10));
        t.set(40_000_000);
        assert_eq!(t.piece(), 5_000_000, "an eighth of a second's worth");
        t.answered(std::time::Duration::from_millis(200));
        assert_eq!(t.piece(), 16_000_000, "twice the server's wait");
        t.answered(std::time::Duration::from_secs(9));
        assert_eq!(
            t.piece(),
            16 << 20,
            "half a second's at most, 16 MB at most"
        );
    }

    #[test]
    fn time_not_used_is_kept_up_to_half_a_second() {
        let t = super::throttle::Throttle::default();
        t.set(1_000_000);
        assert!(
            t.delay(100_000).as_secs_f64() > 0.09,
            "nothing saved at first"
        );
        std::thread::sleep(std::time::Duration::from_millis(400));
        assert!(t.delay(250_000).is_zero(), "0.3 s was saved");
        std::thread::sleep(std::time::Duration::from_millis(1200));
        let wait = t.delay(1_000_000).as_secs_f64();
        assert!(
            (0.4..0.6).contains(&wait),
            "only half a second is kept: {wait}"
        );
    }
}
