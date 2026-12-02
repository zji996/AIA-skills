//! Shell completion script (`delegate completion bash`) and dynamic candidate engine
//! (`delegate __complete -- <words...>`).
//!
//! Subcommand lists are derived from `help::COMMANDS`, `agy_accounts::AGY_DISPATCH`,
//! and `agy_accounts::AGY_ACCOUNT_DISPATCH` so completion stays synchronized with dispatch.
//! Account ID completion reads only the slot directory entries on disk (no network, no `agy`
//! subprocess, silent empty output on any error).

use crate::agy_accounts::{
    accounts_root, list_slot_ids_for_completion, AGY_ACCOUNT_DISPATCH, AGY_DISPATCH,
    AUTO_ACCOUNT_ID,
};
use crate::common::Res;
use crate::help;
use std::path::Path;

const BASH_SCRIPT: &str = r#"_delegate_complete() {
    local words=("${COMP_WORDS[@]:1:COMP_CWORD}")
    local out
    out="$("${COMP_WORDS[0]:-delegate}" __complete -- "${words[@]}" 2>/dev/null)" || return 0
    COMPREPLY=()
    local line
    while IFS= read -r line; do
        [[ -n "$line" ]] && COMPREPLY+=("$line")
    done <<< "$out"
}
complete -F _delegate_complete delegate
"#;

pub fn command(args: &[String]) -> Res<i32> {
    let Some(shell) = args.first().map(String::as_str) else {
        println!("Usage: delegate completion bash");
        return Ok(0);
    };
    if matches!(shell, "-h" | "--help" | "help") {
        println!("Usage: delegate completion bash");
        println!();
        println!("Print a bash completion script. Enable in ~/.bashrc with:");
        println!("  eval \"$(delegate completion bash)\"");
        return Ok(0);
    }
    if args.len() > 1 {
        return Err("usage: delegate completion bash".into());
    }
    match shell {
        "bash" => {
            print!("{BASH_SCRIPT}");
            Ok(0)
        }
        other => Err(format!("unsupported shell {other:?} (expected: bash)")),
    }
}

pub fn complete_command(args: &[String]) -> Res<i32> {
    let words = match args.first().map(String::as_str) {
        Some("--") => &args[1..],
        _ => args,
    };
    let root = accounts_root();
    for cand in complete_words(words, &root) {
        println!("{cand}");
    }
    Ok(0)
}

fn filter_prefix<I>(iter: I, cur: &str) -> Vec<String>
where
    I: IntoIterator<Item = String>,
{
    let mut out = Vec::new();
    for item in iter {
        if item.starts_with(cur) && !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

fn complete_agy_account_target(
    sub_prev: &[String],
    cur: &str,
    accounts_root: &Path,
    include_auto: bool,
    flags: &[&str],
    value_flags: &[&str],
) -> Vec<String> {
    let mut has_pos = false;
    let mut i = 0;
    while i < sub_prev.len() {
        let tok = sub_prev[i].as_str();
        if tok == "--" {
            return Vec::new();
        }
        if tok == "--id" {
            if i + 1 == sub_prev.len() {
                let ids = list_slot_ids_for_completion(accounts_root);
                return filter_prefix(ids, cur);
            }
            has_pos = true;
            i += 2;
            continue;
        }
        if value_flags.contains(&tok) {
            if i + 1 == sub_prev.len() {
                return Vec::new();
            }
            i += 2;
            continue;
        }
        if tok.starts_with('-') {
            i += 1;
            continue;
        }
        has_pos = true;
        i += 1;
    }

    if cur.starts_with('-') {
        return filter_prefix(flags.iter().map(|s| (*s).to_string()), cur);
    }
    if has_pos {
        return Vec::new();
    }
    let mut cands = list_slot_ids_for_completion(accounts_root);
    if include_auto {
        cands.push(AUTO_ACCOUNT_ID.to_string());
    }
    filter_prefix(cands, cur)
}

fn complete_colab_account_target(
    sub_prev: &[String],
    cur: &str,
    colab_accounts_root: &Path,
    flags: &[&str],
) -> Vec<String> {
    let mut has_pos = false;
    for tok in sub_prev {
        if tok == "--" {
            return Vec::new();
        }
        if tok.starts_with('-') {
            continue;
        }
        has_pos = true;
    }

    if cur.starts_with('-') {
        return filter_prefix(flags.iter().map(|s| (*s).to_string()), cur);
    }
    if has_pos {
        return Vec::new();
    }
    filter_prefix(
        crate::colab::list_account_aliases_for_completion(colab_accounts_root),
        cur,
    )
}

pub fn complete_words(raw_words: &[String], accounts_root: &Path) -> Vec<String> {
    complete_words_with_colab(raw_words, accounts_root, &crate::colab::colab_accounts_root())
}

pub fn complete_words_with_colab(
    raw_words: &[String],
    accounts_root: &Path,
    colab_accounts_root: &Path,
) -> Vec<String> {
    // Allow callers to pass either `delegate <args...>` or `<args...>` directly.
    let words = match raw_words.first().map(String::as_str) {
        Some(first)
            if first == "delegate"
                || Path::new(first)
                    .file_name()
                    .and_then(|n| n.to_str())
                    == Some("delegate") =>
        {
            &raw_words[1..]
        }
        _ => raw_words,
    };

    let (prev, cur) = if words.is_empty() {
        (&[][..], "")
    } else {
        (&words[..words.len() - 1], words[words.len() - 1].as_str())
    };

    if prev.is_empty() {
        return filter_prefix(
            help::COMMANDS.iter().map(|(name, _)| (*name).to_string()),
            cur,
        );
    }

    match prev[0].as_str() {
        "completion" => {
            if prev.len() == 1 {
                return filter_prefix(vec!["bash".to_string()], cur);
            }
            Vec::new()
        }
        "board" => {
            if cur.is_empty() || cur.starts_with('-') {
                return filter_prefix(
                    crate::board::BOARD_FLAGS
                        .iter()
                        .filter(|f| !prev[1..].iter().any(|p| p == *f))
                        .map(|s| (*s).to_string()),
                    cur,
                );
            }
            Vec::new()
        }
        "step" => {
            if prev[1..].iter().any(|p| p == "--") {
                return Vec::new();
            }
            if cur.is_empty() || cur.starts_with('-') {
                let single_use = ["--name", "--force", "--repo", "--json"];
                return filter_prefix(
                    [
                        "--name",
                        "--include",
                        "--exclude",
                        "--key",
                        "--force",
                        "--repo",
                        "--json",
                    ]
                    .iter()
                    .filter(|f| !single_use.contains(f) || !prev[1..].iter().any(|p| p == *f))
                    .map(|s| (*s).to_string()),
                    cur,
                );
            }
            Vec::new()
        }
        "steps" => {
            if cur.is_empty() || cur.starts_with('-') {
                return filter_prefix(
                    ["--repo", "--json"]
                        .iter()
                        .filter(|f| !prev[1..].iter().any(|p| p == *f))
                        .map(|s| (*s).to_string()),
                    cur,
                );
            }
            Vec::new()
        }
        "gate" => {
            if prev[1..].iter().any(|p| p == "--") {
                return Vec::new();
            }
            if cur.is_empty() || cur.starts_with('-') {
                return filter_prefix(
                    ["--name", "--budget", "--repo", "--json"]
                        .iter()
                        .filter(|f| !prev[1..].iter().any(|p| p == *f))
                        .map(|s| (*s).to_string()),
                    cur,
                );
            }
            Vec::new()
        }
        "work" => {
            const WORK_SUBCOMMANDS: &[&str] = &[
                "list",
                "show",
                "add",
                "ask",
                "wait",
                "close",
                "reopen",
                "drop",
                "defer",
                "claim",
                "unclaim",
                "ack-drop",
                "import-md",
                "import-dag",
            ];
            if prev.len() == 1 {
                if cur.starts_with('-') {
                    return filter_prefix(
                        ["--owner", "--all", "--state", "--repo", "--rebuild", "--json"]
                            .iter()
                            .map(|s| (*s).to_string()),
                        cur,
                    );
                }
                return filter_prefix(
                    WORK_SUBCOMMANDS.iter().map(|s| (*s).to_string()),
                    cur,
                );
            }
            match prev[1].as_str() {
                "ask" => {
                    let last = prev.last().map(String::as_str).unwrap_or("");
                    if last == "--kind" {
                        return filter_prefix(
                            crate::work::OWNER_KINDS.iter().map(|s| (*s).to_string()),
                            cur,
                        );
                    }
                    if last == "--class" {
                        return filter_prefix(
                            crate::work::WORK_CLASSES.iter().map(|s| (*s).to_string()),
                            cur,
                        );
                    }
                    if cur.starts_with('-') {
                        return filter_prefix(
                            [
                                "--kind",
                                "--title",
                                "--rec",
                                "--recommendation",
                                "--if-undecided",
                                "--cost",
                                "--blocks",
                                "--drop-path",
                                "--brief",
                                "--repo",
                                "--class",
                                "--qid",
                                "--id",
                                "--json",
                            ]
                            .iter()
                            .map(|s| (*s).to_string()),
                            cur,
                        );
                    }
                    if prev.len() == 2 {
                        return filter_prefix(
                            crate::work::OWNER_KINDS.iter().map(|s| (*s).to_string()),
                            cur,
                        );
                    }
                    Vec::new()
                }
                "wait" => {
                    let last = prev.last().map(String::as_str).unwrap_or("");
                    if last == "--class" {
                        return filter_prefix(
                            crate::work::WORK_CLASSES.iter().map(|s| (*s).to_string()),
                            cur,
                        );
                    }
                    if last == "--needs-owner" {
                        return filter_prefix(
                            crate::work::NEEDS_OWNER_KINDS.iter().map(|s| (*s).to_string()),
                            cur,
                        );
                    }
                    if cur.starts_with('-') {
                        return filter_prefix(
                            [
                                "--title",
                                "--repo",
                                "--class",
                                "--files",
                                "--after-applied",
                                "--after-delivered",
                                "--after-work",
                                "--wait-owner",
                                "--needs-owner",
                                "--after-time",
                                "--needs-verify",
                                "--no-needs-verify",
                                "--verify-on",
                                "--brief",
                                "--ask",
                                "--rec",
                                "--recommendation",
                                "--if-undecided",
                                "--cost",
                                "--drop-path",
                                "--auto",
                                "--no-auto",
                                "--clear",
                                "--json",
                            ]
                            .iter()
                            .map(|s| (*s).to_string()),
                            cur,
                        );
                    }
                    Vec::new()
                }
                "list" | "ls" => {
                    if cur.starts_with('-') {
                        return filter_prefix(
                            ["--owner", "--all", "--state", "--repo", "--rebuild", "--json"]
                                .iter()
                                .map(|s| (*s).to_string()),
                            cur,
                        );
                    }
                    Vec::new()
                }
                "defer" => {
                    if cur.starts_with('-') {
                        return filter_prefix(
                            ["--reason", "--until", "--json"]
                                .iter()
                                .map(|s| (*s).to_string()),
                            cur,
                        );
                    }
                    Vec::new()
                }
                "close" => {
                    if cur.starts_with('-') {
                        return filter_prefix(
                            ["--evidence", "--reason", "--json"]
                                .iter()
                                .map(|s| (*s).to_string()),
                            cur,
                        );
                    }
                    Vec::new()
                }
                "drop" | "reopen" => {
                    if cur.starts_with('-') {
                        return filter_prefix(
                            ["--reason", "--json"].iter().map(|s| (*s).to_string()),
                            cur,
                        );
                    }
                    Vec::new()
                }
                _ => Vec::new(),
            }
        }
        "start" | "run" => {
            if cur.starts_with('-') {
                let collect = prev[0] == "run";
                return filter_prefix(
                    crate::launch::launch_valid_flags(false, collect)
                        .into_iter()
                        .map(str::to_string),
                    cur,
                );
            }
            Vec::new()
        }
        "colab" => {
            if prev.len() == 1 {
                return filter_prefix(
                    crate::colab::COLAB_SUBCOMMANDS
                        .iter()
                        .map(|s| (*s).to_string()),
                    cur,
                );
            }
            match prev[1].as_str() {
                "status" | "list" => {
                    if cur.starts_with('-') {
                        return filter_prefix(vec!["--json".to_string()], cur);
                    }
                    Vec::new()
                }
                "stop" => {
                    if cur.starts_with('-') {
                        return filter_prefix(
                            vec!["-s".to_string(), "--session".to_string(), "--json".to_string()],
                            cur,
                        );
                    }
                    Vec::new()
                }
                "login" | "import" => complete_colab_account_target(
                    &prev[2..],
                    cur,
                    colab_accounts_root,
                    &["--json"],
                ),
                "pick" => {
                    if prev.last().map(String::as_str) == Some("--exclude") {
                        return filter_prefix(
                            crate::colab::list_account_aliases_for_completion(colab_accounts_root),
                            cur,
                        );
                    }
                    if cur.starts_with('-') {
                        return filter_prefix(
                            vec!["--exclude".to_string(), "--json".to_string()],
                            cur,
                        );
                    }
                    Vec::new()
                }
                "use" => complete_colab_account_target(
                    &prev[2..],
                    cur,
                    colab_accounts_root,
                    &["--force", "--json"],
                ),
                _ => Vec::new(),
            }
        }
        "table" => {
            if prev.len() == 1 {
                if cur.starts_with('-') {
                    return filter_prefix(vec!["--json".to_string()], cur);
                }
                let mut cands: Vec<String> = crate::tables::TABLE_SUBCOMMANDS
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect();
                cands.extend(crate::tables::list_current_repo_table_ids_for_completion());
                return filter_prefix(cands, cur);
            }
            match prev[1].as_str() {
                "refresh" => {
                    let last = prev.last().map(String::as_str).unwrap_or("");
                    if last == "--timeout" {
                        return Vec::new();
                    }
                    if cur.starts_with('-') {
                        return filter_prefix(
                            ["--timeout", "--json"].iter().map(|s| (*s).to_string()),
                            cur,
                        );
                    }
                    let has_pos = prev[2..].iter().any(|t| !t.starts_with('-'));
                    if has_pos {
                        return Vec::new();
                    }
                    filter_prefix(crate::tables::list_current_repo_table_ids_for_completion(), cur)
                }
                "snooze" => {
                    let last = prev.last().map(String::as_str).unwrap_or("");
                    if matches!(last, "--until" | "--reason") {
                        return Vec::new();
                    }
                    if cur.starts_with('-') {
                        return filter_prefix(
                            ["--until", "--reason", "--json"]
                                .iter()
                                .map(|s| (*s).to_string()),
                            cur,
                        );
                    }
                    let has_pos = prev[2..].iter().any(|t| !t.starts_with('-'));
                    if has_pos {
                        return Vec::new();
                    }
                    filter_prefix(crate::tables::list_current_repo_table_ids_for_completion(), cur)
                }
                table_id => {
                    let last = prev.last().map(String::as_str).unwrap_or("");
                    if last == "--state" {
                        return filter_prefix(
                            crate::tables::VALID_ROW_STATES
                                .iter()
                                .map(|s| (*s).to_string()),
                            cur,
                        );
                    }
                    if cur.starts_with('-') {
                        return filter_prefix(
                            ["--all", "--state", "--refresh", "--json"]
                                .iter()
                                .map(|s| (*s).to_string()),
                            cur,
                        );
                    }
                    let has_row = prev[2..]
                        .iter()
                        .enumerate()
                        .any(|(idx, t)| {
                            !t.starts_with('-')
                                && (idx == 0 || prev[2 + idx - 1] != "--state")
                        });
                    if has_row {
                        return Vec::new();
                    }
                    filter_prefix(
                        crate::tables::list_current_repo_row_ids_for_completion(table_id),
                        cur,
                    )
                }
            }
        }
        "agy" => {
            if prev.len() == 1 {
                return filter_prefix(
                    AGY_DISPATCH.iter().map(|e| e.name.to_string()),
                    cur,
                );
            }
            match prev[1].as_str() {
                "login" => complete_agy_account_target(
                    &prev[2..],
                    cur,
                    accounts_root,
                    false,
                    &[
                        "--reauth",
                        "--force",
                        "--cancel-pending",
                        "--apply-pending",
                        "--label",
                        "--agy-bin",
                        "--json",
                    ],
                    &["--label", "--agy-bin", "--login-arg"],
                ),
                "quota-rate" => {
                    if prev.len() == 2 {
                        return filter_prefix(vec!["ack".to_string()], cur);
                    }
                    if prev[2] == "ack" {
                        return complete_agy_account_target(
                            &prev[3..],
                            cur,
                            accounts_root,
                            false,
                            &["--all", "--json"],
                            &[],
                        );
                    }
                    Vec::new()
                }
                "account" | "accounts" => {
                    if prev.len() == 2 {
                        return filter_prefix(
                            AGY_ACCOUNT_DISPATCH.iter().map(|e| e.name.to_string()),
                            cur,
                        );
                    }
                    match prev[2].as_str() {
                        "use" => complete_agy_account_target(
                            &prev[3..],
                            cur,
                            accounts_root,
                            true,
                            &["--force", "--json"],
                            &[],
                        ),
                        "add" => complete_agy_account_target(
                            &prev[3..],
                            cur,
                            accounts_root,
                            false,
                            &["--overwrite", "--label", "--agy-bin", "--id", "--json"],
                            &["--label", "--agy-bin", "--login-arg"],
                        ),
                        "note" => complete_agy_account_target(
                            &prev[3..],
                            cur,
                            accounts_root,
                            false,
                            &["--weekly", "--five-hour", "--clear", "--json"],
                            &["--weekly", "--five-hour"],
                        ),
                        "remove" | "rm" => complete_agy_account_target(
                            &prev[3..],
                            cur,
                            accounts_root,
                            false,
                            &["--force", "--json"],
                            &[],
                        ),
                        "list" | "ls" | "status" => {
                            if cur.starts_with('-') {
                                filter_prefix(
                                    ["--quota", "--quota-if-stale", "--models", "--agy-bin", "--json"]
                                        .iter()
                                        .map(|s| (*s).to_string()),
                                    cur,
                                )
                            } else {
                                Vec::new()
                            }
                        }
                        "pick" => {
                            if cur.starts_with('-') {
                                filter_prefix(
                                    ["--model", "--thinking", "--json"].iter().map(|s| (*s).to_string()),
                                    cur,
                                )
                            } else {
                                Vec::new()
                            }
                        }
                        "import-agy-swap" => {
                            if cur.starts_with('-') {
                                filter_prefix(
                                    ["--dry-run", "--source", "--overwrite", "--json"]
                                        .iter()
                                        .map(|s| (*s).to_string()),
                                    cur,
                                )
                            } else {
                                Vec::new()
                            }
                        }
                        "restore-entry" => {
                            if cur.starts_with('-') {
                                filter_prefix(
                                    [
                                        "--dry-run",
                                        "--mode",
                                        "--entry",
                                        "--real-bin",
                                        "--force",
                                        "--json",
                                    ]
                                    .iter()
                                    .map(|s| (*s).to_string()),
                                    cur,
                                )
                            } else {
                                Vec::new()
                            }
                        }
                        _ => Vec::new(),
                    }
                }
                _ => Vec::new(),
            }
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn svec(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    fn temp_accounts_dir(tag: &str) -> std::path::PathBuf {
        let ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "delegate-complete-test-{tag}-{}-{ns}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Extract all public top-level command names dispatched directly inside `fn main_inner`
    /// (`if command == "..."` at depth 1 and `match command.as_str()` top-level arms at depth 2),
    /// excluding internal `_`-prefixed commands and `-`-prefixed flags.
    fn extract_main_inner_public_commands(main_src: &str) -> BTreeSet<String> {
        let start = main_src
            .find("fn main_inner(")
            .expect("fn main_inner not found in main.rs");
        let tail = &main_src[start..];

        // Isolate the exact `fn main_inner(...) { ... }` body using brace depth while
        // skipping string literals, char literals, and `//` line comments.
        let bytes = tail.as_bytes();
        let mut depth: i32 = 0;
        let mut started = false;
        let mut in_str = false;
        let mut in_line_comment = false;
        let mut i = 0;
        let mut body_end = tail.len();
        let mut line_start_depths: Vec<(usize, i32)> = vec![(0, 0)];

        while i < bytes.len() {
            let b = bytes[i];
            if in_line_comment {
                if b == b'\n' {
                    in_line_comment = false;
                    line_start_depths.push((i + 1, depth));
                }
                i += 1;
                continue;
            }
            if in_str {
                if b == b'\\' {
                    i += 2;
                    continue;
                }
                if b == b'"' {
                    in_str = false;
                }
                if b == b'\n' {
                    line_start_depths.push((i + 1, depth));
                }
                i += 1;
                continue;
            }
            if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                in_line_comment = true;
                i += 2;
                continue;
            }
            if b == b'"' {
                in_str = true;
                i += 1;
                continue;
            }
            // Skip simple char literals like `'{'`, `'}'`, `'"'`, `'\\'`
            if b == b'\'' {
                if i + 2 < bytes.len() && bytes[i + 1] != b'\\' && bytes[i + 2] == b'\'' {
                    i += 3;
                    continue;
                }
                if i + 3 < bytes.len() && bytes[i + 1] == b'\\' && bytes[i + 3] == b'\'' {
                    i += 4;
                    continue;
                }
            }
            if b == b'{' {
                depth += 1;
                started = true;
            } else if b == b'}' {
                depth -= 1;
                if started && depth == 0 {
                    body_end = i + 1;
                    break;
                }
            } else if b == b'\n' {
                line_start_depths.push((i + 1, depth));
            }
            i += 1;
        }
        assert!(started && depth == 0, "failed to find closing brace of main_inner");

        let body = &tail[..body_end];
        let mut dispatched = BTreeSet::new();
        let mut in_command_match = false;
        let mut match_body_depth: i32 = 0;

        for (idx, &(offset, line_depth)) in line_start_depths.iter().enumerate() {
            if offset >= body.len() {
                break;
            }
            let end = line_start_depths
                .get(idx + 1)
                .map(|&(o, _)| o.min(body.len()))
                .unwrap_or(body.len());
            let trimmed = body[offset..end].trim();

            if line_depth == 1 {
                if in_command_match {
                    in_command_match = false;
                }
                if let Some(rest) = trimmed.strip_prefix("if command == \"") {
                    if let Some(cmd) = rest.split('"').next() {
                        if !cmd.starts_with('_') && !cmd.starts_with('-') {
                            dispatched.insert(cmd.to_string());
                        }
                    }
                } else if trimmed.starts_with("match command.as_str()") {
                    in_command_match = true;
                    match_body_depth = 2;
                }
            } else if in_command_match && line_depth == match_body_depth {
                if let Some((lhs, _)) = trimmed.split_once("=>") {
                    for part in lhs.split('|') {
                        let p = part.trim();
                        if p.starts_with('"') && p.ends_with('"') && p.len() >= 2 {
                            let cmd = &p[1..p.len() - 1];
                            if !cmd.starts_with('_') && !cmd.starts_with('-') {
                                dispatched.insert(cmd.to_string());
                            }
                        }
                    }
                }
            }
        }
        dispatched
    }

    #[test]
    fn top_level_completion_matches_help_and_main_dispatch() {
        let missing = Path::new("/nonexistent/delegate-completion-dir");
        let cands = complete_words(&svec(&[""]), missing);
        let expected: Vec<String> = help::COMMANDS.iter().map(|(n, _)| (*n).to_string()).collect();
        assert_eq!(cands, expected);
        assert!(cands.contains(&"agy".to_string()));
        assert!(cands.contains(&"completion".to_string()));

        // Strictly bidirectional check: every public command dispatched in `fn main_inner`
        // MUST be in `help::COMMANDS`, and every entry in `help::COMMANDS` MUST be dispatched
        // in `fn main_inner` (no filtering against `help::COMMANDS`).
        let dispatched = extract_main_inner_public_commands(include_str!("main.rs"));
        let help_set: BTreeSet<String> = help::COMMANDS.iter().map(|(n, _)| (*n).to_string()).collect();
        assert_eq!(
            dispatched, help_set,
            "mismatch between main_inner public dispatch and help::COMMANDS"
        );
    }

    #[test]
    fn agy_and_account_subcommand_completion_matches_dispatch() {
        let missing = Path::new("/nonexistent/delegate-completion-dir");
        // Completion derives directly from the single dispatch tables `AGY_DISPATCH` and `AGY_ACCOUNT_DISPATCH`.
        assert_eq!(
            complete_words(&svec(&["agy", ""]), missing),
            AGY_DISPATCH.iter().map(|e| e.name.to_string()).collect::<Vec<_>>()
        );
        assert_eq!(
            complete_words(&svec(&["agy", "account", ""]), missing),
            AGY_ACCOUNT_DISPATCH
                .iter()
                .map(|e| e.name.to_string())
                .collect::<Vec<_>>()
        );

        // Verify dispatch validates subcommands BEFORE `--help` short-circuiting:
        // unknown subcommands MUST fail even when `--help` is passed!
        assert!(
            crate::agy_accounts::command(&svec(&["bogus", "--help"])).is_err(),
            "unknown agy subcommand must fail even with --help"
        );
        assert!(
            crate::agy_accounts::command(&svec(&["account", "bogus", "--help"])).is_err(),
            "unknown agy account subcommand must fail even with --help"
        );

        // Every primary name and alias in `AGY_ACCOUNT_DISPATCH` must be accepted cleanly.
        for entry in AGY_ACCOUNT_DISPATCH {
            let res = crate::agy_accounts::command(&svec(&["account", entry.name, "--help"]));
            assert!(res.is_ok(), "agy account {} --help failed: {res:?}", entry.name);
            for alias in entry.aliases {
                let ares = crate::agy_accounts::command(&svec(&["account", alias, "--help"]));
                assert!(ares.is_ok(), "agy account {alias} --help failed: {ares:?}");
            }
        }
    }

    #[test]
    fn account_id_completion_reads_slots_and_handles_flags_and_auto() {
        let root = temp_accounts_dir("slots");
        fs::create_dir_all(root.join("alpha")).unwrap();
        fs::create_dir_all(root.join("beta")).unwrap();
        fs::create_dir_all(root.join(".hidden")).unwrap();
        fs::write(root.join("accounts.json"), "{}").unwrap();
        fs::write(root.join(".lock"), "").unwrap();

        // `agy login <TAB>` returns sorted slot dirs only (no files, no hidden dirs, no auto).
        assert_eq!(
            complete_words(&svec(&["agy", "login", ""]), &root),
            svec(&["alpha", "beta"])
        );
        // Leading `delegate` argv0 is stripped cleanly.
        assert_eq!(
            complete_words(&svec(&["delegate", "agy", "login", "a"]), &root),
            svec(&["alpha"])
        );
        // Flag before <id> still completes account id.
        assert_eq!(
            complete_words(&svec(&["agy", "login", "--reauth", ""]), &root),
            svec(&["alpha", "beta"])
        );
        assert_eq!(
            complete_words(&svec(&["agy", "login", "--"]), &root),
            svec(&[
                "--reauth",
                "--force",
                "--cancel-pending",
                "--apply-pending",
                "--label",
                "--agy-bin",
                "--json"
            ])
        );
        // `agy account use <TAB>` adds `auto`.
        assert_eq!(
            complete_words(&svec(&["agy", "account", "use", ""]), &root),
            svec(&["alpha", "beta", "auto"])
        );
        assert_eq!(
            complete_words(&svec(&["agy", "account", "use", "a"]), &root),
            svec(&["alpha", "auto"])
        );
        // Other account-id subcommands: add, note, remove, quota-rate ack.
        assert_eq!(
            complete_words(&svec(&["agy", "account", "add", ""]), &root),
            svec(&["alpha", "beta"])
        );
        assert_eq!(
            complete_words(&svec(&["agy", "account", "note", "b"]), &root),
            svec(&["beta"])
        );
        assert_eq!(
            complete_words(&svec(&["agy", "account", "remove", ""]), &root),
            svec(&["alpha", "beta"])
        );
        assert_eq!(
            complete_words(&svec(&["agy", "quota-rate", "ack", ""]), &root),
            svec(&["alpha", "beta"])
        );
        // After id is already supplied, do not repeat id candidates.
        assert_eq!(
            complete_words(&svec(&["agy", "login", "alpha", ""]), &root),
            Vec::<String>::new()
        );
        // Missing root directory fails silently with empty list.
        assert_eq!(
            complete_words(&svec(&["agy", "login", ""]), Path::new("/nonexistent/no-such-dir")),
            Vec::<String>::new()
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn colab_subcommand_completion_covers_all_subcommands_aliases_and_dispatch() {
        let missing = Path::new("/nonexistent/delegate-completion-dir");
        let colab_root = temp_accounts_dir("colab-slots");
        // Support both legacy `<slot>/keyring_pass.cfg` and isolated `<slot>/data/python_keyring/keyring_pass.cfg`.
        fs::create_dir_all(colab_root.join("alpha")).unwrap();
        fs::write(colab_root.join("alpha/keyring_pass.cfg"), "tok-a").unwrap();
        fs::create_dir_all(colab_root.join("beta/data/python_keyring")).unwrap();
        fs::write(
            colab_root.join("beta/data/python_keyring/keyring_pass.cfg"),
            "tok-b",
        )
        .unwrap();
        // Directory without keyring_pass.cfg and hidden dir must be ignored.
        fs::create_dir_all(colab_root.join("empty-dir")).unwrap();
        fs::create_dir_all(colab_root.join(".hidden")).unwrap();

        let expected_subs: Vec<String> = crate::colab::COLAB_SUBCOMMANDS
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        assert_eq!(
            complete_words_with_colab(&svec(&["colab", ""]), missing, &colab_root),
            expected_subs
        );
        assert_eq!(
            complete_words_with_colab(&svec(&["colab", "status", "-"]), missing, &colab_root),
            svec(&["--json"])
        );
        assert_eq!(
            complete_words_with_colab(&svec(&["colab", "list", "-"]), missing, &colab_root),
            svec(&["--json"])
        );
        assert_eq!(
            complete_words_with_colab(&svec(&["colab", "stop", "-"]), missing, &colab_root),
            svec(&["-s", "--session", "--json"])
        );
        assert_eq!(
            complete_words_with_colab(&svec(&["colab", "login", "-"]), missing, &colab_root),
            svec(&["--json"])
        );
        assert_eq!(
            complete_words_with_colab(&svec(&["colab", "import", "-"]), missing, &colab_root),
            svec(&["--json"])
        );
        assert_eq!(
            complete_words_with_colab(&svec(&["colab", "import", "b"]), missing, &colab_root),
            svec(&["beta"])
        );
        assert_eq!(
            complete_words_with_colab(&svec(&["colab", "pick", "-"]), missing, &colab_root),
            svec(&["--exclude", "--json"])
        );
        assert_eq!(
            complete_words_with_colab(
                &svec(&["colab", "pick", "--exclude", ""]),
                missing,
                &colab_root
            ),
            svec(&["alpha", "beta"])
        );
        assert_eq!(
            complete_words_with_colab(&svec(&["colab", "use", "-"]), missing, &colab_root),
            svec(&["--force", "--json"])
        );
        assert_eq!(
            complete_words_with_colab(&svec(&["colab", "use", ""]), missing, &colab_root),
            svec(&["alpha", "beta"])
        );
        assert_eq!(
            complete_words_with_colab(&svec(&["colab", "use", "--force", "b"]), missing, &colab_root),
            svec(&["beta"])
        );
        assert_eq!(
            complete_words_with_colab(&svec(&["colab", "use", "alpha", ""]), missing, &colab_root),
            Vec::<String>::new()
        );
        assert_eq!(
            complete_words_with_colab(&svec(&["colab", "login", "a"]), missing, &colab_root),
            svec(&["alpha"])
        );

        // Bidirectional consistency: every subcommand in COLAB_SUBCOMMANDS is accepted by
        // `colab::command`, while an unknown subcommand fails even with `--help`.
        for sub in crate::colab::COLAB_SUBCOMMANDS {
            let res = crate::colab::command(&svec(&[sub, "--help"]));
            assert!(res.is_ok(), "colab {sub} --help failed: {res:?}");
        }
        assert!(
            crate::colab::command(&svec(&["bogus", "--help"])).is_err(),
            "unknown colab subcommand must fail even with --help"
        );

        let _ = fs::remove_dir_all(&colab_root);
    }

    #[test]
    fn board_and_start_completion_matches_flags_and_help() {
        let missing = Path::new("/nonexistent/delegate-completion-dir");
        assert_eq!(
            complete_words(&svec(&["board", ""]), missing),
            crate::board::BOARD_FLAGS
                .iter()
                .map(|s| (*s).to_string())
                .collect::<Vec<_>>()
        );
        assert_eq!(
            complete_words(&svec(&["board", "--r"]), missing),
            svec(&["--resume"])
        );
        assert_eq!(
            complete_words(&svec(&["board", "--resume", "-"]), missing),
            svec(&["--path", "--json"])
        );

        let start_card = complete_words(&svec(&["start", "--ca"]), missing);
        assert!(start_card.contains(&"--card".to_string()));
        let start_no_card = complete_words(&svec(&["start", "--no-c"]), missing);
        assert!(start_no_card.contains(&"--no-card".to_string()));

        // Help text consistency for board & start flags.
        let (_, _, board_opts) = help::command_spec("board").expect("board help entry");
        assert!(board_opts.iter().any(|(flag, _)| *flag == "--resume"));
        assert!(board_opts.iter().any(|(flag, _)| *flag == "--json"));
        let (_, _, start_opts) = help::command_spec("start").expect("start help entry");
        assert!(start_opts.iter().any(|(flag, _)| flag.starts_with("--card")));
        assert!(start_opts.iter().any(|(flag, _)| *flag == "--no-card"));

        // Work subcommand & `work ask` completion + help consistency.
        let work_subs = complete_words(&svec(&["work", ""]), missing);
        assert!(work_subs.contains(&"ask".to_string()));
        assert!(work_subs.contains(&"wait".to_string()));
        let ask_kinds = complete_words(&svec(&["work", "ask", ""]), missing);
        assert_eq!(ask_kinds, svec(&["act", "nod", "card", "direction"]));
        let ask_flags = complete_words(&svec(&["work", "ask", "--b"]), missing);
        assert!(ask_flags.contains(&"--blocks".to_string()));
        assert!(ask_flags.contains(&"--brief".to_string()));
        let wait_title = complete_words(&svec(&["work", "wait", "--t"]), missing);
        assert!(wait_title.contains(&"--title".to_string()));
        let (_, _, work_opts) = help::command_spec("work").expect("work help entry");
        assert!(work_opts.iter().any(|(flag, _)| flag.starts_with("ask ")));

        // Table subcommand completion + help consistency.
        let top_cmds = complete_words(&svec(&["tab"]), missing);
        assert!(top_cmds.contains(&"table".to_string()));
        let table_subs = complete_words(&svec(&["table", ""]), missing);
        assert!(table_subs.contains(&"refresh".to_string()));
        assert!(table_subs.contains(&"snooze".to_string()));
        let snooze_flags = complete_words(&svec(&["table", "snooze", "--"]), missing);
        assert!(snooze_flags.contains(&"--until".to_string()));
        assert!(snooze_flags.contains(&"--reason".to_string()));
        let state_vals = complete_words(&svec(&["table", "gpu-queue", "--state", ""]), missing);
        assert_eq!(
            state_vals,
            crate::tables::VALID_ROW_STATES
                .iter()
                .map(|s| (*s).to_string())
                .collect::<Vec<_>>()
        );
        let (_, _, table_opts) = help::command_spec("table").expect("table help entry");
        assert!(table_opts.iter().any(|(flag, _)| flag.starts_with("snooze ")));
    }
}
