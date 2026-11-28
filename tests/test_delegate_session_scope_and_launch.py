"""Integration tests for:
1. Safe run id characters (no literal `...`) and legacy `...` dir resolve (`status`/`clean`).
2. Launcher fail-closed (`launch_failed` / 启动失败) in `status` and Stop hook (`hook check`).
3. Unified "this session's runs" scope across `wait --machine`, `hook check`, and `hook pending`
   for both `work --auto` dispatches and cross-repo runs.
"""
import json
import os
import shlex
import subprocess
import time
import unittest
from pathlib import Path

import test_delegate as fixtures


class DelegateSessionScopeAndLaunchTests(unittest.TestCase):
    setUp = fixtures.DelegateTests.setUp
    fake_pi = fixtures.DelegateTests.fake_pi
    cli = fixtures.DelegateTests.cli
    outcome = fixtures.DelegateTests.outcome
    repo = fixtures.DelegateTests.repo
    until = fixtures.DelegateTests.until

    def clean_caller_env(self) -> dict[str, str]:
        env = dict(self.env)
        for key in (
            "DELEGATE_CALLER",
            "CLAUDE_CODE_SESSION_ID",
            "CLAUDE_SESSION_ID",
            "PI_SESSION_ID",
            "CODEX_THREAD_ID",
            "ANTIGRAVITY_CONVERSATION_ID",
            "ANTIGRAVITY_AGENT",
            "DELEGATE_RUNS",
            "PI_DELEGATE_RUNS",
        ):
            env.pop(key, None)
        return env

    def run_delegate(self, args: list[str], cwd: Path, env: dict[str, str], stdin_text: str | None = None):
        return subprocess.run(
            [str(fixtures.DELEGATE), *args],
            cwd=cwd,
            env=env,
            input=stdin_text,
            text=True,
            capture_output=True,
            timeout=30,
        )

    def test_run_id_safe_chars_and_legacy_ellipsis_dir_status_clean(self):
        base_env = self.clean_caller_env()
        env = {**base_env, "CLAUDE_CODE_SESSION_ID": "sess-slug-test"}
        repo_a = self.repo({"a.txt": "v0\n"})
        repo_b = self.work / "repo-legacy"
        repo_b.mkdir()
        subprocess.run(["git", "init", "-q", str(repo_b)], check=True)
        subprocess.run(["git", "-C", str(repo_b), "config", "user.email", "t@example.com"], check=True)
        subprocess.run(["git", "-C", str(repo_b), "config", "user.name", "Test"], check=True)
        (repo_b / "b.txt").write_text("v0\n", encoding="utf-8")
        subprocess.run(["git", "-C", str(repo_b), "add", "b.txt"], check=True)
        subprocess.run(["git", "-C", str(repo_b), "commit", "-q", "-m", "init"], check=True)

        self.fake_pi([fixtures.answer("done"), fixtures.SETTLED])
        # Start a run whose name contains literal `...` and Chinese characters.
        started = self.outcome(
            self.run_delegate(
                [
                    "run",
                    "--json",
                    "--read-only",
                    "--name",
                    "alpha-infer-name...中文名称超长测试一二三四五六七八九十",
                    "check",
                ],
                repo_a,
                env,
            )
        )
        self.assertNotIn("...", started["run"])
        self.assertNotIn(".", started["run"])

        # Register repo_b by running a trivial finished run there, then plant a legacy `...` dir.
        other = self.outcome(
            self.run_delegate(["run", "--json", "--read-only", "--name", "seed-b", "seed"], repo_b, env)
        )
        runs_dir_b = Path(other["dir"]).parent
        legacy_id = "20261128-200139-探路-design-infer-major..."
        legacy_dir = runs_dir_b / legacy_id
        legacy_dir.mkdir(parents=True, exist_ok=True)
        (legacy_dir / "meta.json").write_text(
            json.dumps(
                {
                    "run": legacy_id,
                    "dir": str(legacy_dir),
                    "workdir": str(repo_b),
                    "mode": "read-only",
                    "name": "探路-design-infer-major...",
                    "caller": "sess-slug-test",
                    "startedAt": "2026-11-28T12:00:00Z",
                    "startedEpoch": int(time.time()) - 60,
                }
            ),
            encoding="utf-8",
        )
        (legacy_dir / "summary.json").write_text(
            json.dumps({"state": "answered", "finishedAt": "2026-11-28T12:00:05Z"}),
            encoding="utf-8",
        )
        (legacy_dir / "exit_code").write_text("0\n", encoding="utf-8")

        # Resolve legacy `...` dir from repo_a via exact id, trimmed name, and unicode ellipsis.
        for ref in (
            legacy_id,
            "探路-design-infer-major...",
            "探路-design-infer-major",
            "探路-design-infer-major…",
        ):
            st = self.run_delegate(["status", ref, "--json"], repo_a, env)
            self.assertEqual(st.returncode, 0, f"ref={ref}: {st.stdout + st.stderr}")
            doc = json.loads(st.stdout)
            self.assertEqual(doc["run"], legacy_id)

        # `clean` also resolves and removes the legacy `...` directory cleanly.
        cl = self.run_delegate(["clean", legacy_id], repo_a, env)
        self.assertEqual(cl.returncode, 0, cl.stdout + cl.stderr)
        self.assertFalse(legacy_dir.exists())

    def test_dead_launcher_reports_launch_failed_in_status_and_stop_hook(self):
        base_env = self.clean_caller_env()
        env = {**base_env, "CLAUDE_CODE_SESSION_ID": "sess-launch-fail"}
        repo = self.repo({"a.txt": "v0\n"})
        self.fake_pi([fixtures.answer("ok"), fixtures.SETTLED])

        # Seed one normal run so the repo and runs dir are initialized.
        seed = self.outcome(
            self.run_delegate(["run", "--json", "--read-only", "--name", "seed", "seed"], repo, env)
        )
        runs_dir = Path(seed["dir"]).parent

        # Simulate a launcher that wrote provisional meta.json + launch.pid and died before `pid`.
        dead_proc = subprocess.Popen(["true"])
        dead_proc.wait(timeout=5)
        dead_pid = dead_proc.pid

        failed_id = "20261128-200140-探路-dead-launch"
        failed_dir = runs_dir / failed_id
        failed_dir.mkdir(parents=True, exist_ok=True)
        (failed_dir / "meta.json").write_text(
            json.dumps(
                {
                    "run": failed_id,
                    "dir": str(failed_dir),
                    "workdir": str(repo),
                    "mode": "read-only",
                    "name": "探路-dead-launch",
                    "caller": "sess-launch-fail",
                    "startedAt": "2026-11-28T12:01:40Z",
                    "startedEpoch": int(time.time()),
                }
            ),
            encoding="utf-8",
        )
        (failed_dir / "launch.pid").write_text(f"{dead_pid}\n", encoding="utf-8")
        (failed_dir / "supervisor.log").write_text("fatal: mock launcher stderr tail\n", encoding="utf-8")

        # Immediately (0s elapsed, not 15s/31m): status reports `launch_failed` / `启动失败` and `异常 1`.
        st_json = self.run_delegate(["status", failed_id, "--json"], repo, env)
        self.assertEqual(st_json.returncode, 0, st_json.stdout + st_json.stderr)
        doc = json.loads(st_json.stdout)
        self.assertEqual(doc["state"], "launch_failed")
        self.assertIn("mock launcher stderr tail", doc.get("error", ""))

        st_human = self.run_delegate(["status"], repo, env)
        self.assertEqual(st_human.returncode, 0, st_human.stdout + st_human.stderr)
        self.assertIn("启动失败", st_human.stdout)
        first_line = st_human.stdout.splitlines()[0]
        self.assertIn("异常 1", first_line)

        # Plant a stale `state: "starting"` entry in `<state>/index.json` (just like `launch.rs`
        # writes before spawning supervisor and writing `pid`) to verify `fetch_status` invalidates
        # active index cache when `pid` is absent and `launch.pid` is dead.
        state_dir = Path(env["XDG_STATE_HOME"]) / "delegate"
        idx_path = state_dir / "index.json"
        idx_doc = json.loads(idx_path.read_text(encoding="utf-8")) if idx_path.is_file() else {"version": 2, "runs": {}}
        idx_doc.setdefault("runs", {})[str(failed_dir)] = {
            "repo": str(repo.resolve()),
            "status": {
                "run": failed_id,
                "dir": str(failed_dir),
                "name": "探路-dead-launch",
                "mode": "read-only",
                "state": "starting",
            },
            "meta": {
                "run": failed_id,
                "name": "探路-dead-launch",
                "mode": "read-only",
                "caller": "sess-launch-fail",
                "startedEpoch": int(time.time()),
            },
        }
        idx_path.write_text(json.dumps(idx_doc), encoding="utf-8")

        # Stop hook immediately invalidates the stale `starting` index entry, treats it as
        # pending `launch_failed` (Tier 3), and materializes summary.json + exit_code + event.
        hook_env = {**env, "DELEGATE_STOP_HOOK_WAITERS": "", "DELEGATE_STOP_HOOK_PROCS": ""}
        hook_payload = json.dumps({"session_id": "sess-launch-fail", "cwd": str(repo)})
        hk = self.run_delegate(["hook", "check", "--format", "claude"], repo, hook_env, stdin_text=hook_payload)
        self.assertEqual(hk.returncode, 0, hk.stdout + hk.stderr)
        hk_doc = json.loads(hk.stdout)
        self.assertEqual(hk_doc.get("decision"), "block", hk.stdout)
        self.assertTrue((failed_dir / "exit_code").exists())
        summary = json.loads((failed_dir / "summary.json").read_text(encoding="utf-8"))
        self.assertEqual(summary["state"], "launch_failed")
        self.assertIn("mock launcher stderr tail", summary.get("error", ""))

        # After collecting via `delegate wait`, Stop hook must NOT loop-block on the handled run.
        wt = self.run_delegate(["wait", "--json"], repo, env)
        self.assertEqual(wt.returncode, 1, wt.stdout + wt.stderr)
        wt_doc = json.loads(wt.stdout.splitlines()[0])
        self.assertEqual(wt_doc["state"], "launch_failed")
        hk_after = self.run_delegate(["hook", "check", "--format", "claude"], repo, hook_env, stdin_text=hook_payload)
        self.assertEqual(hk_after.returncode, 0, hk_after.stdout + hk_after.stderr)
        self.assertEqual(hk_after.stdout.strip(), "", f"Stop hook should clear after wait: {hk_after.stdout}")

    def test_current_repo_dead_session_different_terminal_still_offers_adopt(self):
        base_env = self.clean_caller_env()
        env_old = {**base_env, "CLAUDE_CODE_SESSION_ID": "sess-dead-old"}
        env_new = {**base_env, "CLAUDE_CODE_SESSION_ID": "sess-live-new"}
        repo = self.repo({"a.txt": "v0\n"})
        self.fake_pi([fixtures.answer("ok"), fixtures.SETTLED])

        # Seed a run for `sess-live-new` so `caller_used_delegate` is true in this repo.
        seed = self.outcome(
            self.run_delegate(["run", "--json", "--read-only", "--name", "seed-new", "seed"], repo, env_new)
        )
        # Mark seed-new as read/delivered so only the dead session's run is pending.
        self.run_delegate(["result", seed["run"]], repo, env_new)
        self.run_delegate(["events", "--ack"], repo, env_new)

        # Plant a dead session `sess-dead-old` in the same repo/cwd on a DIFFERENT terminal,
        # dead recently (< 6h, so `is_adoptable` is true and `can_takeover` is false).
        dead_proc = subprocess.Popen(["true"])
        dead_proc.wait(timeout=5)
        dead_pid = dead_proc.pid

        state_dir = Path(base_env["XDG_STATE_HOME"]) / "delegate"
        sess_path = state_dir / "sessions.json"
        sessions = json.loads(sess_path.read_text(encoding="utf-8")) if sess_path.is_file() else {}
        now_iso = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(int(time.time()) - 120))
        sessions["sess-dead-old"] = {
            "lastSeenAt": now_iso,
            "pid": dead_pid,
            "pidStartTicks": 1,
            "terminalId": "pts/999-other-term",
            "cwd": str(repo.resolve()),
            "repos": [str(repo.resolve())],
        }
        sess_path.write_text(json.dumps(sessions), encoding="utf-8")

        # Create a delivered unmerged write run owned by `sess-dead-old` in the current repo.
        runs_dir = Path(seed["dir"]).parent
        old_id = "20261128-200141-old-unmerged"
        old_dir = runs_dir / old_id
        old_dir.mkdir(parents=True, exist_ok=True)
        (old_dir / "meta.json").write_text(
            json.dumps(
                {
                    "run": old_id,
                    "dir": str(old_dir),
                    "workdir": str(repo),
                    "mode": "write",
                    "name": "old-unmerged",
                    "caller": "sess-dead-old",
                    "startedAt": now_iso,
                    "startedEpoch": int(time.time()) - 120,
                }
            ),
            encoding="utf-8",
        )
        (old_dir / "summary.json").write_text(
            json.dumps(
                {
                    "state": "delivered",
                    "finishedAt": now_iso,
                    "changes": {"files": 1, "added": 2, "removed": 0},
                }
            ),
            encoding="utf-8",
        )
        (old_dir / "exit_code").write_text("0\n", encoding="utf-8")

        # `sess-live-new` in the same repo must still see the Tier 6 `adopt` hint for `sess-dead-old`.
        hook_env = {**env_new, "DELEGATE_STOP_HOOK_WAITERS": "", "DELEGATE_STOP_HOOK_PROCS": ""}
        hook_payload = json.dumps({"session_id": "sess-live-new", "cwd": str(repo)})
        hk = self.run_delegate(["hook", "check", "--format", "claude"], repo, hook_env, stdin_text=hook_payload)
        self.assertEqual(hk.returncode, 0, hk.stdout + hk.stderr)
        hk_doc = json.loads(hk.stdout)
        self.assertEqual(hk_doc.get("decision"), "block", hk.stdout)
        self.assertIn("delegate adopt", hk_doc.get("reason", ""))

    def test_wait_machine_and_stop_hook_agree_on_auto_dispatch_and_cross_repo(self):
        base_env = self.clean_caller_env()
        env_a = {**base_env, "CLAUDE_CODE_SESSION_ID": "sess-unified-a"}
        env_b = {**base_env, "CLAUDE_CODE_SESSION_ID": "sess-unified-b"}

        repo_a = self.repo({"a.txt": "v0\n"})
        repo_b = self.work / "repo-cross"
        repo_b.mkdir()
        subprocess.run(["git", "init", "-q", str(repo_b)], check=True)
        subprocess.run(["git", "-C", str(repo_b), "config", "user.email", "t@example.com"], check=True)
        subprocess.run(["git", "-C", str(repo_b), "config", "user.name", "Test"], check=True)
        (repo_b / "b.txt").write_text("v0\n", encoding="utf-8")
        subprocess.run(["git", "-C", str(repo_b), "add", "b.txt"], check=True)
        subprocess.run(["git", "-C", str(repo_b), "commit", "-q", "-m", "init"], check=True)

        gate_auto = self.work / "gate-auto"
        gate_cross = self.work / "gate-cross"
        gate_other = self.work / "gate-other"
        self.addCleanup(lambda: (gate_auto.touch(), gate_cross.touch(), gate_other.touch()))

        self.fake_pi(
            [fixtures.answer("done"), fixtures.SETTLED],
            pre=(
                f'case "$*" in '
                f'*upstream*) echo v1 > a.txt;; '
                f'*auto-work-task*) while [ ! -f {shlex.quote(str(gate_auto))} ]; do sleep 0.05; done;; '
                f'*cross-repo-run*) while [ ! -f {shlex.quote(str(gate_cross))} ]; do sleep 0.05; done;; '
                f'*other-sess-run*) while [ ! -f {shlex.quote(str(gate_other))} ]; do sleep 0.05; done;; '
                f'esac'
            ),
        )

        # 1. Run and apply upstream write run in repo_a, with W001 set to `--auto` after-applied.
        upstream = self.outcome(
            self.run_delegate(
                ["run", "--json", "--worktree", "--workdir", str(repo_a), "--accept", "true", "--name", "upstream", "upstream-edit"],
                repo_a,
                env_a,
            )
        )
        brief_auto = self.work / "auto-brief.md"
        brief_auto.write_text("auto-downstream\n", encoding="utf-8")
        add_w = self.run_delegate(
            [
                "work",
                "add",
                "auto-work-task",
                "--repo",
                str(repo_a),
                "--after-applied",
                upstream["run"],
                "--auto",
                "--brief",
                str(brief_auto),
                "--",
                "--read-only",
            ],
            repo_a,
            env_a,
        )
        self.assertEqual(add_w.returncode, 0, add_w.stdout + add_w.stderr)

        ap = self.run_delegate(["apply", upstream["run"]], repo_a, env_a)
        self.assertEqual(ap.returncode, 0, ap.stdout + ap.stderr)

        # Wait until W001 (the auto-dispatched work item) records its dispatchedRun.
        auto_run_id = ""

        def find_auto_run() -> bool:
            nonlocal auto_run_id
            show = self.run_delegate(["work", "show", "W001", "--json"], repo_a, env_a)
            if show.returncode != 0:
                return False
            doc = json.loads(show.stdout)
            rid = (doc.get("autoDispatch") or {}).get("dispatchedRun", "")
            if rid:
                auto_run_id = rid
                return True
            return False

        self.until(find_auto_run, "work --auto dispatched W001")
        auto_status = json.loads(
            self.run_delegate(["status", auto_run_id, "--json"], repo_a, env_a).stdout
        )
        auto_dir = Path(auto_status["dir"])
        auto_meta = json.loads((auto_dir / "meta.json").read_text(encoding="utf-8"))
        self.assertEqual(auto_meta.get("caller"), "sess-unified-a")
        self.addCleanup(lambda: self.run_delegate(["stop", auto_run_id], repo_a, env_a))

        # 2. Start a cross-repo run in repo_b under the SAME session `sess-unified-a`.
        cross = self.outcome(
            self.run_delegate(
                ["start", "--json", "--read-only", "--name", "cross-repo-run", "cross-repo-task"],
                repo_b,
                env_a,
            )
        )
        cross_dir = Path(cross["dir"])
        self.addCleanup(lambda: self.run_delegate(["stop", cross["run"]], repo_b, env_a))

        # 3. Start another run in repo_a under a DIFFERENT session `sess-unified-b`.
        other = self.outcome(
            self.run_delegate(
                ["start", "--json", "--read-only", "--name", "other-sess-run", "other-session-task"],
                repo_a,
                env_b,
            )
        )
        other_dir = Path(other["dir"])
        self.addCleanup(lambda: self.run_delegate(["stop", other["run"]], repo_a, env_b))

        # Stop hook with no waiter must block and report the 2 runs belonging to `sess-unified-a`
        # (auto-dispatched W001 + cross-repo run), NOT `other-sess-run`.
        hook_env = {**env_a, "DELEGATE_STOP_HOOK_WAITERS": "", "DELEGATE_STOP_HOOK_PROCS": ""}
        hook_payload = json.dumps({"session_id": "sess-unified-a", "cwd": str(repo_a)})
        hk_before = self.run_delegate(
            ["hook", "check", "--format", "claude"], repo_a, hook_env, stdin_text=hook_payload
        )
        self.assertEqual(hk_before.returncode, 0, hk_before.stdout + hk_before.stderr)
        hk_before_doc = json.loads(hk_before.stdout)
        self.assertEqual(hk_before_doc.get("decision"), "block", hk_before.stdout)
        self.assertIn("2 个委派在跑", hk_before_doc.get("reason", ""))

        # `hook pending --json` must agree on the exact same 2 runs (no `other-sess-run`).
        pend = self.run_delegate(["hook", "pending", "--json"], repo_a, hook_env)
        self.assertEqual(pend.returncode, 0, pend.stdout + pend.stderr)
        pend_doc = json.loads(pend.stdout)
        waiter_items = [it for it in pend_doc.get("items", []) if it.get("category") == "waiter"]
        self.assertEqual(len(waiter_items), 1, pend.stdout)
        self.assertIn("2 个委派在跑", waiter_items[0].get("status", ""))

        # `wait --machine --until-all` from repo_a under `sess-unified-a` must claim BOTH runs and NOT `other`.
        wait_proc = subprocess.Popen(
            [str(fixtures.DELEGATE), "wait", "--machine", "--until-all", "--json"],
            cwd=repo_a,
            env=env_a,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        self.addCleanup(
            lambda: (wait_proc.kill(), wait_proc.wait(timeout=5)) if wait_proc.poll() is None else None
        )
        self.until(
            lambda: (auto_dir / "waiter.lock").exists() and (cross_dir / "waiter.lock").exists(),
            "wait --machine claimed both auto-dispatched and cross-repo runs",
        )
        self.assertFalse((other_dir / "waiter.lock").exists())

        # While `wait --machine` is covering both runs, Stop hook must NOT block on waiter.
        hk_during = self.run_delegate(
            ["hook", "check", "--format", "claude"], repo_a, hook_env, stdin_text=hook_payload
        )
        self.assertEqual(hk_during.returncode, 0, hk_during.stdout + hk_during.stderr)
        if hk_during.stdout.strip():
            hk_during_doc = json.loads(hk_during.stdout)
            self.assertNotIn("个委派在跑", hk_during_doc.get("reason", ""))

        # Release both gates -> `wait --machine` finishes with both runs and NOT `other`.
        gate_auto.touch()
        gate_cross.touch()
        out, err = wait_proc.communicate(timeout=20)
        self.assertEqual(wait_proc.returncode, 0, out + err)
        got_runs = {json.loads(line)["run"] for line in out.splitlines() if line.startswith('{"run"')}
        self.assertEqual(got_runs, {auto_run_id, cross["run"]})


if __name__ == "__main__":
    unittest.main()
