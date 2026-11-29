"""End-to-end tests for starting delegate from gitignored/untracked subdirectories
and readable path-aware supervisor spawn errors (W300).
"""
import json
import subprocess
import unittest
from pathlib import Path

import test_delegate as fixtures


class DelegateIgnoredSubdirTests(unittest.TestCase):
    setUp = fixtures.DelegateTests.setUp
    fake_pi = fixtures.DelegateTests.fake_pi
    cli = fixtures.DelegateTests.cli
    outcome = fixtures.DelegateTests.outcome
    repo = fixtures.DelegateTests.repo
    until = fixtures.DelegateTests.until

    def run_delegate(self, args: list[str], cwd: Path, env: dict[str, str] | None = None):
        return subprocess.run(
            [str(fixtures.DELEGATE), *args],
            cwd=cwd,
            env=env or self.env,
            text=True,
            capture_output=True,
            timeout=30,
        )

    def test_start_from_ignored_subdir_falls_back_to_worktree_root_and_reports(self):
        repo = self.repo({
            ".gitignore": ".local/\n",
            "packages/app/main.txt": "hello\n",
        })
        ignored_dir = repo / ".local" / "plan" / "settings-audit"
        ignored_dir.mkdir(parents=True)
        (ignored_dir / "plan.md").write_text("audit notes\n", encoding="utf-8")

        self.fake_pi(
            [fixtures.answer("done from root"), fixtures.SETTLED],
            pre='pwd > "$DELEGATE_RUN_DIR/actual_cwd"',
        )
        started = self.run_delegate(
            ["start", "--tier", "scout", "--name", "ignored-subdir-scout", "check"],
            cwd=ignored_dir,
        )
        self.assertEqual(started.returncode, 0, started.stderr)
        expected_notice = (
            "工作目录 .local/plan/settings-audit 在工作区里不存在（未纳入 git），已改在工作区根目录启动"
        )
        self.assertIn(expected_notice, started.stderr)

        run_id = started.stdout.strip().split()[0]
        waited = self.outcome(self.run_delegate(["wait", "--json", run_id], cwd=ignored_dir))
        self.assertEqual(waited["state"], "answered")

        run_dir = Path(waited["dir"])
        meta = json.loads((run_dir / "meta.json").read_text(encoding="utf-8"))
        wt_root = Path(meta["worktree"]["path"]).resolve()
        actual_cwd = Path((run_dir / "actual_cwd").read_text(encoding="utf-8").strip()).resolve()
        self.assertEqual(actual_cwd, wt_root)
        self.assertEqual(meta.get("workdirFallback"), ".local/plan/settings-audit")

        shown_text = self.run_delegate(["show", run_id], cwd=ignored_dir)
        self.assertEqual(shown_text.returncode, 0, shown_text.stderr)
        self.assertIn(expected_notice, shown_text.stdout)

        shown_json = self.run_delegate(["show", "--json", run_id], cwd=ignored_dir)
        self.assertEqual(shown_json.returncode, 0, shown_json.stderr)
        show_doc = json.loads(shown_json.stdout)
        self.assertEqual(show_doc.get("workdirFallback"), ".local/plan/settings-audit")

    def test_start_from_tracked_subdir_keeps_subdir_without_fallback_notice(self):
        repo = self.repo({
            ".gitignore": ".local/\n",
            "packages/app/main.txt": "hello\n",
        })
        tracked_dir = repo / "packages" / "app"

        self.fake_pi(
            [fixtures.answer("done from subdir"), fixtures.SETTLED],
            pre='pwd > "$DELEGATE_RUN_DIR/actual_cwd"',
        )
        started = self.run_delegate(
            ["start", "--tier", "scout", "--name", "tracked-subdir-scout", "check"],
            cwd=tracked_dir,
        )
        self.assertEqual(started.returncode, 0, started.stderr)
        self.assertNotIn("已改在工作区根目录启动", started.stderr)

        run_id = started.stdout.strip().split()[0]
        waited = self.outcome(self.run_delegate(["wait", "--json", run_id], cwd=tracked_dir))
        self.assertEqual(waited["state"], "answered")

        run_dir = Path(waited["dir"])
        meta = json.loads((run_dir / "meta.json").read_text(encoding="utf-8"))
        wt_subdir = (Path(meta["worktree"]["path"]) / "packages" / "app").resolve()
        actual_cwd = Path((run_dir / "actual_cwd").read_text(encoding="utf-8").strip()).resolve()
        self.assertEqual(actual_cwd, wt_subdir)
        self.assertNotIn("workdirFallback", meta)

        shown_text = self.run_delegate(["show", run_id], cwd=tracked_dir)
        self.assertEqual(shown_text.returncode, 0, shown_text.stderr)
        self.assertNotIn("已改在工作区根目录启动", shown_text.stdout)

    def test_start_from_ignored_subdir_two_step_scout_first_write_prints_once(self):
        repo = self.repo({
            ".gitignore": ".local/\n",
            "src/lib.txt": "v1\n",
        })
        ignored_dir = repo / ".local" / "plan" / "write-audit"
        ignored_dir.mkdir(parents=True)
        (ignored_dir / "notes.md").write_text("notes\n", encoding="utf-8")

        env = dict(self.env)
        env.pop("DELEGATE_SCOUT_FIRST", None)
        self.fake_pi(
            [fixtures.answer("看 `src/lib.txt`"), fixtures.SETTLED],
            [fixtures.answer("done writing"), fixtures.SETTLED],
            pre='pwd > "$DELEGATE_RUN_DIR/actual_cwd"',
        )
        started = self.run_delegate(
            ["start", "--worktree", "--name", "two-step-ignored", "update src/lib.txt"],
            cwd=ignored_dir,
            env=env,
        )
        self.assertEqual(started.returncode, 0, started.stderr)
        expected_notice = (
            "工作目录 .local/plan/write-audit 在工作区里不存在（未纳入 git），已改在工作区根目录启动"
        )
        self.assertEqual(started.stderr.count(expected_notice), 1, started.stderr)

        run_id = started.stdout.strip().split()[0]
        waited = self.outcome(self.run_delegate(["wait", "--json", run_id], cwd=ignored_dir, env=env))
        self.assertIn(waited["state"], ("delivered", "answered"))

        run_dir = Path(waited["dir"])
        meta = json.loads((run_dir / "meta.json").read_text(encoding="utf-8"))
        wt_root = Path(meta["worktree"]["path"]).resolve()
        actual_cwd = Path((run_dir / "actual_cwd").read_text(encoding="utf-8").strip()).resolve()
        self.assertEqual(actual_cwd, wt_root)

        shown_text = self.run_delegate(["show", run_id], cwd=ignored_dir, env=env)
        self.assertEqual(shown_text.returncode, 0, shown_text.stderr)
        self.assertIn(expected_notice, shown_text.stdout)

    def test_supervisor_fallback_handles_snapshot_excluded_large_only_subdir(self):
        repo = self.repo({"a.txt": "v1\n"})
        large_only = repo / "big-only"
        large_only.mkdir()
        (large_only / "blob.bin").write_bytes(b"x" * 2048)

        env = {**self.env, "DELEGATE_SNAPSHOT_MAX_BYTES": "1024"}
        self.fake_pi(
            [fixtures.answer("survived large-only fallback"), fixtures.SETTLED],
            pre='pwd > "$DELEGATE_RUN_DIR/actual_cwd"',
        )
        started = self.run_delegate(
            ["start", "--tier", "scout", "--name", "large-only-fallback", "check"],
            cwd=large_only,
            env=env,
        )
        self.assertEqual(started.returncode, 0, started.stderr)
        run_id = started.stdout.strip().split()[0]
        waited = self.outcome(self.run_delegate(["wait", "--json", run_id], cwd=large_only, env=env))
        self.assertEqual(waited["state"], "answered")

        run_dir = Path(waited["dir"])
        meta = json.loads((run_dir / "meta.json").read_text(encoding="utf-8"))
        wt_root = Path(meta["worktree"]["path"]).resolve()
        actual_cwd = Path((run_dir / "actual_cwd").read_text(encoding="utf-8").strip()).resolve()
        self.assertEqual(actual_cwd, wt_root)
        self.assertEqual(meta.get("workdirFallback"), "big-only")

        shown_text = self.run_delegate(["show", run_id], cwd=large_only, env=env)
        self.assertEqual(shown_text.returncode, 0, shown_text.stderr)
        self.assertIn(
            "工作目录 big-only 在工作区里不存在（未纳入 git），已改在工作区根目录启动",
            shown_text.stdout,
        )

    def test_missing_workdir_during_supervise_reports_path_in_summary_error(self):
        repo = self.repo({"a.txt": "v1\n"})
        self.fake_pi([fixtures.answer("unused"), fixtures.SETTLED])

        runs_dir = Path(self.env["DELEGATE_RUNS"])
        run_dir = runs_dir / "20261130-000001-missing-workdir"
        run_dir.mkdir(parents=True)
        missing_wd = self.work / "gone-workdir" / "nested"
        (run_dir / "prompt.md").write_text("check\n", encoding="utf-8")
        (run_dir / "meta.json").write_text(
            json.dumps({
                "run": run_dir.name,
                "dir": str(run_dir),
                "workdir": str(missing_wd),
                "mode": "read-only",
                "agent": "pi",
                "agentBin": str(self.bin / "pi"),
                "model": "p/m",
                "thinking": "medium",
                "timeout": "1m",
                "timeoutSeconds": 60,
                "retries": 0,
                "images": [],
                "protect": [],
                "env": {},
                "sessionDir": str(run_dir / "session"),
                "startedAt": "2026-11-30T00:00:00Z",
                "startedEpoch": 1795968000,
                "name": "missing-workdir",
            }),
            encoding="utf-8",
        )
        res = self.run_delegate(["_supervise", str(run_dir)], cwd=repo)
        self.assertEqual(res.returncode, 0, res.stderr)
        summary = json.loads((run_dir / "summary.json").read_text(encoding="utf-8"))
        self.assertEqual(summary["state"], "failed")
        err = summary.get("error", "")
        self.assertIn(str(missing_wd), err)
        self.assertIn("workdir does not exist", err)

    def test_reused_pool_slot_keeps_newly_tracked_subdir_without_false_fallback(self):
        repo = self.repo({
            "a.txt": "v1\n",
            ".delegate.json": json.dumps({"worktree": {"pool": 1}}),
        })
        self.fake_pi(
            [fixtures.answer("first done"), fixtures.SETTLED],
            [fixtures.answer("second done"), fixtures.SETTLED],
            pre='pwd > "$DELEGATE_RUN_DIR/actual_cwd"',
        )
        # First run claims and populates the pool slot at commit C1 (before `tracked/new-sub`).
        first = self.outcome(
            self.run_delegate(["run", "--json", "--worktree", "--no-scout", "--name", "pool-first", "seed"], cwd=repo)
        )
        slot = Path(first["worktree"]).resolve()
        self.assertEqual(slot.parent.name, "pool")
        cleaned = self.run_delegate(["clean", "--force", first["run"]], cwd=repo)
        self.assertEqual(cleaned.returncode, 0, cleaned.stderr)
        self.assertTrue(slot.is_dir())

        # Add a newly tracked subdirectory on commit C2; the stale pool slot on disk does not have it yet.
        new_sub = repo / "tracked" / "new-sub"
        new_sub.mkdir(parents=True)
        (new_sub / "mod.txt").write_text("v2\n", encoding="utf-8")
        subprocess.run(["git", "-C", str(repo), "add", "tracked/new-sub/mod.txt"], check=True)
        subprocess.run(["git", "-C", str(repo), "commit", "-q", "-m", "add tracked/new-sub"], check=True)
        self.assertFalse((slot / "tracked" / "new-sub").exists())

        started = self.run_delegate(
            ["start", "--worktree", "--no-scout", "--name", "pool-new-tracked-subdir", "work in new-sub"],
            cwd=new_sub,
        )
        self.assertEqual(started.returncode, 0, started.stderr)
        self.assertNotIn("已改在工作区根目录启动", started.stderr)

        run_id = started.stdout.strip().split()[0]
        waited = self.outcome(self.run_delegate(["wait", "--json", run_id], cwd=new_sub))
        self.assertIn(waited["state"], ("delivered", "answered"))

        run_dir = Path(waited["dir"])
        meta = json.loads((run_dir / "meta.json").read_text(encoding="utf-8"))
        self.assertEqual(Path(meta["worktree"]["path"]).resolve(), slot)
        self.assertNotIn("workdirFallback", meta)
        actual_cwd = Path((run_dir / "actual_cwd").read_text(encoding="utf-8").strip()).resolve()
        self.assertEqual(actual_cwd, (slot / "tracked" / "new-sub").resolve())

        shown_text = self.run_delegate(["show", run_id], cwd=new_sub)
        self.assertEqual(shown_text.returncode, 0, shown_text.stderr)
        self.assertNotIn("已改在工作区根目录启动", shown_text.stdout)


if __name__ == "__main__":
    unittest.main()
