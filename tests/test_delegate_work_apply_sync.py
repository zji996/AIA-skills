"""End-to-end tests for work item / apply state synchronization (W307):
1. Applied but unclosed work item stays in `verify` (「已合入待结项」), never falls back to `ready`,
   hook suggests `delegate work close <W> --evidence …` instead of re-dispatching, and unread event
   cursors point to the specific item's event rather than an ancient unrelated cursor.
2. `apply --merge` leaving conflict markers never auto-closes the work item; state becomes
   `attention` (「合入中（有冲突）」) with guidance to resolve & `work close` or revert & `reply --sync=agent`,
   and does not falsely unlock downstream `work_applied`/`work_closed` items.
3. `delegate work reopen <W> --reason "…"` restores a mistakenly closed/dropped item, records the
   reason, clears `workClosed*` run metadata, and reconciles back to the appropriate open state.
"""
import datetime
import json
import re
import subprocess
import sys
import unittest
from pathlib import Path

import test_delegate as fixtures

ROOT = Path(__file__).resolve().parent.parent
STOP_HOOK = ROOT / "skills/delegate/hooks/claude-code-stop.py"


def iso_ago(hours: float) -> str:
    dt = datetime.datetime.now(datetime.timezone.utc) - datetime.timedelta(hours=hours)
    return dt.strftime("%Y-%m-%dT%H:%M:%SZ")


class DelegateWorkApplySyncTests(unittest.TestCase):
    setUp = fixtures.DelegateTests.setUp
    fake_pi = fixtures.DelegateTests.fake_pi
    cli = fixtures.DelegateTests.cli
    outcome = fixtures.DelegateTests.outcome
    repo = fixtures.DelegateTests.repo
    until = fixtures.DelegateTests.until

    def state_dir(self) -> Path:
        return Path(self.env["XDG_STATE_HOME"]) / "delegate"

    def work_show_json(self, wid: str) -> dict:
        res = self.cli("work", "show", wid, "--json", human=True)
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        return json.loads(res.stdout)

    def git(self, repo: Path, *args: str) -> str:
        return subprocess.check_output(
            ["git", "-C", str(repo), *args], text=True
        ).strip()

    def run_stop_hook(self, payload: dict, env: dict | None = None) -> dict | None:
        run_env = {
            **self.env,
            "DELEGATE_BIN": str(fixtures.DELEGATE),
            "DELEGATE_STOP_HOOK_WAITERS": "",
            "DELEGATE_STOP_HOOK_PROCS": "",
        }
        if env:
            run_env.update(env)
        res = subprocess.run(
            [sys.executable, str(STOP_HOOK)],
            input=json.dumps(payload),
            capture_output=True,
            text=True,
            env=run_env,
            timeout=15,
        )
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        out = res.stdout.strip()
        return json.loads(out) if out else None

    def test_1_applied_unclosed_stays_verify_with_close_hint_and_scoped_event_cursor(self):
        repo = self.repo({"a.txt": "v0\n", "b.txt": "v0\n"})
        brief = repo / "docs/w1.md"
        brief.parent.mkdir(parents=True, exist_ok=True)
        brief.write_text("# Task 1\n", encoding="utf-8")

        self.assertEqual(
            self.cli("work", "add", "已合入待结项验证", "--repo", repo, "--brief", str(brief), human=True).returncode,
            0,
        )
        self.fake_pi([fixtures.answer("updated a"), fixtures.SETTLED], pre="echo v1 > a.txt")
        r1 = self.outcome(
            self.cli("run", "--worktree", "--workdir", repo, "--work", "W001", "--accept", "true", "edit a")
        )

        # Apply with --keep-open (auto-archiving/cleaning the run afterwards):
        # W001 MUST stay in `verify` (已合入待结项) and NEVER fall back to `ready`!
        ap1 = self.cli("apply", "--keep-open", r1["run"], cwd=repo, human=True)
        self.assertEqual(ap1.returncode, 0, ap1.stdout + ap1.stderr)
        self.assertIn("已合入待结项", ap1.stdout)
        self.assertIn("delegate work close W001 --evidence", ap1.stdout)
        self.assertNotIn("已自动关闭工作项", ap1.stdout)

        w1 = self.work_show_json("W001")
        self.assertEqual(w1["state"], "verify")
        self.assertTrue(w1.get("applied"))
        self.assertIn("已合入待结项", w1["focus"])
        self.assertIn("work close W001 --evidence", w1["next"])
        self.assertNotIn("start --work", w1["next"])

        show_human = self.cli("work", "show", "W001", human=True)
        self.assertEqual(show_human.returncode, 0, show_human.stdout + show_human.stderr)
        self.assertIn("已合入待结项", show_human.stdout)

        # Even if W001 is corrupted back to `ready` with a stale `work_ready` event AND aged >4h:
        # 1) `work show` auto-heals it back to `verify` (已合入待结项),
        # 2) Stop hook suppresses stale `work_ready` for W001 and prompts `work close W001 --evidence`,
        #    NEVER `start --work W001` or `工作项就绪:W001`!
        work_jsonl = self.state_dir() / "work.jsonl"
        rows = [json.loads(line) for line in work_jsonl.read_text(encoding="utf-8").splitlines() if line.strip()]
        for row in rows:
            if row["id"] == "W001":
                row["state"] = "ready"
                row["stateSince"] = iso_ago(5.5)
        work_jsonl.write_text("\n".join(json.dumps(r, ensure_ascii=False) for r in rows) + "\n", encoding="utf-8")

        events_path = self.state_dir() / "events.jsonl"
        existing_events = [
            json.loads(line) for line in events_path.read_text(encoding="utf-8").splitlines() if line.strip()
        ] if events_path.is_file() else []
        last_seq = max((e.get("seq", 0) for e in existing_events), default=0)
        # Inject several old unrelated events plus a stale `work_ready` for W001.
        for idx in range(1, 5):
            last_seq += 1
            existing_events.append({
                "seq": last_seq,
                "at": iso_ago(12.0),
                "run": f"20261129-01000{idx}-old-unrelated",
                "repo": str(repo),
                "kind": "applied",
                "payload": {"name": f"old-unrelated-{idx}"},
            })
        last_seq += 1
        existing_events.append({
            "seq": last_seq,
            "at": iso_ago(5.5),
            "run": "",
            "repo": str(repo),
            "kind": "work_ready",
            "payload": {"workId": "W001", "name": "已合入待结项验证"},
        })
        events_path.write_text(
            "\n".join(json.dumps(e, ensure_ascii=False) for e in existing_events) + "\n",
            encoding="utf-8",
        )
        (self.state_dir() / "events.seq").write_text(f"{last_seq}\n", encoding="utf-8")
        # Reset caller cursor to 0 so ancient events exist before the new event!
        (self.state_dir() / "cursors.json").write_text(
            json.dumps({"callers": {"default": {"seq": 0}}}), encoding="utf-8"
        )

        healed = self.work_show_json("W001")
        self.assertEqual(healed["state"], "verify")
        self.assertIn("已合入待结项", healed["focus"])

        blk_w1 = self.run_stop_hook({"cwd": str(repo), "stop_hook_active": False})
        self.assertIsNotNone(blk_w1)
        self.assertEqual(blk_w1["decision"], "block")
        self.assertIn("已合入待结项", blk_w1["reason"])
        self.assertIn("delegate work close W001 --evidence", blk_w1["reason"])
        self.assertNotIn("工作项就绪:W001", blk_w1["reason"])
        self.assertNotIn("delegate start", blk_w1["reason"])

        # Now add W002 waiting on W001, then close W001 -> unlocks W002 and emits `work_ready` at seq > last_seq.
        # Stop hook's `events --since <N>` cursor MUST point to `seq_w2 - 1` (NOT 0!),
        # so running `delegate events --since <N>` ONLY shows W002's event and not ancient unrelated events!
        self.assertEqual(
            self.cli(
                "work", "add", "下游真正就绪项", "--repo", repo,
                "--after-work", "W001", "--brief", str(brief), human=True
            ).returncode,
            0,
        )
        self.assertEqual(
            self.cli("work", "close", "W001", "--evidence", "verify.sh passed", human=True).returncode,
            0,
        )
        all_evs = [
            json.loads(line) for line in events_path.read_text(encoding="utf-8").splitlines() if line.strip()
        ]
        w2_ready_evs = [
            e for e in all_evs
            if e.get("kind") == "work_ready" and e.get("payload", {}).get("workId") == "W002"
        ]
        self.assertEqual(len(w2_ready_evs), 1, all_evs)
        w2_seq = w2_ready_evs[0]["seq"]
        self.assertGreater(w2_seq, 4)

        blk_w2 = self.run_stop_hook({"cwd": str(repo), "stop_hook_active": False})
        self.assertIsNotNone(blk_w2)
        self.assertIn("工作项就绪:W002", blk_w2["reason"])
        m = re.search(r"delegate events --since (\d+)", blk_w2["reason"])
        self.assertIsNotNone(m, f"expected events --since in: {blk_w2['reason']}")
        suggested_since = int(m.group(1))
        self.assertEqual(suggested_since, w2_seq - 1, blk_w2["reason"])

        ev_out = self.cli("events", "--since", str(suggested_since), "--json", cwd=repo)
        self.assertEqual(ev_out.returncode, 0, ev_out.stdout + ev_out.stderr)
        returned = [json.loads(line) for line in ev_out.stdout.splitlines() if line.strip()]
        self.assertTrue(returned, "expected W002 event")
        self.assertTrue(all(e["seq"] >= w2_seq for e in returned), returned)
        self.assertFalse(
            any("old-unrelated" in json.dumps(e) for e in returned),
            f"unrelated ancient events leaked into events --since {suggested_since}: {returned}",
        )

    def test_2_apply_merge_with_conflict_markers_does_not_auto_close_and_guides_recovery(self):
        repo = self.repo({"shared.txt": "base\n", "other.txt": "base\n"})

        # W001 has NO --needs-verify (would normally auto-close on clean apply).
        # W002 waits on work_applied:W001; W003 waits on work_closed:W001.
        self.assertEqual(self.cli("work", "add", "冲突合入项", "--repo", repo, human=True).returncode, 0)
        self.assertEqual(
            self.cli("work", "add", "等合入下游", "--repo", repo, "--after-applied", "W001", human=True).returncode,
            0,
        )
        self.assertEqual(
            self.cli("work", "add", "等关闭下游", "--repo", repo, "--after-work", "W001", human=True).returncode,
            0,
        )

        self.fake_pi([fixtures.answer("edited shared"), fixtures.SETTLED], pre="echo colleague > shared.txt")
        r1 = self.outcome(
            self.cli("run", "--worktree", "--workdir", repo, "--work", "W001", "--accept", "true", "edit shared")
        )

        # Advance mainline on shared.txt so `apply --merge` writes conflict markers and exits 3.
        (repo / "shared.txt").write_text("mainline\n", encoding="utf-8")
        self.git(repo, "add", "shared.txt")
        self.git(repo, "-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "mainline edit")

        ap = self.cli("apply", "--merge", "--keep", r1["run"], cwd=repo, human=True)
        self.assertEqual(ap.returncode, 3, ap.stdout + ap.stderr)
        self.assertIn("APPLY FAILED（存在冲突标记）", ap.stdout)
        self.assertNotIn("已自动关闭工作项", ap.stdout)
        self.assertIn("合入中（有冲突）", ap.stdout)
        self.assertIn("delegate work close W001 --evidence", ap.stdout)
        self.assertIn(f"delegate reply {r1['run']} --sync=agent", ap.stdout)

        # Work item W001 MUST remain open in `attention` with `applyConflicts` and `applied` false.
        w1 = self.work_show_json("W001")
        self.assertEqual(w1["state"], "attention")
        self.assertFalse(w1.get("applied", False))
        self.assertEqual(w1.get("applyConflicts"), ["shared.txt"])
        self.assertIn("合入中（有冲突）", w1["focus"])
        self.assertIn("work close W001 --evidence", w1["next"])
        self.assertIn("--sync=agent", w1["next"])

        show_human = self.cli("work", "show", "W001", human=True)
        self.assertEqual(show_human.returncode, 0, show_human.stdout + show_human.stderr)
        self.assertIn("合入中（有冲突）", show_human.stdout)
        self.assertIn("shared.txt", show_human.stdout)

        # Downstream items MUST stay blocked!
        self.assertEqual(self.work_show_json("W002")["state"], "blocked")
        self.assertEqual(self.work_show_json("W003")["state"], "blocked")

        # Stop hook MUST surface `合入中（有冲突）` with both recovery commands.
        blk = self.run_stop_hook({"cwd": str(repo), "stop_hook_active": False})
        self.assertIsNotNone(blk)
        self.assertIn("合入中（有冲突）", blk["reason"])
        self.assertIn("delegate work close W001 --evidence", blk["reason"])
        self.assertIn(f"delegate reply {r1['run']} --sync=agent", blk["reason"])

        # Path A: resolve conflict manually and close W001 -> clears applyConflicts, marks done, unlocks W003.
        (repo / "shared.txt").write_text("resolved\n", encoding="utf-8")
        cl = self.cli("work", "close", "W001", "--evidence", "手工解完冲突并通过验收", human=True)
        self.assertEqual(cl.returncode, 0, cl.stdout + cl.stderr)
        w1_done = self.work_show_json("W001")
        self.assertEqual(w1_done["state"], "done")
        self.assertNotIn("applyConflicts", w1_done)
        self.assertEqual(self.work_show_json("W003")["state"], "ready")

        # Path B: on W004, conflict markers written -> revert working tree + `reply --sync=agent` clears conflict.
        self.git(repo, "add", "shared.txt")
        self.git(repo, "-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "commit resolved")
        self.assertEqual(self.cli("work", "add", "冲突后退回续作", "--repo", repo, human=True).returncode, 0)
        self.fake_pi([fixtures.answer("edited other"), fixtures.SETTLED], pre="echo agent > other.txt")
        r4 = self.outcome(
            self.cli("run", "--worktree", "--workdir", repo, "--work", "W004", "--accept", "true", "edit other")
        )
        (repo / "other.txt").write_text("mainline2\n", encoding="utf-8")
        self.git(repo, "add", "other.txt")
        self.git(repo, "-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "mainline other")

        ap4 = self.cli("apply", "--merge", "--keep", r4["run"], cwd=repo, human=True)
        self.assertEqual(ap4.returncode, 3, ap4.stdout + ap4.stderr)
        self.assertEqual(self.work_show_json("W004")["state"], "attention")
        self.assertEqual(self.work_show_json("W004").get("applyConflicts"), ["other.txt"])

        # Revert conflicting working tree edit and reply --sync=agent
        self.git(repo, "checkout", "--", "other.txt")
        self.fake_pi([fixtures.answer("rebased cleanly"), fixtures.SETTLED], pre="echo rebased > other.txt")
        rep = self.outcome(
            self.cli("reply", "--wait", "--sync=agent", r4["run"], "基于最新主干重做", cwd=repo)
        )
        self.assertEqual(rep["state"], "delivered")
        w4_after_reply = self.work_show_json("W004")
        self.assertNotIn("applyConflicts", w4_after_reply)
        self.assertEqual(w4_after_reply["state"], "attention")

    def test_3_work_reopen_restores_closed_and_dropped_items_with_reason(self):
        repo = self.repo({"x.txt": "v0\n"})

        # 3a) Missing --reason and reopening an already-open item both fail cleanly.
        self.assertEqual(self.cli("work", "add", "待重开项A", "--repo", repo, human=True).returncode, 0)
        no_reason = self.cli("work", "reopen", "W001", human=True)
        self.assertNotEqual(no_reason.returncode, 0)
        self.assertIn("--reason", no_reason.stderr)
        already_open = self.cli("work", "reopen", "W001", "--reason", "测试", human=True)
        self.assertNotEqual(already_open.returncode, 0)
        self.assertIn("already open", already_open.stderr)

        # 3b) Manually close an item with a live delivered run -> reopen clears closure + run workClosedAt.
        self.fake_pi([fixtures.answer("done x"), fixtures.SETTLED], pre="echo v1 > x.txt")
        r1 = self.outcome(
            self.cli("run", "--worktree", "--workdir", repo, "--work", "W001", "--accept", "true", "edit x")
        )
        self.assertEqual(
            self.cli("work", "close", "W001", "--evidence", "误操作关闭", human=True).returncode,
            0,
        )
        meta_closed = json.loads((Path(r1["dir"]) / "meta.json").read_text(encoding="utf-8"))
        self.assertIn("workClosedAt", meta_closed)

        ro1 = self.cli("work", "reopen", "W001", "--reason", "误关闭，改动尚未合入", human=True)
        self.assertEqual(ro1.returncode, 0, ro1.stdout + ro1.stderr)
        self.assertIn("已重开 [W001]", ro1.stdout)
        self.assertIn("误关闭，改动尚未合入", ro1.stdout)

        w1 = self.work_show_json("W001")
        self.assertEqual(w1["state"], "attention")
        self.assertEqual(w1.get("reopenReason"), "误关闭，改动尚未合入")
        self.assertTrue(w1.get("reopenedAt"))
        self.assertNotIn("closedKind", w1)
        self.assertNotIn("closeEvidence", w1)

        meta_reopened = json.loads((Path(r1["dir"]) / "meta.json").read_text(encoding="utf-8"))
        self.assertNotIn("workClosedAt", meta_reopened)
        self.assertNotIn("workClosedId", meta_reopened)

        show1 = self.cli("work", "show", "W001", human=True)
        self.assertIn("重开原因：误关闭，改动尚未合入", show1.stdout)

        # 3c) Auto-closed applied item + downstream waiting on work_closed:W001 -> reopen enters `verify`
        #     (已合入待结项) and re-blocks downstream until closed again.
        self.assertEqual(
            self.cli("work", "add", "下游等W001关闭", "--repo", repo, "--after-work", "W001", human=True).returncode,
            0,
        )
        ap1 = self.cli("apply", r1["run"], cwd=repo, human=True)
        self.assertEqual(ap1.returncode, 0, ap1.stdout + ap1.stderr)
        self.assertEqual(self.work_show_json("W001")["state"], "done")
        self.assertEqual(self.work_show_json("W002")["state"], "ready")

        ro1_again = self.cli("work", "reopen", "W001", "--reason", "合入后发现需补验", "--json", human=True)
        self.assertEqual(ro1_again.returncode, 0, ro1_again.stdout + ro1_again.stderr)
        ro1_json = json.loads(ro1_again.stdout)
        self.assertEqual(ro1_json["state"], "verify")
        self.assertTrue(ro1_json.get("applied"))
        self.assertEqual(ro1_json.get("reopenReason"), "合入后发现需补验")
        self.assertIn("已合入待结项", self.work_show_json("W001")["focus"])
        self.assertEqual(self.work_show_json("W002")["state"], "blocked")

        # 3d) Dropped item -> reopen restores to `ready` with reason recorded.
        self.assertEqual(self.cli("work", "add", "误放弃项", "--repo", repo, human=True).returncode, 0)
        self.assertEqual(
            self.cli("work", "drop", "W003", "--reason", "误判不需要", human=True).returncode,
            0,
        )
        self.assertEqual(self.work_show_json("W003")["closedKind"], "dropped")
        ro3 = self.cli("work", "reopen", "W003", "--reason", "确认仍需实施", human=True)
        self.assertEqual(ro3.returncode, 0, ro3.stdout + ro3.stderr)
        w3 = self.work_show_json("W003")
        self.assertEqual(w3["state"], "ready")
        self.assertEqual(w3.get("reopenReason"), "确认仍需实施")
        self.assertNotIn("closedKind", w3)
        self.assertNotIn("closeReason", w3)

    def test_4_apply_merge_on_merge_run_with_conflict_markers_preserves_source_conflict_and_blocks_downstream(self):
        repo = self.repo({"shared.txt": "base\n"})

        # W001 owns r1; W002 waits on work_applied:W001; W003 waits on run_applied:<r1>.
        self.assertEqual(self.cli("work", "add", "合并源工作项", "--repo", repo, human=True).returncode, 0)
        self.fake_pi([fixtures.answer("edited shared"), fixtures.SETTLED], pre="echo colleague > shared.txt")
        r1 = self.outcome(
            self.cli("run", "--worktree", "--workdir", repo, "--work", "W001", "--accept", "true", "edit shared")
        )
        self.assertEqual(
            self.cli("work", "add", "等源项合入下游", "--repo", repo, "--after-applied", "W001", human=True).returncode,
            0,
        )
        self.assertEqual(
            self.cli("work", "add", "等源run合入下游", "--repo", repo, "--after-applied", r1["run"], human=True).returncode,
            0,
        )

        # Build an integration merge run containing r1.
        m_res = self.cli("merge", r1["run"], "--json", cwd=repo)
        self.assertEqual(m_res.returncode, 0, m_res.stdout + m_res.stderr)
        merge_info = json.loads(m_res.stdout)
        merge_run_id = merge_info["mergeRun"]
        merge_run_dir = Path(r1["dir"]).parent / merge_run_id
        self.assertTrue((merge_run_dir / "merge-report.json").is_file())

        # Advance mainline on shared.txt so `apply --merge <merge_run>` writes conflict markers.
        (repo / "shared.txt").write_text("mainline\n", encoding="utf-8")
        self.git(repo, "add", "shared.txt")
        self.git(repo, "-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "mainline edit")

        ap = self.cli("apply", "--merge", "--keep", merge_run_id, cwd=repo, human=True)
        self.assertEqual(ap.returncode, 3, ap.stdout + ap.stderr)
        self.assertIn("APPLY FAILED（存在冲突标记）", ap.stdout)
        self.assertNotIn("已自动关闭工作项", ap.stdout)
        self.assertIn("合入中（有冲突）", ap.stdout)

        # `merge-report.json` MUST NOT be marked applied, and source run r1 MUST NOT get `.applied`.
        report = json.loads((merge_run_dir / "merge-report.json").read_text(encoding="utf-8"))
        self.assertFalse(report.get("applied", False), report)
        self.assertFalse((Path(r1["dir"]) / ".applied").exists())

        # Source work item W001 MUST stay in `attention` with `applyConflicts` intact and `applied` false.
        w1 = self.work_show_json("W001")
        self.assertEqual(w1["state"], "attention")
        self.assertFalse(w1.get("applied", False))
        self.assertEqual(w1.get("applyConflicts"), ["shared.txt"])
        self.assertIn("合入中（有冲突）", w1["focus"])

        # Both downstream items MUST remain blocked!
        self.assertEqual(self.work_show_json("W002")["state"], "blocked")
        self.assertEqual(self.work_show_json("W003")["state"], "blocked")

    def test_5_work_reopen_keeps_materialized_cleaned_and_replied_items_open(self):
        repo = self.repo({"m.txt": "v0\n", "n.txt": "v0\n"})

        # 5a) Materialized item via `work close <run>` + cleaned run -> `reopen` must NOT auto-reclose!
        self.fake_pi([fixtures.answer("done m"), fixtures.SETTLED], pre="echo v1 > m.txt")
        r_clean = self.outcome(
            self.cli("run", "--worktree", "--workdir", repo, "--accept", "true", "edit m")
        )
        cl = self.cli("work", "close", r_clean["run"], "--evidence", "误关物化项", "--json", human=True)
        self.assertEqual(cl.returncode, 0, cl.stdout + cl.stderr)
        wid_clean = json.loads(cl.stdout)["id"]
        self.assertEqual(self.work_show_json(wid_clean).get("origin"), "materialize")

        # Clean the run so `cleaned: true` is recorded on the materialized work item.
        self.assertEqual(self.cli("clean", "--force", r_clean["run"], cwd=repo, human=True).returncode, 0)

        ro_clean = self.cli("work", "reopen", wid_clean, "--reason", "已清理物化项误关重开", "--json", human=True)
        self.assertEqual(ro_clean.returncode, 0, ro_clean.stdout + ro_clean.stderr)
        ro_clean_json = json.loads(ro_clean.stdout)
        self.assertNotEqual(ro_clean_json["state"], "done")
        self.assertEqual(ro_clean_json["state"], "ready")
        self.assertEqual(ro_clean_json.get("reopenReason"), "已清理物化项误关重开")
        self.assertNotEqual(ro_clean_json.get("origin"), "materialize")
        # Subsequent read-only show must ALSO remain open (never silently re-closed on reconcile).
        self.assertEqual(self.work_show_json(wid_clean)["state"], "ready")

        # 5b) Materialized item via `work defer <run>` + replied run (auto-closed) -> `reopen` stays open!
        self.fake_pi([fixtures.answer("done n"), fixtures.SETTLED], pre="echo v1 > n.txt")
        r_rep = self.outcome(
            self.cli("run", "--worktree", "--workdir", repo, "--accept", "true", "edit n")
        )
        df = self.cli("work", "defer", r_rep["run"], "--reason", "稍后看", "--until", "4h", "--json", human=True)
        self.assertEqual(df.returncode, 0, df.stdout + df.stderr)
        wid_rep = json.loads(df.stdout)["id"]
        self.assertEqual(self.work_show_json(wid_rep).get("origin"), "materialize")

        # Reply auto-closes the materialized item (`closedKind: auto`, `replied -> <child>`).
        self.fake_pi([fixtures.answer("reworked n"), fixtures.SETTLED], pre="echo v2 > n.txt")
        _r_child = self.outcome(
            self.cli("reply", "--wait", r_rep["run"], "继续改", cwd=repo)
        )
        self.assertEqual(self.work_show_json(wid_rep)["state"], "done")

        ro_rep = self.cli("work", "reopen", wid_rep, "--reason", "已续作物化项重开追踪", "--json", human=True)
        self.assertEqual(ro_rep.returncode, 0, ro_rep.stdout + ro_rep.stderr)
        ro_rep_json = json.loads(ro_rep.stdout)
        self.assertNotEqual(ro_rep_json["state"], "done")
        self.assertEqual(ro_rep_json.get("reopenReason"), "已续作物化项重开追踪")
        self.assertNotEqual(self.work_show_json(wid_rep)["state"], "done")

    def test_6_archived_conflict_marked_run_does_not_satisfy_run_applied(self):
        repo = self.repo({"c.txt": "base\n"})
        self.fake_pi([fixtures.answer("edit c"), fixtures.SETTLED], pre="echo colleague > c.txt")
        r1 = self.outcome(
            self.cli("run", "--worktree", "--workdir", repo, "--accept", "true", "edit c")
        )
        (repo / "c.txt").write_text("mainline\n", encoding="utf-8")
        self.git(repo, "add", "c.txt")
        self.git(repo, "-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "mainline c")

        ap = self.cli("apply", "--merge", "--keep", r1["run"], cwd=repo, human=True)
        self.assertEqual(ap.returncode, 3, ap.stdout + ap.stderr)

        # Force-clean (preserving archive record which retains `.applied`, `meta["appliedAt"]`, and `summary["conflictMarkers"]`).
        cln = self.cli("clean", "--force", r1["run"], cwd=repo, human=True)
        self.assertEqual(cln.returncode, 0, cln.stdout + cln.stderr)
        self.assertFalse(Path(r1["dir"]).exists())

        # Downstream work item waiting on `run_applied:<r1>` MUST remain blocked even via archive!
        self.assertEqual(
            self.cli("work", "add", "等归档冲突run合入", "--repo", repo, "--after-applied", r1["run"], human=True).returncode,
            0,
        )
        self.assertEqual(self.work_show_json("W001")["state"], "blocked")


if __name__ == "__main__":
    unittest.main()
