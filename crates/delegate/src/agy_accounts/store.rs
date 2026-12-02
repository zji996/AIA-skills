use super::*;

/// Fast, lock-free slot ID listing for shell completion (reads directory entries only;
/// never hits the network, never invokes `agy`, and returns empty on any error).
pub fn list_slot_ids_for_completion(root: &Path) -> Vec<String> {
    let Ok(rd) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut ids = Vec::new();
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_dir() {
            continue;
        }
        let fname = entry.file_name();
        let Some(name) = fname.to_str() else {
            continue;
        };
        if name.starts_with('.') || name.eq_ignore_ascii_case(AUTO_ACCOUNT_ID) {
            continue;
        }
        if validate_id(name).is_ok() {
            ids.push(name.to_string());
        }
    }
    ids.sort();
    ids
}

pub fn config_dir() -> PathBuf {
    crate::common::config_dir()
}

pub fn accounts_root() -> PathBuf {
    config_dir().join("agy-accounts")
}

pub(super) fn accounts_meta_path(root: &Path) -> PathBuf {
    root.join("accounts.json")
}

fn accounts_lock_path(root: &Path) -> PathBuf {
    root.join(".lock")
}

pub(super) fn pending_host_login_path(root: &Path) -> PathBuf {
    root.join("pending-host-login.json")
}

pub(super) fn slot_dir(root: &Path, id: &str) -> PathBuf {
    root.join(id)
}

pub(super) fn ensure_dir_mode(path: &Path, mode: u32) -> Res<()> {
    if !path.exists() {
        fs::create_dir_all(path).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .map_err(|e| format!("chmod {:o} {}: {e}", mode, path.display()))
}

fn ensure_parent_dir(path: &Path, private_parent: bool) -> Res<()> {
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Ok(());
    };
    let existed = parent.exists();
    if !existed {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    if private_parent && !existed {
        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

/// Atomic secret file write with `0600` permissions from creation (no world-readable window).
pub(super) fn write_secret_0600(path: &Path, data: &[u8], private_parent: bool) -> Res<()> {
    ensure_parent_dir(path, private_parent)?;
    let tmp = atomic_tmp_path(path);
    let write_res = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(data)?;
        f.sync_data()?;
        f.set_permissions(fs::Permissions::from_mode(0o600))?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(format!("{}: {err}", path.display()));
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("{}: {err}", path.display()));
    }
    Ok(())
}

pub(super) fn write_executable_0755(path: &Path, data: &[u8]) -> Res<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let tmp = atomic_tmp_path(path);
    let write_res = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o755)
            .open(&tmp)?;
        f.write_all(data)?;
        f.sync_data()?;
        f.set_permissions(fs::Permissions::from_mode(0o755))?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(format!("{}: {err}", path.display()));
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("{}: {err}", path.display()));
    }
    Ok(())
}

pub(super) fn acquire_accounts_lock(root: &Path) -> Res<File> {
    ensure_dir_mode(root, 0o700)?;
    let lock_path = accounts_lock_path(root);
    let f = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(&lock_path)
        .map_err(|e| format!("open lock {}: {e}", lock_path.display()))?;
    let _ = f.set_permissions(fs::Permissions::from_mode(0o600));
    f.lock()
        .map_err(|e| format!("lock {}: {e}", lock_path.display()))?;
    Ok(f)
}

pub fn validate_id(id: &str) -> Res<()> {
    if id.is_empty() || id.len() > 64 {
        return Err("account id must be 1..=64 characters".into());
    }
    if id.starts_with('.') || id.contains("..") {
        return Err(format!("invalid account id {id:?}: cannot start with '.' or contain '..'"));
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(format!(
            "invalid account id {id:?}: use only ASCII letters, digits, '-', '_', '.'"
        ));
    }
    Ok(())
}

pub fn derive_id(email: &str, existing: &Map<String, Value>) -> String {
    let raw = email.split('@').next().unwrap_or(email).trim();
    let mut base = String::new();
    let mut dash = false;
    for ch in raw.chars() {
        let low = ch.to_ascii_lowercase();
        if low.is_ascii_alphanumeric() || low == '_' {
            base.push(low);
            dash = false;
        } else if !base.is_empty() && !dash {
            base.push('-');
            dash = true;
        }
        if base.len() >= 48 {
            break;
        }
    }
    let base = base.trim_matches(['-', '.', '_']).to_string();
    let base = if base.is_empty() || base.eq_ignore_ascii_case(AUTO_ACCOUNT_ID) {
        "account".to_string()
    } else {
        base
    };
    if !existing.contains_key(&base) {
        return base;
    }
    for n in 2..=999 {
        let candidate = format!("{base}-{n}");
        if !existing.contains_key(&candidate) {
            return candidate;
        }
    }
    format!("{base}-{}", now_ns() % 100_000)
}

pub(super) fn load_state(root: &Path) -> Value {
    let v = json(accounts_meta_path(root));
    if v.is_object() && v["accounts"].is_object() {
        v
    } else {
        json!({
            "schemaVersion": SCHEMA_VERSION,
            "active": Value::Null,
            "accounts": {}
        })
    }
}

pub(super) fn save_state(root: &Path, state: &Value) -> Res<()> {
    ensure_dir_mode(root, 0o700)?;
    let bytes = format!(
        "{}\n",
        serde_json::to_string_pretty(state).map_err(|e| e.to_string())?
    );
    write_secret_0600(&accounts_meta_path(root), bytes.as_bytes(), true)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PendingHostLogin {
    pub(super) target: String,
    #[allow(dead_code)]
    pub(super) requested_at: String,
    #[allow(dead_code)]
    pub(super) previous_host: String,
}

pub(super) fn load_pending_host_login(root: &Path) -> Option<PendingHostLogin> {
    let path = pending_host_login_path(root);
    let raw = fs::read_to_string(&path).ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    let target = v.get("target")?.as_str()?.trim().to_string();
    if target.is_empty()
        || target.eq_ignore_ascii_case(AUTO_ACCOUNT_ID)
        || validate_id(&target).is_err()
    {
        return None;
    }
    let requested_at = s(&v, "requestedAt").trim().to_string();
    let previous_host = s(&v, "previousHost").trim().to_string();
    Some(PendingHostLogin {
        target,
        requested_at,
        previous_host,
    })
}

pub(super) fn effective_pending_host_login(root: &Path, live_slot: Option<&str>) -> Option<String> {
    let pending = load_pending_host_login(root)?;
    if live_slot == Some(pending.target.as_str()) {
        return None;
    }
    Some(pending.target)
}

pub(super) fn save_pending_host_login(root: &Path, target: &str, previous_host: &str) -> Res<()> {
    ensure_dir_mode(root, 0o700)?;
    let payload = json!({
        "target": target,
        "requestedAt": iso(),
        "previousHost": previous_host,
    });
    let bytes = format!(
        "{}\n",
        serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?
    );
    write_secret_0600(&pending_host_login_path(root), bytes.as_bytes(), true)
}

pub(super) fn clear_pending_host_login(root: &Path) -> Res<bool> {
    let path = pending_host_login_path(root);
    match fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("remove {}: {e}", path.display())),
    }
}

fn read_email_from_json_file(path: &Path, keys: &[&str]) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    for key in keys {
        if let Some(val) = v.get(*key).and_then(Value::as_str) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// Collect `(home_rel, email)` from all email-bearing credential files under `home_dir`,
/// prioritized in the order `agy` actually authenticates (`.gemini/antigravity-cli/antigravity-oauth-token`
/// first; `google_accounts.json` last because `agy` does not update it on token refresh).
pub(super) fn collect_home_cred_emails(home_dir: &Path) -> Vec<(&'static str, String)> {
    const SOURCES: &[(&str, &str)] = &[
        (".gemini/antigravity-cli/antigravity-oauth-token", "id_token_email"),
        (".gemini/antigravity/antigravity-oauth-token", "id_token_email"),
        (".gemini/jetski-standalone-oauth-token", "id_token_email"),
        (".gemini/google_accounts.json", "active"),
    ];
    let mut out = Vec::new();
    for (rel, key) in SOURCES {
        if let Some(email) = read_email_from_json_file(&home_dir.join(rel), &[*key]) {
            out.push((*rel, email));
        }
    }
    out
}

pub(super) fn live_email(home_dir: &Path) -> Option<String> {
    collect_home_cred_emails(home_dir)
        .into_iter()
        .next()
        .map(|(_, email)| email)
}

pub(super) fn slot_email(dir: &Path) -> Option<String> {
    read_email_from_json_file(&dir.join("antigravity-cli-oauth-token"), &["id_token_email"])
        .or_else(|| {
            read_email_from_json_file(&dir.join("antigravity-oauth-token"), &["id_token_email"])
        })
        .or_else(|| {
            read_email_from_json_file(&dir.join("jetski-standalone-oauth-token"), &["id_token_email"])
        })
        .or_else(|| read_email_from_json_file(&dir.join("google_accounts.json"), &["active"]))
}

/// Read only the non-secret `token.expiry` ISO timestamp from local slot files.
pub(super) fn slot_token_expiry(dir: &Path) -> Option<String> {
    for name in [
        "antigravity-cli-oauth-token",
        "antigravity-oauth-token",
        "jetski-standalone-oauth-token",
    ] {
        let p = dir.join(name);
        if let Ok(raw) = fs::read_to_string(&p) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                if let Some(exp) = v["token"]["expiry"].as_str().filter(|s| !s.is_empty()) {
                    return Some(exp.to_string());
                }
            }
        }
    }
    None
}

pub(super) fn slot_present_files(dir: &Path) -> Vec<&'static str> {
    CRED_FILES
        .iter()
        .filter(|cf| dir.join(cf.slot_name).is_file())
        .map(|cf| cf.slot_name)
        .collect()
}

pub(super) fn slot_has_core_token(dir: &Path) -> bool {
    CRED_FILES.iter().any(|cf| {
        cf.is_core_token
            && fs::metadata(dir.join(cf.slot_name)).is_ok_and(|m| m.is_file() && m.len() > 0)
    })
}

pub(super) fn home_has_any_live_creds(home_dir: &Path) -> bool {
    CRED_FILES
        .iter()
        .any(|cf| fs::metadata(home_dir.join(cf.home_rel)).is_ok_and(|m| m.is_file() && m.len() > 0))
}

pub(super) fn path_basename(p: &str) -> &str {
    Path::new(p)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
}

pub(super) fn is_agy_argv(argv: &[String], exe: Option<&Path>) -> bool {
    if argv.is_empty() {
        return false;
    }
    let b0 = path_basename(&argv[0]);
    if matches!(b0, "agy-swap" | "delegate" | "delegate-tui") {
        return false;
    }
    if b0 == "agy" {
        return true;
    }
    if let Some(exe_path) = exe {
        if exe_path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| name == "agy")
        {
            return true;
        }
    }
    if matches!(b0, "sh" | "bash" | "dash" | "ash" | "zsh") {
        if let Some(arg1) = argv.get(1) {
            if path_basename(arg1) == "agy" {
                return true;
            }
        }
    }
    false
}

fn read_system_btime() -> Option<i64> {
    let raw = fs::read_to_string("/proc/stat").ok()?;
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("btime ") {
            if let Ok(v) = rest.trim().parse::<i64>() {
                return Some(v);
            }
        }
    }
    None
}

fn proc_clk_tck() -> i64 {
    let v = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if v > 0 { v as i64 } else { 100 }
}

fn parse_proc_start_epoch(stat: &str, btime: Option<i64>, clk_tck: i64) -> Option<i64> {
    let btime = btime?;
    let (_, tail) = stat.rsplit_once(") ")?;
    // Field 3 is index 0 (`state`); field 22 (`starttime`) is index 19.
    let ticks = tail.split_whitespace().nth(19)?.parse::<i64>().ok()?;
    Some(btime + ticks / clk_tck.max(1))
}

/// Detect running `agy` processes owned by the current UID that share the current `HOME`.
/// Pure `/proc` read (zero locks, zero subprocesses).
pub fn detect_running_agy_for_home(target_home: &Path) -> Vec<RunningAgy> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let my_pid = std::process::id();
    let Ok(my_uid) = fs::metadata("/proc/self").map(|m| m.uid()) else {
        return Vec::new();
    };
    let target_canon = fs::canonicalize(target_home).unwrap_or_else(|_| target_home.to_path_buf());
    let btime = read_system_btime();
    let clk_tck = proc_clk_tck();
    let mut found = Vec::new();

    for entry in entries.flatten() {
        let fname = entry.file_name();
        let Some(pid_str) = fname.to_str() else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };
        if pid == my_pid {
            continue;
        }
        let proc_dir = entry.path();
        // Fast path: read only `cmdline` first; skip `metadata`/`stat`/`exe`/`environ` for
        // the 99%+ of processes whose cmdline does not mention `agy`.
        let Ok(raw_cmd) = fs::read(proc_dir.join("cmdline")) else {
            continue;
        };
        if raw_cmd.is_empty() || !raw_cmd.windows(3).any(|w| w == b"agy") {
            continue;
        }
        let Ok(meta) = fs::metadata(&proc_dir) else {
            continue;
        };
        if meta.uid() != my_uid {
            continue;
        }
        // Skip zombies
        let stat = read(proc_dir.join("stat"));
        if let Some((_, tail)) = stat.rsplit_once(") ") {
            if tail.starts_with('Z') {
                continue;
            }
        }
        let started_epoch = parse_proc_start_epoch(&stat, btime, clk_tck).or_else(|| {
            meta.modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
        });
        let argv: Vec<String> = raw_cmd
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect();
        if argv.is_empty() {
            continue;
        }
        let exe = fs::read_link(proc_dir.join("exe")).ok();
        if !is_agy_argv(&argv, exe.as_deref()) {
            continue;
        }

        // Scope by HOME (or DELEGATE_AGY_REAL_HOME for delegate's per-process credential overlays)
        // so isolated temp HOMEs (e.g. `agy account add`, quota probes, or other-HOME tests) do not collide.
        // Mark `is_overlay = true` ONLY when the process runs under an overlay HOME different from `target_home`
        // (with `DELEGATE_AGY_REAL_HOME` pointing to `target_home`). Bare processes whose `HOME == target_home`
        // directly have `is_overlay = false`.
        let mut delegate_run: Option<String> = None;
        let mut run_name: Option<String> = None;
        let mut role: Option<String> = None;
        let mut round: Option<String> = None;
        let mut repo: Option<String> = None;
        let mut tier: Option<String> = None;
        let mut mode: Option<String> = None;
        let mut account: Option<String> = None;
        let mut is_overlay = false;
        if let Ok(raw_env) = fs::read(proc_dir.join("environ")) {
            let mut proc_home: Option<PathBuf> = None;
            let mut delegate_real_home: Option<PathBuf> = None;
            for item in raw_env.split(|&b| b == 0) {
                if let Some(val) = item.strip_prefix(b"HOME=") {
                    proc_home = Some(PathBuf::from(String::from_utf8_lossy(val).into_owned()));
                } else if let Some(val) = item.strip_prefix(b"DELEGATE_AGY_REAL_HOME=") {
                    let s = String::from_utf8_lossy(val).into_owned();
                    if !s.is_empty() {
                        delegate_real_home = Some(PathBuf::from(s));
                    }
                } else if let Some(val) = item.strip_prefix(b"DELEGATE_AGY_ACCOUNT=") {
                    let s = String::from_utf8_lossy(val).into_owned();
                    if !s.is_empty() {
                        account = Some(s);
                    }
                } else if let Some(val) = item.strip_prefix(b"DELEGATE_RUN_DIR=") {
                    let p = PathBuf::from(String::from_utf8_lossy(val).into_owned());
                    let (actual_run_dir, detected_role, detected_round) =
                        parse_delegate_run_dir(&p);
                    if let Some(id) = actual_run_dir.file_name().and_then(|n| n.to_str()) {
                        if !id.is_empty() {
                            delegate_run = Some(id.to_string());
                        }
                    }
                    let meta = json(actual_run_dir.join("meta.json"));
                    let extracted = extract_running_agy_meta(&meta, detected_role);
                    run_name = extracted.run_name;
                    role = extracted.role;
                    repo = extracted.repo;
                    tier = extracted.tier;
                    mode = extracted.mode;
                    round = detected_round;
                }
            }
            let proc_home_canon = proc_home
                .as_ref()
                .map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.clone()));
            if let Some(ref drh) = delegate_real_home {
                let drh_canon = fs::canonicalize(drh).unwrap_or_else(|_| drh.clone());
                if drh_canon != target_canon {
                    continue;
                }
                is_overlay = proc_home_canon.as_deref() != Some(target_canon.as_path());
            } else if let Some(ref ph_canon) = proc_home_canon {
                if *ph_canon != target_canon {
                    continue;
                }
                is_overlay = false;
            }
        }

        found.push(RunningAgy {
            pid,
            delegate_run,
            run_name,
            role,
            round,
            repo,
            tier,
            mode,
            account,
            is_overlay,
            started_epoch,
            cmdline: clip(&argv.join(" "), 120),
        });
    }

    found.sort_by_key(|p| p.pid);
    found
}

/// Lock-free lookup of the active `agy` account slot ID (never reads or returns email).
pub fn active_account_id() -> Option<String> {
    let root = accounts_root();
    let state = load_state(&root);
    state["active"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}


#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RunningAgyScanMode {
    FullProc,
    KnownRunsOnly,
    Skip,
}

fn read_pid_file(path: &Path) -> Option<u32> {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .filter(|&p| p > 0)
}

/// Fast running-agy lookup for `delegate snapshot --json`: checks only active runs recorded in
/// `<state>/*.slot` + their recorded `pid` files (O(active runs), zero `/proc` directory scan).
pub fn detect_running_agy_from_known_runs(state_root: &Path) -> Vec<RunningAgy> {
    let mut found = Vec::new();
    let mut seen_pids = std::collections::HashSet::new();
    for run in crate::launch::machine_runs(state_root) {
        if run.join(".waiting").exists() {
            continue;
        }
        let meta = json(run.join("meta.json"));
        let model = s(&meta, "model");
        if !crate::agy::is_agy(model) && s(&meta, "agent") != crate::agy::BIN {
            continue;
        }
        let pid = read_pid_file(&run.join("agent.pid"))
            .or_else(|| read_pid_file(&run.join("pid")));
        let Some(pid) = pid else {
            continue;
        };
        if !crate::cleanup::alive(pid as i32) || !seen_pids.insert(pid) {
            continue;
        }
        let delegate_run = run
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let extracted = extract_running_agy_meta(&meta, Some("author".to_string()));
        let account = {
            let a = s(&meta, "agyAccount").trim();
            (!a.is_empty()).then(|| a.to_string())
        };
        let cmdline = fs::read(format!("/proc/{pid}/cmdline"))
            .ok()
            .map(|raw| {
                raw.split(|&b| b == 0)
                    .filter(|s| !s.is_empty())
                    .map(|s| String::from_utf8_lossy(s).into_owned())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                format!(
                    "agy (run {})",
                    delegate_run.as_deref().unwrap_or("unknown")
                )
            });
        let btime = read_system_btime();
        let clk_tck = proc_clk_tck();
        let started_epoch =
            parse_proc_start_epoch(&read(format!("/proc/{pid}/stat")), btime, clk_tck);
        found.push(RunningAgy {
            pid,
            delegate_run,
            run_name: extracted.run_name,
            role: extracted.role,
            round: None,
            repo: extracted.repo,
            tier: extracted.tier,
            mode: extracted.mode,
            account,
            is_overlay: true,
            started_epoch,
            cmdline,
        });
    }
    found.sort_by_key(|r| r.pid);
    found
}


pub(super) fn find_slot_by_email(state: &Value, email: &str) -> Option<String> {
    if email.is_empty() {
        return None;
    }
    let map = state["accounts"].as_object()?;
    for (id, entry) in map {
        if s(entry, "email").eq_ignore_ascii_case(email) {
            return Some(id.clone());
        }
    }
    None
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct RunningAgyMeta {
    pub(super) run_name: Option<String>,
    pub(super) role: Option<String>,
    pub(super) repo: Option<String>,
    pub(super) tier: Option<String>,
    pub(super) mode: Option<String>,
}

fn non_empty_trimmed(val: &str) -> Option<String> {
    let t = val.trim();
    (!t.is_empty()).then(|| t.to_string())
}

fn extract_repo_basename_from_meta(meta: &Value) -> Option<String> {
    let candidates = [
        s(meta, "worktreeSource"),
        s(&meta["worktree"], "source"),
        s(meta, "sourceRepo"),
        s(meta, "repo"),
        s(meta, "top"),
    ];
    for raw in candidates {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let base = path_basename(trimmed);
        if !base.is_empty() {
            return Some(base.to_string());
        }
    }
    None
}

pub(super) fn extract_running_agy_meta(meta: &Value, detected_role: Option<String>) -> RunningAgyMeta {
    let run_name = non_empty_trimmed(s(meta, "name"));
    let tier = non_empty_trimmed(s(meta, "tier"));
    let mode = non_empty_trimmed(s(meta, "mode"));
    let repo = extract_repo_basename_from_meta(meta);
    let role = if detected_role.as_deref() == Some("author") {
        if tier.as_deref() == Some("review") {
            Some("review".to_string())
        } else if tier.as_deref() == Some("scout") || mode.as_deref() == Some("read-only") {
            Some("scout".to_string())
        } else {
            detected_role
        }
    } else {
        detected_role
    };
    RunningAgyMeta {
        run_name,
        role,
        repo,
        tier,
        mode,
    }
}

pub(super) fn parse_delegate_run_dir(p: &Path) -> (PathBuf, Option<String>, Option<String>) {
    let fname = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let parent_is_review = p
        .parent()
        .and_then(|d| d.file_name())
        .and_then(|n| n.to_str())
        == Some("review");
    if parent_is_review {
        if let Some(run_dir) = p.parent().and_then(|d| d.parent()) {
            let round = (!fname.is_empty()).then(|| fname.to_string());
            return (run_dir.to_path_buf(), Some("reviewer".to_string()), round);
        }
    }
    (p.to_path_buf(), Some("author".to_string()), None)
}

pub(super) fn running_agy_to_json(p: &RunningAgy) -> Value {
    let mut obj = json!({
        "pid": p.pid,
        "run": p.delegate_run,
        "isOverlay": p.is_overlay,
        "cmdline": p.cmdline,
    });
    if let Some(ts) = p.started_epoch {
        obj["startedEpoch"] = json!(ts);
    }
    if let Some(ref name) = p.run_name {
        obj["runName"] = json!(name);
    }
    if let Some(ref role) = p.role {
        obj["role"] = json!(role);
    }
    if let Some(ref round) = p.round {
        obj["round"] = json!(round);
    }
    if let Some(ref repo) = p.repo {
        obj["repo"] = json!(repo);
    }
    if let Some(ref tier) = p.tier {
        obj["tier"] = json!(tier);
    }
    if let Some(ref mode) = p.mode {
        obj["mode"] = json!(mode);
    }
    if let Some(ref acct) = p.account {
        obj["account"] = json!(acct);
    }
    obj
}

pub(super) fn cred_file_valid_for_email(cf: &CredFile, bytes: &[u8], expected_email: &str) -> bool {
    if bytes.is_empty() {
        return false;
    }
    if cf.slot_name == "credential-user-scope" {
        return true;
    }
    let Ok(v) = serde_json::from_slice::<Value>(bytes) else {
        return false;
    };
    if !v.is_object() {
        return false;
    }
    let expected = expected_email.trim();
    if expected.is_empty() {
        return true;
    }
    let file_email = match cf.slot_name {
        "google_accounts.json" => v.get("active").and_then(Value::as_str),
        "jetski-standalone-oauth-token"
        | "antigravity-cli-oauth-token"
        | "antigravity-oauth-token" => v.get("id_token_email").and_then(Value::as_str),
        _ => None,
    };
    match file_email.map(str::trim).filter(|s| !s.is_empty()) {
        Some(actual) => actual.eq_ignore_ascii_case(expected),
        None => true,
    }
}

fn extract_token_expiry_epoch(bytes: &[u8]) -> Option<i64> {
    let v: Value = serde_json::from_slice(bytes).ok()?;
    if let Some(exp) = v["token"]["expiry"].as_str().and_then(iso_epoch) {
        return Some(exp);
    }
    if let Some(ms) = v["expiry_date"].as_i64().filter(|&ms| ms > 0) {
        return Some(ms / 1000);
    }
    None
}

fn extract_core_token_field<'a>(cf: &CredFile, v: &'a Value, field: &str) -> Option<&'a str> {
    let raw = if cf.slot_name == "oauth_creds.json" {
        v.get(field).and_then(Value::as_str)
    } else {
        v.get("token")
            .and_then(|t| t.get(field))
            .and_then(Value::as_str)
    };
    raw.map(str::trim).filter(|s| !s.is_empty())
}

fn set_core_token_field(cf: &CredFile, v: &mut Value, field: &str, val: &str) -> bool {
    if cf.slot_name == "oauth_creds.json" {
        if let Some(obj) = v.as_object_mut() {
            obj.insert(field.to_string(), json!(val));
            return true;
        }
    } else if let Some(tok) = v.get_mut("token").and_then(Value::as_object_mut) {
        tok.insert(field.to_string(), json!(val));
        return true;
    }
    false
}

fn should_update_slot_file(existing_slot_path: &Path, new_bytes: &[u8]) -> bool {
    let Ok(existing_bytes) = fs::read(existing_slot_path) else {
        return true;
    };
    if existing_bytes == new_bytes {
        return false;
    }
    let old_exp = extract_token_expiry_epoch(&existing_bytes);
    let new_exp = extract_token_expiry_epoch(new_bytes);
    match (old_exp, new_exp) {
        (Some(old_e), Some(new_e)) => new_e > old_e,
        (Some(_), None) => false,
        _ => true,
    }
}

/// Validate and merge a candidate credential file before writing back to a slot:
/// - Rejects empty/malformed/wrong-email files.
/// - For core token files, requires non-empty `access_token` and `refresh_token`; if the
///   refreshed candidate omits `refresh_token`, preserves the existing slot's `refresh_token`.
/// - For files with token expiry, requires strictly newer expiry (`new_exp > old_exp`).
/// - For files without expiry, requires actual byte change (and email match).
pub(super) fn prepare_slot_file_writeback(
    cf: &CredFile,
    existing_slot_path: &Path,
    new_bytes: &[u8],
    expected_email: &str,
) -> Option<Vec<u8>> {
    if !cred_file_valid_for_email(cf, new_bytes, expected_email) {
        return None;
    }
    let existing_bytes = fs::read(existing_slot_path).ok();
    let candidate_bytes = if cf.is_core_token {
        let mut new_val: Value = serde_json::from_slice(new_bytes).ok()?;
        extract_core_token_field(cf, &new_val, "access_token")?;
        if extract_core_token_field(cf, &new_val, "refresh_token").is_none() {
            let existing_val: Value = existing_bytes
                .as_deref()
                .and_then(|b| serde_json::from_slice(b).ok())?;
            let old_ref = extract_core_token_field(cf, &existing_val, "refresh_token")?.to_string();
            if !set_core_token_field(cf, &mut new_val, "refresh_token", &old_ref) {
                return None;
            }
            serde_json::to_vec_pretty(&new_val).ok()?
        } else {
            new_bytes.to_vec()
        }
    } else {
        new_bytes.to_vec()
    };

    if !should_update_slot_file(existing_slot_path, &candidate_bytes) {
        return None;
    }
    Some(candidate_bytes)
}

/// Save back any present live credential files from `$HOME` into `slot_dir`.
/// Captures tokens refreshed by `agy` since the last switch.
pub(super) fn save_live_to_slot(home_dir: &Path, dst_slot: &Path) -> Res<usize> {
    save_live_to_slot_checked(home_dir, dst_slot, "")
}

pub(super) fn cred_file_carries_email(cf: &CredFile) -> bool {
    matches!(
        cf.slot_name,
        "google_accounts.json"
            | "jetski-standalone-oauth-token"
            | "antigravity-cli-oauth-token"
            | "antigravity-oauth-token"
    )
}

/// Save back live credential files from `$HOME` into `dst_slot`, validating JSON structure,
/// core token fields (preserving existing `refresh_token` if omitted), and ensuring files
/// carrying an email match `expected_email` (when non-empty) with strictly newer token expiry.
/// Email-less files (`oauth_creds.json`, `credential-user-scope`) are only copied when
/// every email-bearing credential file in `home_dir` agrees with `expected_email`.
pub(super) fn save_live_to_slot_checked(
    home_dir: &Path,
    dst_slot: &Path,
    expected_email: &str,
) -> Res<usize> {
    ensure_dir_mode(dst_slot, 0o700)?;
    let expected = expected_email.trim();
    let home_emails = collect_home_cred_emails(home_dir);
    let home_consistent = expected.is_empty()
        || (!home_emails.is_empty()
            && home_emails
                .iter()
                .all(|(_, e)| e.eq_ignore_ascii_case(expected)));
    let mut copied = 0usize;
    for cf in CRED_FILES {
        if !cred_file_carries_email(cf) && !home_consistent {
            continue;
        }
        let src = home_dir.join(cf.home_rel);
        if src.is_file() {
            let bytes = fs::read(&src).map_err(|e| format!("read {}: {e}", src.display()))?;
            let dst = dst_slot.join(cf.slot_name);
            let Some(merged) = prepare_slot_file_writeback(cf, &dst, &bytes, expected) else {
                continue;
            };
            write_secret_0600(&dst, &merged, true)?;
            copied += 1;
        }
    }
    Ok(copied)
}

/// Atomically install credential files from `src_slot` into `$HOME`.
/// Removes any `CRED_FILES` in `$HOME` absent from `src_slot` so stale files
/// (like another account's `credential-user-scope`) never bleed across accounts.
pub(super) fn install_slot_to_home(src_slot: &Path, home_dir: &Path) -> Res<usize> {
    let mut installed = 0usize;
    for cf in CRED_FILES {
        let src = src_slot.join(cf.slot_name);
        let dst = home_dir.join(cf.home_rel);
        if src.is_file() {
            let bytes = fs::read(&src).map_err(|e| format!("read {}: {e}", src.display()))?;
            write_secret_0600(&dst, &bytes, cf.private_parent)?;
            installed += 1;
        } else if dst.exists() {
            fs::remove_file(&dst).map_err(|e| format!("remove stale {}: {e}", dst.display()))?;
        }
    }
    Ok(installed)
}

pub(super) fn format_running_proc_line(p: &RunningAgy) -> String {
    match (&p.delegate_run, &p.account) {
        (Some(run), Some(acct)) => {
            format!("  pid={} (delegate run: {}, account: {}) {}", p.pid, run, acct, p.cmdline)
        }
        (Some(run), None) => format!("  pid={} (delegate run: {}) {}", p.pid, run, p.cmdline),
        (None, Some(acct)) => format!("  pid={} (account: {}) {}", p.pid, acct, p.cmdline),
        (None, None) => format!("  pid={} {}", p.pid, p.cmdline),
    }
}

/// Base directory for per-task ephemeral `agy` HOME overlays.
fn temp_home_base_dir() -> PathBuf {
    env::var_os("XDG_RUNTIME_DIR")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(env::temp_dir)
}

/// RAII temporary HOME directory cleaned up automatically on drop.
pub(super) struct TempHome {
    pub(super) path: PathBuf,
}

impl TempHome {
    pub(super) fn create() -> Res<Self> {
        let base = temp_home_base_dir();
        let seq = TEMP_HOME_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!(
            "delegate-agy-home-{}-{seq}-{:016x}",
            std::process::id(),
            now_ns() as u64
        ));
        fs::create_dir(&dir).map_err(|e| format!("create temp HOME {}: {e}", dir.display()))?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("chmod 0700 {}: {e}", dir.display()))?;
        Ok(Self { path: dir })
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Result of sweeping orphan `delegate-agy-home-*` directories.
#[derive(Debug, Default, Clone)]
pub struct AgyHomeCleanupReport {
    pub removed: usize,
    pub removed_names: Vec<String>,
    pub failed: usize,
}

impl AgyHomeCleanupReport {
    pub fn json(&self) -> Value {
        json!({
            "removed": self.removed,
            "removedNames": self.removed_names,
            "failed": self.failed,
        })
    }
}

/// Parse `<pid>` from a strict `delegate-agy-home-<pid>-<seq>-<16hex>` directory name.
pub(super) fn parse_delegate_agy_home_pid(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("delegate-agy-home-")?;
    let mut parts = rest.split('-');
    let pid_str = parts.next()?;
    let seq_str = parts.next()?;
    let hex_str = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if pid_str.is_empty() || !pid_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if seq_str.is_empty() || !seq_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if hex_str.len() != 16
        || !hex_str
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    let pid = pid_str.parse::<u32>().ok()?;
    let _seq = seq_str.parse::<u64>().ok()?;
    (pid > 0).then_some(pid)
}

/// Confirm `path` is a real directory owned by the current uid with strict delegate naming
/// and expected overlay structure (never follows symlinks).
fn is_delegate_agy_home_dir(path: &Path) -> Option<u32> {
    let name = path.file_name()?.to_str()?;
    let pid = parse_delegate_agy_home_pid(name)?;
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_dir() {
        return None;
    }
    let my_uid = unsafe { libc::geteuid() };
    if meta.uid() != my_uid {
        return None;
    }
    // Primary structure check: `.gemini` is a real subdirectory created by delegate.
    if fs::symlink_metadata(path.join(".gemini"))
        .map(|m| m.file_type().is_dir())
        .unwrap_or(false)
    {
        return Some(pid);
    }
    // Secondary structure check for mid-setup kills before `.gemini` was created:
    // require strict 0700 mode AND (empty OR only `.config` real dir + symlinks).
    if (meta.mode() & 0o777) != 0o700 {
        return None;
    }
    let Ok(entries) = fs::read_dir(path) else {
        return None;
    };
    let mut count = 0usize;
    let mut all_valid = true;
    for entry in entries.flatten() {
        count += 1;
        let Ok(em) = fs::symlink_metadata(entry.path()) else {
            all_valid = false;
            break;
        };
        if em.file_type().is_symlink() {
            continue;
        }
        if entry.file_name() == ".config" && em.file_type().is_dir() {
            continue;
        }
        all_valid = false;
        break;
    }
    if count == 0 || all_valid {
        Some(pid)
    } else {
        None
    }
}

fn pid_alive_non_zombie(pid: u32) -> bool {
    if pid == std::process::id() {
        return true;
    }
    let proc_dir = PathBuf::from(format!("/proc/{pid}"));
    if !proc_dir.is_dir() {
        return false;
    }
    let stat = read(proc_dir.join("stat"));
    if let Some((_, tail)) = stat.rsplit_once(") ") {
        if tail.starts_with('Z') {
            return false;
        }
    }
    true
}

/// Collect `HOME=` paths of all live processes owned by the current uid that reference a
/// `delegate-agy-home-*` directory.
fn collect_active_agy_home_paths() -> std::collections::HashSet<PathBuf> {
    let mut active = std::collections::HashSet::new();
    let my_uid = unsafe { libc::geteuid() };
    let Ok(entries) = fs::read_dir("/proc") else {
        return active;
    };
    let needle = b"delegate-agy-home-";
    for entry in entries.flatten() {
        let fname = entry.file_name();
        let Some(name) = fname.to_str() else {
            continue;
        };
        if !name.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let proc_dir = entry.path();
        let Ok(meta) = fs::metadata(&proc_dir) else {
            continue;
        };
        if meta.uid() != my_uid {
            continue;
        }
        let stat = read(proc_dir.join("stat"));
        if let Some((_, tail)) = stat.rsplit_once(") ") {
            if tail.starts_with('Z') {
                continue;
            }
        }
        let Ok(raw_env) = fs::read(proc_dir.join("environ")) else {
            continue;
        };
        if !raw_env.windows(needle.len()).any(|w| w == needle) {
            continue;
        }
        for item in raw_env.split(|&b| b == 0) {
            if let Some(val) = item.strip_prefix(b"HOME=") {
                let p = PathBuf::from(String::from_utf8_lossy(val).into_owned());
                if let Ok(canon) = fs::canonicalize(&p) {
                    active.insert(canon);
                }
                active.insert(p);
                break;
            }
        }
    }
    active
}

/// Remove orphan `delegate-agy-home-*` directories in `base` that belong to delegate and
/// have no live creator process and no live process using them as `HOME`.
pub fn cleanup_orphan_agy_homes_in(base: &Path) -> AgyHomeCleanupReport {
    let mut report = AgyHomeCleanupReport::default();
    let Ok(entries) = fs::read_dir(base) else {
        return report;
    };
    let mut candidates: Vec<(PathBuf, String, u32)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()).map(str::to_string) else {
            continue;
        };
        if let Some(pid) = is_delegate_agy_home_dir(&path) {
            candidates.push((path, name, pid));
        }
    }
    if candidates.is_empty() {
        return report;
    }
    let active_homes = collect_active_agy_home_paths();
    for (path, name, pid) in candidates {
        if pid_alive_non_zombie(pid) {
            continue;
        }
        let canon = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if active_homes.contains(&path) || active_homes.contains(&canon) {
            continue;
        }
        match fs::remove_dir_all(&path) {
            Ok(()) => {
                report.removed += 1;
                report.removed_names.push(name);
            }
            Err(_) => {
                report.failed += 1;
            }
        }
    }
    report.removed_names.sort();
    report
}

/// Sweep orphan `delegate-agy-home-*` directories under the configured runtime/temp base dir.
pub fn cleanup_orphan_agy_homes() -> AgyHomeCleanupReport {
    cleanup_orphan_agy_homes_in(&temp_home_base_dir())
}

/// Clean up a specific run's recorded per-task `agy_home` directory (used when a run is
/// force-killed and its `TempHome::drop` could not execute).
pub fn cleanup_run_agy_home(run_dir: &Path) {
    let marker = run_dir.join("agy_home");
    let raw = read(&marker);
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        let _ = fs::remove_file(&marker);
        return;
    }
    let path = PathBuf::from(trimmed);
    if is_delegate_agy_home_dir(&path).is_some() {
        let active_homes = collect_active_agy_home_paths();
        let canon = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if !active_homes.contains(&path) && !active_homes.contains(&canon) {
            let _ = fs::remove_dir_all(&path);
        }
    }
    let _ = fs::remove_file(&marker);
}

pub(super) fn symlink_dir_entries_except(src_dir: &Path, dst_dir: &Path, skip: &[&str]) -> Res<()> {
    let Ok(entries) = fs::read_dir(src_dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if let Some(s) = name.to_str() {
            if skip.contains(&s) {
                continue;
            }
        }
        let dst = dst_dir.join(&name);
        if fs::symlink_metadata(&dst).is_ok() {
            continue;
        }
        let _ = std::os::unix::fs::symlink(entry.path(), &dst);
    }
    Ok(())
}

