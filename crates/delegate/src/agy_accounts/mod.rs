//! Local Antigravity CLI (`agy`) multi-account management.
//!
//! Replaces third-party `agy-swap` with a transparent, manual-only, file-locked
//! credential slot manager under `~/.config/delegate/agy-accounts/<id>/`.
//!
//! Design invariants:
//! - No automatic rotation (quota exhaustion never switches accounts automatically).
//! - Real quota is fetched exclusively via the official `agy -p /usage </dev/null` slash command
//!   (no Google internal HTTP APIs); cached in `<state>/agy-quota.json` with fetch timestamp.
//! - Secret tokens (`access_token`, `refresh_token`, `id_token`) are never printed to
//!   stdout, stderr, JSON output, or logs.
//! - Slot directories are `0700`, credential files and `accounts.json` are `0600`,
//!   written atomically via `O_CREAT|O_EXCL` mode `0600` temp file + `sync_data` + `rename`.
//! - `use` can switch accounts even while `agy` processes are running: running processes
//!   and already-started sessions stay pinned to their original account (falling back to
//!   the active account only if the pinned slot is deleted, invalid, or quota-exhausted),
//!   while new runs (and `--fresh` sessions) pick up the newly active account.
//! - Because `agy` writes refreshed OAuth tokens back to `~/.gemini/antigravity-cli/antigravity-oauth-token`,
//!   each delegate-launched `agy` process runs with a private credential overlay `HOME`
//!   (`0700` temp HOME with slot credentials copied `0600` and all other `$HOME` / `~/.gemini` /
//!   `~/.config` entries symlinked to the real directories). On exit, any refreshed token is
//!   validated and saved back under `.lock` to that process's own slot only; delegate runs never
//!   read credentials from or write credentials to real `~/.gemini`.

use crate::common::*;
use crate::config::{load_agy_auto_switch_config, AgyAutoSwitchConfig};
use crate::{has, parse_simple, value};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{IsTerminal, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

pub const SCHEMA_VERSION: u64 = 1;
pub const AUTO_ACCOUNT_ID: &str = "auto";
pub const QUOTA_CACHE_SCHEMA_VERSION: u64 = 1;

pub(crate) struct SubcommandEntry {
    pub(crate) name: &'static str,
    pub(crate) aliases: &'static [&'static str],
    pub(crate) handler: fn(&[String]) -> Res<i32>,
}

pub(crate) const AGY_DISPATCH: &[SubcommandEntry] = &[
    SubcommandEntry {
        name: "account",
        aliases: &["accounts"],
        handler: cmd_account_dispatch,
    },
    SubcommandEntry {
        name: "login",
        aliases: &[],
        handler: cmd_login_dispatch,
    },
    SubcommandEntry {
        name: "quota-rate",
        aliases: &[],
        handler: crate::quota_rate::command,
    },
];

pub(crate) const AGY_ACCOUNT_DISPATCH: &[SubcommandEntry] = &[
    SubcommandEntry { name: "list", aliases: &["ls"], handler: cmd_list },
    SubcommandEntry { name: "status", aliases: &[], handler: cmd_status },
    SubcommandEntry { name: "pick", aliases: &[], handler: cmd_pick },
    SubcommandEntry { name: "add", aliases: &[], handler: cmd_add },
    SubcommandEntry { name: "use", aliases: &[], handler: cmd_use },
    SubcommandEntry { name: "note", aliases: &[], handler: cmd_note },
    SubcommandEntry { name: "remove", aliases: &["rm"], handler: cmd_remove },
    SubcommandEntry { name: "import-agy-swap", aliases: &[], handler: cmd_import_agy_swap },
    SubcommandEntry { name: "restore-entry", aliases: &[], handler: cmd_restore_entry },
];
const QUOTA_HISTORY_LIMIT: usize = 700;
const QUOTA_HISTORY_RETENTION_SECS: i64 = 7 * 86400;
const DEFAULT_QUOTA_TIMEOUT_SECS: u64 = 30;
pub const RESET_AT_BUFFER_SECS: i64 = 60;
pub const FIVE_HOUR_STALE_SECS: i64 = 2 * 3600;
pub const WEEKLY_STALE_SECS: i64 = 24 * 3600;
const ETA_WEEKLY_STALE_SECS: i64 = 12 * 3600;
const FIVE_HOUR_WINDOW_SECS: i64 = 5 * 3600;
const WEEKLY_WINDOW_SECS: i64 = 7 * 86400;
const SAME_CYCLE_TOLERANCE_SECS: i64 = 120;
pub const PASSIVE_SYNTH_RESET_SECS: i64 = 15 * 60;
pub const REFRESH_FAILURE_BACKOFF_SECS: i64 = 5 * 60;
pub const DEFAULT_MIN_REFRESH_SECS: i64 = 15 * 60;
/// Conservative periodic keepalive interval for healthy idle backup slots (6 hours).
pub const BACKUP_KEEPALIVE_INTERVAL_SECS: i64 = 6 * 3600;
/// Proactive keepalive lead window before an active access token expires (30 minutes).
pub const TOKEN_EXPIRY_KEEPALIVE_LEAD_SECS: i64 = 30 * 60;
pub const YELLOW_FIVE_HOUR_MIN_PCT: f64 = 5.0;
pub const YELLOW_WEEKLY_MIN_PCT: f64 = 2.0;
/// Same-tier, same-concurrency Green-slot 5h quota gap threshold (%) to trigger quota load balancing.
pub const LOAD_BALANCE_FIVE_HOUR_GAP_PCT: f64 = 15.0;
static TEMP_HOME_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy)]
pub struct CredFile {
    pub slot_name: &'static str,
    pub home_rel: &'static str,
    pub is_core_token: bool,
    pub private_parent: bool,
}

/// Exact set of credential files written and read by Antigravity CLI (`agy`).
pub const CRED_FILES: &[CredFile] = &[
    CredFile {
        slot_name: "oauth_creds.json",
        home_rel: ".gemini/oauth_creds.json",
        is_core_token: true,
        private_parent: false,
    },
    CredFile {
        slot_name: "google_accounts.json",
        home_rel: ".gemini/google_accounts.json",
        is_core_token: false,
        private_parent: false,
    },
    CredFile {
        slot_name: "jetski-standalone-oauth-token",
        home_rel: ".gemini/jetski-standalone-oauth-token",
        is_core_token: true,
        private_parent: false,
    },
    CredFile {
        slot_name: "antigravity-cli-oauth-token",
        home_rel: ".gemini/antigravity-cli/antigravity-oauth-token",
        is_core_token: true,
        private_parent: false,
    },
    CredFile {
        slot_name: "antigravity-oauth-token",
        home_rel: ".gemini/antigravity/antigravity-oauth-token",
        is_core_token: true,
        private_parent: false,
    },
    CredFile {
        slot_name: "credential-user-scope",
        home_rel: ".config/antigravity/credential-user-scope",
        is_core_token: false,
        private_parent: true,
    },
];

/// Non-secret headless-Linux keyring markers seeded into temp HOME during `add`
/// so `agy` writes OAuth files to disk instead of stalling on a missing desktop keyring.
const KEYRING_MARKERS: &[&str] = &[
    ".gemini/cache/antigravity-keyring-unavailable",
    ".gemini/antigravity/cache/antigravity-keyring-unavailable",
    ".gemini/antigravity-cli/cache/antigravity-keyring-unavailable",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningAgy {
    pub pid: u32,
    pub delegate_run: Option<String>,
    pub run_name: Option<String>,
    pub role: Option<String>, // "author" | "reviewer" | "review" | "scout"
    pub round: Option<String>,
    pub repo: Option<String>,
    pub tier: Option<String>,
    pub mode: Option<String>,
    pub account: Option<String>,
    pub is_overlay: bool,
    pub started_epoch: Option<i64>,
    pub cmdline: String,
}

/// Mask an email address for display (e.g. `alice@example.test` -> `al***@example.test`).
pub fn mask_email(email: &str) -> String {
    let trimmed = email.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Some((local, domain)) = trimmed.split_once('@') {
        if !domain.is_empty() {
            let prefix: String = local.chars().take(2).collect();
            return format!("{prefix}***@{domain}");
        }
    }
    let prefix: String = trimmed.chars().take(2).collect();
    format!("{prefix}***")
}

fn slot_login_gen(state: &Value, id: &str) -> u64 {
    state["accounts"][id]["loginGen"].as_u64().unwrap_or(0)
}


mod store;
mod quota;
mod quota_alerts;
mod headroom;
mod pool_eval;
mod model_catalog;
mod auto_switch;
mod overlay;
mod cli;
mod host_login;
mod cli_import;
#[cfg(test)]
mod tests;

#[allow(unused_imports)]
pub use store::{
    AgyHomeCleanupReport, accounts_root, active_account_id, cleanup_orphan_agy_homes,
    cleanup_orphan_agy_homes_in, cleanup_run_agy_home, config_dir, derive_id,
    detect_running_agy_for_home, detect_running_agy_from_known_runs, list_slot_ids_for_completion,
    validate_id,
};
#[allow(unused_imports)]
pub use quota::{
    AgyAuthFailure, ParsedAgyUsage, QuotaPoolEntry, QuotaRefreshOptions, detect_auth_failures_in,
    enrich_quota_for_snapshot, find_due_keepalive_slots, format_age_compact,
    format_countdown_compact, load_quota_cache, load_quota_cache_in, parse_agy_usage_output,
    quota_cache_path_in, refresh_all_quotas, refresh_keepalive_worker_command,
    refresh_quotas_singleflight, refresh_stale_quotas, sanitize_error_for_storage, snapshot_json,
    spawn_background_keepalive_refresh,
};
#[allow(unused_imports)]
pub use quota_alerts::{
    QuotaDepletionWarning, detect_quota_depletion_warnings, format_eta_zh_phrase,
    format_minutes_zh_short, format_reset_zh_short, format_status_quota_warning_line,
    quota_snapshot_for_alerts_in, round_eta_minutes, snapshot_json_fast,
    snapshot_json_fast_with_usage,
};
#[allow(unused_imports)]
pub use headroom::{
    HeadroomCheck, HeadroomDecision, HeadroomUnknownReason, QuotaShadowPoolStats,
    QuotaShadowReport, SHADOW_HEADROOM_MAX_CACHE_AGE_SECS,
    check_write_quota_headroom_from_snapshot, check_write_quota_headroom_in,
    compute_quota_shadow_report, is_readonly_start_args, median_write_duration_mins_in,
    quota_shadow_command, resolve_start_args_quota_pool,
};
#[allow(unused_imports)]
pub use pool_eval::{
    PoolQuotaState, QuotaEta, QuotaPool, QuotaTier, RunningPoolCounts, attempt_agy_404_error,
    attempt_quota_exhausted_error, auto_switch_state_path_in, check_slot_health,
    classify_model_pool, classify_quota_pool_name, clear_pool_current_slot_in,
    clear_slot_auth_failed_in, count_running_pool_tasks, count_running_pool_tasks_in,
    count_running_totals_in, count_running_writers, count_running_writers_in,
    current_account_for_model, current_account_for_model_in, evaluate_pool_quota,
    evaluate_slot_pool, is_agy_entity_not_found_404_error, is_auth_failure_error,
    is_auto_mode_enabled, is_auto_mode_state, is_quota_exhausted_error, load_pool_current_in,
    mark_slot_auth_failed, mark_slot_auth_failed_in, mark_slot_quota_exhausted_passive,
    mark_slot_quota_exhausted_passive_in, save_pool_current_in, set_all_pool_currents_in,
    set_pool_current_in,
};
#[allow(unused_imports)]
pub use model_catalog::{
    AgyModelEntry, ModelCatalogRefreshOptions, UnrecognizedModelError,
    account_known_missing_model, account_known_missing_model_in, attempt_unrecognized_model_error,
    attempt_unrecognized_model_error_since, effective_agy_model_id, ensure_model_catalogs_ready,
    invalidate_and_refresh_slot_model_catalog, is_unrecognized_model_error,
    parse_agy_models_output, preflight_agy_model_for_dispatch, record_account_model_catalog_in,
    refresh_model_catalogs_singleflight, refresh_models_worker_command,
    spawn_background_model_catalog_refresh,
};
#[allow(unused_imports)]
pub use auto_switch::{
    AgyAccountSwitch, AutoSwitchDecision, PreparedAgyAccount, build_pick_report_in,
    build_pick_report_with_thinking_in, build_pick_report_with_totals_in,
    format_account_switch_line, select_account_for_missing_model,
    select_account_for_missing_model_in, select_account_for_new_session,
    select_account_for_new_session_in, select_account_for_new_session_with_totals_in,
    select_handoff_target, select_handoff_target_with_thinking_in,
};
pub use overlay::AgyCredOverlay;
pub use cli::command;
#[allow(unused_imports)]
pub use cli_import::{decode_base64, decode_vault_entry};
pub(crate) use pool_eval::{QuotaWindow, extract_pool_window_history};
#[allow(unused_imports)]
pub(crate) use model_catalog::{
    acct_known_missing_model, build_model_catalog_summary_json, normalize_agy_model_key,
    preflight_agy_model_catalog_check_in, summarize_model_families_from_acct,
};
pub(crate) use auto_switch::check_pinned_slot_unavailability;
pub(crate) use cli::resolve_agy_bin;
use store::{accounts_meta_path, pending_host_login_path, slot_dir, ensure_dir_mode, write_secret_0600, write_executable_0755, acquire_accounts_lock, load_state, save_state, load_pending_host_login, effective_pending_host_login, save_pending_host_login, clear_pending_host_login, collect_home_cred_emails, live_email, slot_email, slot_token_expiry, slot_present_files, slot_has_core_token, home_has_any_live_creds, path_basename, RunningAgyScanMode, find_slot_by_email, running_agy_to_json, cred_file_valid_for_email, prepare_slot_file_writeback, save_live_to_slot, cred_file_carries_email, save_live_to_slot_checked, install_slot_to_home, format_running_proc_line, TempHome, symlink_dir_entries_except};
use quota::{strip_ansi, save_quota_cache_in, models_timeout_secs, preserve_real_toolchain_envs, run_agy_models_cmd, IDENTITY_MISMATCH_MSG, push_unique_email_ci, extract_identity_emails_from_output, extract_identity_emails_from_agy_logs, verify_slot_identity, seed_keyring_markers, slot_needs_refresh, find_duplicate_quota_slot_groups};
use quota_alerts::{find_acct_pool_window_entry, find_acct_pool_window_entry_meta, acct_pool_tier, format_cli_quota_estimate_line, snapshot_json_opts};
use pool_eval::{slot_is_auth_failed, aggregate_running_totals};
use model_catalog::{copy_preserved_model_catalog};
use auto_switch::{resolve_pick_model_alias, format_pick_pool_eval_cell, format_pick_header_line};
use cli::{is_executable_file, format_bare_agy_running_error, detect_bare_running_agy_for_home, current_process_shell_wrapper_ancestors, cmd_list, cmd_status, cmd_use, cmd_remove, cmd_note, cmd_pick, cmd_login_dispatch, cmd_account_dispatch};
use host_login::{cmd_add, cmd_login};
use cli_import::{cmd_import_agy_swap, cmd_restore_entry};
#[cfg(test)]
pub use pool_eval::{model_matches_pool};
#[cfg(test)]
pub use auto_switch::{select_handoff_target_in};
#[cfg(test)]
use store::{is_agy_argv, extract_running_agy_meta, parse_delegate_run_dir, parse_delegate_agy_home_pid};
#[cfg(test)]
use quota::{SlotQuotaFetch, build_quota_history_point, refresh_quotas_singleflight_in, refresh_backup_slots_keepalive_in};
#[cfg(test)]
use model_catalog::{MODEL_CATALOG_TTL_SECS, SlotModelsFetch, fetch_models_for_slot, apply_model_catalog_success_to_acct, ensure_model_catalogs_ready_in, invalidate_and_refresh_slot_model_catalog_in};
#[cfg(test)]
use auto_switch::{resolve_pick_model_alias_from_docs};
#[cfg(test)]
use cli::{resolve_agy_bin_in, format_delegation_selection_line, format_live_login_line};
#[cfg(test)]
use host_login::{temp_home_has_core_token, save_back_and_install_host_login, DeferHostLoginOutcome, defer_host_login_in, ApplyPendingOutcome, apply_pending_host_login_in_with};
#[cfg(test)]
use cli_import::{build_agy_entry_wrapper};
