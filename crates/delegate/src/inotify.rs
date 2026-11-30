//! Lightweight Linux `inotify` + `eventfd` watcher for `<state>`, runs roots, and active run
//! directories. Zero external crate dependencies — uses `libc::inotify_init1`,
//! `libc::inotify_add_watch`, `libc::eventfd`, and `libc::poll`.
//!
//! Watching parent directories with `IN_MOVED_TO | IN_CLOSE_WRITE | IN_CREATE | IN_MODIFY`
//! catches every atomic rename replacement (`rename(tmp, target)`) as well as appends, and works
//! even before the target files exist.

use std::collections::HashMap;
use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const WATCH_MASK: u32 =
    libc::IN_MOVED_TO | libc::IN_CLOSE_WRITE | libc::IN_CREATE | libc::IN_MODIFY;

/// Lightweight Linux `eventfd` used to wake a thread blocked in `StateWatcher::wait_with_wake`
/// (e.g. when a background `until_finished` lock thread notices a supervisor exit).
pub struct WakeFd {
    fd: i32,
}

impl WakeFd {
    pub fn new() -> Option<Self> {
        let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if fd < 0 {
            None
        } else {
            Some(Self { fd })
        }
    }

    pub fn notify(&self) {
        let val: u64 = 1;
        unsafe {
            let _ = libc::write(self.fd, (&val as *const u64).cast(), std::mem::size_of::<u64>());
        }
    }

    pub fn drain(&self) {
        let mut val: u64 = 0;
        loop {
            let n = unsafe {
                libc::read(self.fd, (&mut val as *mut u64).cast(), std::mem::size_of::<u64>())
            };
            if n <= 0 {
                break;
            }
        }
    }
}

impl Drop for WakeFd {
    fn drop(&mut self) {
        if self.fd >= 0 {
            unsafe {
                libc::close(self.fd);
            }
            self.fd = -1;
        }
    }
}

/// Allowlisted filenames inside an active `<run>` directory that indicate completion, cancellation,
/// or stall warnings. Streaming logs (`events.jsonl`, `*.log`, `live-usage.json`, etc.) are ignored
/// so active agent output never triggers wakeup or cross-repo rescan storms.
const RUN_DIR_WATCH_ALLOWLIST: &[&str] = &[
    "exit_code",
    "summary.json",
    ".stopped",
    "stall-warning.json",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WatchKind {
    Primary,
    RunsDir,
    RunDir,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct WatchEvent {
    /// True if any non-noise filesystem event occurred in the primary watched directory (`<state>`).
    pub primary_changed: bool,
    /// True if any non-noise filesystem event occurred in a watched `runs_dir` (e.g. a new run appeared).
    pub runs_dir_changed: bool,
    /// True if an allowlisted status/stall file changed in a watched active `run_dir`.
    pub run_changed: bool,
    /// True if `WakeFd` was signaled.
    pub woken: bool,
}

impl WatchEvent {
    pub fn any(self) -> bool {
        self.primary_changed || self.runs_dir_changed || self.run_changed || self.woken
    }

    /// True if `<state>` or a repo `runs_dir` changed and callers with `--machine` / `--stream`
    /// should rescan for newly launched runs. Status/stall updates inside an already-tracked
    /// `run_dir` (`run_changed`) do NOT require a cross-repo rescan.
    pub fn needs_rescan(self) -> bool {
        self.primary_changed || self.runs_dir_changed
    }
}

fn is_ignored_noise_name(name: &str) -> bool {
    name.ends_with(".tmp") || name.ends_with(".lock")
}

fn is_run_dir_watched_file(name: &str) -> bool {
    RUN_DIR_WATCH_ALLOWLIST.contains(&name)
}

pub struct StateWatcher {
    fd: i32,
    wds: HashMap<PathBuf, i32>,
    wd_kinds: HashMap<i32, WatchKind>,
}

impl StateWatcher {
    fn watch_with_kind(dir: &Path, kind: WatchKind, create: bool) -> Option<Self> {
        if create {
            let _ = fs::create_dir_all(dir);
        } else if !dir.is_dir() {
            return None;
        }
        let cpath = CString::new(dir.as_os_str().as_bytes()).ok()?;
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            return None;
        }
        let wd = unsafe { libc::inotify_add_watch(fd, cpath.as_ptr(), WATCH_MASK) };
        if wd < 0 {
            unsafe {
                libc::close(fd);
            }
            return None;
        }
        let mut wds = HashMap::new();
        let mut wd_kinds = HashMap::new();
        wds.insert(dir.to_path_buf(), wd);
        wd_kinds.insert(wd, kind);
        Some(Self { fd, wds, wd_kinds })
    }

    /// Start watching `dir` (typically `<state>`) as the primary watched directory.
    /// Returns `None` if `inotify` is unavailable (callers fall back to sleep).
    pub fn watch(dir: &Path) -> Option<Self> {
        Self::watch_with_kind(dir, WatchKind::Primary, true)
    }

    /// Start watching a single active `<run>` directory using the strict `RUN_DIR_WATCH_ALLOWLIST`
    /// so streaming logs (`events.jsonl`, `*.log`, `live-usage.json`) never cause wakeups.
    pub fn watch_run_dir(dir: &Path) -> Option<Self> {
        Self::watch_with_kind(dir, WatchKind::RunDir, false)
    }

    fn add_dir_with_kind(&mut self, dir: &Path, kind: WatchKind) -> bool {
        if self.wds.contains_key(dir) {
            return true;
        }
        if !dir.is_dir() {
            return false;
        }
        let Ok(cpath) = CString::new(dir.as_os_str().as_bytes()) else {
            return false;
        };
        let wd = unsafe { libc::inotify_add_watch(self.fd, cpath.as_ptr(), WATCH_MASK) };
        if wd < 0 {
            return false;
        }
        self.wds.insert(dir.to_path_buf(), wd);
        // Never downgrade an already-registered Primary or RunsDir watch on the same inode.
        self.wd_kinds.entry(wd).or_insert(kind);
        true
    }

    /// Add a repository `runs_dir` to watch for newly created runs (`runs_dir_changed`).
    pub fn add_runs_dir(&mut self, dir: &Path) -> bool {
        self.add_dir_with_kind(dir, WatchKind::RunsDir)
    }

    /// Add an active `<run>` directory to watch using the strict status/stall filename allowlist
    /// (`run_changed`, never triggers cross-repo rescan).
    pub fn add_run_dir(&mut self, dir: &Path) -> bool {
        self.add_dir_with_kind(dir, WatchKind::RunDir)
    }

    /// Remove a previously watched directory and release its kernel inotify watch descriptor.
    pub fn remove_dir(&mut self, dir: &Path) -> bool {
        let Some(wd) = self.wds.remove(dir) else {
            return false;
        };
        // Only remove from kernel if no other tracked path aliases the same wd.
        if !self.wds.values().any(|&other| other == wd) {
            self.wd_kinds.remove(&wd);
            unsafe {
                let _ = libc::inotify_rm_watch(self.fd, wd);
            }
        }
        true
    }

    /// Block until any watched file changes or `timeout` elapses.
    /// Returns `true` if one or more non-noise inotify events were observed, `false` on timeout / interrupt.
    pub fn wait_timeout(&self, timeout: Duration) -> bool {
        self.wait_with_wake(None, timeout).any()
    }

    /// Block until any watched directory has a relevant event, `wake` is signaled, or `timeout` elapses.
    pub fn wait_with_wake(&self, wake: Option<&WakeFd>, timeout: Duration) -> WatchEvent {
        let deadline = Instant::now() + timeout;
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            let ms = rem.as_millis().min(i32::MAX as u128) as i32;
            let mut pfds = [
                libc::pollfd {
                    fd: self.fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: wake.map_or(-1, |w| w.fd),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let nfds = if wake.is_some() { 2 } else { 1 };
            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), nfds, ms) };
            if rc <= 0 {
                return WatchEvent::default();
            }
            let mut ev = WatchEvent::default();
            if wake.is_some() && (pfds[1].revents & libc::POLLIN) != 0 {
                if let Some(w) = wake {
                    w.drain();
                }
                ev.woken = true;
            }
            if (pfds[0].revents & libc::POLLIN) != 0 {
                let fs_ev = self.drain_classified();
                ev.primary_changed |= fs_ev.primary_changed;
                ev.runs_dir_changed |= fs_ev.runs_dir_changed;
                ev.run_changed |= fs_ev.run_changed;
            }
            if ev.any() || Instant::now() >= deadline {
                return ev;
            }
            // Only ignored noise arrived (locks/tmp/streaming run logs); keep waiting until deadline.
        }
    }

    /// Drain queued inotify events without blocking and classify by watched directory kind.
    fn drain_classified(&self) -> WatchEvent {
        let mut buf = [0u8; 4096];
        let mut out = WatchEvent::default();
        let header_size = std::mem::size_of::<libc::inotify_event>();
        loop {
            let n = unsafe { libc::read(self.fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
            let slice = &buf[..n as usize];
            let mut offset = 0usize;
            while offset + header_size <= slice.len() {
                let raw_ev = unsafe {
                    std::ptr::read_unaligned(
                        slice.as_ptr().add(offset) as *const libc::inotify_event
                    )
                };
                let name_len = raw_ev.len as usize;
                let next = match offset
                    .checked_add(header_size)
                    .and_then(|v| v.checked_add(name_len))
                {
                    Some(v) if v <= slice.len() => v,
                    _ => break,
                };
                offset = next;
                if (raw_ev.mask & libc::IN_Q_OVERFLOW) != 0 {
                    out.primary_changed = true;
                    out.runs_dir_changed = true;
                    out.run_changed = true;
                    continue;
                }
                if (raw_ev.mask & libc::IN_IGNORED) != 0 {
                    continue;
                }
                let Some(&kind) = self.wd_kinds.get(&raw_ev.wd) else {
                    continue;
                };
                let name_opt = if name_len > 0 {
                    let raw_name = &slice[next - name_len..next];
                    let nul = raw_name
                        .iter()
                        .position(|&b| b == 0)
                        .unwrap_or(raw_name.len());
                    std::str::from_utf8(&raw_name[..nul]).ok()
                } else {
                    None
                };
                match kind {
                    WatchKind::Primary => {
                        if !name_opt.is_some_and(is_ignored_noise_name) {
                            out.primary_changed = true;
                        }
                    }
                    WatchKind::RunsDir => {
                        if !name_opt.is_some_and(is_ignored_noise_name) {
                            out.runs_dir_changed = true;
                        }
                    }
                    WatchKind::RunDir => {
                        if name_opt.is_some_and(is_run_dir_watched_file) {
                            out.run_changed = true;
                        }
                    }
                }
            }
        }
        out
    }

    /// Drain any queued inotify events without blocking.
    #[allow(dead_code)]
    pub fn drain(&self) {
        let _ = self.drain_classified();
    }
}

impl Drop for StateWatcher {
    fn drop(&mut self) {
        if self.fd >= 0 {
            unsafe {
                libc::close(self.fd);
            }
            self.fd = -1;
        }
    }
}

/// Wait for a change in `watcher` (if available) or sleep up to `timeout`.
pub fn wait_or_sleep(watcher: Option<&StateWatcher>, timeout: Duration) -> bool {
    if let Some(w) = watcher {
        w.wait_timeout(timeout)
    } else {
        std::thread::sleep(timeout);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    #[test]
    fn watcher_wakes_promptly_on_atomic_rename() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "delegate-inotify-test-{nanos}-{}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let watcher = StateWatcher::watch(&dir).expect("inotify available on Linux");
        let target = dir.join("events.seq");
        let tmp = dir.join(".events.seq.tmp");
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            fs::write(&tmp, "1\n").unwrap();
            fs::rename(&tmp, &target).unwrap();
        });
        let t0 = Instant::now();
        let woke = watcher.wait_timeout(Duration::from_secs(2));
        let elapsed = t0.elapsed();
        writer.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert!(woke, "expected inotify wakeup");
        assert!(
            elapsed < Duration::from_millis(500),
            "inotify woke too slowly: {elapsed:?}"
        );
    }

    #[test]
    fn watcher_run_dir_allowlist_rescan_split_remove_and_wake_fd() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "delegate-inotify-extra-{nanos}-{}",
            std::process::id()
        ));
        let primary = root.join("state");
        let runs_dir = root.join("runs");
        let run_dir = runs_dir.join("run-1");
        fs::create_dir_all(&primary).unwrap();
        fs::create_dir_all(&run_dir).unwrap();

        let mut watcher = StateWatcher::watch(&primary).expect("inotify available");
        assert!(watcher.add_runs_dir(&runs_dir));
        assert!(watcher.add_run_dir(&run_dir));
        let wake = std::sync::Arc::new(WakeFd::new().expect("eventfd available"));

        // 1. Lock/tmp noise in `<state>` AND streaming logs in `run_dir` must NOT wake prematurely.
        let p_noise = primary.clone();
        let r_noise = run_dir.clone();
        let t_noise = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            let _ = fs::write(p_noise.join(".state.lock"), "1\n");
            let _ = fs::write(p_noise.join("index.json.tmp"), "{}\n");
            let _ = fs::write(r_noise.join("events.jsonl"), "{\"event\":\"tick\"}\n");
            let _ = fs::write(r_noise.join("stderr.log"), "streaming line\n");
            let _ = fs::write(r_noise.join("supervisor.log"), "ok\n");
            let _ = fs::write(r_noise.join("accept.log"), "compiling\n");
            let _ = fs::write(r_noise.join("live-usage.json"), "{\"running\":true}\n");
        });
        let ev_noise = watcher.wait_with_wake(Some(&wake), Duration::from_millis(140));
        t_noise.join().unwrap();
        assert!(
            !ev_noise.any(),
            "lock/tmp/streaming log noise must not wake watcher: {ev_noise:?}"
        );

        // 2. Writing stall-warning.json in run_dir wakes immediately with run_changed ONLY
        //    and MUST NOT set needs_rescan() (primary_changed / runs_dir_changed).
        let r_stall = run_dir.clone();
        let t_stall = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            let _ = fs::write(r_stall.join("stall-warning.json"), "{}\n");
        });
        let t0 = Instant::now();
        let ev_stall = watcher.wait_with_wake(Some(&wake), Duration::from_secs(2));
        t_stall.join().unwrap();
        assert!(ev_stall.run_changed, "expected run_changed on stall-warning.json");
        assert!(
            !ev_stall.needs_rescan(),
            "run_dir stall-warning must not trigger cross-repo rescan: {ev_stall:?}"
        );
        assert!(t0.elapsed() < Duration::from_millis(500));

        // 3. Writing exit_code in run_dir wakes immediately with run_changed ONLY.
        let r_exit = run_dir.clone();
        let t_exit = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            let _ = fs::write(r_exit.join("exit_code"), "0\n");
        });
        let t_ex = Instant::now();
        let ev_exit = watcher.wait_with_wake(Some(&wake), Duration::from_secs(2));
        t_exit.join().unwrap();
        assert!(ev_exit.run_changed, "expected run_changed on exit_code");
        assert!(
            !ev_exit.needs_rescan(),
            "run_dir exit_code must not trigger cross-repo rescan: {ev_exit:?}"
        );
        assert!(t_ex.elapsed() < Duration::from_millis(500));

        // 4. Removing run_dir releases its watch; subsequent writes (and kernel IN_IGNORED) do not wake.
        assert!(watcher.remove_dir(&run_dir));
        let r_after = run_dir.clone();
        let t_after = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            let _ = fs::write(r_after.join("summary.json"), "{}\n");
        });
        let ev_after = watcher.wait_with_wake(Some(&wake), Duration::from_millis(120));
        t_after.join().unwrap();
        assert!(
            !ev_after.any(),
            "removed run_dir must not trigger wakeups or spurious IN_IGNORED: {ev_after:?}"
        );

        // 5. Creating a new run dir inside runs_dir sets runs_dir_changed + needs_rescan().
        let rd_new = runs_dir.clone();
        let t_new = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            let _ = fs::create_dir_all(rd_new.join("run-2"));
        });
        let ev_new = watcher.wait_with_wake(Some(&wake), Duration::from_secs(2));
        t_new.join().unwrap();
        assert!(ev_new.runs_dir_changed && ev_new.needs_rescan());

        // 6. WakeFd wakes immediately with woken == true.
        let wake2 = wake.clone();
        let t_wake = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            wake2.notify();
        });
        let t1 = Instant::now();
        let ev_wake = watcher.wait_with_wake(Some(&wake), Duration::from_secs(2));
        t_wake.join().unwrap();
        assert!(ev_wake.woken);
        assert!(t1.elapsed() < Duration::from_millis(500));

        // 7. Standalone `watch_run_dir` (used by `until_finished`) also ignores streaming logs
        //    and wakes on `exit_code`.
        let solo = StateWatcher::watch_run_dir(&run_dir).expect("watch_run_dir available");
        let r_solo_noise = run_dir.clone();
        let t_sn = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            let _ = fs::write(r_solo_noise.join("events.jsonl"), "stream\n");
            let _ = fs::write(r_solo_noise.join("live-usage.json"), "{}\n");
        });
        assert!(!solo.wait_timeout(Duration::from_millis(120)));
        t_sn.join().unwrap();
        let r_solo_exit = run_dir.clone();
        let t_se = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            let _ = fs::write(r_solo_exit.join("exit_code"), "0\n");
        });
        assert!(solo.wait_timeout(Duration::from_secs(2)));
        t_se.join().unwrap();

        let _ = fs::remove_dir_all(&root);
    }
}
