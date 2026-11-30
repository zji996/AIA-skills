import json
import importlib.util
import os
import pty
import re
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
# Black-box conformance suite (docs/delegate-spec.md): every test drives the CLI as a subprocess, so any
# implementation can be checked by pointing DELEGATE_BIN at its executable.
# By default the suite builds crates/delegate and tests that, so a passing run always covers the current
# source; the installed skills/delegate/bin/delegate is only used when there is no source or no cargo.


def source_binary():
    crate = ROOT / "crates/delegate"
    if not (crate / "Cargo.toml").is_file() or not shutil.which("cargo"):
        return None
    built = subprocess.run(["cargo", "build", "--locked", "--quiet", "--message-format=json-render-diagnostics"],
                           cwd=crate, stdout=subprocess.PIPE, text=True)
    if built.returncode:
        raise RuntimeError("cargo build of crates/delegate failed")
    for line in built.stdout.splitlines():
        event = json.loads(line)
        if event.get("reason") == "compiler-artifact" and event.get("executable") \
                and event["target"]["name"] == "delegate":
            return Path(event["executable"])
    raise RuntimeError("cargo build of crates/delegate produced no delegate executable")


DELEGATE = Path(os.environ.get("DELEGATE_BIN") or source_binary() or ROOT / "skills/delegate/bin/delegate").resolve()
if not os.environ.get("DELEGATE_BIN") and DELEGATE == (ROOT / "skills/delegate/bin/delegate").resolve():
    print(f"note: no cargo or crates/delegate; testing the installed {DELEGATE}", file=sys.stderr)
if not os.access(DELEGATE, os.X_OK):
    raise RuntimeError(f"{DELEGATE} is missing: install cargo, set DELEGATE_BIN, or run scripts/fetch-binary.sh delegate")


def _live_state_workers(state_home: Path) -> list[int]:
    """Return PIDs of detached `delegate` background workers (`_gc-worker`, `_merge-worker`,
    `_supervise`, etc.) still running against this test's isolated `XDG_STATE_HOME`.
    Catches workers that were just spawned and have not yet acquired `.gc-worker.lock`."""
    proc = Path("/proc")
    if not proc.is_dir():
        return []
    needle = f"XDG_STATE_HOME={state_home}\0".encode()
    self_pid = os.getpid()
    live = []
    try:
        entries = os.listdir(proc)
    except OSError:
        return []
    for name in entries:
        if not name.isdigit():
            continue
        pid = int(name)
        if pid == self_pid:
            continue
        try:
            comm = (proc / name / "comm").read_bytes().strip()
            if not comm.startswith(b"delegate"):
                continue
            env = (proc / name / "environ").read_bytes()
            if needle in env:
                live.append(pid)
        except OSError:
            continue
    return live


def settle_supervisors(runs_dir, seconds=10.0):
    deadline = time.monotonic() + seconds
    work_dir = Path(runs_dir).parent
    state_home = work_dir / "state"
    pids = list(Path(runs_dir).glob("*/pid")) if Path(runs_dir).is_dir() else []
    while pids and time.monotonic() < deadline:
        pids = [p for p in pids if not process_gone(p)]
        if pids:
            time.sleep(0.05)
    # Wait for detached background workers (`_gc-worker`, `_merge-worker`, etc.) bound to this
    # test's isolated XDG_STATE_HOME — even if they have not yet created `.gc-worker.lock`.
    while time.monotonic() < deadline and _live_state_workers(state_home):
        time.sleep(0.03)
    gc_lock = state_home / "delegate" / ".gc-worker.lock"
    premerge_locks = list((state_home / "delegate" / "premerge").glob("*.lock")) \
        if (state_home / "delegate" / "premerge").is_dir() else []
    lock_files = [p for p in [gc_lock, *premerge_locks] if p.is_file()]
    if lock_files:
        import fcntl
        for lock_file in lock_files:
            while time.monotonic() < deadline:
                try:
                    with open(lock_file, "r+") as fh:
                        fcntl.flock(fh.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
                        fcntl.flock(fh.fileno(), fcntl.LOCK_UN)
                    break
                except BlockingIOError:
                    time.sleep(0.03)
                except OSError:
                    break
    while time.monotonic() < deadline and _live_state_workers(state_home):
        time.sleep(0.03)


def process_gone(pid_file):
    try:
        pid = int(Path(pid_file).read_text())
    except (OSError, ValueError):
        return True
    try:
        return Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()[0] == "Z"
    except OSError:
        return True


DEFAULT_WAIT_IGNORE = (FileNotFoundError, json.JSONDecodeError, ValueError)


def wait_until(condition, what, timeout=10, interval=0.05, ignore=DEFAULT_WAIT_IGNORE):
    """Poll `condition` using monotonic time, tolerating transient read errors until timeout."""
    deadline = time.monotonic() + timeout
    last_exc = None
    while True:
        try:
            value = condition()
            if value:
                return value
            last_exc = None
        except ignore as exc:
            last_exc = exc
        if time.monotonic() >= deadline:
            detail = f" (last error: {type(last_exc).__name__}: {last_exc})" if last_exc is not None else ""
            raise AssertionError(f"timed out waiting for {what}{detail}")
        time.sleep(interval)


def wait_text(path, predicate, what=None, timeout=10, interval=0.05, encoding="utf-8"):
    """Wait until file `path` matches substring or callable `predicate(text)`, returning its text."""
    target = Path(path)
    check = (lambda text: predicate in text) if isinstance(predicate, str) else predicate
    matched = []

    def _read():
        text = target.read_text(encoding=encoding)
        if check(text):
            matched.append(text)
            return True
        return False

    wait_until(_read, what or f"{target} to match", timeout=timeout, interval=interval)
    return matched[-1]


def wait_json(path, predicate=None, what=None, timeout=10, interval=0.05, encoding="utf-8"):
    """Wait until JSON file `path` parses and satisfies optional `predicate(doc)`, returning the doc."""
    target = Path(path)
    matched = []

    def _read():
        doc = json.loads(target.read_text(encoding=encoding))
        if predicate is None or predicate(doc):
            matched.append(doc)
            return True
        return False

    wait_until(_read, what or f"{target} JSON", timeout=timeout, interval=interval)
    return matched[-1]


def wait_gone(target, what=None, timeout=10, interval=0.05):
    """Wait until a PID (`int`) or pid file (`Path`/`str`) is no longer alive (including zombie)."""
    if isinstance(target, int):
        check = lambda: not delegate_pid_alive(target)
        label = what or f"pid {target} to exit"
    else:
        check = lambda: process_gone(target)
        label = what or f"{target} process to exit"
    wait_until(check, label, timeout=timeout, interval=interval)


def answer(text, stop="stop"):
    content = [{"type": "text", "text": text}] if text is not None else []
    return {"type": "message_end", "message": {"role": "assistant", "stopReason": stop, "model": "fake-model",
                                               "usage": {"input": 10, "output": 5, "cacheRead": 0},
                                               "content": content}}


def interrupted(text="Upstream response stream was interrupted"):
    """A turn that died because the provider dropped the answer stream."""
    event = answer(None, stop="error")
    event["message"]["errorMessage"] = text
    return event


# Session variables delegate reads as the caller id; host sessions must not leak into tests.
CALLER_ENV = (
    "DELEGATE_CALLER",
    "ANTIGRAVITY_CONVERSATION_ID",
    "CLAUDE_CODE_SESSION_ID",
    "CODEX_THREAD_ID",
    "CODEX_SESSION_ID",
    "PI_SESSION_ID",
    "RPI_SESSION_ID",
)
SETTLED = {"type": "agent_settled"}
# Verbatim shape of a real failure: the model printed its tool call as text and stopped.
LEAKED = "Let's read `trainingStyles.ts` as well.call:default_api:read{limit:120,offset:1,path:src/trainingStyles.ts}"


REGISTERED_MODELS = {"main": "p/m", "scout": "p/scout-m", "review": "p/review-m", "write": "p/write-m",
                     "ds": "p/ds-m", "gpt": "p/gpt-m", "named": "x/named", "env": "q/env-m"}


def seed_test_agy_slot(xdg_config_home: Path, slot_id: str = "test-slot") -> None:
    """Seed a minimal hermetic agy-accounts slot under an isolated XDG_CONFIG_HOME."""
    agy_root = Path(xdg_config_home) / "delegate/agy-accounts"
    agy_slot = agy_root / slot_id
    agy_slot.mkdir(parents=True, exist_ok=True)
    agy_root.chmod(0o700)
    agy_slot.chmod(0o700)
    email = f"{slot_id}@example.test"
    tok_file = agy_slot / "antigravity-cli-oauth-token"
    tok_file.write_text(json.dumps({
        "auth_method": "consumer",
        "id_token_email": email,
        "token": {
            "access_token": f"TEST-{slot_id}-ACCESS",
            "refresh_token": f"TEST-{slot_id}-REFRESH",
            "expiry": "2099-01-01T00:00:00Z",
            "token_type": "Bearer",
        },
    }), encoding="utf-8")
    tok_file.chmod(0o600)
    meta_file = agy_root / "accounts.json"
    meta_file.write_text(json.dumps({
        "schemaVersion": 1,
        "active": slot_id,
        "mode": "fixed",
        "accounts": {
            slot_id: {"id": slot_id, "email": email, "loginGen": 1}
        },
    }), encoding="utf-8")
    meta_file.chmod(0o600)


class DelegateTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="delegate-")
        self.addCleanup(self.temp.cleanup)
        self.work = Path(self.temp.name)
        # Cleanups run last-in first-out: let supervisors that are still settling (delivery, index,
        # events after `wait` returned) exit before the temp tree is removed under them.
        self.addCleanup(settle_supervisors, self.work / "runs")
        self.bin = self.work / "bin"
        self.bin.mkdir()
        self.runtime = self.work / "runtime"
        self.runtime.mkdir(mode=0o700)
        self.env = {k: v for k, v in os.environ.items()
                    if not k.startswith(("DELEGATE_", "PI_DELEGATE_", "ANTIGRAVITY_")) and k not in CALLER_ENV}
        # Nested test runs must resolve real tools, not another run's private shims.
        path = os.pathsep.join(p for p in os.environ["PATH"].split(os.pathsep)
                               if Path(p).name not in {"agent-shims", "measure-shims", "resource-shims", "remote-shims"})
        self.env.update(PATH=f"{self.bin}:{path}", DELEGATE_POLL="0.1",
                        DELEGATE_RUNS=str(self.work / "runs"), XDG_STATE_HOME=str(self.work / "state"),
                        XDG_CACHE_HOME=str(self.work / "cache"),
                        XDG_CONFIG_HOME=str(self.work / "config"),
                        XDG_RUNTIME_DIR=str(self.runtime),
                        PI_LOG=str(self.work / "pi.log"),
                        # Keep background `_merge-worker` off by default for deterministic tests;
                        # premerge/fast-forward tests explicitly pop DELEGATE_PREMERGE and synchronize.
                        DELEGATE_PREMERGE="0",
                        # Keep two-step scout-first off for existing single-round write fixtures;
                        # scout-first tests explicitly pop DELEGATE_SCOUT_FIRST.
                        DELEGATE_SCOUT_FIRST="0",
                        # Synthetic test sessions must not inherit the outer controller harness PID.
                        DELEGATE_SESSION_HARNESS_PID="0",
                        # All tiers equal: tests opt into per-purpose routing.
                        DELEGATE_SCOUT_MODEL="p/m", DELEGATE_REVIEW_MODEL="p/m", DELEGATE_WRITE_MODEL="p/m")
        DelegateTests.user_config(self, {"models": REGISTERED_MODELS})
        seed_test_agy_slot(self.work / "config")
        # Cleanup tests must never contact the host's Docker daemon or user systemd manager; the stubs
        # report nothing, so leftover-cleanup stays hermetic and does not enumerate host units.
        for stub in ("docker", "systemctl"):
            script = self.bin / stub
            script.write_text("#!/bin/sh\nexit 0\n")
            script.chmod(0o755)

    def fake_docker(self, containers):
        db = self.work / "containers.json"
        db.write_text(json.dumps(containers))
        self.env["TEST_DOCKER_DB"] = str(db)
        self.env["TEST_DOCKER_LOG"] = str(self.work / "docker.log")
        script = self.bin / "docker"
        script.write_text(f"#!{sys.executable}\n" + '''import json, os, sys, time
from pathlib import Path
args = sys.argv[1:]
with open(os.environ["TEST_DOCKER_LOG"], "a") as log:
    log.write(json.dumps(args) + "\\n")
if os.environ.get("TEST_DOCKER_FAIL"):
    sys.exit(1)
if os.environ.get("TEST_DOCKER_HANG"):
    time.sleep(60)
db = Path(os.environ["TEST_DOCKER_DB"])
items = json.loads(db.read_text())
if args[0] == "ps":
    assert args == ["ps", "-aq", "--filter", "label=com.docker.compose.project.working_dir"]
    print("\\n".join(items))
elif args[0] == "inspect":
    print(json.dumps([{"Id": key, "Name": "/" + items[key].get("name", key),
        "State": {"Running": bool(items[key].get("serving"))},
        "NetworkSettings": {"Ports": {"8004/tcp": [{"HostIp": "127.0.0.1", "HostPort": "8004"}]}
                            if items[key].get("serving") else {}},
        "Config": {"Labels": {
        "com.docker.compose.project.working_dir": items[key]["path"]}}} for key in args[1:]]))
elif args[:3] == ["rm", "-f", "-v"]:
    key = args[3]
    if items[key].get("mustExist"):
        assert Path(items[key]["path"]).exists()
    if items[key].get("fail"):
        sys.exit(1)
    del items[key]
    db.write_text(json.dumps(items))
    print(key)
else:
    sys.exit(2)
''')
        script.chmod(0o755)
        return db

    def test_clean_removes_compose_containers_and_old_orphans(self):
        self.fake_pi([answer("done"), SETTLED])
        repo = self.repo({"a.txt": "a\n"})
        state = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "task"))
        tree = Path(state["worktree"])
        (tree / "nested").mkdir()
        sibling = Path(str(tree) + "-sibling")
        sibling.mkdir()
        root = tree.parent
        live = root / "live"
        live.mkdir()
        db = self.fake_docker({
            "a1": {"path": str(tree), "mustExist": True},
            "a2": {"path": str(tree / "nested"), "mustExist": True},
            "a3": {"path": str(sibling)},
            "a4": {"path": str(root / "old-deleted")},
            "a5": {"path": str(live)},
            "a6": {"path": str(root) + "-sibling/deleted"},
            "a7": {"path": str(root / "../source/deleted")},
            "a8": {"path": str(repo / "missing")},
        })
        result = self.cli("clean", "--sync", "--json", state["run"])
        self.assertEqual(result.returncode, 0, result.stderr)
        rows = [json.loads(line) for line in result.stdout.splitlines()]
        self.assertEqual(rows[0]["containersRemoved"], 2)
        self.assertEqual(rows[1]["orphanCleanup"]["containersRemoved"], 1)
        self.assertEqual(set(json.loads(db.read_text())), {"a3", "a5", "a6", "a7", "a8"})
        self.assertFalse(tree.exists())

    def test_clean_keeps_a_serving_container_and_names_what_it_removes(self):
        # 11-22: a colleague deployed the embed service from its worktree; clean took it down.
        self.fake_pi([answer("done"), SETTLED])
        repo = self.repo({"a.txt": "a\n"})
        state = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "task"))
        db = self.fake_docker({
            "d1": {"path": state["worktree"], "name": "svc-embed-1", "serving": True},
            "d2": {"path": state["worktree"], "name": "scratch-db-1"},
        })
        result = self.cli("clean", "--sync", state["run"])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(set(json.loads(db.read_text())), {"d1"})
        self.assertIn("删除了容器 scratch-db-1", result.stdout)
        self.assertIn("svc-embed-1", result.stderr)
        self.assertIn("没有删除", result.stderr)

    def test_clean_uses_recorded_path_when_worktree_is_already_missing(self):
        self.fake_pi([answer("done"), SETTLED])
        repo = self.repo({"a.txt": "a\n"})
        state = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "task"))
        shutil.rmtree(state["worktree"])
        db = self.fake_docker({"b1": {"path": state["worktree"]}})
        result = self.cli("clean", "--sync", "--json", state["run"])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(result.stdout.splitlines()[0])["containersRemoved"], 1)
        self.assertEqual(json.loads(db.read_text()), {})

    def test_docker_failures_do_not_block_clean(self):
        self.fake_pi([answer("done"), SETTLED])
        repo = self.repo({"a.txt": "a\n"})
        for failure in ("missing", "permission", "partial"):
            with self.subTest(failure=failure):
                state = self.outcome(self.cli("run", "--worktree", "--workdir", repo, failure))
                self.env.pop("TEST_DOCKER_FAIL", None)
                self.fake_docker({"c1": {"path": state["worktree"]},
                                  "c2": {"path": state["worktree"], "fail": True}})
                original_path = self.env["PATH"]
                if failure == "missing":
                    (self.bin / "docker").unlink()
                    (self.bin / "git").symlink_to(shutil.which("git"))
                    self.env["PATH"] = str(self.bin)
                elif failure == "permission":
                    self.env["TEST_DOCKER_FAIL"] = "1"
                try:
                    result = self.cli("clean", "--sync", "--json", state["run"])
                finally:
                    self.env["PATH"] = original_path
                self.assertEqual(result.returncode, 0, result.stderr)
                report = json.loads(result.stdout.splitlines()[0])
                self.assertEqual(report["containersRemoved"], 1 if failure == "partial" else 0)
                self.assertIn("docker:", report["diagnostic"])
                self.assertEqual(result.stderr.count("docker: container cleanup skipped:"), 1)
                self.assertFalse(Path(state["worktree"]).exists())
                self.assertFalse(Path(state["dir"]).exists())

    def test_docker_timeout_is_nonfatal(self):
        self.env["DELEGATE_TEST_CLEANUP_TIMEOUT"] = "1"
        self.fake_docker({})
        self.env["TEST_DOCKER_HANG"] = "1"
        started = time.monotonic()
        result = self.cli("clean", "--sync", "--finished", "--json", timeout=25)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertLess(time.monotonic() - started, 8)
        self.assertIn("timed out", json.loads(result.stdout)["orphanCleanup"]["diagnostic"])

    def test_worktree_usage_measured_once_after_acceptance_and_warns(self):
        self.fake_pi([answer("done"), SETTLED])
        repo = self.repo({"a.txt": "a\n"})
        du = self.bin / "du"
        du.write_text(f"#!{sys.executable}\n" + '''import json, os, sys
from pathlib import Path
run = Path(os.environ["DELEGATE_RUNS"])
meta = next(json.loads(p.read_text()) for p in run.glob("*/meta.json")
            if p.is_file() and json.loads(p.read_text()).get("worktree", {}).get("path") == sys.argv[-1])
assert (Path(meta["worktree"]["path"]) / "accepted").exists()
with open(Path(os.environ["PI_LOG"]).with_suffix(".du"), "a") as log:
    log.write(meta["name"] + "\\n")
sizes = {"one": 12, "two": 8, "three": 7, "four": 6}
print(str(sizes[meta["name"]] * 1024**3) + "\\t" + sys.argv[-1])
''')
        du.chmod(0o755)
        states = [self.outcome(self.cli("run", "--worktree", "--workdir", repo,
                    "--name", name, "--accept", "touch accepted", "task"))
                  for name in ("one", "two", "three", "four")]
        self.assertEqual(states[0]["worktreeBytes"], 12 * 1024**3)
        meta = json.loads((Path(states[0]["dir"]) / "meta.json").read_text())
        self.assertEqual(meta["worktreeBytes"], states[0]["worktreeBytes"])
        def disk(result):
            return next(json.loads(line)["worktreeDisk"] for line in result.stdout.splitlines()
                        if line.startswith('{"worktreeDisk"'))
        report = disk(self.cli("status", cwd=repo))
        self.assertEqual(report["totalBytes"], 33 * 1024**3)
        self.assertEqual(report["thresholdBytes"], 20 * 1024**3)
        self.assertEqual([item["name"] for item in report["largest"]], ["one", "two", "three"])
        self.assertIn("clean <name> --force", report["next"])
        self.assertEqual(disk(self.cli("wait", "--no-result", states[0]["run"], cwd=repo)), report)
        human = self.cli("status", human=True, cwd=repo).stdout
        self.assertIn("共 33.0 GiB", human)
        self.assertIn("one 12.0 GiB", human)
        self.assertNotIn("worktreeDisk", self.cli("status").stdout)  # another repository
        self.env["DELEGATE_WORKTREE_WARN_GIB"] = "34"
        self.assertNotIn("worktreeDisk", self.cli("status", cwd=repo).stdout)
        self.env["DELEGATE_WORKTREE_WARN_GIB"] = "33"
        self.assertEqual(disk(self.cli("status", cwd=repo))["totalBytes"], 33 * 1024**3)
        self.env["DELEGATE_WORKTREE_WARN_GIB"] = "0"
        self.assertNotIn("worktreeDisk", self.cli("wait", "--no-result", states[0]["run"], cwd=repo).stdout)
        self.assertNotIn("共 33.0 GiB", self.cli("status", human=True, cwd=repo).stdout)
        self.assertEqual((self.work / "pi.du").read_text().splitlines(), ["one", "two", "three", "four"])

    def test_failed_du_is_omitted_and_status_does_not_retry(self):
        self.fake_pi([answer("done"), SETTLED])
        repo = self.repo({"a.txt": "a\n"})
        du = self.bin / "du"
        du.write_text("#!/bin/sh\nexit 1\n")
        du.chmod(0o755)
        state = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "task"))
        self.assertNotIn("worktreeBytes", state)
        du.write_text("#!/bin/sh\nprintf '999999999999\\t%s\\n' \"$3\"\n")
        self.assertNotIn("worktreeBytes", self.outcome(self.cli("status", state["run"])))

    def test_worktree_disk_deduplicates_shared_paths_and_skips_active_reply(self):
        self.fake_pi([answer("done"), SETTLED])
        repo = self.repo({"a.txt": "a\n"})
        state = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "--name", "original", "task"))
        run = Path(state["dir"])
        meta = json.loads((run / "meta.json").read_text())
        meta["worktreeBytes"] = 20 * 1024**3
        (run / "meta.json").write_text(json.dumps(meta))
        other = run.parent / "newer-reply"
        other.mkdir()
        meta.update(run=other.name, name="latest", startedNs=meta["startedNs"] + 1)
        (other / "meta.json").write_text(json.dumps(meta))
        (other / "exit_code").write_text("0\n")
        (other / "summary.json").write_text(json.dumps({"state": "answered"}))
        result = self.cli("status", cwd=repo)
        disk = next(json.loads(line)["worktreeDisk"] for line in result.stdout.splitlines()
                    if line.startswith('{"worktreeDisk"'))
        self.assertEqual(disk["totalBytes"], 20 * 1024**3)
        self.assertEqual(disk["largest"][0]["name"], "latest")
        (other / "exit_code").unlink()
        (other / "summary.json").unlink()
        meta["startedEpoch"] = time.time()
        (other / "meta.json").write_text(json.dumps(meta))
        self.assertNotIn("worktreeDisk", self.cli("status", cwd=repo).stdout)

    def fake_source_du(self):
        script = self.bin / "du"
        script.write_text(f"#!{sys.executable}\n" + '''import json, os, sys
from pathlib import Path
path = Path(sys.argv[-1])
with open(Path(os.environ["PI_LOG"]).with_suffix(".source-du"), "a") as log:
    log.write(str(path) + "\\n")
if path.name == "target":
    assert (path.parent / "accepted").exists(), "source measurement before acceptance"
print(str(json.loads(os.environ["TEST_DU_SIZES"]).get(path.name, 20) * 1024**3) + "\\t" + str(path))
''')
        script.chmod(0o755)
        self.env["TEST_DU_SIZES"] = json.dumps({"target": 60, "build": 8, "cache": 4})

    def source_disk(self, result):
        return next(json.loads(line)["sourceBuildDisk"] for line in result.stdout.splitlines()
                    if line.startswith('{"sourceBuildDisk"'))

    def test_source_build_default_warns_once_latest_cache_and_independent_worktree(self):
        self.fake_pi([answer("done"), SETTLED])
        repo = self.repo({"Cargo.toml": "# fixture\n", "a.txt": "a\n"})
        (repo / "target").mkdir()
        self.fake_source_du()
        def run(name, isolated=False):
            result = self.cli("run", *(["--worktree"] if isolated else []), "--workdir", repo,
                              "--name", name, "--accept", f"touch {shlex.quote(str(repo / 'accepted'))}", "task")
            self.assertEqual(result.returncode, 0, result.stderr)
            return self.outcome(result)
        first = run("first", isolated=True)
        report = self.source_disk(self.cli("status", cwd=repo))
        self.assertEqual(report["totalBytes"], 60 * 1024**3)
        self.assertEqual(report["thresholdBytes"], 60 * 1024**3)
        self.assertEqual(report["paths"], [{"path": "target", "bytes": 60 * 1024**3}])
        meta = json.loads((Path(first["dir"]) / "meta.json").read_text())
        self.assertEqual(meta["sourceBuildBytes"], report["totalBytes"])
        self.assertEqual(meta["sourceBuildMeasuredAt"], report["measuredAt"])
        self.assertIn("先量再删", report["next"])
        self.assertNotIn("rm -rf", report["next"])
        self.assertIn("worktreeDisk", self.cli("status", cwd=repo).stdout)
        self.assertEqual(self.source_disk(self.cli("wait", "--no-result", first["run"], cwd=repo)), report)
        human = self.cli("status", human=True, cwd=repo).stdout
        self.assertIn("提示：源仓库构建目录共 60.0 GiB；各路径：target 60.0 GiB；先量再删", human)
        self.assertNotIn("sourceBuildDisk", self.cli("status").stdout)
        self.env["DELEGATE_SOURCE_BUILD_WARN_GIB"] = "61"
        self.assertNotIn("sourceBuildDisk", self.cli("status", cwd=repo).stdout)
        self.env["DELEGATE_SOURCE_BUILD_WARN_GIB"] = "0"
        self.assertNotIn("sourceBuildDisk", self.cli("wait", "--no-result", first["run"], cwd=repo).stdout)
        self.assertNotIn("源仓库构建目录", self.cli("status", human=True, cwd=repo).stdout)
        self.env.pop("DELEGATE_SOURCE_BUILD_WARN_GIB")
        self.env["TEST_DU_SIZES"] = json.dumps({"target": 70})
        second = run("second")
        # Measurement time wins even when run start ordering is reversed.
        meta["startedNs"] = json.loads((Path(second["dir"]) / "meta.json").read_text())["startedNs"] + 1
        (Path(first["dir"]) / "meta.json").write_text(json.dumps(meta))
        self.assertEqual(self.source_disk(self.cli("status", cwd=repo))["totalBytes"], 70 * 1024**3)
        self.env["TEST_DU_SIZES"] = json.dumps({"target": 1})
        run("third")
        self.assertNotIn("sourceBuildDisk", self.cli("status", cwd=repo).stdout)
        self.assertEqual((self.work / "pi.source-du").read_text().splitlines().count(str(repo / "target")), 3)

    def test_source_build_timeout_is_nonfatal_and_status_does_not_retry(self):
        self.env["DELEGATE_TEST_SOURCE_BUILD_TIMEOUT"] = "1"
        self.fake_pi([answer("done"), SETTLED])
        repo = self.repo({"Cargo.toml": "# fixture\n"})
        (repo / "target").mkdir()
        du = self.bin / "du"
        du.write_text("#!/bin/sh\nsleep 60\n")
        du.chmod(0o755)
        started = time.monotonic()
        result = self.cli("run", "--workdir", repo, "--accept", "true", "task", timeout=30)
        state = self.outcome(result)
        self.assertEqual((result.returncode, state["state"], state["accept"]["ok"]), (0, "delivered", True))
        self.assertLess(time.monotonic() - started, 8)
        self.assertNotIn("sourceBuildBytes", json.loads((Path(state["dir"]) / "meta.json").read_text()))
        du.write_text("#!/bin/sh\necho '999999999999 target'\n")
        self.assertNotIn("sourceBuildDisk", self.cli("status", cwd=repo).stdout)
        self.assertEqual(self.cli("wait", "--no-result", state["run"], cwd=repo).returncode, 0)

    def test_source_build_default_skips_non_rust_and_missing_target(self):
        self.fake_pi([answer("done"), SETTLED])
        repo = self.repo({"a.txt": "a\n"})
        (repo / "target").mkdir()
        self.fake_source_du()
        self.cli("run", "--workdir", repo, "non rust")
        (repo / "Cargo.toml").write_text("# fixture\n")
        # Preserve the directory while making the default target path absent.
        (repo / "target").rename(repo / "saved-target")
        state = self.outcome(self.cli("run", "--workdir", repo, "missing target"))
        self.assertEqual(json.loads((Path(state["dir"]) / "meta.json").read_text())["sourceBuildBytes"], 0)
        self.assertNotIn("sourceBuildDisk", self.cli("status", cwd=repo).stdout)
        self.assertFalse((self.work / "pi.source-du").exists())

    def test_source_build_paths_user_repo_override_empty_and_read_only(self):
        self.fake_pi([answer("done"), SETTLED])
        repo = self.repo({"Cargo.toml": "# fixture\n"})
        for name in ("target", "build", "cache"):
            (repo / name).mkdir()
        self.fake_source_du()
        self.env["DELEGATE_SOURCE_BUILD_WARN_GIB"] = "0.1"
        self.env["XDG_CONFIG_HOME"] = str(self.work / "config")
        user = self.work / "config/delegate/config.json"
        user.parent.mkdir(parents=True, exist_ok=True)
        user.write_text(json.dumps({"models": REGISTERED_MODELS, "sourceBuild": {"paths": ["build"]}}))
        self.cli("run", "--workdir", repo, "--accept", "true", "user paths")
        self.assertEqual(self.source_disk(self.cli("status", cwd=repo))["paths"], [{"path": "build", "bytes": 8 * 1024**3}])
        cfg = repo / ".delegate.json"
        cfg.write_text(json.dumps({"sourceBuild": {"paths": ["cache", "build", "missing"]}}))
        state = self.outcome(self.cli("run", "--workdir", repo, "--accept", "true", "repo paths"))
        self.assertEqual(self.source_disk(self.cli("status", cwd=repo))["totalBytes"], 12 * 1024**3)
        meta = json.loads((Path(state["dir"]) / "meta.json").read_text())
        self.assertEqual([item["path"] for item in meta["sourceBuildPaths"]], ["cache", "build"])
        cfg.write_text('{"sourceBuild":{"paths":[]}}')
        state = self.outcome(self.cli("run", "--workdir", repo, "task"))
        self.assertEqual(json.loads((Path(state["dir"]) / "meta.json").read_text())["sourceBuildBytes"], 0)
        self.assertNotIn("sourceBuildDisk", self.cli("status", cwd=repo).stdout)
        cfg.write_text('{"sourceBuild":{"paths":["build"]}}')
        state = self.outcome(self.cli("run", "--read-only", "--workdir", repo, "task"))
        self.assertNotIn("sourceBuildBytes", json.loads((Path(state["dir"]) / "meta.json").read_text()))
        self.assertEqual(len((self.work / "pi.source-du").read_text().splitlines()), 3)

    def test_source_build_invalid_paths_report_file_field_and_exit_two(self):
        self.fake_pi([answer("done"), SETTLED])
        repo = self.repo({"a.txt": "a\n"})
        (repo / "external").symlink_to(self.work)
        self.env["XDG_CONFIG_HOME"] = str(self.work / "config")
        user = self.work / "config/delegate/config.json"
        user.parent.mkdir(parents=True, exist_ok=True)
        for file in (user, repo / ".delegate.json"):
            for path in ("../outside", "/tmp/build", "build/../../outside", "external/missing", 7):
                with self.subTest(file=file, path=path):
                    file.write_text(json.dumps({"sourceBuild": {"paths": [path]}}))
                    result = self.cli("start", "--workdir", repo, "task")
                    self.assertEqual(result.returncode, 2, result.stderr)
                    self.assertIn(str(file), result.stderr)
                    self.assertIn("sourceBuild.paths[0]", result.stderr)
            file.unlink()
        self.assertFalse((self.work / "pi.log").exists())

    def test_source_build_measurement_and_cache_failures_do_not_change_conclusion(self):
        repo = self.repo({"Cargo.toml": "# fixture\n"})
        (repo / "target").mkdir()
        self.env["DELEGATE_SOURCE_BUILD_WARN_GIB"] = "0.000001"
        for failure in ("exit", "malformed", "cache", "escape"):
            with self.subTest(failure=failure):
                if failure == "cache":
                    self.env["DELEGATE_TEST_FAIL_SOURCE_BUILD_CACHE"] = "1"
                else:
                    self.env.pop("DELEGATE_TEST_FAIL_SOURCE_BUILD_CACHE", None)
                self.fake_pi([answer("done"), SETTLED])
                du = self.bin / "du"
                du.write_text("#!/bin/sh\n" + ("exit 1\n" if failure == "exit" else
                              "echo invalid\n" if failure == "malformed" else "echo '999999999999 target'\n"))
                du.chmod(0o755)
                accept = "true"
                if failure == "escape":
                    accept = f"mv {shlex.quote(str(repo / 'target'))} {shlex.quote(str(repo / 'saved-target'))}; ln -s {shlex.quote(str(self.work))} {shlex.quote(str(repo / 'target'))}"
                result = self.cli("run", "--workdir", repo, "--accept", accept, "task")
                state = self.outcome(result)
                self.assertEqual((result.returncode, state["state"], state["accept"]["ok"]), (0, "delivered", True))
                meta = json.loads((Path(state["dir"]) / "meta.json").read_text())
                self.assertNotIn("sourceBuildBytes", meta)
                du.write_text("#!/bin/sh\necho '999999999999 target'\n")
                self.assertNotIn("sourceBuildDisk", self.cli("status", cwd=repo).stdout)
                self.assertEqual(self.cli("wait", "--no-result", state["run"], cwd=repo).returncode, 0)
                if failure == "escape":
                    (repo / "target").unlink()
                    (repo / "saved-target").rename(repo / "target")

    def test_source_build_invalid_cached_fields_do_not_change_status_or_wait(self):
        self.fake_pi([answer("done"), SETTLED])
        repo = self.repo({"Cargo.toml": "# fixture\n"})
        (repo / "target").mkdir()
        self.fake_source_du()
        state = self.outcome(self.cli("run", "--workdir", repo, "--accept", "touch accepted", "task"))
        file = Path(state["dir"]) / "meta.json"
        original = json.loads(file.read_text())
        self.assertIn("sourceBuildDisk", self.cli("status", cwd=repo).stdout)
        for field, value in (("sourceBuildBytes", "invalid"), ("sourceBuildPaths", [None]),
                             ("sourceBuildMeasuredAt", None), ("sourceBuildMeasuredNs", "invalid")):
            with self.subTest(field=field):
                meta = dict(original)
                meta[field] = value
                file.write_text(json.dumps(meta))
                result = self.cli("status", state["run"], cwd=repo)
                self.assertEqual((result.returncode, self.outcome(result)["state"]), (0, "delivered"))
                self.assertNotIn("sourceBuildDisk", result.stdout)
                result = self.cli("wait", "--no-result", state["run"], cwd=repo)
                self.assertEqual(result.returncode, 0)
                self.assertNotIn("sourceBuildDisk", result.stdout)

    def fake_pi(self, *attempts, pre="", sleep=0, code=0, probe=None, gate=None, ready_file=None,
                list_models_pre=""):
        """Each attempt is a list of events; later calls reuse the last attempt.

        probe: events a connectivity check (`probe`, and the check a run does before resuming
        after an interrupted upstream) prints. Such a call has neither --session-id nor --fork,
        so it is answered before the attempt counter advances: checks spend no attempt.
        gate: True (per-run `$DELEGATE_RUN_DIR/.fake-gate`) or a Path/str file to wait on before
        printing attempt events. Automatically touches `ready_file` (default `$DELEGATE_RUN_DIR/.fake-ready`)
        once `pre` finishes and right before entering the gate loop.
        """
        list_models_body = (
            (f"{list_models_pre}; " if list_models_pre else "")
            + 'printf "provider model context max-out thinking images\\n'
            'p m 1M 1K yes yes\\np scout-m 64k 1K no no\\np review-m 1M 1K yes yes\\np write-m 1M 1K yes yes\\n'
            'p ds-m 64k 1K yes no\\np gpt-m 1M 1K yes yes\\nx named 1M 1K yes yes\\nq env-m 1M 1K yes yes\\n"; exit 0;'
        )
        lines = ["#!/bin/sh", '[ "$1" = --version ] && { echo "fake-pi 1.0"; exit 0; }',
                 f'[ "$2" = --list-models ] && {{ {list_models_body} }}',
                 "cat > /dev/null"]
        if probe is not None:
            body = " ".join(shlex.quote(json.dumps(e)) for e in probe)
            lines.append('case " $* " in *" --session-id "*|*" --fork "*) ;; *) '
                         f"printf '%s\\n' {body}; exit 0;; esac")
        lines += ['# Like Pi, keep the session as <dir>/<time>_<id>.jsonl.',
                 'dir=; id=; prev=; for a in "$@"; do case "$prev" in --session-dir) dir=$a;; --session-id) id=$a;; '
                 'esac; prev=$a; done; [ -n "$dir" ] && mkdir -p "$dir" && : > "$dir/t_${id:-f$$}.jsonl"',
                 'echo "$$ $PI_DELEGATE_ACTIVE $*" >> "$PI_LOG"',
                 'n=$(wc -l < "$PI_LOG")', pre]
        effective_ready = True if (gate is not None and gate is not False and ready_file is None) else ready_file
        if effective_ready is True:
            lines.append('[ -n "${DELEGATE_RUN_DIR:-}" ] && : > "$DELEGATE_RUN_DIR/.fake-ready"')
        elif effective_ready:
            lines.append(f": > {shlex.quote(str(effective_ready))}")
        if gate is True:
            lines.append('while [ -d "${DELEGATE_RUN_DIR:-}" ] && [ ! -f "$DELEGATE_RUN_DIR/.fake-gate" ]; do sleep .02; done')
        elif gate:
            gate_path = Path(gate)
            lines.append(
                f"while [ -d {shlex.quote(str(gate_path.parent))} ] && [ ! -f {shlex.quote(str(gate_path))} ]; do sleep .02; done"
            )
        for index, events in enumerate(attempts, 1):
            test = "true" if index == len(attempts) else f'[ "$n" -eq {index} ]'
            body = " ".join(shlex.quote(json.dumps(e)) for e in events)
            lines.append(f"if {test}; then sleep {sleep}; printf '%s\\n' {body}; exit {code}; fi")
        pi = self.bin / "pi"
        tmp = self.bin / f".pi.{os.getpid()}.{time.monotonic_ns()}.tmp"
        tmp.write_text("\n".join(lines) + "\n")
        tmp.chmod(0o755)
        os.replace(tmp, pi)

    def start_gated(self, *args, attempts=None, pre="", gate=True, ready_file=None,
                    install_pi=True, cwd=None, timeout=15):
        """Start an async run backed by a gated fake_pi and wait until the agent enters its gate."""
        if install_pi:
            eff_attempts = ([answer("ok"), SETTLED],) if attempts is None else attempts
            self.fake_pi(*eff_attempts, pre=pre, gate=gate, ready_file=ready_file)
        result = self.cli("start", *args, cwd=cwd)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        state = self.outcome(result)
        run_dir = Path(state["dir"])
        gate_path = run_dir / ".fake-gate" if gate is True else Path(gate)
        ready_path = (
            run_dir / ".fake-ready"
            if (ready_file is None or ready_file is True)
            else Path(ready_file)
        )

        def _cleanup():
            if gate_path.parent.exists():
                gate_path.touch()
            if run_dir.exists():
                self.cli("stop", state["dir"], cwd=cwd)

        self.addCleanup(_cleanup)
        self.until(
            lambda: ready_path.is_file() and (run_dir / "agent.pid").is_file(),
            f"gated agent {state['run']} ready",
            timeout=timeout,
        )
        return state, gate_path

    def user_config(self, value):
        value = {"models": REGISTERED_MODELS, **value}
        if "tiers" in value:
            for tier in ("SCOUT", "REVIEW", "WRITE"):
                self.env.pop(f"DELEGATE_{tier}_MODEL", None)
        path = Path(self.env["XDG_CONFIG_HOME"]) / "delegate/config.json"
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps(value))
        return path

    def cli(self, *args, stdin=None, cwd=None, timeout=30, human=False):
        if not human and args and args[0] in {"start", "run", "reply", "wait", "status", "list", "stop"} \
                and "--json" not in args:
            args = (args[0], "--json", *args[1:])
        return subprocess.run([str(DELEGATE), *map(str, args)], cwd=cwd or self.work, env=self.env,
                              capture_output=True, text=True, timeout=timeout,
                              **({"input": stdin} if stdin is not None else {"stdin": subprocess.DEVNULL}))

    def outcome(self, result):
        lines = [line for line in result.stdout.splitlines() if line.startswith('{"run"')]
        self.assertTrue(lines, result.stdout + result.stderr)
        return json.loads(lines[0])

    def test_evidence_records_failure_without_rejecting_and_inherits(self):
        self.fake_pi([answer("ok"), SETTLED])
        repo = self.repo({"a.txt": "old\n"})
        (repo / ".delegate.json").write_text(json.dumps({"evidence": "echo proof; exit 9"}))
        result = self.cli("run", "--worktree", "--workdir", repo, "--accept", "true", "task")
        state = self.outcome(result)
        self.assertEqual((result.returncode, state["state"], state["evidence"]["exit"]), (0, "delivered", 9))
        self.assertFalse(state["evidence"]["timedOut"])
        self.assertIn("proof", state["evidence"]["tail"])
        self.assertTrue(Path(state["evidence"]["log"]).is_file())
        self.assertEqual(json.loads((Path(state["dir"]) / "meta.json").read_text())["evidence"], state["evidence"])
        self.assertIn("证据 失败", self.cli("status", state["run"], human=True).stdout)
        reply = self.outcome(self.cli("reply", "--wait", state["run"], "more"))
        self.assertEqual(reply["evidence"]["exit"], 9)
        disabled = self.outcome(self.cli("reply", "--wait", reply["run"], "--no-evidence", "more"))
        self.assertNotIn("evidence", disabled)
        read = self.outcome(self.cli("run", "--read-only", "--workdir", repo, "task"))
        self.assertNotIn("evidence", read)
        off = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "--no-evidence", "task"))
        self.assertNotIn("evidence", off)

    def test_evidence_timeout_and_success_use_original_path_and_environment(self):
        self.fake_pi([answer("ok"), SETTLED])
        repo = self.repo({"a.txt": "old\n"})
        (self.bin / "proof").write_text('#!/bin/sh\necho "$PROOF_ENV:$PWD"\n')
        (self.bin / "proof").chmod(0o755)
        (repo / ".delegate.json").write_text(json.dumps({"env": {"PROOF_ENV": "injected"},
            "agentDeny": [{"argv": ["proof"], "hint": "no full proof"}]}))
        state = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "--evidence", "proof", "task"))
        self.assertEqual((state["state"], state["evidence"]["exit"]), ("answered", 0))
        self.assertIn("injected:" + state["worktree"], state["evidence"]["tail"])
        self.assertIn("证据 通过", self.cli("status", state["run"], human=True).stdout)
        result = self.cli("reply", "--wait", state["run"], "--evidence", "echo slow; sleep 10",
                          "--evidence-timeout", "0.1s", "more")
        timed = self.outcome(result)
        self.assertEqual((result.returncode, timed["state"], timed["evidence"]["exit"]), (0, "answered", 124))
        self.assertTrue(timed["evidence"]["timedOut"])
        self.assertGreaterEqual(timed["evidence"]["seconds"], 0.1)
        self.assertIn("证据 超时", self.cli("status", timed["run"], human=True).stdout)

    def test_evidence_log_error_is_only_diagnostic(self):
        self.fake_pi([answer("ok"), SETTLED], pre='mkdir "$DELEGATE_RUN_DIR/evidence.log"')
        result = self.cli("run", "--evidence", "false", "task")
        state = self.outcome(result)
        self.assertEqual((result.returncode, state["state"]), (0, "answered"))
        self.assertIsNone(state["evidence"]["exit"])
        self.assertFalse(state["evidence"]["timedOut"])
        self.assertIn("directory", state["evidence"]["tail"])

    def test_evidence_queue_excludes_timeout_and_reclaims_children(self):
        self.fake_pi([answer("ok"), SETTLED])
        holder, lane_gate = self.hold_lane_gated()
        started = self.outcome(self.cli(
            "start", "--evidence",
            "sleep 30 & echo $! > evidence-bg.pid; echo proof",
            "--evidence-timeout", "2s", "task",
        ))
        self.until(lambda: "queued" in self.cli("lane").stdout, "evidence queued behind lane holder")
        release_at = time.monotonic() + 2.3
        self.until(lambda: time.monotonic() >= release_at, "queue wait exceeds evidence timeout")
        lane_gate.touch()
        holder.wait(timeout=10)
        state = self.outcome(self.cli("wait", started["run"]))
        self.assertEqual((state["state"], state["evidence"]["exit"]), ("answered", 0))
        self.assertGreaterEqual(state["queuedSeconds"], 2)
        self.assertFalse(state["evidence"]["timedOut"])
        self.assertGreaterEqual(state["cleanup"]["terminated"], 1)
        pid = int((self.work / "evidence-bg.pid").read_text())
        self.wait_gone(pid, "the evidence child to go")
        meta = json.loads((Path(state["dir"]) / "meta.json").read_text())
        self.assertEqual(meta["evidenceTimeoutSeconds"], 2.0)
        inherited = self.outcome(self.cli("reply", "--wait", state["run"], "--evidence", "sleep 10", "more"))
        self.assertTrue(inherited["evidence"]["timedOut"])
        self.assertEqual(inherited["state"], "answered")

    def test_evidence_skipped_on_rejection_and_user_default_overridden(self):
        self.fake_pi([answer("ok"), SETTLED])
        self.env["XDG_CONFIG_HOME"] = str(self.work / "config")
        config = self.work / "config/delegate/config.json"
        config.parent.mkdir(parents=True, exist_ok=True)
        config.write_text(json.dumps({"models": REGISTERED_MODELS, "evidence": "echo user-proof"}))
        repo = self.repo({"a.txt": "old\n"})
        user = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "task"))
        self.assertIn("user-proof", user["evidence"]["tail"])
        (repo / ".delegate.json").write_text(json.dumps({"evidence": "echo repo-proof"}))
        override = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "--evidence", "echo cli-proof", "task"))
        self.assertIn("cli-proof", override["evidence"]["tail"])
        rejected = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "--accept", "false", "task"))
        self.assertEqual(rejected["state"], "rejected")
        self.assertNotIn("evidence", rejected)
        self.fake_pi([answer("ok"), SETTLED], pre="echo changed > a.txt")
        protected = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "--protect", "a.txt", "task"))
        self.assertEqual(protected["state"], "rejected")
        self.assertNotIn("evidence", protected)
        config.write_text(json.dumps({"models": REGISTERED_MODELS, "evidence": 1}))
        bad = self.cli("start", "task")
        self.assertEqual(bad.returncode, 2)
        self.assertIn("evidence", bad.stderr)

    def test_help_and_version_are_there_for_humans(self):
        top = self.cli("--help")
        self.assertEqual(top.returncode, 0, top.stderr)
        for command in ("start", "run", "reply", "wait", "status", "result", "diff", "apply", "lane", "stop", "clean"):
            self.assertIn(command, top.stdout)
        for command, options in (("start", ("--tier", "--model", "--read-only", "--accept", "--worktree", "--in-place")),
                                 ("reply", ("--fresh", "--accept", "--wait")), ("wait", ("--max", "--no-result")),
                                 ("lane", ("--label", "--stdin-inherit")), ("apply", ("--merge", "--dry-run"))):
            result = self.cli(command, "--help")
            self.assertEqual(result.returncode, 0, (command, result.stderr))
            for option in options:
                self.assertIn(option, result.stdout, command)
        self.assertEqual(self.cli("-h").returncode, 0)
        self.assertIn("CARGO_BUILD_JOBS", self.cli("lane", "--help").stdout)
        wait_help = self.cli("wait", "--help").stdout
        self.assertIn("regardless of caller", " ".join(wait_help.split()))
        self.assertNotIn("(the default)", wait_help)
        skill = (ROOT / "skills/delegate/SKILL.md").read_text()
        version = re.search(r'^\s*version:\s*"?([\d.]+)', skill, re.M).group(1)
        result = self.cli("--version")
        self.assertEqual((result.returncode, result.stdout.strip()), (0, f"delegate {version}"))

    def test_outcome_line_leads_with_what_matters(self):
        self.fake_pi([answer("ok"), SETTLED])
        line = next(l for l in self.cli("run", "--read-only", "task").stdout.splitlines() if l.startswith('{"run"'))
        self.assertEqual(list(json.loads(line))[:3], ["run", "name", "state"])  # read at a glance, not alphabetically

    def test_default_output_is_short_relative_and_keeps_report(self):
        repo = self.repo({"a.txt": "old\n"})
        self.fake_pi([answer("report body"), SETTLED],
                     pre="mkdir -p crates/protocol; echo new > crates/protocol/new; echo new > a.txt")
        state = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "--name", "compact",
                                     "--accept", "true", "task"))
        for command in ("status", "wait"):
            out = self.cli(command, "compact", human=True)
            self.assertEqual(out.returncode, 0, out.stderr)
            lines = out.stdout.splitlines()
            if command == "wait":
                self.assertTrue(lines[0].startswith("以下 run 已交付，未等待："), out.stdout)
                lines = lines[1:]
            line = lines[0]
            self.assertTrue(line.startswith("compact · 已交付"), line)
            for text in ("· write（推断）", "验收通过", "改 2 个文件 +2/-1", "crates/protocol 1", "delegate diff"):
                self.assertIn(text, line)
            self.assertNotIn(str(self.work), line)
            self.assertNotIn(state["worktree"], line)
            self.assertNotIn("===== changes", out.stdout)
            if command == "wait":
                self.assertIn("report body", out.stdout)
        complete = self.outcome(self.cli("status", "compact"))
        self.assertEqual(complete["changes"], state["changes"])
        self.assertNotIn("files", complete)
        self.assertIn("shape", complete)
        with_files = self.outcome(self.cli("status", "compact", "--files"))
        self.assertEqual(with_files["files"], ["a.txt", "crates/protocol/new"])

    def test_running_default_output_uses_events_and_truncated_command(self):
        repo = self.repo({"a.txt": "old\n"})
        gate = self.work / "gate"
        command = "cargo test " + "x" * 120
        event = {"type": "tool_execution_start", "toolName": "bash", "args": {"command": command}}
        self.fake_pi([answer("done"), SETTLED],
                     pre=f"echo new > a.txt; printf '%s\\n' {shlex.quote(json.dumps(event))}; "
                         f"while [ ! -f {gate} ]; do sleep .02; done")
        state = self.outcome(self.cli("start", "--worktree", "--workdir", repo, "--name", "running", "task"))
        self.addCleanup(self.cli, "stop", state["run"])
        run = Path(state["dir"])
        self.wait_text(run / "events.jsonl", "cargo test", "command event")
        out = self.cli("status", "running", human=True)
        self.assertEqual(out.returncode, 0, out.stderr)
        for field in ("running · 运行中", "pi/m · write（推断）", "在跑命令：cargo test", "下一步："):
            self.assertIn(field, out.stdout)
        recent = out.stdout.split("在跑命令：", 1)[1].split("（", 1)[0]
        self.assertLessEqual(len(recent), 100)
        self.assertTrue(recent.endswith("..."))
        self.assertNotIn(str(self.work), out.stdout.splitlines()[0])
        self.assertIn(f"工作树：{state['worktree']}", out.stdout)
        gate.touch()
        settled = self.cli("wait", state["run"])
        self.assertEqual(settled.returncode, 0)
        self.assertIn("改 1 个文件 +1/-1", self.cli("status", state["run"], human=True).stdout)

    def test_agent_executable_and_version_are_recorded_in_meta_and_status(self):
        self.fake_pi([answer("ok"), SETTLED])
        state = self.outcome(self.cli("run", "task"))
        meta = json.loads((Path(state["dir"]) / "meta.json").read_text())
        self.assertEqual(meta["agentBin"], str((self.bin / "pi").resolve()))
        self.assertTrue(Path(meta["agentBin"]).is_absolute())
        self.assertEqual(meta["agentVersion"], "fake-pi 1.0")
        self.assertEqual(state["agentBin"], meta["agentBin"])
        self.assertEqual(self.outcome(self.cli("status", state["run"]))["agentBin"], meta["agentBin"])

    def test_configured_rpi_runs_and_its_reply_stays_on_rpi(self):
        # rpi's print mode settles with a `result` line, not Pi's agent_settled.
        self.fake_pi([answer("ok"), {"type": "result", "outcome": "completed", "finalText": "ok"}])
        pi = self.bin / "pi"
        # rpi takes Pi's arguments but keeps sessions one directory deeper.
        rpi = self.work / "tools" / "rpi"
        rpi.parent.mkdir()
        rpi.write_text(pi.read_text().replace("fake-pi 1.0", "rpi 0.9.4")
                       .replace('mkdir -p "$dir" && touch "$dir/t_', 'mkdir -p "$dir/--w--" && touch "$dir/--w--/t_'))
        rpi.chmod(0o755)
        pi.unlink()
        self.env["DELEGATE_PI_BIN"] = str(rpi)
        state = self.outcome(self.cli("run", "task"))
        self.assertEqual(state["state"], "answered", state)
        meta = json.loads((Path(state["dir"]) / "meta.json").read_text())
        self.assertEqual(meta["agentBin"], str(rpi.resolve()))
        self.assertEqual(meta["agentVersion"], "rpi 0.9.4")
        # The channel changes back, yet the conversation continues on rpi.
        del self.env["DELEGATE_PI_BIN"]
        reply = self.outcome(self.cli("reply", "--wait", state["run"], "more"))
        self.assertEqual(reply["state"], "answered", reply)
        reply_meta = json.loads((Path(reply["dir"]) / "meta.json").read_text())
        self.assertEqual(reply_meta["agentBin"], str(rpi.resolve()))
        self.assertTrue(reply_meta["fork"].endswith(".jsonl"), reply_meta["fork"])
        self.assertIn("--fork", Path(self.env["PI_LOG"]).read_text().splitlines()[-1])

    def test_reply_after_a_round_that_saved_no_session_continues_the_one_before(self):
        # The second call fails before it saves a session; the third continues the first.
        self.fake_pi([answer("first"), SETTLED], [answer("broken"), SETTLED], [answer("third"), SETTLED],
                     pre='[ "$n" -eq 2 ] && { rm -f "$dir"/t_*.jsonl; exit 1; }')
        first = self.outcome(self.cli("run", "task"))
        self.assertEqual(first["state"], "answered", first)
        broken = self.outcome(self.cli("reply", "--wait", first["run"], "more"))
        self.assertNotEqual(broken["state"], "answered", broken)
        third = self.outcome(self.cli("reply", "--wait", broken["run"], "again"))
        self.assertEqual(third["state"], "answered", third)
        meta = json.loads((Path(third["dir"]) / "meta.json").read_text())
        self.assertEqual(meta["parent"], first["run"])
        session = json.loads((Path(first["dir"]) / "summary.json").read_text())["session"]
        self.assertTrue(meta["fork"].endswith(f"_{session}.jsonl"), meta["fork"])

    def test_supervisor_startup_timeout_reaps_process_before_crashed_result(self):
        self.fake_pi([answer("late"), SETTLED])
        self.env.update(DELEGATE_TEST_SUPERVISOR_DELAY="2s", DELEGATE_TEST_STARTUP_TIMEOUT="0.2s")
        result = self.cli("start", "task")
        self.assertNotEqual(result.returncode, 0)
        run, = (self.work / "runs").glob("*/meta.json")
        run = run.parent
        self.assertEqual(self.outcome(self.cli("status", str(run)))["state"], "launch_failed")
        self.assertIn("finishedAt", self.outcome(self.cli("status", str(run))))
        self.assertTrue(process_gone(run / "startup.pid"))
        before = {p.name: p.stat().st_mtime_ns for p in run.iterdir()}
        time.sleep(2.1)  # sleep-ok: negative check past DELEGATE_TEST_SUPERVISOR_DELAY=2s window
        self.assertEqual(before, {p.name: p.stat().st_mtime_ns for p in run.iterdir()})
        self.assertFalse((run / "pid").exists())

    def test_answered_run_reports_once(self):
        write = {"type": "tool_execution_start", "toolName": "write", "args": {"path": "a.txt", "content": "x" * 5000}}
        self.fake_pi([write, answer("final delivery"), SETTLED])
        result = self.cli("run", "--name", "quick", "do", "it")
        self.assertEqual(result.returncode, 0, result.stderr)
        state = self.outcome(result)
        self.assertEqual((state["state"], state["files"], state["resultChars"], state["model"]),
                         ("answered", ["a.txt"], 15, "fake-model"))
        self.assertIn("final delivery", result.stdout)
        run = Path(state["dir"])
        self.assertNotIn("xxxxx", (run / "events.jsonl").read_text())
        self.assertEqual((run / "exit_code").read_text().strip(), "0")
        self.assertTrue((run / ".delivered").exists())
        self.assertEqual(self.cli("result", "last").stdout, "final delivery\n")
        self.assertIn("no active or undelivered", self.cli("wait", "--all").stderr)

    def test_accept_command_decides_delivery(self):
        self.fake_pi([answer("done"), SETTLED], pre="touch made.txt")
        result = self.cli("run", "--accept", "test -f made.txt", "make it")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.outcome(result)["state"], "delivered")
        self.assertTrue(self.outcome(result)["accept"]["ok"])
        result = self.cli("run", "--accept", "echo checking; echo boom >&2; exit 3", "make it")
        self.assertEqual(result.returncode, 1)
        state = self.outcome(result)
        self.assertEqual((state["state"], state["accept"]["exitCode"]), ("rejected", 3))
        self.assertIn("boom", state["accept"]["tail"])
        self.assertIn(f"reply {state['run']}", state["next"])
        self.assertIn("[exit 3]", (Path(state["dir"]) / "accept.log").read_text())

    def test_acceptance_command_is_shared_unless_hidden(self):
        self.fake_pi([answer("done"), SETTLED])
        state = self.outcome(self.cli("run", "--name", "zh", "--accept", "make test", "修复解析器"))
        prompt = (Path(state["dir"]) / "prompt.md").read_text()
        self.assertTrue(prompt.startswith("修复解析器\n"))
        self.assertIn("完成标准", prompt)
        self.assertIn("```sh\nmake test\n```", prompt)
        self.assertEqual(state["name"], "zh")
        state = self.outcome(self.cli("run", "--accept", "npm test", "Fix the parser"))
        prompt = (Path(state["dir"]) / "prompt.md").read_text()
        self.assertIn("Definition of done", prompt)
        self.assertEqual(state["name"], "Fix the parser")
        state = self.outcome(self.cli("run", "--accept", "true", "--hide-accept", "Fix it"))
        self.assertEqual((Path(state["dir"]) / "prompt.md").read_text(), "Fix it\n\n只在当前工作目录内改文件；提示里出现的其他绝对路径只读\n")
        self.assertEqual(state["state"], "delivered")

    def test_accept_timeout_is_rejected(self):
        self.fake_pi([answer("done"), SETTLED])
        state = self.outcome(self.cli("run", "--accept", "sleep 5", "--accept-timeout", "1", "task"))
        self.assertEqual((state["state"], state["accept"]["exitCode"]), ("rejected", 124))

    def until(self, condition, what, timeout=10, interval=0.05, ignore=DEFAULT_WAIT_IGNORE):
        return wait_until(condition, what, timeout=timeout, interval=interval, ignore=ignore)

    wait_until = until

    def wait_text(self, path, predicate, what=None, timeout=10, interval=0.05, encoding="utf-8"):
        return wait_text(path, predicate, what=what, timeout=timeout, interval=interval, encoding=encoding)

    def wait_json(self, path, predicate=None, what=None, timeout=10, interval=0.05, encoding="utf-8"):
        return wait_json(path, predicate=predicate, what=what, timeout=timeout, interval=interval, encoding=encoding)

    def wait_gone(self, target, what=None, timeout=10, interval=0.05):
        return wait_gone(target, what=what, timeout=timeout, interval=interval)

    def wait_premerge(self, run_dir, expected=("ready",), timeout=15.0):
        pm_file = Path(run_dir) / "premerge.json"
        wanted = set(expected)
        return self.wait_json(
            pm_file,
            lambda doc: doc.get("status") in wanted,
            f"premerge.json status in {wanted}",
            timeout=timeout,
        )

    def hold_lane(self, seconds):
        """Occupy the heavy lane from another process, as a caller's own check would."""
        self.env["DELEGATE_MAX_HEAVY"] = "1"
        holder = subprocess.Popen([str(DELEGATE), "lane", "--label", "caller check", f"sleep {seconds}"], env=self.env)
        self.addCleanup(holder.kill)
        self.until(lambda: "caller check" in self.cli("lane").stdout, "the lane holder")
        return holder

    def hold_lane_gated(self, label="caller check", gate=None):
        """Occupy the heavy lane until `gate` is touched, returning `(holder, gate_path)`."""
        self.env["DELEGATE_MAX_HEAVY"] = "1"
        gate_path = Path(gate) if gate is not None else self.work / f"lane-gate-{time.monotonic_ns()}"
        cmd = f"while [ ! -f {shlex.quote(str(gate_path))} ]; do sleep .02; done"
        holder = subprocess.Popen([str(DELEGATE), "lane", "--label", label, cmd], env=self.env)

        def _cleanup():
            if gate_path.parent.exists():
                gate_path.touch()
            if holder.poll() is None:
                holder.terminate()
                try:
                    holder.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    holder.kill()
                    holder.wait(timeout=5)

        self.addCleanup(_cleanup)
        self.until(lambda: label in self.cli("lane").stdout, f"lane holder {label}")
        return holder, gate_path

    def test_lane_runs_heavy_commands_one_at_a_time(self):
        self.env["DELEGATE_MAX_HEAVY"] = "1"
        # mkdir fails if another command still holds the directory: overlap would show as a failure.
        command = "mkdir held && sleep 0.6 && rmdir held"
        runs = [subprocess.Popen([str(DELEGATE), "lane", command], cwd=self.work, env=self.env,
                                 stderr=subprocess.PIPE, text=True) for _ in range(3)]
        ticket_lines = lambda out: [ln for ln in out.splitlines() if ln.startswith(("running", "queued", "remote running", "remote queued"))]
        self.until(lambda: len(ticket_lines(self.cli("lane").stdout)) == 3, "three commands in the lane")
        listing = self.cli("lane").stdout
        self.assertEqual((listing.count("running"), listing.count("queued")), (1, 2), listing)
        self.assertEqual([r.wait(timeout=20) for r in runs], [0, 0, 0])
        self.assertTrue(any("queued behind" in r.stderr.read() for r in runs))
        self.assertEqual(ticket_lines(self.cli("lane").stdout), [])
        # Inside a slot, a nested lane runs at once instead of waiting for itself; exit codes pass through.
        self.assertEqual(self.cli("lane", f"{DELEGATE} lane true", timeout=10).returncode, 0)
        self.assertEqual(self.cli("lane", "--", "sh", "-c", "exit 3").returncode, 3)
        self.env["DELEGATE_MAX_HEAVY"] = "x"
        self.assertEqual(self.cli("lane", "true").returncode, 2)

    def test_acceptance_queues_in_the_lane_and_its_leftovers_are_killed(self):
        self.fake_pi([answer("done"), SETTLED])
        holder, lane_gate = self.hold_lane_gated()
        # The accept timeout starts once the lane lets it run, so queueing longer than it is fine.
        started = self.outcome(self.cli("start", "--accept", "sleep 30 & echo $! > bg.pid; true",
                                        "--accept-timeout", "1", "task"))
        self.until(
            lambda: f"accept {started['run']}" in self.cli("lane").stdout and "queued" in self.cli("lane").stdout,
            "acceptance queued behind lane holder",
        )
        release_at = time.monotonic() + 1.2
        self.until(lambda: time.monotonic() >= release_at, "queue wait exceeds accept timeout")
        lane_gate.touch()
        holder.wait(timeout=10)
        state = self.outcome(self.cli("wait", started["run"]))
        self.assertEqual(state["state"], "delivered")
        self.assertGreaterEqual(state["accept"]["queuedSeconds"], 1)
        self.assertGreaterEqual(state["cleanup"]["terminated"], 1)
        self.assertIn(f"{DELEGATE} lane 'sleep 30 & echo $! > bg.pid; true'",
                      (Path(state["dir"]) / "prompt.md").read_text())
        pid = int((self.work / "bg.pid").read_text())
        self.until(lambda: not Path(f"/proc/{pid}").exists(), "the background leftover to go")  # killed with its group
        state = self.outcome(self.cli("run", "--accept", "sleep 30 & echo $! > bg.pid; wait", "--accept-timeout", "1",
                                      "task"))
        self.assertEqual((state["state"], state["accept"]["exitCode"]), ("rejected", 124))
        self.assertGreaterEqual(state["cleanup"]["terminated"], 1)
        self.assertIn("[accept timed out]", state["accept"]["tail"])
        pid = int((self.work / "bg.pid").read_text())
        self.until(lambda: not Path(f"/proc/{pid}").exists(), "the timed-out check's group to go")

    def test_stop_while_queued_never_accepts_and_lane_held_does_not_leak(self):
        self.fake_pi([answer("done"), SETTLED])
        holder = self.hold_lane(30)
        run = self.outcome(self.cli("start", "--accept", "touch accepted", "task"))
        self.until(lambda: f"accept {run['run']}" in self.cli("lane").stdout, "the acceptance to queue")
        stopped = self.outcome(self.cli("stop", run["run"]))
        self.assertEqual(stopped["state"], "stopped")
        self.assertIn("finishedAt", stopped)
        holder.kill()
        self.until(lambda: process_gone(Path(run["dir"]) / "pid"), "the supervisor to exit")
        self.assertFalse((self.work / "accepted").exists())
        self.assertEqual([ln for ln in self.cli("lane").stdout.splitlines() if ln.startswith(("running", "queued"))], [])
        # Started from inside a lane command, a run still queues: the slot it was started in is not its own.
        holder2, gate2 = self.hold_lane_gated()
        self.env["DELEGATE_LANE_HELD"] = "1"
        queued_run = self.outcome(self.cli("start", "--accept", "true", "task"))
        self.until(lambda: f"accept {queued_run['run']}" in self.cli("lane").stdout, "nested-env acceptance to queue")
        release_at = time.monotonic() + 1.2
        self.until(lambda: time.monotonic() >= release_at, "nested-env acceptance waited >= 1s")
        gate2.touch()
        holder2.wait(timeout=10)
        state = self.outcome(self.cli("wait", queued_run["run"]))
        self.assertGreaterEqual(state["accept"]["queuedSeconds"], 1)

    def test_terminating_lane_ends_its_command_before_the_slot_is_free(self):
        lane = subprocess.Popen([str(DELEGATE), "lane", "sleep 30 & echo $! > bg.pid; wait"], cwd=self.work,
                                env=self.env)
        pid = int(self.wait_text(self.work / "bg.pid", lambda t: bool(t.strip()), "the command to start").strip())
        lane.terminate()
        self.assertEqual(lane.wait(timeout=10), 128 + signal.SIGTERM)
        self.assertFalse(Path(f"/proc/{pid}").exists() and "Z" not in Path(f"/proc/{pid}/stat").read_text().split()[2])
        self.assertEqual([ln for ln in self.cli("lane").stdout.splitlines() if ln.startswith(("running", "queued"))], [])

    def _run_lane_with_pty(self, *lane_args, timeout=15):
        master, slave = pty.openpty()
        proc = None
        try:
            proc = subprocess.Popen(
                [str(DELEGATE), "lane", *lane_args],
                cwd=self.work,
                env=self.env,
                stdin=slave,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
            )
            os.close(slave)
            slave = -1
            rc = proc.wait(timeout=timeout)
            out = proc.stdout.read().decode("utf-8", "replace")
            err = proc.stderr.read().decode("utf-8", "replace")
            return rc, out, err
        finally:
            if proc is not None:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait()
                if proc.stdout:
                    proc.stdout.close()
                if proc.stderr:
                    proc.stderr.close()
            if slave >= 0:
                os.close(slave)
            os.close(master)

    def test_lane_stdin_defaults_to_devnull_even_under_pty(self):
        probe = "test -t 0 && echo tty || echo notty"

        # Default: child stdin is /dev/null even when caller's stdin is a PTY.
        rc, out, err = self._run_lane_with_pty(probe)
        self.assertEqual(rc, 0, f"stdout={out!r} stderr={err!r}")
        self.assertEqual(out.strip(), "notty", f"stdout={out!r} stderr={err!r}")

        # Reading from stdin gets immediate EOF instead of hanging on the open PTY master.
        rc, out, err = self._run_lane_with_pty("cat")
        self.assertEqual(rc, 0, f"stdout={out!r} stderr={err!r}")
        self.assertEqual(out, "", f"stdout={out!r} stderr={err!r}")

        # Explicit opt-in inherits caller's PTY stdin.
        rc, out, err = self._run_lane_with_pty("--stdin-inherit", probe)
        self.assertEqual(rc, 0, f"stdout={out!r} stderr={err!r}")
        self.assertEqual(out.strip(), "tty", f"stdout={out!r} stderr={err!r}")

        # `lane --measure` also redirects stdin to /dev/null by default and honors --stdin-inherit.
        rc, out, err = self._run_lane_with_pty("--measure", probe)
        self.assertEqual(rc, 0, f"stdout={out!r} stderr={err!r}")
        self.assertEqual(out.strip(), "notty", f"stdout={out!r} stderr={err!r}")

        rc, out, err = self._run_lane_with_pty("--measure", "--stdin-inherit", probe)
        self.assertEqual(rc, 0, f"stdout={out!r} stderr={err!r}")
        self.assertEqual(out.strip(), "tty", f"stdout={out!r} stderr={err!r}")

        # Help detection skips `--stdin-inherit` before `--help`.
        help_res = self.cli("lane", "--stdin-inherit", "--help")
        self.assertEqual(help_res.returncode, 0, help_res.stderr)
        self.assertIn("--stdin-inherit", help_res.stdout)

    def test_timeout_grace_while_at_work_and_queue_time_is_free(self):
        start = {"type": "tool_execution_start", "toolName": "bash", "args": {"command": "make check"}}
        end = {"type": "tool_execution_end", "toolName": "bash"}
        clock = self.work / "agent-clock"
        clock.write_text("0\n")
        self.env["DELEGATE_TEST_AGENT_CLOCK"] = str(clock)
        # A command in progress at the timeout earns up to DELEGATE_TIMEOUT_GRACE percent more.
        self.env["DELEGATE_TIMEOUT_GRACE"] = "100"
        started, gate = self.start_gated(
            "--timeout", "2", "task",
            attempts=([end, answer("checked"), SETTLED],),
            pre=f"printf '%s\\n' {shlex.quote(json.dumps(start))}",
        )
        run_dir = Path(started["dir"])
        self.wait_text(run_dir / "events.jsonl", '"e":"bash"', "bash tool start recorded")
        clock.write_text("2.5\n")
        self.until(lambda: (run_dir / ".test-grace-entered").is_file(), "grace period entered")
        gate.touch()
        state = self.outcome(self.cli("wait", started["dir"]))
        self.assertEqual(state["state"], "answered")
        self.assertEqual(state["graceSeconds"], 0.5)
        # With 0% grace, crossing the timeout while a command is running times out immediately.
        clock.write_text("0\n")
        self.env["DELEGATE_TIMEOUT_GRACE"] = "0"
        started2, _gate2 = self.start_gated(
            "--timeout", "2", "task",
            attempts=([end, answer("checked"), SETTLED],),
            pre=f"printf '%s\\n' {shlex.quote(json.dumps(start))}",
        )
        run_dir2 = Path(started2["dir"])
        self.wait_text(run_dir2 / "events.jsonl", '"e":"bash"', "bash tool start recorded (no grace)")
        clock.write_text("2.5\n")
        self.assertEqual(self.outcome(self.cli("wait", started2["dir"]))["state"], "timeout")
        self.env.pop("DELEGATE_TEST_AGENT_CLOCK", None)
        # Waiting in the lane for its own check does not use up the agent's time.
        holder, lane_gate = self.hold_lane_gated()
        self.fake_pi([answer("checked"), SETTLED], pre=f"{DELEGATE} lane --label agent-check true")
        proc = subprocess.Popen(
            [str(DELEGATE), "run", "--json", "--timeout", "4", "task"],
            cwd=self.work, env=self.env, stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        self.addCleanup(lambda: (lane_gate.touch(), proc.poll() is None and proc.terminate()))

        def agent_check_queued():
            if proc.poll() is not None:
                out, err = proc.communicate(timeout=5)
                raise AssertionError(f"run exited (rc={proc.returncode}) before agent-check queued:\n{out}\n{err}")
            lane_out = self.cli("lane").stdout
            return "queued" in lane_out and "agent-check" in lane_out

        self.until(agent_check_queued, "agent lane check queued", timeout=15)
        release_at = time.monotonic() + 4.5
        self.until(lambda: time.monotonic() >= release_at, "lane queue exceeds timeout")
        lane_gate.touch()
        holder.wait(timeout=10)
        out, err = proc.communicate(timeout=30)
        self.assertEqual(proc.returncode, 0, out + err)
        state = self.outcome(subprocess.CompletedProcess(proc.args, proc.returncode, out, err))
        self.assertEqual(state["state"], "answered")
        self.assertGreaterEqual(state["queuedSeconds"], 1)

    def test_low_memory_queues_start(self):
        self.fake_pi([answer("ok"), SETTLED])
        self.env["DELEGATE_MIN_AVAILABLE_MB"] = str(1 << 40)
        result = self.cli("start", "--read-only", "task")
        self.assertEqual(result.returncode, 0, result.stderr)
        queued = self.outcome(result)
        self.addCleanup(self.cli, "stop", queued["dir"])
        self.assertEqual(queued["state"], "waiting")
        self.assertIn("可用内存", queued["queue"]["reason"])
        self.assertIn("queued:", result.stderr)
        self.assertIn("starts automatically", result.stderr)
        self.env["DELEGATE_MIN_AVAILABLE_MB"] = "0"
        self.assertEqual(self.outcome(self.cli("run", "--read-only", "task"))["state"], "answered")

    def test_config_env_reaches_agent_acceptance_and_setup(self):
        repo = self.repo({"a.txt": "a\n", ".gitignore": "setup.env\n"})
        (repo / ".delegate.json").write_text(json.dumps({"env": {"CUDA_VISIBLE_DEVICES": ""}, "worktree": {
            "setup": ['echo "[${CUDA_VISIBLE_DEVICES-unset}]" > setup.env']}}))
        self.env["CUDA_VISIBLE_DEVICES"] = "0"
        self.fake_pi([answer("done"), SETTLED], pre='echo "[${CUDA_VISIBLE_DEVICES-unset}]" > agent.env')
        state = self.outcome(self.cli("run", "--worktree", "--workdir", repo,
                                      "--accept", 'test "[${CUDA_VISIBLE_DEVICES-unset}]" = "[]"', "task"))
        self.assertEqual(state["state"], "delivered")
        tree = Path(state["worktree"])
        self.assertEqual(((tree / "agent.env").read_text(), (tree / "setup.env").read_text()), ("[]\n", "[]\n"))
        self.fake_pi([answer("again"), SETTLED], pre='echo "[${CUDA_VISIBLE_DEVICES-unset}]" > reply.env')
        self.outcome(self.cli("reply", "--wait", state["run"], "more"))
        self.assertEqual((tree / "reply.env").read_text(), "[]\n")  # a reply keeps its conversation's env
        (repo / ".delegate.json").write_text(json.dumps({"env": {"X": 1}}))
        self.assertIn("env must map names to strings", self.cli("run", "--workdir", repo, "task").stderr)

    def detached_server(self, label):
        script = self.work / "server.py"
        script.write_text("import os, socket, sys, time\n"
                          "sock = socket.socket()\n"
                          "sock.bind(('127.0.0.1', 0))\n"
                          "sock.listen()\n"
                          "open(sys.argv[1] + '.pid', 'w').write(str(os.getpid()))\n"
                          "open(sys.argv[1] + '.port', 'w').write(str(sock.getsockname()[1]))\n"
                          "time.sleep(60)\n")
        prefix = self.work / label
        self.addCleanup(lambda: os.kill(int(Path(str(prefix) + ".pid").read_text()), signal.SIGKILL)
                        if Path(str(prefix) + ".pid").exists() and not process_gone(str(prefix) + ".pid") else None)
        return f"setsid python3 {shlex.quote(str(script))} {shlex.quote(str(prefix))} >/dev/null 2>&1 & sleep .3"

    def test_detached_agent_server_is_reported_and_terminated(self):
        command = self.detached_server("agent-server")
        self.fake_pi([answer("preview at localhost"), SETTLED], pre=command)
        result = self.cli("run", "task")
        state = self.outcome(result)
        port = int((self.work / "agent-server.port").read_text())
        self.assertGreaterEqual(state["cleanup"]["terminated"], 1)
        self.assertIn(port, state["cleanup"]["ports"])
        self.assertTrue(any("server.py" in command for command in state["cleanup"]["commands"]))
        self.assertIn(f"端口 {port}", result.stdout)
        self.assertTrue(process_gone(self.work / "agent-server.pid"))

    def test_timeout_and_stop_clean_detached_processes(self):
        self.env["DELEGATE_TIMEOUT_GRACE"] = "0"
        timeout_command = self.detached_server("timeout-server")
        self.fake_pi([answer("too late"), SETTLED], pre=timeout_command, sleep=30)
        timed = self.outcome(self.cli("run", "--timeout", "1", "task"))
        self.assertEqual(timed["state"], "timeout")
        self.assertGreaterEqual(timed["cleanup"]["terminated"], 1)
        self.assertTrue(process_gone(self.work / "timeout-server.pid"))

        stop_command = self.detached_server("stop-server")
        self.fake_pi([answer("too late"), SETTLED], pre=stop_command, sleep=30)
        started = self.outcome(self.cli("start", "--name", "stopper", "task"))
        self.until(lambda: (self.work / "stop-server.port").exists(), "detached stop server")
        stopped = self.outcome(self.cli("stop", started["run"]))
        self.assertEqual(stopped["state"], "stopped")
        self.assertGreaterEqual(stopped["cleanup"]["terminated"], 1)
        self.assertTrue(process_gone(self.work / "stop-server.pid"))

    def test_setup_and_accept_detached_processes_are_cleaned(self):
        repo = self.repo({"a.txt": "a\n"})
        setup = self.detached_server("setup-server")
        accept = self.detached_server("accept-server")
        (repo / ".delegate.json").write_text(json.dumps({"worktree": {"setup": [setup + '; test -n "$DELEGATE_RUN_DIR"']}}))
        self.fake_pi([answer("done"), SETTLED])
        state = self.outcome(self.cli("run", "--worktree", "--workdir", repo,
                                      "--accept", accept + '; test -n "$DELEGATE_RUN_DIR"', "task"))
        self.assertEqual(state["state"], "delivered")
        self.assertGreaterEqual(state["cleanup"]["terminated"], 2)
        for label in ("setup-server", "accept-server"):
            self.assertIn(int((self.work / f"{label}.port").read_text()), state["cleanup"]["ports"])
            self.assertTrue(process_gone(self.work / f"{label}.pid"))

    def test_cgroup_cleans_untagged_detached_agent_and_acceptance(self):
        if not shutil.which("systemd-run"):
            self.skipTest("systemd-run unavailable")
        probe = subprocess.run(["systemd-run", "--user", "--scope", "--quiet", "--", "true"],
                               env=self.env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        if probe.returncode:
            self.skipTest("systemd user scope unavailable")
        # Untagged leftovers are only reclaimed through the cgroup recorded in a real unit, so this test
        # needs the host manager instead of the stub that the other tests use.
        (self.bin / "systemctl").unlink()
        for role in ("agent", "accept"):
            with self.subTest(role=role):
                pid_file = self.work / f"{role}-untagged.pid"
                command = ("env -i setsid sh -c "
                           + shlex.quote(f"echo $$ > {shlex.quote(str(pid_file))}; exec sleep 300")
                           + f" </dev/null >/dev/null 2>&1 & while [ ! -s {shlex.quote(str(pid_file))} ]; do sleep .02; done")
                self.fake_pi([answer("done"), SETTLED], pre=command if role == "agent" else "")
                result = self.cli("run", *( ["--accept", command] if role == "accept" else []), "task", timeout=60)
                state = self.outcome(result)
                self.assertEqual(state["state"], "delivered" if role == "accept" else "answered", result.stderr)
                pid = int(pid_file.read_text())
                self.addCleanup(lambda p=pid: os.kill(p, signal.SIGKILL) if Path(f"/proc/{p}").exists() else None)
                self.assertTrue(process_gone(pid_file))
                self.assertIn(str(pid), json.loads((Path(state["dir"]) / "cleanup.json").read_text())["processes"])
                self.assertGreaterEqual(state["cleanup"]["terminated"], 1)
                self.assertIn(f"-{role}", (Path(state["dir"]) / "scopes").read_text())

        repo = self.repo({"a.txt": "a\n"})
        setup_pid = self.work / "setup-untagged.pid"
        setup_command = ("env -i setsid sh -c "
                         + shlex.quote(f"echo $$ > {shlex.quote(str(setup_pid))}; exec sleep 300")
                         + f" </dev/null >/dev/null 2>&1 & while [ ! -s {shlex.quote(str(setup_pid))} ]; do sleep .02; done")
        (repo / ".delegate.json").write_text(json.dumps({"worktree": {"setup": [setup_command]}}))
        self.fake_pi([answer("done"), SETTLED])
        state = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "task", timeout=60))
        pid = int(setup_pid.read_text())
        self.addCleanup(lambda p=pid: os.kill(p, signal.SIGKILL) if Path(f"/proc/{p}").exists() else None)
        self.assertTrue(process_gone(setup_pid))
        self.assertIn(str(pid), json.loads((Path(state["dir"]) / "cleanup.json").read_text())["processes"])
        self.assertIn("-setup-1", (Path(state["dir"]) / "scopes").read_text())

    # Uses the host systemd --user D-Bus manager; serialize so --repeat N clones do not contend on it.
    test_cgroup_cleans_untagged_detached_agent_and_acceptance._stress_serial = True

    def test_cgroup_opt_out_keeps_group_and_marker_cleanup(self):
        self.env["DELEGATE_CGROUP"] = "0"
        command = self.detached_server("opt-out-server")
        self.fake_pi([answer("done"), SETTLED], pre=command)
        state = self.outcome(self.cli("run", "task"))
        self.assertFalse((Path(state["dir"]) / "scopes").exists())
        self.assertFalse((Path(state["dir"]) / "scopes.lock").exists())
        self.assertIn(str(int((self.work / "opt-out-server.pid").read_text())),
                      json.loads((Path(state["dir"]) / "cleanup.json").read_text())["processes"])
        self.assertTrue(process_gone(self.work / "opt-out-server.pid"))

    def fake_systemctl(self):
        self.env.update(DELEGATE_CGROUP="0", TEST_SYSTEMD_DB=str(self.work / "units.json"),
                        TEST_SYSTEMD_LOG=str(self.work / "systemctl.jsonl"))
        (self.work / "units.json").write_text("{}")
        script = self.bin / "systemctl"
        script.write_text(f"#!{sys.executable}\n" + '''import json, os, sys, time
from pathlib import Path
args = sys.argv[1:]
assert args[0] == "--user", args
with open(os.environ["TEST_SYSTEMD_LOG"], "a") as log:
    log.write(json.dumps(args) + "\\n")
if os.environ.get("TEST_SYSTEMD_NO_BUS"):
    print("Failed to connect to bus", file=sys.stderr)
    sys.exit(1)
db = Path(os.environ["TEST_SYSTEMD_DB"])
units = json.loads(db.read_text())
if "list-units" in args:
    for unit, props in units.items():
        print(unit, "loaded", props.get("ActiveState", "active"), "running", "test unit")
    sys.exit(0)
unit = args[-1]
props = units.get(unit, {"ActiveState": "inactive"})
if "show" in args:
    keys = [args[i + 1] for i, arg in enumerate(args) if arg == "-p"]
    for key in keys:
        print(props.get(key, "") if "--value" in args else key + "=" + props.get(key, ""))
elif "stop" in args:
    # Prove clean invokes stop before deleting the worktree or run marker.
    assert Path(props["existingPath"]).exists(), props
    if props.get("stopFail"):
        sys.exit(1)
    if props.get("hang"):
        time.sleep(30)
    if not props.get("stubborn"):
        props["ActiveState"] = "inactive"
    db.write_text(json.dumps(units))
elif "kill" in args:
    assert "--signal=SIGKILL" in args
    props["ActiveState"] = "inactive"
    db.write_text(json.dumps(units))
else:
    sys.exit(1)
''')
        script.chmod(0o755)
        register = self.bin / "register-unit"
        register.write_text(f"#!{sys.executable}\n" + '''import json, os, sys
from pathlib import Path
unit, mode = sys.argv[1:]
cwd, marker = os.getcwd(), os.environ["DELEGATE_RUN_DIR"]
props = {"ActiveState": "active", "existingPath": cwd}
if mode in ("cwd", "stubborn", "hang", "fail"):
    props["WorkingDirectory"] = cwd
elif mode == "exec":
    props["ExecStart"] = "{ path=/usr/bin/sh ; argv[]=/usr/bin/sh " + json.dumps(cwd + "/script.sh") + " ; ignore_errors=no ; }"
elif mode == "escaped-exec":
    props["ExecStart"] = "{ path=" + (cwd + "/script.sh").replace(" ", r"\\x20") + " ; argv[]=script ; ignore_errors=no ; }"
elif mode == "source":
    props["WorkingDirectory"] = os.environ["TEST_SYSTEMD_SOURCE"]
elif mode == "quoted-command":
    props["ExecStart"] = "{ path=/usr/bin/sh ; argv[]=/usr/bin/sh -c " + json.dumps("echo ; path=" + cwd + "/script.sh ; echo") + " ; ignore_errors=no ; }"
elif mode == "quoted-fields":
    props["ExecStart"] = '{ path=/usr/bin/printf ; argv[]=/usr/bin/printf "%s" ";" ' + json.dumps("path=" + cwd + "/script.sh") + " ; ignore_errors=no ; }"
elif mode == "near":
    props["WorkingDirectory"] = cwd + "-other"
elif mode == "parent":
    props["WorkingDirectory"] = cwd + "/../source"
elif mode == "symlink":
    (Path(cwd) / "source-link").symlink_to(os.environ["TEST_SYSTEMD_SOURCE"])
    props["ExecStart"] = "{ path=" + cwd + "/source-link/script.sh ; argv[]=script ; }"
elif mode in ("marker", "wrong-marker"):
    props["Environment"] = 'OTHER="contains DELEGATE_RUN_DIR=' + marker + '" ' + json.dumps("DELEGATE_RUN_DIR=" + marker + ("-other" if mode == "wrong-marker" else ""))
    props["existingPath"] = marker
props.update(stubborn=mode == "stubborn", hang=mode == "hang", stopFail=mode == "fail")
db = Path(os.environ["TEST_SYSTEMD_DB"])
units = json.loads(db.read_text())
units[unit] = props
db.write_text(json.dumps(units))
''')
        register.chmod(0o755)

    def stopped_units(self):
        log = self.work / "systemctl.jsonl"
        return [args[-1] for args in map(json.loads, log.read_text().splitlines()) if "stop" in args]

    def test_user_units_match_worktree_paths_and_preserve_unrelated_units(self):
        self.fake_systemctl()
        self.env["XDG_CACHE_HOME"] = str(self.work / "cache with spaces")
        repo = self.repo({"a.txt": "a\n"})
        self.env["TEST_SYSTEMD_SOURCE"] = str(repo)
        modes = ("cwd", "exec", "escaped-exec", "source", "near", "parent", "symlink", "wrong-marker", "quoted-command", "quoted-fields")
        self.fake_pi([answer("done"), SETTLED], pre="\n".join(
            f"register-unit local-dev-{mode}.service {mode}" for mode in modes)
            + "\nregister-unit matching.timer cwd\nregister-unit task.scope marker")
        result = self.cli("run", "--worktree", "--workdir", repo, "task")
        state = self.outcome(result)
        self.assertEqual((result.returncode, state["state"]), (0, "answered"), result.stderr)
        expected = {"local-dev-cwd.service", "local-dev-exec.service", "local-dev-escaped-exec.service", "task.scope"}
        self.assertEqual(set(self.stopped_units()), expected)
        self.assertEqual(state["cleanup"]["systemdStopped"], len(expected))
        self.assertEqual(state["cleanup"]["units"]["local-dev-exec.service"]["matchedBy"], "exec-start")
        self.assertIn("任务结束时停止了 4 个 systemd 服务", result.stdout)

    def test_user_units_in_place_require_exact_marker(self):
        self.fake_systemctl()
        self.env["DELEGATE_RUNS"] = str(self.work / "runs with spaces")
        self.fake_pi([answer("done"), SETTLED], pre="register-unit tagged.service marker\n"
                     "register-unit untagged.service cwd\nregister-unit other.service wrong-marker")
        state = self.outcome(self.cli("run", "task"))
        self.assertEqual(self.stopped_units(), ["tagged.service"])
        self.assertTrue(any("without DELEGATE_RUN_DIR" in d for d in state["cleanup"]["diagnostics"]))

    def test_user_units_setup_and_accept_are_reclaimed_at_each_stage(self):
        self.fake_systemctl()
        repo = self.repo({"a.txt": "a\n"})
        (repo / ".delegate.json").write_text(json.dumps({"worktree": {"setup": [
            "register-unit setup.service cwd"]}}))
        self.fake_pi([answer("done"), SETTLED], pre="register-unit agent.service cwd")
        result = self.cli("run", "--worktree", "--workdir", repo,
                          "--accept", "register-unit acceptance.service cwd", "task")
        state = self.outcome(result)
        self.assertEqual((result.returncode, state["state"]), (0, "delivered"))
        self.assertEqual(self.stopped_units()[0], "setup.service")
        self.assertEqual(set(self.stopped_units()), {"setup.service", "agent.service", "acceptance.service"})
        self.assertEqual(state["cleanup"]["systemdStopped"], 3)

    # The fake manager hangs on stop and keeps a stubborn unit active; each case spends the whole 3s stop
    # window, so they are separate tests rather than one slow serial cleanup.
    def test_user_units_stop_timeout_kills_the_unit(self):
        self.fake_systemctl()
        repo = self.repo({"a.txt": "a\n"})
        self.fake_pi([answer("done"), SETTLED], pre="register-unit hanging.service hang")
        result = self.cli("run", "--worktree", "--workdir", repo, "task")
        state = self.outcome(result)
        self.assertEqual((result.returncode, state["state"]), (0, "answered"))
        self.assertEqual(state["cleanup"]["systemdStopped"], 1)
        self.assertTrue(all(unit["killed"] for unit in state["cleanup"]["units"].values()))

    def test_user_units_still_active_after_stop_are_killed_and_failures_stay_diagnostic(self):
        self.fake_systemctl()
        repo = self.repo({"a.txt": "a\n"})
        self.fake_pi([answer("done"), SETTLED], pre="register-unit stubborn.service stubborn\n"
                     "register-unit failure.service fail")
        result = self.cli("run", "--worktree", "--workdir", repo, "task")
        state = self.outcome(result)
        self.assertEqual((result.returncode, state["state"]), (0, "answered"))
        self.assertEqual(state["cleanup"]["systemdStopped"], 1)
        self.assertTrue(all(unit["killed"] for unit in state["cleanup"]["units"].values()))
        self.assertTrue(any("stop failure.service" in d for d in state["cleanup"]["diagnostics"]))

    def test_user_units_missing_systemctl_or_bus_skip_without_changing_outcome(self):
        self.fake_systemctl()
        self.fake_pi([answer("done"), SETTLED])
        self.env["TEST_SYSTEMD_NO_BUS"] = "1"
        result = self.cli("run", "task")
        state = self.outcome(result)
        self.assertEqual((result.returncode, state["state"]), (0, "answered"))
        self.assertIn("discovery skipped", " ".join(state["cleanup"]["diagnostics"]))
        self.assertNotIn("Failed to connect", result.stdout + result.stderr)
        (self.bin / "systemctl").unlink()
        # Limit PATH so a host-installed systemctl cannot satisfy the missing-command case.
        for command in ("cat", "wc", "mkdir", "touch", "sleep", "sh", "git"):
            (self.bin / command).symlink_to(shutil.which(command))
        self.env["PATH"] = str(self.bin)
        result = self.cli("run", "task")
        state = self.outcome(result)
        self.assertEqual((result.returncode, state["state"]), (0, "answered"), result.stderr)
        self.assertIn("No such file", " ".join(state["cleanup"]["diagnostics"]))

    def test_clean_reclaims_historical_user_units_before_removing_worktree(self):
        self.fake_systemctl()
        repo = self.repo({"a.txt": "a\n"})
        self.env["TEST_SYSTEMD_SOURCE"] = str(repo)
        self.fake_pi([answer("done"), SETTLED])
        state = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "task"))
        db = self.work / "units.json"
        db.write_text(json.dumps({"leftover.service": {"WorkingDirectory": state["worktree"],
            "ActiveState": "active", "existingPath": state["worktree"]}, "source.service": {
            "WorkingDirectory": str(repo), "ActiveState": "active", "existingPath": str(repo)}}))
        result = self.cli("clean", state["run"])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.stopped_units(), ["leftover.service"])
        self.assertIn("停止了 1 个 systemd 服务", result.stdout)
        self.assertFalse(Path(state["worktree"]).exists())
        self.assertFalse(Path(state["dir"]).exists())

    def test_empty_copy_and_uninitialized_gitlink_report_warnings(self):
        repo = self.repo({"a.txt": "a\n"})
        (repo / "empty").mkdir()
        (repo / "module").mkdir()
        head = subprocess.check_output(["git", "-C", str(repo), "rev-parse", "HEAD"], text=True).strip()
        subprocess.run(["git", "-C", str(repo), "update-index", "--add", "--cacheinfo",
                        f"160000,{head},module"], check=True)
        (repo / ".delegate.json").write_text(json.dumps({"worktree": {"copy": ["empty"], "link": ["module"]}}))
        self.fake_pi([answer("done"), SETTLED])
        result = self.cli("run", "--worktree", "--workdir", repo, "task")
        state = self.outcome(result)
        warnings = state["warnings"]
        self.assertEqual(len(warnings), 2)
        self.assertTrue(any("uninitialized submodule" in warning for warning in warnings))
        self.assertIn("worktree.copy source is empty", result.stderr)
        self.assertIn("warning: worktree.link source is empty", result.stdout)
        self.assertEqual(json.loads((Path(state["dir"]) / "summary.json").read_text())["warnings"], warnings)
        self.assertTrue((repo / "module").is_dir())

    def test_accept_also_composes_in_order_and_records_final_command(self):
        self.env["XDG_CONFIG_HOME"] = str(self.work / "config")
        self.fake_pi([answer("done"), SETTLED])
        repo = self.repo({"a.txt": "a\n"})
        default = "echo default >> accept-order"
        explicit = "echo explicit >> accept-order"
        first = "echo first >> accept-order"
        second = "echo second >> accept-order"
        cases = [
            (default, ["--accept-also", first], [default, first], ["default", "first"]),
            (default, ["--accept-also", first, "--accept-also=" + second],
             [default, first, second], ["default", "first", "second"]),
            (default, ["--accept-also", first, "--accept", explicit, "--accept-also", second],
             [explicit, first, second], ["explicit", "first", "second"]),
            (None, ["--accept", explicit, "--accept-also", first],
             [explicit, first], ["explicit", "first"]),
            (None, ["--accept-also", first], [first], ["first"]),
            (None, ["--accept-also", first, "--accept-also", second],
             [first, second], ["first", "second"]),
            ("", ["--accept-also", first], [first], ["first"]),
            (default, ["--accept", "", "--accept-also", first], [first], ["first"]),
        ]
        for configured, args, commands, order in cases:
            with self.subTest(configured=configured, args=args):
                (repo / ".delegate.json").write_text(json.dumps(
                    {} if configured is None else {"accept": configured}))
                (repo / "accept-order").unlink(missing_ok=True)
                result = self.cli("run", "--workdir", repo, *args, "task")
                state = self.outcome(result)
                self.assertEqual((result.returncode, state["state"]), (0, "delivered"), result.stderr)
                command = " && ".join(commands)
                run = Path(state["dir"])
                self.assertEqual(state["accept"]["command"], command)
                self.assertEqual(json.loads((run / "meta.json").read_text())["accept"], command)
                self.assertEqual(json.loads((run / "summary.json").read_text())["accept"]["command"], command)
                self.assertIn(command, (run / "prompt.md").read_text())
                self.assertEqual((repo / "accept-order").read_text().splitlines(), order)

    def test_accept_also_short_circuits_and_reply_inherits_composed_command(self):
        self.env["XDG_CONFIG_HOME"] = str(self.work / "config")
        self.fake_pi([answer("done"), SETTLED])
        repo = self.repo({"a.txt": "a\n"})
        (repo / ".delegate.json").write_text(json.dumps({"accept": "false"}))
        result = self.cli("run", "--workdir", repo, "--accept-also", "touch unexpected", "task")
        state = self.outcome(result)
        self.assertEqual((result.returncode, state["state"]), (1, "rejected"))
        self.assertFalse((repo / "unexpected").exists())
        result = self.cli("run", "--workdir", repo, "--accept", "true", "--accept-also", "false",
                          "--accept-also", "touch unexpected", "task")
        self.assertEqual((result.returncode, self.outcome(result)["state"]), (1, "rejected"))
        self.assertFalse((repo / "unexpected").exists())
        parent = self.outcome(self.cli("run", "--workdir", repo, "--accept", "true",
                                      "--accept-also", "echo first", "task"))
        reply = self.outcome(self.cli("reply", "--wait", parent["run"], "--accept-also", "echo second", "more"))
        self.assertEqual(reply["accept"]["command"], "true && echo first && echo second")
        inherited = self.outcome(self.cli("reply", "--wait", reply["run"], "more"))
        self.assertEqual(inherited["accept"]["command"], reply["accept"]["command"])
        replaced = self.outcome(self.cli("reply", "--wait", inherited["run"], "--accept", "echo new",
                                        "--accept-also", "true", "more"))
        self.assertEqual(replaced["accept"]["command"], "echo new && true")
        disabled = self.outcome(self.cli("reply", "--wait", replaced["run"], "--no-accept", "more"))
        standalone = self.outcome(self.cli("reply", "--wait", disabled["run"], "--accept-also", "true", "more"))
        self.assertEqual(standalone["accept"]["command"], "true")

    def test_accept_also_conflicts_with_no_accept_in_any_order(self):
        for command in ("start", "run", "reply"):
            for args in (["--no-accept", "--accept-also", "true"],
                         ["--accept-also=true", "--no-accept"],
                         ["--no-accept", "--accept", "true", "--accept-also", "true"]):
                with self.subTest(command=command, args=args):
                    result = self.cli(command, *(["parent"] if command == "reply" else []), *args, "task")
                    self.assertEqual(result.returncode, 2, result.stderr)
                    self.assertIn("--no-accept and --accept-also", result.stderr)
        self.assertFalse((self.work / "runs").exists())

    def test_accept_override_warns_only_when_replacing_nonempty_default(self):
        self.env["XDG_CONFIG_HOME"] = str(self.work / "config")
        self.fake_pi([answer("done"), SETTLED])
        repo = self.repo({"a.txt": "a\n"})
        default = "echo configured-default"
        cases = [
            (default, ["--accept", "true"], True),
            (default, ["--accept", "", "--accept-also", "true"], True),
            (default, ["--accept", "true", "--accept-also", "true"], True),
            (default, ["--accept", default, "--accept-also", "true"], False),
            (default, ["--accept", default], False),
            (default, ["--accept-also", "true"], False),
            (default, ["--no-accept"], False),
            ("", ["--accept", "true"], False),
            (None, ["--accept", "true"], False),
            (default, ["--read-only", "--accept", "true"], False),
        ]
        for configured, args, warn in cases:
            with self.subTest(configured=configured, args=args):
                (repo / ".delegate.json").write_text(json.dumps(
                    {} if configured is None else {"accept": configured}))
                result = self.cli("start", "--workdir", repo, *args, "task")
                self.assertEqual(result.returncode, 0, result.stderr)
                warnings = [line for line in result.stderr.splitlines() if "replaces default accept" in line]
                self.assertEqual(len(warnings), int(warn), result.stderr)
                if warn:
                    self.assertIn(default, warnings[0])
                    self.assertIn("--accept-also COMMAND", warnings[0])
                    self.assertIn("替换了默认验收", warnings[0])
                self.assertEqual(self.cli("wait", self.outcome(result)["run"]).returncode, 0)
        user_config = self.work / "config" / "delegate" / "config.json"
        user_config.parent.mkdir(parents=True, exist_ok=True)
        user_config.write_text(json.dumps({"models": REGISTERED_MODELS, "models": REGISTERED_MODELS, "accept": default}))
        (repo / ".delegate.json").write_text("{}")
        appended = self.outcome(self.cli("run", "--workdir", repo, "--accept-also", "true", "task"))
        self.assertEqual(appended["accept"]["command"], default + " && true")
        result = self.cli("run", "--workdir", repo, "--accept", "true", "task")
        self.assertIn('replaces default accept "' + default + '"', result.stderr)

    def test_repository_default_accept_applies_only_to_writes(self):
        repo = self.repo({"a.txt": "a\n"})
        (repo / ".delegate.json").write_text(json.dumps({"accept": "test -n \"$DELEGATE_RUN_DIR\" && touch accepted"}))
        self.fake_pi([answer("done"), SETTLED])
        default = self.outcome(self.cli("run", "--workdir", repo, "task"))
        self.assertEqual(default["state"], "delivered")
        self.assertTrue((repo / "accepted").exists())
        self.assertIn("touch accepted", (Path(default["dir"]) / "prompt.md").read_text())
        isolated = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "task"))
        self.assertEqual(isolated["state"], "delivered")
        self.assertEqual(isolated["accept"]["command"], "test -n \"$DELEGATE_RUN_DIR\" && touch accepted")
        self.assertTrue((Path(isolated["worktree"]) / "accepted").exists())
        override = self.outcome(self.cli("run", "--workdir", repo, "--accept", "true", "task"))
        self.assertEqual(override["accept"]["command"], "true")
        disabled = self.outcome(self.cli("run", "--workdir", repo, "--no-accept", "task"))
        self.assertEqual(disabled["state"], "answered")
        self.assertNotIn("accept", disabled)
        read_only = self.outcome(self.cli("run", "--workdir", repo, "--read-only", "task"))
        self.assertEqual(read_only["state"], "answered")
        self.assertNotIn("accept", read_only)
        (repo / ".delegate.json").write_text('{"accept": 3}')
        self.assertIn("accept must be a string", self.cli("run", "--workdir", repo, "task").stderr)

    def test_leaked_tool_call_is_rerun_once(self):
        self.fake_pi([answer(LEAKED), SETTLED], [answer("real answer"), SETTLED])
        result = self.cli("run", "--read-only", "review")
        self.assertEqual(result.returncode, 0, result.stderr)
        state = self.outcome(result)
        self.assertEqual((state["state"], state["attempts"]), ("answered", 2))
        self.assertIn("real answer", result.stdout)
        self.assertIn('"rerun"', (Path(state["dir"]) / "events.jsonl").read_text())
        # Outside git nothing isolates or checks a read-only run: Pi keeps only its reading tools here.
        self.assertIn("--tools read,grep,find,ls", (self.work / "pi.log").read_text())

    def test_malformed_answers_fail_after_reruns(self):
        self.fake_pi([answer(LEAKED), SETTLED])
        state = self.outcome(self.cli("run", "--retries", "0", "task"))
        self.assertEqual((state["state"], state["attempts"]), ("malformed", 1))
        self.assertIn("leaked tool call", state["error"])
        self.fake_pi([answer("earlier answer"), answer(None), SETTLED])
        (self.work / "pi.log").unlink()
        result = self.cli("run", "task")
        self.assertEqual(result.returncode, 1)
        self.assertEqual((self.outcome(result)["state"], self.outcome(result)["attempts"]), ("malformed", 2))

    def test_error_turn_timeout_and_kill_are_distinct(self):
        error = answer(None, stop="error")
        error["message"]["errorMessage"] = "provider failed"
        self.fake_pi([error, SETTLED])
        state = self.outcome(self.cli("run", "task"))
        self.assertEqual(state["state"], "failed")
        self.assertIn("provider failed", state["error"])
        self.fake_pi([answer("late"), SETTLED], sleep=5)
        state = self.outcome(self.cli("run", "--timeout", "1", "task"))
        self.assertEqual((state["state"], state["attempts"]), ("timeout", 1))
        self.fake_pi([answer("x"), SETTLED], code=137)
        self.assertEqual(self.outcome(self.cli("run", "task"))["state"], "killed")

    def test_interrupted_upstream_resumes_the_same_session(self):
        self.env["DELEGATE_RESUME_BACKOFF"] = "0.1"
        self.fake_pi([interrupted(), SETTLED], [answer("continued"), SETTLED], probe=[answer("ok"), SETTLED])
        result = self.cli("run", "task")
        state = self.outcome(result)
        self.assertEqual(
            (state.get("state"), state.get("resumes"), state.get("attempts")),
            ("answered", 1, 2),
            f"unexpected resume outcome: {state}",
        )
        self.assertIn("Upstream response stream was interrupted", state["transientError"])
        self.assertIn("continued", result.stdout)
        run = Path(state["dir"])
        calls = (self.work / "pi.log").read_text().splitlines()
        self.assertEqual(len(calls), 2)
        self.assertIn("--session-id", calls[0])
        # The retry continues the saved session instead of starting a fresh one from the prompt.
        self.assertIn("--fork", calls[1])
        self.assertIn("接着中断前的进度继续", (run / "resume-prompt.md").read_text())
        self.assertIn('"resume"', (run / "events.jsonl").read_text())
        self.assertEqual((run / "result.md").read_text().strip(), "continued")

    def test_tls_stderr_resumes_the_same_session(self):
        self.env["DELEGATE_RESUME_BACKOFF"] = "0.1"
        self.fake_pi(
            [answer("unused"), SETTLED],
            [answer("recovered-after-tls"), SETTLED],
            probe=[answer("ok"), SETTLED],
            pre='if [ "$n" -eq 1 ]; then echo "tls: failed to verify certificate: x509: certificate signed by unknown authority" >&2; exit 1; fi',
        )
        result = self.cli("run", "task")
        state = self.outcome(result)
        self.assertEqual(
            (state.get("state"), state.get("resumes"), state.get("attempts")),
            ("answered", 1, 2),
            f"unexpected tls resume outcome: {state}",
        )
        self.assertIn("x509: certificate signed by unknown authority", state["transientError"])
        calls = (self.work / "pi.log").read_text().splitlines()
        self.assertEqual(len(calls), 2)
        self.assertIn("--fork", calls[1])

    def test_handshake_eof_without_saved_session_retries_and_escalates(self):
        self.env["DELEGATE_RESUME_BACKOFF"] = "0.1,0.1"
        # Attempt 1 fails during handshake before saving a session; attempt 2 reruns with the original prompt.
        self.fake_pi(
            [answer("unused"), SETTLED],
            [answer("recovered-after-eof"), SETTLED],
            probe=[answer("ok"), SETTLED],
            pre='if [ "$n" -eq 1 ]; then rm -f "$dir"/*.jsonl; echo \'Post "https://daily-cloudcode-pa.googleapis.com/v1internal:loadCodeAssist": EOF\' >&2; exit 1; fi',
        )
        result = self.cli("run", "task")
        state = self.outcome(result)
        self.assertEqual(
            (state.get("state"), state.get("resumes"), state.get("attempts")),
            ("answered", 1, 2),
            f"unexpected handshake eof retry outcome: {state}",
        )
        self.assertIn('loadCodeAssist": EOF', state["transientError"])
        calls = (self.work / "pi.log").read_text().splitlines()
        self.assertEqual(len(calls), 2)
        self.assertIn("--session-id", calls[1])
        self.assertNotIn("--fork", calls[1])

        # Repeated handshake EOF without session exhausts same-model retry and escalates to the next model in tier.
        (self.work / "pi.log").unlink()
        self.user_config(self.purpose_config(review=[{"model": "sol", "maxActive": 10}, "coder"]))
        self.fake_pi(
            [answer("unused"), SETTLED],
            [answer("unused"), SETTLED],
            [answer("escalated-ok"), SETTLED],
            probe=[answer("ok"), SETTLED],
            pre='if [ "$n" -le 2 ]; then rm -f "$dir"/*.jsonl; echo \'Post "https://daily-cloudcode-pa.googleapis.com/v1internal:loadCodeAssist": EOF\' >&2; exit 1; fi',
        )
        esc = self.outcome(self.cli("run", "--read-only", "--tier", "review", "--retries", "0", "task"))
        self.assertEqual(
            (esc.get("state"), esc.get("tier"), esc.get("escalatedFrom")),
            ("answered", "review", "p/review-m"),
            f"unexpected handshake eof escalate outcome: {esc}",
        )
        self.assertIn("--model p/write-m", (self.work / "pi.log").read_text().splitlines()[-1])

    def test_write_worktree_keeps_its_changes_across_a_resume(self):
        self.env["DELEGATE_RESUME_BACKOFF"] = "0.1"
        # Each attempt appends to the same file in the worktree: the second sees the first's work.
        self.fake_pi([interrupted(), SETTLED], [answer("done"), SETTLED], probe=[answer("ok"), SETTLED],
                     pre='[ "$n" -eq 1 ] && printf "step1\\n" > half.txt; [ "$n" -eq 2 ] && printf "step2\\n" >> half.txt')
        repo = self.repo({"a.txt": "a\n"})
        state = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "task"))
        self.assertEqual((state["state"], state["resumes"], state["files"]), ("answered", 1, ["half.txt"]))
        self.assertEqual((Path(state["worktree"]) / "half.txt").read_text(), "step1\nstep2\n")

    def test_pool_slot_is_reused_after_clean_and_keeps_only_target(self):
        repo = self.repo({"a.txt": "a\n", ".gitignore": "target/\n"})
        (repo / ".delegate.json").write_text(json.dumps({"worktree": {"pool": 1}}))
        self.fake_pi([answer("one"), SETTLED], pre='echo left > left.txt; mkdir -p target; echo built > target/keep')
        first = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "task"))
        slot = Path(first["worktree"])
        self.assertEqual(slot.parent.name, "pool")
        # While the first run holds the only slot, another task gets its own worktree.
        self.fake_pi([answer("two"), SETTLED])
        other = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "task"))
        self.assertNotEqual(Path(other["worktree"]), slot)
        self.cli("clean", first["run"], "--force")
        self.assertTrue(slot.exists(), "a released slot keeps its files")
        self.fake_pi([answer("three"), SETTLED],
                     pre='test ! -e left.txt && test -e target/keep && echo clean > seen.txt')
        third = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "task"))
        self.assertEqual(Path(third["worktree"]), slot)
        self.assertEqual(third["files"], ["seen.txt"])
        # A reply continues in the slot without resetting it.
        self.fake_pi([answer("four"), SETTLED], pre='test -e seen.txt && echo kept > reply.txt')
        self.outcome(self.cli("reply", "--wait", third["run"], "more"))
        self.assertEqual((slot / "reply.txt").read_text(), "kept\n")

    def test_repeated_interruptions_fail_after_three_resumes(self):
        self.env["DELEGATE_RESUME_BACKOFF"] = "0.1,0.1,0.1"
        self.fake_pi([interrupted(), SETTLED], probe=[answer("ok"), SETTLED])
        state = self.outcome(self.cli("run", "task"))
        self.assertEqual((state["state"], state["resumes"], state["attempts"]), ("failed", 3, 4))
        self.assertIn("Upstream response stream was interrupted", state["error"])
        self.assertEqual(len((self.work / "pi.log").read_text().splitlines()), 4)
        self.assertIn("reply", state["next"])

    def test_authentication_error_is_not_resumed(self):
        self.env["DELEGATE_RESUME_BACKOFF"] = "0.1,0.1,0.1"
        self.fake_pi([interrupted("401 Unauthorized: invalid api key"), SETTLED],
                     probe=[answer("ok"), SETTLED])
        state = self.outcome(self.cli("run", "task"))
        self.assertEqual(state["state"], "failed")
        self.assertIn("invalid api key", state["error"])
        self.assertNotIn("resumes", state)
        self.assertEqual(len((self.work / "pi.log").read_text().splitlines()), 1)

    def test_resume_waits_for_a_probe_that_still_fails(self):
        self.env["DELEGATE_RESUME_BACKOFF"] = "0.1,0.1,0.1"
        self.fake_pi([interrupted(), SETTLED], probe=[interrupted("connect ECONNREFUSED"), SETTLED])
        state = self.outcome(self.cli("run", "task"))
        self.assertEqual(state["state"], "failed")
        self.assertNotIn("resumes", state)
        self.assertIn("探测", state["next"])
        events = (Path(state["dir"]) / "events.jsonl").read_text()
        self.assertEqual(events.count('"resume_skipped"'), 3)
        # Nothing was sent to the model while it was unreachable.
        self.assertEqual(len((self.work / "pi.log").read_text().splitlines()), 1)

    def test_stop_during_the_wait_never_resumes(self):
        self.env["DELEGATE_RESUME_BACKOFF"] = "60"
        self.fake_pi([interrupted(), SETTLED], probe=[answer("ok"), SETTLED])
        started = self.outcome(self.cli("start", "--name", "broken", "task"))
        run = Path(started["dir"])
        self.wait_text(run / "events.jsonl", '"resume"', "the resume wait")
        self.assertIn("第 1 次续做", self.cli("status", "broken", human=True).stdout)
        self.assertEqual(self.cli("stop", "broken").returncode, 0)
        state = self.outcome(self.cli("status", "broken"))
        self.assertEqual(state["state"], "stopped")
        self.assertNotIn("resumes", state)
        self.assertEqual(len((self.work / "pi.log").read_text().splitlines()), 1)

    def test_leak_detector_ignores_normal_prose(self):
        for text, state in ((LEAKED, "malformed"), ("Use `call:default_api:read{...}` carefully.\nDone.", "answered"),
                            ("Result: {a: 1}", "answered")):
            self.fake_pi([answer(text), SETTLED])
            self.assertEqual(self.outcome(self.cli("run", "--retries", "0", "task"))["state"], state, text)

    def test_undecodable_output_lines_are_skipped_not_fatal(self):
        # One bad line must not stop the reader: the agent would block on a full pipe and the answer be lost.
        self.fake_pi([answer("still read"), SETTLED], pre="printf '\\377\\376 not utf-8\\n'; printf '{\\\"x\\\": \\377}\\n'")
        state = self.outcome(self.cli("run", "task"))
        self.assertEqual(state["state"], "answered")
        self.assertIn("still read", (Path(state["dir"]) / "result.md").read_text())

    def test_nested_delegation_is_refused_and_guard_exported(self):
        self.fake_pi([answer("ok"), SETTLED])
        self.assertEqual(self.cli("run", "task").returncode, 0)
        self.assertEqual((self.work / "pi.log").read_text().split()[1], "1")
        self.env["PI_DELEGATE_ACTIVE"] = "1"
        result = self.cli("start", "task")
        self.assertEqual(result.returncode, 2)
        self.assertIn("nested delegation", result.stderr)

    def test_missing_pi_names_bundled_installer(self):
        if shutil.which("pi", path="/usr/bin:/bin"):
            self.skipTest("pi is installed in a system directory")
        self.env["PATH"] = "/usr/bin:/bin"
        result = self.cli("start", "task")
        self.assertEqual(result.returncode, 2)
        self.assertIn("missing required tools: pi", result.stderr)
        self.assertIn(f"sh {ROOT}/third_party/pi-kit/install.sh --additive", result.stderr)
        self.assertFalse((self.work / "runs").exists())

    def test_wait_slices_guard_writes_and_stop(self):
        self.start_gated("--name", "slow", "work", attempts=([answer("slow"), SETTLED],))
        result = self.cli("wait", "slow", "--max", "0.3")
        self.assertEqual(result.returncode, 75)
        self.assertEqual(self.outcome(result)["state"], "running")
        result = self.cli("start", "second", "writer")
        self.assertEqual(result.returncode, 2)
        self.assertIn("still active", result.stderr)
        self.start_gated("--read-only", "reviewer", install_pi=False)
        pids = [int(line.split()[0]) for line in (self.work / "pi.log").read_text().splitlines()]
        self.assertEqual(len(pids), 2)
        result = self.cli("stop", "slow", "last")
        self.assertEqual([json.loads(line)["state"] for line in result.stdout.splitlines()], ["stopped", "stopped"])
        for pid in pids:
            self.wait_gone(pid, f"stopped pi pid {pid}")
        self.assertEqual(self.cli("clean", "--finished").stdout.count("removed"), 2)

    def test_concurrent_writers_share_start_lock(self):
        self.fake_pi([answer("slow"), SETTLED], sleep=30)
        barrier, results = threading.Barrier(3), []

        def start(name):
            barrier.wait()
            results.append(self.cli("start", "--name", name, "task"))

        workers = [threading.Thread(target=start, args=(name,)) for name in ("first", "second")]
        for worker in workers:
            worker.start()
        barrier.wait()
        for worker in workers:
            worker.join(timeout=20)
        self.assertEqual(sorted(r.returncode for r in results), [0, 2])
        self.assertIn("still active", next(r.stderr for r in results if r.returncode == 2))
        winner = json.loads(next(r.stdout for r in results if r.returncode == 0))["run"]
        self.assertEqual(self.cli("stop", winner).returncode, 0)

    def test_stale_starting_run_does_not_block_writer(self):
        stale = self.work / "runs/stale"
        stale.mkdir(parents=True, exist_ok=True)
        (stale / "meta.json").write_text(json.dumps({"run": "stale", "dir": str(stale), "workdir": str(self.work),
                                                     "mode": "write", "name": "stale",
                                                     "startedEpoch": int(time.time()) - 60, "startedNs": 1}))
        self.assertEqual(json.loads(self.cli("status", "stale").stdout)["state"], "crashed")
        self.fake_pi([answer("ok"), SETTLED])
        result = self.cli("run", "--name", "next", "task")
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_long_answer_shows_tail_and_no_result_keeps_it_pending(self):
        self.env["DELEGATE_RESULT_CHARS"] = "4000"
        self.fake_pi([answer("draft " * 1200 + "real answer"), SETTLED])
        self.assertEqual(self.cli("start", "question").returncode, 0)
        result = self.cli("wait", "--no-result")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("real answer", result.stdout)
        result = self.cli("wait", "--all")
        self.assertIn("省略 3212 字符", result.stdout)
        self.assertTrue(result.stdout.split("===== end")[0].rstrip().endswith("real answer"))
        self.assertLess(len(result.stdout), 8000)
        self.assertIn("draft draft", self.cli("wait", "last", "--full").stdout)

    def test_clean_keeps_unreported_and_start_prunes_expired(self):
        self.fake_pi([answer("ok"), SETTLED])
        result = self.cli("start", "--name", "old", "--prompt-file", "-", stdin="multi\nline\n")
        self.assertEqual(result.returncode, 0, result.stderr)
        old = Path(json.loads(result.stdout)["dir"])
        self.assertEqual((old / "prompt.md").read_text(), "multi\nline\n\n只在当前工作目录内改文件；提示里出现的其他绝对路径只读\n")
        self.assertEqual(self.cli("wait", "old", "--no-result").returncode, 0)
        self.assertIn("keep unreported run", self.cli("clean", "--finished").stderr)
        self.assertTrue(old.exists())
        self.assertEqual(self.cli("wait", "old").returncode, 0)
        os.utime(old / "exit_code", (1, 1))
        self.assertEqual(self.cli("run", "--name", "new", "task").returncode, 0)
        self.assertFalse(old.exists())
        self.assertEqual(self.cli("start", "--name", "pending", "task").returncode, 0)
        self.assertEqual(self.cli("wait", "pending", "--no-result").returncode, 0)
        self.assertEqual(self.cli("clean", "--finished", "--force").stdout.count("removed"), 2)

    def test_clean_archives_truncated_answers_and_keeps_full_result_readable(self):
        self.fake_pi([answer("x" * 50), SETTLED])
        self.env["DELEGATE_RESULT_CHARS"] = "10"
        run = Path(json.loads(self.cli("start", "--name", "long", "task").stdout)["dir"])
        self.assertIn("省略 41 字符", self.cli("wait", "long").stdout)
        self.assertTrue((run / ".truncated").exists())
        cleaned = self.cli("clean", "--finished")
        self.assertIn("-long (answered)", cleaned.stdout)
        self.assertFalse(run.exists())
        self.assertEqual(self.cli("result", "long").stdout.strip(), "x" * 50)

    def test_git_reports_files_changed_outside_edit_tools(self):
        repo = self.work / "repo"
        repo.mkdir()
        subprocess.run(["git", "init", "-q", str(repo)], check=True)
        (repo / "dirty.txt").write_text("already modified before the run\n")
        self.fake_pi([answer("edited via shell"), SETTLED], pre="echo new > via-shell.txt")
        state = self.outcome(self.cli("run", "--workdir", repo, "--accept", "echo cache > accept-byproduct.txt", "task"))
        self.assertEqual(state["files"], ["via-shell.txt"])

    def test_runs_default_to_git_root_of_caller_with_gitignore(self):
        repo = self.work / "repo"
        (repo / "sub").mkdir(parents=True, exist_ok=True)
        subprocess.run(["git", "init", "-q", str(repo)], check=True)
        del self.env["DELEGATE_RUNS"]
        self.fake_pi([answer("ok"), SETTLED])
        state = self.outcome(self.cli("run", "--read-only", "task", cwd=repo / "sub"))
        self.assertTrue(state["dir"].startswith(str(repo / ".local/run/delegate/")))
        self.assertEqual((repo / ".local/run/delegate/.gitignore").read_text(), "*\n")
        self.assertEqual(oct(Path(state["dir"]).stat().st_mode & 0o777), "0o700")

    def test_old_default_run_directory_remains_resolvable(self):
        repo = self.repo({"a.txt": "a\n"})
        del self.env["DELEGATE_RUNS"]
        self.fake_pi([answer("old answer"), SETTLED])
        state = self.outcome(self.cli("run", "--read-only", "--name", "legacy", "task", cwd=repo))
        old = repo / ".local/run/pi" / state["run"]
        old.parent.mkdir(parents=True, exist_ok=True)
        shutil.move(state["dir"], old)
        meta = json.loads((old / "meta.json").read_text())
        meta["dir"] = str(old)
        (old / "meta.json").write_text(json.dumps(meta))
        self.assertEqual(self.outcome(self.cli("status", "legacy", cwd=repo))["dir"], str(old))
        self.assertIn("old answer", self.cli("result", state["run"], cwd=repo).stdout)
        self.assertIn("old answer", self.cli("wait", "legacy", cwd=repo).stdout)
        self.assertEqual(self.cli("diff", "legacy", cwd=repo).returncode, 0)
        self.assertEqual(self.cli("clean", state["run"], cwd=repo).returncode, 0)
        self.assertFalse(old.exists())

    def test_long_unicode_answer_keeps_head_and_tail(self):
        self.env["DELEGATE_RESULT_CHARS"] = "12"
        self.fake_pi([answer("开" * 8 + "中" * 20 + "终" * 4), SETTLED])
        result = self.cli("run", "--read-only", "task")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("开" * 8, result.stdout)
        self.assertIn("终" * 3, result.stdout)
        self.assertNotIn("中" * 2, result.stdout)
        self.assertIn("省略 21 字符", result.stdout)  # result.md includes its final newline
        self.assertIn("中" * 20, self.cli("result", "last").stdout)

    def test_invalid_arguments_are_usage_errors(self):
        self.fake_pi([answer("ok"), SETTLED])
        self.assertEqual(self.cli("start", "--timeout", "0", "task").returncode, 2)
        self.assertEqual(self.cli("start", "   ").returncode, 2)
        self.assertEqual(self.cli("start", "--workdir", self.work / "missing", "task").returncode, 2)

    def test_read_only_is_stated_and_checked_by_outcome(self):
        repo = self.work / "repo"
        repo.mkdir()
        subprocess.run(["git", "init", "-q", str(repo)], check=True)
        self.fake_pi([answer("looked"), SETTLED], pre="echo oops > stray.txt")
        state = self.outcome(self.cli("run", "--read-only", "--workdir", repo, "审查一下"))
        # The answer stands; the stray write stayed in the run's own worktree and is only reported.
        self.assertEqual((state["state"], state["readOnlyViolation"]), ("answered", ["stray.txt"]))
        self.assertIn("never applied", state["warning"])
        self.assertNotIn("error", state)
        self.assertFalse((repo / "stray.txt").exists())
        self.assertTrue((Path(state["worktree"]) / "stray.txt").exists())
        self.assertIn("只读任务", (Path(state["dir"]) / "prompt.md").read_text())
        self.assertIn("nothing to apply", self.cli("apply", "--json", "--keep", state["run"]).stderr)
        self.fake_pi([answer("looked"), SETTLED])
        clean = self.outcome(self.cli("run", "--read-only", "--workdir", repo, "review"))
        self.assertEqual(clean["state"], "answered")
        self.assertNotIn("readOnlyViolation", clean)
        self.assertIn(f"--map {clean['run']}", clean.get("next", ""))
        self.assertNotIn("apply", clean.get("next", ""))
        # In place, a change cannot be told apart from the caller's own; it is reported, not judged.
        self.fake_pi([answer("looked"), SETTLED], pre="echo oops > stray.txt")
        state = self.outcome(self.cli("run", "--read-only", "--in-place", "--workdir", repo, "review"))
        self.assertEqual((state["state"], state["workspaceChanged"]), ("answered", ["stray.txt"]))
        self.assertNotIn("worktree", state)
        written = self.outcome(self.cli("run", "--in-place", "--workdir", repo, "task"))
        self.assertEqual((written["mode"], written["state"]), ("write", "answered"))
        self.assertNotIn("worktree", written)

    def test_write_setup_runs_only_for_write_tasks(self):
        repo = self.repo({"a.txt": "a\n", ".gitignore": "setup-ran\nwrite-setup-ran\n"})
        (repo / ".delegate.json").write_text(json.dumps({"worktree": {
            "setup": ["touch setup-ran"], "writeSetup": ["test -f setup-ran && touch write-setup-ran"]}}))
        self.fake_pi([answer("ok"), SETTLED])
        read = self.outcome(self.cli("run", "--read-only", "--workdir", repo, "review"))
        self.assertTrue((Path(read["worktree"]) / "setup-ran").exists())
        self.assertFalse((Path(read["worktree"]) / "write-setup-ran").exists())
        write = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "task"))
        self.assertTrue((Path(write["worktree"]) / "write-setup-ran").exists())  # after setup, in order
        (repo / ".delegate.json").write_text(json.dumps({"worktree": {"writeSetup": "  "}}))
        self.assertEqual(self.cli("run", "--worktree", "--workdir", repo, "task").returncode, 2)

    def test_callers_edits_during_a_read_only_run_are_not_its_changes(self):
        repo = self.repo({"a.txt": "a\n", ".gitignore": "setup-ran\n"})
        (repo / ".delegate.json").write_text(json.dumps({"worktree": {"setup": ["touch setup-ran"]}}))
        # While the reviewer reads, the caller keeps editing the real working tree.
        self.fake_pi([answer("found a bug"), SETTLED],
                     pre=f"echo caller >> {repo}/a.txt; echo new > {repo}/new.txt")
        (repo / "a.txt").write_text("a\nuncommitted\n")
        result = self.cli("run", "--read-only", "--workdir", repo, "review")
        state = self.outcome(result)
        self.assertEqual(result.returncode, 0)
        self.assertEqual(state["state"], "answered")
        for key in ("readOnlyViolation", "workspaceChanged", "warning", "error"):
            self.assertNotIn(key, state)
        worktree = Path(state["worktree"])
        self.assertEqual((worktree / "a.txt").read_text(), "a\nuncommitted\n")  # it read what the caller had
        # ...and sees it as the caller does: uncommitted, on top of the caller's HEAD.
        self.assertIn("+uncommitted", subprocess.run(["git", "-C", str(worktree), "diff", "HEAD"],
                                                     capture_output=True, text=True).stdout)
        self.assertEqual((repo / "a.txt").read_text(), "a\nuncommitted\ncaller\n")
        self.fake_pi([answer("ok"), SETTLED])
        pi = self.outcome(self.cli("run", "--read-only", "--workdir", repo, "review"))
        # Read-only Pi keeps reading tools by default; --shell opts into commands in the snapshot.
        self.assertIn("--tools read,grep,find,ls", (self.work / "pi.log").read_text().splitlines()[-1])
        self.assertIn("Read-only task", (Path(pi["dir"]) / "prompt.md").read_text())
        self.assertTrue((Path(pi["worktree"]) / "setup-ran").exists())
        # Reading the live tree (--in-place) there is no isolation, so the tool limit comes back.
        self.fake_pi([answer("ok"), SETTLED])
        self.outcome(self.cli("run", "--read-only", "--in-place", "--workdir", repo, "review"))
        self.assertIn("--tools read,grep,find,ls", (self.work / "pi.log").read_text().splitlines()[-1])
        cleaned = self.cli("clean", pi["run"]).stdout
        self.assertIn("removed", cleaned)
        self.assertNotIn("never applied", cleaned)  # a read-only worktree has nothing to merge
        self.assertFalse(Path(pi["worktree"]).exists())

    def test_delegated_agents_cannot_delegate_at_all(self):
        self.fake_pi([answer("ok"), SETTLED])
        self.assertEqual(self.outcome(self.cli("run", "--read-only", "task"))["state"], "answered")
        # One level only, whoever the caller is and whatever it asks for: results come back to the caller.
        for marker in ({"DELEGATE_AGENT": "codex"}, {"DELEGATE_AGENT": "pi"}, {"PI_DELEGATE_AGENT": "pi"},
                       {"PI_DELEGATE_ACTIVE": "1"}):
            env = {**self.env, **marker}
            for args in (["start", "task"], ["run", "--tier", "scout", "--read-only", "task"],
                         ["reply", "last", "more"]):
                result = subprocess.run([str(DELEGATE), *args], cwd=self.work, env=env, capture_output=True,
                                        text=True, timeout=30)
                self.assertEqual(result.returncode, 2, (marker, args))
                self.assertIn("refusing nested delegation", result.stderr)
            lane = subprocess.run([str(DELEGATE), "lane", "true"], cwd=self.work, env=env, timeout=30)
            self.assertEqual(lane.returncode, 0)  # heavy checks still queue

    def purpose_config(self, **tiers):
        config = {"models": {"sol": "p/review-m", "ds": "p/scout-m", "coder": "p/write-m", "slow": "p/ds-m", "gpt": "p/gpt-m", "main": "p/m", "env": "q/env-m"},
                  "thinking": "high", "tiers": {"scout": "ds", "review": "sol", "write": "coder"}}
        config["tiers"].update(tiers)
        return config

    def test_purpose_inference_alias_thinking_and_write_refusal(self):
        self.fake_pi([answer("ok"), SETTLED])
        self.user_config(self.purpose_config())
        result = self.cli("run", "--read-only", "task")
        state = self.outcome(result)
        self.assertEqual((state["tier"], state["tierInferred"]), ("review", True))
        self.assertIn("未指定 --tier，按只读推断为 review 档 → sol（p/review-m，thinking high）", result.stderr)
        self.assertIn("推断", self.cli("status", state["run"], human=True).stdout)
        explicit = self.cli("run", "--read-only", "--model", "sol", "--thinking", "low", "task")
        named = self.outcome(explicit)
        self.assertTrue(named["agentPinned"])
        self.assertFalse(named["tierInferred"])
        self.assertIn("固定模型 p/review-m，thinking low", explicit.stderr)
        self.assertNotIn("未指定", explicit.stderr)
        self.assertIn("--model p/review-m --thinking low", (self.work / "pi.log").read_text().splitlines()[-1])
        reply = self.cli("reply", "--wait", named["run"], "more")
        self.assertEqual(reply.returncode, 0, reply.stderr)
        self.assertIn("--thinking low", (self.work / "pi.log").read_text().splitlines()[-1])
        changed = self.cli("reply", "--wait", self.outcome(reply)["run"], "--model", "coder", "--thinking", "medium", "more")
        self.assertIn("p/write-m，thinking medium", changed.stderr)
        self.assertEqual(changed.returncode, 0, changed.stderr)
        for tier in ("scout", "review"):
            read = self.outcome(self.cli("run", "--tier", tier, "read task"))
            self.assertEqual(read["mode"], "read-only")
        for args in (("--model", "sol:high"), ("--tier", "cheap"), ("--tier", "vision")):
            refused = self.cli("start", "--read-only", *args, "task")
            self.assertEqual(refused.returncode, 2, refused.stderr)
        write = self.cli("run", "task")
        self.assertIn("按写入推断为 write", write.stderr)
        self.assertEqual(self.outcome(write)["tier"], "write")

    def test_alias_substring_ambiguity_and_thinking_suffix_errors(self):
        self.fake_pi([answer("ok"), SETTLED])
        self.user_config(self.purpose_config())
        unique = self.cli("run", "--read-only", "--model", "SO", "task")
        self.assertEqual(unique.returncode, 0, unique.stderr)
        self.assertIn("p/review-m", unique.stderr)
        ambiguous = self.cli("run", "--read-only", "--model", "-m", "task")
        self.assertEqual(ambiguous.returncode, 2)
        for text in ("ambiguous model", "p/review-m", "p/write-m"):
            self.assertIn(text, ambiguous.stderr)
        bad = self.cli("run", "--read-only", "--model", "sol:high", "task")
        self.assertIn("--thinking", bad.stderr)
        config = self.purpose_config()
        config["models"]["sol"] += ":high"
        self.user_config(config)
        self.assertIn("thinking field", self.cli("start", "--read-only", "task").stderr)
        self.user_config({"tiers": {"cheap": "p/m", "strong": "p/m"}})
        self.assertIn("unknown tier", self.cli("start", "--read-only", "task").stderr)

    def test_model_universe_is_registry_not_pis_builtins(self):
        self.fake_pi([answer("ok"), SETTLED])
        self.user_config({"models": {"sol": "p/review-m", "ds": "p/scout-m", "coder": "p/write-m"},
                          "tiers": {"scout": "ds", "review": "sol", "write": "coder"}})
        for name in ("x/named", "named"):
            refused = self.cli("run", "--read-only", "--model", name, "task")
            self.assertEqual(refused.returncode, 2)
            self.assertIn("not registered", refused.stderr)
            self.assertIn("tiers --alias name=provider/id", refused.stderr)
        shown = self.cli("tiers")
        self.assertEqual(shown.returncode, 0, shown.stderr)
        self.assertIn("Pi 里还有 5 个模型未登记", shown.stdout.splitlines())
        self.assertNotIn("x/named", shown.stdout)
        self.assertIn("sol → p/review-m | — | 1M | true | true", shown.stdout)

    def test_images_guard_never_changes_the_chosen_model(self):
        self.fake_pi([answer("ok"), SETTLED])
        self.user_config(self.purpose_config(scout=[{"model": "ds", "maxActive": 10}, "sol"]))
        image = self.work / "shot.png"
        image.write_bytes(b"image fixture")
        for flags in (("--tier", "scout"), ("--model", "ds")):
            result = self.cli("run", "--read-only", *flags, "--image", image, "look")
            self.assertEqual(result.returncode, 2, result.stderr)
            for text in ("p/scout-m", "images=no", "models.json", "input", "image", "--model"):
                self.assertIn(text, result.stderr)
        self.assertFalse((self.work / "pi.log").exists())
        result = self.cli("run", "--read-only", "--tier", "review", "--image", image, "look")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("p/review-m", result.stderr)

    def test_tier_rules_pick_by_local_hours_and_reject_a_list_without_fallback(self):
        always = {"model": "p/ds-m", "hours": "00:00-23:59", "thinking": "low"}
        self.user_config(self.purpose_config(review=[always, "p/gpt-m"]))
        self.env["TZ"] = "UTC"
        self.fake_pi([answer("ok"), SETTLED])
        result = self.cli("run", "--read-only", "task")
        self.assertIn("--model p/ds-m --thinking low", (self.work / "pi.log").read_text().splitlines()[-1])
        self.assertIn("00:00-23:59 p/ds-m", self.cli("tiers").stdout)
        self.user_config(self.purpose_config(review=[always]))
        self.assertIn("ends with a plain model", self.cli("run", "--read-only", "task").stderr)
        for rule in ({"model": "p/m"}, {"model": "p/m", "hours": "8:30-9:00"},
                     {"model": "p/m", "days": "fri-mon"}, {"model": "p/m", "maxActive": 0}):
            self.user_config(self.purpose_config(review=[rule, "p/m"]))
            self.assertIn("tiers.review[0]", self.cli("run", "--read-only", "task").stderr)

    def test_tier_rule_max_active_counts_resolved_alias_models(self):
        self.user_config(self.purpose_config(review=[{"model": "sol", "maxActive": 2, "overflow": "next"}, "coder"]))
        gate = self.work / "gate"
        self.fake_pi([answer("ok"), SETTLED], pre=f"while [ ! -f {gate} ]; do sleep .02; done")
        models = []
        for index in range(3):
            state = self.outcome(self.cli("start", "--read-only", "--name", f"cap{index}", "task"))
            self.addCleanup(self.cli, "stop", state["run"])
            models.append(json.loads((Path(state["dir"]) / "meta.json").read_text())["model"])
        self.assertEqual(models, ["p/review-m", "p/review-m", "p/write-m"])
        gate.touch()
        for index in range(3):
            self.assertEqual(self.cli("wait", f"cap{index}").returncode, 0)

    def test_repository_models_tiers_and_thinking_merge_per_key(self):
        self.user_config(self.purpose_config())
        repo = self.repo({"a.txt": "a\n"})
        (repo / ".delegate.json").write_text(json.dumps({"models": {"sol": "p/m"}, "tiers": {"write": "sol"}, "thinking": "low"}))
        self.fake_pi([answer("ok"), SETTLED])
        result = self.cli("run", "--workdir", repo, "--in-place", "task")
        self.assertIn("p/m，thinking low", result.stderr)
        read = self.cli("run", "--read-only", "--tier", "scout", "--workdir", repo, "task")
        self.assertIn("p/scout-m，thinking low", read.stderr)
        self.env["DELEGATE_SCOUT_MODEL"] = "q/env-m"
        self.env["DELEGATE_THINKING"] = "medium"
        override = self.cli("run", "--read-only", "--tier", "scout", "--thinking", "off", "--workdir", repo, "task")
        self.assertIn("q/env-m，thinking medium", override.stderr)

    def test_all_three_tiers_required_and_tiers_sets_aliases(self):
        self.fake_pi([answer("ok"), SETTLED])
        self.user_config({"tiers": {"scout": "p/scout-m"}})
        refused = self.cli("start", "--read-only", "task")
        self.assertEqual(refused.returncode, 2)
        for text in ("model tiers not configured", "review", "context 1M", "images true", "--scout"):
            self.assertIn(text, refused.stderr)
        self.assertEqual(self.cli("tiers").returncode, 1)
        for option in ("--cheap", "--strong", "--default"):
            self.assertEqual(self.cli("tiers", option, "p/m").returncode, 2)
        for bad in ("p/nope", "nope", "p/write-m:high"):
            self.assertEqual(self.cli("tiers", "--write", bad).returncode, 2, bad)
        done = self.cli("tiers", "--alias", "sol=p/review-m", "--alias", "code=p/write-m",
                        "--review", "sol", "--write", "code", "--thinking", "high")
        self.assertEqual(done.returncode, 0, done.stderr)
        for text in ("review: sol → p/review-m", "thinking high", "context | images | thinking"):
            self.assertIn(text, done.stdout)
        self.assertEqual(self.outcome(self.cli("run", "--read-only", "task"))["state"], "answered")

    def test_transient_failure_changes_to_next_model_in_same_tier(self):
        self.user_config(self.purpose_config(review=[{"model": "sol", "maxActive": 10}, "coder"]))
        self.env["DELEGATE_RESUME_BACKOFF"] = "0.1"
        self.fake_pi([interrupted(), SETTLED], [interrupted(), SETTLED], [answer("found it"), SETTLED], probe=[answer("ok"), SETTLED])
        result = self.cli("run", "--read-only", "--tier", "review", "--retries", "0", "task")
        state = self.outcome(result)
        self.assertEqual((state["state"], state["tier"], state["escalatedFrom"]), ("answered", "review", "p/review-m"))
        self.assertIn("--model p/write-m", (self.work / "pi.log").read_text().splitlines()[-1])
        self.fake_pi([answer(LEAKED), SETTLED])
        malformed = self.outcome(self.cli("run", "--read-only", "--tier", "review", "--retries", "0", "task"))
        self.assertEqual(malformed["state"], "malformed")
        self.assertNotIn("escalatedFrom", malformed)

    def test_wait_until_all_without_runs_collects_everything_pending(self):
        self.fake_pi([answer("ok"), SETTLED])
        for name in ("one", "two"):
            self.assertEqual(self.cli("start", "--read-only", "--name", name, "task").returncode, 0)
        result = self.cli("wait", "--until-all")
        self.assertEqual(result.returncode, 0)
        self.assertEqual(sorted(json.loads(line)["name"] for line in result.stdout.splitlines()
                                if line.startswith('{"run"')), ["one", "two"])
        self.assertIn("no active or undelivered runs", self.cli("wait").stderr)

    def names(self, result):
        return [json.loads(line)["name"] for line in result.stdout.splitlines() if line.startswith('{"run"')]

    def test_wait_any_returns_each_run_as_it_finishes(self):
        self.fake_pi([answer("ok"), SETTLED], pre='case "$*" in *slow*) sleep 4;; esac')
        for name in ("slow", "fast"):
            self.assertEqual(self.cli("start", "--read-only", "--name", name, "task").returncode, 0)
        self.assertEqual(self.cli("wait", "--any", "--stream").returncode, 2)
        first = self.cli("wait", "--any")
        self.assertEqual((first.returncode, self.names(first)), (0, ["fast"]), first.stderr)
        self.assertIn("ok", first.stdout)  # the answer comes with it
        self.assertIn("1 still running", first.stderr)
        self.assertIn("wait --any", first.stderr)
        second = self.cli("wait", "--any")
        self.assertEqual((second.returncode, self.names(second)), (0, ["slow"]), second.stderr)
        self.assertNotIn("still running", second.stderr)
        self.assertIn("no active or undelivered runs", self.cli("wait", "--any").stderr)
        # Named runs that were already reported are skipped, so the same command can be repeated.
        self.assertIn("no active or undelivered runs", self.cli("wait", "--any", "slow", "fast").stderr)

    def test_wait_any_max_exits_75_when_nothing_finished(self):
        self.fake_pi([answer("ok"), SETTLED], sleep=30)
        self.assertEqual(self.cli("start", "--read-only", "--name", "slow", "task").returncode, 0)
        result = self.cli("wait", "--any", "--max", "0.3")
        # A check-in/max glance includes each still-running run.
        self.assertEqual((result.returncode, self.names(result)), (75, ["slow"]))
        self.assertIn("call wait --any again", result.stderr)
        self.cli("stop", "slow")

    def test_wait_completion_timing_and_legacy_finished_at(self):
        self.fake_pi([answer("ok"), SETTLED])
        cursor = 0
        for name in ("old-a", "old-b"):
            started = self.outcome(self.cli("start", "--read-only", "--name", name, "task"))
            while True:
                ev_res = self.cli("wait", "--since", str(cursor), started["run"])
                self.assertEqual(ev_res.returncode, 0, ev_res.stdout + ev_res.stderr)
                objs = [json.loads(line) for line in ev_res.stdout.splitlines() if line.strip()]
                cursor = objs[-1]["cursor"]
                if any(o.get("kind") == "delivered" and o.get("run") == started["run"] for o in objs[:-1]):
                    break
                if objs[-1]["count"] == 0:
                    self.assertTrue((Path(started["dir"]) / "exit_code").exists(), f"{name} stopped without exit_code: {ev_res.stdout}")
                    break
        old_run = Path(started["dir"])
        summary = json.loads((old_run / "summary.json").read_text())
        self.assertRegex(summary.pop("finishedAt"), r"^\d{4}-\d{2}-\d{2}T")
        (old_run / "summary.json").write_text(json.dumps(summary))
        gate = self.work / "release"
        self.addCleanup(gate.touch)
        self.fake_pi([answer("new"), SETTLED], pre=f"while [ ! -f {gate} ]; do sleep .05; done")
        new_run = self.outcome(self.cli("start", "--read-only", "--name", "new", "task"))
        old = self.cli("wait", "--any")
        lines = [json.loads(line) for line in old.stdout.splitlines() if line.startswith('{"run"')]
        self.assertEqual([line["name"] for line in lines], ["old-a", "old-b"])
        self.assertTrue(all(line["completionTiming"] == "already-finished" for line in lines))
        self.assertIn("finishedAt", lines[0])
        self.assertNotIn("finishedAt", lines[1])
        waiter = subprocess.Popen([str(DELEGATE), "wait", "--json", "--any"], env=self.env,
                                  stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        self.addCleanup(waiter.kill)
        self.wait_text(
            Path(new_run["dir"]) / "waiter.lock",
            lambda t: t.strip() == str(waiter.pid),
            "waiter claimed new run",
        )
        gate.touch()
        out, err = waiter.communicate(timeout=10)
        self.assertEqual(waiter.returncode, 0, err)
        self.assertEqual(json.loads(out.splitlines()[0])["completionTiming"], "finished-during-wait")
        self.assertIn("no active or undelivered", self.cli("wait", "--any", "old-a", "old-b", "new").stderr)

    def test_wait_stream_prints_one_line_per_run_and_picks_up_new_runs(self):
        self.env["DELEGATE_CALLER"] = "streamer"
        self.fake_pi([answer("streamed answer"), SETTLED], pre='case "$*" in *slow*) sleep 4;; esac')
        for name in ("slow", "fast"):
            self.assertEqual(self.cli("start", "--read-only", "--name", name, "task").returncode, 0)
        stream = subprocess.Popen([str(DELEGATE), "wait", "--json", "--stream"], cwd=self.work, env=self.env,
                                  stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        self.addCleanup(stream.kill)
        first = json.loads(stream.stdout.readline())
        self.assertEqual((first["name"], first["state"]), ("fast", "answered"))
        self.assertTrue(first["report"].endswith(f"wait {first['run']}"))
        self.assertEqual(self.cli("start", "--read-only", "--name", "late", "task").returncode, 0)
        out, err = stream.communicate(timeout=30)
        self.assertEqual(stream.returncode, 0, err)
        rest = [json.loads(line)["name"] for line in out.splitlines()]
        self.assertEqual(sorted(rest), ["late", "slow"])
        self.assertNotIn("streamed answer", out)  # one line each; the answer is read with wait
        self.assertIn("all 3 runs reported", err)
        collected = self.cli("wait")
        self.assertEqual(sorted(self.names(collected)), ["fast", "late", "slow"])
        self.assertIn("streamed answer", collected.stdout)

    def test_outcome_reports_source_changes_since_the_worktree_snapshot(self):
        # 6.32.0: read paths (`wait`, `status`) are strictly zero-lock and zero-side-effect,
        # so live `source_drift` (which writes temp git indexes / loose trees) is no longer run on read.
        repo = self.repo({"a.txt": "a\n", "b.txt": "b\n", "c.txt": "c\n"})
        self.fake_pi([answer("done"), SETTLED], pre="echo run > a.txt; echo run > b.txt")
        result = self.cli("run", "--worktree", "--workdir", repo, "task")
        state = self.outcome(result)
        self.assertNotIn("sourceDrift", state)
        (repo / "b.txt").write_text("caller\n")
        (repo / "c.txt").write_text("caller\n")
        (repo / "d.txt").write_text("new\n")
        again = self.outcome(self.cli("wait", state["run"]))
        self.assertNotIn("sourceDrift", again)
        self.assertNotIn("sourceDrift", self.outcome(self.cli("status", state["run"])))
        self.assertEqual(list(Path(state["dir"]).glob(".snapshot-index-*")), [])

    def test_caller_is_written_for_start_run_reply_and_waiting_run(self):
        self.fake_pi([answer("ok"), SETTLED])
        self.env["CLAUDE_CODE_SESSION_ID"] = "claude-session"
        first = self.outcome(self.cli("start", "--read-only", "task"))
        self.assertEqual(json.loads((Path(first["dir"]) / "meta.json").read_text())["caller"], "claude-session")
        self.assertEqual(self.cli("wait", first["run"]).returncode, 0)
        self.env["DELEGATE_CALLER"] = "explicit-session"
        self.env["DELEGATE_MAX_ACTIVE"] = "1"
        blocker, gate = self.start_gated("--read-only", "blocker", attempts=([answer("ok"), SETTLED],))
        waiting = self.outcome(self.cli("start", "--read-only", "later"))
        waiting_gate = Path(waiting["dir"]) / ".fake-gate"
        self.addCleanup(lambda: (
            waiting_gate.touch() if waiting_gate.parent.exists() else None,
            self.cli("stop", waiting["dir"]) if Path(waiting["dir"]).exists() else None,
        ))
        self.assertEqual(json.loads((Path(waiting["dir"]) / "meta.json").read_text())["caller"],
                         "explicit-session")
        gate.touch()
        waiting_gate.touch()
        self.assertEqual(self.cli("wait", blocker["run"]).returncode, 0)
        self.assertEqual(self.cli("wait", waiting["run"]).returncode, 0)
        del self.env["DELEGATE_MAX_ACTIVE"]
        self.fake_pi([answer("ok"), SETTLED])
        synchronous = self.outcome(self.cli("run", "--read-only", "another"))
        self.assertEqual(json.loads((Path(synchronous["dir"]) / "meta.json").read_text())["caller"],
                         "explicit-session")
        replied = self.outcome(self.cli("reply", first["run"], "more"))
        self.assertEqual(json.loads((Path(replied["dir"]) / "meta.json").read_text())["caller"],
                         "explicit-session")
        self.assertEqual(self.cli("wait", "--all").returncode, 0)
        self.env.pop("DELEGATE_CALLER")
        self.env.pop("CLAUDE_CODE_SESSION_ID")
        unknown = self.outcome(self.cli("run", "--read-only", "unknown"))
        self.assertIsNone(json.loads((Path(unknown["dir"]) / "meta.json").read_text())["caller"])
        # Other harnesses: Codex and Pi export their session to the commands they run.
        self.env.update(PI_SESSION_ID="pi-session", CODEX_THREAD_ID="codex-thread")
        for expected, source in (("codex-thread", "CODEX_THREAD_ID"), ("pi-session", "PI_SESSION_ID")):
            meta = json.loads((Path(self.outcome(self.cli("run", "--read-only", source))["dir"])
                               / "meta.json").read_text())
            self.assertEqual((meta["caller"], meta["callerSource"]), (expected, source))
            self.env.pop(source)

    def test_protocol_reports_caller_agent_models_and_shadowed_binaries(self):
        self.fake_pi([answer("ok"), SETTLED])
        shadow = self.work / "shadow"
        shadow.mkdir()
        shutil.copy(self.bin / "pi", shadow / "pi")
        self.env.update(PATH=f"{self.bin}:{shadow}:/usr/bin:/bin", CODEX_THREAD_ID="thread-7")
        result = self.cli("protocol")
        self.assertEqual(result.returncode, 0, result.stderr)
        line = json.loads(result.stdout)
        self.assertEqual((line["protocol"], line["caller"]), (1, {"id": "thread-7", "source": "CODEX_THREAD_ID"}))
        [pi] = line["agents"]
        self.assertEqual((pi["name"], pi["tiers"], pi["models"]),
                         ("pi", ["scout", "review", "write"], {"scout": "p/m", "review": "p/m", "write": "p/m"}))
        self.assertEqual(pi["bin"], str((self.bin / "pi").resolve()))
        self.assertEqual(pi["version"], "fake-pi 1.0")
        self.assertEqual(pi["shadowed"], [str(shadow / "pi")])  # as found on PATH, not resolved
        self.user_config({"tiers": {"write": "p/write-m"}})
        self.env.pop("CODEX_THREAD_ID")
        line = json.loads(self.cli("protocol").stdout)
        self.assertIsNone(line["caller"])
        self.assertEqual(line["agents"][0]["models"], {"scout": "", "review": "", "write": "p/write-m"})  # unset shows empty
        self.assertEqual(self.cli("protocol", "extra").returncode, 2)

    def test_wait_collects_only_current_caller_and_reports_other_failure(self):
        self.fake_pi([answer("ok"), SETTLED])
        self.env["DELEGATE_CALLER"] = "other"
        failed = self.outcome(self.cli("start", "--name", "old-failure", "--accept", "false", "task"))
        self.until(lambda: (Path(failed["dir"]) / "exit_code").exists(), "failed run")
        self.assertEqual(json.loads(self.cli("status", failed["run"]).stdout)["state"], "rejected")
        self.env["DELEGATE_CALLER"] = "mine"
        started = self.cli("start", "--read-only", "--name", "new-success", "task")
        self.assertEqual(started.returncode, 0, started.stderr)
        self.assertIn("old-failure", started.stderr)
        self.assertIn("wait --all", started.stderr)
        self.assertRegex(started.stderr, r"old-failure \d+[smhd]")
        own = self.outcome(started)
        result = self.cli("wait")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(own["run"], result.stdout)
        self.assertNotIn(failed["run"], result.stdout)
        self.assertIn("1 other runs", result.stderr)
        self.assertFalse((Path(failed["dir"]) / ".delivered").exists())
        old_meta_path = Path(failed["dir"]) / "meta.json"
        old_meta = json.loads(old_meta_path.read_text())
        del old_meta["caller"]  # pre-5.8 records also belong to the other-run summary
        old_meta["name"] = "old\nfailure"
        old_meta_path.write_text(json.dumps(old_meta))
        run_hint = self.cli("run", "--read-only", "quick").stderr
        self.assertIn("old failure", run_hint)
        self.assertEqual(sum("other runs" in line for line in run_hint.splitlines()), 1)
        replied = self.cli("reply", own["run"], "more")
        self.assertIn("old failure", replied.stderr)
        self.assertEqual(self.cli("wait", self.outcome(replied)["run"]).returncode, 0)
        self.assertEqual(self.cli("wait").returncode, 0)
        self.assertEqual(self.cli("wait", "--all").returncode, 1)

    def test_unknown_caller_wait_collects_all_and_status_reports_age(self):
        self.fake_pi([answer("ok"), SETTLED])
        self.env["DELEGATE_CALLER"] = "old"
        old = self.outcome(self.cli("start", "--read-only", "--name", "older", "task"))
        self.until(lambda: (Path(old["dir"]) / "exit_code").exists(), "older run to finish")
        meta_path = Path(old["dir"]) / "meta.json"
        meta = json.loads(meta_path.read_text())
        meta["startedEpoch"] = int(time.time()) - 2 * 86400
        meta_path.write_text(json.dumps(meta))
        self.env.pop("DELEGATE_CALLER")
        launched = self.cli("start", "--read-only", "--name", "newer", "task")
        self.assertIn("older 2d", launched.stderr)
        new = self.outcome(launched)
        status = json.loads(self.cli("status", old["run"]).stdout)
        self.assertGreaterEqual(status["ageSeconds"], 2 * 86400)
        result = self.cli("wait", "--until-all")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(old["run"], result.stdout)
        self.assertIn(new["run"], result.stdout)
        self.assertNotIn("other runs", result.stderr)
        del meta["startedEpoch"]
        meta_path.write_text(json.dumps(meta))
        self.assertNotIn("ageSeconds", json.loads(self.cli("status", old["run"]).stdout))

    def test_images_are_attached(self):
        image = self.work / "shot.png"
        image.write_bytes(b"png")
        self.fake_pi([answer("blue"), SETTLED])
        self.assertEqual(self.cli("run", "--image", "shot.png", "what color?").returncode, 0)
        self.assertTrue((self.work / "pi.log").read_text().split()[-1] == f"@{image}")
        result = self.cli("start", "--image", "missing.png", "task")
        self.assertEqual(result.returncode, 2)
        self.assertIn("image does not exist", result.stderr)

    def test_machine_wide_limits_queue_extra_runs(self):
        self.fake_pi([answer("slow"), SETTLED], sleep=30)
        self.env.update(DELEGATE_MAX_ACTIVE="2")
        first = json.loads(self.cli("start", "--read-only", "--name", "one", "task").stdout)["run"]
        # Runs from another project (another runs root) share the machine's pool.
        self.env["DELEGATE_RUNS"] = str(self.work / "runs2")
        self.assertEqual(self.cli("start", "--read-only", "--name", "two", "task").returncode, 0)
        result = self.cli("start", "--read-only", "task")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("DELEGATE_MAX_ACTIVE=2", result.stderr)
        self.assertEqual(self.outcome(result)["state"], "waiting")
        self.env["DELEGATE_RUNS"] = str(self.work / "runs")
        self.cli("stop", first)
        self.assertEqual(self.cli("start", "--read-only", "--name", "freed", "task").returncode, 0)
        self.env["DELEGATE_MAX_ACTIVE"] = "0"  # 0 lifts the limit
        self.assertEqual(self.cli("start", "--read-only", "task").returncode, 0)
        self.env["DELEGATE_MAX_ACTIVE"] = "many"
        self.assertIn("non-negative integer", self.cli("start", "--read-only", "task").stderr)
        for root in ("runs", "runs2"):
            self.env["DELEGATE_RUNS"] = str(self.work / root)
            for line in self.cli("status", "--all").stdout.splitlines():
                obj = json.loads(line)
                if "dir" in obj:
                    self.cli("stop", obj["dir"])

    def repo(self, files):
        repo = self.work / "repo"
        repo.mkdir()
        git = ["git", "-C", str(repo), "-c", "user.name=t", "-c", "user.email=t@t"]
        subprocess.run(git[:3] + ["init", "-q"], check=True)
        for name, text in files.items():
            (repo / name).parent.mkdir(parents=True, exist_ok=True)
            (repo / name).write_text(text)
        subprocess.run(git + ["add", "-A"], check=True)
        subprocess.run(git + ["commit", "-qm", "init"], check=True)
        return repo

    def test_changes_are_exact_and_listed_like_a_diffstat(self):
        repo = self.repo({"dirty.txt": "a\n", "gone.txt": "bye\n", "kept.txt": "same\n", ".gitignore": "cache/\n"})
        (repo / "dirty.txt").write_text("a\nmine\n")  # the caller's edit, before the run
        (repo / "big.bin").write_bytes(b"0" * 64)
        self.env["DELEGATE_SNAPSHOT_MAX_BYTES"] = "32"
        self.fake_pi([answer("done"), SETTLED], pre="echo theirs >> dirty.txt; rm gone.txt; echo n > new.txt; "
                     "echo x > kept.txt; echo same > kept.txt; mkdir cache; echo c > cache/f; echo 1 >> big.bin")
        result = self.cli("run", "--workdir", repo, "task")
        state = self.outcome(result)
        self.assertEqual(state["files"], ["big.bin", "dirty.txt", "gone.txt", "new.txt"])
        self.assertEqual({k: state["changes"][k] for k in ("files", "added", "deleted")},
                         {"files": 4, "added": 2, "deleted": 1})
        self.assertIn(" M dirty.txt  +1 -0", result.stdout)
        self.assertIn(" D gone.txt  +0 -1", result.stdout)
        self.assertIn(" M big.bin  large file", result.stdout)
        self.assertLess(result.stdout.index("===== changes"), result.stdout.index("===== result"))
        diff = self.cli("diff", "last").stdout
        self.assertIn("+theirs", diff)
        # git-style path limiting, with or without the `--` separator
        for args in (("diff", "last", "--", "dirty.txt"), ("diff", "last", "dirty.txt"), ("diff", "--", "dirty.txt")):
            limited = self.cli(*args)
            self.assertEqual(limited.returncode, 0, (args, limited.stderr))
            self.assertIn("+theirs", limited.stdout, args)
            self.assertNotIn("new.txt", limited.stdout, args)
        self.assertNotIn("+mine", diff)  # dirty before the run: not the agent's work
        self.assertEqual(subprocess.run(["git", "-C", str(repo), "diff", "--cached", "--name-only"],
                                        capture_output=True, text=True).stdout, "")  # real index untouched
        self.fake_pi([answer("looked"), SETTLED])
        unchanged = self.cli("run", "--workdir", repo, "task")
        self.assertIn("===== changes: ", unchanged.stdout.split("none")[0])
        self.assertNotIn("shape", self.outcome(unchanged))

    def test_write_shape_uses_snapshot_diff_and_truncates_each_list(self):
        repo = self.repo({"apps/api/service.py": "keep1\nkeep2\nold\n", "apps/api/other.py": "x\n",
                          "packages/ui/button.ts": "old\n", "package.json": "{}\n",
                          "pnpm-lock.yaml": "lock\n", "gone-a.txt": "a\n",
                          "gone-b.txt": "b\n", "gone-c.txt": "c\n"})
        self.env["DELEGATE_SHAPE_LIMIT"] = "2"
        self.fake_pi([answer("done"), SETTLED], pre=(
            "printf 'keep1\\nkeep2\\none\\ntwo\\nthree\\n' > apps/api/service.py; "
            "printf 'one\\ntwo\\n' > apps/api/other.py; "
            "printf 'x\\ny\\nz\\nq\\n' > packages/ui/button.ts; "
            "echo x > package.json; echo y > pnpm-lock.yaml; "
            "rm gone-a.txt gone-b.txt gone-c.txt; "
            "mkdir -p .github/workflows; echo ci > .github/workflows/check.yml"))
        result = self.cli("run", "--workdir", repo, "task")
        state = self.outcome(result)
        shape = state["shape"]
        self.assertEqual(len(shape["dirs"]), 2)
        self.assertGreaterEqual(shape["dirsMore"], 1)
        self.assertEqual(shape["largest"], [
            {"path": "apps/api/service.py", "lines": 5},
            {"path": "packages/ui/button.ts", "lines": 4}])
        self.assertEqual(shape["largestMore"], 4)
        self.assertEqual(shape["config"], [".github/workflows/check.yml", "package.json"])
        self.assertEqual(shape["configMore"], 1)
        self.assertEqual(shape["removed"], ["gone-a.txt", "gone-b.txt"])
        self.assertEqual(shape["removedMore"], 1)
        self.assertIn("apps/api +5 -2", result.stdout)
        self.assertIn("largest after: apps/api/service.py (5 lines)", result.stdout)
        self.assertLess(result.stdout.index("===== changes"), result.stdout.index("===== shape"))
        self.assertLess(result.stdout.index("===== shape"), result.stdout.index("===== result"))
        self.assertEqual(json.loads((Path(state["dir"]) / "summary.json").read_text())["shape"], shape)

    def test_read_only_shape_is_omitted_even_when_workspace_changes(self):
        repo = self.repo({"a.txt": "a\n"})
        self.fake_pi([answer("done"), SETTLED], pre="echo changed >> a.txt")
        result = self.cli("run", "--read-only", "--workdir", repo, "task")
        self.assertNotIn("shape", self.outcome(result))
        self.assertNotIn("===== shape =====", result.stdout)

    def test_worktree_isolates_the_run_and_apply_merges_it_back(self):
        repo = self.repo({"a.txt": "1\n2\n3\n4\n5\n", "b.txt": "b\n", ".gitignore": ".env\ndata/\n"})
        (repo / ".delegate.json").write_text(json.dumps({"worktree": {
            "copy": [".env"], "link": ["data"], "setup": ["test -f .env && touch setup-ran"]}}))
        (repo / ".env").write_text("SECRET=1\n")
        (repo / "data").mkdir()
        (repo / "b.txt").write_text("b\nuncommitted\n")
        self.fake_pi([answer("done"), SETTLED], pre='pwd > "$PI_LOG.cwd"; sed -i s/1/one/ a.txt; '
                     'grep -q uncommitted b.txt && echo seeded > seen.txt; test -L data && rm setup-ran')
        result = self.cli("run", "--worktree", "--accept", "test -f seen.txt", "--workdir", repo, "task")
        state = self.outcome(result)
        self.assertEqual(state["state"], "delivered", result.stdout + result.stderr)
        tree = Path(state["worktree"])
        self.assertEqual((self.work / "pi.log.cwd").read_text().strip(), str(tree))
        self.assertTrue(str(tree).startswith(str(self.work / "cache/delegate/worktrees")))
        self.assertEqual(state["files"], ["a.txt", "seen.txt"])  # link, copy and setup output are not its work
        self.assertEqual((repo / "a.txt").read_text(), "1\n2\n3\n4\n5\n")  # source untouched until apply
        self.assertIn(f"apply {state['run']}", state["next"])
        self.assertIn("apply", result.stdout)
        (repo / "a.txt").write_text("1\n2\n3\n4\nfive\n")  # the caller keeps working meanwhile
        # Default apply refuses dirty overlap until committed or --allow-dirty-overlap is passed.
        self.assertEqual(self.cli("apply", "--json", "--keep", "--dry-run").returncode, 1)
        self.assertEqual(self.cli("apply", "--json", "--keep", state["run"]).returncode, 1)
        self.assertFalse((repo / "seen.txt").exists())
        self.assertEqual(self.cli("apply", "--json", "--keep", "--dry-run", "--allow-dirty-overlap").returncode, 0)
        self.assertFalse((repo / "seen.txt").exists())

        applied = self.cli("apply", "--json", "--keep", "--allow-dirty-overlap", state["run"])
        self.assertEqual(applied.returncode, 0, applied.stdout + applied.stderr)
        self.assertEqual((repo / "a.txt").read_text(), "one\n2\n3\n4\nfive\n")
        self.assertEqual((repo / "seen.txt").read_text(), "seeded\n")
        self.assertNotIn("next", self.outcome(self.cli("status", state["run"])))  # merged: nothing left to do
        # Re-applying an already-applied run is idempotent and leaves the workspace untouched.
        (repo / "a.txt").write_text("uno\n2\n3\n4\nfive\n")
        (repo / "seen.txt").unlink()
        idem = self.cli("apply", "--json", "--keep", "--allow-dirty-overlap", state["run"])
        self.assertEqual(idem.returncode, 0, idem.stdout + idem.stderr)
        self.assertTrue(self.outcome(idem)["apply"]["alreadyApplied"])
        self.assertIn("已于 ", idem.stderr)
        self.assertFalse((repo / "seen.txt").exists())
        # Reset `.applied` to verify conflict refusal and `--merge` conflict markers on an unapplied run.
        (Path(state["dir"]) / ".applied").unlink()
        refused = self.cli("apply", "--json", "--keep", "--allow-dirty-overlap", state["run"])
        self.assertEqual(refused.returncode, 3)
        self.assertIn("nothing applied", refused.stderr)
        self.assertFalse((repo / "seen.txt").exists())
        merged = self.cli("apply", "--json", "--keep", "--merge", state["run"])
        self.assertEqual(merged.returncode, 3)
        self.assertIn("<<<<<<< current", (repo / "a.txt").read_text())
        self.assertIn("1 个文件有冲突标记待解决: a.txt", merged.stderr)
        self.assertNotIn("apply failed", merged.stderr)
        self.assertTrue((repo / "seen.txt").exists())
        self.assertTrue((Path(state["dir"]) / ".applied").exists())  # markers landed every change
        self.assertNotIn("never applied", self.cli("clean", state["run"]).stdout)
        self.assertFalse(tree.exists())
        self.assertNotIn(str(tree), subprocess.run(["git", "-C", str(repo), "worktree", "list"],
                                                   capture_output=True, text=True).stdout)

    def test_worktree_copy_includes_ignored_files_and_directories_and_skips_missing(self):
        repo = self.repo({"a.txt": "a\n", ".gitignore": ".local/\n.env\n"})
        (repo / ".local/scan").mkdir(parents=True, exist_ok=True)
        (repo / ".local/scan/material.txt").write_text("prepared\n")
        (repo / ".env").write_text("TOKEN=local\n")
        (repo / ".delegate.json").write_text(json.dumps({"worktree": {
            "copy": [".local/scan", ".env", ".local/missing"]}}))
        self.fake_pi([answer("done"), SETTLED], pre="test -f .local/scan/material.txt && test -f .env")
        result = self.cli("run", "--worktree", "--workdir", repo, "task")
        state = self.outcome(result)
        tree = Path(state["worktree"])
        self.assertEqual((tree / ".local/scan/material.txt").read_text(), "prepared\n")
        self.assertEqual((tree / ".env").read_text(), "TOKEN=local\n")
        (tree / ".local/scan/material.txt").write_text("colleague\n")
        self.assertEqual((repo / ".local/scan/material.txt").read_text(), "prepared\n")
        self.assertEqual(state["state"], "answered")
        self.assertEqual(state.get("files", []), [])
        self.assertIn(".local/missing", result.stderr)
        log = (Path(state["dir"]) / "supervisor.log").read_text()
        self.assertIn("worktree source missing, skipping", log)
        self.assertIn(".local/missing", log)

    def test_worktree_setup_failure_and_non_git_are_reported(self):
        repo = self.repo({"a.txt": "a\n"})
        (repo / ".delegate.json").write_text(json.dumps({"worktree": {"setup": "exit 7"}}))
        self.fake_pi([answer("never"), SETTLED])
        state = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "task"))
        self.assertEqual(state["state"], "failed")
        self.assertIn("exit 7", state["error"])
        self.assertFalse((self.work / "pi.log").exists())
        result = self.cli("start", "--worktree", "task")
        self.assertEqual(result.returncode, 2)
        self.assertIn("needs a git repository", result.stderr)

    def test_reply_continues_the_session_in_the_same_place(self):
        repo = self.repo({"a.txt": "a\n"})
        self.fake_pi([answer("first"), SETTLED], pre="echo more >> a.txt")
        first = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "--accept", "true", "task"))
        self.fake_pi([answer("second"), SETTLED], pre="echo again >> a.txt")
        result = self.cli("reply", "--wait", first["run"], "one more thing")
        second = self.outcome(result)
        self.assertEqual((second["state"], second["parent"], second["worktree"]),
                         ("delivered", first["run"], first["worktree"]))
        calls = [line.split() for line in (self.work / "pi.log").read_text().splitlines()]
        fork = Path(calls[1][calls[1].index("--fork") + 1])  # a copy of the first run's session
        self.assertEqual(fork.name, f"t_{calls[0][calls[0].index('--session-id') + 1]}.jsonl")
        self.assertEqual(fork.parent, Path(second["dir"]) / "fork")
        self.assertEqual((Path(second["dir"]) / "prompt.md").read_text(), "one more thing\n\n只在当前工作目录内改文件；提示里出现的其他绝对路径只读\n")
        self.assertIn("+again", self.cli("diff", second["run"]).stdout)
        self.assertNotIn("+more", self.cli("diff", second["run"]).stdout)
        self.assertIn("+more", self.cli("diff", "--total", second["run"]).stdout)
        self.fake_pi([answer("third"), SETTLED], pre="echo last >> a.txt")
        third = self.outcome(self.cli("reply", "--over-limit", "reply mechanics", "--wait", first["run"], "and finally"))  # the conversation's latest run
        self.assertEqual(third["parent"], second["run"])
        self.assertEqual(self.cli("apply", "--json", "--keep", first["run"]).returncode, 0)
        self.assertEqual((repo / "a.txt").read_text(), "a\nmore\nagain\nlast\n")
        self.assertTrue(all((Path(r["dir"]) / ".applied").exists() for r in (first, second, third)))

    def test_reply_returns_immediately_unless_wait_is_requested(self):
        self.fake_pi([answer("first"), SETTLED])
        first = self.outcome(self.cli("run", "task"))
        self.fake_pi([answer("later"), SETTLED], sleep=2)
        launched = self.cli("reply", first["run"], "more")
        self.assertEqual(launched.returncode, 0, launched.stderr)
        state = self.outcome(launched)
        self.assertEqual(state["state"], "running")
        self.assertNotIn("later", launched.stdout)
        self.assertFalse((Path(state["dir"]) / "exit_code").exists())
        self.assertIn("later", self.cli("wait", state["run"]).stdout)
        self.fake_pi([answer("waited"), SETTLED])
        waited = self.cli("reply", "--wait", state["run"], "one more")
        self.assertEqual(self.outcome(waited)["state"], "answered")
        self.assertIn("waited", waited.stdout)
        self.assertEqual(self.cli("reply", "--max", "1s", state["run"], "invalid").returncode, 2)

    def test_a_conversation_name_refers_to_its_newest_reply(self):
        self.fake_pi([answer("first"), SETTLED])
        first = self.outcome(self.cli("run", "--name", "conv", "task"))
        self.fake_pi([answer("second"), SETTLED])
        second = self.outcome(self.cli("reply", "--wait", "conv", "more"))
        self.assertEqual(self.outcome(self.cli("status", "conv"))["run"], second["run"])
        self.assertIn("second", self.cli("result", "conv").stdout)
        self.assertEqual(self.outcome(self.cli("status", first["run"]))["run"], first["run"])  # a run id stays exact

    def test_apply_handles_modes_large_files_and_unsafe_paths(self):
        repo = self.repo({"run.sh": "echo hi\n", "img.bin": "\0old", "sub/f.txt": "f\n"})
        self.env["DELEGATE_SNAPSHOT_MAX_BYTES"] = "32"
        self.fake_pi([answer("done"), SETTLED], pre="chmod +x run.sh; head -c 100 /dev/zero > big.dat; "
                     "printf '\\0new' > img.bin; echo g > sub/f.txt")
        state = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "task"))
        self.assertIn(" A big.dat  large file", self.cli("wait", state["run"]).stdout)
        (repo / "img.bin").write_bytes(b"\0mine")  # binary edited on both sides
        outside = self.work / "outside"
        outside.mkdir()
        (outside / "f.txt").write_text("f\n")
        shutil.rmtree(repo / "sub")
        (repo / "sub").symlink_to(outside)  # writing through it would leave the repository
        result = self.cli("apply", "--json", "--keep", "--merge", state["run"])
        self.assertEqual(result.returncode, 3)
        self.assertIn("skipped          img.bin", result.stdout)
        self.assertIn("skipped          sub/f.txt", result.stdout)
        self.assertEqual((outside / "f.txt").read_text(), "f\n")
        self.assertTrue(os.access(repo / "run.sh", os.X_OK))
        self.assertEqual((repo / "big.dat").stat().st_size, 100)
        self.assertFalse((Path(state["dir"]) / ".applied").exists())  # skipped files keep the worktree listed

    def test_reply_survives_cleaning_earlier_rounds(self):
        self.fake_pi([answer("one"), SETTLED])
        first = self.outcome(self.cli("run", "--read-only", "task"))
        second = self.outcome(self.cli("reply", "--wait", first["run"], "more"))
        self.cli("clean", first["run"])
        self.assertEqual(self.outcome(self.cli("reply", "--wait", second["run"], "again"))["state"], "answered")
        calls = [line.split() for line in (self.work / "pi.log").read_text().splitlines()]
        self.assertTrue(all("--fork" in call for call in calls[1:]))

    def test_agent_that_outlives_its_supervisor_blocks_clean_until_stopped(self):
        orphan, _ = self.start_gated("--name", "orphan", "task", attempts=([answer("slow"), SETTLED],))
        run = Path(orphan["dir"])
        os.kill(int((run / "pid").read_text()), signal.SIGKILL)
        agent = int((run / "agent.pid").read_text())
        self.assertIn("outlived the supervisor", self.cli("clean", "orphan").stderr)
        self.assertEqual(self.cli("start", "--name", "rival", "task").returncode, 2)  # still writing here
        self.cli("stop", "orphan")
        self.wait_gone(agent, "the orphaned agent to go")
        self.assertIn("removed", self.cli("clean", "orphan").stdout)

    def test_snapshot_survives_undecodable_names_and_sees_submodules(self):
        repo = self.repo({"a.txt": "a\n"})
        (repo / os.fsdecode(b"caf\xe9.txt")).write_text("x")
        self.fake_pi([answer("looked"), SETTLED], pre="echo oops > stray.txt")
        state = self.outcome(self.cli("run", "--read-only", "--workdir", repo, "review"))
        self.assertEqual(state["readOnlyViolation"], ["stray.txt"])
        sub = self.work / "lib"
        subprocess.run(["git", "init", "-q", str(sub)], check=True)
        (sub / "lib.txt").write_text("l\n")
        git = ["-c", "user.name=t", "-c", "user.email=t@t", "-c", "protocol.file.allow=always"]
        subprocess.run(["git", "-C", str(sub), *git, "add", "-A"], check=True)
        subprocess.run(["git", "-C", str(sub), *git, "commit", "-qm", "lib"], check=True)
        subprocess.run(["git", "-C", str(repo), *git, "submodule", "add", "-q", str(sub), "vendor"], check=True,
                       capture_output=True)
        subprocess.run(["git", "-C", str(repo), *git, "commit", "-qm", "sub"], check=True)
        self.fake_pi([answer("looked"), SETTLED], pre="echo edit >> vendor/lib.txt")
        # In place: a new worktree leaves submodules empty.
        state = self.outcome(self.cli("run", "--read-only", "--in-place", "--workdir", repo,
                                      "review"))
        self.assertEqual(state["workspaceChanged"], ["vendor"])
        self.assertIn(" M vendor  submodule contents", self.cli("wait", state["run"]).stdout)

    def test_read_only_snapshot_keeps_uncommitted_submodule_pointers(self):
        # The caller has moved a submodule forward without committing the pointer yet: a reader must see that,
        # and must not be blamed for it (its worktree's index keeps the snapshot, only HEAD is the caller's).
        repo = self.repo({"a.txt": "a\n"})
        sub = self.work / "lib"
        git = ["-c", "user.name=t", "-c", "user.email=t@t", "-c", "protocol.file.allow=always"]
        subprocess.run(["git", "init", "-q", str(sub)], check=True)
        (sub / "lib.txt").write_text("v1\n")
        subprocess.run(["git", "-C", str(sub), *git, "add", "-A"], check=True)
        subprocess.run(["git", "-C", str(sub), *git, "commit", "-qm", "v1"], check=True)
        subprocess.run(["git", "-C", str(repo), *git, "submodule", "add", "-q", str(sub), "vendor"], check=True,
                       capture_output=True)
        subprocess.run(["git", "-C", str(repo), *git, "commit", "-qm", "vendor"], check=True)
        (repo / "vendor/lib.txt").write_text("v2\n")
        subprocess.run(["git", "-C", str(repo / "vendor"), *git, "commit", "-qam", "v2"], check=True)
        self.fake_pi([answer("looked"), SETTLED])
        state = self.outcome(self.cli("run", "--read-only", "--workdir", repo, "review"))
        self.assertEqual(state["state"], "answered")
        for key in ("readOnlyViolation", "workspaceChanged", "warning"):
            self.assertNotIn(key, state)
        staged = subprocess.run(["git", "-C", state["worktree"], "diff", "--cached", "--name-only", "HEAD"],
                                capture_output=True, text=True).stdout.split()
        self.assertIn("vendor", staged)  # the new pointer shows against the caller's HEAD

    def sub_repo(self):
        """A repository with a committed submodule `vendor` (a worktree starts with it uninitialized)."""
        repo = self.repo({"a.txt": "a\n"})
        sub = self.work / "lib"
        git = ["-c", "user.name=t", "-c", "user.email=t@t", "-c", "protocol.file.allow=always"]
        subprocess.run(["git", "init", "-q", str(sub)], check=True)
        (sub / "lib.txt").write_text("v1\n")
        subprocess.run(["git", "-C", str(sub), *git, "add", "-A"], check=True)
        subprocess.run(["git", "-C", str(sub), *git, "commit", "-qm", "v1"], check=True)
        subprocess.run(["git", "-C", str(repo), *git, "submodule", "add", "-q", sub.as_uri(), "vendor"], check=True,
                       capture_output=True)
        subprocess.run(["git", "-C", str(repo), *git, "commit", "-qm", "vendor"], check=True)
        return repo

    def test_initializing_a_submodule_to_run_tests_is_not_a_change(self):
        repo = self.sub_repo()
        init = "git -c protocol.file.allow=always submodule update --init -q vendor"
        self.fake_pi([answer("done"), SETTLED], pre=f"{init}; echo more >> a.txt")
        state = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "task"))
        self.assertEqual(state["files"], ["a.txt"])  # the checkout it needed for tests is not its work
        applied = self.cli("apply", "--json", "--keep", state["run"])
        self.assertEqual(applied.returncode, 0, applied.stdout + applied.stderr)
        self.assertEqual((repo / "a.txt").read_text(), "a\nmore\n")
        # Editing inside the submodule it initialized is still a change.
        self.fake_pi([answer("done"), SETTLED], pre=f"{init}; echo v2 >> vendor/lib.txt")
        state = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "task"))
        self.assertEqual(state["files"], ["vendor"])

    def test_protected_paths_reject_a_run_that_touches_them(self):
        repo = self.repo({"a.txt": "a\n", "tests/t.txt": "t\n", "docs/spec.md": "s\n"})
        self.fake_pi([answer("done"), SETTLED], pre="echo x >> a.txt; echo cheat >> tests/t.txt")
        state = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "--protect", "tests/",
                                      "--protect", "docs/spec.md", "--accept", "true", "task"))
        self.assertEqual((state["state"], state["protectViolation"]), ("rejected", ["tests/t.txt"]))
        self.assertNotIn("accept", state)  # acceptance never runs on a forbidden change
        self.assertIn("protect", (Path(state["dir"]) / "prompt.md").read_text().lower())  # it was told
        self.fake_pi([answer("done"), SETTLED], pre="echo x >> a.txt")
        state = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "--protect", "tests/",
                                      "--accept", "true", "task"))
        self.assertEqual(state["state"], "delivered")
        self.assertNotIn("protectViolation", state)

    def test_in_reviews_an_upstream_worktree_without_touching_it(self):
        repo = self.repo({"a.txt": "a\n"})
        self.fake_pi([answer("changed"), SETTLED], pre="echo impl >> a.txt")
        impl = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "--name", "impl", "change a"))
        # The reviewer reads what impl produced, in a snapshot of its worktree, with impl's changes against HEAD.
        self.fake_pi([answer("reviewed"), SETTLED], pre='pwd > "$PI_LOG.cwd"; git diff HEAD > "$PI_LOG.diff"; '
                                                        'echo stray > stray.txt')
        review = self.outcome(self.cli("run", "--read-only", "--in", "impl", "--name", "rv",
                                       "review impl"))
        self.assertEqual(review["state"], "answered")
        self.assertNotEqual(review["worktree"], impl["worktree"])
        self.assertEqual((self.work / "pi.log.cwd").read_text().strip(), review["worktree"])
        self.assertIn("+impl", (self.work / "pi.log.diff").read_text())
        self.assertEqual(review["readOnlyViolation"], ["stray.txt"])
        self.assertFalse((Path(impl["worktree"]) / "stray.txt").exists())  # impl's work is untouched
        self.assertEqual(self.cli("apply", "--json", "--keep", "impl").returncode, 0)
        self.assertFalse((repo / "stray.txt").exists())
        self.assertEqual(self.cli("run", "--in", "impl", "--name", "w", "write").returncode, 2)  # read-only only
        # Cleaning removes the reviewer's worktree from the repository's registry too, not just the directory,
        # even when the upstream it was taken from has been cleaned first.
        self.assertIn("removed", self.cli("clean", "impl").stdout)
        self.assertIn("removed", self.cli("clean", "rv").stdout)
        listed = subprocess.run(["git", "-C", str(repo), "worktree", "list", "--porcelain"], capture_output=True,
                                text=True).stdout
        self.assertNotIn(review["worktree"], listed)
        self.assertNotIn("prunable", listed)

    def test_in_ignores_linked_paths_of_the_upstream_worktree(self):
        # A submodule the upstream worktree links (.delegate.json) is not its change: a reviewer working --in it
        # must not see the link as a gitlink turned into a symlink, nor be blamed for it.
        repo = self.sub_repo()
        (repo / ".delegate.json").write_text(json.dumps({"worktree": {"link": ["vendor"]}}))
        self.fake_pi([answer("changed"), SETTLED], pre="echo impl >> a.txt")
        self.outcome(self.cli("run", "--worktree", "--workdir", repo, "--name", "impl", "change a"))
        self.fake_pi([answer("reviewed"), SETTLED], pre='git diff HEAD --name-only > "$PI_LOG.names"')
        review = self.outcome(self.cli("run", "--read-only", "--in", "impl", "--name", "rv", "review impl"))
        self.assertEqual(review["state"], "answered")
        self.assertEqual((self.work / "pi.log.names").read_text().split(), ["a.txt"])
        for key in ("readOnlyViolation", "warning"):
            self.assertNotIn(key, review)

    def test_reply_can_move_the_conversation_to_the_strong_model(self):
        self.user_config({"tiers": {"review": "p/m", "scout": "p/scout-m", "write": "p/write-m"}})
        repo = self.repo({"a.txt": "a\n"})
        self.fake_pi([answer("draft"), SETTLED], pre="echo draft >> a.txt")
        draft = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "--name", "d", "draft"))
        self.fake_pi([answer("polished"), SETTLED], pre="echo polish >> a.txt")
        polished = self.outcome(self.cli("reply", "--wait", "d", "--tier", "write", "polish the draft"))
        self.assertEqual((polished["state"], polished["tier"], polished["worktree"]),
                         ("answered", "write", draft["worktree"]))
        call = (self.work / "pi.log").read_text().splitlines()[-1]
        self.assertIn("--model p/write-m", call)
        self.assertIn("--fork", call)  # same colleague, same session, another model
        self.assertIn("this conversation writes", self.cli("reply", "d", "--tier", "scout", "more").stderr)
        self.assertEqual(self.cli("apply", "--json", "--keep", "d").returncode, 0)
        self.assertEqual((repo / "a.txt").read_text(), "a\ndraft\npolish\n")

    def test_apply_after_an_earlier_apply_merges_only_what_is_new(self):
        # Round one is applied (and committed); round two edits the very lines round one added. Applying the
        # conversation again must start from what was already applied, not from the conversation's start.
        repo = self.repo({"a.txt": "a\nb\nc\n", "b.txt": "x\n"})
        git = ["git", "-C", str(repo), "-c", "user.name=t", "-c", "user.email=t@t"]
        self.fake_pi([answer("one"), SETTLED], pre="sed -i s/b/round-one/ a.txt")
        first = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "--name", "conv", "one"))
        self.assertEqual(self.cli("apply", "--json", "--keep", first["run"]).returncode, 0)
        subprocess.run([*git, "commit", "-qam", "round one"], check=True)
        (repo / "b.txt").write_text("x\ncaller\n")  # the caller keeps working elsewhere
        self.fake_pi([answer("two"), SETTLED], pre="sed -i s/round-one/round-two/ a.txt")
        self.outcome(self.cli("reply", "--wait", "conv", "two"))
        applied = self.cli("apply", "--json", "--keep", "conv")
        self.assertEqual(applied.returncode, 0, applied.stdout + applied.stderr)
        self.assertEqual((repo / "a.txt").read_text(), "a\nround-two\nc\n")
        self.assertEqual((repo / "b.txt").read_text(), "x\ncaller\n")
        again = self.cli("apply", "--json", "--keep", "conv")
        self.assertEqual(again.returncode, 0, again.stdout + again.stderr)
        self.assertTrue(self.outcome(again)["apply"]["alreadyApplied"])
        self.assertIn("已于 ", again.stderr)  # applying twice is idempotent and harmless

    def test_reply_sync_brings_the_callers_later_work_into_the_worktree(self):
        # The caller wrote a test after the run started; `reply --sync` lets the colleague see it, and the
        # caller's own work is not merged back twice.
        repo = self.repo({"a.txt": "a\n", "b.txt": "b\n"})
        self.fake_pi([answer("one"), SETTLED], pre="echo agent >> a.txt")
        self.outcome(self.cli("run", "--worktree", "--workdir", repo, "--name", "conv", "one"))
        (repo / "tests").mkdir()
        (repo / "tests/new.txt").write_text("new test\n")
        (repo / "b.txt").write_text("b\ncaller\n")
        self.fake_pi([answer("two"), SETTLED], pre="cat tests/new.txt b.txt > seen.txt")
        second = self.outcome(self.cli("reply", "--wait", "conv", "--sync", "use the new test"))
        self.assertEqual(second["state"], "answered")
        self.assertEqual((Path(second["worktree"]) / "seen.txt").read_text(), "new test\nb\ncaller\n")
        self.assertEqual(sorted(second["files"]), ["seen.txt"])  # synced files are the caller's, not its work
        applied = self.cli("apply", "--json", "--keep", "conv")
        self.assertEqual(applied.returncode, 0, applied.stdout + applied.stderr)
        self.assertEqual((repo / "a.txt").read_text(), "a\nagent\n")
        self.assertEqual((repo / "b.txt").read_text(), "b\ncaller\n")
        self.assertTrue((repo / "seen.txt").exists())
        # A sync that would conflict stops before the colleague starts, leaving the worktree as it was.
        self.fake_pi([answer("three"), SETTLED], pre="echo agent2 >> a.txt")
        self.outcome(self.cli("reply", "--over-limit", "reply mechanics", "--wait", "conv", "three"))
        (repo / "a.txt").write_text("a\nagent\ncaller-too\n")
        calls = len((self.work / "pi.log").read_text().splitlines())
        refused = self.cli("reply", "--over-limit", "reply mechanics", "conv", "--sync", "four")
        self.assertEqual(refused.returncode, 2)
        self.assertIn("conflict", refused.stderr)
        self.assertIn("a.txt", refused.stderr)
        self.assertEqual(len((self.work / "pi.log").read_text().splitlines()), calls)

    def test_reply_sync_adopts_unchanged_gitlink_pointer_and_conflicts_when_run_changed(self):
        repo = self.sub_repo()
        init = "git -c protocol.file.allow=always submodule update --init -q vendor"
        self.fake_pi([answer("one"), SETTLED], pre=f"{init}; echo r1 >> a.txt")
        self.outcome(self.cli("run", "--worktree", "--workdir", repo, "--name", "conv", "one"))
        (repo / "b.txt").write_text("b\ncaller\n")
        self.fake_pi([answer("two"), SETTLED], pre="test -f vendor/lib.txt && cat b.txt > seen.txt")
        second = self.outcome(self.cli("reply", "--wait", "conv", "--sync", "two"))
        self.assertEqual(second["state"], "answered")
        self.assertEqual((Path(second["worktree"]) / "seen.txt").read_text(), "b\ncaller\n")
        self.assertEqual(json.loads((Path(second["dir"]) / "sync.json").read_text())["files"], ["b.txt"])
        # Source advances the submodule pointer while the run did not touch `vendor`:
        # `reply --sync` adopts source's pointer and checks it out in the initialized worktree submodule.
        vendor = repo / "vendor"
        (vendor / "lib.txt").write_text("v2\n")
        subprocess.run(["git", "-C", str(vendor), "add", "lib.txt"], check=True)
        subprocess.run(["git", "-C", str(vendor), "-c", "user.name=t", "-c", "user.email=t@t",
                        "commit", "-qm", "v2"], check=True)
        self.fake_pi([answer("three"), SETTLED], pre="cat vendor/lib.txt > seen_vendor.txt")
        third = self.outcome(self.cli("reply", "--over-limit", "reply mechanics", "--wait", "conv", "--sync", "three"))
        self.assertEqual(third["state"], "answered")
        self.assertEqual((Path(third["worktree"]) / "vendor/lib.txt").read_text(), "v2\n")
        self.assertEqual((Path(third["worktree"]) / "seen_vendor.txt").read_text(), "v2\n")
        # Both sides advance `vendor` -> `reply --sync` still rejects with a gitlink conflict.
        wt_vendor = Path(third["worktree"]) / "vendor"
        (wt_vendor / "lib.txt").write_text("v3-run\n")
        subprocess.run(["git", "-C", str(wt_vendor), "add", "lib.txt"], check=True)
        subprocess.run(["git", "-C", str(wt_vendor), "-c", "user.name=t", "-c", "user.email=t@t",
                        "commit", "-qm", "v3-run"], check=True)
        (vendor / "lib.txt").write_text("v3-caller\n")
        subprocess.run(["git", "-C", str(vendor), "add", "lib.txt"], check=True)
        subprocess.run(["git", "-C", str(vendor), "-c", "user.name=t", "-c", "user.email=t@t",
                        "commit", "-qm", "v3-caller"], check=True)
        calls = len((self.work / "pi.log").read_text().splitlines())
        refused = self.cli("reply", "--over-limit", "reply mechanics", "conv", "--sync", "four")
        self.assertEqual(refused.returncode, 2)
        self.assertIn("--sync conflict in: vendor", refused.stderr)
        self.assertEqual(len((self.work / "pi.log").read_text().splitlines()), calls)

    def test_wait_machine_collects_runs_from_every_repository(self):
        del self.env["DELEGATE_RUNS"]  # records live under each repository, as in real use
        self.fake_pi([answer("done"), SETTLED], sleep=1)
        names = []
        for name in ("alpha", "beta"):
            repo = self.work / name
            repo.mkdir()
            subprocess.run(["git", "init", "-q", str(repo)], check=True)
            self.assertEqual(self.cli("start", "--read-only", "--name", name, "task", cwd=repo).returncode, 0)
            names.append(name)
        elsewhere = self.work / "elsewhere"
        elsewhere.mkdir()
        self.assertIn("no active or undelivered runs", self.cli("wait", "--current-repo", cwd=elsewhere).stderr)  # local only
        result = self.cli("wait", "--machine", "--until-all", cwd=elsewhere, timeout=60)
        self.assertEqual(result.returncode, 0, result.stderr)
        got = sorted(json.loads(l)["name"] for l in result.stdout.splitlines() if l.startswith('{"run"'))
        self.assertEqual(got, names)

    def test_wait_by_run_id_from_another_directory_finds_an_active_run(self):
        del self.env["DELEGATE_RUNS"]
        self.fake_pi([answer("done"), SETTLED], sleep=1)
        repo = self.work / "alpha"
        repo.mkdir()
        subprocess.run(["git", "init", "-q", str(repo)], check=True)
        started = self.cli("start", "--read-only", "--name", "alpha", "task", cwd=repo)
        self.assertEqual(started.returncode, 0, started.stderr)
        run_id = json.loads(started.stdout.splitlines()[0])["run"]
        elsewhere = self.work / "elsewhere"
        elsewhere.mkdir()
        result = self.cli("wait", run_id, cwd=elsewhere, timeout=60)  # the id printed in `next`
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(result.stdout.splitlines()[0])["run"], run_id)

    def test_generated_files_are_regenerated_after_apply_not_merged(self):
        repo = self.repo({"src.txt": "1\n2\n3\n", "gen/out.txt": "1\n2\n3\n"})
        (repo / ".delegate.json").write_text(json.dumps({"generated": {"paths": ["gen/"],
                                                                       "command": "cp src.txt gen/out.txt"}}))
        self.fake_pi([answer("done"), SETTLED], pre="sed -i s/3/three/ src.txt; cp src.txt gen/out.txt")
        state = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "task"))
        # Meanwhile the caller changes the same source elsewhere and regenerates: gen/ now differs on both sides.
        (repo / "src.txt").write_text("one\n2\n3\n")
        (repo / "gen/out.txt").write_text("one\n2\n3\n")
        applied = self.cli("apply", "--json", "--keep", "--allow-dirty-overlap", state["run"])
        self.assertEqual(applied.returncode, 0, applied.stdout + applied.stderr)
        self.assertEqual((repo / "src.txt").read_text(), "one\n2\nthree\n")
        self.assertEqual((repo / "gen/out.txt").read_text(), "one\n2\nthree\n")  # regenerated from the merge
        self.assertIn("regenerated", applied.stdout + applied.stderr)

    def test_append_only_conflict_keeps_both_sides(self):
        repo = self.repo({"log.md": "# log\n", "code.txt": "old\n"})
        (repo / ".delegate.json").write_text(json.dumps({"appendOnly": ["log.md"]}))
        self.fake_pi([answer("done"), SETTLED], pre="echo theirs >> log.md; echo theirs > code.txt")
        state = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "task"))
        (repo / "log.md").write_text("# log\nmine\n")
        (repo / "code.txt").write_text("mine\n")
        applied = self.cli("apply", "--json", "--keep", state["run"], "--merge")
        # The log keeps both additions, current first; an ordinary file still gets markers.
        self.assertEqual((repo / "log.md").read_text(), "# log\nmine\ntheirs\n")
        self.assertIn("appendOnly", applied.stderr)
        self.assertIn("<<<<<<<", (repo / "code.txt").read_text())

    def test_generated_inputs_skip_regeneration_for_unrelated_changes(self):
        repo = self.repo({"src.txt": "1\n", "docs/a.md": "a\n", "gen/out.txt": "1\n"})
        (repo / ".delegate.json").write_text(json.dumps({"generated": {
            "paths": ["gen/"], "inputs": ["src.txt"], "command": "cp src.txt gen/out.txt; touch ran"}}))
        self.fake_pi([answer("done"), SETTLED], pre="echo b > docs/a.md")
        state = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "task"))
        applied = self.cli("apply", "--json", "--keep", state["run"])
        self.assertEqual(applied.returncode, 0, applied.stdout + applied.stderr)
        self.assertEqual((repo / "docs/a.md").read_text(), "b\n")
        self.assertFalse((repo / "ran").exists())
        self.assertIn("not regenerated", applied.stdout)
        self.assertFalse((Path(state["dir"]) / ".generate-pending").exists())
        self.fake_pi([answer("done"), SETTLED], pre="echo 2 > src.txt")
        state = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "task"))
        applied = self.cli("apply", "--json", "--keep", state["run"])
        self.assertEqual(applied.returncode, 0, applied.stdout + applied.stderr)
        self.assertTrue((repo / "ran").exists())
        self.assertEqual((repo / "gen/out.txt").read_text(), "2\n")

    def test_apply_removes_directories_left_empty_by_deletions(self):
        repo = self.repo({"old/pkg/a.txt": "a\n", "old/keep.txt": "k\n", "src.txt": "1\n"})
        self.fake_pi([answer("done"), SETTLED], pre="rm -r old/pkg")
        state = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "task"))
        applied = self.cli("apply", "--json", "--keep", state["run"])
        self.assertEqual(applied.returncode, 0, applied.stdout + applied.stderr)
        self.assertFalse((repo / "old/pkg").exists())
        self.assertTrue((repo / "old/keep.txt").exists())

    def test_apply_delete_failure_keeps_worktree_unapplied(self):
        repo = self.repo({"locked/old.txt": "old\n"})
        self.fake_pi([answer("done"), SETTLED], pre="rm locked/old.txt")
        state = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "task"))
        directory = repo / "locked"
        directory.chmod(0o555)
        self.addCleanup(directory.chmod, 0o755)
        if os.access(directory, os.W_OK):
            self.skipTest("chmod cannot deny writes for this user")
        failed = self.cli("apply", "--json", "--keep", state["run"])
        self.assertNotEqual(failed.returncode, 0)
        self.assertIn("locked/old.txt", failed.stderr)
        self.assertIn("Permission denied", failed.stderr)
        run = Path(state["dir"])
        self.assertFalse((run / ".applied").exists())
        self.assertFalse((run / ".sync-base").exists())
        self.assertTrue(Path(state["worktree"]).exists())
        self.cli("clean", "--finished")
        self.assertTrue(run.exists())
        self.assertTrue(Path(state["worktree"]).exists())

    def test_generation_timeout_fails_apply_and_releases_lane(self):
        repo = self.repo({"src.txt": "old\n", "gen/out.txt": "old\n"})
        (repo / ".delegate.json").write_text(json.dumps({"generated": {
            "paths": ["gen/"], "command": "sleep 30; cp src.txt gen/out.txt"}}))
        self.fake_pi([answer("done"), SETTLED], pre="echo new > src.txt; cp src.txt gen/out.txt")
        state = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "task"))
        self.env["DELEGATE_GENERATE_TIMEOUT"] = "0.2s"
        failed = self.cli("apply", "--json", "--keep", state["run"], timeout=15)
        self.assertEqual(failed.returncode, 1, failed.stderr)
        self.assertIn("timed out", failed.stderr)
        run = Path(state["dir"])
        self.assertFalse((run / ".applied").exists())
        self.assertFalse((run / ".sync-base").exists())
        self.assertEqual((repo / "src.txt").read_text(), "new\n")
        ticket_lines = [ln for ln in self.cli("lane").stdout.splitlines() if ln.startswith(("running", "queued"))]
        self.assertEqual(ticket_lines, [], "timed-out generation must release lane immediately")
        lane = self.cli("lane", "true", timeout=10)
        self.assertEqual(lane.returncode, 0, lane.stderr)
        self.assertTrue((run / ".generate-pending").exists())
        pending = self.outcome(self.cli("status", state["run"]))
        self.assertNotIn("applied", pending)
        self.assertIn("apply", pending["next"])
        # Zero file actions must still retry generation and advance the merge marker.
        self.env.pop("DELEGATE_GENERATE_TIMEOUT", None)
        (repo / ".delegate.json").write_text(json.dumps({"generated": {
            "paths": ["gen/"], "command": "cp src.txt gen/out.txt; echo retried > retry.txt"}}))
        retried = self.cli("apply", "--json", "--keep", state["run"])
        self.assertEqual(retried.returncode, 0, retried.stderr)
        self.assertEqual((repo / "retry.txt").read_text(), "retried\n")
        self.assertTrue((run / ".applied").exists())
        self.assertFalse((run / ".generate-pending").exists())

    def test_apply_progress_is_visible_while_queueing_and_generating(self):
        repo = self.repo({"src.txt": "old\n", "gen/out.txt": "old\n"})
        gate = self.work / "generate-release"
        (repo / ".delegate.json").write_text(json.dumps({"generated": {
            "paths": ["gen/"], "command": f"while [ ! -f {gate} ]; do sleep .05; done; cp src.txt gen/out.txt"}}))
        self.fake_pi([answer("done"), SETTLED], pre="echo new > src.txt")
        state = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "task"))
        holder = self.hold_lane(30)
        process = subprocess.Popen([str(DELEGATE), "apply", "--json", "--keep", state["run"]], env=self.env,
                                   stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        self.addCleanup(process.kill)
        self.addCleanup(process.stdout.close)
        self.addCleanup(process.stderr.close)
        lines = []
        thread = threading.Thread(target=lambda: lines.extend(process.stderr), daemon=True)
        thread.start()
        self.until(lambda: any("generator queued" in line for line in lines), "queue progress")
        self.assertIsNone(process.poll())
        self.assertIn("caller check", "".join(lines))
        holder.terminate()
        holder.wait(timeout=10)
        self.until(lambda: any("generating /" in line for line in lines), "generation progress")
        self.assertIsNone(process.poll())
        self.assertIn(str(Path(state["dir"]) / "generate.log"), "".join(lines))
        gate.touch()
        out = process.stdout.read()
        process.wait(timeout=10)
        thread.join(timeout=2)
        self.assertEqual(process.returncode, 0, "".join(lines) + out)

    def test_protect_reasons_normalize_validate_and_inherit(self):
        repo = self.repo({"tests/t.txt": "old\n"})
        self.fake_pi([answer("done"), SETTLED])
        reason = "owned elsewhere = keep logic here"
        first = self.outcome(self.cli("run", "--worktree", "--workdir", repo,
                                     "--protect-reason", "tests//", reason,
                                     "--protect-reason", "tests/", reason, "task"))
        meta = json.loads((Path(first["dir"]) / "meta.json").read_text())
        self.assertEqual(meta["protect"], ["tests/"])
        self.assertEqual(meta["protectReasons"], {"tests/": reason})
        for fresh, prompt in ((False, "more"), (True, "继续")):
            args = ["reply", "--over-limit", "reply mechanics", "--wait", first["run"], prompt] + (["--fresh"] if fresh else [])
            result = self.outcome(self.cli(*args))
            text = (Path(result["dir"]) / "prompt.md").read_text()
            self.assertIn(reason, text)
            self.assertIn("不得为避开保护" if fresh else "Do not move or copy logic", text)
            self.assertEqual(json.loads((Path(result["dir"]) / "meta.json").read_text())["protectReasons"], meta["protectReasons"])
            first = result
        for args in (("tests/", ""), ("../tests", "why")):
            self.assertEqual(self.cli("start", "--workdir", repo, "--protect-reason", *args, "task").returncode, 2)
        self.assertEqual(self.cli("start", "--workdir", repo, "--protect-reason", "tests//", "a",
                                 "--protect-reason", "tests/", "b", "task").returncode, 2)
        self.assertEqual(self.cli("reply", first["run"], "--protect-reason", "tests/", "new", "task").returncode, 2)
        self.fake_pi([answer("done"), SETTLED], pre="echo bad >> tests/t.txt")
        rejected = self.outcome(self.cli("reply", "--over-limit", "reply mechanics", "--wait", first["run"], "--accept", "echo ran > accepted", "fix"))
        self.assertEqual(rejected["state"], "rejected")
        self.assertEqual(rejected["protectViolationReasons"], {"tests/": reason})
        self.assertNotIn("accept", rejected)
        self.assertFalse((Path(rejected["worktree"]) / "accepted").exists())
        # Old meta has only the existing protect array; reply must still inherit it.
        meta_path = Path(rejected["dir"]) / "meta.json"
        legacy = json.loads(meta_path.read_text())
        legacy.pop("protectReasons")
        meta_path.write_text(json.dumps(legacy))
        self.fake_pi([answer("legacy"), SETTLED], pre="echo old > tests/t.txt")
        inherited = self.outcome(self.cli("reply", "--over-limit", "reply mechanics", "--wait", rejected["run"], "--no-accept", "restore"))
        inherited_meta = json.loads((Path(inherited["dir"]) / "meta.json").read_text())
        self.assertEqual(inherited_meta["protect"], ["tests/"])
        self.assertNotIn("protectReasons", inherited_meta)
        self.fake_pi([answer("equal name"), SETTLED])
        equals = self.outcome(self.cli("run", "--worktree", "--workdir", repo,
                                      "--protect", "name=literal", "--protect-reason", "name=literal", reason, "task"))
        equals_meta = json.loads((Path(equals["dir"]) / "meta.json").read_text())
        self.assertEqual(equals_meta["protect"], ["name=literal"])
        self.assertEqual(equals_meta["protectReasons"], {"name=literal": reason})

    def test_zero_change_reply_reports_pending_total_changes(self):
        repo = self.repo({"a.txt": "old\n"})
        self.fake_pi([answer("first"), SETTLED], pre="echo new > a.txt")
        first = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "task"))
        self.fake_pi([answer("checked"), SETTLED])
        second = self.outcome(self.cli("reply", "--wait", first["run"], "--accept", "true", "check"))
        self.assertEqual(second["changes"]["files"], 0)
        self.assertEqual(second["pendingChanges"]["files"], 1)
        self.assertIn("--total", second["next"])
        self.assertIn("apply", second["next"])

    def test_numbered_prefix_conflicts_across_runs_and_dry_run(self):
        repo = self.repo({"migrations/base.sql": "base\n"})
        runs = []
        for suffix in ("a", "b"):
            self.fake_pi([answer("done"), SETTLED], pre=f"echo sql > migrations/0032_{suffix}.sql")
            runs.append(self.outcome(self.cli("run", "--worktree", "--workdir", repo, "task")))
        self.assertNotIn("numberedPrefixConflicts", self.outcome(self.cli("apply", "--json", "--keep", runs[0]["run"])))
        dry = self.cli("apply", "--json", "--keep", runs[1]["run"], "--dry-run")
        expected = [{"directory": "migrations", "prefix": "0032",
                     "paths": ["migrations/0032_a.sql", "migrations/0032_b.sql"]}]
        self.assertEqual(self.outcome(dry)["numberedPrefixConflicts"], expected)
        self.assertIn("numbered prefix warning", dry.stderr)
        self.assertFalse((repo / "migrations/0032_b.sql").exists())
        applied = self.cli("apply", "--json", "--keep", runs[1]["run"])
        self.assertEqual(applied.returncode, 0, applied.stderr)
        self.assertEqual(self.outcome(applied)["numberedPrefixConflicts"], expected)
        self.assertTrue((repo / "migrations/0032_a.sql").exists())
        self.assertTrue((repo / "migrations/0032_b.sql").exists())
        self.assertNotIn("numberedPrefixConflicts", self.outcome(self.cli("apply", "--json", "--keep", runs[1]["run"])))

    def test_reply_carries_the_sessions_progress_companion(self):
        repo = self.repo({"a.txt": "old\n"})
        self.fake_pi([answer("first"), SETTLED])
        state = self.outcome(self.cli("run", "--read-only", "--workdir", repo, "look"))
        session = next(p for p in Path(state["dir"], "session").rglob("*.jsonl"))
        Path(f"{session}.progress.jsonl").write_text("{}\n")
        self.fake_pi([answer("more"), SETTLED])
        reply = self.outcome(self.cli("reply", "--wait", state["run"], "more"))
        fork = Path(reply["dir"], "fork")
        self.assertEqual(sorted(p.name for p in fork.iterdir()),
                         [session.name, f"{session.name}.progress.jsonl"])

    def test_new_write_task_is_told_numbers_held_by_uncommitted_files(self):
        repo = self.repo({"migrations/0031_base.sql": "base\n"})
        self.fake_pi([answer("done"), SETTLED], pre="echo sql > migrations/0032_a.sql")
        self.cli("run", "--worktree", "--workdir", repo, "--name", "first", "task")
        (repo / "migrations/0033_local.sql").write_text("sql\n")
        self.fake_pi([answer("done"), SETTLED])
        second = self.cli("run", "--worktree", "--workdir", repo, "task")
        self.assertIn("migrations 0032 (first)", second.stderr)
        self.assertIn("migrations 0033 (source checkout)", second.stderr)
        self.assertNotIn("0031", second.stderr)
        read_only = self.cli("run", "--read-only", "--workdir", repo, "task")
        self.assertNotIn("已占用编号", read_only.stderr)

    def test_numbered_prefix_final_plan_excludes_deleted_and_generated(self):
        repo = self.repo({"m/001_old.sql": "old\n", "m/base": "base\n", "gen/001_old": "old\n"})
        (repo / ".delegate.json").write_text(json.dumps({"generated": {"paths": ["gen/"], "command": "true"}}))
        self.fake_pi([answer("done"), SETTLED], pre="rm m/001_old.sql; echo new > m/001_new.sql; "
                     "echo a > m/002_a.sql; echo b > m/002_b.sql; echo c > m/003_new.sql; "
                     "mkdir elsewhere; echo d > elsewhere/002_other.sql; echo z > m/2_short.sql; "
                     "echo normal > m/plain; echo generated > gen/001_new")
        state = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "task"))
        (repo / "m/003_untracked.sql").write_text("untracked\n")
        result = self.outcome(self.cli("apply", "--json", "--keep", state["run"]))
        self.assertEqual([item["prefix"] for item in result["numberedPrefixConflicts"]], ["002", "003"])
        self.assertEqual(result["numberedPrefixConflicts"][1]["paths"], ["m/003_new.sql", "m/003_untracked.sql"])
        self.assertFalse((repo / "m/001_old.sql").exists())
        self.assertFalse((repo / "gen/001_new").exists())

    def test_apply_acceptance_reuse_checks_full_tree_without_rerunning(self):
        repo = self.repo({"a.txt": "old\n", "unrelated.txt": "original\n"})
        # The baseline includes uncommitted files and is deliberately different from HEAD.
        (repo / "dirty.txt").write_text("dirty\n")
        counter = self.work / "accept-count"
        self.fake_pi([answer("done"), SETTLED], pre="echo new > a.txt")
        state = self.outcome(self.cli("run", "--worktree", "--workdir", repo,
                                     "--accept", f"echo checked >> {counter}", "task"))
        result = self.outcome(self.cli("apply", "--json", "--keep", state["run"]))
        self.assertIs(result["acceptStillValid"], True)
        self.assertEqual(result["acceptValidityScope"], "repository-snapshot")
        self.assertEqual(result["apply"], {"ok": True, "dryRun": False})
        (Path(state["dir"]) / ".applied").unlink()
        self.assertIs(self.outcome(self.cli("apply", "--json", "--keep", state["run"]))["acceptStillValid"], True)
        (Path(state["dir"]) / ".applied").unlink()
        (repo / "unrelated.txt").write_text("caller edit\n")
        stale = self.outcome(self.cli("apply", "--json", "--keep", "--no-verify", state["run"]))
        self.assertIs(stale["acceptStillValid"], False)
        self.assertEqual(counter.read_text(), "checked\n")
        (Path(state["dir"]) / ".applied").unlink()
        dry = self.outcome(self.cli("apply", "--json", "--keep", state["run"], "--dry-run"))
        self.assertNotIn("acceptStillValid", dry)
        self.assertIn("dry run", dry["acceptValidityReason"])

    def test_apply_acceptance_reuse_rejects_post_accept_and_accept_edits(self):
        repo = self.repo({"a.txt": "old\n"})
        self.fake_pi([answer("done"), SETTLED], pre="echo new > a.txt")
        state = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "--accept", "true", "task"))
        (Path(state["worktree"]) / "a.txt").write_text("manual\n")
        self.assertIs(self.outcome(self.cli("apply", "--json", "--keep", state["run"]))["acceptStillValid"], False)
        self.fake_pi([answer("done"), SETTLED], pre="echo again > a.txt")
        changed = self.outcome(self.cli("run", "--worktree", "--workdir", repo,
                                       "--accept", "echo accept-edit >> a.txt", "task"))
        result = self.outcome(self.cli("apply", "--json", "--keep", changed["run"]))
        self.assertIs(result["acceptStillValid"], False)
        self.assertIn("acceptance changed", result["acceptValidityReason"])

    def test_apply_acceptance_reuse_generated_result_and_conflict_markers(self):
        repo = self.repo({"a.txt": "old\n", "gen/out.txt": "old\n"})
        config = {"generated": {"paths": ["gen/"], "command": "cp a.txt gen/out.txt"}}
        (repo / ".delegate.json").write_text(json.dumps(config))
        self.fake_pi([answer("done"), SETTLED], pre="echo new > a.txt; cp a.txt gen/out.txt")
        state = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "--accept", "true", "task"))
        self.assertIs(self.outcome(self.cli("apply", "--json", "--keep", state["run"]))["acceptStillValid"], True)
        self.fake_pi([answer("done"), SETTLED], pre="echo next > a.txt; echo different > gen/out.txt")
        different = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "--accept", "true", "task"))
        self.assertIs(self.outcome(self.cli("apply", "--json", "--keep", different["run"]))["acceptStillValid"], False)
        self.fake_pi([answer("done"), SETTLED], pre="echo theirs > a.txt")
        conflict = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "--accept", "true", "task"))
        (repo / "a.txt").write_text("mine\n")
        marked = self.cli("apply", "--json", "--keep", conflict["run"], "--merge")
        self.assertEqual(marked.returncode, 3, marked.stderr)
        self.assertIs(self.outcome(marked)["acceptStillValid"], False)
        self.assertTrue((Path(conflict["dir"]) / ".applied").exists())

    def test_apply_acceptance_reuse_omits_incomplete_legacy_and_failed_snapshots(self):
        repo = self.repo({"a.txt": "old\n"})
        self.fake_pi([answer("done"), SETTLED], pre="echo new > a.txt")
        state = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "--accept", "true", "task"))
        run = Path(state["dir"])
        summary = json.loads((run / "summary.json").read_text())
        legacy = dict(summary)
        legacy["accept"] = {"ok": True, "exitCode": 0, "command": "true"}
        (run / "summary.json").write_text(json.dumps(legacy))
        result = self.outcome(self.cli("apply", "--json", "--keep", state["run"]))
        self.assertNotIn("acceptStillValid", result)
        self.assertIn("incomplete acceptance", result["acceptValidityReason"])
        (run / ".applied").unlink()
        (run / "summary.json").write_text(json.dumps(summary))
        (repo / "large-untracked").write_bytes(b"x" * 2097153)
        result = self.outcome(self.cli("apply", "--json", "--keep", state["run"]))
        self.assertNotIn("acceptStillValid", result)
        self.assertIn("large untracked", result["acceptValidityReason"])
        (run / ".applied").unlink()
        (repo / "large-untracked").unlink()
        wrapper = self.bin / "git"
        real_git = shutil.which("git", path=os.environ["PATH"])
        wrapper.write_text(f'#!/bin/sh\ncase "$*" in *"write-tree"*) exit 1;; esac\nexec {shlex.quote(real_git)} "$@"\n')
        wrapper.chmod(0o755)
        result = self.outcome(self.cli("apply", "--json", "--keep", state["run"]))
        self.assertNotIn("acceptStillValid", result)
        self.assertIn("snapshot failed", result["acceptValidityReason"])

    def test_apply_verify_runs_repository_acceptance_on_merged_tree(self):
        repo = self.repo({"a.txt": "old\n", "b.txt": "old\n"})
        counter = self.work / "verify-count"
        (repo / ".delegate.json").write_text(json.dumps(
            {"accept": f"echo checked >> {counter}; ! grep -q broken b.txt", "applyVerify": True}))
        self.fake_pi([answer("done"), SETTLED], pre="echo new > a.txt")
        still = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "task"))
        result = self.outcome(self.cli("apply", "--json", "--keep", still["run"]))
        self.assertIs(result["acceptStillValid"], True)
        self.assertEqual(result["verify"], {"skipped": "acceptStillValid"})
        self.assertEqual(counter.read_text(), "checked\n")
        self.fake_pi([answer("done"), SETTLED], pre="echo next > a.txt")
        drifted = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "task"))
        (repo / "b.txt").write_text("broken\n")
        failed = self.cli("apply", "--json", "--keep", "--allow-dirty-overlap", drifted["run"])
        self.assertEqual(failed.returncode, 1, failed.stderr)
        outcome = self.outcome(failed)
        self.assertTrue(outcome["apply"]["ok"])
        self.assertIs(outcome["verify"]["ok"], False)
        self.assertEqual((repo / "a.txt").read_text(), "next\n")
        self.assertIn("verify failed", failed.stderr)
        (repo / "b.txt").write_text("fixed\n")
        skipped = self.outcome(self.cli("apply", "--json", "--keep", drifted["run"], "--no-verify"))
        self.assertNotIn("verify", skipped)
        forced = self.cli("apply", "--json", "--keep", drifted["run"], "--verify")
        self.assertEqual(forced.returncode, 0, forced.stderr)
        self.assertIs(self.outcome(forced)["verify"]["ok"], True)
        self.assertNotIn("verify", self.outcome(self.cli("apply", "--json", "--keep", drifted["run"], "--dry-run", "--verify")))

    def test_apply_verify_reruns_task_acceptance_by_default_and_validates_config(self):
        repo = self.repo({"a.txt": "old\n"})
        self.fake_pi([answer("done"), SETTLED], pre="echo new > a.txt")
        state = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "--accept", "echo task-check", "task"))
        (repo / "other.txt").write_text("caller\n")  # the source moved, so acceptance does not carry over
        result = self.outcome(self.cli("apply", "--json", "--keep", state["run"]))
        self.assertEqual(result["verify"]["commands"], ["echo task-check"])
        self.assertIs(result["verify"]["ok"], True)
        (Path(state["dir"]) / ".applied").unlink()
        (repo / ".delegate.json").write_text(json.dumps({"applyVerify": False}))
        self.assertNotIn("verify", self.outcome(self.cli("apply", "--json", "--keep", state["run"])))
        (Path(state["dir"]) / ".applied").unlink()
        (repo / ".delegate.json").write_text(json.dumps({"applyVerify": "echo own-command"}))
        result = self.outcome(self.cli("apply", "--json", "--keep", state["run"]))
        self.assertEqual(result["verify"]["commands"], ["echo own-command"])
        self.assertIs(result["verify"]["ok"], True)
        (Path(state["dir"]) / ".applied").unlink()
        (repo / ".delegate.json").write_text(json.dumps({"applyVerify": 3}))
        self.assertIn("applyVerify must be", self.cli("apply", "--json", "--keep", state["run"]).stderr)
        self.assertEqual(self.cli("apply", "--json", "--keep", state["run"], "--verify", "--no-verify").returncode, 2)

    def test_apply_several_runs_merges_in_order_and_verifies_once(self):
        repo = self.repo({"a.txt": "a\n", "b.txt": "b\n"})
        counter = self.work / "verify-count"
        accept = f"echo x >> {counter}"
        self.fake_pi([answer("done"), SETTLED], pre="echo A > a.txt")
        first = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "--accept", accept, "--name", "one", "x"))
        self.fake_pi([answer("done"), SETTLED], pre="echo B > b.txt")
        second = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "--accept", accept, "--name", "two", "y"))
        counter.unlink()
        result = self.cli("apply", "one", "two", human=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(((repo / "a.txt").read_text(), (repo / "b.txt").read_text()), ("A\n", "B\n"))
        self.assertEqual(counter.read_text(), "x\n")  # the shared acceptance ran once, on the merged tree
        lines = result.stdout.splitlines()
        self.assertEqual(lines[0], f"APPLY OK {first['run']} {second['run']}")
        self.assertIn("合并后验收通过", "\n".join(lines))
        self.assertIn(f"delegate files {second['run']}", lines[-2])
        self.assertEqual(lines[-1], f"APPLY OK {first['run']} {second['run']}")
        self.assertFalse(Path(first["worktree"]).exists())
        self.assertFalse(Path(second["worktree"]).exists())

    def test_a_colleague_question_waits_for_the_caller_and_its_answer_is_not_rework(self):
        repo = self.repo({"a.txt": "a\n"})
        (repo / ".delegate.json").write_text(json.dumps({"accept": "false", "maxRework": 0}))
        self.fake_pi([answer("**需要主控决定**\n用 A 还是 B？倾向 A。"), SETTLED], pre="echo one >> a.txt")
        asked = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "--name", "job", "task"))
        self.assertEqual((asked["state"], asked["question"]), ("answered", True))
        self.assertNotIn("accept", json.loads((Path(asked["dir"]) / "summary.json").read_text()))
        self.assertIn("(not rework)", asked["next"])
        self.assertIn("--append-system-prompt", (self.work / "pi.log").read_text())
        self.assertIn("需要主控决定", (Path(asked["dir"]) / "colleague.md").read_text())
        self.assertIn("提问", self.cli("status", "job", human=True).stdout)
        self.fake_pi([answer("done with A"), SETTLED], pre="echo two >> a.txt")
        reply = self.outcome(self.cli("reply", "--wait", "job", "A"))
        self.assertEqual(json.loads((Path(reply["dir"]) / "meta.json").read_text())["rework"]["kind"], "answer")
        self.assertNotIn("question", reply)
        self.assertIn("rework limit reached (0/0)", self.cli("reply", "job", "redo").stderr)

    def test_write_conversations_get_one_rework_before_the_caller_takes_over(self):
        repo = self.repo({"a.txt": "a\n"})
        self.fake_pi([answer("first"), SETTLED], pre="echo one >> a.txt")
        first = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "--name", "job", "task"))
        self.fake_pi([answer("asked"), SETTLED])
        question = self.outcome(self.cli("reply", "--wait", "job", "why?"))  # no changes: not rework
        self.assertEqual(json.loads((Path(question["dir"]) / "meta.json").read_text())["rework"]["kind"], "rework")
        self.fake_pi([answer("built"), SETTLED], pre="echo two >> a.txt")
        built = self.outcome(self.cli("reply", "--wait", "job", "now build it"))  # after no changes: not rework
        self.assertEqual(json.loads((Path(built["dir"]) / "meta.json").read_text())["rework"]["kind"], "answer")
        self.fake_pi([answer("fixed"), SETTLED], pre="echo two >> a.txt")
        self.outcome(self.cli("reply", "--wait", "job", "fix it"))
        self.fake_pi([answer("tweak"), SETTLED], pre="echo three >> a.txt")
        minor = self.outcome(self.cli("reply", "--wait", "--minor", "job", "rename x"))
        minor_meta = json.loads((Path(minor["dir"]) / "meta.json").read_text())
        self.assertIsNone(minor_meta["timeout"])
        self.assertEqual(minor_meta["timeoutSeconds"], 0)
        clock = self.work / "agent-clock"
        clock.write_text("0\n")
        self.env["DELEGATE_TEST_AGENT_CLOCK"] = str(clock)
        try:
            self.fake_pi([answer("tweak-timed"), SETTLED], pre="echo three_timed >> a.txt")
            minor_timed = self.outcome(self.cli("reply", "--wait", "--minor", "--timeout", "5s", "job", "rename y"))
            minor_timed_meta = json.loads((Path(minor_timed["dir"]) / "meta.json").read_text())
            self.assertEqual(minor_timed_meta["timeout"], "5s")
            self.assertEqual(minor_timed_meta["timeoutSeconds"], 5.0)
            refused = self.cli("reply", "job", "rework again")
            self.assertEqual(refused.returncode, 2)
            self.assertIn("rework limit reached (1/1) for job", refused.stderr)
            self.assertIn("apply job", refused.stderr)
            self.assertIn("--minor is for short fixes", self.cli("reply", "--minor", "job", "x" * 601).stderr)
            self.fake_pi([answer("big"), SETTLED], pre="seq 1 80 >> a.txt")
            self.outcome(self.cli("reply", "--wait", "--minor", "job", "small?"))
            self.fake_pi([answer("ok"), SETTLED], pre="echo four >> a.txt")
            forced = self.outcome(self.cli("reply", "--wait", "--over-limit", "needs its context", "job", "again"))
            rework = json.loads((Path(forced["dir"]) / "meta.json").read_text())["rework"]
            self.assertEqual(rework, {"kind": "rework", "used": 3, "limit": 1, "overLimit": "needs its context"})
            (repo / ".delegate.json").write_text(json.dumps({"maxRework": None}))
            self.fake_pi([answer("free"), SETTLED])
            unlimited = self.cli("reply", "--wait", "job", "unlimited")
            self.assertEqual(unlimited.returncode, 0, unlimited.stdout + unlimited.stderr)
        finally:
            self.env.pop("DELEGATE_TEST_AGENT_CLOCK", None)
        (repo / ".delegate.json").write_text(json.dumps({"maxRework": "one"}))
        self.assertIn("maxRework must be", self.cli("reply", "job", "bad").stderr)
        # Invalid configuration refuses every start; restore it before the read-only run.
        (repo / ".delegate.json").write_text(json.dumps({"maxRework": 1}))
        self.fake_pi([answer("look"), SETTLED])
        reader = self.outcome(self.cli("run", "--read-only", "--workdir", repo, "--name", "look", "read"))
        for _ in range(3):
            self.fake_pi([answer("more"), SETTLED])
            more = self.cli("reply", "--wait", "look", "more")
            self.assertEqual(more.returncode, 0, more.stdout + more.stderr)
        self.assertIn("apply to write conversations", self.cli("reply", "--minor", reader["run"], "x").stderr)

    def test_start_reports_running_write_tasks_and_named_overlap(self):
        repo = self.repo({"src/hot_file.rs": "old\n", "other.txt": "old\n"})
        first, _ = self.start_gated(
            "--worktree", "--workdir", repo, "--name", "hotwork", "task",
            attempts=([answer("done"), SETTLED],),
            pre="echo new > src/hot_file.rs",
        )
        edited = Path(first["worktree"]) / "src/hot_file.rs"
        self.wait_text(edited, lambda txt: txt == "new\n", "hot_file.rs edited")
        started_states = [first]
        try:
            named = self.cli("start", "--worktree", "--workdir", repo, "--name", "second", "fix src/hot_file.rs")
            started_states.append(self.outcome(named))
            self.assertIn("overlap: write task hotwork is running on this source (1 files changed so far: src/hot_file.rs)",
                          named.stderr)
            self.assertIn("waiting for hotwork", named.stderr)
            unrelated = self.cli("start", "--worktree", "--workdir", repo, "--name", "third", "edit other.txt")
            started_states.append(self.outcome(unrelated))
            self.assertIn("note: write task hotwork", unrelated.stderr)
            self.assertNotIn("overlap:", unrelated.stderr)
            reader = self.cli("start", "--read-only", "--workdir", repo, "look at hot_file.rs")
            started_states.append(self.outcome(reader))
            self.assertNotIn("hotwork", reader.stderr)
        finally:
            for st in started_states:
                run_dir = Path(st["dir"])
                if run_dir.exists():
                    (run_dir / ".fake-gate").touch()
            self.cli("stop", *(st["run"] for st in started_states))

    def test_in_place_write_moves_to_worktree_while_another_write_runs(self):
        repo = self.repo({"a.txt": "old\n", "b.txt": "old\n"})
        self.fake_pi([answer("done"), SETTLED], pre="echo new > a.txt", sleep=20)
        first = self.outcome(self.cli("start", "--worktree", "--workdir", repo, "--name", "busy", "task"))
        try:
            moved = self.cli("start", "--workdir", repo, "--name", "later", "edit b.txt")
            self.assertIn("write task busy running on this source; this run uses a worktree", moved.stderr)
            self.assertTrue(self.outcome(moved)["worktree"])
            self.assertNotEqual(self.outcome(moved)["worktree"], str(repo))
        finally:
            self.cli("stop", "busy", "later")
        alone = self.cli("start", "--workdir", repo, "--name", "alone", "edit b.txt")
        try:
            self.assertNotIn("uses a worktree", alone.stderr)
            self.assertFalse(self.outcome(alone).get("worktree"))
        finally:
            self.cli("stop", "alone")

    def test_apply_warns_while_an_in_place_write_edits_the_source(self):
        repo = self.repo({"a.txt": "old\n", "b.txt": "old\n"})
        self.fake_pi([answer("done"), SETTLED], pre="echo new > a.txt")
        done = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "task"))
        self.fake_pi([answer("done"), SETTLED], pre="echo new > b.txt", sleep=20)
        self.cli("start", "--workdir", repo, "--name", "inplace", "edit b.txt")
        try:
            applied = self.cli("apply", "--json", "--keep", done["run"])
            self.assertIn("in-place write task inplace is editing this tree", applied.stderr)
            self.assertTrue(self.outcome(applied)["apply"]["ok"])
        finally:
            self.cli("stop", "inplace")
        quiet = self.cli("apply", "--json", "--keep", "--dry-run", done["run"])
        self.assertNotIn("is editing this tree", quiet.stderr)

    def test_apply_acceptance_reuse_failed_and_absent_acceptance(self):
        repo = self.repo({"a.txt": "old\n"})
        self.fake_pi([answer("done"), SETTLED], pre="echo new > a.txt")
        no_accept = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "task"))
        self.assertNotIn("acceptStillValid", self.outcome(self.cli("apply", "--json", "--keep", no_accept["run"])))
        self.fake_pi([answer("done"), SETTLED], pre="echo rejected > a.txt")
        failed = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "--accept", "false", "task"))
        result = self.outcome(self.cli("apply", "--json", "--keep", "--allow-dirty-overlap", failed["run"]))
        self.assertIs(result["acceptStillValid"], False)
        self.assertTrue(result["apply"]["ok"])
        self.assertEqual(self.outcome(self.cli("status", failed["run"]))["state"], "rejected")

    def test_apply_acceptance_reuse_omits_failed_historical_snapshot(self):
        repo = self.repo({"a.txt": "old\n"})
        marker = self.work / "break-snapshot"
        real_git = shutil.which("git", path=os.environ["PATH"])
        wrapper = self.bin / "git"
        wrapper.write_text(f'#!/bin/sh\ncase "$*" in *"write-tree"*) [ -f {shlex.quote(str(marker))} ] && exit 1;; esac\nexec {shlex.quote(real_git)} "$@"\n')
        wrapper.chmod(0o755)
        self.fake_pi([answer("done"), SETTLED], pre="echo new > a.txt")
        state = self.outcome(self.cli("run", "--worktree", "--workdir", repo,
                                     "--accept", f"touch {shlex.quote(str(marker))}", "task"))
        self.assertTrue(state["accept"]["ok"])
        self.assertIn("snapshot failed", state["accept"]["snapshotReason"])
        marker.unlink()
        result = self.outcome(self.cli("apply", "--json", "--keep", state["run"]))
        self.assertNotIn("acceptStillValid", result)
        self.assertIn("snapshot failed", result["acceptValidityReason"])

    def test_apply_acceptance_reuse_omits_dirty_submodule_and_index_flags(self):
        repo = self.repo({"a.txt": "old\n"})
        sub = self.work / "lib"
        git = ["-c", "user.name=t", "-c", "user.email=t@t", "-c", "protocol.file.allow=always"]
        subprocess.run(["git", "init", "-q", str(sub)], check=True)
        (sub / "lib.txt").write_text("lib\n")
        subprocess.run(["git", "-C", str(sub), *git, "add", "-A"], check=True)
        subprocess.run(["git", "-C", str(sub), *git, "commit", "-qm", "lib"], check=True)
        subprocess.run(["git", "-C", str(repo), *git, "submodule", "add", "-q", str(sub), "vendor"],
                       check=True, capture_output=True)
        subprocess.run(["git", "-C", str(repo), *git, "commit", "-qm", "sub"], check=True)
        self.fake_pi([answer("done"), SETTLED], pre="git -c protocol.file.allow=always submodule update --init -q; echo new > a.txt")
        state = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "--accept", "true", "task"))
        self.assertIs(self.outcome(self.cli("apply", "--json", "--keep", state["run"]))["acceptStillValid"], True)
        (Path(state["dir"]) / ".applied").unlink()
        (repo / "vendor/lib.txt").write_text("dirty\n")
        result = self.outcome(self.cli("apply", "--json", "--keep", state["run"]))
        self.assertNotIn("acceptStillValid", result)
        self.assertIn("submodules", result["acceptValidityReason"])
        (Path(state["dir"]) / ".applied").unlink()
        (repo / "vendor/lib.txt").write_text("lib\n")
        subprocess.run(["git", "-C", str(repo), "update-index", "--assume-unchanged", "a.txt"], check=True)
        result = self.outcome(self.cli("apply", "--json", "--keep", state["run"]))
        self.assertNotIn("acceptStillValid", result)
        self.assertIn("index", result["acceptValidityReason"])
        (Path(state["dir"]) / ".applied").unlink()
        subprocess.run(["git", "-C", str(repo), "update-index", "--no-assume-unchanged", "a.txt"], check=True)
        subprocess.run(["git", "-C", str(repo / "vendor"), "update-index", "--assume-unchanged", "lib.txt"], check=True)
        (repo / "vendor/lib.txt").write_text("hidden dirty\n")
        result = self.outcome(self.cli("apply", "--json", "--keep", state["run"]))
        self.assertNotIn("acceptStillValid", result)
        self.assertIn("submodules", result["acceptValidityReason"])

    def test_uninitialized_reference_is_excluded_without_masking_later_dirty_contents(self):
        repo = self.sub_repo()
        subprocess.run(["git", "-C", str(repo), "submodule", "deinit", "-f", "vendor"],
                       check=True, capture_output=True)
        self.fake_pi([answer("done"), SETTLED], pre="echo new > a.txt")
        state = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "--accept", "true", "task"))
        self.assertIs(state["accept"]["snapshotComplete"], True)
        self.assertNotIn("snapshotReason", state["accept"])
        self.assertEqual(state["accept"]["excluded"], ["vendor"])
        applied = self.outcome(self.cli("apply", "--json", "--keep", state["run"]))
        self.assertIs(applied["acceptStillValid"], True)
        self.assertEqual(applied["excluded"], ["vendor"])
        (Path(state["dir"]) / ".applied").unlink()
        subprocess.run(["git", "-C", str(repo), "-c", "protocol.file.allow=always",
                        "submodule", "update", "--init", "-q", "vendor"], check=True)
        self.assertIs(self.outcome(self.cli("apply", "--json", "--keep", state["run"]))["acceptStillValid"], True)
        (Path(state["dir"]) / ".applied").unlink()
        (repo / "vendor/lib.txt").write_text("dirty\n")
        dirty = self.outcome(self.cli("apply", "--json", "--keep", state["run"]))
        self.assertNotIn("acceptStillValid", dirty)
        self.assertIn("submodules", dirty["acceptValidityReason"])
        (Path(state["dir"]) / ".applied").unlink()
        (repo / "vendor/lib.txt").write_text("v1\n")
        subprocess.run(["git", "-C", str(repo / "vendor"), "-c", "user.name=t", "-c", "user.email=t@t",
                        "commit", "--allow-empty", "-qm", "moved pointer"], check=True)
        moved = self.outcome(self.cli("apply", "--json", "--keep", state["run"]))
        self.assertIs(moved["acceptStillValid"], False)
        self.assertIn("differs", moved["acceptValidityReason"])

    def test_uninitialized_reference_with_contents_or_changed_pointer_is_incomplete(self):
        repo = self.sub_repo()
        subprocess.run(["git", "-C", str(repo), "submodule", "deinit", "-f", "vendor"],
                       check=True, capture_output=True)
        self.fake_pi([answer("done"), SETTLED])
        (repo / "vendor/manual.txt").write_text("untracked contents\n")
        nonempty = self.outcome(self.cli("run", "--workdir", repo, "--accept", "true", "task"))
        self.assertFalse(nonempty["accept"].get("snapshotComplete", False))
        self.assertIn("snapshotReason", nonempty["accept"])
        (repo / "vendor/manual.txt").unlink()
        subprocess.run(["git", "-C", str(repo), "update-index", "--cacheinfo",
                        "160000," + "1" * 40 + ",vendor"], check=True)
        moved = self.outcome(self.cli("run", "--workdir", repo, "--accept", "true", "task"))
        self.assertIs(moved["accept"]["snapshotComplete"], False)
        self.assertIn("submodules", moved["accept"]["snapshotReason"])

    def test_worktree_in_a_repository_without_commits(self):
        repo = self.work / "fresh"
        subprocess.run(["git", "init", "-q", str(repo)], check=True)
        (repo / "draft.txt").write_text("draft\n")
        self.fake_pi([answer("done"), SETTLED], pre="grep -q draft draft.txt && echo more >> draft.txt")
        state = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "task"))
        self.assertEqual((state["state"], state["files"]), ("answered", ["draft.txt"]))
        self.assertEqual(self.cli("apply", "--json", "--keep", state["run"]).returncode, 0)
        self.assertEqual((repo / "draft.txt").read_text(), "draft\nmore\n")

    def test_reply_tells_the_agent_when_the_acceptance_command_changes(self):
        self.fake_pi([answer("ok"), SETTLED])
        first = self.outcome(self.cli("run", "--accept", "true", "--prompt", "fix it"))
        second = self.outcome(self.cli("reply", "--wait", first["run"], "--accept", "", "--prompt", "now tidy up"))
        self.assertNotIn("accept", second)
        self.assertIn("no longer applies", (Path(second["dir"]) / "prompt.md").read_text())
        third = self.outcome(self.cli("reply", "--wait", second["run"], "--prompt", "and more"))
        self.assertEqual((Path(third["dir"]) / "prompt.md").read_text(), "and more\n\n只在当前工作目录内改文件；提示里出现的其他绝对路径只读\n")

    def test_reply_keeps_the_session_when_its_parent_is_pruned(self):
        self.fake_pi([answer("ok"), SETTLED])
        first = self.outcome(self.cli("run", "--read-only", "task"))
        os.utime(Path(first["dir"]) / "exit_code", (1, 1))
        second = self.outcome(self.cli("reply", "--wait", first["run"], "more"))
        self.assertFalse(Path(first["dir"]).exists())  # pruned by the reply's own start
        self.assertTrue(any((Path(second["dir"]) / "session").glob("t_*.jsonl")))
        self.assertEqual(self.outcome(self.cli("reply", "--wait", second["run"], "again"))["state"], "answered")

    def test_malformed_reply_is_retried_from_the_parent_and_skipped(self):
        self.fake_pi([answer("ok"), SETTLED])
        first = self.outcome(self.cli("run", "--read-only", "task"))
        self.fake_pi([answer(LEAKED), SETTLED])
        broken = self.outcome(self.cli("reply", "--wait", first["run"], "more"))
        self.assertEqual((broken["state"], broken["attempts"]), ("malformed", 2))
        calls = [line.split() for line in (self.work / "pi.log").read_text().splitlines()]
        forks = {call[call.index("--fork") + 1] for call in calls[1:]}
        self.assertEqual(len(forks), 1)  # the rerun started again from the parent's conversation
        self.fake_pi([answer("better"), SETTLED])
        retry = self.outcome(self.cli("reply", "--wait", first["run"], "more, again"))
        self.assertEqual((retry["state"], retry["parent"]), ("answered", first["run"]))
        repo = self.repo({"a.txt": "a\n"})
        self.fake_pi([answer("ok"), SETTLED], pre="echo b >> a.txt")
        root = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "task"))
        self.fake_pi([answer(LEAKED), SETTLED])
        dead_end = self.outcome(self.cli("reply", "--wait", root["run"], "more"))
        self.assertEqual(self.cli("apply", "--json", "--keep", root["run"]).returncode, 0)
        self.assertTrue((Path(dead_end["dir"]) / ".applied").exists())
        self.assertNotIn("never applied", self.cli("clean", dead_end["run"]).stdout)

    def test_fresh_reply_and_apply_take_the_worktree_as_it_is(self):
        repo = self.repo({"a.txt": "a\n"})
        self.fake_pi([answer("first"), SETTLED], pre="echo one >> a.txt")
        first = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "--accept", "true", "task"))
        self.fake_pi([answer("second"), SETTLED], pre="echo two >> a.txt")
        second = self.outcome(self.cli("reply", "--wait", "--fresh", first["run"], "--prompt", "standalone task"))
        call = (self.work / "pi.log").read_text().splitlines()[-1].split()
        self.assertIn("--session-id", call)
        self.assertNotIn("--fork", call)
        self.assertIn("Definition of done", (Path(second["dir"]) / "prompt.md").read_text())
        self.assertEqual((second["parent"], second["worktree"]), (first["run"], first["worktree"]))
        with open(Path(first["worktree"]) / "a.txt", "a") as touch_up:  # the caller finishes it by hand
            touch_up.write("three\n")
        self.assertEqual(self.cli("apply", "--json", "--keep", first["run"]).returncode, 0)
        self.assertEqual((repo / "a.txt").read_text(), "a\none\ntwo\nthree\n")


    def test_v518_exact_deny_filtered_arguments_and_original_accept_path(self):
        repo = self.repo({"a.txt": "old\n"})
        rules = [{"argv": ["cargo", "xtask", "infra-test"], "exact": True, "hint": "use a filter"},
                 {"argv": ["cargo", "check"], "hint": "related checks only"}]
        (repo / ".delegate.json").write_text(json.dumps({"agentDeny": rules}))
        tool = self.bin / "cargo"
        tool.write_text('#!/bin/sh\nprintf "%s\\n" "$@"\n')
        tool.chmod(0o755)
        delegate = shlex.quote(str(DELEGATE))
        self.fake_pi([answer("done"), SETTLED], pre=f'''
cargo xtask infra-test; echo $? > "$DELEGATE_RUN_DIR/exact-code"
cargo xtask infra-test --filter database > "$DELEGATE_RUN_DIR/filtered"
echo $? > "$DELEGATE_RUN_DIR/filtered-code"
{delegate} lane cargo xtask infra-test --filter database
echo $? > "$DELEGATE_RUN_DIR/lane-code"
cargo check --package small; echo $? > "$DELEGATE_RUN_DIR/prefix-code"
''')
        state = self.outcome(self.cli("run", "--workdir", repo,
                                      "--accept", "cargo xtask infra-test", "task"))
        self.assertEqual((state["state"], state["denied"]), ("delivered", 2))
        run = Path(state["dir"])
        for name, code in (("exact", 77), ("filtered", 0), ("lane", 0), ("prefix", 77)):
            self.assertEqual((run / f"{name}-code").read_text().strip(), str(code))
        self.assertIn("database", (run / "filtered").read_text())
        self.assertIn("infra-test", (run / "accept.log").read_text())

    def test_v518_deny_merge_and_allow_distinguish_exact_from_prefix(self):
        repo = self.repo({"a.txt": "old\n"})
        self.env["XDG_CONFIG_HOME"] = str(self.work / "config")
        user_file = self.work / "config/delegate/config.json"
        user_file.parent.mkdir(parents=True, exist_ok=True)
        prefix = {"argv": ["cargo", "check"], "hint": "prefix"}
        exact = {"argv": ["cargo", "check"], "exact": True, "hint": "exact"}
        user_file.write_text(json.dumps({"models": REGISTERED_MODELS, "agentDeny": [prefix, exact]}))
        tool = self.bin / "cargo"
        tool.write_text("#!/bin/sh\nexit 0\n")
        tool.chmod(0o755)
        self.fake_pi([answer("done"), SETTLED], pre='cargo check; cargo check --package small')
        config = repo / ".delegate.json"
        for revoke, remaining, denied in ((False, exact, 1), (True, prefix, 2)):
            config.write_text(json.dumps({"models": REGISTERED_MODELS, "agentDeny": [{"argv": ["cargo", "check"],
                                                         "exact": revoke, "allow": True}]}))
            state = self.outcome(self.cli("run", "--workdir", repo, "task"))
            meta = json.loads((Path(state["dir"]) / "meta.json").read_text())
            self.assertEqual(meta["agentDeny"], [remaining])
            self.assertEqual(state["denied"], denied)
        config.write_text(json.dumps({"models": REGISTERED_MODELS, "agentDeny": [{**exact, "exact": "yes"}]}))
        rejected = self.cli("start", "--workdir", repo, "task")
        self.assertEqual(rejected.returncode, 2)
        self.assertIn("agentDeny.exact must be a boolean", rejected.stderr)

    def test_v518_repository_capacity_normalizes_worktrees_and_legacy_meta(self):
        repo = self.repo({"a.txt": "old\n"})
        linked = self.work / "linked"
        subprocess.run(["git", "-C", str(repo), "worktree", "add", "-q", "--detach", str(linked)], check=True)
        other = self.work / "other"
        other.mkdir()
        self.fake_pi([answer("done"), SETTLED], sleep=30)
        self.env.update(DELEGATE_REPO_MAX_ACTIVE="1", DELEGATE_MAX_ACTIVE="3")
        first = self.outcome(self.cli("start", "--read-only", "--in-place",
                                      "--workdir", repo, "first"))
        self.addCleanup(self.cli, "stop", first["dir"])
        meta_file = Path(first["dir"]) / "meta.json"
        meta = json.loads(meta_file.read_text())
        self.assertEqual(meta["repoKey"], str((repo / ".git").resolve()))
        del meta["repoKey"]  # Old task records and single-line slots still count.
        meta_file.write_text(json.dumps(meta))
        self.env["DELEGATE_RUNS"] = str(self.work / "runs2")
        second = self.outcome(self.cli("start", "--read-only", "--workdir", other, "second"))
        self.addCleanup(self.cli, "stop", second["dir"])
        blocked = self.cli("start", "--read-only", "--in-place", "--workdir", linked, "third")
        self.assertEqual(blocked.returncode, 0, blocked.stderr)
        queued = self.outcome(blocked)
        self.addCleanup(self.cli, "stop", queued["dir"])
        self.assertEqual(queued["state"], "waiting")
        self.assertIn("DELEGATE_REPO_MAX_ACTIVE=1", queued["queue"]["reason"])
        self.env["DELEGATE_REPO_MAX_ACTIVE"] = "0"
        third = self.outcome(self.cli("start", "--read-only", "--in-place", "--workdir", linked, "third"))
        self.addCleanup(self.cli, "stop", third["dir"])
        blocked = self.cli("start", "--read-only", "task")
        self.assertEqual(blocked.returncode, 0, blocked.stderr)
        queued = self.outcome(blocked)
        self.addCleanup(self.cli, "stop", queued["dir"])
        self.assertEqual(queued["state"], "waiting")
        self.assertIn("DELEGATE_MAX_ACTIVE=3", queued["queue"]["reason"])

    def test_v518_repository_limits_and_non_git_normalization(self):
        self.fake_pi([answer("done"), SETTLED], sleep=30)
        alias = self.work / "alias"
        alias.symlink_to(self.work, target_is_directory=True)
        self.env.update(DELEGATE_REPO_MAX_ACTIVE="1", DELEGATE_MAX_ACTIVE="3")
        first = self.outcome(self.cli("start", "--read-only", "first"))
        self.addCleanup(self.cli, "stop", first["dir"])
        blocked = self.cli("start", "--read-only", "--workdir", alias, "second")
        self.assertEqual(blocked.returncode, 0, blocked.stderr)
        queued = self.outcome(blocked)
        self.addCleanup(self.cli, "stop", queued["dir"])
        self.assertEqual(queued["state"], "waiting")
        self.assertIn("DELEGATE_REPO_MAX_ACTIVE=1", queued["queue"]["reason"])
        self.env["DELEGATE_REPO_MAX_ACTIVE"] = "0"
        second = self.outcome(self.cli("start", "--read-only", "--workdir", alias, "second"))
        self.addCleanup(self.cli, "stop", second["dir"])
        self.env["DELEGATE_REPO_MAX_ACTIVE"] = "bad"
        blocked = self.cli("start", "--read-only", "task")
        self.assertEqual(blocked.returncode, 2)
        self.assertIn("DELEGATE_REPO_MAX_ACTIVE", blocked.stderr)

    def test_v518_capacity_defaults_config_precedence_and_protocol(self):
        lane_info = json.loads(self.cli("lane", "--json").stdout)
        derived_mh = lane_info["maxHeavy"]
        self.assertGreaterEqual(derived_mh, 1)
        defaults = {"maxActive": 32, "maxHeavy": derived_mh, "repoMaxActive": 0}
        self.fake_pi([answer("done"), SETTLED])
        state = self.outcome(self.cli("run", "--read-only", "task"))
        self.assertEqual(json.loads((Path(state["dir"]) / "meta.json").read_text())["configCapacity"], defaults)
        self.assertEqual(json.loads(self.cli("protocol").stdout)["capacityDefaults"], defaults)
        repo = self.repo({"a.txt": "old\n"})
        self.env["XDG_CONFIG_HOME"] = str(self.work / "config")
        path = self.work / "config/delegate/config.json"
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps({"models": REGISTERED_MODELS, "repoMaxActive": 3, "maxActive": 7}))
        (repo / ".delegate.json").write_text('{"repoMaxActive":5}')
        self.env["DELEGATE_MAX_ACTIVE"] = "0"
        state = self.outcome(self.cli("run", "--read-only", "--workdir", repo, "task"))
        capacity = json.loads((Path(state["dir"]) / "meta.json").read_text())["configCapacity"]
        self.assertEqual((capacity["repoMaxActive"], capacity["maxActive"]), (5, 0))
        (repo / ".delegate.json").write_text('{"repoMaxActive":-1}')
        self.assertIn("repoMaxActive must be", self.cli("start", "--workdir", repo, "task").stderr)

    def test_v518_default_heavy_lane_runs_two_commands(self):
        default_mh = json.loads(self.cli("lane", "--json").stdout)["maxHeavy"]
        self.assertGreaterEqual(default_mh, 1)
        gate = self.work / "release-lane"
        command = f'while [ ! -f {shlex.quote(str(gate))} ]; do sleep .02; done'
        runners = []
        total = default_mh + 1
        for index in range(total):
            process = subprocess.Popen([str(DELEGATE), "lane", "--label", f"default-{index}", command],
                                       cwd=self.work, env=self.env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
            self.addCleanup(process.kill)
            runners.append(process)
        ticket_lines = lambda out: [ln for ln in out.splitlines() if ln.startswith(("running", "queued"))]
        self.until(lambda: len(ticket_lines(self.cli("lane").stdout)) == total, "default lane tickets")
        listing = self.cli("lane").stdout
        self.assertEqual((listing.count("running"), listing.count("queued")), (default_mh, 1), listing)
        gate.touch()
        for process in runners:
            process.communicate(timeout=10)
            self.assertEqual(process.returncode, 0)

    def test_detect_manual_merge_from_working_tree_contents_and_clean(self):
        repo = self.repo({"a.txt": "old\n", "gone.txt": "delete\n", "run.sh": "echo old\n",
                          "unrelated.txt": "untouched\n"})
        self.fake_pi([answer("done"), SETTLED], pre="echo new > a.txt; rm gone.txt; chmod +x run.sh; "
                     "echo added > new.txt; ln -s new.txt link")
        state = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "task"))
        tree = Path(state["worktree"])
        (repo / "a.txt").write_bytes((tree / "a.txt").read_bytes())
        partial = self.outcome(self.cli("status", state["run"]))
        self.assertNotIn("applied", partial)
        self.assertIn("apply", partial["next"])
        (repo / "gone.txt").unlink()
        (repo / "new.txt").write_bytes((tree / "new.txt").read_bytes())
        (repo / "link").symlink_to("new.txt")
        self.assertNotIn("applied", self.outcome(self.cli("status", state["run"])))  # executable mode differs
        (repo / "run.sh").chmod(0o755)
        (repo / "unrelated.txt").write_text("caller edit\n")
        # 6.32.0: read paths (`wait`, `status`) have zero side effects and do not write `.applied`.
        self.assertNotIn("applied", self.outcome(self.cli("wait", state["run"])))
        self.assertFalse((Path(state["dir"]) / ".applied").exists())
        # Write path (`clean --finished`) detects the manual merge, records `.applied` in archive, and removes the worktree.
        self.assertEqual(self.cli("clean", "--finished").returncode, 0)
        self.assertFalse(tree.exists())
        self.assertFalse(Path(state["dir"]).exists())
        arch_applied = self.work / "cache/delegate/archive" / state["run"] / "record/.applied"
        self.assertEqual(json.loads(arch_applied.read_text())["appliedBy"], "detected")

    def test_detect_manual_merge_freezes_final_files_and_handles_old_records(self):
        repo = self.repo({"a.txt": "old\n"})
        self.fake_pi([answer("done"), SETTLED], pre="echo task > a.txt")
        state = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "task"))
        (Path(state["worktree"]) / "a.txt").write_text("later\n")
        (repo / "a.txt").write_text("later\n")
        self.assertNotIn("applied", self.outcome(self.cli("status", state["run"])))
        # clean --finished keeps it because "later" does not match frozen final file "task".
        self.assertEqual(self.cli("clean", "--finished").returncode, 0)
        settle_supervisors(self.work / "runs")
        self.assertTrue(Path(state["dir"]).is_dir())
        (repo / "a.txt").write_text("task\n")
        run = Path(state["dir"])
        rec = json.loads((run / "changes.json").read_text())
        del rec["finalEntries"]
        (run / "changes.json").write_text(json.dumps(rec))
        self.assertNotIn("applied", self.outcome(self.cli("status", state["run"])))
        # Write path (`clean --finished`) falls back to old-record blob check and detects manual merge.
        self.assertEqual(self.cli("clean", "--finished").returncode, 0)
        self.assertFalse(run.exists())
        arch_applied = self.work / "cache/delegate/archive" / state["run"] / "record/.applied"
        self.assertEqual(json.loads(arch_applied.read_text())["appliedBy"], "detected")

    def test_clean_detects_manual_merge_without_status_and_large_files(self):
        repo = self.repo({"a.txt": "old\n"})
        self.env["DELEGATE_SNAPSHOT_MAX_BYTES"] = "8"
        self.fake_pi([answer("done"), SETTLED], pre="echo changed > a.txt; head -c 100 /dev/zero > big.dat")
        state = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "task"))
        tree = Path(state["worktree"])
        (repo / "a.txt").write_bytes((tree / "a.txt").read_bytes())
        (repo / "big.dat").write_bytes(b"x" * 100)
        self.assertNotIn("applied", self.outcome(self.cli("status", state["run"])))  # same size, different hash
        (repo / "big.dat").write_bytes((tree / "big.dat").read_bytes())
        self.assertEqual(self.cli("clean", "--finished").returncode, 0)
        self.assertFalse(tree.exists())

    def test_detect_manual_merge_requires_every_cumulative_reply_change(self):
        repo = self.repo({"a.txt": "old\n", "b.txt": "old\n"})
        self.fake_pi([answer("first"), SETTLED], pre="echo first > a.txt")
        first = self.outcome(self.cli("run", "--worktree", "--workdir", repo, "task"))
        self.fake_pi([answer("second"), SETTLED], pre="echo second > b.txt")
        second = self.outcome(self.cli("reply", "--wait", first["run"], "continue"))
        (repo / "b.txt").write_text("second\n")
        self.assertEqual(self.cli("clean", "--finished").returncode, 0)
        settle_supervisors(self.work / "runs")
        self.assertTrue(Path(second["dir"]).is_dir())  # a.txt not yet merged
        (repo / "a.txt").write_text("first\n")
        self.assertEqual(self.cli("clean", "--finished").returncode, 0)
        self.assertFalse(Path(second["dir"]).exists())
        arch_applied = self.work / "cache/delegate/archive" / second["run"] / "record/.applied"
        self.assertEqual(json.loads(arch_applied.read_text())["appliedBy"], "detected")

    def test_pinned_model_displays_its_model_and_never_escalates(self):
        self.user_config({"tiers": {"scout": "p/scout-m", "review": "p/review-m", "write": "p/write-m"}})
        self.fake_pi([answer(LEAKED), SETTLED])
        pinned = self.outcome(self.cli("run", "--read-only", "--model", "x/named", "--retries", "0", "task"))
        self.assertEqual((pinned["agent"], pinned.get("tier"), pinned["agentPinned"], pinned["state"]),
                         ("pi", None, True, "malformed"))
        self.assertEqual(len((self.work / "pi.log").read_text().splitlines()), 1)
        # 6.10.0: a pinned run names the model it ran (from the summary), not the tier.
        line = self.cli("status", pinned["run"], human=True).stdout
        self.assertNotIn("pi/scout", line)
        self.assertIn("pi/fake-model", line)

    def test_pinned_reply_and_legacy_tier_display_do_not_rewrite_meta(self):
        self.fake_pi([answer("first"), SETTLED])
        first = self.outcome(self.cli("run", "--read-only", "--tier", "scout", "task"))
        path = Path(first["dir"]) / "meta.json"
        legacy = json.loads(path.read_text())
        legacy["tier"] = "scout"
        legacy["agentPinned"] = True
        original = json.dumps(legacy)
        path.write_text(original)
        shown = self.outcome(self.cli("status", first["run"]))
        self.assertEqual((shown["tier"], shown["agentPinned"]), ("scout", True))
        self.assertEqual(path.read_text(), original)
        reply = self.outcome(self.cli("reply", "--wait", first["run"], "continue"))
        self.assertEqual((reply["tier"], reply["agentPinned"]), ("scout", True))
        switched = self.outcome(self.cli("reply", "--wait", "--tier", "write", reply["run"], "continue"))
        self.assertEqual((switched["tier"], switched["agentPinned"]), ("write", False))
        # A record left by a removed agent is continued by Pi in a fresh session.
        path = Path(switched["dir"]) / "meta.json"
        legacy = json.loads(path.read_text())
        legacy["agent"] = "codex"
        path.write_text(json.dumps(legacy))
        result = self.cli("reply", "--wait", switched["run"], "continue")
        moved = self.outcome(result)
        self.assertEqual((moved["agent"], moved["state"]), ("pi", "answered"))
        self.assertIn("已开新会话", result.stderr)
        self.assertNotIn("--fork", (self.work / "pi.log").read_text().splitlines()[-1])


def delegate_pid_alive(pid):
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    try:
        return Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()[0] != "Z"
    except OSError:  # gone between the two checks
        return False


def load_tests(loader, suite, pattern):
    regression_file = ROOT / "crates/delegate/tests/test_v515.py"
    if regression_file.is_file():
        spec = importlib.util.spec_from_file_location("delegate_v515_tests", regression_file)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        suite.addTests(loader.loadTestsFromTestCase(module.V515Tests))
    return suite


if __name__ == "__main__":
    unittest.main()
