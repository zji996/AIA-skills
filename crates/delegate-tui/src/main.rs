use crossterm::cursor::{Hide, Show};
use crossterm::event::{self, DisableFocusChange, EnableFocusChange, Event, KeyEventKind};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use delegate_tui::app::{copy_to_clipboard, App, AppAction, Overlay, ViewTab};
use delegate_tui::colab::{
    load_colab_state_from_file, spawn_colab_worker, ColabCmd, ColabEvent, COLAB_ACTIVE_POLL_SECS,
    COLAB_IDLE_POLL_SECS,
};
use delegate_tui::data::{
    discover_repos, enrich_agy_procs_from_groups, home_dir, local_hms, parse_snapshot_json,
    state_dir, DelegateClient,
};
use delegate_tui::dump_html;
use delegate_tui::gpu::{
    load_gpu_state_from_file, spawn_gpu_worker, GpuCmd, GpuEvent, GPU_ACTIVE_POLL_SECS,
    GPU_IDLE_POLL_SECS,
};
use delegate_tui::model::{AgyAccountsState, AppSnapshot, LineStatsSnapshot};
use delegate_tui::ui;
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use std::collections::HashSet;
use std::env;
use std::ffi::CString;
use std::io::{self, IsTerminal, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, PartialEq, Eq)]
struct CliArgs {
    repos: Vec<PathBuf>,
    root: Option<PathBuf>,
    delegate: Option<PathBuf>,
    interval: u64,
    show_all: bool,
    here: bool,
    scope: Option<String>,
    dump_html: Option<(u16, u16)>,
    tab: Option<ViewTab>,
    snapshot: Option<PathBuf>,
    out: Option<PathBuf>,
}

fn print_help() {
    println!(
        "delegate-tui {}\n\n\
         Interactive read-only TUI dashboard for delegate runs.\n\n\
         Usage:\n\
         \x20 delegate-tui [OPTIONS]\n\n\
         Options:\n\
         \x20 --repo <PATH>           Monitor specific repository (repeatable)\n\
         \x20 --root <DIR>            Scan root directory for repos (default: $HOME)\n\
         \x20 --delegate <PATH>       Path to delegate binary\n\
         \x20 --interval <SECS>       Auto-refresh interval in seconds (default: 5)\n\
         \x20 --all                   Show stale repos (>7d inactive) and dispatched queue entries expanded\n\
         \x20 --here                  Scope initial view to the primary repository containing cwd\n\
         \x20 --scope <REPO>          Scope initial view to the named repository (useful with --dump-html)\n\
         \x20 --dump-html <COLSxROWS> Render non-interactively via TestBackend to self-contained dark HTML and exit 0\n\
         \x20 --tab <TAB>             Initial tab for --dump-html (work|overview|quota|events)\n\
         \x20 --snapshot <JSON>       Read snapshot JSON from file instead of live delegate snapshot\n\
         \x20 --out <HTML>            Write --dump-html output to file instead of stdout\n\
         \x20 --version               Print version\n\
         \x20 -h, --help              Show this help\n\n\
         Keys:\n\
         \x20 ↑↓/jk select/scroll  1-4/[/] tabs  L/. repo scope  Tab switch pane  Enter full result / confirm switch\n\
         \x20 d diff --stat  / filter  r refresh  Q refresh quota  a/c/s/p write cmd  y copy  ? help  q quit",
        env!("CARGO_PKG_VERSION")
    );
}

fn parse_args() -> Result<Option<CliArgs>, String> {
    let args: Vec<String> = env::args().skip(1).collect();
    parse_args_from(&args)
}

fn parse_args_from(args: &[String]) -> Result<Option<CliArgs>, String> {
    let mut repos = Vec::new();
    let mut root = None;
    let mut delegate = None;
    let mut interval: u64 = 5;
    let mut show_all = false;
    let mut here = false;
    let mut scope = None;
    let mut dump_html = None;
    let mut tab = None;
    let mut snapshot = None;
    let mut out = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_help();
                return Ok(None);
            }
            "--version" => {
                println!("delegate-tui {}", env!("CARGO_PKG_VERSION"));
                return Ok(None);
            }
            "--all" => {
                show_all = true;
            }
            "--here" => {
                here = true;
            }
            "--scope" => {
                i += 1;
                let val = args
                    .get(i)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or("--scope expects a repository name")?;
                scope = Some(App::repo_lane_key(val));
            }
            "--repo" => {
                i += 1;
                let val = args.get(i).ok_or("--repo expects a directory path")?;
                repos.push(PathBuf::from(val));
            }
            "--root" => {
                i += 1;
                let val = args.get(i).ok_or("--root expects a directory path")?;
                root = Some(PathBuf::from(val));
            }
            "--delegate" => {
                i += 1;
                let val = args.get(i).ok_or("--delegate expects a binary path")?;
                delegate = Some(PathBuf::from(val));
            }
            "--interval" => {
                i += 1;
                let val = args.get(i).ok_or("--interval expects seconds")?;
                let secs: u64 = val
                    .parse()
                    .map_err(|_| format!("invalid --interval: {val}"))?;
                interval = secs.max(1);
            }
            "--dump-html" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or("--dump-html expects <COLS>x<ROWS> (e.g. 120x38)")?;
                dump_html = Some(dump_html::parse_dimensions(val)?);
            }
            "--tab" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or("--tab expects one of: work|overview|quota|events")?;
                tab = Some(dump_html::parse_tab(val)?);
            }
            "--snapshot" => {
                i += 1;
                let val = args.get(i).ok_or("--snapshot expects a JSON file path")?;
                snapshot = Some(PathBuf::from(val));
            }
            "--out" => {
                i += 1;
                let val = args.get(i).ok_or("--out expects an HTML file path")?;
                out = Some(PathBuf::from(val));
            }
            other => {
                return Err(format!("unrecognized argument: {other} (try --help)"));
            }
        }
        i += 1;
    }

    Ok(Some(CliArgs {
        repos,
        root,
        delegate,
        interval,
        show_all,
        here,
        scope,
        dump_html,
        tab,
        snapshot,
        out,
    }))
}

fn apply_initial_repo_scope(app: &mut App, cli: &CliArgs) {
    if let Some(ref scope) = cli.scope {
        app.set_repo_scope(Some(scope.clone()));
    } else if cli.here {
        if let Some(key) = app.cwd_repo_key() {
            app.set_repo_scope(Some(key));
        }
    }
}

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen, Hide, EnableFocusChange)?;
        Ok(Self)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let mut stdout = io::stdout();
        let _ = execute!(stdout, DisableFocusChange, Show, LeaveAlternateScreen);
    }
}

enum WorkerCmd {
    Refresh {
        force: bool,
        has_active_runs: bool,
    },
    FetchResult {
        cache_key: String,
        repo: PathBuf,
        run_id: String,
        title: String,
        open_overlay: bool,
    },
    FetchDiffStat {
        cache_key: String,
        repo: PathBuf,
        run_id: String,
        title: String,
    },
    SwitchAgyAccount {
        id: String,
    },
    SwitchAgyHostLogin {
        id: String,
        force: bool,
    },
    AckQuotaRateShift {
        account: Option<String>,
    },
    Shutdown,
}

enum WorkerEvent {
    Snapshot {
        snapshot: Box<AppSnapshot>,
        force: bool,
    },
    SnapshotUnchanged,
    ResultLoaded {
        cache_key: String,
        run_id: String,
        title: String,
        result: Result<String, String>,
        open_overlay: bool,
    },
    DiffStatLoaded {
        cache_key: String,
        run_id: String,
        title: String,
        result: Result<String, String>,
    },
    AgyAccountSwitched {
        id: String,
        result: Result<String, String>,
    },
    AgyHostLoginSwitched {
        id: String,
        result: Result<String, String>,
    },
    QuotaRateShiftAcked {
        result: Result<String, String>,
    },
}

fn resolve_repos(
    explicit_repos: &[PathBuf],
    explicit_root: Option<&PathBuf>,
    home: Option<&PathBuf>,
    cwd: &std::path::Path,
) -> Vec<PathBuf> {
    if !explicit_repos.is_empty() {
        return explicit_repos.to_vec();
    }
    let root = explicit_root
        .or(home)
        .cloned()
        .unwrap_or_else(|| cwd.to_path_buf());
    discover_repos(&root, Some(cwd))
}

const STATE_WATCH_EXACT_NAMES: &[&str] = &[
    "events.seq",
    "index.json",
    "work.jsonl",
    "dag-queue.json",
    "agy-quota.json",
    "quota-rate-shift.json",
    "quota-rate-ack.json",
];
const STATE_WATCH_SUFFIXES: &[&str] = &[".slot"];

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct StateWatchHit {
    events_seq: bool,
    other_watched: bool,
}

impl StateWatchHit {
    fn merge(&mut self, other: Self) {
        self.events_seq |= other.events_seq;
        self.other_watched |= other.other_watched;
    }

    fn any(self) -> bool {
        self.events_seq || self.other_watched
    }
}

fn is_watched_state_file(name: &str) -> bool {
    if name.is_empty() || name.ends_with(".tmp") {
        return false;
    }
    STATE_WATCH_EXACT_NAMES.contains(&name)
        || STATE_WATCH_SUFFIXES.iter().any(|suf| name.ends_with(suf))
}

fn parse_inotify_buffer(buf: &[u8]) -> StateWatchHit {
    let mut hit = StateWatchHit::default();
    let header_size = std::mem::size_of::<libc::inotify_event>();
    let mut offset = 0usize;
    while offset + header_size <= buf.len() {
        // SAFETY: `offset + header_size <= buf.len()` and `read_unaligned` handles arbitrary alignment.
        let ev = unsafe {
            std::ptr::read_unaligned(buf.as_ptr().add(offset) as *const libc::inotify_event)
        };
        let name_len = ev.len as usize;
        let next = match offset
            .checked_add(header_size)
            .and_then(|v| v.checked_add(name_len))
        {
            Some(n) if n <= buf.len() => n,
            _ => break,
        };
        if (ev.mask & libc::IN_Q_OVERFLOW) != 0 {
            hit.other_watched = true;
        }
        if name_len > 0 {
            let raw_name = &buf[offset + header_size..next];
            let nul_pos = raw_name
                .iter()
                .position(|&b| b == 0)
                .unwrap_or(raw_name.len());
            if let Ok(name) = std::str::from_utf8(&raw_name[..nul_pos]) {
                if name == "events.seq" {
                    hit.events_seq = true;
                } else if is_watched_state_file(name) {
                    hit.other_watched = true;
                }
            }
        }
        offset = next;
    }
    hit
}

fn drain_inotify_hits(fd: libc::c_int, buf: &mut [u8]) -> StateWatchHit {
    let mut hit = StateWatchHit::default();
    loop {
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n <= 0 {
            break;
        }
        hit.merge(parse_inotify_buffer(&buf[..n as usize]));
    }
    hit
}

fn effective_refresh_interval(
    inotify_active: bool,
    has_active_runs: bool,
    focused: bool,
    refresh_every: Duration,
    idle_heartbeat: Duration,
) -> Duration {
    if inotify_active && !has_active_runs {
        if focused {
            idle_heartbeat
        } else {
            idle_heartbeat.max(Duration::from_secs(300))
        }
    } else if !focused {
        refresh_every.max(Duration::from_secs(15))
    } else {
        refresh_every
    }
}

fn compute_poll_timeout(
    effective_interval: Duration,
    elapsed_since_refresh: Duration,
    refresh_in_flight: bool,
    busy_ui: bool,
    focused: bool,
    has_active_runs: bool,
) -> Duration {
    let cap = if busy_ui {
        Duration::from_millis(40)
    } else if !focused {
        Duration::from_millis(2000)
    } else if has_active_runs {
        Duration::from_millis(250)
    } else {
        Duration::from_millis(1000)
    };
    if refresh_in_flight {
        cap
    } else {
        effective_interval
            .saturating_sub(elapsed_since_refresh)
            .min(cap)
    }
}

/// Cheap stat-only signature of `<state>` files used by the worker thread to skip spawning
/// `delegate snapshot --json` on idle heartbeats when no state files or live slots changed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StateSnapshotSig {
    events_seq_text: String,
    files: Vec<Option<(i64, i64, u64)>>,
    slots: Vec<(String, i64, i64, u64)>,
    lane_dir: Option<(i64, i64)>,
}

impl StateSnapshotSig {
    fn has_slots(&self) -> bool {
        !self.slots.is_empty()
    }
}

const SNAPSHOT_SIG_FILES: &[&str] = &[
    "events.seq",
    "index.json",
    "work.jsonl",
    "dag-queue.json",
    "agy-quota.json",
    "agy-usage.jsonl",
    "quota-rate-shift.json",
    "quota-rate-ack.json",
    "disk-health.json",
    "owner-drop-seen.json",
    "repos.json",
    "eta-model.json",
];

fn compute_state_snapshot_sig(dir: &Path) -> StateSnapshotSig {
    let events_seq_text = std::fs::read_to_string(dir.join("events.seq")).unwrap_or_default();
    let mut files = Vec::with_capacity(SNAPSHOT_SIG_FILES.len());
    for name in SNAPSHOT_SIG_FILES {
        let sig = std::fs::metadata(dir.join(name))
            .ok()
            .map(|m| (m.mtime(), m.mtime_nsec(), m.len()));
        files.push(sig);
    }
    let mut slots = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for ent in rd.flatten() {
            let name = ent.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if name_str.ends_with(".slot") {
                if let Ok(m) = ent.metadata() {
                    slots.push((name_str.to_string(), m.mtime(), m.mtime_nsec(), m.len()));
                }
            }
        }
    }
    slots.sort();
    let lane_dir = std::fs::metadata(dir.join("lane"))
        .ok()
        .map(|m| (m.mtime(), m.mtime_nsec()));
    StateSnapshotSig {
        events_seq_text,
        files,
        slots,
        lane_dir,
    }
}

struct WatcherStop {
    flag: Arc<AtomicBool>,
    event_fd: i32,
}

impl WatcherStop {
    fn new() -> Self {
        let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        Self {
            flag: Arc::new(AtomicBool::new(false)),
            event_fd: fd,
        }
    }

    fn signal(&self) {
        self.flag.store(true, Ordering::Relaxed);
        if self.event_fd >= 0 {
            let val: u64 = 1;
            unsafe {
                let _ = libc::write(
                    self.event_fd,
                    (&val as *const u64).cast(),
                    std::mem::size_of::<u64>(),
                );
            }
        }
    }
}

impl Drop for WatcherStop {
    fn drop(&mut self) {
        if self.event_fd >= 0 {
            unsafe {
                libc::close(self.event_fd);
            }
            self.event_fd = -1;
        }
    }
}

/// Spawn a Linux `inotify` thread watching `<state>` for allowlisted state files
/// (`events.seq`, `index.json`, `work.jsonl`, `dag-queue.json`, `agy-quota.json`, `*.slot`).
/// Blocks infinitely in `poll([inotify_fd, stop_eventfd], -1)` when `eventfd` is available so
/// idle watching causes zero periodic wakeups.
fn spawn_state_watcher(stop: &WatcherStop) -> (mpsc::Receiver<()>, bool) {
    let (tx, rx) = mpsc::channel::<()>();
    let dir = state_dir();
    let _ = std::fs::create_dir_all(&dir);
    let Ok(cpath) = CString::new(dir.as_os_str().as_bytes()) else {
        return (rx, false);
    };
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if fd < 0 {
        return (rx, false);
    }
    let mask = libc::IN_MOVED_TO | libc::IN_CLOSE_WRITE | libc::IN_CREATE | libc::IN_MODIFY;
    let wd = unsafe { libc::inotify_add_watch(fd, cpath.as_ptr(), mask) };
    if wd < 0 {
        unsafe {
            libc::close(fd);
        }
        return (rx, false);
    }
    let stop_flag = stop.flag.clone();
    // Duplicate stop eventfd so the watcher thread owns its fd safely until exit.
    let stop_fd = if stop.event_fd >= 0 {
        unsafe { libc::fcntl(stop.event_fd, libc::F_DUPFD_CLOEXEC, 0) }
    } else {
        -1
    };
    thread::spawn(move || {
        let mut buf = [0u8; 4096];
        let mut last_seq = std::fs::read_to_string(dir.join("events.seq")).unwrap_or_default();
        while !stop_flag.load(Ordering::Relaxed) {
            let mut pfds = [
                libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: stop_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let (nfds, timeout_ms) = if stop_fd >= 0 { (2, -1) } else { (1, 1000) };
            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), nfds, timeout_ms) };
            if rc <= 0 {
                continue;
            }
            if stop_fd >= 0 && (pfds[1].revents & libc::POLLIN) != 0 {
                break;
            }
            if (pfds[0].revents & libc::POLLIN) == 0 {
                continue;
            }
            // Drain all buffered events and ignore non-allowlisted files (locks/caches/logs/tmp).
            let mut hit = drain_inotify_hits(fd, &mut buf);
            if !hit.any() {
                continue;
            }
            // Debounce slightly to coalesce paired atomic writes.
            thread::sleep(Duration::from_millis(60));
            hit.merge(drain_inotify_hits(fd, &mut buf));
            let should_notify = if hit.other_watched {
                if hit.events_seq {
                    last_seq = std::fs::read_to_string(dir.join("events.seq")).unwrap_or_default();
                }
                true
            } else if hit.events_seq {
                let cur_seq = std::fs::read_to_string(dir.join("events.seq")).unwrap_or_default();
                if cur_seq != last_seq {
                    last_seq = cur_seq;
                    true
                } else {
                    false
                }
            } else {
                false
            };
            if should_notify && tx.send(()).is_err() {
                break;
            }
        }
        unsafe {
            libc::close(fd);
            if stop_fd >= 0 {
                libc::close(stop_fd);
            }
        }
    });
    (rx, true)
}

fn fresh_quota_cache_age_secs(state: &AgyAccountsState, max_age_secs: u64) -> Option<u64> {
    if state.accounts.is_empty() {
        return None;
    }
    let age = state.quota_age_seconds.or_else(|| {
        state
            .accounts
            .iter()
            .filter_map(|a| a.quota.as_ref().map(|q| q.age_seconds))
            .min()
    })?;
    (age < max_age_secs).then_some(age)
}

enum QuotaCmd {
    RefreshAuto,
    RefreshForce,
    RefreshLinesOnly,
    Shutdown,
}

enum QuotaEvent {
    Quota(Result<AgyAccountsState, String>),
    Lines(Result<LineStatsSnapshot, String>),
}

fn spawn_quota_worker(
    client: DelegateClient,
) -> (
    mpsc::Sender<QuotaCmd>,
    mpsc::Receiver<QuotaEvent>,
    thread::JoinHandle<()>,
) {
    let (tx_cmd, rx_cmd) = mpsc::channel::<QuotaCmd>();
    let (tx_res, rx_res) = mpsc::channel::<QuotaEvent>();
    let handle = thread::spawn(move || {
        while let Ok(cmd) = rx_cmd.recv() {
            match cmd {
                QuotaCmd::RefreshAuto => {
                    let lres = client.fetch_line_stats();
                    if tx_res.send(QuotaEvent::Lines(lres)).is_err() {
                        break;
                    }
                    let qres = client.refresh_agy_quota(false);
                    if tx_res.send(QuotaEvent::Quota(qres)).is_err() {
                        break;
                    }
                }
                QuotaCmd::RefreshForce => {
                    let lres = client.fetch_line_stats();
                    if tx_res.send(QuotaEvent::Lines(lres)).is_err() {
                        break;
                    }
                    let qres = client.refresh_agy_quota(true);
                    if tx_res.send(QuotaEvent::Quota(qres)).is_err() {
                        break;
                    }
                }
                QuotaCmd::RefreshLinesOnly => {
                    let lres = client.fetch_line_stats();
                    if tx_res.send(QuotaEvent::Lines(lres)).is_err() {
                        break;
                    }
                }
                QuotaCmd::Shutdown => break,
            }
        }
    });
    (tx_cmd, rx_res, handle)
}

fn spawn_worker(
    client: DelegateClient,
    explicit_repos: Vec<PathBuf>,
    explicit_root: Option<PathBuf>,
    home: Option<PathBuf>,
    cwd: PathBuf,
) -> (
    mpsc::Sender<WorkerCmd>,
    mpsc::Receiver<WorkerEvent>,
    thread::JoinHandle<()>,
) {
    let (tx_cmd, rx_cmd) = mpsc::channel::<WorkerCmd>();
    let (tx_ev, rx_ev) = mpsc::channel::<WorkerEvent>();

    let handle = thread::spawn(move || {
        let sdir = state_dir();
        let mut last_sig: Option<StateSnapshotSig> = None;
        let mut last_full_refresh: Option<Instant> = None;
        while let Ok(cmd) = rx_cmd.recv() {
            match cmd {
                WorkerCmd::Refresh {
                    force,
                    has_active_runs,
                } => {
                    let auto_discover = explicit_repos.is_empty() && explicit_root.is_none();
                    let cur_sig = if auto_discover {
                        Some(compute_state_snapshot_sig(&sdir))
                    } else {
                        None
                    };
                    if !force
                        && !has_active_runs
                        && auto_discover
                        && cur_sig
                            .as_ref()
                            .is_some_and(|cs| !cs.has_slots() && last_sig.as_ref() == Some(cs))
                        && last_full_refresh
                            .is_some_and(|t| t.elapsed() < Duration::from_secs(300))
                    {
                        if tx_ev.send(WorkerEvent::SnapshotUnchanged).is_err() {
                            break;
                        }
                        continue;
                    }
                    let snapshot = if auto_discover {
                        // Let `delegate snapshot --json` discover every repo registered in
                        // `state/repos.json`, live `state/*.slot`, and cwd without pruning or
                        // walking `$HOME` (which would miss repos outside `$HOME` or behind symlinks).
                        if let Some(snap) =
                            client.fetch_snapshot_fast(&[], home.as_deref(), Some(&cwd))
                        {
                            last_sig = cur_sig;
                            last_full_refresh = Some(Instant::now());
                            snap
                        } else {
                            let repos = resolve_repos(
                                &explicit_repos,
                                explicit_root.as_ref(),
                                home.as_ref(),
                                &cwd,
                            );
                            client.collect_snapshot(&repos, home.as_deref(), Some(&cwd))
                        }
                    } else {
                        let repos = resolve_repos(
                            &explicit_repos,
                            explicit_root.as_ref(),
                            home.as_ref(),
                            &cwd,
                        );
                        client.collect_snapshot(&repos, home.as_deref(), Some(&cwd))
                    };
                    if tx_ev
                        .send(WorkerEvent::Snapshot {
                            snapshot: Box::new(snapshot),
                            force,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
                WorkerCmd::FetchResult {
                    cache_key,
                    repo,
                    run_id,
                    title,
                    open_overlay,
                } => {
                    let result = client.fetch_result(&repo, &run_id);
                    if tx_ev
                        .send(WorkerEvent::ResultLoaded {
                            cache_key,
                            run_id,
                            title,
                            result,
                            open_overlay,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
                WorkerCmd::FetchDiffStat {
                    cache_key,
                    repo,
                    run_id,
                    title,
                } => {
                    let result = client.fetch_diff_stat(&repo, &run_id);
                    if tx_ev
                        .send(WorkerEvent::DiffStatLoaded {
                            cache_key,
                            run_id,
                            title,
                            result,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
                WorkerCmd::SwitchAgyAccount { id } => {
                    let result = client.switch_agy_account(&id);
                    if tx_ev
                        .send(WorkerEvent::AgyAccountSwitched { id, result })
                        .is_err()
                    {
                        break;
                    }
                }
                WorkerCmd::SwitchAgyHostLogin { id, force } => {
                    let result = client.switch_agy_host_login(&id, force);
                    if tx_ev
                        .send(WorkerEvent::AgyHostLoginSwitched { id, result })
                        .is_err()
                    {
                        break;
                    }
                }
                WorkerCmd::AckQuotaRateShift { account } => {
                    let result = client.ack_quota_rate_shift(account.as_deref());
                    if tx_ev
                        .send(WorkerEvent::QuotaRateShiftAcked { result })
                        .is_err()
                    {
                        break;
                    }
                }
                WorkerCmd::Shutdown => break,
            }
        }
    });

    (tx_cmd, rx_ev, handle)
}

fn request_selected_result(
    app: &App,
    tx: &mpsc::Sender<WorkerCmd>,
    inflight_results: &mut HashSet<String>,
    open_overlay: bool,
) {
    let Some(run) = app.selected_run() else {
        return;
    };
    let key = run.cache_key();
    if app.result_cache.contains_key(&key) {
        return;
    }
    if !run.has_result && !open_overlay {
        return;
    }
    if !open_overlay && !inflight_results.insert(key.clone()) {
        return;
    }
    inflight_results.insert(key.clone());
    let _ = tx.send(WorkerCmd::FetchResult {
        cache_key: key,
        repo: run.repo_path.clone(),
        run_id: run.run.clone(),
        title: run.display_name.clone(),
        open_overlay,
    });
}

fn request_diff_stat(
    app: &mut App,
    tx: &mpsc::Sender<WorkerCmd>,
    inflight_diffs: &mut HashSet<String>,
) {
    let Some(run) = app.selected_run().cloned() else {
        return;
    };
    let key = run.cache_key();
    if let Some(res) = app.diff_cache.get(&key).cloned() {
        open_diff_overlay_from_result(app, &run.run, &run.display_name, res);
        return;
    }
    app.overlay = Overlay::DiffStat {
        run_id: run.run.clone(),
        title: run.display_name.clone(),
        content: "加载中…".to_string(),
        scroll: 0,
    };
    app.dirty = true;
    if inflight_diffs.insert(key.clone()) {
        let _ = tx.send(WorkerCmd::FetchDiffStat {
            cache_key: key,
            repo: run.repo_path,
            run_id: run.run,
            title: run.display_name,
        });
    }
}

fn open_result_overlay_from_result(
    app: &mut App,
    run_id: &str,
    title: &str,
    res: Result<String, String>,
) {
    let content = match res {
        Ok(text) if !text.trim().is_empty() => text,
        Ok(_) => "结论为空".to_string(),
        Err(err) => format!("无法读取结论：\n{err}"),
    };
    app.overlay = Overlay::FullResult {
        run_id: run_id.to_string(),
        title: title.to_string(),
        content,
        scroll: 0,
    };
    app.dirty = true;
}

fn open_diff_overlay_from_result(
    app: &mut App,
    run_id: &str,
    title: &str,
    res: Result<String, String>,
) {
    let content = match res {
        Ok(text) if !text.trim().is_empty() => text,
        Ok(_) => "无 diff 改动".to_string(),
        Err(err) => format!("无法获取 diff --stat：\n{err}"),
    };
    app.overlay = Overlay::DiffStat {
        run_id: run_id.to_string(),
        title: title.to_string(),
        content,
        scroll: 0,
    };
    app.dirty = true;
}

/// Draw with DEC Synchronized Update (mode 2026) + ratatui cell-level diffing to avoid flicker.
fn draw_synced(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
) -> io::Result<()> {
    let _ = terminal.backend_mut().write_all(b"\x1b[?2026h");
    let res = terminal.draw(|frame| ui::render(frame, app)).map(|_| ());
    let _ = terminal.backend_mut().write_all(b"\x1b[?2026l");
    let _ = terminal.backend_mut().flush();
    res
}

fn open_in_pager(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    content: &str,
) -> io::Result<()> {
    let _ = disable_raw_mode();
    let _ = execute!(
        terminal.backend_mut(),
        DisableFocusChange,
        Show,
        LeaveAlternateScreen
    );

    let pager = env::var("PAGER")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "less -R".to_string());
    let mut parts = pager.split_whitespace();
    if let Some(prog) = parts.next() {
        let args: Vec<&str> = parts.collect();
        if let Ok(mut child) = Command::new(prog)
            .args(&args)
            .stdin(Stdio::piped())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(content.as_bytes());
            }
            let _ = child.wait();
        }
    }

    enable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        EnterAlternateScreen,
        Hide,
        EnableFocusChange
    )?;
    terminal.clear()?;
    Ok(())
}

fn run_dump_html(cli: &CliArgs, cols: u16, rows: u16) -> Result<(), String> {
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let home = home_dir();
    let client = DelegateClient::discover(cli.delegate.clone()).with_show_all(cli.show_all);
    let delegate_bin = client.bin.clone();

    let (mut snapshot, colab, gpu) = if let Some(snap_path) = &cli.snapshot {
        let raw = std::fs::read_to_string(snap_path)
            .map_err(|e| format!("failed to read snapshot `{}`: {e}", snap_path.display()))?;
        let snap = parse_snapshot_json(&raw, home.as_deref(), Some(&cwd))
            .map_err(|e| format!("failed to parse snapshot `{}`: {e}", snap_path.display()))?;
        let colab = if env::var_os("DELEGATE_COLAB_STATUS_FILE").is_some_and(|v| !v.is_empty()) {
            load_colab_state_from_file(home.as_deref())
        } else {
            None
        };
        let gpu = if env::var_os("DELEGATE_GPU_STATUS_FILE").is_some_and(|v| !v.is_empty()) {
            load_gpu_state_from_file(home.as_deref())
        } else {
            None
        };
        (snap, colab, gpu)
    } else {
        let auto_discover = cli.repos.is_empty() && cli.root.is_none();
        let snap = if auto_discover {
            client
                .fetch_snapshot_fast(&[], home.as_deref(), Some(&cwd))
                .unwrap_or_else(|| {
                    let repos = resolve_repos(&cli.repos, cli.root.as_ref(), home.as_ref(), &cwd);
                    client.collect_snapshot(&repos, home.as_deref(), Some(&cwd))
                })
        } else {
            let repos = resolve_repos(&cli.repos, cli.root.as_ref(), home.as_ref(), &cwd);
            client.collect_snapshot(&repos, home.as_deref(), Some(&cwd))
        };
        let colab = load_colab_state_from_file(home.as_deref());
        let gpu = load_gpu_state_from_file(home.as_deref());
        (snap, colab, gpu)
    };

    if cli.snapshot.is_none()
        && cli.tab == Some(ViewTab::Overview)
        && snapshot.line_stats.is_none()
    {
        if let Ok(stats) = client.fetch_line_stats() {
            snapshot.line_stats = Some(stats);
        }
    }

    let mut app = App::new(snapshot, delegate_bin, cwd, cli.interval);
    app.show_all = cli.show_all;
    app.colab = colab;
    app.gpu = gpu;
    if let Some(tab) = cli.tab {
        app.tab = tab;
    }
    apply_initial_repo_scope(&mut app, cli);

    let html = dump_html::render_app_to_html(&mut app, cols, rows)?;
    if let Some(out_path) = &cli.out {
        if let Some(parent) = out_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "failed to create parent dir `{}`: {e}",
                    parent.display()
                )
            })?;
        }
        std::fs::write(out_path, html.as_bytes())
            .map_err(|e| format!("failed to write HTML `{}`: {e}", out_path.display()))?;
    } else {
        let mut stdout = io::stdout().lock();
        stdout
            .write_all(html.as_bytes())
            .map_err(|e| format!("failed to write HTML to stdout: {e}"))?;
    }
    Ok(())
}

fn main() {
    let cli = match parse_args() {
        Ok(Some(c)) => c,
        Ok(None) => return,
        Err(e) => {
            eprintln!("delegate-tui: {e}");
            std::process::exit(2);
        }
    };

    if let Some((cols, rows)) = cli.dump_html {
        if let Err(e) = run_dump_html(&cli, cols, rows) {
            eprintln!("delegate-tui: {e}");
            std::process::exit(1);
        }
        return;
    }

    if !io::stdout().is_terminal() {
        eprintln!("delegate-tui: stdout is not a TTY; run interactively in a terminal.");
        std::process::exit(1);
    }

    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let mut stdout = io::stdout();
        let _ = execute!(stdout, DisableFocusChange, Show, LeaveAlternateScreen);
        prev_hook(info);
    }));

    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let home = home_dir();
    let client = DelegateClient::discover(cli.delegate.clone()).with_show_all(cli.show_all);
    let quota_client = client.clone();
    let delegate_bin = client.bin.clone();

    let (tx_worker, rx_worker, worker_handle) = spawn_worker(
        client,
        cli.repos.clone(),
        cli.root.clone(),
        home.clone(),
        cwd.clone(),
    );
    let (tx_quota, rx_quota, quota_handle) = spawn_quota_worker(quota_client);
    let (tx_colab, rx_colab, colab_handle) = spawn_colab_worker(home.clone());
    let (tx_gpu, rx_gpu, gpu_handle) = spawn_gpu_worker(home);

    let initial = AppSnapshot {
        refreshed_at: local_hms(),
        ..AppSnapshot::default()
    };
    let mut app = App::new(initial, delegate_bin, cwd, cli.interval);
    app.show_all = cli.show_all;
    if let Some(tab) = cli.tab {
        app.tab = tab;
    }
    apply_initial_repo_scope(&mut app, &cli);
    app.loading = true;

    let mut refresh_in_flight = true;
    let _ = tx_worker.send(WorkerCmd::Refresh {
        force: true,
        has_active_runs: false,
    });

    let _guard = match TerminalGuard::enter() {
        Ok(g) => g,
        Err(e) => {
            eprintln!("delegate-tui: 无法初始化终端: {e}");
            std::process::exit(1);
        }
    };
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = match Terminal::new(backend) {
        Ok(t) => t,
        Err(e) => {
            drop(_guard);
            eprintln!("delegate-tui: 终端初始化失败: {e}");
            std::process::exit(1);
        }
    };

    let refresh_every = Duration::from_secs(cli.interval);
    let idle_heartbeat = Duration::from_secs(cli.interval.max(60));
    let default_quota_refresh_secs: u64 = 900;
    let lines_overview_cooldown = Duration::from_secs(30);
    let stop_watcher = WatcherStop::new();
    let (rx_notify, inotify_active) = spawn_state_watcher(&stop_watcher);
    let mut last_refresh = Instant::now();
    let mut last_quota_refresh: Option<Instant> = None;
    let mut last_lines_refresh: Option<Instant> = None;
    let mut quota_in_flight = false;
    let mut lines_in_flight = false;
    let mut last_colab_refresh = Instant::now();
    let mut colab_in_flight = true;
    let mut colab_unauthorized_silent = false;
    let _ = tx_colab.send(ColabCmd::Refresh { manual: false });
    let mut last_gpu_refresh = Instant::now();
    let mut gpu_in_flight = true;
    let _ = tx_gpu.send(GpuCmd::Refresh {
        manual: false,
        snapshot_hosts: Vec::new(),
    });
    let mut was_on_overview = false;
    let mut terminal_focused = true;
    let mut print_on_exit: Option<String> = None;
    let mut inflight_results: HashSet<String> = HashSet::new();
    let mut inflight_diffs: HashSet<String> = HashSet::new();

    loop {
        // Trigger real quota refresh (`agy -p /usage`) via singleflight `--quota-if-stale`
        // (aligned to `max(15m, autoSwitch.refreshMinutes)`) and line stats (`delegate lines --json`)
        // when on Overview or Accounts tab. Only manual `Q` forces an immediate query.
        let quota_refresh_every = Duration::from_secs(
            app.snapshot
                .agy_accounts
                .auto_switch
                .refresh_minutes
                .saturating_mul(60)
                .max(default_quota_refresh_secs),
        );
        let on_overview = app.tab == ViewTab::Overview;
        let entered_overview = on_overview && !was_on_overview;
        was_on_overview = on_overview;
        let on_quota_tab = matches!(app.tab, ViewTab::Overview | ViewTab::Quota);
        let mut triggered_all = false;
        if on_quota_tab && !quota_in_flight {
            let due = match last_quota_refresh {
                None => {
                    let cached_fresh_age = fresh_quota_cache_age_secs(
                        &app.snapshot.agy_accounts,
                        quota_refresh_every.as_secs(),
                    );
                    if let Some(age) = cached_fresh_age {
                        last_quota_refresh =
                            Some(Instant::now().checked_sub(Duration::from_secs(age)).unwrap_or_else(Instant::now));
                        false
                    } else {
                        true
                    }
                }
                Some(t) => t.elapsed() >= quota_refresh_every,
            };
            if due {
                quota_in_flight = true;
                app.quota_refreshing = true;
                app.quota_last_error = None;
                lines_in_flight = true;
                app.lines_refreshing = true;
                app.dirty = true;
                last_quota_refresh = Some(Instant::now());
                last_lines_refresh = Some(Instant::now());
                triggered_all = true;
                let _ = tx_quota.send(QuotaCmd::RefreshAuto);
            }
        }
        let lines_overview_due = app.snapshot.line_stats.is_none()
            || last_lines_refresh.is_none_or(|t| t.elapsed() >= lines_overview_cooldown);
        if entered_overview && !triggered_all && !lines_in_flight && lines_overview_due {
            lines_in_flight = true;
            app.lines_refreshing = true;
            app.dirty = true;
            last_lines_refresh = Some(Instant::now());
            let _ = tx_quota.send(QuotaCmd::RefreshLinesOnly);
        }

        // Drain completed quota / line-stats refresh results without blocking UI.
        while let Ok(qev) = rx_quota.try_recv() {
            match qev {
                QuotaEvent::Quota(qres) => {
                    quota_in_flight = false;
                    app.quota_refreshing = false;
                    last_quota_refresh = Some(Instant::now());
                    match qres {
                        Ok(mut agy_state) => {
                            app.quota_last_error = None;
                            enrich_agy_procs_from_groups(&app.snapshot.repos, &mut agy_state);
                            app.snapshot.agy_accounts = agy_state;
                            app.last_fingerprint = app.snapshot.data_fingerprint();
                            app.rebuild_rows(None);
                            app.dirty = true;
                        }
                        Err(err) => {
                            app.quota_last_error = Some(err.clone());
                            app.set_toast(format!("额度刷新失败：{err}"));
                            app.dirty = true;
                        }
                    }
                }
                QuotaEvent::Lines(lres) => {
                    lines_in_flight = false;
                    app.lines_refreshing = false;
                    last_lines_refresh = Some(Instant::now());
                    match lres {
                        Ok(stats) => {
                            app.line_stats_error = None;
                            app.snapshot.line_stats = Some(stats);
                            app.last_fingerprint = app.snapshot.data_fingerprint();
                            app.dirty = true;
                        }
                        Err(err) => {
                            app.line_stats_error = Some(err);
                            app.dirty = true;
                        }
                    }
                }
            }
        }

        // Sparse background Colab polling (30s active / 300s idle; never blocks render).
        let colab_interval = if app
            .colab
            .as_ref()
            .is_some_and(|c| c.active_assignments > 0)
        {
            Duration::from_secs(COLAB_ACTIVE_POLL_SECS)
        } else {
            Duration::from_secs(COLAB_IDLE_POLL_SECS)
        };
        if !colab_in_flight
            && !app.colab_stopping
            && !colab_unauthorized_silent
            && last_colab_refresh.elapsed() >= colab_interval
        {
            colab_in_flight = true;
            app.colab_refreshing = true;
            last_colab_refresh = Instant::now();
            let _ = tx_colab.send(ColabCmd::Refresh { manual: false });
        }

        // Drain completed Colab worker events without blocking UI.
        while let Ok(cev) = rx_colab.try_recv() {
            match cev {
                ColabEvent::Refreshed {
                    state,
                    manual,
                    unauthorized_silent,
                    error,
                } => {
                    colab_in_flight = false;
                    app.colab_refreshing = false;
                    last_colab_refresh = Instant::now();
                    colab_unauthorized_silent = unauthorized_silent;
                    if app.colab != state {
                        app.colab = state;
                        app.dirty = true;
                    } else if manual {
                        app.dirty = true;
                    }
                    if manual && !unauthorized_silent {
                        if let Some(err) = error {
                            if app.colab.is_some() {
                                app.set_toast(format!("Colab 刷新失败（沿用缓存）：{err}"));
                            }
                        } else if app.colab.is_some() {
                            app.set_toast("Colab 状态已刷新");
                        }
                    }
                }
                ColabEvent::Stopped {
                    session_name,
                    result,
                    state,
                } => {
                    colab_in_flight = false;
                    app.colab_refreshing = false;
                    app.colab_stopping = false;
                    last_colab_refresh = Instant::now();
                    app.colab = state;
                    let label = session_name.as_deref().unwrap_or("默认会话");
                    match result {
                        Ok(msg) => app.set_toast(format!("Colab 停机完成 ({label})：{msg}")),
                        Err(err) => app.set_toast(format!("Colab 停机失败 ({label})：{err}")),
                    }
                    app.dirty = true;
                }
            }
        }

        // Sparse background GPU polling (30s with active remoteExec / 300s idle; never blocks render).
        let gpu_interval = if app.has_active_remote_exec() {
            Duration::from_secs(GPU_ACTIVE_POLL_SECS)
        } else {
            Duration::from_secs(GPU_IDLE_POLL_SECS)
        };
        if !gpu_in_flight && last_gpu_refresh.elapsed() >= gpu_interval {
            gpu_in_flight = true;
            app.gpu_refreshing = true;
            last_gpu_refresh = Instant::now();
            let _ = tx_gpu.send(GpuCmd::Refresh {
                manual: false,
                snapshot_hosts: app.snapshot_remote_hosts(),
            });
        }

        // Drain completed GPU worker events without blocking UI.
        while let Ok(gev) = rx_gpu.try_recv() {
            match gev {
                GpuEvent::Refreshed {
                    state,
                    manual,
                    error,
                } => {
                    gpu_in_flight = false;
                    app.gpu_refreshing = false;
                    last_gpu_refresh = Instant::now();
                    if app.gpu != state {
                        app.gpu = state;
                        app.dirty = true;
                    } else if manual {
                        app.dirty = true;
                    }
                    if manual && app.colab.is_none() {
                        if let Some(err) = error {
                            if app.gpu.is_some() {
                                app.set_toast(format!("GPU 刷新失败（沿用缓存）：{err}"));
                            }
                        } else if app.gpu.is_some() {
                            app.set_toast("GPU 状态已刷新");
                        }
                    }
                }
            }
        }

        let current_has_active_runs = app
            .snapshot
            .repos
            .iter()
            .flat_map(|g| &g.runs)
            .any(|r| matches!(r.state.as_str(), "running" | "starting" | "waiting" | "scouting"));

        // React immediately to state directory `inotify` events (`events.seq`, `index.json`, `work.jsonl`).
        let mut notified = false;
        while rx_notify.try_recv().is_ok() {
            notified = true;
        }
        if notified && !refresh_in_flight {
            refresh_in_flight = true;
            // `spawn_state_watcher` already filtered by allowlist, debounced, and checked
            // `events.seq` content; force refresh so coarse mtime ticks never swallow real updates.
            let _ = tx_worker.send(WorkerCmd::Refresh {
                force: true,
                has_active_runs: current_has_active_runs,
            });
            last_refresh = Instant::now();
        }

        // Drain completed background worker responses without blocking UI.
        while let Ok(ev) = rx_worker.try_recv() {
            match ev {
                WorkerEvent::Snapshot { snapshot, force } => {
                    refresh_in_flight = false;
                    last_refresh = Instant::now();
                    if app.apply_snapshot(*snapshot, force) {
                        request_selected_result(&app, &tx_worker, &mut inflight_results, false);
                    }
                }
                WorkerEvent::SnapshotUnchanged => {
                    refresh_in_flight = false;
                    last_refresh = Instant::now();
                }
                WorkerEvent::ResultLoaded {
                    cache_key,
                    run_id,
                    title,
                    result,
                    open_overlay,
                } => {
                    inflight_results.remove(&cache_key);
                    app.result_cache.insert(cache_key.clone(), result.clone());
                    let is_current = app
                        .selected_run()
                        .is_some_and(|r| r.cache_key() == cache_key);
                    if open_overlay && matches!(app.overlay, Overlay::FullResult { run_id: ref rid, .. } if rid == &run_id) {
                        open_result_overlay_from_result(&mut app, &run_id, &title, result);
                    } else if is_current {
                        app.dirty = true;
                    }
                }
                WorkerEvent::DiffStatLoaded {
                    cache_key,
                    run_id,
                    title,
                    result,
                } => {
                    inflight_diffs.remove(&cache_key);
                    app.diff_cache.insert(cache_key, result.clone());
                    if matches!(app.overlay, Overlay::DiffStat { run_id: ref rid, .. } if rid == &run_id) {
                        open_diff_overlay_from_result(&mut app, &run_id, &title, result);
                    }
                }
                WorkerEvent::AgyAccountSwitched { id, result } => {
                    app.switching_account = None;
                    match result {
                        Ok(msg) => {
                            app.account_switch_error = None;
                            app.set_toast(msg);
                        }
                        Err(err) => {
                            let first_line = err.lines().next().unwrap_or("切换失败").to_string();
                            app.account_switch_error = Some(err);
                            app.set_toast(format!("切换 {id} 失败：{first_line}"));
                        }
                    }
                    if !refresh_in_flight {
                        refresh_in_flight = true;
                        let _ = tx_worker.send(WorkerCmd::Refresh {
                            force: true,
                            has_active_runs: current_has_active_runs,
                        });
                        last_refresh = Instant::now();
                    }
                }
                WorkerEvent::AgyHostLoginSwitched { id, result } => {
                    app.switching_account = None;
                    match result {
                        Ok(msg) => {
                            app.account_switch_error = None;
                            app.set_toast(msg);
                        }
                        Err(err) => {
                            let first_line = err.lines().next().unwrap_or("切换失败").to_string();
                            app.account_switch_error = Some(err);
                            app.set_toast(format!("切换主控登录 {id} 失败：{first_line}"));
                        }
                    }
                    if !refresh_in_flight {
                        refresh_in_flight = true;
                        let _ = tx_worker.send(WorkerCmd::Refresh {
                            force: true,
                            has_active_runs: current_has_active_runs,
                        });
                        last_refresh = Instant::now();
                    }
                }
                WorkerEvent::QuotaRateShiftAcked { result } => {
                    match result {
                        Ok(msg) => app.set_toast(msg),
                        Err(err) => {
                            let first_line = err.lines().next().unwrap_or("确认失败");
                            app.set_toast(format!("确认费率变化失败：{first_line}"));
                        }
                    }
                    if !refresh_in_flight {
                        refresh_in_flight = true;
                        let _ = tx_worker.send(WorkerCmd::Refresh {
                            force: true,
                            has_active_runs: current_has_active_runs,
                        });
                        last_refresh = Instant::now();
                    }
                }
            }
        }

        if app.expire_toast() {
            app.dirty = true;
        }

        if app.dirty {
            if let Err(e) = draw_synced(&mut terminal, &mut app) {
                drop(_guard);
                eprintln!("delegate-tui: 绘制失败: {e}");
                std::process::exit(1);
            }
            app.dirty = false;
        }

        let has_active_runs = app
            .snapshot
            .repos
            .iter()
            .flat_map(|g| &g.runs)
            .any(|r| matches!(r.state.as_str(), "running" | "starting" | "waiting" | "scouting"));
        let effective_interval = effective_refresh_interval(
            inotify_active,
            has_active_runs,
            terminal_focused,
            refresh_every,
            idle_heartbeat,
        );
        let busy_ui = refresh_in_flight
            || quota_in_flight
            || lines_in_flight
            || colab_in_flight
            || app.colab_stopping
            || !inflight_results.is_empty()
            || !inflight_diffs.is_empty()
            || app.toast.is_some();
        let poll_timeout = compute_poll_timeout(
            effective_interval,
            last_refresh.elapsed(),
            refresh_in_flight,
            busy_ui,
            terminal_focused,
            has_active_runs,
        );

        if event::poll(poll_timeout).unwrap_or(false) {
            if let Ok(ev) = event::read() {
                match ev {
                    Event::Resize(_, _) => {
                        app.dirty = true;
                    }
                    Event::FocusLost => {
                        terminal_focused = false;
                    }
                    Event::FocusGained => {
                        terminal_focused = true;
                        if !refresh_in_flight && last_refresh.elapsed() >= refresh_every {
                            refresh_in_flight = true;
                            let _ = tx_worker.send(WorkerCmd::Refresh {
                                force: false,
                                has_active_runs,
                            });
                            last_refresh = Instant::now();
                        }
                    }
                    Event::Key(key) if key.kind == KeyEventKind::Press => {
                        match app.handle_key(key) {
                            AppAction::None => {}
                            AppAction::Redraw => {
                                app.dirty = true;
                            }
                            AppAction::Refresh => {
                                app.result_cache.clear();
                                app.diff_cache.clear();
                                inflight_results.clear();
                                inflight_diffs.clear();
                                if !refresh_in_flight {
                                    refresh_in_flight = true;
                                    let _ = tx_worker.send(WorkerCmd::Refresh {
                                        force: true,
                                        has_active_runs,
                                    });
                                }
                                if !colab_in_flight
                                    && !app.colab_stopping
                                    && app.colab.is_some()
                                {
                                    colab_in_flight = true;
                                    app.colab_refreshing = true;
                                    last_colab_refresh = Instant::now();
                                    let _ = tx_colab.send(ColabCmd::Refresh { manual: false });
                                }
                                if !gpu_in_flight {
                                    gpu_in_flight = true;
                                    app.gpu_refreshing = true;
                                    last_gpu_refresh = Instant::now();
                                    let _ = tx_gpu.send(GpuCmd::Refresh {
                                        manual: false,
                                        snapshot_hosts: app.snapshot_remote_hosts(),
                                    });
                                }
                                app.set_toast("刷新中…");
                                last_refresh = Instant::now();
                            }
                            AppAction::LoadSelectedResult => {
                                request_selected_result(
                                    &app,
                                    &tx_worker,
                                    &mut inflight_results,
                                    false,
                                );
                                app.dirty = true;
                            }
                            AppAction::OpenFullResult => {
                                if let Some(run) = app.selected_run().cloned() {
                                    let key = run.cache_key();
                                    if let Some(res) = app.result_cache.get(&key).cloned() {
                                        open_result_overlay_from_result(
                                            &mut app,
                                            &run.run,
                                            &run.display_name,
                                            res,
                                        );
                                    } else {
                                        app.overlay = Overlay::FullResult {
                                            run_id: run.run.clone(),
                                            title: run.display_name.clone(),
                                            content: "加载中…".to_string(),
                                            scroll: 0,
                                        };
                                        app.dirty = true;
                                        request_selected_result(
                                            &app,
                                            &tx_worker,
                                            &mut inflight_results,
                                            true,
                                        );
                                    }
                                }
                            }
                            AppAction::OpenDiffStat => {
                                request_diff_stat(&mut app, &tx_worker, &mut inflight_diffs);
                            }
                            AppAction::CopyClipboard(cmd) => {
                                let msg = copy_to_clipboard(&cmd);
                                app.set_toast(msg);
                            }
                            AppAction::OpenPager(content) => {
                                let _ = open_in_pager(&mut terminal, &content);
                                app.dirty = true;
                            }
                            AppAction::SwitchAgyAccount(id) => {
                                app.set_toast(format!("正在切换委派账号至 {id}…"));
                                let _ = tx_worker.send(WorkerCmd::SwitchAgyAccount { id });
                            }
                            AppAction::SwitchAgyHostLogin { id, force } => {
                                if force {
                                    app.set_toast(format!("正在强制切换主控登录至 {id}…"));
                                } else if app.snapshot.agy_accounts.is_host_login(&id)
                                    && app
                                        .snapshot
                                        .agy_accounts
                                        .pending_host_login_slot()
                                        .is_some()
                                {
                                    app.set_toast("正在取消待切换主控预约…");
                                } else if app.snapshot.agy_accounts.bare_running_agy_count() > 0 {
                                    app.set_toast(format!("正在预约主控切换至 {id}…"));
                                } else {
                                    app.set_toast(format!("正在切换主控登录至 {id}…"));
                                }
                                let _ = tx_worker.send(WorkerCmd::SwitchAgyHostLogin { id, force });
                            }
                            AppAction::AckQuotaRateShift(account) => {
                                match account.as_deref() {
                                    Some(acct) => app.set_toast(format!("正在确认 {acct} 的费率变化…")),
                                    None => app.set_toast("正在确认全部费率变化…"),
                                }
                                let _ = tx_worker.send(WorkerCmd::AckQuotaRateShift { account });
                            }
                            AppAction::RefreshQuota => {
                                if !quota_in_flight {
                                    quota_in_flight = true;
                                    app.quota_refreshing = true;
                                    app.quota_last_error = None;
                                    lines_in_flight = true;
                                    app.lines_refreshing = true;
                                    last_quota_refresh = Some(Instant::now());
                                    last_lines_refresh = Some(Instant::now());
                                    let _ = tx_quota.send(QuotaCmd::RefreshForce);
                                    // Refreshes account quota via `agy -p /usage` and line stats via `delegate lines --json`.
                                    app.set_toast("正在刷新额度与代码量…");
                                } else {
                                    app.set_toast("额度已在刷新中…");
                                }
                                if !colab_in_flight
                                    && !app.colab_stopping
                                    && app.colab.is_some()
                                {
                                    colab_in_flight = true;
                                    app.colab_refreshing = true;
                                    last_colab_refresh = Instant::now();
                                    let _ = tx_colab.send(ColabCmd::Refresh { manual: false });
                                }
                                if !gpu_in_flight {
                                    gpu_in_flight = true;
                                    app.gpu_refreshing = true;
                                    last_gpu_refresh = Instant::now();
                                    let _ = tx_gpu.send(GpuCmd::Refresh {
                                        manual: false,
                                        snapshot_hosts: app.snapshot_remote_hosts(),
                                    });
                                }
                            }
                            AppAction::RefreshColab => {
                                if !gpu_in_flight {
                                    gpu_in_flight = true;
                                    app.gpu_refreshing = true;
                                    last_gpu_refresh = Instant::now();
                                    let _ = tx_gpu.send(GpuCmd::Refresh {
                                        manual: true,
                                        snapshot_hosts: app.snapshot_remote_hosts(),
                                    });
                                }
                                if app.colab_stopping {
                                    app.set_toast("Colab 停机正在执行中…");
                                } else if colab_in_flight {
                                    if app.colab.is_some() {
                                        app.set_toast("Colab 已在刷新中…");
                                    }
                                } else {
                                    colab_in_flight = true;
                                    colab_unauthorized_silent = false;
                                    app.colab_refreshing = true;
                                    last_colab_refresh = Instant::now();
                                    let _ = tx_colab.send(ColabCmd::Refresh { manual: true });
                                    if app.colab.is_some() {
                                        app.set_toast("正在刷新 Colab 状态…");
                                    }
                                }
                            }
                            AppAction::StopColab(session_name) => {
                                let label = session_name.as_deref().unwrap_or("默认会话");
                                app.set_toast(format!("正在停止 Colab ({label})…"));
                                colab_in_flight = true;
                                let _ = tx_colab.send(ColabCmd::Stop { session_name });
                            }
                            AppAction::Quit => break,
                            AppAction::QuitAndPrint(cmd) => {
                                print_on_exit = Some(cmd);
                                break;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        if !refresh_in_flight && last_refresh.elapsed() >= effective_interval {
            refresh_in_flight = true;
            let _ = tx_worker.send(WorkerCmd::Refresh {
                force: false,
                has_active_runs,
            });
            last_refresh = Instant::now();
        }
    }

    stop_watcher.signal();
    let _ = tx_worker.send(WorkerCmd::Shutdown);
    let _ = tx_quota.send(QuotaCmd::Shutdown);
    let _ = tx_colab.send(ColabCmd::Shutdown);
    let _ = tx_gpu.send(GpuCmd::Shutdown);
    drop(_guard);
    // Avoid blocking exit if a slow subprocess is mid-flight; detach cleanly if needed.
    drop(worker_handle);
    drop(quota_handle);
    drop(colab_handle);
    drop(gpu_handle);
    if let Some(cmd) = print_on_exit {
        println!("{cmd}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_inotify_event(buf: &mut Vec<u8>, mask: u32, name: &str) {
        let name_bytes = name.as_bytes();
        let padded_len = if name_bytes.is_empty() {
            0
        } else {
            ((name_bytes.len() + 1) + 3) & !3
        };
        let ev = libc::inotify_event {
            wd: 1,
            mask,
            cookie: 0,
            len: padded_len as u32,
        };
        let header = unsafe {
            std::slice::from_raw_parts(
                (&ev as *const libc::inotify_event).cast::<u8>(),
                std::mem::size_of::<libc::inotify_event>(),
            )
        };
        buf.extend_from_slice(header);
        if padded_len > 0 {
            buf.extend_from_slice(name_bytes);
            buf.resize(buf.len() + (padded_len - name_bytes.len()), 0);
        }
    }

    #[test]
    fn idle_poll_timeout_stays_nonzero_past_active_refresh_interval() {
        let refresh_every = Duration::from_secs(5);
        let idle_heartbeat = Duration::from_secs(60);
        let effective =
            effective_refresh_interval(true, false, true, refresh_every, idle_heartbeat);
        assert_eq!(effective, idle_heartbeat);

        // Regression lock: when no active run exists and elapsed > refresh_every (e.g. 10s > 5s),
        // poll_timeout must remain > 0 so the main loop never busy-spins at 0ms.
        let timeout_idle =
            compute_poll_timeout(effective, Duration::from_secs(10), false, false, true, false);
        assert!(
            timeout_idle > Duration::ZERO,
            "idle poll timeout must be > 0, got {timeout_idle:?}"
        );
        assert_eq!(timeout_idle, Duration::from_millis(1000));

        // Active runs keep a responsive poll cap when focused.
        let timeout_active =
            compute_poll_timeout(refresh_every, Duration::from_secs(1), false, false, true, true);
        assert_eq!(timeout_active, Duration::from_millis(250));

        // Unfocused terminals down-throttle both poll timeout and refresh interval.
        let effective_unfocused_idle =
            effective_refresh_interval(true, false, false, refresh_every, idle_heartbeat);
        assert_eq!(effective_unfocused_idle, Duration::from_secs(300));
        let effective_unfocused_active =
            effective_refresh_interval(true, true, false, refresh_every, idle_heartbeat);
        assert_eq!(effective_unfocused_active, Duration::from_secs(15));
        let timeout_unfocused = compute_poll_timeout(
            effective_unfocused_idle,
            Duration::from_secs(10),
            false,
            false,
            false,
            false,
        );
        assert_eq!(timeout_unfocused, Duration::from_millis(2000));

        let timeout_busy =
            compute_poll_timeout(effective, Duration::from_secs(10), false, true, true, false);
        assert_eq!(timeout_busy, Duration::from_millis(40));

        // Once the full idle heartbeat elapses, poll_timeout drops to 0 so the heartbeat fires.
        let timeout_due =
            compute_poll_timeout(effective, Duration::from_secs(60), false, false, true, false);
        assert_eq!(timeout_due, Duration::ZERO);

        // While a refresh is already in flight, never busy-spin at 0ms.
        let timeout_inflight =
            compute_poll_timeout(effective, Duration::from_secs(65), true, true, true, false);
        assert_eq!(timeout_inflight, Duration::from_millis(40));
    }

    #[test]
    fn state_snapshot_sig_detects_state_and_slot_changes() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "delegate-tui-sig-test-{nanos}-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("events.seq"), "10\n").unwrap();

        let s1 = compute_state_snapshot_sig(&dir);
        let s2 = compute_state_snapshot_sig(&dir);
        assert_eq!(s1, s2);
        assert!(!s1.has_slots());

        // Equal-length overwrite within the same coarse mtime tick must still change the signature.
        std::fs::write(dir.join("events.seq"), "11\n").unwrap();
        let s3 = compute_state_snapshot_sig(&dir);
        assert_ne!(s1, s3);

        std::fs::write(dir.join("run1.slot"), "/tmp/run1\n").unwrap();
        let s4 = compute_state_snapshot_sig(&dir);
        assert!(s4.has_slots());
        assert_ne!(s3, s4);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn state_watcher_whitelist_matches_expected_files_and_ignores_noise() {
        for allowed in [
            "events.seq",
            "index.json",
            "work.jsonl",
            "dag-queue.json",
            "agy-quota.json",
            "slot-0.slot",
            "abc123.slot",
        ] {
            assert!(
                is_watched_state_file(allowed),
                "{allowed} should be allowlisted"
            );
        }

        for ignored in [
            "",
            ".state.lock",
            "line-stats-cache.json",
            "eta-model.json",
            "history-7d-cache.json",
            "hook-actions.jsonl",
            "events.jsonl",
            "index.json.tmp",
            "events.seq.tmp",
            "slot-0.slot.tmp",
        ] {
            assert!(
                !is_watched_state_file(ignored),
                "{ignored} should be ignored"
            );
        }
    }

    #[test]
    fn parse_inotify_buffer_classifies_allowlisted_and_ignored_events() {
        let mut ignored_buf = Vec::new();
        push_inotify_event(&mut ignored_buf, libc::IN_CLOSE_WRITE, ".state.lock");
        push_inotify_event(&mut ignored_buf, libc::IN_MOVED_TO, "eta-model.json");
        push_inotify_event(&mut ignored_buf, libc::IN_MOVED_TO, "index.json.tmp");
        assert_eq!(parse_inotify_buffer(&ignored_buf), StateWatchHit::default());

        let mut seq_only = Vec::new();
        push_inotify_event(&mut seq_only, libc::IN_MOVED_TO, "events.seq");
        assert_eq!(
            parse_inotify_buffer(&seq_only),
            StateWatchHit {
                events_seq: true,
                other_watched: false,
            }
        );

        let mut slot_buf = Vec::new();
        push_inotify_event(&mut slot_buf, libc::IN_CREATE, "worker-1.slot");
        assert_eq!(
            parse_inotify_buffer(&slot_buf),
            StateWatchHit {
                events_seq: false,
                other_watched: true,
            }
        );

        let mut overflow_buf = Vec::new();
        push_inotify_event(&mut overflow_buf, libc::IN_Q_OVERFLOW, "");
        assert_eq!(
            parse_inotify_buffer(&overflow_buf),
            StateWatchHit {
                events_seq: false,
                other_watched: true,
            }
        );
    }

    #[test]
    fn cli_parses_here_and_scope_flags_and_applies_initial_scope() {
        let parsed = parse_args_from(&[
            "--here".to_string(),
            "--tab".to_string(),
            "work".to_string(),
        ])
        .expect("parse --here")
        .expect("cli args");
        assert!(parsed.here);
        assert_eq!(parsed.scope, None);
        assert_eq!(parsed.tab, Some(ViewTab::Work));

        let scoped = parse_args_from(&[
            "--scope".to_string(),
            "/home/dev/pi-rust/".to_string(),
            "--here".to_string(),
        ])
        .expect("parse --scope")
        .expect("cli args");
        assert!(scoped.here);
        assert_eq!(scoped.scope.as_deref(), Some("pi-rust"));

        let missing = parse_args_from(&["--scope".to_string()]);
        assert!(missing.is_err(), "--scope without value must fail");

        // Apply --here in a synthetic repo cwd
        let mut snap = AppSnapshot::default();
        snap.repos.push(delegate_tui::model::RepoGroup {
            path: PathBuf::from("/tmp/fake-workspace/pi-rust"),
            runs_dir: PathBuf::new(),
            label: "pi-rust".to_string(),
            runs: Vec::new(),
        });
        let mut app = App::new(
            snap.clone(),
            PathBuf::from("delegate"),
            PathBuf::from("/tmp/fake-workspace/pi-rust/crates/core"),
            5,
        );
        apply_initial_repo_scope(&mut app, &parsed);
        assert_eq!(app.repo_scope.as_deref(), Some("pi-rust"));

        // Explicit --scope takes precedence over --here
        let mut app2 = App::new(
            snap,
            PathBuf::from("delegate"),
            PathBuf::from("/tmp/fake-workspace/other-repo"),
            5,
        );
        apply_initial_repo_scope(&mut app2, &scoped);
        assert_eq!(app2.repo_scope.as_deref(), Some("pi-rust"));
    }
}
