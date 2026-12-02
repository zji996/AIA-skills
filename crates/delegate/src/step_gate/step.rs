//! Native implementation of `delegate step` and `delegate steps`,
//! 100% compatible with `skills/iteration-speed/scripts/step.py`.

use super::{is_printable, iteration_speed_state_dir, next_flag_value, resolve_repo_root};
use crate::common::{self, Res};
use crate::review::{sha256_bytes, Sha256};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub(crate) struct StepOpts {
    pub name: String,
    pub includes: Vec<String>,
    pub excludes: Vec<String>,
    pub keys: Vec<String>,
    pub force: bool,
    pub repo: Option<String>,
    pub json: bool,
    pub command: Vec<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct StepOutcome {
    pub name: String,
    pub repo: String,
    pub reused: bool,
    pub exit: i32,
    pub seconds: f64,
    pub at: String,
    pub inputs: Option<String>,
    pub key: String,
}

#[derive(Debug, Clone)]
pub(crate) struct StepReportEntry {
    pub name: String,
    pub last: String,
    pub exit: i64,
    pub seconds: f64,
    pub median_5_passes: Option<f64>,
}

#[derive(Debug, Clone)]
pub(crate) struct StepsReport {
    pub repo: String,
    pub steps: Vec<StepReportEntry>,
}

fn parse_step_args(args: &[String]) -> Res<StepOpts> {
    let Some(sep) = args.iter().position(|a| a == "--") else {
        return Err("step requires -- COMMAND".into());
    };
    let flags = &args[..sep];
    let command = args[sep + 1..].to_vec();
    if command.is_empty() {
        return Err("step requires a command".into());
    }

    let mut name: Option<String> = None;
    let mut includes = Vec::new();
    let mut excludes = Vec::new();
    let mut keys = Vec::new();
    let mut force = false;
    let mut repo: Option<String> = None;
    let mut json_mode = false;

    let mut i = 0;
    while i < flags.len() {
        let arg = flags[i].as_str();
        if let Some(v) = arg.strip_prefix("--name=") {
            name = Some(v.to_string());
        } else if arg == "--name" {
            name = Some(next_flag_value(flags, &mut i, "--name")?.to_string());
        } else if let Some(v) = arg.strip_prefix("--include=") {
            includes.push(v.to_string());
        } else if arg == "--include" {
            includes.push(next_flag_value(flags, &mut i, "--include")?.to_string());
        } else if let Some(v) = arg.strip_prefix("--exclude=") {
            excludes.push(v.to_string());
        } else if arg == "--exclude" {
            excludes.push(next_flag_value(flags, &mut i, "--exclude")?.to_string());
        } else if let Some(v) = arg.strip_prefix("--key=") {
            keys.push(v.to_string());
        } else if arg == "--key" {
            keys.push(next_flag_value(flags, &mut i, "--key")?.to_string());
        } else if arg == "--force" {
            force = true;
        } else if let Some(v) = arg.strip_prefix("--repo=") {
            repo = Some(v.to_string());
        } else if arg == "--repo" {
            repo = Some(next_flag_value(flags, &mut i, "--repo")?.to_string());
        } else if arg == "--json" {
            json_mode = true;
        } else {
            return Err(format!("unrecognized step argument: {arg}"));
        }
        i += 1;
    }

    let name = name.ok_or_else(|| "step requires --name NAME".to_string())?;
    if name.is_empty() || !is_printable(&name) {
        return Err("name must be nonempty and contain no control characters".into());
    }

    Ok(StepOpts {
        name,
        includes,
        excludes,
        keys,
        force,
        repo,
        json: json_mode,
        command,
    })
}

fn pathspecs(includes: &[String], excludes: &[String]) -> Vec<String> {
    let mut specs = if includes.is_empty() {
        vec![".".to_string()]
    } else {
        includes.to_vec()
    };
    for ex in excludes {
        specs.push(format!(":(exclude){ex}"));
    }
    specs
}

fn git_bytes(root: &Path, fixed: &[&str], specs: &[String]) -> Res<Vec<u8>> {
    let mut cmd = common::git_command();
    cmd.arg("-C").arg(root).args(fixed).arg("--").args(specs);
    let out = common::cmd_output(cmd)?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(out.stdout)
}

/// Digest of the scoped tree as it is on disk, including uncommitted edits.
/// Matches `skills/iteration-speed/scripts/step.py::inputs_digest` byte-for-byte.
pub(crate) fn inputs_digest(
    root: &Path,
    includes: &[String],
    excludes: &[String],
) -> Res<String> {
    let specs = pathspecs(includes, excludes);
    let mut digest = Sha256::new();
    digest.update(b"iteration-speed.step.v1\n");
    digest.update(&git_bytes(root, &["ls-files", "-s", "-z"], &specs)?);

    let changed = git_bytes(root, &["diff", "--name-only", "-z", "HEAD"], &specs)?;
    let untracked = git_bytes(
        root,
        &["ls-files", "-o", "--exclude-standard", "-z"],
        &specs,
    )?;

    let mut names: BTreeSet<Vec<u8>> = BTreeSet::new();
    for buf in [&changed, &untracked] {
        for part in buf.split(|&b| b == 0) {
            if !part.is_empty() {
                names.insert(part.to_vec());
            }
        }
    }

    for name in names {
        let path = root.join(OsStr::from_bytes(&name));
        digest.update(&name);
        digest.update(b"\0");
        if path.is_file() {
            match fs::read(&path) {
                Ok(bytes) => digest.update(&sha256_bytes(&bytes)),
                Err(_) => digest.update(b"?"),
            }
        } else {
            digest.update(b"-");
        }
    }

    Ok(digest.finalize_hex())
}

fn run_key_command(command: &str, timeout: Duration) -> Vec<u8> {
    let mut child = match Command::new("sh")
        .arg("-c")
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return b"?".to_vec(),
    };

    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return b"?".to_vec();
    };

    let deadline = Instant::now() + timeout;
    let fd = stdout.as_raw_fd();
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];

    loop {
        let now = Instant::now();
        if now >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return b"?".to_vec();
        }
        let rem_ms = (deadline - now).as_millis().min(i32::MAX as u128) as i32;
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, rem_ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            let _ = child.kill();
            let _ = child.wait();
            return b"?".to_vec();
        }
        if rc == 0 {
            let _ = child.kill();
            let _ = child.wait();
            return b"?".to_vec();
        }
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n > 0 {
            out.extend_from_slice(&buf[..n as usize]);
        } else if n == 0 {
            break;
        } else {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
    }
    drop(stdout);

    loop {
        match child.try_wait() {
            Ok(Some(_)) => return out,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return b"?".to_vec();
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => return b"?".to_vec(),
        }
    }
}

/// Tool versions or host facts that also decide whether a pass still holds.
/// Matches `skills/iteration-speed/scripts/step.py::key_digest` byte-for-byte.
pub(crate) fn key_digest_with_timeout(commands: &[String], timeout: Duration) -> String {
    let mut digest = Sha256::new();
    digest.update(b"iteration-speed.key.v1\n");
    for command in commands {
        let output = run_key_command(command, timeout);
        digest.update(command.as_bytes());
        digest.update(b"\0");
        digest.update(&output);
        digest.update(b"\0");
    }
    digest.finalize_hex()
}

/// Same project across clones and worktrees: hash of sorted root commit(s).
/// Matches `skills/iteration-speed/scripts/step.py::repo_identity` byte-for-byte.
pub(crate) fn repo_identity(root: &Path) -> String {
    match common::git(root, &["rev-list", "--max-parents=0", "HEAD"]) {
        Ok(stdout) => {
            let mut roots: Vec<&[u8]> = stdout
                .split(|b| b.is_ascii_whitespace())
                .filter(|s| !s.is_empty())
                .collect();
            roots.sort_unstable();
            let mut digest = Sha256::new();
            for r in roots {
                digest.update(r);
            }
            digest.finalize_hex()[..16].to_string()
        }
        Err(_) => {
            let mut digest = Sha256::new();
            digest.update(root.as_os_str().as_bytes());
            digest.finalize_hex()[..16].to_string()
        }
    }
}

fn read_records(log: &Path) -> Vec<Value> {
    let Ok(bytes) = fs::read(log) else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&bytes);
    let mut rows = Vec::new();
    for line in text.lines() {
        if let Ok(val) = serde_json::from_str::<Value>(line) {
            if val.is_object() {
                rows.push(val);
            }
        }
    }
    rows
}

fn append_record(log: &Path, row: &Value) {
    let res: io::Result<()> = (|| {
        if let Some(parent) = log.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut line = serde_json::to_string(row)
            .map_err(|e| io::Error::other(e.to_string()))?;
        line.push('\n');
        let mut file = OpenOptions::new().create(true).append(true).open(log)?;
        file.write_all(line.as_bytes())
    })();
    if let Err(err) = res {
        eprintln!("step: cannot record ({err}); result not saved");
    }
}

fn dup_stderr_stdio() -> Stdio {
    let fd = unsafe { libc::dup(libc::STDERR_FILENO) };
    if fd >= 0 {
        let file = unsafe { File::from_raw_fd(fd) };
        Stdio::from(file)
    } else {
        Stdio::null()
    }
}

pub(crate) fn run_step_with(
    opts: &StepOpts,
    state_dir: &Path,
    root: &Path,
) -> Res<StepOutcome> {
    let log = state_dir.join("steps.jsonl");
    let force = opts.force;
    let inputs = inputs_digest(root, &opts.includes, &opts.excludes).ok();
    let key = key_digest_with_timeout(&opts.keys, Duration::from_secs(30));
    let repo = repo_identity(root);

    if let Some(ref inputs_val) = inputs {
        if !force {
            let records = read_records(&log);
            let latest = records.iter().rev().find(|row| {
                row.get("repo").and_then(Value::as_str) == Some(repo.as_str())
                    && row.get("name").and_then(Value::as_str) == Some(opts.name.as_str())
            });
            if let Some(last) = latest {
                if last.get("exit").and_then(Value::as_i64) == Some(0)
                    && last.get("inputs").and_then(Value::as_str) == Some(inputs_val.as_str())
                    && last.get("key").and_then(Value::as_str) == Some(key.as_str())
                {
                    let at = last
                        .get("at")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let seconds = last.get("seconds").and_then(Value::as_f64).unwrap_or(0.0);
                    return Ok(StepOutcome {
                        name: opts.name.clone(),
                        repo,
                        reused: true,
                        exit: 0,
                        seconds,
                        at,
                        inputs,
                        key,
                    });
                }
            }
        }
    }

    let started = Instant::now();
    let mut cmd = Command::new(&opts.command[0]);
    cmd.args(&opts.command[1..]);
    if opts.json {
        cmd.stdout(dup_stderr_stdio());
    }
    let status = match cmd.status() {
        Ok(st) => st
            .code()
            .unwrap_or_else(|| st.signal().map(|s| 128 + s).unwrap_or(1)),
        Err(err) => {
            eprintln!("step: {err}");
            if err.kind() == io::ErrorKind::NotFound {
                127
            } else {
                126
            }
        }
    };
    let elapsed = started.elapsed().as_secs_f64();
    let rounded = (elapsed * 1000.0).round() / 1000.0;
    let at = common::iso();

    let row = json!({
        "at": at,
        "repo": repo,
        "name": opts.name,
        "exit": status,
        "seconds": rounded,
        "inputs": inputs,
        "key": key,
    });
    append_record(&log, &row);

    Ok(StepOutcome {
        name: opts.name.clone(),
        repo,
        reused: false,
        exit: status,
        seconds: elapsed,
        at,
        inputs,
        key,
    })
}

pub fn step_command(args: &[String]) -> Res<i32> {
    let mut opts = parse_step_args(args)?;
    if env::var("ITERATION_SPEED_FORCE").ok().as_deref() == Some("1") {
        opts.force = true;
    }
    let root = resolve_repo_root(opts.repo.as_deref())?;
    let state_dir = iteration_speed_state_dir();
    let outcome = run_step_with(&opts, &state_dir, &root)?;

    if opts.json {
        let rounded = (outcome.seconds * 1000.0).round() / 1000.0;
        let payload = json!({
            "name": outcome.name,
            "repo": outcome.repo,
            "reused": outcome.reused,
            "exit": outcome.exit,
            "seconds": rounded,
            "at": outcome.at,
            "inputs": outcome.inputs,
            "key": outcome.key,
        });
        println!("{payload}");
    } else if outcome.reused {
        eprintln!(
            "{} reused (passed {}, {:.1}s)",
            outcome.name, outcome.at, outcome.seconds
        );
    } else {
        eprintln!(
            "{} exit={} {:.1}s",
            outcome.name, outcome.exit, outcome.seconds
        );
    }

    Ok(outcome.exit)
}

pub(crate) fn run_steps_with(state_dir: &Path, root: &Path) -> StepsReport {
    let log = state_dir.join("steps.jsonl");
    let repo = repo_identity(root);
    let mut grouped: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for row in read_records(&log) {
        if row.get("repo").and_then(Value::as_str) == Some(repo.as_str()) {
            let name = row
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("None")
                .to_string();
            grouped.entry(name).or_default().push(row);
        }
    }

    let mut steps = Vec::with_capacity(grouped.len());
    for (name, rows) in grouped {
        let passing: Vec<f64> = rows
            .iter()
            .filter(|r| r.get("exit").and_then(Value::as_i64) == Some(0))
            .map(|r| r.get("seconds").and_then(Value::as_f64).unwrap_or(0.0))
            .collect();
        let mut last_five: Vec<f64> = passing
            .iter()
            .rev()
            .take(5)
            .copied()
            .collect();
        last_five.sort_by(f64::total_cmp);
        let median_5_passes = if last_five.is_empty() {
            None
        } else {
            Some(last_five[last_five.len() / 2])
        };
        let last = rows.last().unwrap();
        steps.push(StepReportEntry {
            name,
            last: last
                .get("at")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            exit: last.get("exit").and_then(Value::as_i64).unwrap_or(0),
            seconds: last.get("seconds").and_then(Value::as_f64).unwrap_or(0.0),
            median_5_passes,
        });
    }

    StepsReport { repo, steps }
}

pub fn steps_command(args: &[String]) -> Res<i32> {
    let mut repo: Option<String> = None;
    let mut json_mode = false;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if let Some(v) = arg.strip_prefix("--repo=") {
            repo = Some(v.to_string());
        } else if arg == "--repo" {
            repo = Some(next_flag_value(args, &mut i, "--repo")?.to_string());
        } else if arg == "--json" {
            json_mode = true;
        } else {
            return Err(format!("unrecognized steps argument: {arg}"));
        }
        i += 1;
    }

    let root = resolve_repo_root(repo.as_deref())?;
    let state_dir = iteration_speed_state_dir();
    let report = run_steps_with(&state_dir, &root);

    if json_mode {
        let items: Vec<Value> = report
            .steps
            .iter()
            .map(|s| {
                json!({
                    "name": s.name,
                    "last": s.last,
                    "exit": s.exit,
                    "seconds": s.seconds,
                    "median5Passes": s.median_5_passes,
                })
            })
            .collect();
        println!("{}", json!({ "repo": report.repo, "steps": items }));
        return Ok(0);
    }

    if report.steps.is_empty() {
        println!("no step records for this repository");
        return Ok(0);
    }

    println!("step\tlast\texit\tseconds\tmedian(5 passes)");
    for s in report.steps {
        let med = s
            .median_5_passes
            .map(|v| format!("{v}"))
            .unwrap_or_default();
        println!("{}\t{}\t{}\t{}\t{}", s.name, s.last, s.exit, s.seconds, med);
    }
    Ok(0)
}
