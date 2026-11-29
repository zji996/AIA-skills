"""End-to-end CLI tests for controller-handling (`work claim`/`unclaim`),
deferred status display/counts, and reply auto-closing previous question rounds.
"""
import json
import subprocess
import unittest
from pathlib import Path

import test_delegate as fixtures


class DelegateControllerStatesTests(unittest.TestCase):
    setUp = fixtures.DelegateTests.setUp
    fake_pi = fixtures.DelegateTests.fake_pi
    cli = fixtures.DelegateTests.cli
    outcome = fixtures.DelegateTests.outcome
    repo = fixtures.DelegateTests.repo
    until = fixtures.DelegateTests.until

    def test_work_claim_unclaim_status_hook_and_apply_auto_clear(self):
        repo = self.repo({"a.txt": "v0\n"})
        self.fake_pi([fixtures.answer("updated a"), fixtures.SETTLED], pre="echo v1 > a.txt")
        r = self.outcome(
            self.cli("run", "--no-scout", "--worktree", "--workdir", repo, "--accept", "true", "edit a")
        )
        rid = r["run"]

        # Claim with default --until (2h)
        cl = self.cli("work", "claim", rid, "--note", "工作树跑真实评测", human=True)
        self.assertEqual(cl.returncode, 0, cl.stdout + cl.stderr)
        self.assertIn("主控处理中：工作树跑真实评测", cl.stdout)

        # `status` shows 主控处理中 and excludes from 待合入
        st = self.cli("status", human=True, cwd=repo)
        self.assertEqual(st.returncode, 0, st.stdout + st.stderr)
        self.assertIn("待合入 0", st.stdout)
        self.assertIn("处理中 1", st.stdout)
        self.assertIn("主控处理中：工作树跑真实评测（已 ", st.stdout)
        self.assertNotIn("卡在主控", st.stdout)

        # `work` table shows 主控处理中 and excludes from 需处理
        wk = self.cli("work", human=True, cwd=repo)
        self.assertEqual(wk.returncode, 0, wk.stdout + wk.stderr)
        self.assertIn("需处理 0", wk.stdout)
        self.assertIn("处理中 1", wk.stdout)
        self.assertIn("主控处理中：工作树跑真实评测", wk.stdout)

        # Stop hook does NOT nag on claimed run
        hk = self.cli("hook", "check", "--format", "json", "--cwd", str(repo), human=True)
        self.assertEqual(hk.returncode, 0, hk.stdout + hk.stderr)
        hk_doc = json.loads(hk.stdout)
        self.assertEqual(hk_doc.get("decision"), "allow", hk.stdout)

        # Manual `work unclaim` restores pending status
        uc = self.cli("work", "unclaim", rid, human=True)
        self.assertEqual(uc.returncode, 0, uc.stdout + uc.stderr)
        st_after = self.cli("status", human=True, cwd=repo)
        self.assertIn("待合入 1", st_after.stdout)

        # Re-claim, then `apply` automatically clears claim and closes work item
        self.assertEqual(
            self.cli("work", "claim", rid, "--note", "合入前复核", human=True).returncode,
            0,
        )
        ap = self.cli("apply", rid, human=True, cwd=repo)
        self.assertEqual(ap.returncode, 0, ap.stdout + ap.stderr)
        w1 = json.loads(self.cli("work", "show", "W001", "--json", human=True).stdout)
        self.assertEqual(w1["state"], "done")
        self.assertFalse(w1.get("claimNote"))

    def test_work_defer_shows_deferred_in_status_and_excludes_from_pending_apply(self):
        repo = self.repo({"b.txt": "v0\n"})
        self.fake_pi([fixtures.answer("updated b"), fixtures.SETTLED], pre="echo v1 > b.txt")
        r = self.outcome(
            self.cli("run", "--no-scout", "--worktree", "--workdir", repo, "--accept", "true", "edit b")
        )
        rid = r["run"]

        df = self.cli(
            "work", "defer", rid, "--reason", "等演练与所有者审阅", "--until", "4h", human=True
        )
        self.assertEqual(df.returncode, 0, df.stdout + df.stderr)

        st = self.cli("status", human=True, cwd=repo)
        self.assertEqual(st.returncode, 0, st.stdout + st.stderr)
        self.assertIn("待合入 0", st.stdout)
        self.assertIn("暂缓 1", st.stdout)
        self.assertIn("暂缓至 ", st.stdout)
        self.assertIn("等演练与所有者审阅", st.stdout)
        self.assertNotIn("卡在主控", st.stdout)

        st_json = self.cli("status", "--json", cwd=repo)
        lines = [json.loads(ln) for ln in st_json.stdout.splitlines() if ln.strip()]
        summary = next(x["statusSummary"] for x in lines if "statusSummary" in x)
        self.assertEqual(summary["pendingApply"], 0)
        self.assertEqual(summary["deferred"], 1)
        self.assertEqual(summary["controllerPending"], 0)

    def test_reply_auto_closes_materialized_question_work_item_and_clears_claim(self):
        repo = self.repo({"c.txt": "v0\n"})
        self.fake_pi([fixtures.answer("需要主控决定\n方案 A 还是方案 B？"), fixtures.SETTLED])
        r1 = self.outcome(
            self.cli("run", "--no-scout", "--worktree", "--workdir", repo, "--accept", "true", "edit c")
        )
        rid1 = r1["run"]
        self.assertTrue(r1.get("question"), r1)

        # Materialize W001 via claim on the questioning run
        self.assertEqual(
            self.cli("work", "claim", rid1, "--note", "比对首包差异", human=True).returncode,
            0,
        )

        # Reply opens round 2 -> W001 auto-closes with round 2 run id as evidence and clears claim
        self.fake_pi([fixtures.answer("done with A"), fixtures.SETTLED], pre="echo v1 > c.txt")
        r2 = self.outcome(self.cli("reply", "--wait", rid1, "选方案 A", cwd=repo))
        rid2 = r2["run"]

        w1 = json.loads(self.cli("work", "show", "W001", "--json", human=True).stdout)
        self.assertEqual(w1["state"], "done", w1)
        self.assertEqual(w1["closedKind"], "auto", w1)
        self.assertIn(rid2, w1.get("closeEvidence", ""), w1)
        self.assertFalse(w1.get("claimNote"))

    def test_work_help_documents_claim_and_unclaim(self):
        res = self.cli("work", "--help", human=True)
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertIn("claim", res.stdout)
        self.assertIn("unclaim", res.stdout)
        self.assertIn("apply", res.stdout)

    def test_work_table_pasteable_refs_and_prefix_close_defer_claim(self):
        repo = self.repo({"d.txt": "v0\n"})
        self.fake_pi([fixtures.answer("需要主控决定\n方案 A 还是方案 B？"), fixtures.SETTLED])
        r = self.outcome(
            self.cli(
                "run",
                "--no-scout",
                "--read-only",
                "--workdir",
                repo,
                "--name",
                "host-wrapper-english-long-name",
                "check wrapper",
            )
        )
        rid = r["run"]
        self.assertTrue(r.get("question"), r)

        # `delegate work` table renders full pasteable R:<ref> and runnable next command (no `…` in ref).
        wk = self.cli("work", human=True, cwd=repo)
        self.assertEqual(wk.returncode, 0, wk.stdout + wk.stderr)
        self.assertIn("R:host-wrapper-english-long-name", wk.stdout)
        self.assertIn("reply host-wrapper-english-long-name", wk.stdout)
        self.assertNotIn("host-wrapper-eng…", wk.stdout)
        self.assertNotIn("reply host-wrapper-e…", wk.stdout)

        # Unique prefix works with `work claim`, `work defer`, and `work close`.
        prefix = "host-wrapper-english-lo"
        cl = self.cli("work", "claim", prefix, "--note", "核对中", human=True, cwd=repo)
        self.assertEqual(cl.returncode, 0, cl.stdout + cl.stderr)
        df = self.cli(
            "work", "defer", f"R:{prefix}", "--reason", "稍后处理", "--until", "2h", human=True, cwd=repo
        )
        self.assertEqual(df.returncode, 0, df.stdout + df.stderr)
        # Closing materialized W001 via `W001` ID (as well as prefix) resolves question across
        # `work`, `status`, `snapshot`, and Stop hook.
        closed = self.cli(
            "work", "close", "W001", "--evidence", "已按方案 A 处理", human=True, cwd=repo
        )
        self.assertEqual(closed.returncode, 0, closed.stdout + closed.stderr)

        hk_w1 = json.loads(
            self.cli("hook", "check", "--format", "json", "--cwd", str(repo), human=True).stdout
        )
        self.assertEqual(hk_w1.get("decision"), "allow", hk_w1)
        st_w1_lines = [
            json.loads(ln)
            for ln in self.cli("status", "--json", cwd=repo).stdout.splitlines()
            if ln.strip()
        ]
        st_w1_sum = next(x["statusSummary"] for x in st_w1_lines if "statusSummary" in x)
        self.assertEqual(st_w1_sum["pendingQuestion"], 0, st_w1_sum)

        # Ephemeral run close directly without prior work item also resolves question everywhere.
        self.fake_pi([fixtures.answer("需要主控决定\n确认删除吗？"), fixtures.SETTLED])
        r2 = self.outcome(
            self.cli(
                "run",
                "--no-scout",
                "--read-only",
                "--workdir",
                repo,
                "--name",
                "ephemeral-direct-close-target",
                "check second",
            )
        )
        self.assertTrue(r2.get("question"), r2)
        c2 = self.cli(
            "work",
            "close",
            "R:ephemeral-direct-close",
            "--evidence",
            "已人工确认",
            human=True,
            cwd=repo,
        )
        self.assertEqual(c2.returncode, 0, c2.stdout + c2.stderr)
        wk_after = self.cli("work", human=True, cwd=repo)
        self.assertNotIn("ephemeral-direct-close-target", wk_after.stdout)

        hk_after = json.loads(
            self.cli("hook", "check", "--format", "json", "--cwd", str(repo), human=True).stdout
        )
        self.assertEqual(hk_after.get("decision"), "allow", hk_after)
        st_after_human = self.cli("status", human=True, cwd=repo)
        self.assertIn("待回答 0", st_after_human.stdout)
        self.assertNotIn("卡在主控", st_after_human.stdout)
        st_after_lines = [
            json.loads(ln)
            for ln in self.cli("status", "--json", cwd=repo).stdout.splitlines()
            if ln.strip()
        ]
        st_after_sum = next(x["statusSummary"] for x in st_after_lines if "statusSummary" in x)
        self.assertEqual(st_after_sum["pendingQuestion"], 0, st_after_sum)
        snap = json.loads(self.cli("snapshot", "--json", "--repo", str(repo)).stdout)
        closed_runs = [
            run
            for grp in snap.get("repos", [])
            for run in grp.get("runs", [])
            if run.get("run") in (rid, r2["run"])
        ]
        self.assertEqual(len(closed_runs), 2, closed_runs)
        for cr in closed_runs:
            self.assertFalse(cr.get("question"), cr)
            self.assertTrue(cr.get("workClosedAt"), cr)

    def test_scout_first_full_name_not_truncated(self):
        self.env.pop("DELEGATE_SCOUT_FIRST", None)
        repo = self.repo({"e.txt": "v0\n"})
        # Attempt 1 = scout (read-only), Attempt 2 = writer (edits e.txt).
        self.fake_pi(
            [fixtures.answer("### 改动位置\n- `e.txt` (L1)：更新内容。\n"), fixtures.SETTLED],
            [fixtures.answer("updated e.txt"), fixtures.SETTLED],
            pre='if [ -f "$DELEGATE_RUN_DIR/scout-map.md" ]; then echo v1 > e.txt; fi',
        )
        res = self.cli(
            "start",
            "--worktree",
            "--workdir",
            repo,
            "--name",
            "host-wrapper-english",
            "--accept",
            "true",
            "update e.txt with full scout name",
        )
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        started = json.loads(res.stdout.splitlines()[0])
        scout_id = started.get("scoutRun") or ""
        self.assertTrue(scout_id, f"expected scoutRun in start status: {started}")
        self.assertTrue(
            scout_id.endswith("-探路-host-wrapper-english"),
            f"scout run name must not be truncated: {scout_id}",
        )
        w = self.cli("wait", started["run"], cwd=repo)
        self.assertEqual(w.returncode, 0, w.stdout + w.stderr)
        # Adopted scout must NOT show up as attention/question in `delegate work`.
        wk = self.cli("work", human=True, cwd=repo)
        self.assertNotIn("探路-host-wrapper-english", wk.stdout)

    def test_readonly_scout_checklist_not_question_and_deferred_question_silences_hook(self):
        repo = self.repo({"f.txt": "v0\n"})
        scout_report = (
            "### 结论\n\n完成只读侦察。\n\n### 未核实项\n\n"
            "1. 未运行集成测试。\n"
            "2. **3 个仅测试调用的业务方法需主控确认去留**：foo/bar/baz 仅在单测调用。\n"
        )
        self.fake_pi([fixtures.answer(scout_report), fixtures.SETTLED])
        r_clean = self.outcome(
            self.cli(
                "run",
                "--no-scout",
                "--read-only",
                "--workdir",
                repo,
                "--name",
                "cleanup-scout-crates-control-plane",
                "audit crates/control-plane",
            )
        )
        self.assertFalse(r_clean.get("question"), f"declarative checklist must not be question: {r_clean}")

        # Now test an explicit question run deferred via `work defer` -> Stop hook must allow.
        self.fake_pi([fixtures.answer("需要主控决定\n是否删除 foo 方法？"), fixtures.SETTLED])
        r_q = self.outcome(
            self.cli(
                "run",
                "--no-scout",
                "--read-only",
                "--workdir",
                repo,
                "--name",
                "real-question-to-defer",
                "ask real question",
            )
        )
        self.assertTrue(r_q.get("question"), r_q)
        rid_q = r_q["run"]
        # Before defer: Stop hook blocks on the question
        hk_before = json.loads(
            self.cli("hook", "check", "--format", "json", "--cwd", str(repo), human=True).stdout
        )
        self.assertEqual(hk_before.get("decision"), "block", hk_before)

        # Defer the question run -> Stop hook must now allow!
        df = self.cli(
            "work", "defer", rid_q, "--reason", "稍后一起拍板", "--until", "2h", human=True, cwd=repo
        )
        self.assertEqual(df.returncode, 0, df.stdout + df.stderr)
        hk_after = json.loads(
            self.cli("hook", "check", "--format", "json", "--cwd", str(repo), human=True).stdout
        )
        self.assertEqual(hk_after.get("decision"), "allow", hk_after)

    def test_multi_run_work_item_claim_defer_excludes_stopped_and_read_readonly(self):
        repo = self.repo({"g.txt": "v0\n"})
        w_add = json.loads(
            self.cli("work", "add", "multi-run-item", "--class", "feat", "--json", cwd=repo).stdout
        )
        wid = w_add["id"]

        # 1) Read-only run attached to W001, then read via `delegate result` -> non-actionable.
        self.fake_pi([fixtures.answer("只读调查完成。"), fixtures.SETTLED])
        r_ro = self.outcome(
            self.cli(
                "run", "--no-scout", "--read-only", "--workdir", repo, "--work", wid, "scout g"
            )
        )
        self.assertEqual(self.cli("result", r_ro["run"], cwd=repo, human=True).returncode, 0)

        # 2) Stopped run attached to W001 -> non-actionable.
        self.fake_pi([fixtures.answer("slow"), fixtures.SETTLED], pre="sleep 30")
        st_start = self.cli(
            "start", "--no-scout", "--read-only", "--workdir", repo, "--work", wid, "will stop"
        )
        self.assertEqual(st_start.returncode, 0, st_start.stderr)
        r_stop_id = json.loads(st_start.stdout.splitlines()[0])["run"]
        self.assertEqual(self.cli("stop", r_stop_id, cwd=repo, human=True).returncode, 0)

        # 3) Actionable delivered write run attached to W001.
        self.fake_pi([fixtures.answer("updated g"), fixtures.SETTLED], pre="echo v1 > g.txt")
        r_write = self.outcome(
            self.cli(
                "run",
                "--no-scout",
                "--worktree",
                "--workdir",
                repo,
                "--work",
                wid,
                "--accept",
                "true",
                "edit g",
            )
        )

        # Claim W001: only the 1 actionable write run counts as `claimed`, NOT the stopped/read runs.
        self.assertEqual(
            self.cli("work", "claim", wid, "--note", "真机复核", human=True, cwd=repo).returncode,
            0,
        )
        st_cl_lines = [
            json.loads(ln)
            for ln in self.cli("status", "--json", cwd=repo).stdout.splitlines()
            if ln.strip()
        ]
        st_cl_sum = next(x["statusSummary"] for x in st_cl_lines if "statusSummary" in x)
        st_cl_runs = [x["run"] for x in st_cl_lines if "run" in x]
        self.assertEqual(st_cl_sum["claimed"], 1, st_cl_sum)
        self.assertEqual(st_cl_runs, [r_write["run"]], st_cl_runs)

        # Defer W001: only the 1 actionable write run counts as `deferred`.
        self.assertEqual(
            self.cli(
                "work", "defer", wid, "--reason", "等审阅", "--until", "2h", human=True, cwd=repo
            ).returncode,
            0,
        )
        st_df_lines = [
            json.loads(ln)
            for ln in self.cli("status", "--json", cwd=repo).stdout.splitlines()
            if ln.strip()
        ]
        st_df_sum = next(x["statusSummary"] for x in st_df_lines if "statusSummary" in x)
        st_df_runs = [x["run"] for x in st_df_lines if "run" in x]
        self.assertEqual(st_df_sum["deferred"], 1, st_df_sum)
        self.assertEqual(st_df_sum["pendingApply"], 0, st_df_sum)
        self.assertEqual(st_df_runs, [r_write["run"]], st_df_runs)

    def test_cross_repo_same_slug_uses_full_run_id_in_work_table(self):
        # Unset DELEGATE_RUNS so repo1 and repo2 use distinct per-repo runs directories.
        self.env.pop("DELEGATE_RUNS", None)
        repo1 = Path(self.repo({"x.txt": "1\n"}))
        repo2 = self.work / "repo2"
        repo2.mkdir()
        git2 = ["git", "-C", str(repo2), "-c", "user.name=Test", "-c", "user.email=test@example.com"]
        subprocess.run(git2[:3] + ["init", "-q"], check=True)
        (repo2 / "y.txt").write_text("2\n", encoding="utf-8")
        subprocess.run(git2 + ["add", "-A"], check=True)
        subprocess.run(git2 + ["commit", "-qm", "init"], check=True)

        # Two separate repos each run a questioning task with the exact same slug.
        slug = "shared-cross-repo-slug"
        self.fake_pi([fixtures.answer("需要主控决定\n选方案 1 还是 2？"), fixtures.SETTLED])
        r1 = self.outcome(
            self.cli(
                "run",
                "--no-scout",
                "--read-only",
                "--workdir",
                str(repo1),
                "--name",
                slug,
                "q1",
                cwd=str(repo1),
            )
        )
        # Give r1 an earlier timestamp (zero-sleep) so r1 and r2 have distinct full IDs but the
        # exact same trailing slug across two separate repositories.
        r1_old_dir = Path(r1["dir"])
        r1_id = f"20261129-100000-{slug}"
        r1_new_dir = r1_old_dir.parent / r1_id
        r1_old_dir.rename(r1_new_dir)
        meta1_path = r1_new_dir / "meta.json"
        meta1 = json.loads(meta1_path.read_text(encoding="utf-8"))
        meta1["run"] = r1_id
        meta1_path.write_text(json.dumps(meta1), encoding="utf-8")

        self.fake_pi([fixtures.answer("需要主控决定\n选方案 A 还是 B？"), fixtures.SETTLED])
        r2 = self.outcome(
            self.cli(
                "run",
                "--no-scout",
                "--read-only",
                "--workdir",
                str(repo2),
                "--name",
                slug,
                "q2",
                cwd=str(repo2),
            )
        )
        r2_id = r2["run"]
        # Verify they genuinely live in two different runs directories with distinct full IDs.
        self.assertNotEqual(r1_new_dir.parent, Path(r2["dir"]).parent)
        self.assertNotEqual(r1_id, r2_id)

        # `delegate work` must disambiguate across repos by printing full run IDs, not `R:<slug>`.
        wk = self.cli("work", human=True, cwd=str(repo1))
        self.assertEqual(wk.returncode, 0, wk.stdout + wk.stderr)
        self.assertIn(f"R:{r1_id}", wk.stdout)
        self.assertIn(f"R:{r2_id}", wk.stdout)
        self.assertNotIn(f"[R:{slug}]", wk.stdout)

        # Pasting the exact printed reference into `work close` works cleanly without ambiguity.
        c1 = self.cli(
            "work", "close", f"R:{r1_id}", "--evidence", "选方案 1", human=True, cwd=str(repo1)
        )
        self.assertEqual(c1.returncode, 0, c1.stdout + c1.stderr)


if __name__ == "__main__":
    unittest.main()
