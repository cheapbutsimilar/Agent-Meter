//! Optional widget diagnostics (GitHub issue #8: the docked widget vanishing on Windows 11).
//!
//! Off unless the user turns on Settings → General → "Widget debug log" or starts the app
//! with `AGENTMETER_DEBUG_WIDGET=1`. Then every raise of the widget, every repair the keeper
//! makes, and (once a minute, or whenever it changes) the widget's visibility, rectangle and
//! place relative to the taskbar go to `<data dir>/logs/widget-debug.log`. The file is capped
//! at 1 MiB; the previous one is kept as `widget-debug.1.log`.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Environment variable that turns the log on regardless of the setting.
pub const ENV: &str = "AGENTMETER_DEBUG_WIDGET";
const MAX_BYTES: u64 = 1024 * 1024;
/// Unchanged state is still written this often, so a quiet log shows the app was alive.
pub const HEARTBEAT: Duration = Duration::from_secs(60);

static FROM_ENV: AtomicBool = AtomicBool::new(false);
static FROM_SETTING: AtomicBool = AtomicBool::new(false);
static PATH: OnceLock<PathBuf> = OnceLock::new();
static VERSION: OnceLock<String> = OnceLock::new();
static WRITE: Mutex<()> = Mutex::new(());

/// `1`, `true`, `yes` or `on` (any case) turn the log on.
pub fn env_on(v: Option<&str>) -> bool {
    matches!(
        v.map(|s| s.trim().to_ascii_lowercase()).as_deref(),
        Some("1" | "true" | "yes" | "on")
    )
}

pub fn log_path(data_dir: &Path) -> PathBuf {
    data_dir.join("logs").join("widget-debug.log")
}

/// `version`: the app's own (the release version, which Cargo's package version is not).
pub fn init(data_dir: &Path, setting: bool, version: String) {
    let _ = PATH.set(log_path(data_dir));
    let _ = VERSION.set(version);
    FROM_ENV.store(
        env_on(std::env::var(ENV).ok().as_deref()),
        Ordering::Relaxed,
    );
    FROM_SETTING.store(setting, Ordering::Relaxed);
    header();
}

/// Follow the setting (called whenever it changes).
pub fn set_setting(on: bool) {
    let was = enabled();
    FROM_SETTING.store(on, Ordering::Relaxed);
    if !was {
        header();
    }
}

/// First line of a logging session: version, platform and what turned the log on.
fn header() {
    log(format!(
        "--- widget debug log on (v{}, {} {}; setting={}, {ENV}={})",
        VERSION.get().map_or("?", String::as_str),
        std::env::consts::OS,
        std::env::consts::ARCH,
        FROM_SETTING.load(Ordering::Relaxed),
        FROM_ENV.load(Ordering::Relaxed)
    ));
}

pub fn enabled() -> bool {
    FROM_ENV.load(Ordering::Relaxed) || FROM_SETTING.load(Ordering::Relaxed)
}

/// Append one line (with a local timestamp) when the log is on.
pub fn log(msg: impl AsRef<str>) {
    if !enabled() {
        return;
    }
    let Some(path) = PATH.get() else { return };
    let ts = chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
    let _guard = WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let _ = append_line(path, &format!("{ts} {}", msg.as_ref()), MAX_BYTES);
}

/// Append `line` to `path`, first moving a file that reached `max` bytes to `<name>.1.log`.
pub fn append_line(path: &Path, line: &str, max: u64) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    if std::fs::metadata(path)
        .map(|m| m.len() >= max)
        .unwrap_or(false)
    {
        let old = path.with_extension("1.log");
        let _ = std::fs::remove_file(&old);
        std::fs::rename(path, &old)?;
    }
    let mut f = OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(f, "{line}")
}

/// Lets a repeating report through only when it changed or [`HEARTBEAT`] has passed, so the
/// once-a-second keeper does not flood the file.
#[derive(Default)]
pub struct Gate {
    last: Option<(String, Instant)>,
}

impl Gate {
    pub fn pass(&mut self, report: &str, now: Instant) -> bool {
        let due = match &self.last {
            Some((prev, at)) => prev != report || now.duration_since(*at) >= HEARTBEAT,
            None => true,
        };
        if due {
            self.last = Some((report.to_string(), now));
        }
        due
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_values() {
        for on in ["1", "true", "TRUE", " yes ", "on"] {
            assert!(env_on(Some(on)), "{on}");
        }
        for off in ["", "0", "false", "off", "2"] {
            assert!(!env_on(Some(off)), "{off}");
        }
        assert!(!env_on(None));
    }

    #[test]
    fn gate_passes_changes_and_heartbeats_only() {
        let t0 = Instant::now();
        let mut g = Gate::default();
        assert!(g.pass("a", t0));
        assert!(!g.pass("a", t0 + Duration::from_secs(1)));
        assert!(g.pass("b", t0 + Duration::from_secs(2)));
        assert!(!g.pass("b", t0 + Duration::from_secs(30)));
        assert!(g.pass("b", t0 + Duration::from_secs(2) + HEARTBEAT));
    }

    #[test]
    fn rotates_at_the_cap() {
        let dir = std::env::temp_dir().join(format!(
            "agentmeter-widgetlog-{}-{}",
            std::process::id(),
            agentmeter_core::time::now_ms()
        ));
        let path = log_path(&dir);
        append_line(&path, "first", 10).unwrap();
        append_line(&path, "second line", 10).unwrap(); // "first\n" < 10 bytes: same file
        append_line(&path, "third", 10).unwrap(); // now over the cap: rotated first
        let cur = std::fs::read_to_string(&path).unwrap();
        let old = std::fs::read_to_string(path.with_extension("1.log")).unwrap();
        assert_eq!(cur, "third\n");
        assert_eq!(old, "first\nsecond line\n");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
