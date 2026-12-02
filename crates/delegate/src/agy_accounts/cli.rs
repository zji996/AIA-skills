use super::*;

pub(super) fn is_executable_file(p: &Path) -> bool {
    p.is_file()
        && fs::metadata(p).is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
}

fn is_home_agy_wrapper(candidate: &Path, home_dir: &Path) -> bool {
    let default_entry = home_dir.join(".local/bin/agy");
    if candidate == default_entry {
        return true;
    }
    if let (Ok(c_canon), Ok(e_canon)) = (fs::canonicalize(candidate), fs::canonicalize(&default_entry)) {
        if c_canon == e_canon {
            return true;
        }
    }
    if fs::metadata(candidate).is_ok_and(|m| m.len() <= 4096) {
        if let Ok(text) = fs::read_to_string(candidate) {
            if text.starts_with("#!") && (text.contains("libexec/agy") || text.contains("agy-swap")) {
                return true;
            }
        }
    }
    false
}

pub(super) fn resolve_agy_bin_in(
    explicit: Option<&str>,
    env_bin: Option<&str>,
    path_env: Option<&std::ffi::OsStr>,
    home_dir: &Path,
) -> Res<PathBuf> {
    if let Some(p) = explicit.filter(|s| !s.trim().is_empty()) {
        let pb = PathBuf::from(p);
        if is_executable_file(&pb) {
            return Ok(pb);
        }
        return Err(format!("--agy-bin is not executable: {}", pb.display()));
    }
    if let Some(trimmed) = env_bin.map(str::trim).filter(|s| !s.is_empty()) {
        let pb = PathBuf::from(trimmed);
        if is_executable_file(&pb) {
            return Ok(pb);
        }
        return Err(format!("DELEGATE_AGY_BIN is not executable: {}", pb.display()));
    }
    let libexec = home_dir.join(".local/libexec/agy");
    if let Some(paths) = path_env {
        for dir in env::split_paths(paths) {
            let candidate = dir.join("agy");
            if is_executable_file(&candidate) {
                // Bypass `~/.local/bin/agy` or any shell wrapper pointing at `$HOME/.local/libexec/agy`
                // (which fails with exit 127 inside a clean TempHome), while honoring explicit PATH overrides.
                if is_home_agy_wrapper(&candidate, home_dir) && is_executable_file(&libexec) {
                    return Ok(libexec);
                }
                return Ok(candidate);
            }
        }
    }
    if is_executable_file(&libexec) {
        return Ok(libexec);
    }
    Err("could not locate executable `agy` (checked ~/.local/libexec/agy and PATH; override with --agy-bin)".into())
}

pub(crate) fn resolve_agy_bin(explicit: Option<&str>) -> Res<PathBuf> {
    let env_bin = env::var("DELEGATE_AGY_BIN").ok();
    let path_env = env::var_os("PATH");
    resolve_agy_bin_in(explicit, env_bin.as_deref(), path_env.as_deref(), &home())
}

fn print_duplicate_quota_warnings(snap: &Value) {
    if let Some(groups) = snap["duplicateQuotaGroups"].as_array() {
        for grp in groups {
            if let Some(ids) = grp.as_array() {
                let names: Vec<&str> = ids.iter().filter_map(Value::as_str).collect();
                if names.len() >= 2 {
                    println!(
                        "warning: 槽位 {} 额度条目（含 resetAt）完全相同，疑似串号，请核对槽位凭证",
                        names.join(", ")
                    );
                }
            }
        }
    }
}

fn format_quota_brief(quota: &Value) -> String {
    if !quota.is_object() {
        return String::new();
    }
    let age = quota["ageSeconds"]
        .as_i64()
        .map(format_age_compact)
        .unwrap_or_default();
    if b(quota, "identityMismatch") {
        return if age.is_empty() {
            format!(" quota[{IDENTITY_MISMATCH_MSG}]")
        } else {
            format!(" quota[{IDENTITY_MISMATCH_MSG} · {age}]")
        };
    }
    if quota["authFailedEpoch"].as_i64().unwrap_or(0) > 0 && !b(quota, "ok") {
        return " quota[⚠登录已失效]".to_string();
    }
    if !b(quota, "ok") {
        let err = s(quota, "error");
        let msg = if err.is_empty() { "失败" } else { err };
        return format!(" quota[err: {msg}, {age}]");
    }
    let entries = quota["entries"].as_array().cloned().unwrap_or_default();
    if entries.is_empty() {
        let unk = quota["unknownLines"].as_array().map_or(0, Vec::len);
        if unk > 0 {
            return format!(" quota[raw:{unk}行, {age}]");
        }
        return String::new();
    }
    let mut parts = Vec::new();
    for e in &entries {
        let pool = s(e, "pool");
        let short_pool = pool.split_whitespace().next().unwrap_or(pool);
        let win = match s(e, "window") {
            "weekly" => "wk",
            "fiveHour" => "5h",
            _ => s(e, "windowLabel"),
        };
        let pct = e["remainingPct"].as_f64().unwrap_or(0.0);
        let reset = e["resetInSeconds"]
            .as_i64()
            .map(|r| format!("({})", format_countdown_compact(r)))
            .unwrap_or_default();
        parts.push(format!("{short_pool}:{win}={pct:.0}%{reset}"));
    }
    format!(" quota[{} · {age}]", parts.join(", "))
}

fn format_running_agy_breakdown(snap: &Value) -> String {
    let running = snap["runningAgy"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let n = running.len();
    if n == 0 {
        return "在跑 0 个".to_string();
    }
    let active = snap["active"].as_str().unwrap_or("");
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for p in running {
        let acct = p["account"]
            .as_str()
            .filter(|a| !a.is_empty())
            .or_else(|| (!active.is_empty()).then_some(active))
            .unwrap_or("未知");
        *counts.entry(acct.to_string()).or_insert(0) += 1;
    }
    let mut pairs: Vec<(String, usize)> = counts.into_iter().collect();
    pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let items: Vec<String> = pairs
        .into_iter()
        .map(|(id, k)| format!("{id} ×{k}"))
        .collect();
    format!("在跑 {n} 个：{}", items.join("，"))
}

fn pool_selected_id(snap: &Value, pool: QuotaPool) -> String {
    let ps = &snap["autoSwitch"]["poolSummary"][pool.key()];
    let sel = s(ps, "selected");
    if !sel.is_empty() {
        return sel.to_string();
    }
    let cur = s(ps, "current");
    if !cur.is_empty() {
        return cur.to_string();
    }
    let pc = s(&snap["autoSwitch"]["poolCurrent"], pool.key());
    if !pc.is_empty() {
        return pc.to_string();
    }
    "-".to_string()
}

pub(super) fn format_delegation_selection_line(snap: &Value) -> String {
    let is_auto = s(snap, "mode") == AUTO_ACCOUNT_ID;
    let running_desc = format_running_agy_breakdown(snap);
    if is_auto {
        let gem = pool_selected_id(snap, QuotaPool::Gemini);
        let cg = pool_selected_id(snap, QuotaPool::ClaudeGpt);
        format!("委派选号：auto · Gemini → {gem} · Claude/GPT → {cg}（{running_desc}）")
    } else {
        let active = snap["active"].as_str().unwrap_or("");
        let slot = if active.is_empty() { "无" } else { active };
        format!("委派选号：{slot}（固定） · {running_desc}")
    }
}

pub(super) fn format_live_login_line(snap: &Value) -> String {
    let live_slot = snap["liveSlot"].as_str().filter(|s| !s.is_empty());
    let label = if let Some(slot) = live_slot {
        slot.to_string()
    } else {
        let masked = s(snap, "liveEmailMasked");
        if !masked.is_empty() {
            masked.to_string()
        } else {
            let live = s(snap, "liveEmail");
            if !live.is_empty() {
                mask_email(live)
            } else {
                "无".to_string()
            }
        }
    };
    let pending = snap["pendingHostLogin"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match pending {
        Some(target) => format!("主控登录（~/.gemini）：{label}（已预约下次启动切换至 {target}）"),
        None => format!("主控登录（~/.gemini）：{label}"),
    }
}

fn format_live_login_label(state: &Value, home_dir: &Path) -> String {
    let live = live_email(home_dir).unwrap_or_default();
    if live.is_empty() {
        return "无".to_string();
    }
    if let Some(slot_id) = find_slot_by_email(state, &live) {
        return slot_id;
    }
    mask_email(&live)
}

pub(super) fn format_bare_agy_running_error(bare: &[RunningAgy]) -> String {
    let items: Vec<String> = bare
        .iter()
        .map(|p| {
            let hm = p
                .started_epoch
                .map(|ts| format_epoch(ts, true, "%H:%M"))
                .unwrap_or_else(|| "??:??".to_string());
            format!("pid {}（{} 启动）", p.pid, hm)
        })
        .collect();
    format!(
        "本机 agy 正在运行：{}。它刷新令牌时会把登录写回原账号，请先退出它；确需继续用 --force。",
        items.join("、")
    )
}

pub(super) fn detect_bare_running_agy_for_home(home_dir: &Path) -> Vec<RunningAgy> {
    detect_running_agy_for_home(home_dir)
        .into_iter()
        .filter(|p| !p.is_overlay)
        .collect()
}

fn proc_parent_pid(pid: u32) -> Option<u32> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, tail) = stat.rsplit_once(") ")?;
    // Field 3 is index 0 (`state`); field 4 (`ppid`) is index 1.
    tail.split_whitespace().nth(1)?.parse::<u32>().ok()
}

fn is_shell_agy_wrapper_proc(pid: u32) -> bool {
    let Ok(raw_cmd) = fs::read(format!("/proc/{pid}/cmdline")) else {
        return false;
    };
    let argv: Vec<String> = raw_cmd
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    if argv.len() < 2 {
        return false;
    }
    let b0 = path_basename(&argv[0]);
    if !matches!(b0, "sh" | "bash" | "dash" | "ash" | "zsh") {
        return false;
    }
    if path_basename(&argv[1]) != "agy" {
        return false;
    }
    if let Ok(exe_path) = fs::read_link(format!("/proc/{pid}/exe")) {
        if exe_path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| name == "agy")
        {
            return false;
        }
    }
    true
}

/// Ancestor shell-wrapper PIDs (e.g. `/bin/sh ~/.local/bin/agy`) currently invoking
/// `delegate agy login --apply-pending` before `exec`ing the real `agy` binary.
/// Excluding them prevents the launching wrapper itself from blocking its own pending switch,
/// while still detecting any real interactive `agy` or sibling launch window.
pub(super) fn current_process_shell_wrapper_ancestors() -> std::collections::HashSet<u32> {
    let mut ancestors = std::collections::HashSet::new();
    let mut cur = std::process::id();
    for _ in 0..8 {
        let Some(ppid) = proc_parent_pid(cur) else {
            break;
        };
        if ppid <= 1 || ppid == cur {
            break;
        }
        if is_shell_agy_wrapper_proc(ppid) {
            ancestors.insert(ppid);
        }
        cur = ppid;
    }
    ancestors
}

fn format_model_catalog_brief(mc: &Value) -> String {
    if !mc.is_object() {
        return String::new();
    }
    let families: Vec<&str> = mc["families"]
        .as_array()
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let age = mc["ageSeconds"]
        .as_i64()
        .map(format_age_compact)
        .unwrap_or_default();
    let last_err = s(mc, "lastError").trim();
    if families.is_empty() {
        if !last_err.is_empty() {
            return format!(" models[err:{last_err}]");
        }
        return String::new();
    }
    let shown = if families.len() > 4 {
        format!("{} 等{}族", families[..4].join("/"), families.len())
    } else {
        families.join("/")
    };
    let stale_tag = if b(mc, "stale") { ",过期" } else { "" };
    if age.is_empty() {
        format!(" models[{shown}]")
    } else {
        format!(" models[{shown} · {age}{stale_tag}]")
    }
}

fn format_model_catalog_status_line(item: &Value) -> String {
    let mc = &item["modelCatalog"];
    if !mc.is_object() {
        return "未查询".to_string();
    }
    let families: Vec<&str> = mc["families"]
        .as_array()
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let count = mc["count"].as_u64().unwrap_or(0);
    let updated_at = s(mc, "updatedAt").trim();
    let age = mc["ageSeconds"]
        .as_i64()
        .map(format_age_compact)
        .unwrap_or_default();
    let stale_tag = if b(mc, "stale") { "，已过期" } else { "" };
    let last_err = s(mc, "lastError").trim();
    if families.is_empty() {
        if !last_err.is_empty() {
            return format!("未查询（上次失败：{last_err}）");
        }
        return "未查询".to_string();
    }
    let time_part = match (!age.is_empty(), !updated_at.is_empty()) {
        (true, true) => format!("{age}{stale_tag} @ {updated_at}"),
        (true, false) => format!("{age}{stale_tag}"),
        (false, true) => updated_at.to_string(),
        (false, false) => "时间未知".to_string(),
    };
    let err_part = if !last_err.is_empty() {
        format!("；上次刷新失败：{last_err}")
    } else {
        String::new()
    };
    format!("{}（{count} models, {time_part}{err_part}）", families.join(", "))
}

pub(super) fn cmd_list(args: &[String]) -> Res<i32> {
    let usage = "delegate agy account list [--quota|--quota-if-stale] [--models] [--agy-bin PATH] [--json]";
    let (pos, flags, kv) = parse_simple(
        usage,
        args,
        &["--json", "--quota", "--quota-if-stale", "--models"],
        &["--agy-bin"],
    )?;
    if !pos.is_empty() {
        return Err(unrecognized_arg(
            &pos.join(" "),
            &["--json", "--quota", "--quota-if-stale", "--models", "--agy-bin"],
            usage,
        ));
    }
    if has(&flags, "--quota") {
        refresh_all_quotas(value(&kv, "--agy-bin"))?;
    } else if has(&flags, "--quota-if-stale") {
        refresh_stale_quotas(value(&kv, "--agy-bin"), None)?;
    }
    if has(&flags, "--models") {
        let opts = ModelCatalogRefreshOptions::forced(None, None);
        refresh_model_catalogs_singleflight(value(&kv, "--agy-bin"), &opts)?;
    }
    let snap = snapshot_json();
    if has(&flags, "--json") {
        println!("{snap}");
        return Ok(0);
    }
    let accounts = snap["accounts"].as_array().cloned().unwrap_or_default();
    let running = snap["runningAgy"].as_array().map_or(0, Vec::len);
    let live_slot = snap["liveSlot"].as_str().unwrap_or("");
    let is_auto = s(&snap, "mode") == AUTO_ACCOUNT_ID;
    if accounts.is_empty() {
        println!("No agy accounts configured ({}).", s(&snap, "root"));
        println!("Next: delegate agy account add [<id>] | delegate agy login <id> | delegate agy account import-agy-swap --dry-run");
        return Ok(0);
    }
    let age_hdr = snap["quotaAgeSeconds"]
        .as_i64()
        .map(|a| format!(", quota age: {}", format_age_compact(a)))
        .unwrap_or_default();
    println!("{}", format_delegation_selection_line(&snap));
    println!("{}", format_live_login_line(&snap));
    println!(
        "agy accounts ({} + auto, running agy: {}{age_hdr}):",
        accounts.len(),
        running
    );
    for item in &accounts {
        let mark = if !is_auto && b(item, "active") { "*" } else { " " };
        let id = s(item, "id");
        let email = s(item, "email");
        let last_used = s(item, "lastUsedAt");
        let last_str = if last_used.is_empty() { "-" } else { last_used };
        let files = item["fileCount"].as_u64().unwrap_or(0);
        let label = s(item, "label");
        let mut label_part = if label.is_empty() {
            String::new()
        } else {
            format!(" [{label}]")
        };
        if !live_slot.is_empty() && live_slot == id {
            label_part.push_str(" [主控登录]");
        }
        let t5 = n(&item["usage"]["fiveHour"], "total");
        let t7 = n(&item["usage"]["sevenDay"], "total");
        let unc = item["usage"]["fiveHour"]["uncountedRunning"].as_u64().unwrap_or(0);
        let unc_mark = if unc > 0 { "+" } else { "" };
        let usage_part = format!(
            " 5h={}{unc_mark} 7d={}",
            crate::usage::format_token_compact(t5),
            crate::usage::format_token_compact(t7),
        );
        let quota_part = if item["quota"].is_object() {
            format_quota_brief(&item["quota"])
        } else {
            let mut note_bits = Vec::new();
            if let Some(w) = item["quotaNote"]["weekly"].as_f64() {
                note_bits.push(format!("wk={w:.2}%"));
            }
            if let Some(fh) = item["quotaNote"]["fiveHour"].as_f64() {
                note_bits.push(format!("5h={fh:.2}%"));
            }
            if note_bits.is_empty() {
                String::new()
            } else {
                format!(" rem({})", note_bits.join(","))
            }
        };
        let models_part = format_model_catalog_brief(&item["modelCatalog"]);
        println!("  {mark} {id:<16} {email:<30} last_used={last_str} files={files}{usage_part}{quota_part}{models_part}{label_part}");
    }
    // Always list the virtual `auto` slot row and mark `*` when selected.
    let auto_mark = if is_auto { "*" } else { " " };
    let mut pool_bits = Vec::new();
    for pool in QuotaPool::ALL {
        let ps = &snap["autoSwitch"]["poolSummary"][pool.key()];
        let sel = s(ps, "selected");
        let tier = s(ps, "tierLabel");
        if !sel.is_empty() {
            pool_bits.push(format!("{}→{sel}({tier})", pool.short_label()));
        }
    }
    let pools_desc = if pool_bits.is_empty() {
        "按池并发均衡自动选号".to_string()
    } else {
        pool_bits.join(" ")
    };
    let auto_tail = if is_auto {
        String::new()
    } else {
        "  (执行 `use auto` 开启)".to_string()
    };
    println!("  {auto_mark} {:<16} [自动选号·并发均衡] {pools_desc}{auto_tail}", AUTO_ACCOUNT_ID);
    print_duplicate_quota_warnings(&snap);
    println!("Next: delegate agy account use <id|auto> | delegate agy login <id> | delegate agy account status --quota");
    Ok(0)
}

pub(super) fn cmd_status(args: &[String]) -> Res<i32> {
    let usage = "delegate agy account status [--quota|--quota-if-stale] [--models] [--agy-bin PATH] [--json]";
    let (pos, flags, kv) = parse_simple(
        usage,
        args,
        &["--json", "--quota", "--quota-if-stale", "--models"],
        &["--agy-bin"],
    )?;
    if !pos.is_empty() {
        return Err(unrecognized_arg(
            &pos.join(" "),
            &["--json", "--quota", "--quota-if-stale", "--models", "--agy-bin"],
            usage,
        ));
    }
    if has(&flags, "--quota") {
        refresh_all_quotas(value(&kv, "--agy-bin"))?;
    } else if has(&flags, "--quota-if-stale") {
        refresh_stale_quotas(value(&kv, "--agy-bin"), None)?;
    }
    if has(&flags, "--models") {
        let opts = ModelCatalogRefreshOptions::forced(None, None);
        refresh_model_catalogs_singleflight(value(&kv, "--agy-bin"), &opts)?;
    }
    let snap = snapshot_json();
    if has(&flags, "--json") {
        println!("{snap}");
        return Ok(0);
    }
    let accounts = snap["accounts"].as_array().cloned().unwrap_or_default();
    let running = snap["runningAgy"].as_array().cloned().unwrap_or_default();
    println!("{}", format_delegation_selection_line(&snap));
    println!("{}", format_live_login_line(&snap));
    if s(&snap, "mode") == AUTO_ACCOUNT_ID {
        println!(
            "auto 策略：默认启用多号并发负载均衡（同档低并发优先，同并发绿档 5h 差≥{:.0}% 切充裕号；续作粘原号）",
            LOAD_BALANCE_FIVE_HOUR_GAP_PCT
        );
    }
    print_duplicate_quota_warnings(&snap);
    if let Some(cur) = accounts.iter().find(|a| b(a, "active")) {
        let cur_id = s(cur, "id");
        let last_used = s(cur, "lastUsedAt");
        if !last_used.is_empty() {
            println!("last used: {last_used}");
        }
        let synced = s(cur, "lastSyncedAt");
        if !synced.is_empty() {
            println!("last synced: {synced}");
        }
        let exp = s(cur, "tokenExpiresAt");
        if !exp.is_empty() {
            println!("local token expiry: {exp}");
        }
        println!("stored files: {}", cur["fileCount"].as_u64().unwrap_or(0));
        let t1 = n(&cur["usage"]["oneHour"], "total");
        let t5 = n(&cur["usage"]["fiveHour"], "total");
        let t7 = n(&cur["usage"]["sevenDay"], "total");
        println!(
            "local usage: 1h={}  5h={}  7d={}",
            crate::usage::format_token_compact(t1),
            crate::usage::format_token_compact(t5),
            crate::usage::format_token_compact(t7),
        );
        if cur["quota"].is_object() {
            let q = &cur["quota"];
            let age = q["ageSeconds"]
                .as_i64()
                .map(format_age_compact)
                .unwrap_or_else(|| "-".to_string());
            let fetched = s(q, "fetchedAt");
            let mismatch = b(q, "identityMismatch");
            if mismatch {
                let exp = s(q, "expectedEmail");
                let obs = s(q, "observedEmail");
                let detail = match (!exp.is_empty(), !obs.is_empty()) {
                    (true, true) => format!("（期望 {exp}，实际 {obs}）"),
                    (true, false) => format!("（期望 {exp}，实际身份未知）"),
                    _ => String::new(),
                };
                println!("{cur_id} 的实时额度（agy -p /usage，{age}）");
                println!("  warning: {IDENTITY_MISMATCH_MSG}{detail}");
                if let Some(entries) = q["entries"].as_array().filter(|a| !a.is_empty()) {
                    println!("  cached prior quota ({age}, fetched {fetched}):");
                    for e in entries {
                        let pool = s(e, "pool");
                        let wlabel = s(e, "windowLabel");
                        let pct = e["remainingPct"].as_f64().unwrap_or(0.0);
                        let reset_part = match (e["resetInSeconds"].as_i64(), s(e, "resetAt")) {
                            (Some(rem), at) if !at.is_empty() => {
                                format!(" · reset in {} ({at})", format_countdown_compact(rem))
                            }
                            (_, at) if !at.is_empty() => format!(" · reset {at}"),
                            _ => String::new(),
                        };
                        println!("  - {pool} | {wlabel}: {pct:.0}%{reset_part}");
                    }
                }
            } else {
                println!("{cur_id} 的实时额度（agy -p /usage，{age}）");
                if !b(q, "ok") {
                    println!("  error: {}", s(q, "error"));
                }
                if let Some(entries) = q["entries"].as_array() {
                    for e in entries {
                        let pool = s(e, "pool");
                        let wlabel = s(e, "windowLabel");
                        let pct = e["remainingPct"].as_f64().unwrap_or(0.0);
                        let reset_part = match (e["resetInSeconds"].as_i64(), s(e, "resetAt")) {
                            (Some(rem), at) if !at.is_empty() => {
                                format!(" · reset in {} ({at})", format_countdown_compact(rem))
                            }
                            (_, at) if !at.is_empty() => format!(" · reset {at}"),
                            _ => String::new(),
                        };
                        println!("  - {pool} | {wlabel}: {pct:.0}%{reset_part}");
                    }
                }
                if let Some(unk) = q["unknownLines"].as_array() {
                    for line in unk.iter().filter_map(Value::as_str) {
                        println!("  [raw] {line}");
                    }
                }
            }
        }
        if cur["quotaEstimate"].is_object() {
            for (label, key) in [("weekly", "weekly"), ("five-hour", "fiveHour")] {
                if let Some(line) = format_cli_quota_estimate_line(label, &cur["quotaEstimate"][key]) {
                    println!("{line}");
                }
            }
        }
        if cur["quotaNote"].is_object() {
            let mut parts = Vec::new();
            if let Some(w) = cur["quotaNote"]["weekly"].as_f64() {
                parts.push(format!("weekly={w:.2}%"));
            }
            if let Some(fh) = cur["quotaNote"]["fiveHour"].as_f64() {
                parts.push(format!("five-hour={fh:.2}%"));
            }
            if !parts.is_empty() {
                let prio = if cur["quota"].is_object() {
                    "fallback; real quota takes priority"
                } else {
                    "advisory only"
                };
                println!("quota note ({prio}): {}", parts.join(", "));
            }
        }
    }
    if !accounts.is_empty() {
        println!("model catalogs:");
        for item in &accounts {
            let mark = if b(item, "active") { "*" } else { " " };
            let id = s(item, "id");
            println!("  {mark} {id}: {}", format_model_catalog_status_line(item));
        }
    }
    println!("total slots: {}", accounts.len());
    println!("running agy processes: {}", running.len());
    for p in &running {
        let pid = p["pid"].as_u64().unwrap_or(0);
        let cmd = s(p, "cmdline");
        let run_opt = p["run"].as_str().filter(|r| !r.is_empty());
        let acct_opt = p["account"].as_str().filter(|a| !a.is_empty());
        match (run_opt, acct_opt) {
            (Some(run), Some(acct)) => {
                println!("  pid={pid} (delegate run: {run}, account: {acct}) {cmd}");
            }
            (Some(run), None) => println!("  pid={pid} (delegate run: {run}) {cmd}"),
            (None, Some(acct)) => println!("  pid={pid} (account: {acct}) {cmd}"),
            (None, None) => println!("  pid={pid} {cmd}"),
        }
    }
    println!("store: {}", s(&snap, "root"));
    println!("Next: delegate agy account list --quota | delegate agy account use <id|auto> | delegate agy login <id>");
    Ok(0)
}


pub(super) fn cmd_use(args: &[String]) -> Res<i32> {
    let (pos, flags, _) = parse_simple(
        "delegate agy account use <id|auto> [--force] [--json]",
        args,
        &["--force", "--json"],
        &[],
    )?;
    if pos.len() != 1 {
        return Err("usage: delegate agy account use <id|auto> [--force] [--json]".into());
    }
    let target_id = &pos[0];
    let json_out = has(&flags, "--json");

    if target_id == AUTO_ACCOUNT_ID {
        let root = accounts_root();
        let home_dir = home();
        let _lock = acquire_accounts_lock(&root)?;
        let mut state = load_state(&root);
        let acct_count = state["accounts"].as_object().map_or(0, Map::len);
        if acct_count == 0 {
            return Err(
                "no agy account slots configured; run `delegate agy account add` or `import-agy-swap`"
                    .into(),
            );
        }
        let prev_active = state["active"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let prev_mode = if is_auto_mode_state(&state) { "auto" } else { "fixed" };
        let running = detect_running_agy_for_home(&home_dir);
        let live_label = format_live_login_label(&state, &home_dir);

        // Only switch delegation selection mode to `auto`; never touch ~/.gemini.
        state["schemaVersion"] = json!(SCHEMA_VERSION);
        state["mode"] = json!(AUTO_ACCOUNT_ID);
        save_state(&root, &state)?;

        let state_root = state_dir();
        let pool_cur = load_pool_current_in(&state_root);
        let mut pc_json = Map::new();
        for pool in QuotaPool::ALL {
            let cur = pool_cur
                .get(&pool)
                .filter(|id| state["accounts"].get(id.as_str()).is_some())
                .cloned()
                .or_else(|| prev_active.clone());
            if let Some(id) = cur {
                pc_json.insert(pool.key().to_string(), json!(id));
            }
        }
        let running_json: Vec<Value> = running.iter().map(running_agy_to_json).collect();
        if json_out {
            println!(
                "{}",
                json!({
                    "ok": true,
                    "mode": "auto",
                    "selected": "auto",
                    "previousMode": prev_mode,
                    "active": prev_active,
                    "liveLogin": live_label,
                    "poolCurrent": Value::Object(pc_json),
                    "runningAgyCount": running.len(),
                    "runningAgy": running_json,
                })
            );
        } else {
            println!("委派选号已切换为 auto（新会话按额度池自动选号，默认启用多号并发负载均衡）。");
            println!("主控登录（~/.gemini）未改动：{live_label}；要改用 `delegate agy login <id>`");
            if !running.is_empty() {
                println!(
                    "note: {} running agy process(es) and existing sessions will continue on their original account.",
                    running.len()
                );
                for p in &running {
                    println!("{}", format_running_proc_line(p));
                }
            }
        }
        return Ok(0);
    }

    validate_id(target_id)?;

    let root = accounts_root();
    let home_dir = home();
    let _lock = acquire_accounts_lock(&root)?;
    let mut state = load_state(&root);

    if state["accounts"].get(target_id).is_none() {
        return Err(format!(
            "unknown agy account slot {target_id:?}; run `delegate agy account list`"
        ));
    }
    let target_slot = slot_dir(&root, target_id);
    if !slot_has_core_token(&target_slot) {
        return Err(format!(
            "account slot {target_id:?} is missing core OAuth credential files"
        ));
    }

    let running = detect_running_agy_for_home(&home_dir);
    let prev_active = state["active"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let live_label = format_live_login_label(&state, &home_dir);

    let now = iso();
    state["schemaVersion"] = json!(SCHEMA_VERSION);
    state["active"] = json!(target_id);
    state["mode"] = json!("fixed");
    if let Some(obj) = state["accounts"][target_id].as_object_mut() {
        obj.insert("lastUsedAt".into(), json!(now));
    }
    save_state(&root, &state)?;
    // Sync all per-pool pointers to `target_id` so re-entering `use auto` starts from here.
    let _ = set_all_pool_currents_in(&state_dir(), target_id);

    let target_email = s(&state["accounts"][target_id], "email").to_string();
    let running_json: Vec<Value> = running.iter().map(running_agy_to_json).collect();
    if json_out {
        println!(
            "{}",
            json!({
                "ok": true,
                "mode": "fixed",
                "selected": target_id,
                "active": target_id,
                "email": target_email,
                "previousActive": prev_active,
                "liveLogin": live_label,
                "lastUsedAt": now,
                "runningAgyCount": running.len(),
                "runningAgy": running_json,
            })
        );
    } else {
        println!("委派选号已切换为 {target_id}（固定，{target_email}）。");
        println!("主控登录（~/.gemini）未改动：{live_label}；要改用 `delegate agy login {target_id}`");
        if !running.is_empty() {
            println!(
                "note: {} running agy process(es) and existing sessions will continue on their original account; new runs will use {target_id}.",
                running.len()
            );
            for p in &running {
                println!("{}", format_running_proc_line(p));
            }
        } else {
            println!(
                "note: running processes and existing sessions continue on their original account; new runs will use {target_id}."
            );
        }
    }
    Ok(0)
}

pub(super) fn cmd_remove(args: &[String]) -> Res<i32> {
    let (pos, flags, _) = parse_simple(
        "delegate agy account remove <id> [--force] [--json]",
        args,
        &["--force", "--json"],
        &[],
    )?;
    if pos.len() != 1 {
        return Err("usage: delegate agy account remove <id> [--force] [--json]".into());
    }
    let id = &pos[0];
    validate_id(id)?;
    let force = has(&flags, "--force");
    let json_out = has(&flags, "--json");

    let root = accounts_root();
    let _lock = acquire_accounts_lock(&root)?;
    let mut state = load_state(&root);

    if state["accounts"].get(id).is_none() {
        return Err(format!("unknown agy account slot {id:?}"));
    }
    let is_active = state["active"].as_str() == Some(id.as_str());
    if is_active && !force {
        return Err(format!(
            "cannot remove active account {id:?}; switch to another account first or pass --force"
        ));
    }

    let sdir = slot_dir(&root, id);
    if sdir.exists() {
        fs::remove_dir_all(&sdir).map_err(|e| format!("remove {}: {e}", sdir.display()))?;
    }
    if let Some(map) = state["accounts"].as_object_mut() {
        map.remove(id);
    }
    if is_active {
        state["active"] = Value::Null;
    }
    if state["accounts"].as_object().is_none_or(Map::is_empty) {
        state["mode"] = json!("fixed");
    }
    save_state(&root, &state)?;
    let _ = clear_pool_current_slot_in(&state_dir(), id);

    if json_out {
        println!(
            "{}",
            json!({
                "ok": true,
                "removed": id,
                "wasActive": is_active,
            })
        );
    } else {
        println!("removed agy account slot {id} (live ~/.gemini files untouched).");
    }
    Ok(0)
}


fn parse_pct_flag(raw: &str, flag: &str) -> Res<f64> {
    let trimmed = raw.trim().trim_end_matches('%');
    let v = trimmed
        .parse::<f64>()
        .map_err(|_| format!("{flag} must be a percentage in 0..=100, got {raw:?}"))?;
    if !v.is_finite() || !(0.0..=100.0).contains(&v) {
        return Err(format!("{flag} must be in 0..=100, got {raw:?}"));
    }
    Ok((v * 100.0).round() / 100.0)
}

pub(super) fn cmd_note(args: &[String]) -> Res<i32> {
    let (pos, flags, kv) = parse_simple(
        "delegate agy account note <id> [--weekly PCT] [--five-hour PCT] [--clear] [--json]",
        args,
        &["--clear", "--json"],
        &["--weekly", "--five-hour"],
    )?;
    if pos.len() != 1 {
        return Err(
            "usage: delegate agy account note <id> [--weekly PCT] [--five-hour PCT] [--clear] [--json]"
                .into(),
        );
    }
    let id = &pos[0];
    validate_id(id)?;
    let clear = has(&flags, "--clear");
    let json_out = has(&flags, "--json");
    let weekly = match value(&kv, "--weekly") {
        Some(raw) => Some(parse_pct_flag(raw, "--weekly")?),
        None => None,
    };
    let five_hour = match value(&kv, "--five-hour") {
        Some(raw) => Some(parse_pct_flag(raw, "--five-hour")?),
        None => None,
    };
    if !clear && weekly.is_none() && five_hour.is_none() {
        return Err("provide at least one of --weekly <PCT>, --five-hour <PCT>, or --clear".into());
    }

    let root = accounts_root();
    let _lock = acquire_accounts_lock(&root)?;
    let mut state = load_state(&root);
    if state["accounts"].get(id).is_none() {
        return Err(format!(
            "unknown agy account slot {id:?}; run `delegate agy account list`"
        ));
    }

    let now = iso();
    let now_ep = epoch() as i64;
    if let Some(obj) = state["accounts"][id].as_object_mut() {
        if clear {
            obj.remove("quotaNotes");
        } else {
            let mut notes = obj
                .get("quotaNotes")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut entry = json!({
                "at": now,
                "epoch": now_ep,
            });
            if let Some(w) = weekly {
                entry["weekly"] = json!(w);
            }
            if let Some(fh) = five_hour {
                entry["fiveHour"] = json!(fh);
            }
            notes.push(entry);
            obj.insert("quotaNotes".into(), Value::Array(notes));
        }
    }
    state["schemaVersion"] = json!(SCHEMA_VERSION);
    save_state(&root, &state)?;
    drop(_lock);

    let snap = snapshot_json();
    let acct_view = snap["accounts"]
        .as_array()
        .and_then(|arr| arr.iter().find(|a| s(a, "id") == id))
        .cloned()
        .unwrap_or(Value::Null);

    if json_out {
        println!(
            "{}",
            json!({
                "ok": true,
                "id": id,
                "cleared": clear,
                "quotaNote": acct_view["quotaNote"],
                "quotaEstimate": acct_view["quotaEstimate"],
                "usage": acct_view["usage"],
            })
        );
        return Ok(0);
    }

    if clear {
        println!("cleared quota snapshots for agy account slot {id}.");
        return Ok(0);
    }

    let mut parts = Vec::new();
    if let Some(w) = weekly {
        parts.push(format!("weekly={w:.2}%"));
    }
    if let Some(fh) = five_hour {
        parts.push(format!("five-hour={fh:.2}%"));
    }
    println!(
        "recorded quota snapshot for {id}: {} @ {now} (advisory only; no automatic switching).",
        parts.join(", ")
    );
    for (label, key) in [("weekly", "weekly"), ("five-hour", "fiveHour")] {
        if let Some(line) = format_cli_quota_estimate_line(label, &acct_view["quotaEstimate"][key]) {
            println!("{line}");
        }
    }
    println!("Next: delegate agy account status | delegate usage --account {id}");
    Ok(0)
}


pub(super) fn cmd_pick(args: &[String]) -> Res<i32> {
    let usage = "delegate agy account pick [--model <alias>] [--thinking <level>] [--json]";
    let (pos, flags, kv) =
        parse_simple(usage, args, &["--json"], &["--model", "--thinking"])?;
    if !pos.is_empty() {
        return Err(unrecognized_arg(
            &pos.join(" "),
            &["--json", "--model", "--thinking"],
            usage,
        ));
    }
    let json_out = has(&flags, "--json");
    let model_input = value(&kv, "--model");
    let cli_thinking = value(&kv, "--thinking").map(str::trim).filter(|t| !t.is_empty());
    if let Some(lvl) = cli_thinking {
        crate::models::validate_thinking(lvl)?;
    }
    let (resolved_model, alias_thinking) = match model_input {
        Some(raw) => {
            let (m, t) = resolve_pick_model_alias(raw);
            (Some(m), t)
        }
        None => (None, None),
    };
    let env_thinking = {
        let v = setting("THINKING", "");
        (!v.trim().is_empty()).then(|| v.trim().to_string())
    };
    let resolved_thinking: Option<String> = cli_thinking
        .map(str::to_string)
        .or(env_thinking)
        .or(alias_thinking);

    let root = accounts_root();
    let state_root = state_dir();
    let state = load_state(&root);
    let quota_cache = load_quota_cache_in(&state_root);
    let pool_cur = load_pool_current_in(&state_root);
    let active_runs = crate::launch::machine_runs(&state_root);
    let running = count_running_writers_in(&active_runs, None);
    let running_totals = count_running_totals_in(&active_runs, None);
    let cfg = load_agy_auto_switch_config();
    let now_ep = epoch() as i64;

    let report = build_pick_report_with_totals_in(
        &root,
        &state,
        &quota_cache,
        &pool_cur,
        &running,
        &running_totals,
        model_input,
        resolved_model.as_deref(),
        resolved_thinking.as_deref(),
        &cfg,
        now_ep,
    );

    if json_out {
        println!("{report}");
        return Ok(0);
    }

    let is_auto = s(&report, "mode") == AUTO_ACCOUNT_ID;
    let active = report["active"].as_str().unwrap_or("none");
    let status_lbl = if is_auto {
        format!(
            "auto（多号并发负载均衡 · 5h≥{:.0}% 7d≥{:.0}% · {}m · 预扣{:.0}%/写手 · 5h差≥{:.0}%均衡）",
            cfg.five_hour_min_pct,
            cfg.weekly_min_pct,
            cfg.refresh_minutes,
            cfg.per_run_reserve_pct,
            LOAD_BALANCE_FIVE_HOUR_GAP_PCT,
        )
    } else {
        format!("固定号（{active}；执行 `delegate agy account use auto` 开启自动选号）")
    };
    let cache_at = s(&report, "quotaUpdatedAt");
    let cache_age = report["quotaAgeSeconds"]
        .as_i64()
        .map(format_age_compact)
        .unwrap_or_else(|| "无缓存".to_string());
    let cache_info = if cache_at.is_empty() {
        "无缓存".to_string()
    } else {
        format!("{cache_at}（{cache_age}）")
    };
    println!(
        "{}",
        format_pick_header_line(is_auto, &status_lbl, active, &cache_info)
    );

    if let Some(raw_m) = model_input {
        let sel = report["selected"].as_str().unwrap_or("none");
        let pool_str = report["pool"].as_str().unwrap_or("unknown");
        let reason = s(&report, "reason");
        let res_m = s(&report, "resolvedModel");
        let model_lbl = if res_m != raw_m && !res_m.is_empty() {
            format!("{raw_m} -> {res_m}")
        } else {
            raw_m.to_string()
        };
        println!("新会话选号 [{model_lbl} · 池:{pool_str}]：{sel}（{reason}）");
    } else {
        for pool in QuotaPool::ALL {
            let p = &report["picks"][pool.key()];
            let sel = p["selected"].as_str().unwrap_or("none");
            let reason = s(p, "reason");
            println!("新会话选号 [{}]：{sel}（{reason}）", pool.short_label());
        }
    }

    if let Some(accounts) = report["accounts"].as_array() {
        if accounts.is_empty() {
            println!("  （未配置 agy 账号槽位）");
        } else {
            for acct in accounts {
                let id = s(acct, "id");
                let mark = if !is_auto && b(acct, "active") { "*" } else { " " };
                let health_tag = if b(acct, "healthy") {
                    String::new()
                } else {
                    format!(" [不可用:{}]", s(acct, "unhealthyReason"))
                };
                let fetched = s(acct, "fetchedAt");
                let age = acct["ageSeconds"]
                    .as_i64()
                    .map(format_age_compact)
                    .unwrap_or_else(|| "无缓存".to_string());
                let g_cell = format_pick_pool_eval_cell(&acct["pools"]["gemini"]);
                let c_cell = format_pick_pool_eval_cell(&acct["pools"]["claude_gpt"]);
                let rt = acct["runningTotal"].as_u64().unwrap_or(0);
                let rt_part = if rt > 0 {
                    format!("  在跑:{rt}")
                } else {
                    String::new()
                };
                let ts_part = if fetched.is_empty() {
                    "缓存:无".to_string()
                } else {
                    format!("缓存:{fetched}({age})")
                };
                println!(
                    "  {mark} {id:<14} Gemini={g_cell}  Claude/GPT={c_cell}{rt_part}  {ts_part}{health_tag}"
                );
            }
        }
    }
    Ok(0)
}

fn print_account_help() {
    println!(
        "Usage: delegate agy login [<id>] [--reauth] [--force] [--cancel-pending] [--apply-pending] [--label TEXT] [--agy-bin PATH] [--json] [-- <agy-args>...]\n\
         \x20      delegate agy account <subcommand> [options]\n\
         \x20      delegate agy quota-rate ack [<id>|--all] [--json]\n\n\
         Manage local Antigravity CLI (agy) accounts (~/.config/delegate/agy-accounts/).\n\
         Local ~/.gemini login (`agy login`) and delegate account selection (`agy account use`) are completely separate.\n\
         Real quota uses `agy -p /usage </dev/null` only (no internal HTTP APIs).\n\n\
         Subcommands:\n\
         \x20 login [<id>] [--reauth] [--force] [--cancel-pending] [--apply-pending] [--label TEXT] [--agy-bin PATH] [--json]\n\
         \x20                                      Switch local ~/.gemini login (without <id>, list slots & highlight local/delegate);\n\
         \x20                                      while bare agy runs without --force, schedules pending switch for next agy launch (--cancel-pending / --apply-pending)\n\
         \x20 account list [--quota|--quota-if-stale] [--models] [--agy-bin PATH] [--json]\n\
         \x20                                      List saved account slots, delegate selection, local login, 5h/7d usage, quota & model catalogs\n\
         \x20 account status [--quota|--quota-if-stale] [--models] [--agy-bin PATH] [--json]\n\
         \x20                                      Show delegate selection, local login, quota, model catalogs, usage, running agy\n\
         \x20 account pick [--model ALIAS] [--thinking LEVEL] [--json]\n\
         \x20                                      Read-only dry-run: show which account a new session would pick from cache\n\
         \x20 account add [<id>] [--label TEXT] [--overwrite] [--agy-bin PATH] [-- <agy-args>...]\n\
         \x20                                      Run interactive agy login in a temp HOME and add to pool (touches neither ~/.gemini nor delegate selection)\n\
         \x20 account use <id|auto> [--force] [--json]\n\
         \x20                                      Change delegate selection only (accounts.json active/mode); never modifies ~/.gemini\n\
         \x20 account note <id> [--weekly PCT] [--five-hour PCT] [--clear] [--json]\n\
         \x20                                      Record manual remaining-% snapshot (fallback when real quota absent)\n\
         \x20 account remove <id> [--force] [--json]\n\
         \x20                                      Delete a saved account slot (alias: rm)\n\
         \x20 account import-agy-swap [--dry-run] [--source DIR] [--overwrite] [--json]\n\
         \x20                                      Import accounts from ~/.gemini/agy-swap without printing tokens\n\
         \x20 account restore-entry [--dry-run] [--mode wrapper|symlink] [--entry PATH] [--real-bin PATH] [--force] [--json]\n\
         \x20                                      Replace agy-swap wrapper with direct exec wrapper or symlink\n\
         \x20 quota-rate ack [<id>|--all] [--json]\n\
         \x20                                      Acknowledge current quota rate shift(s); re-shows if 24h rate changes >1.5x again"
    );
}

fn find_subcommand<'a>(table: &'a [SubcommandEntry], name: &str) -> Option<&'a SubcommandEntry> {
    table
        .iter()
        .find(|e| e.name == name || e.aliases.contains(&name))
}

pub(super) fn cmd_login_dispatch(sub_args: &[String]) -> Res<i32> {
    if sub_args
        .first()
        .is_some_and(|a| matches!(a.as_str(), "-h" | "--help" | "help"))
    {
        print_account_help();
        return Ok(0);
    }
    cmd_login(sub_args)
}

pub(super) fn cmd_account_dispatch(rest: &[String]) -> Res<i32> {
    let Some(sub) = rest.first().map(String::as_str) else {
        return cmd_list(&[]);
    };
    if matches!(sub, "-h" | "--help" | "help") {
        print_account_help();
        return Ok(0);
    }
    let Some(entry) = find_subcommand(AGY_ACCOUNT_DISPATCH, sub) else {
        return Err(format!(
            "unknown `delegate agy account` subcommand {sub:?} (try --help)"
        ));
    };
    let sub_args = &rest[1..];
    if sub_args
        .first()
        .is_some_and(|a| matches!(a.as_str(), "-h" | "--help"))
    {
        print_account_help();
        return Ok(0);
    }
    (entry.handler)(sub_args)
}

pub fn command(args: &[String]) -> Res<i32> {
    let Some(first) = args.first().map(String::as_str) else {
        print_account_help();
        return Ok(0);
    };
    if matches!(first, "-h" | "--help" | "help") {
        print_account_help();
        return Ok(0);
    }
    let Some(entry) = find_subcommand(AGY_DISPATCH, first) else {
        let expected: Vec<&str> = AGY_DISPATCH.iter().map(|e| e.name).collect();
        return Err(format!(
            "unknown agy subcommand {first:?} (expected: {})",
            expected.join(", ")
        ));
    };
    (entry.handler)(&args[1..])
}

