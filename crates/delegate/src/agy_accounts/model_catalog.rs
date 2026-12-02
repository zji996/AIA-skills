use super::*;

pub(super) const MODEL_CATALOG_TTL_SECS: i64 = 8 * 3600;
const MODEL_CATALOG_FAILURE_BACKOFF_SECS: i64 = 5 * 60;

pub(super) fn copy_preserved_model_catalog(prev_acct: &Value, acct_doc: &mut Value) {
    for key in [
        "modelCatalog",
        "availableModels",
        "unsupportedModels",
        "modelCatalogUpdatedAt",
        "modelCatalogUpdatedEpoch",
        "modelCatalogAgyVersion",
        "modelCatalogLastAttemptEpoch",
        "modelCatalogLastAttemptAgyVersion",
        "modelCatalogLastError",
        "modelCatalogInvalidatedEpoch",
    ] {
        if let Some(v) = prev_acct.get(key).filter(|v| !v.is_null()) {
            acct_doc[key] = v.clone();
        }
    }
}

/// One model row returned by `agy models` (`<id>\t<Display Name>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyModelEntry {
    pub id: String,
    pub name: String,
}

/// Parse stdout of `agy models` (two columns: `<model-id>\t<Display Name>`, or 2+ spaces).
/// Ignores blank lines, ANSI escapes, and non-two-column lines (such as JSON event output or errors).
pub fn parse_agy_models_output(raw: &str) -> Vec<AgyModelEntry> {
    let mut out: Vec<AgyModelEntry> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for line in raw.lines() {
        let clean = strip_ansi(line);
        let trimmed = clean.trim();
        if trimmed.is_empty() {
            continue;
        }
        let pair = if let Some((l, r)) = trimmed.split_once('\t') {
            Some((l.trim(), r.trim()))
        } else if let Some((l, r)) = trimmed.split_once("  ") {
            Some((l.trim(), r.trim()))
        } else {
            None
        };
        let Some((id_raw, name_raw)) = pair else {
            continue;
        };
        if id_raw.is_empty()
            || name_raw.is_empty()
            || id_raw.chars().any(char::is_whitespace)
            || id_raw.starts_with(['{', '[', '"', '\''])
        {
            continue;
        }
        let norm = normalize_agy_model_key(id_raw);
        if norm.is_empty() {
            continue;
        }
        if seen.insert(norm) {
            out.push(AgyModelEntry {
                id: id_raw.to_string(),
                name: name_raw.to_string(),
            });
        }
    }
    out
}

#[derive(Debug)]
pub(super) struct SlotModelsFetch {
    pub(super) id: String,
    pub(super) ok: bool,
    pub(super) identity_mismatch: bool,
    pub(super) error: Option<String>,
    pub(super) models: Vec<AgyModelEntry>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) refreshed_creds: usize,
}

impl SlotModelsFetch {
    pub(super) fn error_result(id: &str, err: String) -> Self {
        Self {
            id: id.to_string(),
            ok: false,
            identity_mismatch: false,
            error: Some(err),
            models: Vec::new(),
            refreshed_creds: 0,
        }
    }

    pub(super) fn mismatch_result(id: &str, expected_email: &str, observed_email: &str) -> Self {
        let detail = match (!expected_email.is_empty(), !observed_email.is_empty()) {
            (true, true) => format!("{IDENTITY_MISMATCH_MSG}（期望 {expected_email}，实际 {observed_email}）"),
            (true, false) => format!("{IDENTITY_MISMATCH_MSG}（期望 {expected_email}，实际身份未知）"),
            _ => IDENTITY_MISMATCH_MSG.to_string(),
        };
        Self {
            id: id.to_string(),
            ok: false,
            identity_mismatch: true,
            error: Some(detail),
            models: Vec::new(),
            refreshed_creds: 0,
        }
    }
}

/// Run `agy models </dev/null` for a single account slot in a clean isolated `0700` `TempHome`
/// (copying only slot credentials and `KEYRING_MARKERS`, with zero symlinks to real HOME).
/// Uses the resolved real `agy` binary directly (avoiding `~/.local/bin/agy` shell wrappers).
/// If `agy models` refreshes OAuth tokens, verifies identity and merges back to the slot under
/// W291 writeback rules.
pub(super) fn fetch_models_for_slot(
    agy_bin: &Path,
    real_home: &Path,
    root: &Path,
    id: &str,
    expected_email_in: &str,
    timeout_secs: u64,
) -> SlotModelsFetch {
    let sdir = slot_dir(root, id);
    let expected_email = {
        let trimmed = expected_email_in.trim();
        if !trimmed.is_empty() {
            trimmed.to_string()
        } else {
            slot_email(&sdir).unwrap_or_default()
        }
    };
    if !slot_has_core_token(&sdir) {
        return SlotModelsFetch::error_result(
            id,
            "slot missing core OAuth credentials".to_string(),
        );
    }
    let start_login_gen = slot_login_gen(&load_state(root), id);

    let temp_home = match TempHome::create() {
        Ok(t) => t,
        Err(err) => return SlotModelsFetch::error_result(id, err),
    };
    seed_keyring_markers(real_home, &temp_home.path);
    if let Err(err) = install_slot_to_home(&sdir, &temp_home.path) {
        return SlotModelsFetch::error_result(id, err);
    }

    let pre_cred_emails = collect_home_cred_emails(&temp_home.path);
    if !expected_email.is_empty() {
        for (_, actual) in &pre_cred_emails {
            if !actual.eq_ignore_ascii_case(&expected_email) {
                return SlotModelsFetch::mismatch_result(id, &expected_email, actual);
            }
        }
    }

    let mut before: BTreeMap<&'static str, Option<Vec<u8>>> = BTreeMap::new();
    for cf in CRED_FILES {
        let p = temp_home.path.join(cf.home_rel);
        let bytes = fs::read(&p).ok();
        before.insert(cf.slot_name, bytes);
    }

    let run_res = run_agy_models_cmd(agy_bin, &temp_home.path, real_home, true, timeout_secs);
    let (stdout, stderr) = match run_res {
        Ok(pair) => pair,
        Err(err) => {
            drop(temp_home);
            return SlotModelsFetch::error_result(id, err);
        }
    };

    let post_cred_emails = collect_home_cred_emails(&temp_home.path);
    let mut output_emails = extract_identity_emails_from_output(&stdout);
    for e in extract_identity_emails_from_output(&stderr) {
        push_unique_email_ci(&mut output_emails, &e);
    }
    let log_emails = extract_identity_emails_from_agy_logs(&temp_home.path);
    if let Err(observed) =
        verify_slot_identity(&expected_email, &post_cred_emails, &output_emails, &log_emails)
    {
        drop(temp_home);
        return SlotModelsFetch::mismatch_result(id, &expected_email, &observed);
    }

    let mut refreshed: Vec<(&CredFile, Vec<u8>)> = Vec::new();
    for cf in CRED_FILES {
        let p = temp_home.path.join(cf.home_rel);
        if let Ok(after_bytes) = fs::read(&p) {
            if !after_bytes.is_empty()
                && before.get(cf.slot_name).and_then(Option::as_ref) != Some(&after_bytes)
                && cred_file_valid_for_email(cf, &after_bytes, &expected_email)
            {
                refreshed.push((cf, after_bytes));
            }
        }
    }

    let mut refreshed_creds = 0usize;
    if !refreshed.is_empty() {
        if let Ok(_lock) = acquire_accounts_lock(root) {
            let mut st = load_state(root);
            if st["accounts"].get(id).is_some() && slot_login_gen(&st, id) == start_login_gen {
                let _ = ensure_dir_mode(&sdir, 0o700);
                for (cf, bytes) in &refreshed {
                    let dst = sdir.join(cf.slot_name);
                    if let Some(merged) =
                        prepare_slot_file_writeback(cf, &dst, bytes, &expected_email)
                    {
                        if write_secret_0600(&dst, &merged, true).is_ok() {
                            refreshed_creds += 1;
                        }
                    }
                }
                if refreshed_creds > 0 {
                    if let Some(obj) = st["accounts"][id].as_object_mut() {
                        obj.insert("lastSyncedAt".into(), json!(iso()));
                    }
                    let _ = save_state(root, &st);
                }
            }
        }
    }

    drop(temp_home);

    let models = parse_agy_models_output(&stdout);
    if models.is_empty() {
        return SlotModelsFetch::error_result(
            id,
            "agy models returned no recognizable models".to_string(),
        );
    }

    SlotModelsFetch {
        id: id.to_string(),
        ok: true,
        identity_mismatch: false,
        error: None,
        models,
        refreshed_creds,
    }
}

pub(super) struct ModelCatalogRefreshLockGuard {
    pub(super) file: File,
}

impl Drop for ModelCatalogRefreshLockGuard {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

fn acquire_model_catalog_refresh_lock(
    state_root: &Path,
    timeout: Duration,
) -> Option<ModelCatalogRefreshLockGuard> {
    let _ = fs::create_dir_all(state_root);
    let path = state_root.join("agy-model-catalog-refresh.lock");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(&path)
        .ok()?;
    let deadline = Instant::now() + timeout;
    loop {
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Some(ModelCatalogRefreshLockGuard { file });
        }
        if timeout.is_zero() || Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SlotCatalogFreshness {
    Ineligible,
    Missing,
    VersionChanged,
    Stale,
    Fresh,
}

fn acct_has_model_catalog(acct: &Value) -> bool {
    if let Some(arr) = acct["modelCatalog"].as_array() {
        if arr.iter().any(|e| {
            !normalize_agy_model_key(s(e, "id")).is_empty()
                || !normalize_agy_model_key(s(e, "name")).is_empty()
        }) {
            return true;
        }
    }
    if let Some(arr) = acct["availableModels"].as_array() {
        if arr
            .iter()
            .filter_map(Value::as_str)
            .any(|m| !normalize_agy_model_key(m).is_empty())
        {
            return true;
        }
    }
    false
}

fn slot_model_catalog_freshness(
    root: &Path,
    cache: &Value,
    id: &str,
    agy_version: Option<&str>,
    now_ep: i64,
) -> SlotCatalogFreshness {
    if !slot_has_core_token(&slot_dir(root, id)) {
        return SlotCatalogFreshness::Ineligible;
    }
    let acct = &cache["accounts"][id];
    let has_catalog = acct_has_model_catalog(acct);
    if !has_catalog {
        return SlotCatalogFreshness::Missing;
    }
    let updated_ep = acct["modelCatalogUpdatedEpoch"].as_i64().unwrap_or(0);
    let invalidated_ep = acct["modelCatalogInvalidatedEpoch"].as_i64().unwrap_or(0);
    if invalidated_ep > 0 && invalidated_ep >= updated_ep {
        return SlotCatalogFreshness::VersionChanged;
    }
    let cur_ver = agy_version.map(str::trim).filter(|v| !v.is_empty());
    let cached_ver = s(acct, "modelCatalogAgyVersion").trim();
    if matches!(cur_ver, Some(cv) if !cached_ver.is_empty() && cached_ver != cv) {
        return SlotCatalogFreshness::VersionChanged;
    }
    if updated_ep > 0 && now_ep > 0 && now_ep - updated_ep >= MODEL_CATALOG_TTL_SECS {
        return SlotCatalogFreshness::Stale;
    }
    SlotCatalogFreshness::Fresh
}

fn slot_model_catalog_in_backoff(
    acct: &Value,
    agy_version: Option<&str>,
    now_ep: i64,
    failure_backoff_secs: i64,
) -> bool {
    if failure_backoff_secs <= 0 {
        return false;
    }
    let last_err = s(acct, "modelCatalogLastError").trim();
    let last_attempt_ep = acct["modelCatalogLastAttemptEpoch"].as_i64().unwrap_or(0);
    if last_err.is_empty() || last_attempt_ep <= 0 || now_ep <= 0 {
        return false;
    }
    // An `agy` version upgrade after a failed attempt bypasses failure backoff immediately.
    let cur_ver = agy_version.map(str::trim).filter(|v| !v.is_empty());
    let last_ver = s(acct, "modelCatalogLastAttemptAgyVersion").trim();
    if matches!(cur_ver, Some(cv) if !last_ver.is_empty() && last_ver != cv) {
        return false;
    }
    now_ep - last_attempt_ep < failure_backoff_secs
}

#[derive(Debug, Clone)]
pub struct ModelCatalogRefreshOptions {
    pub force: bool,
    pub include_stale: bool,
    pub failure_backoff_secs: i64,
    pub lock_wait_timeout: Duration,
    pub slot_filter: Option<Vec<String>>,
    pub missing_model_hint: Option<String>,
}

impl ModelCatalogRefreshOptions {
    pub fn sync_missing_or_version_changed() -> Self {
        Self {
            force: false,
            include_stale: false,
            failure_backoff_secs: MODEL_CATALOG_FAILURE_BACKOFF_SECS,
            lock_wait_timeout: Duration::from_secs(20),
            slot_filter: None,
            missing_model_hint: None,
        }
    }

    pub fn background_stale() -> Self {
        Self {
            force: false,
            include_stale: true,
            failure_backoff_secs: MODEL_CATALOG_FAILURE_BACKOFF_SECS,
            lock_wait_timeout: Duration::ZERO,
            slot_filter: None,
            missing_model_hint: None,
        }
    }

    pub fn forced(slot_filter: Option<Vec<String>>, missing_model_hint: Option<String>) -> Self {
        Self {
            force: true,
            include_stale: true,
            failure_backoff_secs: 0,
            lock_wait_timeout: Duration::from_secs(25),
            slot_filter,
            missing_model_hint,
        }
    }
}

fn slot_needs_model_catalog_refresh(
    root: &Path,
    cache: &Value,
    id: &str,
    agy_version: Option<&str>,
    now_ep: i64,
    opts: &ModelCatalogRefreshOptions,
) -> bool {
    let freshness = slot_model_catalog_freshness(root, cache, id, agy_version, now_ep);
    if freshness == SlotCatalogFreshness::Ineligible {
        return false;
    }
    if opts.force {
        return true;
    }
    let acct = &cache["accounts"][id];
    if slot_model_catalog_in_backoff(acct, agy_version, now_ep, opts.failure_backoff_secs) {
        return false;
    }
    match freshness {
        SlotCatalogFreshness::Missing | SlotCatalogFreshness::VersionChanged => true,
        SlotCatalogFreshness::Stale => opts.include_stale,
        SlotCatalogFreshness::Fresh | SlotCatalogFreshness::Ineligible => false,
    }
}

fn ensure_acct_cache_entry<'a>(cache: &'a mut Value, account_id: &str) -> &'a mut Value {
    if !cache["accounts"].is_object() {
        cache["accounts"] = json!({});
    }
    cache["accounts"]
        .as_object_mut()
        .unwrap()
        .entry(account_id.to_string())
        .or_insert_with(|| {
            json!({
                "fetchedAt": "",
                "fetchedEpoch": 0,
                "ok": true,
                "entries": [],
                "unknownLines": [],
                "refreshedCreds": 0,
                "history": [],
            })
        })
}

pub(super) fn apply_model_catalog_success_to_acct(
    acct: &mut Value,
    models: &[AgyModelEntry],
    agy_version: Option<&str>,
    missing_model_hint: Option<&str>,
    now_ep: i64,
) {
    let now_iso = format_epoch(now_ep, false, "%Y-%m-%dT%H:%M:%SZ");
    let catalog_json: Vec<Value> = models
        .iter()
        .map(|m| json!({"id": m.id, "name": m.name}))
        .collect();
    let mut avail_norm: Vec<String> = models
        .iter()
        .map(|m| normalize_agy_model_key(&m.id))
        .filter(|k| !k.is_empty())
        .collect();
    avail_norm.sort();
    avail_norm.dedup();

    acct["modelCatalog"] = Value::Array(catalog_json);
    acct["availableModels"] = json!(avail_norm);
    acct["modelCatalogUpdatedAt"] = json!(now_iso);
    acct["modelCatalogUpdatedEpoch"] = json!(now_ep);
    acct["modelCatalogLastAttemptEpoch"] = json!(now_ep);
    if let Some(ver) = agy_version.map(str::trim).filter(|v| !v.is_empty()) {
        acct["modelCatalogAgyVersion"] = json!(ver);
    }
    if let Some(obj) = acct.as_object_mut() {
        obj.remove("modelCatalogLastError");
        obj.remove("modelCatalogInvalidatedEpoch");
        obj.remove("modelCatalogLastAttemptAgyVersion");
    }

    // A fresh catalog replaces prior unsupported hints unless `agy` rejected a model that
    // still appeared in `agy models` (keep it in `unsupportedModels` so we do not loop).
    let missing_norm = missing_model_hint
        .map(normalize_agy_model_key)
        .unwrap_or_default();
    if !missing_norm.is_empty() && avail_norm.iter().any(|k| k == &missing_norm) {
        acct["unsupportedModels"] = json!([missing_norm]);
    } else if let Some(obj) = acct.as_object_mut() {
        obj.remove("unsupportedModels");
    }
}

fn apply_model_catalog_failure_to_acct(
    acct: &mut Value,
    err_msg: &str,
    agy_version: Option<&str>,
    missing_model_hint: Option<&str>,
    now_ep: i64,
) {
    // Preserve prior `modelCatalog` / `availableModels` / `modelCatalogUpdatedEpoch` (degrade
    // cleanly to old catalog while recording failure diagnostic).
    acct["modelCatalogLastAttemptEpoch"] = json!(now_ep);
    acct["modelCatalogLastError"] = json!(clip(err_msg.trim(), 240));
    if let Some(ver) = agy_version.map(str::trim).filter(|v| !v.is_empty()) {
        acct["modelCatalogLastAttemptAgyVersion"] = json!(ver);
    }
    let missing_norm = missing_model_hint
        .map(normalize_agy_model_key)
        .unwrap_or_default();
    if !missing_norm.is_empty() {
        let mut unsup: Vec<String> = acct["unsupportedModels"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(normalize_agy_model_key)
                    .filter(|m| !m.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        if !unsup.iter().any(|m| m == &missing_norm) {
            unsup.push(missing_norm);
        }
        unsup.sort();
        unsup.dedup();
        acct["unsupportedModels"] = json!(unsup);
    }
}

/// Core testable singleflight model-catalog refresh:
/// - Skips lock & subprocesses if no target slot needs refresh.
/// - Serializes concurrent callers via `<state>/agy-model-catalog-refresh.lock` with double-check.
/// - Never holds `locks::acquire_state` while running `agy models` subprocesses.
/// - Preserves prior catalog on failure (recording `modelCatalogLastError` + `modelCatalogLastAttemptEpoch`).
fn refresh_model_catalogs_singleflight_in<F, N>(
    root: &Path,
    state_root: &Path,
    agy_version: Option<&str>,
    opts: &ModelCatalogRefreshOptions,
    now_fn: N,
    fetch_fn: F,
) -> Res<Value>
where
    F: Fn(&str, &str) -> SlotModelsFetch + Sync,
    N: Fn() -> i64 + Sync,
{
    let state = load_state(root);
    let mut all_targets: Vec<(String, String)> = Vec::new();
    if let Some(map) = state["accounts"].as_object() {
        let mut keys: Vec<&String> = map.keys().collect();
        keys.sort();
        for id in keys {
            if let Some(ref filter) = opts.slot_filter {
                if !filter.iter().any(|f| f == id) {
                    continue;
                }
            }
            let email = s(&map[id], "email").to_string();
            all_targets.push((id.clone(), email));
        }
    }
    if all_targets.is_empty() {
        return Ok(load_quota_cache_in(state_root));
    }

    let pre_cache = load_quota_cache_in(state_root);
    let pre_now = now_fn();
    if !opts.force
        && !all_targets.iter().any(|(id, _)| {
            slot_needs_model_catalog_refresh(root, &pre_cache, id, agy_version, pre_now, opts)
        })
    {
        return Ok(pre_cache);
    }

    let Some(_refresh_guard) =
        acquire_model_catalog_refresh_lock(state_root, opts.lock_wait_timeout)
    else {
        return Ok(load_quota_cache_in(state_root));
    };

    let mid_cache = load_quota_cache_in(state_root);
    let mid_now = now_fn();
    let targets: Vec<(String, String)> = all_targets
        .into_iter()
        .filter(|(id, _)| {
            slot_needs_model_catalog_refresh(root, &mid_cache, id, agy_version, mid_now, opts)
        })
        .collect();
    if targets.is_empty() {
        return Ok(mid_cache);
    }

    let mut results: Vec<SlotModelsFetch> = Vec::with_capacity(targets.len());
    thread::scope(|sc| {
        let handles: Vec<_> = targets
            .iter()
            .map(|(id, email)| {
                let id_str = id.as_str();
                let email_str = email.as_str();
                let fetch_ref = &fetch_fn;
                sc.spawn(move || fetch_ref(id_str, email_str))
            })
            .collect();
        for h in handles {
            if let Ok(r) = h.join() {
                results.push(r);
            }
        }
    });

    let now_ep = now_fn();
    let _lock = crate::locks::acquire_state(state_root).ok();
    let mut cache = load_quota_cache_in(state_root);
    cache["schemaVersion"] = json!(QUOTA_CACHE_SCHEMA_VERSION);
    for res in results {
        let acct = ensure_acct_cache_entry(&mut cache, &res.id);
        if res.ok && !res.identity_mismatch && !res.models.is_empty() {
            apply_model_catalog_success_to_acct(
                acct,
                &res.models,
                agy_version,
                opts.missing_model_hint.as_deref(),
                now_ep,
            );
        } else {
            let err_msg = res
                .error
                .as_deref()
                .unwrap_or("agy models refresh failed");
            apply_model_catalog_failure_to_acct(
                acct,
                err_msg,
                agy_version,
                opts.missing_model_hint.as_deref(),
                now_ep,
            );
        }
    }
    save_quota_cache_in(state_root, &cache)?;
    Ok(cache)
}

pub fn refresh_model_catalogs_singleflight(
    agy_bin_opt: Option<&str>,
    opts: &ModelCatalogRefreshOptions,
) -> Res<Value> {
    let root = accounts_root();
    let state_root = state_dir();
    let explicit_bin = agy_bin_opt
        .filter(|s| !s.trim().is_empty())
        .map(|p| resolve_agy_bin(Some(p)))
        .transpose()?;
    let agy_version = match explicit_bin.as_deref() {
        Some(bin) => crate::agy::cached_version_for_bin(bin),
        None => crate::agy::cached_version(),
    };
    if !opts.force {
        let pre_cache = load_quota_cache_in(&state_root);
        let state = load_state(&root);
        let now_ep = epoch() as i64;
        let any_needed = state["accounts"]
            .as_object()
            .into_iter()
            .flat_map(|m| m.keys())
            .filter(|id| {
                opts.slot_filter
                    .as_ref()
                    .is_none_or(|f| f.iter().any(|x| x == *id))
            })
            .any(|id| {
                slot_needs_model_catalog_refresh(
                    &root,
                    &pre_cache,
                    id,
                    agy_version.as_deref(),
                    now_ep,
                    opts,
                )
            });
        if !any_needed {
            return Ok(pre_cache);
        }
    }
    let agy_bin = match explicit_bin {
        Some(bin) => bin,
        None => resolve_agy_bin(None)?,
    };
    let real_home = home();
    let timeout_secs = models_timeout_secs();
    refresh_model_catalogs_singleflight_in(
        &root,
        &state_root,
        agy_version.as_deref(),
        opts,
        || epoch() as i64,
        |id, email| {
            fetch_models_for_slot(&agy_bin, &real_home, &root, id, email, timeout_secs)
        },
    )
}

/// Spawn a detached background `delegate _agy-models-refresh` so expired catalogs refresh
/// asynchronously without blocking the dispatch hot path.
pub fn spawn_background_model_catalog_refresh() {
    let mut c = Command::new(script());
    c.arg("_agy-models-refresh")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env_remove("DELEGATE_LANE_HELD");
    group(&mut c);
    let _ = c.spawn();
}

/// Hidden detached worker entrypoint: `delegate _agy-models-refresh`.
/// Uses `LOCK_NB` singleflight lock; exits 0 immediately if another refresh is active.
pub fn refresh_models_worker_command(_args: &[String]) -> Res<i32> {
    let opts = ModelCatalogRefreshOptions::background_stale();
    let _ = refresh_model_catalogs_singleflight(None, &opts);
    Ok(0)
}

/// Ensure all configured `agy` slots have usable model catalogs before dispatch:
/// - Missing or `agy`-version-changed slots: synchronously refresh once (singleflight).
/// - Stale (>8h, same version) slots: DO NOT block; return old catalog and invoke `spawn_bg_fn`.
pub(super) fn ensure_model_catalogs_ready_in<F, N, B>(
    root: &Path,
    state_root: &Path,
    agy_version: Option<&str>,
    now_fn: N,
    fetch_fn: F,
    mut spawn_bg_fn: B,
) -> (Value, bool)
where
    F: Fn(&str, &str) -> SlotModelsFetch + Sync,
    N: Fn() -> i64 + Sync,
    B: FnMut(),
{
    let sync_opts = ModelCatalogRefreshOptions::sync_missing_or_version_changed();
    let cache = refresh_model_catalogs_singleflight_in(
        root,
        state_root,
        agy_version,
        &sync_opts,
        &now_fn,
        fetch_fn,
    )
    .unwrap_or_else(|_| load_quota_cache_in(state_root));

    let state = load_state(root);
    let now_ep = now_fn();
    let bg_opts = ModelCatalogRefreshOptions::background_stale();
    let any_stale = state["accounts"]
        .as_object()
        .into_iter()
        .flat_map(|m| m.keys())
        .any(|id| {
            slot_model_catalog_freshness(root, &cache, id, agy_version, now_ep)
                == SlotCatalogFreshness::Stale
                && !slot_model_catalog_in_backoff(
                    &cache["accounts"][id],
                    agy_version,
                    now_ep,
                    bg_opts.failure_backoff_secs,
                )
        });
    if any_stale {
        spawn_bg_fn();
    }
    (cache, any_stale)
}

pub fn ensure_model_catalogs_ready() -> Value {
    let root = accounts_root();
    if !accounts_meta_path(&root).is_file() {
        return load_quota_cache_in(&state_dir());
    }
    let state_root = state_dir();
    let state = load_state(&root);
    if state["accounts"].as_object().is_none_or(Map::is_empty) {
        return load_quota_cache_in(&state_root);
    }
    let agy_version = crate::agy::cached_version();
    let real_home = home();
    let timeout_secs = models_timeout_secs();
    let (cache, _) = ensure_model_catalogs_ready_in(
        &root,
        &state_root,
        agy_version.as_deref(),
        || epoch() as i64,
        |id, email| match resolve_agy_bin(None) {
            Ok(agy_bin) => fetch_models_for_slot(&agy_bin, &real_home, &root, id, email, timeout_secs),
            Err(err) => SlotModelsFetch::error_result(id, err),
        },
        spawn_background_model_catalog_refresh,
    );
    cache
}

/// Immediately invalidate a single slot's model catalog (after a runtime unrecognized-model error)
/// and run a forced singleflight `agy models` re-fetch for that slot. On fetch failure, preserves
/// the old catalog, records the error diagnostic, and marks `missing_model` in `unsupportedModels`.
pub(super) fn invalidate_and_refresh_slot_model_catalog_in<F, N>(
    root: &Path,
    state_root: &Path,
    account_id: &str,
    missing_model: &str,
    agy_version: Option<&str>,
    now_fn: N,
    fetch_fn: F,
) -> Res<Value>
where
    F: Fn(&str, &str) -> SlotModelsFetch + Sync,
    N: Fn() -> i64 + Sync,
{
    let account_id = account_id.trim();
    if account_id.is_empty() {
        return Ok(load_quota_cache_in(state_root));
    }
    let now_ep = now_fn();
    {
        let _lock = crate::locks::acquire_state(state_root).ok();
        let mut cache = load_quota_cache_in(state_root);
        let acct = ensure_acct_cache_entry(&mut cache, account_id);
        acct["modelCatalogInvalidatedEpoch"] = json!(now_ep);
        let _ = save_quota_cache_in(state_root, &cache);
    }
    let opts = ModelCatalogRefreshOptions::forced(
        Some(vec![account_id.to_string()]),
        (!missing_model.trim().is_empty()).then(|| missing_model.trim().to_string()),
    );
    refresh_model_catalogs_singleflight_in(root, state_root, agy_version, &opts, now_fn, fetch_fn)
}

pub fn invalidate_and_refresh_slot_model_catalog(
    account_id: &str,
    missing_model: &str,
) -> Res<Value> {
    let root = accounts_root();
    let state_root = state_dir();
    let agy_version = crate::agy::cached_version();
    match resolve_agy_bin(None) {
        Ok(agy_bin) => {
            let real_home = home();
            let timeout_secs = models_timeout_secs();
            invalidate_and_refresh_slot_model_catalog_in(
                &root,
                &state_root,
                account_id,
                missing_model,
                agy_version.as_deref(),
                || epoch() as i64,
                |id, email| {
                    fetch_models_for_slot(&agy_bin, &real_home, &root, id, email, timeout_secs)
                },
            )
        }
        Err(err) => {
            let now_ep = epoch() as i64;
            let _lock = crate::locks::acquire_state(&state_root).ok();
            let mut cache = load_quota_cache_in(&state_root);
            let acct = ensure_acct_cache_entry(&mut cache, account_id);
            acct["modelCatalogInvalidatedEpoch"] = json!(now_ep);
            apply_model_catalog_failure_to_acct(
                acct,
                &err,
                agy_version.as_deref(),
                (!missing_model.trim().is_empty()).then_some(missing_model.trim()),
                now_ep,
            );
            let _ = save_quota_cache_in(&state_root, &cache);
            Ok(cache)
        }
    }
}

/// Normalize an `agy` model + thinking pair to the exact CLI `--model` id that `agy` validates.
pub fn effective_agy_model_id(model: &str, thinking: &str) -> String {
    let base = crate::agy::model_id(model.trim());
    if base.is_empty() {
        return String::new();
    }
    crate::agy::with_effort(base, crate::agy::effort(thinking.trim()))
}

/// Parsed startup failure when `agy` rejects `--model` because the account's catalog lacks it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnrecognizedModelError {
    pub detail: String,
}

/// Strict detector for `agy` rejecting `--model` as missing from the account's model catalog.
/// Excludes quota exhaustion, auth/401, network, and unrelated flag errors.
pub fn is_unrecognized_model_error(text: &str) -> bool {
    let lower = text.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    if is_quota_exhausted_error(&lower) || is_auth_failure_error(&lower) {
        return false;
    }
    lower.contains("invalid model selection")
        && lower.contains("is not recognized as a known model")
}

/// Canonical comparison key for `agy` model ids and display names.
/// - Strips optional `agy/` prefix and surrounding quotes/backticks/whitespace.
/// - Lowercases ASCII characters.
/// - Converts parenthesized tiers/variants like `(High)` or `(Thinking)` into `-high`/`-thinking`
///   suffixes (ignoring a trailing `(default)` metadata tag if present).
/// - Replaces spaces, `.`, and `_` with `-`, collapsing consecutive `-` and trimming edge `-`.
///
/// Examples:
/// - `Gemini 4 Hydrogen (High)` and `gemini-4-hydrogen-high` -> `gemini-4-hydrogen-high`
/// - `Gemini 3.8 Flash (High)` and `gemini-3.8-flash-high` -> `gemini-3-8-flash-high`
/// - `Claude Sonnet 5.5 (High)` and `claude-sonnet-5-5-high` -> `claude-sonnet-5-5-high`
/// - `GPT-OSS 120B (Medium)` and `gpt-oss-120b-medium` -> `gpt-oss-120b-medium`
pub(crate) fn normalize_agy_model_key(raw: &str) -> String {
    let trimmed = raw
        .trim()
        .trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | ';'))
        .trim();
    let stripped = crate::agy::model_id(trimmed).trim();
    if stripped.is_empty() {
        return String::new();
    }
    let lower = stripped.to_ascii_lowercase();
    let lower = lower
        .strip_suffix("(default)")
        .map(str::trim_end)
        .unwrap_or(&lower);
    let mut out = String::with_capacity(lower.len());
    let mut prev_dash = true;
    for ch in lower.chars() {
        if ch.is_ascii_alphanumeric() || ch == '/' {
            out.push(ch);
            prev_dash = false;
        } else if ch.is_ascii_whitespace() || matches!(ch, '-' | '.' | '_' | '(' | ')') {
            if !prev_dash {
                out.push('-');
                prev_dash = true;
            }
        } else {
            return String::new();
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.len() < 2
        || out.len() > 128
        || !out.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        || !out.bytes().any(|b| b.is_ascii_alphabetic())
        || matches!(out.as_str(), "none" | "n-a" | "empty")
    {
        return String::new();
    }
    out
}

/// Inspect `run/stderr.log` (optionally only bytes written at or after `stderr_offset`) and
/// `run/events.jsonl` (for `attempt`) to detect an `agy` startup "unrecognized model" rejection.
/// Binary classification only: the full catalog is fetched via `agy models` after invalidation.
pub fn attempt_unrecognized_model_error_since(
    run: &Path,
    attempt: i64,
    stderr_offset: u64,
) -> Option<UnrecognizedModelError> {
    let stderr_txt = fs::read(run.join("stderr.log"))
        .map(|bytes| {
            let start = (stderr_offset as usize).min(bytes.len());
            String::from_utf8_lossy(&bytes[start..]).into_owned()
        })
        .unwrap_or_default();
    let stderr_tail: String = stderr_txt
        .lines()
        .rev()
        .take(160)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n");
    if !stderr_tail.is_empty() {
        let lower_tail = stderr_tail.to_ascii_lowercase();
        if let Some(pos) = lower_tail.rfind("invalid model selection") {
            let slice = &stderr_tail[pos..];
            if is_unrecognized_model_error(slice) {
                let first_line = slice
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .unwrap_or(slice.trim());
                return Some(UnrecognizedModelError {
                    detail: clip(first_line, 300),
                });
            }
        }
    }

    let evs = crate::runs::events(run);
    let mut saw_attempt = false;
    for ev in evs.iter().rev() {
        if ev.get("attempt").and_then(Value::as_i64) == Some(attempt) {
            saw_attempt = true;
            if s(ev, "e") == "turn_error" {
                let detail = s(ev, "detail");
                if is_unrecognized_model_error(detail) {
                    return Some(UnrecognizedModelError {
                        detail: clip(detail.trim(), 300),
                    });
                }
            }
        }
    }
    if !saw_attempt && stderr_offset == 0 {
        if let Some(ev) = evs.iter().rev().find(|ev| s(ev, "e") == "turn_error") {
            let detail = s(ev, "detail");
            if is_unrecognized_model_error(detail) {
                return Some(UnrecognizedModelError {
                    detail: clip(detail.trim(), 300),
                });
            }
        }
    }
    None
}

pub fn attempt_unrecognized_model_error(
    run: &Path,
    attempt: i64,
) -> Option<UnrecognizedModelError> {
    attempt_unrecognized_model_error_since(run, attempt, 0)
}

fn model_key_has_effort_suffix(key: &str) -> bool {
    ["-low", "-medium", "-high", "-xhigh", "-max"]
        .iter()
        .any(|suf| key.ends_with(suf))
}

/// Check an account's cached model catalog entry in `agy-quota.json` to see whether
/// `(model, thinking)` is known to be missing from this account.
/// - No hard TTL cap: stale (>8h) catalogs remain valid for selection until refreshed.
/// - Matches against both `id` and display `name` (normalized via `normalize_agy_model_key`),
///   plus legacy `availableModels` entries.
/// - When `thinking` is empty and the model id has no effort suffix (e.g. bare `agy/gemini-4-neon`
///   passed to `account pick --model`), accepts any `<id>-<effort>` variant in the catalog so real
///   `agy 1.5.20` effort-suffixed catalogs do not falsely reject accounts that have that model family.
/// - Returns `false` when no catalog exists or the parsed catalog is empty (unknown).
pub(crate) fn acct_known_missing_model(
    acct_quota: &Value,
    model: &str,
    thinking: &str,
    _now_ep: i64,
) -> bool {
    if !acct_quota.is_object() {
        return false;
    }
    let target = normalize_agy_model_key(&effective_agy_model_id(model, thinking));
    if target.is_empty() {
        return false;
    }
    if let Some(unsup) = acct_quota["unsupportedModels"].as_array() {
        if unsup
            .iter()
            .filter_map(Value::as_str)
            .map(normalize_agy_model_key)
            .any(|m| !m.is_empty() && m == target)
        {
            return true;
        }
    }
    let mut keys: Vec<String> = Vec::new();
    if let Some(cat) = acct_quota["modelCatalog"].as_array() {
        for entry in cat {
            let id_k = normalize_agy_model_key(s(entry, "id"));
            if !id_k.is_empty() {
                keys.push(id_k);
            }
            let name_k = normalize_agy_model_key(s(entry, "name"));
            if !name_k.is_empty() {
                keys.push(name_k);
            }
        }
    }
    if let Some(avail) = acct_quota["availableModels"].as_array() {
        for m in avail.iter().filter_map(Value::as_str) {
            let k = normalize_agy_model_key(m);
            if !k.is_empty() {
                keys.push(k);
            }
        }
    }
    if keys.is_empty() {
        return false;
    }
    if keys.iter().any(|k| k == &target) {
        return false;
    }
    if thinking.trim().is_empty() && !model_key_has_effort_suffix(&target) {
        let has_effort_variant = ["low", "medium", "high", "xhigh", "max"].iter().any(|lvl| {
            let cand = format!("{target}-{lvl}");
            keys.iter().any(|k| k == &cand)
        });
        if has_effort_variant {
            return false;
        }
    }
    true
}

pub fn account_known_missing_model_in(
    state_root: &Path,
    account_id: &str,
    model: &str,
    thinking: &str,
    now_ep: i64,
) -> bool {
    let account_id = account_id.trim();
    if account_id.is_empty() {
        return false;
    }
    let cache = load_quota_cache_in(state_root);
    acct_known_missing_model(&cache["accounts"][account_id], model, thinking, now_ep)
}

pub fn account_known_missing_model(account_id: &str, model: &str, thinking: &str) -> bool {
    account_known_missing_model_in(&state_dir(), account_id, model, thinking, epoch() as i64)
}

/// Persist an account's `agy models` catalog (id + display name) into `<state>/agy-quota.json`
/// while preserving all existing quota entries, history, and timestamps.
/// When `models` is empty, treats the catalog as unknown and skips persisting.
#[cfg_attr(not(test), allow(dead_code))]
pub fn record_account_model_catalog_in(
    state_root: &Path,
    account_id: &str,
    models: &[AgyModelEntry],
    agy_version: Option<&str>,
    now_ep: i64,
) -> Res<()> {
    let account_id = account_id.trim();
    if account_id.is_empty() {
        return Ok(());
    }
    let valid_models: Vec<AgyModelEntry> = models
        .iter()
        .filter(|m| !normalize_agy_model_key(&m.id).is_empty())
        .cloned()
        .collect();
    if valid_models.is_empty() {
        return Ok(());
    }
    let _lock = crate::locks::acquire_state(state_root).ok();
    let mut cache = load_quota_cache_in(state_root);
    let acct = ensure_acct_cache_entry(&mut cache, account_id);
    apply_model_catalog_success_to_acct(acct, &valid_models, agy_version, None, now_ep);
    save_quota_cache_in(state_root, &cache)
}

fn strip_effort_display_suffix(label: &str) -> String {
    let trimmed = label.trim();
    if let Some(open) = trimmed.rfind(" (") {
        if trimmed.ends_with(')') {
            let inner = trimmed[open + 2..trimmed.len() - 1]
                .trim()
                .to_ascii_lowercase();
            if matches!(
                inner.as_str(),
                "low" | "medium" | "high" | "xhigh" | "max" | "thinking" | "default"
            ) {
                return trimmed[..open].trim().to_string();
            }
        }
    }
    for suf in ["-xhigh", "-medium", "-high", "-low", "-max", "-thinking"] {
        if trimmed.to_ascii_lowercase().ends_with(suf) && trimmed.len() > suf.len() + 1 {
            return trimmed[..trimmed.len() - suf.len()].to_string();
        }
    }
    trimmed.to_string()
}

/// Extract ordered deduplicated model family labels from an account's cached model catalog.
pub(crate) fn summarize_model_families_from_acct(acct_quota: &Value) -> Vec<String> {
    let mut families: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let push_family = |families: &mut Vec<String>, seen: &mut std::collections::HashSet<String>, raw: &str| {
        let fam = strip_effort_display_suffix(raw);
        let key = fam.to_ascii_lowercase();
        if !fam.is_empty() && seen.insert(key) {
            families.push(fam);
        }
    };
    if let Some(cat) = acct_quota["modelCatalog"].as_array() {
        for entry in cat {
            let name = s(entry, "name").trim();
            let id = s(entry, "id").trim();
            if !name.is_empty() {
                push_family(&mut families, &mut seen, name);
            } else if !id.is_empty() {
                push_family(&mut families, &mut seen, id);
            }
        }
    }
    if families.is_empty() {
        if let Some(avail) = acct_quota["availableModels"].as_array() {
            for m in avail.iter().filter_map(Value::as_str) {
                push_family(&mut families, &mut seen, m);
            }
        }
    }
    families
}

/// Strictly read-only JSON summary of an account's cached model catalog for `snapshot_json`,
/// `delegate agy account status`, and `delegate agy account list`.
pub(crate) fn build_model_catalog_summary_json(acct_quota: &Value, now_ep: i64) -> Option<Value> {
    if !acct_quota.is_object() {
        return None;
    }
    let models_arr: Vec<Value> = if let Some(cat) = acct_quota["modelCatalog"].as_array() {
        cat.iter()
            .filter(|e| !s(e, "id").trim().is_empty() || !s(e, "name").trim().is_empty())
            .cloned()
            .collect()
    } else if let Some(avail) = acct_quota["availableModels"].as_array() {
        avail
            .iter()
            .filter_map(Value::as_str)
            .filter(|m| !m.trim().is_empty())
            .map(|m| json!({"id": m, "name": m}))
            .collect()
    } else {
        Vec::new()
    };
    let last_err = s(acct_quota, "modelCatalogLastError").trim().to_string();
    if models_arr.is_empty() && last_err.is_empty() {
        return None;
    }
    let families = summarize_model_families_from_acct(acct_quota);
    let updated_at = s(acct_quota, "modelCatalogUpdatedAt").to_string();
    let updated_ep = acct_quota["modelCatalogUpdatedEpoch"].as_i64().unwrap_or(0);
    let age_secs = (updated_ep > 0 && now_ep > 0).then(|| (now_ep - updated_ep).max(0));
    let stale = updated_ep > 0 && now_ep > 0 && now_ep - updated_ep >= MODEL_CATALOG_TTL_SECS;
    let agy_ver = s(acct_quota, "modelCatalogAgyVersion").trim().to_string();
    let mut out = json!({
        "count": models_arr.len(),
        "families": families,
        "models": models_arr,
        "updatedAt": updated_at,
        "updatedEpoch": updated_ep,
        "ageSeconds": age_secs,
        "stale": stale,
    });
    if !agy_ver.is_empty() {
        out["agyVersion"] = json!(agy_ver);
    }
    if !last_err.is_empty() {
        out["lastError"] = json!(last_err);
    }
    Some(out)
}

fn format_slot_catalog_summary_text(acct_quota: &Value, now_ep: i64) -> String {
    let families = summarize_model_families_from_acct(acct_quota);
    let updated_ep = acct_quota["modelCatalogUpdatedEpoch"].as_i64().unwrap_or(0);
    let updated_at = s(acct_quota, "modelCatalogUpdatedAt").trim();
    let last_err = s(acct_quota, "modelCatalogLastError").trim();
    if families.is_empty() {
        if !last_err.is_empty() {
            return format!("未查询（上次失败：{last_err}）");
        }
        return "未查询".to_string();
    }
    let time_part = if updated_ep > 0 && now_ep > 0 {
        let age = format_age_compact((now_ep - updated_ep).max(0));
        let stale_tag = if now_ep - updated_ep >= MODEL_CATALOG_TTL_SECS {
            "，已过期"
        } else {
            ""
        };
        if !updated_at.is_empty() {
            format!("{age}{stale_tag} @ {updated_at}")
        } else {
            format!("{age}{stale_tag}")
        }
    } else if !updated_at.is_empty() {
        updated_at.to_string()
    } else {
        "时间未知".to_string()
    };
    let err_part = if !last_err.is_empty() {
        format!("；上次刷新失败：{last_err}")
    } else {
        String::new()
    };
    format!("{}（{time_part}{err_part}）", families.join(", "))
}

/// Pre-dispatch check against cached `agy` model catalogs:
/// - Rejects with a detailed per-account catalog listing when NO healthy account has `(model, thinking)`.
/// - In fixed mode (`use <id>`), also rejects when the fixed target (and sticky pinned account, if any)
///   lacks `(model, thinking)` and points out which other slots have it.
pub(crate) fn preflight_agy_model_catalog_check_in(
    root: &Path,
    state: &Value,
    quota_cache: &Value,
    model: &str,
    thinking: &str,
    pinned_id: Option<&str>,
    now_ep: i64,
) -> Res<()> {
    if !crate::agy::is_agy(model) {
        return Ok(());
    }
    let eff_model = effective_agy_model_id(model, thinking);
    if eff_model.is_empty() {
        return Ok(());
    }
    let mut all_ids: Vec<String> = state["accounts"]
        .as_object()
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();
    all_ids.sort();
    if all_ids.is_empty() {
        return Ok(());
    }
    let healthy: Vec<String> = all_ids
        .iter()
        .filter(|id| check_slot_health(root, state, quota_cache, id).is_ok())
        .cloned()
        .collect();
    if healthy.is_empty() {
        return Ok(());
    }
    let active_id = state["active"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let supporting: Vec<String> = healthy
        .iter()
        .filter(|id| !acct_known_missing_model(&quota_cache["accounts"][id.as_str()], model, thinking, now_ep))
        .cloned()
        .collect();

    let format_catalog_lines = || -> String {
        healthy
            .iter()
            .map(|id| {
                let mark = if active_id.as_deref() == Some(id.as_str()) {
                    "*"
                } else {
                    " "
                };
                let desc = format_slot_catalog_summary_text(&quota_cache["accounts"][id.as_str()], now_ep);
                format!("  {mark} {id}：{desc}")
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    if supporting.is_empty() {
        return Err(format!(
            "没有 agy 账号支持所选模型 {eff_model}：\n{}\n请更换模型或检查账号订阅；查看详情：`delegate agy account status`。",
            format_catalog_lines()
        ));
    }

    if !is_auto_mode_state(state) {
        let pin = pinned_id.map(str::trim).filter(|s| !s.is_empty());
        if let Some(pin_id) = pin {
            let pin_missing = healthy.iter().any(|h| h == pin_id)
                && acct_known_missing_model(&quota_cache["accounts"][pin_id], model, thinking, now_ep);
            let act_can_take_over = active_id.as_deref().is_some_and(|act| {
                act != pin_id && supporting.iter().any(|s| s == act)
            });
            if pin_missing && !act_can_take_over {
                let act_note = match active_id.as_deref() {
                    Some(act) if act != pin_id => format!("且当前固定号 {act} 也不含该模型"),
                    _ => "且当前为固定号模式".to_string(),
                };
                return Err(format!(
                    "原账号 {pin_id} 不含所选模型 {eff_model}（{act_note}；可用账号：{}）：\n{}\n可运行 `delegate agy account use {}` 或 `delegate agy account use auto` 后重试。",
                    supporting.join(", "),
                    format_catalog_lines(),
                    supporting[0]
                ));
            }
        } else if let Some(ref act) = active_id {
            if healthy.iter().any(|h| h == act)
                && acct_known_missing_model(&quota_cache["accounts"][act.as_str()], model, thinking, now_ep)
            {
                return Err(format!(
                    "当前固定 agy 账号 {act} 不含所选模型 {eff_model}（可用账号：{}）：\n{}\n可运行 `delegate agy account use {}` 或 `delegate agy account use auto` 后重试。",
                    supporting.join(", "),
                    format_catalog_lines(),
                    supporting[0]
                ));
            }
        }
    }

    Ok(())
}

/// Ensure `agy` model catalogs are ready (sync if missing/version-changed; background if stale)
/// and reject early when no eligible account supports `(model, thinking)`.
pub fn preflight_agy_model_for_dispatch(
    model: &str,
    thinking: &str,
    pinned_id: Option<&str>,
) -> Res<()> {
    if !crate::agy::is_agy(model) {
        return Ok(());
    }
    let root = accounts_root();
    if !accounts_meta_path(&root).is_file() {
        return Ok(());
    }
    let state = load_state(&root);
    if state["accounts"].as_object().is_none_or(Map::is_empty) {
        return Ok(());
    }
    let cache = ensure_model_catalogs_ready();
    preflight_agy_model_catalog_check_in(
        &root,
        &state,
        &cache,
        model,
        thinking,
        pinned_id,
        epoch() as i64,
    )
}

