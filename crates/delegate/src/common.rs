use serde_json::Value;
use std::env;
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static ATOMIC_NONCE: AtomicU64 = AtomicU64::new(1);

pub type Res<T> = Result<T, String>;
pub fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}
pub const GUARDS: [&str; 7] = [
    "DELEGATE_AGENT",
    "DELEGATE_PARENT_RUN",
    "PI_DELEGATE_ACTIVE",
    "DELEGATE_RUN_DIR",
    "DELEGATE_LANE_HELD",
    "PI_DELEGATE_AGENT",
    "PI_DELEGATE_PARENT_RUN",
];
/// Parent-controller session variables stripped when launching colleagues (from `hosts.rs`).
pub const CONTROLLER_ENV: &[&str] = &crate::hosts::CONTROLLER_STRIP_ENV;
/// Where the caller's session id comes from (from `hosts.rs`).
pub const CALLER_ENV: &[&str] = &crate::hosts::CALLER_ENV_ALL;
fn env_nonempty(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}
pub fn caller_source() -> Option<(String, &'static str)> {
    crate::hosts::caller_source_with(env_nonempty)
}
#[cfg(test)]
fn caller_source_with(get: impl Fn(&str) -> Option<String>) -> Option<(String, &'static str)> {
    crate::hosts::caller_source_with(get)
}
pub fn caller() -> Option<String> {
    caller_source().map(|(id, _)| id)
}

pub(crate) fn proc_stat_state_ppid_ticks_tty(pid: u32) -> Option<(char, u32, u64, i32)> {
    let txt = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rparen = txt.rfind(')')?;
    let fields: Vec<&str> = txt.get(rparen + 2..)?.split_whitespace().collect();
    // fields[0]=state, fields[1]=ppid, fields[4]=tty_nr (field 7), fields[19]=starttime (field 22).
    let state = fields.first()?.chars().next()?;
    let ppid = fields.get(1)?.parse::<u32>().ok()?;
    let tty_nr = fields.get(4)?.parse::<i32>().unwrap_or(0);
    let ticks = fields.get(19)?.parse::<u64>().ok()?;
    Some((state, ppid, ticks, tty_nr))
}

/// Write `<run>/stall-warning.json` unless an active warning of a different `kind` is present.
pub fn write_stall_warning_for_kind(run: &Path, kind: &str, warning: &Value) -> bool {
    let path = run.join("stall-warning.json");
    if path.is_file() {
        let existing = json(&path);
        let existing_kind = s(&existing, "kind");
        if !existing_kind.is_empty() && existing_kind != kind {
            return false;
        }
    }
    write_json(path, warning).is_ok()
}

/// Remove `<run>/stall-warning.json` only if its `kind` matches `kind`.
pub fn clear_stall_warning_for_kind(run: &Path, kind: &str) {
    let path = run.join("stall-warning.json");
    if path.is_file() {
        let existing = json(&path);
        if s(&existing, "kind") == kind {
            let _ = fs::remove_file(&path);
        }
    }
}

pub fn pid_alive_with_ticks(pid: u32, expected_ticks: Option<u64>) -> bool {
    if !pid_alive(pid as i32) {
        return false;
    }
    if let Some((state, _ppid, actual_ticks, _tty_nr)) = proc_stat_state_ppid_ticks_tty(pid) {
        if state == 'Z' {
            return false;
        }
        if let Some(exp) = expected_ticks.filter(|&t| t > 0) {
            if actual_ticks != exp {
                return false;
            }
        }
    }
    true
}

fn pid_is_delegate_colleague(pid: u32) -> bool {
    let Ok(raw) = fs::read(format!("/proc/{pid}/environ")) else {
        return false;
    };
    raw.split(|&b| b == 0).any(|entry| {
        entry
            .strip_prefix(b"PI_DELEGATE_ACTIVE=")
            .is_some_and(|v| !v.is_empty() && v != b"0")
    })
}

fn is_harness_cmdline(pid: u32, source: Option<&str>) -> bool {
    let Ok(raw) = fs::read(format!("/proc/{pid}/cmdline")) else {
        return false;
    };
    let tokens: Vec<String> = raw
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    let Some(first) = tokens.first() else {
        return false;
    };
    let base = Path::new(first)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(first);
    crate::hosts::matches_harness_process(base, &tokens, source)
}

pub(crate) fn find_session_harness_pid(source: Option<&str>) -> Option<(u32, u64, i32)> {
    if env::var("DELEGATE_SESSION_HARNESS_PID").ok().as_deref() == Some("0") {
        return None;
    }
    let mut pid = std::os::unix::process::parent_id();
    for _ in 0..8 {
        if pid <= 1 {
            break;
        }
        let (_state, ppid, ticks, tty_nr) = proc_stat_state_ppid_ticks_tty(pid)?;
        if is_harness_cmdline(pid, source) && !pid_is_delegate_colleague(pid) {
            return Some((pid, ticks, tty_nr));
        }
        if ppid == pid {
            break;
        }
        pid = ppid;
    }
    None
}

pub(crate) fn current_terminal_id(harness_tty_nr: i32) -> Option<String> {
    for (env_key, prefix) in [
        ("TMUX_PANE", "tmux"),
        ("TERM_SESSION_ID", "term"),
        ("WEZTERM_PANE", "wezterm"),
        ("KITTY_WINDOW_ID", "kitty"),
        ("WINDOWID", "win"),
    ] {
        if let Ok(val) = env::var(env_key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(format!("{prefix}:{trimmed}"));
            }
        }
    }
    if harness_tty_nr != 0 {
        return Some(format!("tty:{harness_tty_nr}"));
    }
    if let Some((_, _, _, self_tty)) = proc_stat_state_ppid_ticks_tty(std::process::id()) {
        if self_tty != 0 {
            return Some(format!("tty:{self_tty}"));
        }
    }
    None
}

fn current_cwd_canonical() -> Option<String> {
    let cwd = env::current_dir().ok()?;
    let canon = fs::canonicalize(&cwd).unwrap_or(cwd);
    Some(canon.to_string_lossy().into_owned())
}

/// Lock-free best-effort recording of the caller's activity timestamp, terminal, cwd,
/// repos where delegate was used, and enclosing harness PID (when detected) into
/// `<state>/sessions.json` so the Stop hook can tell whether a session is still live
/// using delegate's own timestamps, gate cross-session penetration to sessions that
/// actually used delegate in this repo, and suggest `delegate adopt <run>` after `/clear`.
pub fn touch_caller_session() {
    touch_caller_session_for_repo(None);
}

pub fn touch_caller_session_for_repo(explicit_repo: Option<&Path>) {
    let Some((id, source)) = caller_source() else {
        return;
    };
    let state = state_dir();
    if fs::create_dir_all(&state).is_err() {
        return;
    }
    let path = state.join("sessions.json");
    let mut doc = json(&path);
    if !doc.is_object() {
        doc = serde_json::json!({});
    }
    let now_epoch = epoch() as i64;
    let cutoff = now_epoch - 14 * 86_400;
    let harness = find_session_harness_pid(Some(source));
    let tty = current_terminal_id(harness.map_or(0, |(_, _, tty_nr)| tty_nr));
    let cwd = current_cwd_canonical();
    let mut repo_entries: Vec<String> = Vec::new();
    let mut push_entry = |root: PathBuf| {
        let s = root.to_string_lossy().into_owned();
        if !s.is_empty() && !repo_entries.contains(&s) {
            repo_entries.push(s);
        }
    };
    if let Some(er) = explicit_repo {
        let root = git_top_fast(er)
            .unwrap_or_else(|| fs::canonicalize(er).unwrap_or_else(|_| er.to_path_buf()));
        push_entry(root);
    }
    // Only record `cwd` into `repos` when `cwd` is inside a git repository, so commands
    // run from a non-git directory (e.g. `$HOME` with `--workdir` or `events`) never
    // pollute `repos` with an ancestor directory.
    if let Some(ref c) = cwd {
        if let Some(cwd_repo) = git_top_fast(Path::new(c)) {
            push_entry(cwd_repo);
        }
    }
    if let Some(map) = doc.as_object_mut() {
        let prev = map.get(&id).cloned().unwrap_or(Value::Null);
        map.retain(|k, v| {
            k == &id
                || iso_epoch(s(v, "lastSeenAt")).is_none_or(|ts| ts >= cutoff)
        });
        let mut rec = serde_json::json!({
            "lastSeenAt": iso(),
        });
        if let Some((pid, start_ticks, _tty_nr)) = harness {
            rec["pid"] = serde_json::json!(pid);
            rec["startTicks"] = serde_json::json!(start_ticks);
        } else if let Some(prev_pid) = prev["pid"]
            .as_u64()
            .filter(|&p| p > 0 && p <= u32::MAX as u64)
        {
            let prev_ticks = prev["startTicks"].as_u64();
            if pid_alive_with_ticks(prev_pid as u32, prev_ticks) {
                rec["pid"] = serde_json::json!(prev_pid);
                if let Some(ticks) = prev_ticks {
                    rec["startTicks"] = serde_json::json!(ticks);
                }
            }
        }
        if let Some(t) = tty.or_else(|| {
            let old = s(&prev, "tty");
            (!old.is_empty()).then(|| old.to_string())
        }) {
            rec["tty"] = serde_json::json!(t);
        }
        if let Some(c) = cwd {
            rec["cwd"] = serde_json::json!(c);
        } else {
            let old = s(&prev, "cwd");
            if !old.is_empty() {
                rec["cwd"] = serde_json::json!(old);
            }
        }
        let mut repos: Vec<String> = strings(&prev["repos"]);
        if repos.is_empty() {
            let old_cwd = s(&prev, "cwd").trim();
            if !old_cwd.is_empty() {
                let p = Path::new(old_cwd);
                let migrated = git_top_fast(p)
                    .unwrap_or_else(|| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()));
                let ms = migrated.to_string_lossy().into_owned();
                if !ms.is_empty() {
                    repos.push(ms);
                }
            }
        }
        for r in repo_entries {
            if !repos.contains(&r) {
                repos.push(r);
            }
        }
        if repos.len() > 64 {
            let keep_from = repos.len() - 64;
            repos = repos.split_off(keep_from);
        }
        if !repos.is_empty() {
            rec["repos"] = serde_json::json!(repos);
        }
        map.insert(id, rec);
    }
    let _ = write_json(&path, &doc);
}
pub fn setting(name: &str, default: &str) -> String {
    env::var(format!("DELEGATE_{name}"))
        .ok()
        .filter(|x| !x.is_empty())
        .or_else(|| {
            env::var(format!("PI_DELEGATE_{name}"))
                .ok()
                .filter(|x| !x.is_empty())
        })
        .unwrap_or_else(|| default.to_string())
}
pub fn number(name: &str, default: u64) -> Res<u64> {
    let s = setting(name, &default.to_string());
    if !s.bytes().all(|b| b.is_ascii_digit()) || s.is_empty() {
        return Err(format!(
            "DELEGATE_{name} must be a non-negative integer (0 = unlimited), got {s:?}"
        ));
    }
    s.parse::<u64>().map_err(|e| e.to_string())
}
pub fn seconds(s: &str) -> Res<f64> {
    let (digits, factor) = match s.as_bytes().last() {
        Some(b's') => (&s[..s.len() - 1], 1.0),
        Some(b'm') => (&s[..s.len() - 1], 60.0),
        Some(b'h') => (&s[..s.len() - 1], 3600.0),
        Some(b'd') => (&s[..s.len() - 1], 86400.0),
        _ => (s, 1.0),
    };
    if digits.is_empty()
        || digits.matches('.').count() > 1
        || !digits.bytes().all(|b| b.is_ascii_digit() || b == b'.')
    {
        return Err(format!(
            "invalid positive duration: {s} (e.g. 90, 90s, 15m, 1h)"
        ));
    }
    let n = digits.parse::<f64>().unwrap_or(0.0) * factor;
    if n <= 0.0 || !n.is_finite() {
        return Err(format!(
            "invalid positive duration: {s} (e.g. 90, 90s, 15m, 1h)"
        ));
    }
    Ok(n)
}
pub fn now_ns() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
}
pub fn epoch() -> f64 {
    now_ns() as f64 / 1e9
}
pub fn format_epoch(ts: i64, local: bool, pattern: &str) -> String {
    let t = ts as libc::time_t;
    let mut tm = unsafe { std::mem::zeroed::<libc::tm>() };
    unsafe {
        if local {
            libc::localtime_r(&t, &mut tm);
        } else {
            libc::gmtime_r(&t, &mut tm);
        }
    }
    let p = CString::new(pattern).unwrap_or_default();
    let mut buf = [0u8; 64];
    let n = unsafe { libc::strftime(buf.as_mut_ptr().cast(), buf.len(), p.as_ptr(), &tm) };
    String::from_utf8_lossy(&buf[..n]).into_owned()
}
pub fn format_time(local: bool, pattern: &str) -> String {
    let t = unsafe { libc::time(std::ptr::null_mut()) };
    format_epoch(t as i64, local, pattern)
}
pub fn iso() -> String {
    format_time(false, "%Y-%m-%dT%H:%M:%SZ")
}
pub fn stamp() -> String {
    format_time(true, "%Y%m%d-%H%M%S")
}
pub fn slug(text: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for ch in text.trim().chars() {
        if ch.is_alphanumeric() || ch == '_' {
            out.push(ch);
            dash = false;
        } else if !out.is_empty() && !dash {
            out.push('-');
            dash = true;
        }
        if out.chars().count() >= 32 {
            break;
        }
    }
    out.trim_matches('-').to_string()
}
pub fn iso_epoch(value: &str) -> Option<i64> {
    let field = |start: usize, end: usize| value.get(start..end)?.parse::<i32>().ok();
    let mut tm = unsafe { std::mem::zeroed::<libc::tm>() };
    tm.tm_year = field(0, 4)? - 1900;
    tm.tm_mon = field(5, 7)? - 1;
    tm.tm_mday = field(8, 10)?;
    tm.tm_hour = field(11, 13)?;
    tm.tm_min = field(14, 16)?;
    tm.tm_sec = field(17, 19)?;
    if value.get(19..20)? != "Z" {
        return None;
    }
    Some(unsafe { libc::timegm(&mut tm) })
}
pub fn script() -> PathBuf {
    if let Some(arg) = env::args_os().next() {
        let path = PathBuf::from(arg);
        if path.is_absolute() {
            return path;
        }
        if path.components().count() > 1 {
            if let Ok(path) = std::path::absolute(path) {
                return path;
            }
        } else if let Some(path) = env::var_os("PATH").and_then(|paths| {
            env::split_paths(&paths)
                .map(|dir| dir.join(&path))
                .find(|candidate| candidate.is_file())
        }) {
            if let Ok(path) = std::path::absolute(path) {
                return path;
            }
        }
    }
    env::current_exe().unwrap_or_else(|_| PathBuf::from("delegate"))
}
#[cfg(test)]
mod test_isolation {
    use std::cell::RefCell;
    use std::ffi::CStr;
    use std::path::{Component, Path, PathBuf};
    use std::sync::OnceLock;
    use std::{env, fs};

    pub(super) struct TestDirs {
        pub(super) home: PathBuf,
        pub(super) state: PathBuf,
        pub(super) cache: PathBuf,
        pub(super) config: PathBuf,
        pub(super) runs: PathBuf,
        pub(super) legacy_runs: PathBuf,
    }

    struct RealUserRoots {
        passwd_home: Option<PathBuf>,
        initial_env_roots: Vec<(&'static str, PathBuf)>,
    }

    static REAL_USER_ROOTS: OnceLock<RealUserRoots> = OnceLock::new();
    static TEST_DIRS: OnceLock<TestDirs> = OnceLock::new();

    #[derive(Default)]
    struct Overrides {
        state: Option<PathBuf>,
        config: Option<PathBuf>,
    }

    thread_local! {
        static OVERRIDES: RefCell<Overrides> = const { RefCell::new(Overrides { state: None, config: None }) };
    }

    fn normalize_lexical(path: &Path) -> PathBuf {
        let mut out = PathBuf::new();
        for comp in path.components() {
            match comp {
                Component::CurDir => {}
                Component::ParentDir => {
                    out.pop();
                }
                other => out.push(other.as_os_str()),
            }
        }
        out
    }

    fn canonical_or_lexical(path: &Path) -> PathBuf {
        fs::canonicalize(path).unwrap_or_else(|_| normalize_lexical(path))
    }

    fn is_under(path: &Path, root: &Path) -> bool {
        let p_lex = normalize_lexical(path);
        let r_lex = normalize_lexical(root);
        if p_lex.starts_with(&r_lex) {
            return true;
        }
        let p_can = canonical_or_lexical(path);
        let r_can = canonical_or_lexical(root);
        p_can.starts_with(&r_can)
    }

    pub(super) fn passwd_home() -> Option<PathBuf> {
        unsafe {
            let pw = libc::getpwuid(libc::getuid());
            if pw.is_null() || (*pw).pw_dir.is_null() {
                return None;
            }
            let dir = CStr::from_ptr((*pw).pw_dir).to_string_lossy();
            if dir.is_empty() {
                None
            } else {
                Some(PathBuf::from(dir.into_owned()))
            }
        }
    }

    fn real_user_roots() -> &'static RealUserRoots {
        REAL_USER_ROOTS.get_or_init(|| {
            let mut initial_env_roots = Vec::new();
            for key in ["HOME", "XDG_STATE_HOME", "XDG_CONFIG_HOME", "XDG_CACHE_HOME"] {
                if let Some(val) = env::var_os(key).filter(|v| !v.is_empty()) {
                    initial_env_roots.push((key, PathBuf::from(val)));
                }
            }
            RealUserRoots {
                passwd_home: passwd_home(),
                initial_env_roots,
            }
        })
    }

    pub(super) fn test_dirs() -> &'static TestDirs {
        let _ = real_user_roots();
        TEST_DIRS.get_or_init(|| {
            let root = env::temp_dir().join(format!(
                "delegate-test-iso-{}-{}",
                std::process::id(),
                super::now_ns()
            ));
            let dirs = TestDirs {
                home: root.join("home"),
                state: root.join("state/delegate"),
                cache: root.join("cache/delegate"),
                config: root.join("config/delegate"),
                runs: root.join("runs"),
                legacy_runs: root.join("legacy-runs"),
            };
            for d in [
                &dirs.home,
                &dirs.state,
                &dirs.cache,
                &dirs.config,
                &dirs.runs,
            ] {
                let _ = fs::create_dir_all(d);
            }
            dirs
        })
    }

    /// Guard ensuring test processes never resolve user directories to real HOME/XDG roots.
    pub(super) fn assert_isolated(kind: &str, path: &Path) {
        let roots = real_user_roots();
        let tmp = env::temp_dir();
        if let Some(ref pw_home) = roots.passwd_home {
            let pw_under_tmp = is_under(pw_home, &tmp);
            let tmp_under_pw = is_under(&tmp, pw_home);
            let allowed_tmp = tmp_under_pw && is_under(path, &tmp);
            if !pw_under_tmp && is_under(path, pw_home) && !allowed_tmp {
                panic!(
                    "delegate test isolation guard: {kind}() resolved to real user directory {} (under passwd home {}); tests must use a temporary directory",
                    path.display(),
                    pw_home.display()
                );
            }
        }
        for (env_key, env_root) in &roots.initial_env_roots {
            if is_under(env_root, &tmp) {
                continue;
            }
            if is_under(path, env_root) && !is_under(path, &tmp) {
                panic!(
                    "delegate test isolation guard: {kind}() resolved to real user directory {} (under inherited {env_key}={}); tests must use a temporary directory",
                    path.display(),
                    env_root.display()
                );
            }
        }
    }

    pub(super) fn resolve_home() -> PathBuf {
        let path = test_dirs().home.clone();
        assert_isolated("home", &path);
        path
    }

    pub(super) fn resolve_state_dir() -> PathBuf {
        let path = OVERRIDES
            .with(|o| o.borrow().state.clone())
            .unwrap_or_else(|| test_dirs().state.clone());
        assert_isolated("state_dir", &path);
        path
    }

    pub(super) fn resolve_cache_dir() -> PathBuf {
        let path = test_dirs().cache.clone();
        assert_isolated("cache_dir", &path);
        path
    }

    pub(super) fn resolve_config_dir() -> PathBuf {
        let path = OVERRIDES
            .with(|o| o.borrow().config.clone())
            .unwrap_or_else(|| test_dirs().config.clone());
        assert_isolated("config_dir", &path);
        path
    }

    pub(super) fn resolve_runs_root() -> PathBuf {
        let path = test_dirs().runs.clone();
        assert_isolated("runs_root", &path);
        path
    }

    pub(super) fn resolve_legacy_runs_root() -> Option<PathBuf> {
        let path = test_dirs().legacy_runs.clone();
        assert_isolated("legacy_runs_root", &path);
        Some(path)
    }

    pub struct TestStateDirGuard {
        prev: Option<PathBuf>,
    }

    impl Drop for TestStateDirGuard {
        fn drop(&mut self) {
            OVERRIDES.with(|o| {
                o.borrow_mut().state = self.prev.take();
            });
        }
    }

    pub fn override_test_state_dir(dir: PathBuf) -> TestStateDirGuard {
        let prev = OVERRIDES.with(|o| o.borrow_mut().state.replace(dir));
        TestStateDirGuard { prev }
    }

    pub struct TestConfigDirGuard {
        prev: Option<PathBuf>,
    }

    impl Drop for TestConfigDirGuard {
        fn drop(&mut self) {
            OVERRIDES.with(|o| {
                o.borrow_mut().config = self.prev.take();
            });
        }
    }

    pub fn override_test_config_dir(dir: PathBuf) -> TestConfigDirGuard {
        let prev = OVERRIDES.with(|o| o.borrow_mut().config.replace(dir));
        TestConfigDirGuard { prev }
    }
}

#[cfg(test)]
pub use test_isolation::{override_test_config_dir, override_test_state_dir};

pub fn home() -> PathBuf {
    #[cfg(test)]
    {
        test_isolation::resolve_home()
    }
    #[cfg(not(test))]
    {
        PathBuf::from(env::var("HOME").unwrap_or_else(|_| "/tmp".into()))
    }
}
pub fn state_dir() -> PathBuf {
    #[cfg(test)]
    {
        test_isolation::resolve_state_dir()
    }
    #[cfg(not(test))]
    {
        env::var_os("XDG_STATE_HOME")
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home().join(".local/state"))
            .join("delegate")
    }
}
pub fn cache_dir() -> PathBuf {
    #[cfg(test)]
    {
        test_isolation::resolve_cache_dir()
    }
    #[cfg(not(test))]
    {
        env::var_os("XDG_CACHE_HOME")
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home().join(".cache"))
            .join("delegate")
    }
}
pub fn config_dir() -> PathBuf {
    #[cfg(test)]
    {
        test_isolation::resolve_config_dir()
    }
    #[cfg(not(test))]
    {
        env::var_os("XDG_CONFIG_HOME")
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home().join(".config"))
            .join("delegate")
    }
}
pub fn runs_root() -> PathBuf {
    #[cfg(test)]
    {
        test_isolation::resolve_runs_root()
    }
    #[cfg(not(test))]
    {
        if let Some(s) = env::var_os("DELEGATE_RUNS").or_else(|| env::var_os("PI_DELEGATE_RUNS")) {
            if !s.is_empty() {
                return PathBuf::from(s);
            }
        }
        let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        git_top_fast(&cwd).unwrap_or(cwd).join(".local/run/delegate")
    }
}
pub fn legacy_runs_root() -> Option<PathBuf> {
    #[cfg(test)]
    {
        test_isolation::resolve_legacy_runs_root()
    }
    #[cfg(not(test))]
    {
        if !setting("RUNS", "").is_empty() {
            return None;
        }
        let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Some(git_top_fast(&cwd).unwrap_or(cwd).join(".local/run/pi"))
    }
}
pub fn read(path: impl AsRef<Path>) -> String {
    fs::read_to_string(path).unwrap_or_default()
}
thread_local! {
    static READONLY_JSON_CACHE: std::cell::RefCell<Option<std::collections::HashMap<PathBuf, Value>>> =
        const { std::cell::RefCell::new(None) };
}

/// Scoped read-only cache for [`json`] calls within a single read-only command (such as
/// `delegate snapshot --json`), eliminating repeated open/read/parse of the same `meta.json`,
/// `summary.json`, and config files without affecting write commands or subsequent calls.
pub struct ReadonlyJsonCacheGuard {
    owner: bool,
}

impl ReadonlyJsonCacheGuard {
    pub fn enter() -> Self {
        let owner = READONLY_JSON_CACHE.with(|cell| {
            let mut slot = cell.borrow_mut();
            if slot.is_none() {
                *slot = Some(std::collections::HashMap::new());
                true
            } else {
                false
            }
        });
        Self { owner }
    }
}

impl Drop for ReadonlyJsonCacheGuard {
    fn drop(&mut self) {
        if self.owner {
            READONLY_JSON_CACHE.with(|cell| {
                *cell.borrow_mut() = None;
            });
        }
    }
}

pub fn json(path: impl AsRef<Path>) -> Value {
    let p = path.as_ref();
    let cached = READONLY_JSON_CACHE.with(|cell| {
        cell.borrow()
            .as_ref()
            .and_then(|map| map.get(p).cloned())
    });
    if let Some(val) = cached {
        return val;
    }
    let val = serde_json::from_str(&read(p)).unwrap_or(Value::Null);
    READONLY_JSON_CACHE.with(|cell| {
        if let Some(map) = cell.borrow_mut().as_mut() {
            map.insert(p.to_path_buf(), val.clone());
        }
    });
    val
}
/// Generate a collision-free sibling temp path: `.<name>.<pid>.<nonce>.tmp`.
pub fn atomic_tmp_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let pid = std::process::id();
    let seq = ATOMIC_NONCE.fetch_add(1, AtomicOrdering::Relaxed);
    let nonce = seq.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ (now_ns() as u64);
    path.with_file_name(format!(".{name}.{pid}.{nonce:016x}.tmp"))
}

/// Atomic file write: unique PID+nonce sibling temp file -> `write_all` -> `sync_data` -> `rename`.
pub fn atomic_write(path: impl AsRef<Path>, data: impl AsRef<[u8]>) -> Res<()> {
    let path = path.as_ref();
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if !parent.exists() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create directory {}: {e}", parent.display()))?;
        }
    }
    let tmp = atomic_tmp_path(path);
    let res = (|| -> io::Result<()> {
        let mut f = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp)?;
        f.write_all(data.as_ref())?;
        f.sync_data()?;
        Ok(())
    })();
    if let Err(err) = res {
        let _ = fs::remove_file(&tmp);
        return Err(format!("failed to write {}: {err}", path.display()));
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!(
            "failed to rename {} -> {}: {err}",
            tmp.display(),
            path.display()
        ));
    }
    Ok(())
}

pub fn write(path: impl AsRef<Path>, data: impl AsRef<[u8]>) -> Res<()> {
    atomic_write(path, data)
}
pub fn write_json(path: impl AsRef<Path>, val: &Value) -> Res<()> {
    atomic_write(path, format!("{val}\n"))
}

/// Write `<run>/meta.json` while preserving `caller` and `callerSource` if they were
/// updated on disk by another command (e.g. `delegate adopt` on a running run), syncing
/// the newer on-disk values back into the in-memory `meta` before writing.
pub fn write_meta_preserving_caller(run: &Path, meta: &mut Value) -> Res<()> {
    let path = run.join("meta.json");
    let disk = json(&path);
    if disk.is_object() {
        let disk_caller = s(&disk, "caller").trim().to_string();
        let mem_caller = s(meta, "caller").trim().to_string();
        let disk_source = s(&disk, "callerSource").trim().to_string();
        let mem_source = s(meta, "callerSource").trim().to_string();
        if !disk_caller.is_empty() && disk_caller != mem_caller {
            meta["caller"] = serde_json::json!(disk_caller);
            if !disk_source.is_empty() {
                meta["callerSource"] = serde_json::json!(disk_source);
            } else if let Some(obj) = meta.as_object_mut() {
                obj.remove("callerSource");
            }
        } else if !disk_source.is_empty() && disk_source != mem_source {
            meta["callerSource"] = serde_json::json!(disk_source);
        }
    }
    write_json(&path, meta)
}
pub fn append(path: impl AsRef<Path>, data: &str) -> Res<()> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut f| f.write_all(data.as_bytes()))
        .map_err(|e| e.to_string())
}
pub fn append_synced(path: impl AsRef<Path>, data: &str) -> Res<()> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut f| {
            f.write_all(data.as_bytes())?;
            f.sync_data()
        })
        .map_err(|e| e.to_string())
}
pub fn touch(path: impl AsRef<Path>) {
    let _ = OpenOptions::new().create(true).append(true).open(path);
}
pub fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}
pub fn n(v: &Value, key: &str) -> i64 {
    v.get(key).and_then(Value::as_i64).unwrap_or(0)
}
pub fn b(v: &Value, key: &str) -> bool {
    v.get(key).and_then(Value::as_bool).unwrap_or(false)
}
pub fn clip(s: &str, max: usize) -> String {
    let mut c = s.chars();
    let x: String = c.by_ref().take(max).collect();
    if c.next().is_some() {
        format!("{x}...")
    } else {
        x
    }
}
pub fn format_bytes(bytes: u64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const KIB: f64 = 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.1} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}
pub fn repository_relative(path: &str, top: &str) -> String {
    let path = Path::new(path);
    let top = Path::new(top);
    if !path.is_absolute() || !top.is_absolute() {
        return path.to_string_lossy().into_owned();
    }
    let path_parts = path.components().collect::<Vec<_>>();
    let top_parts = top.components().collect::<Vec<_>>();
    let shared = path_parts
        .iter()
        .zip(&top_parts)
        .take_while(|(a, b)| a == b)
        .count();
    let mut relative = PathBuf::new();
    for _ in shared..top_parts.len() {
        relative.push("..");
    }
    for component in &path_parts[shared..] {
        relative.push(component.as_os_str());
    }
    relative.to_string_lossy().into_owned()
}
pub fn lock(path: &Path, exclusive: bool, nonblock: bool) -> io::Result<File> {
    let f = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    let op = if exclusive {
        libc::LOCK_EX
    } else {
        libc::LOCK_SH
    } | if nonblock { libc::LOCK_NB } else { 0 };
    if unsafe { libc::flock(f.as_raw_fd(), op) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(f)
}
pub fn locked_file(path: &Path, content: &str) -> Res<File> {
    let tmp = atomic_tmp_path(path);
    let mut f = lock(&tmp, true, false)
        .map_err(|e| format!("failed to lock {}: {e}", path.display()))?;
    let res = (|| -> io::Result<()> {
        f.set_len(0)?;
        f.write_all(content.as_bytes())?;
        f.sync_data()?;
        Ok(())
    })();
    if let Err(err) = res {
        let _ = fs::remove_file(&tmp);
        return Err(format!("failed to write {}: {err}", path.display()));
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!(
            "failed to rename {} -> {}: {err}",
            tmp.display(),
            path.display()
        ));
    }
    Ok(f)
}
pub fn cmd_output(mut c: Command) -> Res<Output> {
    crate::locks::assert_not_holding_state_lock("subprocess");
    c.output().map_err(|e| e.to_string())
}
/// All Git invocations, including source probes, must avoid optional index writes.
pub fn git_command() -> Command {
    crate::locks::assert_not_holding_state_lock("git");
    let mut command = Command::new("git");
    command.env("GIT_OPTIONAL_LOCKS", "0");
    command
}
pub fn git(top: &Path, args: &[&str]) -> Res<Vec<u8>> {
    let o = cmd_output({
        let mut c = git_command();
        c.arg("-C").arg(top).args(args);
        c
    })?;
    if !o.status.success() {
        return Err(String::from_utf8_lossy(&o.stderr).trim().to_string());
    }
    Ok(o.stdout)
}
pub fn git_text(top: &Path, args: &[&str]) -> Res<String> {
    Ok(String::from_utf8_lossy(&git(top, args)?)
        .trim_end()
        .to_string())
}
pub fn git_top(path: &Path) -> Option<PathBuf> {
    if env::var_os("GIT_DIR").is_none() && env::var_os("GIT_WORK_TREE").is_none() {
        return git_top_fast(path);
    }
    if crate::locks::holding_state_lock() {
        return git_top_fast(path);
    }
    git_text(path, &["rev-parse", "--show-toplevel"])
        .ok()
        .map(PathBuf::from)
}
/// Pure-filesystem git toplevel lookup (<0.05ms, zero subprocesses, safe anywhere).
pub fn git_top_fast(path: &Path) -> Option<PathBuf> {
    let start = if path.is_file() {
        path.parent()?
    } else {
        path
    };
    let canonical = fs::canonicalize(start).unwrap_or_else(|_| start.to_path_buf());
    if canonical
        .components()
        .any(|c| c.as_os_str() == std::ffi::OsStr::new(".git"))
    {
        return None;
    }
    let mut cur = canonical.as_path();
    loop {
        if cur.join(".git").exists() {
            return Some(cur.to_path_buf());
        }
        cur = cur.parent()?;
    }
}
/// Pure-filesystem git common directory lookup (<0.05ms, zero git subprocesses).
pub fn git_common_dir_fast(path: &Path) -> Option<PathBuf> {
    let top = git_top_fast(path)?;
    let dot_git = top.join(".git");
    if dot_git.is_dir() {
        return Some(dot_git);
    }
    if dot_git.is_file() {
        let text = fs::read_to_string(&dot_git).ok()?;
        let raw = text.lines().next()?.trim().strip_prefix("gitdir:")?.trim();
        let git_dir = if Path::new(raw).is_absolute() {
            PathBuf::from(raw)
        } else {
            top.join(raw)
        };
        if let Ok(common_raw) = fs::read_to_string(git_dir.join("commondir")) {
            let trimmed = common_raw.trim();
            if !trimmed.is_empty() {
                let p = PathBuf::from(trimmed);
                let resolved = if p.is_absolute() { p } else { git_dir.join(p) };
                return Some(fs::canonicalize(&resolved).unwrap_or(resolved));
            }
        }
        return Some(fs::canonicalize(&git_dir).unwrap_or(git_dir));
    }
    None
}
/// Pure-filesystem resolution of `HEAD` commit SHA (<0.1ms, zero git subprocesses).
pub fn read_git_head(repo: &Path) -> Option<String> {
    if repo.as_os_str().is_empty() {
        return None;
    }
    let top = git_top_fast(repo)?;
    let dot_git = top.join(".git");
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else if dot_git.is_file() {
        let text = fs::read_to_string(&dot_git).ok()?;
        let raw = text
            .lines()
            .next()?
            .trim()
            .strip_prefix("gitdir:")?
            .trim();
        let p = PathBuf::from(raw);
        if p.is_absolute() {
            p
        } else {
            top.join(p)
        }
    } else {
        return None;
    };
    let common_dir = if let Ok(raw) = fs::read_to_string(git_dir.join("commondir")) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            git_dir.clone()
        } else {
            let p = PathBuf::from(trimmed);
            if p.is_absolute() {
                p
            } else {
                git_dir.join(p)
            }
        }
    } else {
        git_dir.clone()
    };
    let head_raw = fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let head = head_raw.trim();
    if let Some(ref_name) = head.strip_prefix("ref:") {
        let ref_name = ref_name.trim();
        for base in [&git_dir, &common_dir] {
            if let Ok(sha) = fs::read_to_string(base.join(ref_name)) {
                let sha = sha.trim();
                if sha.len() >= 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Some(sha.to_string());
                }
            }
        }
        if let Ok(packed) = fs::read_to_string(common_dir.join("packed-refs")) {
            for line in packed.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') || line.starts_with('^') {
                    continue;
                }
                if let Some((sha, name)) = line.split_once(' ') {
                    if name.trim() == ref_name
                        && sha.len() >= 40
                        && sha.bytes().all(|b| b.is_ascii_hexdigit())
                    {
                        return Some(sha.to_string());
                    }
                }
            }
        }
        None
    } else if head.len() >= 40 && head.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(head.to_string())
    } else {
        None
    }
}
pub fn strip_antigravity_env(c: &mut Command) {
    strip_antigravity_env_with_keys(c, env::vars_os().map(|(k, _)| k));
}
fn strip_antigravity_env_with_keys<I, S>(c: &mut Command, host_keys: I)
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    for k in host_keys {
        let ks = k.as_ref().to_string_lossy();
        if crate::hosts::CONTROLLER_STRIP_PREFIXES
            .iter()
            .any(|p| ks.starts_with(p))
        {
            c.env_remove(k.as_ref());
        }
    }
}
pub fn clean_env(c: &mut Command, extra: &Value) {
    clean_env_with_keys(c, extra, env::vars_os().map(|(k, _)| k));
}
fn clean_env_with_keys<I, S>(c: &mut Command, extra: &Value, host_keys: I)
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    for k in GUARDS {
        c.env_remove(k);
    }
    for k in CONTROLLER_ENV {
        c.env_remove(k);
    }
    strip_antigravity_env_with_keys(c, host_keys);
    // Existing host env and config env.CARGO_BUILD_JOBS no longer take effect;
    // delegate injects the derived (or explicit heavyJobs) CARGO_BUILD_JOBS instead.
    c.env_remove("CARGO_BUILD_JOBS");
    if let Some(obj) = extra.as_object() {
        for (k, v) in obj {
            if k == "CARGO_BUILD_JOBS" {
                continue;
            }
            if let Some(v) = v.as_str() {
                c.env(k, v);
            }
        }
    }
}
pub fn group(c: &mut Command) {
    use std::os::unix::process::CommandExt;
    unsafe {
        c.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}
pub fn killpg(pid: i32, sig: i32) {
    unsafe {
        libc::killpg(pid, sig);
    }
}
pub fn pid_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    unsafe { libc::kill(pid, 0) == 0 }
}
pub fn group_members(pgid: i32) -> bool {
    let Ok(entries) = fs::read_dir("/proc") else {
        return false;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry.file_name().to_string_lossy().parse::<i32>().ok() else {
            continue;
        };
        let stat = read(format!("/proc/{pid}/stat"));
        let Some((_, tail)) = stat.rsplit_once(") ") else {
            continue;
        };
        let f: Vec<_> = tail.split_whitespace().collect();
        if f.len() > 2 && f[0] != "Z" && f[2] == pgid.to_string() {
            return true;
        }
    }
    false
}
pub fn end_group(pid: i32, grace: f64) {
    for sig in [libc::SIGTERM, libc::SIGKILL] {
        crate::cleanup::signal_group(pid, sig);
        let start = std::time::Instant::now();
        while crate::cleanup::group_has_cleanup_members(pid)
            && start.elapsed().as_secs_f64() < grace
        {
            std::thread::sleep(Duration::from_millis(50));
        }
        if !crate::cleanup::group_has_cleanup_members(pid) {
            break;
        }
    }
}
pub fn kill_group(pid: i32, grace: f64) {
    crate::cleanup::signal_group(pid, libc::SIGTERM);
    let start = std::time::Instant::now();
    while crate::cleanup::group_has_cleanup_members(pid) && start.elapsed().as_secs_f64() < grace {
        std::thread::sleep(Duration::from_millis(100));
    }
    if crate::cleanup::group_has_cleanup_members(pid) {
        crate::cleanup::signal_group(pid, libc::SIGKILL);
    }
}
pub fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_alphanumeric() || "_@%+=:,./-".contains(c))
    {
        s.into()
    } else {
        format!("'{}'", s.replace('\'', "'\"'\"'"))
    }
}
fn last_non_empty_line(path: &Path) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = File::open(path) else {
        return String::new();
    };
    let Ok(len) = f.metadata().map(|m| m.len()) else {
        return String::new();
    };
    let start = len.saturating_sub(8192);
    if start > 0 && f.seek(SeekFrom::Start(start)).is_err() {
        return String::new();
    }
    let mut buf = Vec::new();
    if f.read_to_end(&mut buf).is_err() {
        return String::new();
    }
    let text = String::from_utf8_lossy(&buf);
    text.lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| clip(line, 160))
        .unwrap_or_default()
}

pub fn run_shell(
    command: (&str, &str),
    cwd: &Path,
    run: &Path,
    extra: &Value,
    timeout: Option<f64>,
    log: &mut File,
    holder: Option<&std::sync::atomic::AtomicI32>,
) -> Res<(i32, bool)> {
    run_shell_with(command, cwd, run, extra, timeout, log, holder, false)
}
#[allow(clippy::too_many_arguments)]
pub fn run_shell_with(
    command: (&str, &str),
    cwd: &Path,
    run: &Path,
    extra: &Value,
    timeout: Option<f64>,
    log: &mut File,
    holder: Option<&std::sync::atomic::AtomicI32>,
    force_local: bool,
) -> Res<(i32, bool)> {
    run_shell_cancellable(command, cwd, run, extra, timeout, log, holder, force_local, None)
}
#[allow(clippy::too_many_arguments)]
pub fn run_shell_isolated(
    command: (&str, &str),
    cwd: &Path,
    run: &Path,
    cleanup_dir: &Path,
    extra: &Value,
    timeout: Option<f64>,
    log: &mut File,
    holder: Option<&std::sync::atomic::AtomicI32>,
    force_local: bool,
) -> Res<(i32, bool)> {
    run_shell_inner(
        command,
        cwd,
        run,
        cleanup_dir,
        extra,
        timeout,
        log,
        holder,
        force_local,
        None,
    )
}
#[allow(clippy::too_many_arguments)]
pub fn run_shell_cancellable(
    command: (&str, &str),
    cwd: &Path,
    run: &Path,
    extra: &Value,
    timeout: Option<f64>,
    log: &mut File,
    holder: Option<&std::sync::atomic::AtomicI32>,
    force_local: bool,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Res<(i32, bool)> {
    run_shell_inner(
        command,
        cwd,
        run,
        run,
        extra,
        timeout,
        log,
        holder,
        force_local,
        cancel,
    )
}
#[allow(clippy::too_many_arguments)]
fn run_shell_inner(
    command: (&str, &str),
    cwd: &Path,
    run: &Path,
    cleanup_dir: &Path,
    extra: &Value,
    timeout: Option<f64>,
    log: &mut File,
    holder: Option<&std::sync::atomic::AtomicI32>,
    force_local: bool,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Res<(i32, bool)> {
    if cancel.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::SeqCst)) {
        return Ok((130, false));
    }
    let (command, role) = command;
    let mut c = crate::cleanup::scoped_command(cleanup_dir, role, "sh", &[]);
    c.arg("-c")
        .arg(command)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(log.try_clone().map_err(|e| e.to_string())?)
        .stderr(Stdio::from(log.try_clone().map_err(|e| e.to_string())?));
    clean_env(&mut c, extra);
    if let Some(vars) = crate::lane::current_slot_env() {
        c.env_remove("MAKEFLAGS").env_remove("CARGO_MAKEFLAGS");
        for (k, v) in vars {
            c.env(k, v);
        }
    } else {
        c.env(
            "CARGO_BUILD_JOBS",
            crate::lane::local_heavy_jobs(Some(run)).to_string(),
        );
    }
    let meta = json(run.join("meta.json"));
    if let Some(path) = crate::deny::shell_path_with(&meta, run, force_local)? {
        c.env("PATH", path);
    }
    let remote_status = cleanup_dir.join(format!("{role}.remote.json"));
    let _ = fs::remove_file(&remote_status);
    c.env("DELEGATE_SHELL_STATUS", &remote_status);
    if !force_local && matches!(role, "accept" | "verify") {
        c.env("DELEGATE_REMOTE_FALLBACK_ON_MISSING", "1");
    } else {
        c.env_remove("DELEGATE_REMOTE_FALLBACK_ON_MISSING");
    }
    let held_val = if force_local {
        "1"
    } else {
        crate::lane::current_lane_held_env()
    };
    c.env("DELEGATE_LANE_HELD", held_val)
        .env("DELEGATE_RUN_DIR", cleanup_dir);
    group(&mut c);
    let started = std::time::Instant::now();
    let queued_before = crate::lane::queued_seconds(run);
    let stall_kind = if matches!(role, "accept" | "verify" | "premerge") {
        Some("accept")
    } else if role == "generate" || role.starts_with("generate") {
        Some("generate")
    } else {
        None
    };
    let stall_limit = stall_kind.and_then(|k| crate::agents::stall_seconds(&meta, k));
    let log_path = run.join(format!("{role}.log"));
    let remote_log_path = run.join("remote-output.log");
    let mut last_log_fp = file_handle_fingerprint(log);
    let mut last_remote_log_fp = file_fingerprint(&remote_log_path);
    let mut last_output_at = std::time::Instant::now();
    let mut queued_at_last_output = 0.0_f64;
    let mut last_warn_at: Option<std::time::Instant> = None;
    let mut warned_stall = false;
    let mut child = c.spawn().map_err(|e| e.to_string())?;
    let pid = child.id() as i32;
    if let Some(h) = holder {
        h.store(pid, std::sync::atomic::Ordering::SeqCst);
    }
    if cancel.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::SeqCst)) {
        kill_group(pid, 1.0);
    }
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let waiter = std::thread::spawn(move || {
        loop {
            let mut info = unsafe { std::mem::zeroed::<libc::siginfo_t>() };
            let rc = unsafe {
                libc::waitid(
                    libc::P_PID,
                    pid as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOWAIT,
                )
            };
            if rc == 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                break;
            }
        }
        let _ = tx.send(());
    });
    let timed = loop {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break false,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
        if holder.is_none() && crate::lane::stopped() {
            break false;
        }
        if cancel.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::SeqCst)) {
            break false;
        }
        let queued = (crate::lane::queued_seconds(run) - queued_before).max(0.0);
        if let Some(limit) = timeout.filter(|t| *t > 0.0) {
            if started.elapsed().as_secs_f64() - queued >= limit {
                break true;
            }
        }
        if let Some(kind) = stall_kind {
            let log_grew = file_handle_output_advanced(log, &mut last_log_fp);
            let remote_grew = file_output_advanced(&remote_log_path, &mut last_remote_log_fp);
            if log_grew || remote_grew {
                last_output_at = std::time::Instant::now();
                queued_at_last_output = queued;
                if warned_stall {
                    let _ = fs::remove_file(run.join("stall-warning.json"));
                    warned_stall = false;
                    last_warn_at = None;
                }
            } else if let Some(limit) = stall_limit {
                let silent = (last_output_at.elapsed().as_secs_f64()
                    - (queued - queued_at_last_output).max(0.0))
                .max(0.0);
                if silent >= limit
                    && last_warn_at.is_none_or(|t| t.elapsed().as_secs_f64() >= limit)
                {
                    let elapsed = (started.elapsed().as_secs_f64() - queued).max(0.0).round() as u64;
                    let silent_u64 = silent.round() as u64;
                    let last_line = last_non_empty_line(&log_path);
                    let phase_zh = if kind == "generate" { "生成" } else { "验收" };
                    let detail = if last_line.is_empty() {
                        format!("{phase_zh}已跑 {elapsed}s（{silent_u64}s 无新输出）")
                    } else {
                        format!("{phase_zh}已跑 {elapsed}s（{silent_u64}s 无新输出），最后输出：{last_line}")
                    };
                    let at = iso();
                    let _ = write_json(
                        run.join("stall-warning.json"),
                        &serde_json::json!({
                            "kind": kind,
                            "cmd": clip(command, 180),
                            "elapsedSeconds": elapsed,
                            "silentSeconds": silent_u64,
                            "limitSeconds": limit,
                            "lastLine": last_line,
                            "detail": detail,
                            "at": at,
                        }),
                    );
                    crate::supervise::log_event(
                        run,
                        serde_json::json!({
                            "e": "stall_warning",
                            "kind": kind,
                            "cmd": clip(command, 180),
                            "elapsedSeconds": elapsed,
                            "silentSeconds": silent_u64,
                            "limitSeconds": limit,
                            "lastLine": last_line,
                            "detail": detail,
                            "at": at,
                        }),
                    );
                    let run_id = s(&meta, "run");
                    let repo = if !s(&meta["worktree"], "source").is_empty() {
                        s(&meta["worktree"], "source")
                    } else if !s(&meta, "top").is_empty() {
                        s(&meta, "top")
                    } else {
                        s(&meta, "workdir")
                    };
                    crate::events::emit(
                        run_id,
                        repo,
                        "stall_warning",
                        serde_json::json!({
                            "name": s(&meta, "name"),
                            "stallKind": kind,
                            "cmd": clip(command, 120),
                            "elapsedSeconds": elapsed,
                            "silentSeconds": silent_u64,
                            "limitSeconds": limit,
                            "lastLine": last_line,
                            "detail": detail,
                        }),
                    );
                    last_warn_at = Some(std::time::Instant::now());
                    warned_stall = true;
                }
            }
        }
    };
    if warned_stall {
        let _ = fs::remove_file(run.join("stall-warning.json"));
    }
    crate::cleanup::record_with_config(cleanup_dir, run, pid);
    end_group(pid, if timed { 5.0 } else { 2.0 });
    if let Some(h) = holder {
        h.store(0, std::sync::atomic::Ordering::SeqCst);
    }
    let _ = waiter.join();
    let code = if timed {
        124
    } else {
        use std::os::unix::process::ExitStatusExt;
        let status = child.wait().map_err(|e| e.to_string())?;
        status
            .code()
            .unwrap_or_else(|| -status.signal().unwrap_or(1))
    };
    if timed {
        let _ = child.wait();
    }
    Ok((code, timed))
}
/// Metadata fingerprint of a log file used to detect new output even across
/// tail-log truncation/rename (where file size shrinks and inode changes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FileFingerprint {
    pub len: u64,
    pub modified: Option<std::time::SystemTime>,
    pub ino: u64,
}

fn fingerprint_from_meta(meta: &fs::Metadata) -> FileFingerprint {
    use std::os::unix::fs::MetadataExt;
    FileFingerprint {
        len: meta.len(),
        modified: meta.modified().ok(),
        ino: meta.ino(),
    }
}

fn fingerprint_advanced(
    cur: Option<FileFingerprint>,
    prev: &mut Option<FileFingerprint>,
) -> bool {
    if cur == *prev {
        return false;
    }
    let grew = cur.is_some_and(|fp| fp.len > 0);
    *prev = cur;
    grew
}

pub(crate) fn file_fingerprint(path: &Path) -> Option<FileFingerprint> {
    fs::metadata(path).ok().map(|m| fingerprint_from_meta(&m))
}

pub(crate) fn file_handle_fingerprint(file: &File) -> Option<FileFingerprint> {
    file.metadata().ok().map(|m| fingerprint_from_meta(&m))
}

/// Returns true if `path` has new non-empty output since `prev`, updating `prev`
/// in place. Creating or truncating a file to 0 bytes updates `prev` without
/// counting as progress.
pub(crate) fn file_output_advanced(path: &Path, prev: &mut Option<FileFingerprint>) -> bool {
    fingerprint_advanced(file_fingerprint(path), prev)
}

/// Same as `file_output_advanced`, but inspects an already-open `File` handle
/// directly (so callers using custom log filenames like `protect-generate.log`
/// are tracked accurately).
pub(crate) fn file_handle_output_advanced(
    file: &File,
    prev: &mut Option<FileFingerprint>,
) -> bool {
    fingerprint_advanced(file_handle_fingerprint(file), prev)
}

/// A queue/transport interruption is not evidence that the acceptance command failed.
pub fn shell_outcome(run: &Path, role: &str, code: i32, timed: bool) -> Value {
    let status = json(run.join(format!("{role}.remote.json")));
    let infrastructure = code == 75 && s(&status, "stage") == "infrastructure";
    serde_json::json!({"infrastructureFailure": infrastructure,
        "notExecuted": (infrastructure || timed) && status.is_object() && !b(&status, "executed"),
        "timedOut": timed, "remoteStage": status["stage"]})
}
pub fn finish_run(run: &std::path::Path, mut summary: serde_json::Value, code: i32) -> Res<()> {
    crate::runs::record_worktree_bytes(run);
    crate::source_build::record(run);
    let meta = json(run.join("meta.json"));
    if let Some(sources) = meta.get("configSources") {
        summary["configSources"] = sources.clone();
    }
    if meta["agentDeny"]
        .as_array()
        .is_some_and(|rules| !rules.is_empty())
    {
        summary["denied"] = serde_json::json!(crate::deny::count(run));
    }
    if meta["cmdOut"].is_object() || !s(&meta, "cmdOutGroup").is_empty() {
        let group = {
            let g = s(&meta, "cmdOutGroup");
            if !g.is_empty() {
                g
            } else {
                s(&meta["cmdOut"], "group")
            }
        };
        let stats = crate::cmd_out::count_stats(run);
        let configured = crate::cmd_out::parse_commands(&meta["cmdOut"]["commands"]);
        let (author_steps, compile_test_steps) =
            crate::cmd_out::count_author_steps(run, &configured);
        summary["cmdOut"] = serde_json::json!({
            "group": group,
            "enabled": b(&meta["cmdOut"], "enabled"),
            "triggers": stats.triggers,
            "truncatedBytes": stats.truncated_bytes,
            "authorSteps": author_steps,
            "compileTestSteps": compile_test_steps,
        });
    }
    summary["finishedAt"] = serde_json::json!(iso());
    write_json(run.join("summary.json"), &summary)?;
    crate::refs::mark_finished(run);
    write(run.join("exit_code"), format!("{code}\n"))?;
    let spawn_premerge = crate::premerge::mark_pending_before_finish(run, &meta, &summary);
    crate::history::record_finish(run);
    crate::board::refresh_for_run(run);
    crate::events::emit_run_finished(run, &meta, &summary);
    crate::eta::record_calibration_delivered(run, &meta, &summary);
    crate::work::on_run_finished(run, &meta, &summary);
    crate::work::check_stale_and_expired();
    crate::index::upsert_run(run);
    crate::dag_queue::advance();
    if spawn_premerge {
        crate::premerge::spawn_worker_for_meta(&meta);
    } else if s(&summary, "state") == "blocked_mainline" && summary["mainlineBlock"].is_object() {
        let src = s(&meta["worktree"], "source");
        if !src.is_empty() {
            let src_path = std::path::Path::new(src);
            let cur_head = read_git_head(src_path).unwrap_or_default();
            let blocked_base = s(&summary["mainlineBlock"], "blockedBaseHead");
            if !cur_head.is_empty() && cur_head != blocked_base {
                crate::premerge::spawn_worker_force(src_path);
            }
        }
    }
    crate::disk::maybe_spawn_auto_prune();
    Ok(())
}

pub fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0usize; b.len() + 1];
    for (i, &ac) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &bc) in b.iter().enumerate() {
            let cost = usize::from(ac != bc);
            curr[j + 1] = (prev[j + 1] + 1)
                .min(curr[j] + 1)
                .min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

const FLAG_SYNONYM_GROUPS: &[&[&str]] = &[
    &["reason", "evidence", "why"],
    &["message", "msg", "prompt"],
    &["file", "brief", "brief-file", "prompt-file"],
    &["dir", "cwd", "workdir", "repo"],
    &["ro", "readonly", "read-only"],
    &["wt", "worktree"],
    &["test", "check", "accept"],
    &["quiet", "silent", "no-result"],
    &["verbose", "full"],
    &["limit", "top", "tail", "events-limit"],
    &["format", "json"],
    &["after", "after-applied", "after-delivered", "after-work", "after-time"],
    &["force", "overwrite"],
    &["cancel", "delete", "rm", "remove"],
    &["since", "window"],
    &["notes", "note"],
];

fn normalize_flag_key(raw: &str) -> String {
    let before_eq = raw.split_once('=').map_or(raw, |(k, _)| k);
    before_eq.trim_start_matches('-').to_ascii_lowercase()
}

/// Return up to 2 closest valid flags for an unrecognized CLI argument using:
/// 1. Exact synonym group mapping (e.g. `--brief-file` / `--brief` / `--file` -> `--prompt-file`)
/// 2. Prefix match / edit distance (Levenshtein) / shared hyphen-segment prefix for long flags.
pub fn suggest_flags<'a>(arg: &str, valid_flags: &[&'a str]) -> Vec<&'a str> {
    let arg_is_flag = arg.starts_with('-');
    let arg_is_long = arg.starts_with("--");
    let arg_key = normalize_flag_key(arg);
    if arg_key.is_empty() {
        return Vec::new();
    }

    let push_unique = |out: &mut Vec<&'a str>, cand: &'a str| {
        if out.len() < 2 && !out.contains(&cand) {
            out.push(cand);
        }
    };

    // 1. Exact synonym match among valid flags.
    let mut syn_matches: Vec<&'a str> = Vec::new();
    for group in FLAG_SYNONYM_GROUPS {
        if group.contains(&arg_key.as_str()) {
            for &cand in valid_flags {
                if cand.starts_with('-') != arg_is_flag {
                    continue;
                }
                let cand_key = normalize_flag_key(cand);
                if cand_key != arg_key && group.contains(&cand_key.as_str()) {
                    push_unique(&mut syn_matches, cand);
                }
            }
        }
    }
    if !syn_matches.is_empty() {
        return syn_matches;
    }

    // Collect distinct candidate keys matching flag polarity.
    let mut candidates: Vec<(String, &'a str)> = Vec::new();
    for &cand in valid_flags {
        if cand.starts_with('-') != arg_is_flag {
            continue;
        }
        let cand_key = normalize_flag_key(cand);
        if cand_key.len() < 2 || cand_key == arg_key {
            continue;
        }
        if !candidates.iter().any(|(_, existing)| *existing == cand) {
            candidates.push((cand_key, cand));
        }
    }

    // 2a. Prefix matches for long flags (e.g. `--prom` -> `--prompt`, `--prompt-file`).
    let mut prefix_cands: Vec<(usize, &'a str)> = Vec::new();
    if arg_is_long && arg_key.len() >= 3 {
        for (cand_key, cand) in &candidates {
            if cand_key.starts_with(&arg_key) {
                prefix_cands.push((cand_key.len() - arg_key.len(), *cand));
            }
        }
        prefix_cands.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
    }
    if arg_key.ends_with('-') && !prefix_cands.is_empty() {
        return prefix_cands.into_iter().take(2).map(|(_, c)| c).collect();
    }

    // 2b. Single-edit typos (Levenshtein == 1) beat broader prefixes so `--accep` -> `--accept`.
    let mut dist1: Vec<(usize, &'a str)> = Vec::new();
    for (cand_key, cand) in &candidates {
        if levenshtein(&arg_key, cand_key) == 1 {
            dist1.push((cand_key.len().abs_diff(arg_key.len()), *cand));
        }
    }
    if !dist1.is_empty() {
        dist1.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
        return dist1.into_iter().take(2).map(|(_, c)| c).collect();
    }

    // 2c. Long-flag prefix matches when no 1-edit typo matched.
    if !prefix_cands.is_empty() {
        return prefix_cands.into_iter().take(2).map(|(_, c)| c).collect();
    }

    // 2d. Edit distance <= 2 (<= 1 for short keys, <= 3 for long keys with ratio guard).
    let max_dist = if arg_key.len() <= 2 {
        1
    } else if arg_key.len() >= 8 {
        3
    } else {
        2
    };
    let mut edit_cands: Vec<(usize, usize, &'a str)> = Vec::new();
    for (cand_key, cand) in &candidates {
        let d = levenshtein(&arg_key, cand_key);
        if d <= max_dist
            && (d < 3 || (cand_key.len() >= 6 && d * 3 <= arg_key.len().max(cand_key.len())))
        {
            edit_cands.push((d, cand_key.len().abs_diff(arg_key.len()), *cand));
        }
    }
    if !edit_cands.is_empty() {
        edit_cands.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)).then_with(|| a.2.cmp(b.2)));
        let min_d = edit_cands[0].0;
        return edit_cands
            .into_iter()
            .filter(|(d, _, _)| *d == min_d)
            .take(2)
            .map(|(_, _, c)| c)
            .collect();
    }

    // 2e. Shared hyphen-segment prefix for compound long flags (e.g. `--prompt-path` -> `--prompt`, `--prompt-file`).
    if arg_is_long && arg_key.contains('-') {
        let first_seg = arg_key.split('-').next().unwrap_or("");
        let mut seg_cands: Vec<(usize, usize, &'a str)> = Vec::new();
        for (cand_key, cand) in &candidates {
            let super_prefix =
                cand_key.len() >= 3 && arg_key.starts_with(&format!("{cand_key}-"));
            let shared_first = first_seg.len() >= 4
                && (cand_key == first_seg || cand_key.starts_with(&format!("{first_seg}-")));
            if super_prefix || shared_first {
                let d = levenshtein(&arg_key, cand_key);
                seg_cands.push((d, cand_key.len().abs_diff(arg_key.len()), *cand));
            }
        }
        if !seg_cands.is_empty() {
            seg_cands.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)).then_with(|| a.2.cmp(b.2)));
            return seg_cands.into_iter().take(2).map(|(_, _, c)| c).collect();
        }
    }

    Vec::new()
}

/// Format an unrecognized CLI argument error with nearest-flag / synonym suggestion and 1-line usage.
/// `usage` may be a top-level command name (resolved via `help::usage_line`) or a full usage line.
pub fn unrecognized_arg(arg: &str, valid_flags: &[&str], usage: &str) -> String {
    let suggestions = suggest_flags(arg, valid_flags);
    let head = match suggestions.as_slice() {
        [] => format!("unrecognized argument '{arg}'"),
        [one] => format!("unrecognized argument '{arg}'; did you mean '{one}'?"),
        [first, second, ..] => {
            format!("unrecognized argument '{arg}'; did you mean '{first}' or '{second}'?")
        }
    };
    let resolved_usage = if usage.is_empty() {
        String::new()
    } else if let Some(stripped) = usage
        .strip_prefix("usage:")
        .or_else(|| usage.strip_prefix("Usage:"))
    {
        stripped.trim().to_string()
    } else if !usage.contains(' ') {
        crate::help::usage_line(usage).unwrap_or_else(|| format!("delegate {usage}"))
    } else {
        usage.to_string()
    };
    if resolved_usage.is_empty() {
        head
    } else {
        format!("{head}\nusage: {resolved_usage}")
    }
}

#[cfg(test)]
mod git_lock_tests {
    use super::*;
    use std::collections::HashMap;
    #[test]
    fn every_git_command_disables_optional_index_locks() {
        let command = git_command();
        assert!(command
            .get_envs()
            .any(|(key, value)| key == "GIT_OPTIONAL_LOCKS"
                && value == Some(std::ffi::OsStr::new("0"))));
    }

    #[test]
    fn caller_source_priority_respects_delegate_caller_and_antigravity_agent() {
        let lookup = |pairs: &[(&str, &str)]| {
            let map: HashMap<String, String> = pairs
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect();
            caller_source_with(move |k| map.get(k).cloned())
        };
        assert_eq!(
            lookup(&[
                ("DELEGATE_CALLER", "explicit"),
                ("ANTIGRAVITY_AGENT", "1"),
                ("ANTIGRAVITY_CONVERSATION_ID", "agy-1"),
                ("CLAUDE_CODE_SESSION_ID", "claude-1"),
            ]),
            Some(("explicit".into(), "DELEGATE_CALLER"))
        );
        assert_eq!(
            lookup(&[
                ("ANTIGRAVITY_AGENT", "1"),
                ("ANTIGRAVITY_CONVERSATION_ID", "agy-1"),
                ("CLAUDE_CODE_SESSION_ID", "claude-1"),
                ("CODEX_THREAD_ID", "codex-1"),
                ("PI_SESSION_ID", "pi-1"),
            ]),
            Some(("agy-1".into(), "ANTIGRAVITY_CONVERSATION_ID"))
        );
        assert_eq!(
            lookup(&[
                ("ANTIGRAVITY_CONVERSATION_ID", "agy-1"),
                ("CLAUDE_CODE_SESSION_ID", "claude-1"),
            ]),
            Some(("claude-1".into(), "CLAUDE_CODE_SESSION_ID"))
        );
        assert_eq!(
            lookup(&[("ANTIGRAVITY_CONVERSATION_ID", "agy-only")]),
            Some(("agy-only".into(), "ANTIGRAVITY_CONVERSATION_ID"))
        );
        assert_eq!(
            lookup(&[
                ("CODEX_THREAD_ID", "codex-1"),
                ("PI_SESSION_ID", "pi-1"),
            ]),
            Some(("codex-1".into(), "CODEX_THREAD_ID"))
        );
        assert_eq!(
            lookup(&[("PI_SESSION_ID", "pi-1")]),
            Some(("pi-1".into(), "PI_SESSION_ID"))
        );
        assert_eq!(lookup(&[]), None);
    }

    #[test]
    fn clean_env_strips_parent_controller_and_antigravity_vars() {
        let mut cmd = Command::new("true");
        let host_keys = [
            "ANTIGRAVITY_LS_ADDRESS",
            "ANTIGRAVITY_CSRF_TOKEN",
            "ANTIGRAVITY_CONVERSATION_ID",
            "ANTIGRAVITY_TRAJECTORY_ID",
            "ANTIGRAVITY_SOURCE_METADATA",
            "ANTIGRAVITY_AGENT",
            "ANTIGRAVITY_APP_DATA_DIR",
            "ANTIGRAVITY_PROJECT_ID",
            "ANTIGRAVITY_AGENTAPI_EXE",
            "ANTIGRAVITY_LS_VERSION",
            "ANTIGRAVITY_FUTURE_CUSTOM",
            "NOT_ANTIGRAVITY_VAR",
            "HOME",
        ];
        clean_env_with_keys(&mut cmd, &serde_json::json!({"CUSTOM_KEEP": "yes"}), host_keys);
        let envs: HashMap<String, Option<String>> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|val| val.to_string_lossy().into_owned()),
                )
            })
            .collect();
        for &key in CONTROLLER_ENV {
            assert_eq!(envs.get(key), Some(&None), "expected {key} to be removed");
        }
        for key in [
            "ANTIGRAVITY_LS_ADDRESS",
            "ANTIGRAVITY_CSRF_TOKEN",
            "ANTIGRAVITY_CONVERSATION_ID",
            "ANTIGRAVITY_TRAJECTORY_ID",
            "ANTIGRAVITY_SOURCE_METADATA",
            "ANTIGRAVITY_AGENT",
            "ANTIGRAVITY_APP_DATA_DIR",
            "ANTIGRAVITY_PROJECT_ID",
            "ANTIGRAVITY_AGENTAPI_EXE",
            "ANTIGRAVITY_LS_VERSION",
            "ANTIGRAVITY_FUTURE_CUSTOM",
        ] {
            assert_eq!(envs.get(key), Some(&None), "expected {key} to be removed by prefix");
        }
        assert!(!envs.contains_key("NOT_ANTIGRAVITY_VAR"));
        assert!(!envs.contains_key("HOME"));
        assert_eq!(envs.get("CUSTOM_KEEP"), Some(&Some("yes".into())));
    }

    #[test]
    fn unrecognized_arg_suggests_typos_synonyms_and_usage() {
        assert_eq!(levenshtein("comit", "commit"), 1);
        assert_eq!(levenshtein("readonl", "read-only"), 2);

        let err = unrecognized_arg("--comit", &["--commit", "--verify", "--json"], "apply");
        assert!(err.contains("unrecognized argument '--comit'; did you mean '--commit'?"), "{err}");
        assert!(err.contains("usage: delegate apply "), "{err}");

        let err2 = unrecognized_arg("--readonl", &["--read-only", "--worktree"], "start");
        assert!(err2.contains("unrecognized argument '--readonl'; did you mean '--read-only'?"), "{err2}");
        assert!(err2.contains("usage: delegate start "), "{err2}");

        let err3 = unrecognized_arg(
            "--evidence",
            &["--reason", "--json"],
            "delegate work drop <Wxx> --reason <text> [--json]",
        );
        assert!(err3.contains("unrecognized argument '--evidence'; did you mean '--reason'?"), "{err3}");
        assert!(err3.contains("usage: delegate work drop <Wxx>"), "{err3}");

        let err4 = unrecognized_arg("--wait-manual", &["--repo", "--json"], "delegate work add <title>");
        assert!(err4.starts_with("unrecognized argument '--wait-manual'\nusage: delegate work add <title>"), "{err4}");

        let reply_flags = &[
            "--prompt",
            "--prompt-file",
            "--accept",
            "--accept-also",
            "--accept-timeout",
            "--now",
            "--wait",
        ];
        for alias in ["--brief-file", "--brief", "--file"] {
            let err = unrecognized_arg(alias, reply_flags, "reply");
            assert!(
                err.contains(&format!("unrecognized argument '{alias}'; did you mean '--prompt-file'?")),
                "{err}"
            );
        }
        let err_prefix = unrecognized_arg("--prom", reply_flags, "reply");
        assert!(
            err_prefix.contains("unrecognized argument '--prom'; did you mean '--prompt' or '--prompt-file'?"),
            "{err_prefix}"
        );
        let err_dash = unrecognized_arg("--accept-", reply_flags, "reply");
        assert!(
            err_dash.contains("unrecognized argument '--accept-'; did you mean '--accept-also' or '--accept-timeout'?"),
            "{err_dash}"
        );
    }

    #[test]
    fn file_handle_and_run_shell_track_custom_log_filename_progress() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!(
            "delegate-custom-log-fp-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();

        // Direct handle test with a non-{role}.log filename.
        let custom_log_path = dir.join("protect-generate.log");
        let mut handle = File::create(&custom_log_path).unwrap();
        let mut prev = file_handle_fingerprint(&handle);
        assert!(prev.is_some());
        assert!(!file_handle_output_advanced(&handle, &mut prev));
        writeln!(handle, "building target").unwrap();
        handle.flush().unwrap();
        assert!(file_handle_output_advanced(&handle, &mut prev));
        assert!(!file_handle_output_advanced(&handle, &mut prev));

        // End-to-end run_shell test: role="generate" with custom log file
        // `protect-generate.log` (while `generate.log` does not exist) must not
        // emit stall_warning while stdout keeps growing past stall.generate.
        write_json(
            dir.join("meta.json"),
            &serde_json::json!({
                "run": "test-custom-log",
                "name": "custom-log",
                "workdir": dir.to_string_lossy(),
                "stall": {"generate": ".2s"}
            }),
        )
        .unwrap();
        let mut shell_log = File::create(&custom_log_path).unwrap();
        let (code, timed) = run_shell_with(
            (
                "i=0; while [ $i -lt 9 ]; do echo step $i; sleep 0.05; i=$((i+1)); done",
                "generate",
            ),
            &dir,
            &dir,
            &serde_json::json!({}),
            None,
            &mut shell_log,
            None,
            true,
        )
        .unwrap();
        assert_eq!((code, timed), (0, false));
        assert!(!dir.join("generate.log").exists());
        assert!(!dir.join("stall-warning.json").exists());
        let events = fs::read_to_string(dir.join("events.jsonl")).unwrap_or_default();
        assert!(
            !events.contains("stall_warning"),
            "unexpected stall_warning while custom log file was growing: {events}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_paths_are_isolated_inside_temp_dir() {
        let tmp = std::env::temp_dir();
        for (label, path) in [
            ("home", home()),
            ("state_dir", state_dir()),
            ("cache_dir", cache_dir()),
            ("config_dir", config_dir()),
            ("runs_root", runs_root()),
        ] {
            assert!(
                path.starts_with(&tmp),
                "{label}() = {} must be inside temp_dir {}",
                path.display(),
                tmp.display()
            );
        }
        let custom = tmp.join(format!(
            "delegate-override-state-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let before = state_dir();
        {
            let _guard = override_test_state_dir(custom.clone());
            assert_eq!(state_dir(), custom);
        }
        assert_eq!(state_dir(), before);
    }

    #[test]
    #[should_panic(expected = "test isolation guard")]
    fn test_isolation_guard_panics_on_real_user_state_dir() {
        let real_home = test_isolation::passwd_home()
            .expect("current uid should have a passwd home directory");
        let real_state = real_home.join(".local/state/delegate");
        let _guard = override_test_state_dir(real_state);
        let _ = state_dir();
    }

    #[test]
    fn readonly_json_cache_guard_caches_within_scope_and_clears_on_drop() {
        let dir = std::env::temp_dir().join(format!(
            "delegate-json-cache-test-{}-{}",
            std::process::id(),
            now_ns()
        ));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("sample.json");
        fs::write(&p, "{\"v\":1}\n").unwrap();

        {
            let _g = ReadonlyJsonCacheGuard::enter();
            assert_eq!(json(&p)["v"].as_i64(), Some(1));
            fs::write(&p, "{\"v\":2}\n").unwrap();
            // Still serves cached value within the same read-only scope.
            assert_eq!(json(&p)["v"].as_i64(), Some(1));
        }
        // Once dropped, subsequent reads see fresh disk contents.
        assert_eq!(json(&p)["v"].as_i64(), Some(2));
        let _ = fs::remove_dir_all(&dir);
    }
}
