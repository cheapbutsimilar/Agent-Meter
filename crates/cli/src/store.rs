//! Where the numbers come from: the app's data folder (settings + usage cache).
//!
//! Reading is all the status line and the hook ever do: the cache the app (or `agentmeter
//! refresh`) last wrote is loaded and turned into the same snapshot the widget shows, with no
//! network and nothing written. Collecting anew is the `refresh` command's job, which the
//! other commands can start in the background and wait on for a moment.

use crate::http::UreqHttp;
use agentmeter_core::guard::Lang;
use agentmeter_core::serde_json::{self, json, Value};
use agentmeter_core::settings::Settings;
use agentmeter_core::time::{now_ms, MIN};
use agentmeter_core::usage::{Env, Http, NoHttp, Snapshot, UsageService};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The app's identifier: its data folder is named after it.
const APP_ID: &str = "dev.agentmeter.app";
/// A cache this young is being kept up by the app (it saves every 30 s): leave it alone.
const FRESH_MS: i64 = 60_000;
/// Older than this, nobody is keeping the cache up: worth a refresh when one is allowed.
pub const STALE_MS: i64 = 2 * MIN;
/// Not another refresh within this long of the last one finishing.
const REFRESH_FLOOR_MS: i64 = 30_000;
/// A refresh that began this long ago and never said it finished is taken for dead.
const REFRESH_GIVE_UP_MS: i64 = 5 * MIN;

pub struct Store {
    pub dir: PathBuf,
    pub settings: Settings,
    pub env: Env,
    /// `AGENTMETER_OFFLINE=1`: never touch the network, whatever is asked.
    pub offline: bool,
}

pub struct Loaded {
    pub snapshot: Snapshot,
    /// When the cache was written (None: there is no usable cache).
    pub saved_at: Option<i64>,
}

impl Loaded {
    pub fn age_ms(&self, now: i64) -> Option<i64> {
        self.saved_at.map(|t| (now - t).max(0))
    }
    pub fn is_stale(&self, now: i64) -> bool {
        self.age_ms(now).is_none_or(|a| a > STALE_MS)
    }
}

/// The folder the app keeps its data in (Tauri's app data dir for `dev.agentmeter.app`), or
/// `AGENTMETER_DATA_DIR`.
pub fn data_dir(env: &Env) -> PathBuf {
    if let Some(d) = env.var("AGENTMETER_DATA_DIR") {
        return PathBuf::from(d);
    }
    let base = if cfg!(target_os = "windows") {
        env.var("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| env.home.join("AppData").join("Roaming"))
    } else if cfg!(target_os = "macos") {
        env.home.join("Library").join("Application Support")
    } else {
        env.var("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| env.home.join(".local").join("share"))
    };
    base.join(APP_ID)
}

fn read_json(path: &Path) -> Option<Value> {
    let bytes = std::fs::read(path)
        .ok()
        .or_else(|| std::fs::read(path.with_extension("json.bak")).ok())?;
    serde_json::from_slice(&bytes).ok()
}

impl Store {
    pub fn open() -> Self {
        Self::with_env(Env::from_system())
    }

    pub fn with_env(env: Env) -> Self {
        let dir = data_dir(&env);
        let settings = Settings::from_value(read_json(&dir.join("settings.json")));
        let offline = env.var("AGENTMETER_OFFLINE").is_some_and(|v| v != "0");
        Self {
            dir,
            settings,
            env,
            offline,
        }
    }

    pub fn cache_path(&self) -> PathBuf {
        self.dir.join("usage-cache.json")
    }

    pub fn guard_state_path(&self) -> PathBuf {
        self.dir.join("guard-state.json")
    }

    fn marker_path(&self) -> PathBuf {
        self.dir.join("cli-refresh.json")
    }

    /// Whether a `refresh` is under way, or finished only moments ago (so that two of them
    /// never collect, and write the cache, at the same time).
    fn refresh_busy(&self, now: i64) -> bool {
        let Some(m) = read_json(&self.marker_path()) else {
            return false;
        };
        let at = |k: &str| m.get(k).and_then(Value::as_i64).filter(|t| *t <= now);
        match (at("startedAt"), at("doneAt")) {
            (Some(start), Some(done)) if done >= start => now - done < REFRESH_FLOOR_MS,
            (Some(start), _) => now - start < REFRESH_GIVE_UP_MS,
            _ => false,
        }
    }

    pub fn lang(&self) -> Lang {
        let system = sys_locale::get_locale();
        Lang::from_setting(&self.settings.language, system.as_deref())
    }

    /// The snapshot the cache holds, as of `now`. No network, nothing written.
    ///
    /// The quick read: limits, forecasts and today's totals, without going through every
    /// usage event (the status line and the hook run all the time and need none of them).
    /// Agents whose windows are estimated from a token budget do need the events, so with
    /// one of those configured everything is read.
    pub fn load(&self, now: i64) -> Loaded {
        let budgets = self
            .settings
            .providers
            .values()
            .any(|c| c.enabled && (c.budget5h > 0.0 || c.budget_week > 0.0));
        self.read(now, budgets)
    }

    /// The same, with every usage event read: also the tokens counted per window, which
    /// `usage.would_fit` turns into percentage points.
    pub fn load_with_events(&self, now: i64) -> Loaded {
        self.read(now, true)
    }

    fn read(&self, now: i64, events: bool) -> Loaded {
        let cached = UsageService::read_cache(
            &self.cache_path(),
            self.env.clone(),
            &self.settings,
            now,
            events,
        );
        Loaded {
            snapshot: cached.snapshot,
            saved_at: cached.saved_at,
        }
    }

    /// Collect now, in this process (the `refresh` command): read the logs of `providers`
    /// and ask their usage APIs, the way the app's own polling does, then save the cache.
    ///
    /// Left alone unless `force`: a cache under a minute old (the app is running), another
    /// refresh that is under way, and an API that was asked within the app's polling interval.
    pub fn refresh(&self, providers: &[String], force: bool, now: i64) -> RefreshReport {
        let before = self.load(now);
        if let (false, Some(age)) = (force, before.age_ms(now).filter(|a| *a < FRESH_MS)) {
            return RefreshReport::Fresh { age_ms: age };
        }
        if !force && self.refresh_busy(now) {
            return RefreshReport::Busy;
        }
        let mut api_at = read_json(&self.marker_path())
            .and_then(|m| m.get("apiAt")?.as_object().cloned())
            .unwrap_or_default();
        let api_every = self.settings.poll_api_sec.max(60) as i64 * 1000;
        let mut gated = self.settings.clone();
        let mut asked = vec![];
        for (id, cfg) in gated.providers.iter_mut() {
            if !providers.iter().any(|p| p == id) {
                cfg.enabled = false;
                continue;
            }
            if !cfg.enabled {
                continue;
            }
            let read_at = before
                .snapshot
                .providers
                .iter()
                .find(|p| &p.id == id)
                .and_then(|p| p.limits_at);
            let tried_at = api_at.get(id).and_then(Value::as_i64);
            let recent = |t: Option<i64>| t.is_some_and(|t| now >= t && now - t < api_every);
            if self.offline || (!force && (recent(read_at) || recent(tried_at))) {
                cfg.use_api = false;
            } else if cfg.use_api {
                api_at.insert(id.clone(), json!(now));
                asked.push(id.clone());
            }
        }
        let _ = std::fs::create_dir_all(&self.dir);
        let marker = json!({ "startedAt": now, "apiAt": api_at });
        let _ = std::fs::write(self.marker_path(), marker.to_string());
        let http: Box<dyn Http> = if self.offline {
            Box::new(NoHttp)
        } else {
            Box::new(UreqHttp::new(Duration::from_secs(15)))
        };
        let mut svc = UsageService::new(Some(self.cache_path()), self.env.clone(), http, now);
        svc.load();
        svc.refresh(&gated, false, now); // saves the cache
        let marker = json!({ "startedAt": now, "doneAt": now_ms().max(now), "apiAt": api_at });
        let _ = std::fs::write(self.marker_path(), marker.to_string());
        RefreshReport::Done { asked }
    }

    /// Start `refresh` as a process of its own and give it up to `wait` to rewrite the cache.
    /// True once the cache has changed. Nothing is started while one is under way or just
    /// finished; the refresh itself is never cut short, it just isn't waited for any longer.
    pub fn refresh_in_background(&self, provider: &str, wait: Duration) -> bool {
        let now = now_ms();
        let cache = self.cache_path();
        let stamp = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
        let before = stamp(&cache);
        if !self.refresh_busy(now) && !spawn_refresh(provider) {
            return false;
        }
        let deadline = Instant::now() + wait;
        loop {
            if stamp(&cache) != before {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(40));
        }
    }
}

pub enum RefreshReport {
    /// The cache is young enough to be someone's work in progress (the app's).
    Fresh {
        age_ms: i64,
    },
    /// Another refresh is under way or just finished.
    Busy,
    Done {
        asked: Vec<String>,
    },
}

fn spawn_refresh(provider: &str) -> bool {
    use std::process::{Command, Stdio};
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let mut cmd = Command::new(exe);
    cmd.args(["refresh", "--provider", provider])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        keep_std_handles_private();
    }
    match cmd.spawn() {
        Ok(mut child) => {
            // reap it if this process outlives it (the MCP server does)
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            true
        }
        Err(_) => false,
    }
}

/// On Windows a child process inherits every inheritable handle of its parent, and the pipes
/// this process was given as stdin, stdout and stderr are inheritable. A background refresh
/// holding our stdout open would keep the caller waiting (Claude Code reads a status line
/// until its pipe closes) for as long as the refresh runs. So they are made private first;
/// this process goes on using them as before.
#[cfg(target_os = "windows")]
fn keep_std_handles_private() {
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::raw::HANDLE;
    extern "system" {
        fn SetHandleInformation(handle: HANDLE, mask: u32, flags: u32) -> i32;
    }
    const HANDLE_FLAG_INHERIT: u32 = 1;
    let handles = [
        std::io::stdin().as_raw_handle(),
        std::io::stdout().as_raw_handle(),
        std::io::stderr().as_raw_handle(),
    ];
    for handle in handles {
        if handle.is_null() || handle as isize == -1 {
            continue; // no such stream (a GUI program started without a console)
        }
        // SAFETY: a handle this process owns; only whether children inherit it changes.
        unsafe {
            SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
        }
    }
}

#[cfg(test)]
pub mod testing {
    //! A data folder with a cache in it, for the tests of the commands.
    use super::*;
    use agentmeter_core::time::HOUR;
    use agentmeter_core::usage::common::Limits;
    use agentmeter_core::usage::UsageWindow;
    use std::collections::HashMap;

    pub struct Fixture {
        pub dir: tempfile::TempDir,
        pub now: i64,
    }

    impl Fixture {
        pub fn env(&self) -> Env {
            let home = self.dir.path().join("home");
            let data = self.dir.path().join("data");
            Env {
                home,
                vars: HashMap::from([
                    (
                        "AGENTMETER_DATA_DIR".to_string(),
                        data.to_string_lossy().to_string(),
                    ),
                    ("AGENTMETER_OFFLINE".to_string(), "1".to_string()),
                ]),
            }
        }
        pub fn store(&self) -> Store {
            Store::with_env(self.env())
        }
        pub fn write_settings(&self, v: Value) {
            let dir = data_dir(&self.env());
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("settings.json"), v.to_string()).unwrap();
        }
    }

    /// An empty data folder: no cache, no settings.
    pub fn empty() -> Fixture {
        Fixture {
            dir: tempfile::tempdir().unwrap(),
            now: now_ms(),
        }
    }

    /// A cache holding Claude's 5H at `five`% (resetting in 100 min) and WK at `week`%.
    pub fn with_claude(five: f64, week: f64) -> Fixture {
        let f = empty();
        let now = f.now;
        let store = f.store();
        let mut svc = UsageService::new(Some(store.cache_path()), f.env(), Box::new(NoHttp), now);
        let st = svc.state_mut("claude");
        st.log_files = 1;
        st.limits = Some(Limits {
            at: now - MIN,
            windows: vec![
                UsageWindow::new("5h", "5H", five, Some(now + 100 * MIN), "api").minutes(300),
                UsageWindow::new("7d", "WK", week, Some(now + 70 * HOUR), "api").minutes(10080),
            ],
        });
        svc.save(now, true);
        f
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;

    #[test]
    fn data_folder_follows_the_app() {
        let f = empty();
        let mut env = f.env();
        assert_eq!(data_dir(&env), f.dir.path().join("data"));
        env.vars.clear();
        let d = data_dir(&env);
        assert!(d.starts_with(&env.home) || cfg!(target_os = "windows"));
        assert!(d.ends_with(APP_ID));
    }

    #[test]
    fn no_cache_is_an_empty_snapshot_not_an_error() {
        let f = empty();
        let l = f.store().load(f.now);
        assert_eq!(l.saved_at, None);
        assert!(l.is_stale(f.now));
        assert!(l.snapshot.providers.iter().all(|p| p.windows.is_empty()));
        // a mangled cache or settings file reads the same way
        let store = f.store();
        std::fs::create_dir_all(&store.dir).unwrap();
        std::fs::write(store.cache_path(), b"{ nope").unwrap();
        std::fs::write(store.dir.join("settings.json"), b"[[[").unwrap();
        let store = f.store();
        assert_eq!(store.load(f.now).saved_at, None);
        assert!(store.settings.guard.enabled);
    }

    #[test]
    fn cache_becomes_the_widgets_snapshot() {
        let f = with_claude(78.0, 23.0);
        let l = f.store().load(f.now);
        assert_eq!(l.saved_at, Some(f.now));
        assert!(!l.is_stale(f.now));
        assert!(l.is_stale(f.now + STALE_MS + 1));
        let p = l
            .snapshot
            .providers
            .iter()
            .find(|p| p.id == "claude")
            .unwrap();
        assert_eq!(p.windows[0].used_percent, 78.0);
        assert!(p.windows[0].elapsed.is_some(), "enriched like the widget's");
        // once the window's reset time passes, the old percentage is gone
        let later = f.store().load(f.now + 101 * MIN);
        let p = later
            .snapshot
            .providers
            .iter()
            .find(|p| p.id == "claude")
            .unwrap();
        assert_eq!(p.windows[0].used_percent, 0.0);
    }

    #[test]
    fn refresh_leaves_a_fresh_cache_alone_and_offline_reads_only_logs() {
        let f = with_claude(78.0, 23.0);
        let store = f.store();
        let all = vec!["claude".to_string()];
        assert!(matches!(
            store.refresh(&all, false, f.now + 1000),
            RefreshReport::Fresh { .. }
        ));
        // forced, but offline: the API is not asked and the reading is kept
        let later = f.now + 5 * MIN;
        match store.refresh(&all, true, later) {
            RefreshReport::Done { asked } => assert!(asked.is_empty()),
            _ => panic!("a forced refresh must run"),
        }
        // right after one finished the next waits its turn; later it runs again
        assert!(store.refresh_busy(later + 1000));
        assert!(matches!(
            store.refresh(&all, false, later + 2 * MIN),
            RefreshReport::Done { .. }
        ));
        let soon = later + 2 * MIN + 30_000;
        assert!(matches!(
            store.refresh(&all, false, soon),
            RefreshReport::Fresh { .. }
        ));
        // one that began and never finished holds the others back for a while, not for ever
        std::fs::write(
            store.marker_path(),
            json!({ "startedAt": soon }).to_string(),
        )
        .unwrap();
        assert!(store.refresh_busy(soon + MIN));
        assert!(matches!(
            store.refresh(&all, false, soon + 2 * MIN),
            RefreshReport::Busy
        ));
        assert!(!store.refresh_busy(soon + REFRESH_GIVE_UP_MS + 1));
        std::fs::write(store.marker_path(), b"[1, 2").unwrap();
        assert!(!store.refresh_busy(soon));
        // the cache is the one the last refresh that ran wrote, with the reading intact
        let later = later + 2 * MIN;
        let l = store.load(later);
        assert!(l.saved_at.unwrap() >= later);
        let p = l
            .snapshot
            .providers
            .iter()
            .find(|p| p.id == "claude")
            .unwrap();
        assert_eq!(p.windows[0].used_percent, 78.0);
        assert_eq!(p.api_error, None);
    }
}
