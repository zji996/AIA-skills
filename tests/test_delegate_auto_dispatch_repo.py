"""Integration tests for auto-dispatch repository resolution, `work add/wait --repo`,
cross-repo registration warnings, and legacy work item compatibility.
"""
import json
import subprocess
import unittest
from pathlib import Path

import test_delegate as fixtures


def _init_git_repo(path: Path, files: dict[str, str]) -> Path:
    path.mkdir(parents=True, exist_ok=True)
    subprocess.run(["git", "init", "-q", str(path)], check=True)
    subprocess.run(["git", "-C", str(path), "config", "user.email", "t@example.com"], check=True)
    subprocess.run(["git", "-C", str(path), "config", "user.name", "Test"], check=True)
    for rel, content in files.items():
        fp = path / rel
        fp.parent.mkdir(parents=True, exist_ok=True)
        fp.write_text(content, encoding="utf-8")
    subprocess.run(["git", "-C", str(path), "add", "."], check=True)
    subprocess.run(["git", "-C", str(path), "commit", "-q", "-m", "init"], check=True)
    return path.resolve()


class DelegateAutoDispatchRepoTests(unittest.TestCase):
    setUp = fixtures.DelegateTests.setUp
    fake_pi = fixtures.DelegateTests.fake_pi
    outcome = fixtures.DelegateTests.outcome
    until = fixtures.DelegateTests.until

    def make_repo(self, name: str, files: dict[str, str]) -> Path:
        r = _init_git_repo(self.work / name, files)
        self.addCleanup(fixtures.settle_supervisors, r / ".local/run/delegate")
        return r

    def multi_repo_env(self) -> dict[str, str]:
        env = dict(self.env)
        for key in (
            "DELEGATE_RUNS",
            "PI_DELEGATE_RUNS",
            "DELEGATE_CALLER",
            "CLAUDE_CODE_SESSION_ID",
            "CLAUDE_SESSION_ID",
            "PI_SESSION_ID",
            "CODEX_THREAD_ID",
            "ANTIGRAVITY_CONVERSATION_ID",
            "ANTIGRAVITY_AGENT",
        ):
            env.pop(key, None)
        env["CLAUDE_CODE_SESSION_ID"] = "sess-auto-repo"
        return env

    def run_delegate(self, args: list[str], cwd: Path, env: dict[str, str]):
        return subprocess.run(
            [str(fixtures.DELEGATE), *args],
            cwd=cwd,
            env=env,
            text=True,
            capture_output=True,
            timeout=30,
        )

    def _wait_for_dispatched_run(self, work_id: str, cwd: Path, env: dict[str, str]) -> tuple[str, dict]:
        found: dict = {}

        def ready() -> bool:
            show = self.run_delegate(["work", "show", work_id, "--json"], cwd, env)
            if show.returncode != 0:
                return False
            doc = json.loads(show.stdout)
            rid = (doc.get("autoDispatch") or {}).get("dispatchedRun", "")
            if rid:
                found["run"] = rid
                found["card"] = doc
                return True
            return False

        self.until(ready, f"work {work_id} auto-dispatched")
        return found["run"], found["card"]

    def _run_meta(self, run_id: str, cwd: Path, env: dict[str, str]) -> dict:
        st = self.run_delegate(["status", run_id, "--json"], cwd, env)
        self.assertEqual(st.returncode, 0, st.stdout + st.stderr)
        doc = json.loads(st.stdout)
        return json.loads((Path(doc["dir"]) / "meta.json").read_text(encoding="utf-8"))

    def _state_dir(self) -> Path:
        return Path(self.env["XDG_STATE_HOME"]) / "delegate"

    def _meta_source_repo(self, meta: dict) -> Path:
        src = (meta.get("worktree") or {}).get("source") or meta.get("sourceBuildRoot") or meta.get("top", "")
        return Path(src).resolve()

    def _events(self) -> list[dict]:
        ev_path = self._state_dir() / "events.jsonl"
        if not ev_path.is_file():
            return []
        return [
            json.loads(line)
            for line in ev_path.read_text(encoding="utf-8").splitlines()
            if line.strip()
        ]

    def test_cross_repo_after_applied_work_and_run_dispatch_in_predecessor_repo(self):
        env = self.multi_repo_env()
        repo_app = self.make_repo("repo-app", {"app.py": "v0\n"})
        repo_lib = self.make_repo(
            "repo-lib",
            {
                "crates/demo-tui/src/ui.rs": "fn render() {}\n",
                "docs/w2-brief.md": "在 repo-lib 里继续改造 crates/demo-tui/src/ui.rs\n",
            },
        )
        ext_brief = self.work / "ext-w3-brief.md"
        ext_brief.write_text("检查 `crates/demo-tui/src/ui.rs` 渲染细节\n", encoding="utf-8")

        # 1. Create W001 and run its upstream write task in repo_lib.
        self.fake_pi([fixtures.answer("upstream lib done"), fixtures.SETTLED], pre="echo '// v1' >> crates/demo-tui/src/ui.rs")
        add_w1 = self.run_delegate(["work", "add", "上游库改造", "--json"], repo_lib, env)
        self.assertEqual(add_w1.returncode, 0, add_w1.stdout + add_w1.stderr)
        w1_id = json.loads(add_w1.stdout)["id"]
        up = self.outcome(
            self.run_delegate(
                ["run", "--json", "--work", w1_id, "--worktree", "--accept", "true", "--name", "up-lib", "update ui.rs"],
                repo_lib,
                env,
            )
        )

        # 2. Register W002 (--after-applied W001) and W003 (--after-applied RUN) FROM repo_app (no --repo).
        add_w2 = self.run_delegate(
            [
                "work",
                "add",
                "下游写手任务",
                "--after-applied",
                w1_id,
                "--brief",
                str(repo_lib / "docs/w2-brief.md"),
                "--auto",
                "--",
                "--worktree",
                "--accept",
                "true",
            ],
            repo_app,
            env,
        )
        self.assertEqual(add_w2.returncode, 0, add_w2.stdout + add_w2.stderr)
        self.assertIn("repo-lib", add_w2.stderr, "should warn when --brief points to another repo")
        self.assertIn("--repo", add_w2.stderr)

        add_w3 = self.run_delegate(
            [
                "work",
                "add",
                "下游探路任务",
                "--after-applied",
                up["run"],
                "--brief",
                str(ext_brief),
                "--auto",
                "--",
                "--read-only",
            ],
            repo_app,
            env,
        )
        self.assertEqual(add_w3.returncode, 0, add_w3.stdout + add_w3.stderr)
        self.assertIn("crates/demo-tui/src/ui.rs", add_w3.stderr)
        self.assertIn("repo-lib", add_w3.stderr)

        # Before apply, `work show W002` already shows the resolved target repo (repo-lib).
        show_before = self.run_delegate(["work", "show", "W002"], repo_app, env)
        self.assertEqual(show_before.returncode, 0, show_before.stdout + show_before.stderr)
        self.assertIn("repo=repo-lib", show_before.stdout)

        # 3. Apply upstream run from repo_app -> both W002 and W003 must auto-dispatch in repo_lib!
        self.fake_pi([fixtures.answer("downstream done"), fixtures.SETTLED])
        ap = self.run_delegate(["apply", up["run"]], repo_app, env)
        self.assertEqual(ap.returncode, 0, ap.stdout + ap.stderr)
        self.assertIn("已自动派发 [W002]", ap.stdout)
        self.assertIn("repo-lib", ap.stdout)

        r2, card2 = self._wait_for_dispatched_run("W002", repo_app, env)
        r3, card3 = self._wait_for_dispatched_run("W003", repo_app, env)
        self.run_delegate(["wait", "--all", "--max", "15"], repo_lib, env)

        # Work table records resolved target repo (repo_lib).
        self.assertEqual(Path(card2["repo"]).resolve(), repo_lib)
        self.assertEqual(Path(card2["autoDispatch"]["repo"]).resolve(), repo_lib)
        self.assertEqual(Path(card3["repo"]).resolve(), repo_lib)
        self.assertEqual(Path(card3["autoDispatch"]["repo"]).resolve(), repo_lib)

        # Dispatched runs actually opened in repo_lib (worktree source).
        meta2 = self._run_meta(r2, repo_lib, env)
        meta3 = self._run_meta(r3, repo_lib, env)
        self.assertEqual(self._meta_source_repo(meta2), repo_lib)
        self.assertEqual(self._meta_source_repo(meta3), repo_lib)

        # Dispatch events record repo_lib in both top-level `repo` and `payload.repo`.
        disp_events = {
            ev["payload"].get("workId"): ev
            for ev in self._events()
            if ev.get("kind") == "work_dispatched"
        }
        for wid in ("W002", "W003"):
            self.assertIn(wid, disp_events, disp_events)
            self.assertEqual(Path(disp_events[wid]["repo"]).resolve(), repo_lib)
            self.assertEqual(Path(disp_events[wid]["payload"]["repo"]).resolve(), repo_lib)

        # Human `events` output displays the target repo short name.
        ev_out = self.run_delegate(["events"], repo_app, env)
        self.assertEqual(ev_out.returncode, 0, ev_out.stdout + ev_out.stderr)
        self.assertIn("工作项自动派发 [W002]（repo-lib）", ev_out.stdout)

    def test_explicit_repo_override_via_add_and_wait(self):
        env = self.multi_repo_env()
        repo_app = self.make_repo("repo-app", {"app.py": "v0\n"})
        repo_lib = self.make_repo("repo-lib", {"lib.rs": "v0\n"})
        repo_override = self.make_repo("repo-override", {"ovr.txt": "v0\n"})

        brief = self.work / "ovr-brief.md"
        brief.write_text("check repo override\n", encoding="utf-8")

        self.fake_pi([fixtures.answer("upstream done"), fixtures.SETTLED], pre="echo v1 >> lib.rs")
        add_w1 = self.run_delegate(["work", "add", "上游", "--json"], repo_lib, env)
        self.assertEqual(add_w1.returncode, 0, add_w1.stdout + add_w1.stderr)
        w1_id = json.loads(add_w1.stdout)["id"]
        up = self.outcome(
            self.run_delegate(
                ["run", "--json", "--work", w1_id, "--worktree", "--accept", "true", "--name", "up-ovr", "edit lib"],
                repo_lib,
                env,
            )
        )

        # W002: explicit --repo repo_app on `work add` overrides predecessor's repo_lib.
        add_w2 = self.run_delegate(
            [
                "work",
                "add",
                "显式add覆盖仓库",
                "--repo",
                str(repo_app),
                "--after-applied",
                w1_id,
                "--brief",
                str(brief),
                "--auto",
                "--",
                "--read-only",
            ],
            repo_lib,
            env,
        )
        self.assertEqual(add_w2.returncode, 0, add_w2.stdout + add_w2.stderr)

        # W003: registered in repo_app without --repo, then moved to repo_override via `work wait --repo`.
        add_w3 = self.run_delegate(
            [
                "work",
                "add",
                "wait修改仓库覆盖",
                "--after-applied",
                w1_id,
                "--brief",
                str(brief),
                "--auto",
                "--",
                "--read-only",
            ],
            repo_app,
            env,
        )
        self.assertEqual(add_w3.returncode, 0, add_w3.stdout + add_w3.stderr)
        move_w3 = self.run_delegate(
            ["work", "wait", "W003", "--repo", str(repo_override), "--json"],
            repo_app,
            env,
        )
        self.assertEqual(move_w3.returncode, 0, move_w3.stdout + move_w3.stderr)
        moved_doc = json.loads(move_w3.stdout)
        self.assertEqual(Path(moved_doc["repo"]).resolve(), repo_override)
        self.assertTrue(moved_doc.get("repoExplicit"))
        self.assertEqual(Path(moved_doc["autoDispatch"]["repo"]).resolve(), repo_override)
        self.assertEqual(Path(moved_doc["autoDispatch"]["cwd"]).resolve(), repo_override)

        # Apply W001 -> W002 runs in repo_app, W003 runs in repo_override.
        self.fake_pi([fixtures.answer("done"), fixtures.SETTLED])
        ap = self.run_delegate(["apply", up["run"]], repo_lib, env)
        self.assertEqual(ap.returncode, 0, ap.stdout + ap.stderr)

        r2, card2 = self._wait_for_dispatched_run("W002", repo_lib, env)
        r3, card3 = self._wait_for_dispatched_run("W003", repo_lib, env)
        self.run_delegate(["wait", "--all", "--max", "15"], repo_lib, env)

        self.assertEqual(Path(card2["repo"]).resolve(), repo_app)
        self.assertEqual(Path(card3["repo"]).resolve(), repo_override)
        meta2 = self._run_meta(r2, repo_app, env)
        meta3 = self._run_meta(r3, repo_override, env)
        self.assertEqual(self._meta_source_repo(meta2), repo_app)
        self.assertEqual(self._meta_source_repo(meta3), repo_override)

    def test_legacy_work_item_without_repo_preserves_cwd_behavior(self):
        env = self.multi_repo_env()
        repo_legacy = self.make_repo("repo-legacy", {"sub/file.txt": "v0\n"})
        repo_other = self.make_repo("repo-other", {"other.txt": "v0\n"})
        legacy_sub = (repo_legacy / "sub").resolve()

        brief = self.work / "legacy-brief.md"
        brief.write_text("legacy auto dispatch check\n", encoding="utf-8")

        # Hand-craft a legacy work.jsonl entry with NO `repo` and NO `repoExplicit` fields.
        state_dir = self._state_dir()
        state_dir.mkdir(parents=True, exist_ok=True)
        legacy_item = {
            "id": "W001",
            "title": "旧版无repo工作项",
            "state": "blocked",
            "waitOn": ["after_time:2020-01-01T00:00:00Z"],
            "runs": [],
            "artifacts": [],
            "followups": [],
            "brief": str(brief),
            "autoDispatch": {
                "promptFile": str(brief),
                "startArgs": ["--read-only"],
                "cwd": str(legacy_sub),
                "repo": "",
            },
            "createdAt": "2020-01-01T00:00:00Z",
            "updatedAt": "2020-01-01T00:00:00Z",
            "stateSince": "2020-01-01T00:00:00Z",
        }
        (state_dir / "work.jsonl").write_text(json.dumps(legacy_item) + "\n", encoding="utf-8")

        self.fake_pi([fixtures.answer("legacy done"), fixtures.SETTLED])
        # Trigger reconcile from repo_other; legacy item must still dispatch in repo_legacy/sub.
        reb = self.run_delegate(["work", "--rebuild"], repo_other, env)
        self.assertEqual(reb.returncode, 0, reb.stdout + reb.stderr)

        r1, _card1_initial = self._wait_for_dispatched_run("W001", repo_other, env)
        self.run_delegate(["wait", "--all", "--max", "15"], repo_legacy, env)
        meta1 = self._run_meta(r1, repo_legacy, env)
        self.assertEqual(self._meta_source_repo(meta1), repo_legacy)
        self.assertEqual(Path(meta1["workdir"]).name, "sub")

        # After run finishes (`on_run_finished`), work item repo & events must record the git root
        # (not the subdirectory), without polluting `repos`, while keeping `autoDispatch.cwd` in sub.
        show_after = self.run_delegate(["work", "show", "W001", "--json"], repo_other, env)
        self.assertEqual(show_after.returncode, 0, show_after.stdout + show_after.stderr)
        card1 = json.loads(show_after.stdout)
        self.assertEqual(Path(card1["repo"]).resolve(), repo_legacy)
        self.assertEqual(card1.get("repos", []), [], f"repos must not be polluted: {card1}")
        self.assertEqual(Path(card1["autoDispatch"]["repo"]).resolve(), repo_legacy)
        self.assertEqual(Path(card1["autoDispatch"]["cwd"]).resolve(), legacy_sub)

        disp_events = [
            ev
            for ev in self._events()
            if ev.get("kind") == "work_dispatched" and ev.get("payload", {}).get("workId") == "W001"
        ]
        self.assertEqual(len(disp_events), 1, disp_events)
        self.assertEqual(Path(disp_events[0]["repo"]).resolve(), repo_legacy)
        self.assertEqual(Path(disp_events[0]["payload"]["repo"]).resolve(), repo_legacy)

        # Filtering work table by repo-legacy must match W001 cleanly (JSONL output + summary line).
        # Note: `work --all` omits `done`, so also check with `--state done` if W001 auto-closed.
        work_args = ["work", "--repo", "repo-legacy", "--json"]
        if card1["state"] == "done":
            work_args.extend(["--state", "done"])
        else:
            work_args.append("--all")
        filtered = self.run_delegate(work_args, repo_other, env)
        self.assertEqual(filtered.returncode, 0, filtered.stdout + filtered.stderr)
        filtered_items = [
            obj
            for ln in filtered.stdout.splitlines()
            if ln.strip()
            for obj in [json.loads(ln)]
            if "id" in obj
        ]
        filtered_ids = [item["id"] for item in filtered_items]
        self.assertIn("W001", filtered_ids, f"card1={card1}\nfiltered={filtered.stdout}")
        w1_row = next(item for item in filtered_items if item["id"] == "W001")
        self.assertEqual(w1_row.get("repoLabel"), "repo-legacy")

    def test_work_add_cross_repo_warning_precision(self):
        env = self.multi_repo_env()
        repo_a = self.make_repo("repo-a", {"src/only_a.py": "x = 1\n", "README.md": "a\n"})
        repo_b = self.make_repo("repo-b", {"crates/tui/src/ui.rs": "fn f() {}\n", "README.md": "b\n"})

        # Register both repos via a quick read-only run in repo_b.
        self.fake_pi([fixtures.answer("ok"), fixtures.SETTLED])
        self.outcome(self.run_delegate(["run", "--json", "--read-only", "--name", "reg-b", "ping"], repo_b, env))

        # Title mentions a path only in repo_b -> warns, exit 0.
        w_hit = self.run_delegate(["work", "add", "修 crates/tui/src/ui.rs"], repo_a, env)
        self.assertEqual(w_hit.returncode, 0, w_hit.stdout + w_hit.stderr)
        self.assertIn("repo-b", w_hit.stderr)

        # Title mentions a path in repo_a -> no warning.
        w_cur = self.run_delegate(["work", "add", "修 src/only_a.py"], repo_a, env)
        self.assertEqual(w_cur.returncode, 0, w_cur.stdout + w_cur.stderr)
        self.assertEqual(w_cur.stderr.strip(), "")

        # Title mentions README.md which exists in repo_a too -> no warning.
        w_shared = self.run_delegate(["work", "add", "更新 README.md"], repo_a, env)
        self.assertEqual(w_shared.returncode, 0, w_shared.stdout + w_shared.stderr)
        self.assertEqual(w_shared.stderr.strip(), "")

        # Explicit --repo repo_b -> no warning.
        w_explicit = self.run_delegate(
            ["work", "add", "修 crates/tui/src/ui.rs", "--repo", str(repo_b)],
            repo_a,
            env,
        )
        self.assertEqual(w_explicit.returncode, 0, w_explicit.stdout + w_explicit.stderr)
        self.assertEqual(w_explicit.stderr.strip(), "")


if __name__ == "__main__":
    unittest.main()
