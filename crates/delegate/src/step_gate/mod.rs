//! Native `delegate step`, `delegate steps`, and `delegate gate` subcommands,
//! byte-for-byte compatible with `skills/iteration-speed/scripts/{step.py,gate.py}`.

mod gate;
mod step;

pub use gate::gate_command;
pub use step::{step_command, steps_command};

use crate::common::{self, Res};
use std::env;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// State directory shared with `skills/iteration-speed`:
/// `${ITERATION_SPEED_STATE_DIR:-${XDG_STATE_HOME:-$HOME/.local/state}/iteration-speed}`.
pub(crate) fn iteration_speed_state_dir() -> PathBuf {
    if let Some(dir) = env::var_os("ITERATION_SPEED_STATE_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir);
    }
    #[cfg(test)]
    {
        common::state_dir().with_file_name("iteration-speed")
    }
    #[cfg(not(test))]
    {
        env::var_os("XDG_STATE_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| common::home().join(".local/state"))
            .join("iteration-speed")
    }
}

/// Resolve the repository root from `--repo` or current directory, matching
/// `git rev-parse --show-toplevel 2>/dev/null || echo "$PWD"`.
pub(crate) fn resolve_repo_root(repo: Option<&str>) -> Res<PathBuf> {
    let base = match repo {
        Some(dir) => {
            let p = PathBuf::from(dir);
            let abs = if p.is_absolute() {
                p
            } else {
                env::current_dir()
                    .map_err(|e| format!("failed to resolve current directory: {e}"))?
                    .join(p)
            };
            fs::canonicalize(&abs).unwrap_or(abs)
        }
        None => env::current_dir()
            .map_err(|e| format!("failed to resolve current directory: {e}"))?,
    };
    Ok(common::git_top(&base).unwrap_or(base))
}

/// Sanitize repository basename identically to:
/// `basename "$root" | LC_ALL=C tr -c '[:alnum:]._\n-' '_'`.
pub(crate) fn sanitize_repo_basename(root: &Path) -> String {
    let bytes = root
        .file_name()
        .map(OsStrExt::as_bytes)
        .unwrap_or(b"/");
    bytes
        .iter()
        .map(|&b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-') {
                b as char
            } else {
                '_'
            }
        })
        .collect()
}

pub(crate) fn is_printable(s: &str) -> bool {
    s.chars()
        .all(|c| !c.is_control() && !matches!(c, '\u{2028}' | '\u{2029}'))
}

pub(crate) fn next_flag_value<'a>(
    args: &'a [String],
    idx: &mut usize,
    flag: &str,
) -> Res<&'a str> {
    *idx += 1;
    args.get(*idx)
        .map(String::as_str)
        .ok_or_else(|| format!("{flag} requires a value"))
}

#[cfg(test)]
mod tests {
    use super::gate::{
        conclusion, format_tsv_row, load_budget, parse_gate_duration, parse_tsv_row,
        recent_median, run_gate_with, CargoSummary, GateOpts, OutputLines,
    };
    use super::step::{
        inputs_digest, key_digest_with_timeout, repo_identity, run_step_with, run_steps_with,
        StepOpts,
    };
    use super::*;
    use crate::review::{sha256_bytes, sha256_hex, Sha256};
    use serde_json::Value;
    use std::fs;
    use std::process::Command;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    fn make_temp_dir(tag: &str) -> PathBuf {
        let ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = env::temp_dir().join(format!(
            "delegate-step-gate-{tag}-{}-{ns}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn git_ok(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn init_sample_repo(dir: &Path) {
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::create_dir_all(dir.join("docs")).unwrap();
        fs::write(dir.join("src/lib.rs"), "fn a() {}\n").unwrap();
        fs::write(dir.join("docs/a.md"), "doc\n").unwrap();
        fs::write(dir.join(".gitignore"), "target/\n").unwrap();
        git_ok(dir, &["init", "-q"]);
        git_ok(dir, &["add", "-A"]);
        git_ok(
            dir,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "-m",
                "first",
            ],
        );
    }

    #[test]
    fn streaming_sha256_matches_single_shot_and_nist_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // Exercise 55, 56, 63, 64, 65, and multi-block chunking boundaries.
        for len in [0usize, 1, 55, 56, 63, 64, 65, 119, 120, 128, 300] {
            let data: Vec<u8> = (0..len).map(|i| (i.wrapping_mul(31) & 0xff) as u8).collect();
            let one_shot = sha256_bytes(&data);
            for step in [1usize, 7, 13, 64] {
                let mut h = Sha256::new();
                for chunk in data.chunks(step) {
                    h.update(chunk);
                }
                assert_eq!(h.finalize(), one_shot, "mismatch at len={len}, step={step}");
            }
        }
    }

    #[test]
    fn sanitize_repo_basename_matches_shell_tr() {
        assert_eq!(sanitize_repo_basename(Path::new("/tmp/fake-repo")), "fake-repo");
        assert_eq!(
            sanitize_repo_basename(Path::new("/tmp/my repo+1.0_test")),
            "my_repo_1.0_test"
        );
        assert_eq!(sanitize_repo_basename(Path::new("/")), "_");
    }

    #[test]
    fn step_digests_match_step_py_byte_for_byte() {
        let root = make_temp_dir("py-parity");
        let repo = root.join("repo");
        fs::create_dir_all(&repo).unwrap();
        init_sample_repo(&repo);
        // Dirty edit + untracked file + ignored file + deleted tracked file.
        fs::write(repo.join("src/lib.rs"), "fn b() {}\n").unwrap();
        fs::write(repo.join("src/new.rs"), "fn c() {}\n").unwrap();
        fs::create_dir_all(repo.join("target")).unwrap();
        fs::write(repo.join("target/ignored.txt"), "ignored\n").unwrap();
        fs::remove_file(repo.join("docs/a.md")).unwrap();

        let step_py = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../skills/iteration-speed/scripts/step.py");
        let py_out = Command::new("python3")
            .arg("-c")
            .arg(
                "import importlib.util, json, pathlib, sys; \
                 spec = importlib.util.spec_from_file_location('step', sys.argv[1]); \
                 mod = importlib.util.module_from_spec(spec); spec.loader.exec_module(mod); \
                 root = pathlib.Path(sys.argv[2]); \
                 print(json.dumps({ \
                   'inputs_all': mod.inputs_digest(root, [], []), \
                   'inputs_scoped': mod.inputs_digest(root, ['src'], ['src/new.rs']), \
                   'key_empty': mod.key_digest([]), \
                   'key_two': mod.key_digest(['printf hello', 'echo v1']), \
                   'repo': mod.repo_identity(root), \
                 }))",
            )
            .arg(&step_py)
            .arg(&repo)
            .output()
            .unwrap();
        assert!(
            py_out.status.success(),
            "python3 failed: {}",
            String::from_utf8_lossy(&py_out.stderr)
        );
        let expected: Value = serde_json::from_slice(&py_out.stdout).unwrap();

        assert_eq!(
            inputs_digest(&repo, &[], &[]).unwrap(),
            expected["inputs_all"].as_str().unwrap()
        );
        assert_eq!(
            inputs_digest(&repo, &["src".to_string()], &["src/new.rs".to_string()]).unwrap(),
            expected["inputs_scoped"].as_str().unwrap()
        );
        assert_eq!(
            key_digest_with_timeout(&[], Duration::from_secs(30)),
            expected["key_empty"].as_str().unwrap()
        );
        assert_eq!(
            key_digest_with_timeout(
                &["printf hello".to_string(), "echo v1".to_string()],
                Duration::from_secs(30)
            ),
            expected["key_two"].as_str().unwrap()
        );
        assert_eq!(repo_identity(&repo), expected["repo"].as_str().unwrap());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn step_reuse_include_exclude_key_force_and_no_failure_reuse() {
        let root = make_temp_dir("step-reuse");
        let repo = root.join("repo");
        let state = root.join("state");
        fs::create_dir_all(&repo).unwrap();
        init_sample_repo(&repo);
        let counter = root.join("runs");

        let make_opts = |name: &str,
                         includes: Vec<&str>,
                         excludes: Vec<&str>,
                         keys: Vec<&str>,
                         force: bool,
                         cmd: Vec<String>| StepOpts {
            name: name.to_string(),
            includes: includes.into_iter().map(String::from).collect(),
            excludes: excludes.into_iter().map(String::from).collect(),
            keys: keys.into_iter().map(String::from).collect(),
            force,
            repo: None,
            json: false,
            command: cmd,
        };

        let count_cmd = vec![
            "sh".to_string(),
            "-c".to_string(),
            format!("echo x >> {}", counter.display()),
        ];

        // 1. First pass runs.
        let r1 = run_step_with(
            &make_opts("rust", vec![], vec!["docs/"], vec!["echo v1"], false, count_cmd.clone()),
            &state,
            &repo,
        )
        .unwrap();
        assert_eq!(r1.exit, 0);
        assert!(!r1.reused);

        // 2. Identical inputs -> reused.
        let r2 = run_step_with(
            &make_opts("rust", vec![], vec!["docs/"], vec!["echo v1"], false, count_cmd.clone()),
            &state,
            &repo,
        )
        .unwrap();
        assert_eq!(r2.exit, 0);
        assert!(r2.reused);

        // 3. Excluded path changed -> still reused.
        fs::write(repo.join("docs/a.md"), "doc changed\n").unwrap();
        let r3 = run_step_with(
            &make_opts("rust", vec![], vec!["docs/"], vec!["echo v1"], false, count_cmd.clone()),
            &state,
            &repo,
        )
        .unwrap();
        assert!(r3.reused);

        // 4. Scoped include dirty edit -> reruns.
        fs::write(repo.join("src/lib.rs"), "fn b() {}\n").unwrap();
        let r4 = run_step_with(
            &make_opts("rust", vec!["src"], vec![], vec!["echo v1"], false, count_cmd.clone()),
            &state,
            &repo,
        )
        .unwrap();
        assert!(!r4.reused);

        // 5. Same include -> reused.
        let r5 = run_step_with(
            &make_opts("rust", vec!["src"], vec![], vec!["echo v1"], false, count_cmd.clone()),
            &state,
            &repo,
        )
        .unwrap();
        assert!(r5.reused);

        // 6. Key changed -> reruns.
        let r6 = run_step_with(
            &make_opts("rust", vec!["src"], vec![], vec!["echo v2"], false, count_cmd.clone()),
            &state,
            &repo,
        )
        .unwrap();
        assert!(!r6.reused);

        // 7. --force -> reruns.
        let r7 = run_step_with(
            &make_opts("rust", vec!["src"], vec![], vec!["echo v2"], true, count_cmd.clone()),
            &state,
            &repo,
        )
        .unwrap();
        assert!(!r7.reused);

        assert_eq!(fs::read_to_string(&counter).unwrap().lines().count(), 4);

        // 8. Failures are never reused (and invalidate earlier pass for same inputs).
        let fail_cmd = vec!["sh".to_string(), "-c".to_string(), "exit 4".to_string()];
        let f1 = run_step_with(
            &make_opts("flaky", vec![], vec![], vec![], false, fail_cmd.clone()),
            &state,
            &repo,
        )
        .unwrap();
        assert_eq!(f1.exit, 4);
        assert!(!f1.reused);
        let f2 = run_step_with(
            &make_opts("flaky", vec![], vec![], vec![], false, fail_cmd),
            &state,
            &repo,
        )
        .unwrap();
        assert_eq!(f2.exit, 4);
        assert!(!f2.reused);

        // 9. `steps` report lists both steps and survives corrupted lines.
        common::append(state.join("steps.jsonl"), "not json\n").unwrap();
        let report = run_steps_with(&state, &repo);
        assert_eq!(report.steps.len(), 2);
        assert_eq!(report.steps[0].name, "flaky");
        assert!(report.steps[0].median_5_passes.is_none());
        assert_eq!(report.steps[1].name, "rust");
        assert!(report.steps[1].median_5_passes.is_some());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn gate_duration_parsing_matches_gate_py() {
        assert!((parse_gate_duration("10").unwrap() - 10.0).abs() < 1e-9);
        assert!((parse_gate_duration("500ms").unwrap() - 0.5).abs() < 1e-9);
        assert!((parse_gate_duration("1m30s").unwrap() - 90.0).abs() < 1e-9);
        assert!((parse_gate_duration("1h2m3s400ms").unwrap() - 3723.4).abs() < 1e-9);
        assert!((parse_gate_duration("1d").unwrap() - 86400.0).abs() < 1e-9);
        assert!((parse_gate_duration("0.000001s").unwrap() - 0.000001).abs() < 1e-12);
        for bad in ["", "bogus", "0s", "-1m", "NaN", "1m 30s", "1m30", "inf", ".5s", "1.s"] {
            assert!(parse_gate_duration(bad).is_err(), "expected error for {bad:?}");
        }
    }

    #[test]
    fn gate_budget_precedence_cli_over_delegate_json_over_iteration_speed_json() {
        let root = make_temp_dir("budget-prec");
        fs::write(
            root.join(".iteration-speed.json"),
            r#"{"gates":{"full":"10m","quick":"30s"}}"#,
        )
        .unwrap();
        fs::write(
            root.join(".delegate.json"),
            r#"{"gates":{"full":"5m"}}"#,
        )
        .unwrap();

        // CLI overrides everything.
        assert!((load_budget(&root, "full", Some("1m30s")).unwrap().unwrap() - 90.0).abs() < 1e-9);
        // .delegate.json overrides .iteration-speed.json for `full`.
        assert!((load_budget(&root, "full", None).unwrap().unwrap() - 300.0).abs() < 1e-9);
        // `quick` falls back to .iteration-speed.json.
        assert!((load_budget(&root, "quick", None).unwrap().unwrap() - 30.0).abs() < 1e-9);
        // Unconfigured gate returns None.
        assert!(load_budget(&root, "other", None).unwrap().is_none());

        // Non-string budget value fails validation.
        fs::write(root.join(".delegate.json"), r#"{"gates":{"bad":12}}"#).unwrap();
        assert!(load_budget(&root, "bad", None).is_err());

        // .delegate.json without `gates` still falls back to .iteration-speed.json.
        fs::write(root.join(".delegate.json"), r#"{"maxRework":2}"#).unwrap();
        assert!((load_budget(&root, "full", None).unwrap().unwrap() - 600.0).abs() < 1e-9);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn gate_conclusion_over_budget_and_regression_boundaries() {
        // Exact budget boundary is not over budget.
        let (code, msgs, over, reg) = conclusion(10.0, Some(10.0), 0, None);
        assert_eq!((code, msgs.len(), over, reg), (0, 0, false, false));

        // Exact 1.3x baseline is not regression.
        let (code, msgs, over, reg) = conclusion(13.0, None, 0, Some(10.0));
        assert_eq!((code, msgs.len(), over, reg), (0, 0, false, false));

        // > 30% regression prints warning without changing exit code.
        let (code, msgs, over, reg) = conclusion(13.01, Some(20.0), 0, Some(10.0));
        assert_eq!((code, over, reg), (0, false, true));
        assert_eq!(msgs.len(), 1);
        assert!(msgs[0].contains("Gate regression"));

        // Command passed but exceeded budget -> exit code 3.
        let (code, msgs, over, reg) = conclusion(12.0, Some(10.0), 0, None);
        assert_eq!((code, over, reg), (3, true, false));
        assert!(msgs[0].contains("Gate over budget"));
        assert!(msgs[0].contains("20.0%"));
        assert!(msgs[0].contains("SKILL.md"));

        // Command failed AND exceeded budget -> keep command exit code, no over-budget message.
        let (code, msgs, over, reg) = conclusion(12.0, Some(10.0), 7, None);
        assert_eq!((code, msgs.len(), over, reg), (7, 0, false, false));
    }

    #[test]
    fn gate_tsv_quoting_and_recent_median_even_odd() {
        let root = make_temp_dir("tsv-median");
        let log = root.join("repo.tsv");
        let mut content = String::new();
        // 6 passing records for `full` -> last 5 are 1, 2, 3, 4, 5 -> median 3.0.
        for s in ["100", "1", "2", "3", "4", "5"] {
            content.push_str(&format_tsv_row(&["UTC", s, "0", "gate", "full", "{}"]));
        }
        // Failed, other gate, non-gate, invalid float must all be ignored.
        content.push_str(&format_tsv_row(&["UTC", "999", "7", "gate", "full", "{}"]));
        content.push_str(&format_tsv_row(&["UTC", "999", "0", "gate", "other", "{}"]));
        content.push_str(&format_tsv_row(&["UTC", "999", "0", "cwd", "full"]));
        content.push_str(&format_tsv_row(&["UTC", "bogus", "0", "gate", "full", "{}"]));
        // Even count (2 entries: 2.0, 4.0) for `even` -> median 3.0.
        content.push_str(&format_tsv_row(&[
            "UTC",
            "2.0",
            "0",
            "gate",
            "even",
            r#"{"binary_seconds":[1.0],"test_seconds":[]}"#,
        ]));
        content.push_str(&format_tsv_row(&["UTC", "4.0", "0", "gate", "even", "{}"]));
        fs::write(&log, &content).unwrap();

        assert_eq!(recent_median(&log, "full"), Some(3.0));
        assert_eq!(recent_median(&log, "even"), Some(3.0));
        assert_eq!(recent_median(&log, "other"), Some(999.0));
        assert_eq!(recent_median(&log, "missing"), None);

        // Verify RFC 4180 quote round-trip for JSON column.
        let line = format_tsv_row(&[
            "UTC",
            "1.0",
            "0",
            "gate",
            "default",
            r#"{"binary_seconds":[20],"test_seconds":[12.3]}"#,
        ]);
        assert!(line.contains("\"{{\"\"binary_seconds\"\"") || line.contains("\"{\"\"binary_seconds\"\""));
        let parsed = parse_tsv_row(line.trim_end_matches('\n'));
        assert_eq!(parsed.len(), 6);
        assert_eq!(parsed[5], r#"{"binary_seconds":[20],"test_seconds":[12.3]}"#);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn gate_cargo_summary_handles_ansi_split_streams_and_top_five() {
        let mut summary = CargoSummary::default();
        let mut stderr = OutputLines::default();
        let mut stdout = OutputLines::default();
        stderr.feed(
            b"\x1b[32m     Running unittests src/lib.rs (target/debug/deps/sample-123)\x1b[0m\n",
            false,
            &mut summary,
        );
        stdout.feed(b"test sample::slow ... ok <1.", false, &mut summary);
        stdout.feed(
            b"23s>\ntest result: ok. 1 passed; 0 failed; finished in 2.34s",
            true,
            &mut summary,
        );
        let (bins, tests) = summary.slowest();
        assert_eq!(bins, vec![(2.34, "sample-123".to_string())]);
        assert_eq!(tests, vec![(1.23, "sample::slow".to_string())]);

        // Unmatched/huge lines do not crash or leak into slowest.
        let mut unknown = CargoSummary::default();
        for line in [
            "ordinary output",
            "finished in 100s",
            "test malformed ... ok <oops>",
            "Running custom (target/debug/custom)",
        ] {
            unknown.feed(line);
        }
        assert_eq!(unknown.slowest(), (vec![], vec![]));
        let mut parser = OutputLines::default();
        parser.feed(&vec![b'x'; 70000], false, &mut unknown);
        assert!(parser.pending_len() <= 65536);
        parser.feed(b"\n", true, &mut unknown);
        assert_eq!(unknown.slowest(), (vec![], vec![]));
    }

    #[test]
    fn gate_end_to_end_records_cpu_and_over_budget_exit_3() {
        let root = make_temp_dir("gate-e2e");
        let repo = root.join("fake-repo");
        let state = root.join("state");
        fs::create_dir_all(&repo).unwrap();

        let opts = GateOpts {
            name: "full".to_string(),
            budget: Some("0.000001s".to_string()),
            repo: None,
            json: true,
            command: vec!["sh".to_string(), "-c".to_string(), "exit 0".to_string()],
        };
        let res = run_gate_with(&opts, &state, &repo).unwrap();
        assert_eq!(res.exit, 3);
        assert_eq!(res.command_exit, 0);
        assert!(res.over_budget);
        #[cfg(unix)]
        assert!(res.cpu.is_some());

        let tsv = fs::read_to_string(state.join("fake-repo.tsv")).unwrap();
        let row = parse_tsv_row(tsv.lines().last().unwrap());
        assert_eq!(row.len(), 6);
        assert_eq!(&row[2..5], &["0", "gate", "full"]);

        let _ = fs::remove_dir_all(&root);
    }
}
