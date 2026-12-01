"""End-to-end tests for owner desk overhaul:
1. `delegate work ask` positional parsing, typo rejection, auto-title without ask==title self-lock,
   `work wait <Qxx> --rec/--ask/--title` updates, and unknown subcommand close/drop hints.
2. `--blocks` atomic transaction (multi-target comma/repeated, clearing deferred -> blocked,
   atomic rejection on missing/done/owner targets, same-repo duplicate stderr-only notice with
   pure JSON stdout, close unlocks / drop keeps blocked).
3. `work defer` guardrail across all 3 branches (`Wxx`, `run_only`, materialized `Wxxx`),
   existing Qxx guidance, pure JSON stdout, zero false positives for engineering reasons or
   items already waiting on an open `owner:Qxx`.
4. Stop hook deadlock-free loop: open Qxx never blocks; read unmerged write run linked to Wxx
   blocked via `work ask --blocks Wxx` is exempted from Stop hook and `controllerPending`;
   unread delivery and questions are NOT exempted; `work close Qxx` immediately restores blocking.
5. End-to-end visibility, zero noise at 0 (including direction-only and deferred-only), sorting,
   wait age, blocking downstream, `缺建议` backfill command, close/drop dual commands across
   `status`, `work` L0, `work --owner`, `work show`, `board --resume`, and `apply` sole-owner gate hint.
"""
import json
import subprocess
import sys
import time
import unittest
from pathlib import Path

import test_delegate as fixtures

ROOT = Path(__file__).resolve().parent.parent
STOP_HOOK = ROOT / "skills/delegate/hooks/claude-code-stop.py"


def iso_ago(seconds: int) -> str:
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(int(time.time()) - seconds))


class DelegateOwnerDeskTests(unittest.TestCase):
    setUp = fixtures.DelegateTests.setUp
    fake_pi = fixtures.DelegateTests.fake_pi
    cli = fixtures.DelegateTests.cli
    outcome = fixtures.DelegateTests.outcome
    repo = fixtures.DelegateTests.repo
    until = fixtures.DelegateTests.until

    def state_dir(self) -> Path:
        return Path(self.env["XDG_STATE_HOME"]) / "delegate"

    def read_work_items(self) -> list[dict]:
        p = self.state_dir() / "work.jsonl"
        if not p.is_file():
            return []
        return [json.loads(ln) for ln in p.read_text(encoding="utf-8").splitlines() if ln.strip()]

    def write_work_jsonl(self, items: list[dict]) -> None:
        sdir = self.state_dir()
        sdir.mkdir(parents=True, exist_ok=True)
        (sdir / "work.jsonl").write_text(
            "".join(json.dumps(it, ensure_ascii=False) + "\n" for it in items),
            encoding="utf-8",
        )

    def run_stop_hook(self, payload: dict, env: dict | None = None):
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

    def test_work_ask_parsing_auto_title_wait_updates_and_unknown_subcommand_hints(self):
        repo = self.repo({"a.txt": "v0\n"})

        # 1 positional arg defaults to `nod`, short ask (<=60 chars) derives title without self-lock
        r1 = self.cli(
            "work", "ask", "是否允许强制推送 main 分支？",
            "--repo", repo,
            "--rec", "建议允许，已全绿",
            "--if-undecided", "发版顺延",
            "--cost", "2 分钟",
            "--json",
            human=True,
        )
        self.assertEqual(r1.returncode, 0, r1.stdout + r1.stderr)
        q1 = json.loads(r1.stdout)
        self.assertTrue(q1["id"].startswith("Q"))
        self.assertEqual(q1["owner"]["kind"], "nod")
        self.assertEqual(q1["owner"]["ask"], "是否允许强制推送 main 分支？")
        self.assertEqual(q1["title"], "是否允许强制推送 main 分支？")

        # `work wait Qxx` updates --rec and --ask on an auto-titled Qxx without ask==title error,
        # syncing title when title was derived from old ask.
        upd_rec = self.cli(
            "work", "wait", q1["id"],
            "--rec", "建议先打 tag 再推",
            "--json",
            human=True,
        )
        self.assertEqual(upd_rec.returncode, 0, upd_rec.stdout + upd_rec.stderr)
        q1_rec = json.loads(upd_rec.stdout)
        self.assertEqual(q1_rec["owner"]["recommendation"], "建议先打 tag 再推")

        upd_ask = self.cli(
            "work", "wait", q1["id"],
            "--ask", "是否允许今天 18:00 推送并打 tag？",
            "--json",
            human=True,
        )
        self.assertEqual(upd_ask.returncode, 0, upd_ask.stdout + upd_ask.stderr)
        q1_ask = json.loads(upd_ask.stdout)
        self.assertEqual(q1_ask["owner"]["ask"], "是否允许今天 18:00 推送并打 tag？")
        self.assertEqual(q1_ask["title"], "是否允许今天 18:00 推送并打 tag？")

        # `work wait Qxx --title` updates title explicitly
        upd_title = self.cli(
            "work", "wait", q1["id"],
            "--title", "发版推送审批",
            "--json",
            human=True,
        )
        self.assertEqual(upd_title.returncode, 0, upd_title.stdout + upd_title.stderr)
        self.assertEqual(json.loads(upd_title.stdout)["title"], "发版推送审批")

        # Explicit --title equal to ask is rejected
        bad_same = self.cli(
            "work", "ask", "nod", "是否清理旧缓存？",
            "--title", "是否清理旧缓存？",
            "--rec", "建议删",
            "--if-undecided", "占盘",
            "--cost", "1m",
            "--repo", repo,
            human=True,
        )
        self.assertNotEqual(bad_same.returncode, 0)
        self.assertIn("不能直接等于标题", bad_same.stderr)

        # 2 positional args: valid act / card / direction (direction exempts rec/if-undecided/cost)
        r_act = self.cli(
            "work", "ask", "act", "请把签名证书放到交接目录",
            "--repo", repo,
            "--rec", "请导出 p12",
            "--if-undecided", "无法签名",
            "--cost", "5m",
            human=True,
        )
        self.assertEqual(r_act.returncode, 0, r_act.stdout + r_act.stderr)
        self.assertIn("delegate work close", r_act.stdout)
        self.assertIn("delegate work drop", r_act.stdout)

        r_dir = self.cli("work", "ask", "direction", "后续是否需要支持 Windows 构建？", "--repo", repo, "--json", human=True)
        self.assertEqual(r_dir.returncode, 0, r_dir.stdout + r_dir.stderr)
        d1 = json.loads(r_dir.stdout)
        self.assertTrue(d1["id"].startswith("D"))
        self.assertEqual(d1["owner"]["kind"], "direction")

        # 2 positional args with typo `actt` rejected with close suggestion `act`
        typo = self.cli(
            "work", "ask", "actt", "请传证书",
            "--rec", "a", "--if-undecided", "b", "--cost", "c",
            human=True,
        )
        self.assertNotEqual(typo.returncode, 0)
        self.assertIn("act", typo.stderr)

        # 1 positional arg equal to kind word rejected (missing question)
        only_kind = self.cli("work", "ask", "nod", "--rec", "a", "--if-undecided", "b", "--cost", "c", human=True)
        self.assertNotEqual(only_kind.returncode, 0)
        self.assertIn("缺少 <具体问句>", only_kind.stderr)

        # >2 positional args rejected
        too_many = self.cli("work", "ask", "nod", "词一", "词二", "--rec", "a", "--if-undecided", "b", "--cost", "c", human=True)
        self.assertNotEqual(too_many.returncode, 0)
        self.assertIn("引号", too_many.stderr)

        # Conflicting --kind + 2nd positional kind rejected
        conflict_kind = self.cli(
            "work", "ask", "act", "请操作", "--kind", "nod",
            "--rec", "a", "--if-undecided", "b", "--cost", "c",
            human=True,
        )
        self.assertNotEqual(conflict_kind.returncode, 0)
        self.assertIn("冲突", conflict_kind.stderr)

        # Unknown subcommands answer|decide|approve|reject guide to close/drop while keeping prefix
        for sub in ("answer", "decide", "approve", "reject"):
            res = self.cli("work", sub, q1["id"], human=True)
            self.assertNotEqual(res.returncode, 0)
            self.assertIn(f"unknown work subcommand: '{sub}'", res.stderr)
            self.assertIn("delegate work close", res.stderr)
            self.assertIn("delegate work drop", res.stderr)

    def test_work_ask_blocks_atomicity_defer_clearing_dedup_and_close_drop(self):
        repo = self.repo({"a.txt": "v0\n"})
        w1 = json.loads(self.cli("work", "add", "任务一", "--repo", repo, "--json", human=True).stdout)
        w2 = json.loads(self.cli("work", "add", "任务二", "--repo", repo, "--json", human=True).stdout)
        w3 = json.loads(self.cli("work", "add", "已关任务", "--repo", repo, "--json", human=True).stdout)
        self.assertEqual(
            self.cli("work", "close", w3["id"], "--evidence", "done", human=True).returncode, 0
        )

        # Defer w1 first; --blocks must clear defer_* and move it to blocked
        d_res = self.cli(
            "work", "defer", w1["id"],
            "--reason", "等窗口期", "--until", "24h",
            human=True,
        )
        self.assertEqual(d_res.returncode, 0, d_res.stderr)

        # Atomic rejection: missing target W999 or done target w3 leaves NO half-written Q item
        count_before = len(self.read_work_items())
        for bad_target in (f"{w1['id']},W999", w3["id"]):
            fail = self.cli(
                "work", "ask", "nod", "是否继续部署？",
                "--repo", repo,
                "--rec", "建议继续",
                "--if-undecided", "暂停",
                "--cost", "5m",
                "--blocks", bad_target,
                human=True,
            )
            self.assertNotEqual(fail.returncode, 0)
            self.assertEqual(len(self.read_work_items()), count_before)

        # Multi-target --blocks (comma + repeated flag) atomically creates Q and clears defer on w1
        ok = self.cli(
            "work", "ask", "nod", "是否批准删除旧接口并上线新版？",
            "--repo", repo,
            "--rec", "建议删除旧接口",
            "--if-undecided", "维持双版本成本",
            "--cost", "10m",
            "--blocks", f"{w1['id']},{w2['id']}",
            "--blocks", w2["id"],
            "--json",
            human=True,
        )
        self.assertEqual(ok.returncode, 0, ok.stdout + ok.stderr)
        q_obj = json.loads(ok.stdout)
        qid = q_obj["id"]
        self.assertEqual(q_obj["blocking"], [w1["id"], w2["id"]])

        # Verify owner target rejected atomically
        owner_target_fail = self.cli(
            "work", "ask", "nod", "套娃阻塞测试？",
            "--repo", repo,
            "--rec", "无", "--if-undecided", "无", "--cost", "1m",
            "--blocks", qid,
            human=True,
        )
        self.assertNotEqual(owner_target_fail.returncode, 0)

        items_by_id = {it["id"]: it for it in self.read_work_items()}
        self.assertEqual(items_by_id[w1["id"]]["state"], "blocked")
        self.assertIn(f"owner:{qid}", items_by_id[w1["id"]]["waitOn"])
        self.assertEqual(items_by_id[w1["id"]].get("deferUntil", ""), "")
        self.assertEqual(items_by_id[w1["id"]].get("deferReason", ""), "")
        self.assertEqual(items_by_id[w2["id"]]["state"], "blocked")
        self.assertIn(f"owner:{qid}", items_by_id[w2["id"]]["waitOn"])

        # Same-repo duplicate detection: stderr-only hint, pure single-line JSON on stdout
        dup = self.cli(
            "work", "ask", "nod", "是否批准删除旧接口并上线新版本？",
            "--repo", repo,
            "--rec", "建议删除",
            "--if-undecided", "继续双版本",
            "--cost", "10m",
            "--blocks", w1["id"],
            "--json",
            human=True,
        )
        self.assertEqual(dup.returncode, 0, dup.stdout + dup.stderr)
        dup_obj = json.loads(dup.stdout)  # stdout must remain valid pure JSON
        self.assertIn(qid, dup.stderr)

        # Drop dup_obj -> w1 remains blocked; close qid -> w2 becomes ready (w1 still blocked on dropped dup_obj)
        self.assertEqual(
            self.cli("work", "drop", dup_obj["id"], "--reason", "重复项", human=True).returncode, 0
        )
        items_after_drop = {it["id"]: it for it in self.read_work_items()}
        self.assertEqual(items_after_drop[w1["id"]]["state"], "blocked")

        self.assertEqual(
            self.cli("work", "close", qid, "--evidence", "所有者：批准", human=True).returncode, 0
        )
        items_after_close = {it["id"]: it for it in self.read_work_items()}
        self.assertEqual(items_after_close[w2["id"]]["state"], "ready")
        self.assertEqual(items_after_close[w1["id"]]["state"], "blocked")

    def test_work_defer_guardrail_all_three_branches_and_zero_false_positives(self):
        repo = self.repo({"a.txt": "v0\n", "b.txt": "v0\n"})
        self.fake_pi([fixtures.answer("done"), fixtures.SETTLED], pre="echo v1 > a.txt")

        # Branch 1: Wxx without owner wait + owner keyword -> stderr guardrail, exit 0, pure JSON
        w1 = json.loads(self.cli("work", "add", "上线开关", "--repo", repo, "--json", human=True).stdout)
        d1 = self.cli(
            "work", "defer", w1["id"],
            "--reason", "等所有者批准 push",
            "--until", "4h",
            "--json",
            human=True,
        )
        self.assertEqual(d1.returncode, 0, d1.stdout + d1.stderr)
        self.assertEqual(json.loads(d1.stdout)["id"], w1["id"])
        self.assertIn("delegate work ask nod", d1.stderr)
        self.assertIn(f"--blocks {w1['id']}", d1.stderr)

        # Engineering reasons ("确认后", "同意") must NOT trigger false positives
        d_eng = self.cli(
            "work", "defer", w1["id"],
            "--reason", "等上游接口确认后联调，同事已同意拆分方案",
            "--until", "4h",
            human=True,
        )
        self.assertEqual(d_eng.returncode, 0, d_eng.stdout + d_eng.stderr)
        self.assertNotIn("delegate work ask", d_eng.stderr)

        # Create an open Qxx in same repo -> guardrail now prefers existing Qxx `--wait-owner`
        q_open = json.loads(
            self.cli(
                "work", "ask", "nod", "是否批准对外推送？",
                "--repo", repo,
                "--rec", "建议推", "--if-undecided", "延后", "--cost", "2m",
                "--json", human=True,
            ).stdout
        )
        d1_with_q = self.cli(
            "work", "defer", w1["id"],
            "--reason", "待拍板是否推送",
            "--until", "4h",
            human=True,
        )
        self.assertEqual(d1_with_q.returncode, 0)
        self.assertIn(f"delegate work wait {w1['id']} --wait-owner {q_open['id']}", d1_with_q.stderr)

        # Wxx already waiting on open owner:Qxx -> zero warning
        w_linked = json.loads(self.cli("work", "add", "已挂拍板任务", "--repo", repo, "--wait-owner", q_open["id"], "--json", human=True).stdout)
        d_linked = self.cli(
            "work", "defer", w_linked["id"],
            "--reason", "等所有者批准",
            "--until", "4h",
            human=True,
        )
        self.assertEqual(d_linked.returncode, 0)
        self.assertNotIn("delegate work ask", d_linked.stderr)
        self.assertNotIn("--wait-owner", d_linked.stderr)

        # Branch 2: run_only (run attached to a manual work item -> deferring run only writes run_defers)
        w_manual = json.loads(self.cli("work", "add", "手动卡片", "--repo", repo, "--json", human=True).stdout)
        s_manual = self.cli("start", "--worktree", "--work", w_manual["id"], "改 a.txt", cwd=repo)
        self.assertEqual(s_manual.returncode, 0, s_manual.stdout + s_manual.stderr)
        rid_manual = json.loads(s_manual.stdout)["run"]
        self.cli("wait", rid_manual, cwd=repo)

        d_run_only = self.cli(
            "work", "defer", rid_manual,
            "--reason", "等用户决定是否合入",
            "--until", "4h",
            "--json",
            cwd=repo,
            human=True,
        )
        self.assertEqual(d_run_only.returncode, 0, d_run_only.stdout + d_run_only.stderr)
        d_ro_json = json.loads(d_run_only.stdout)
        self.assertTrue(d_ro_json.get("runOnly"))
        self.assertIn("delegate work ask nod", d_run_only.stderr)
        self.assertIn(f"--blocks {w_manual['id']}", d_run_only.stderr)

        # Branch 3: bare unattached run -> materializes new Wxxx and still triggers guardrail
        s_bare = self.cli("start", "--worktree", "--no-card", "改 a.txt 裸任务", cwd=repo)
        self.assertEqual(s_bare.returncode, 0, s_bare.stdout + s_bare.stderr)
        rid_bare = json.loads(s_bare.stdout)["run"]
        self.cli("wait", rid_bare, cwd=repo)

        d_mat = self.cli(
            "work", "defer", rid_bare,
            "--reason", "等待人工确认再合入",
            "--until", "4h",
            "--json",
            cwd=repo,
            human=True,
        )
        self.assertEqual(d_mat.returncode, 0, d_mat.stdout + d_mat.stderr)
        d_mat_json = json.loads(d_mat.stdout)
        self.assertIn("delegate work ask nod", d_mat.stderr)
        self.assertIn(f"--blocks {d_mat_json['id']}", d_mat.stderr)

    def test_stop_hook_owner_blocked_write_chain_no_deadlock_and_restores_on_close(self):
        repo = self.repo({"a.txt": "v0\n"})
        self.fake_pi([fixtures.answer("done"), fixtures.SETTLED], pre="echo v1 > a.txt")
        caller = "sess-owner-desk-hook"
        self.env["DELEGATE_CALLER"] = caller

        # Start a write task with --accept bound to card W001, wait so it delivers and is read (`resultReadAt` set)
        s = self.cli("start", "--worktree", "--accept", "true", "--card", "破坏性迁移", "改 a.txt", cwd=repo)
        self.assertEqual(s.returncode, 0, s.stdout + s.stderr)
        s_obj = json.loads(s.stdout)
        rid = s_obj["run"]
        wid = s_obj["workId"]
        self.assertEqual(self.cli("wait", rid, cwd=repo).returncode, 0)

        # Before blocking on owner:Qxx, Stop hook MUST block on unmerged write run!
        blocked_before = self.run_stop_hook(
            {"session_id": caller, "cwd": str(repo), "stop_hook_active": False},
        )
        self.assertIsNotNone(blocked_before, "unmerged write run should block before work ask --blocks")
        self.assertEqual(blocked_before.get("decision"), "block")

        # Now controller registers owner question blocking W001
        ask_res = self.cli(
            "work", "ask", "nod", "迁移改动已就绪，是否允许合入？",
            "--repo", repo,
            "--rec", "建议合入",
            "--if-undecided", "保持未合入状态",
            "--cost", "2m",
            "--blocks", wid,
            "--json",
            cwd=repo,
            human=True,
        )
        self.assertEqual(ask_res.returncode, 0, ask_res.stdout + ask_res.stderr)
        qid = json.loads(ask_res.stdout)["id"]

        # While Q01 is open: Stop hook MUST allow turn end (no deadlock!), and open Q01 itself never blocks.
        allowed = self.run_stop_hook(
            {"session_id": caller, "cwd": str(repo), "stop_hook_active": False},
        )
        self.assertIsNone(allowed, f"expected Stop hook to pass while owner:{qid} is open, got {allowed}")

        # `status --json` controllerPending must be 0 and ownerPending must be 1
        st_json = self.cli("status", "--json", cwd=repo)
        self.assertEqual(st_json.returncode, 0, st_json.stderr)
        st_summary = next(
            json.loads(ln)["statusSummary"]
            for ln in st_json.stdout.splitlines()
            if ln.strip() and "statusSummary" in json.loads(ln)
        )
        self.assertEqual(st_summary["controllerPending"], 0)
        self.assertEqual(st_summary["ownerPending"], 1)

        # Once owner approves and controller closes Q01 -> Stop hook IMMEDIATELY resumes blocking unmerged run!
        close_res = self.cli("work", "close", qid, "--evidence", "所有者：批准合入", cwd=repo, human=True)
        self.assertEqual(close_res.returncode, 0, close_res.stdout + close_res.stderr)

        blocked_after = self.run_stop_hook(
            {"session_id": caller, "cwd": str(repo), "stop_hook_active": False},
        )
        self.assertIsNotNone(blocked_after, "closing Q01 must immediately restore Stop hook unmerged guard")
        self.assertEqual(blocked_after.get("decision"), "block")

    def test_visibility_zero_noise_sorting_owner_list_status_board_and_apply_gate_hint(self):
        repo = self.repo({"a.txt": "v0\n"})
        self.fake_pi([fixtures.answer("done"), fixtures.SETTLED], pre="echo v1 > a.txt")

        # 1) Zero noise when ownerPending == 0 (even with direction D001 and deferred Q01)
        self.write_work_jsonl([
            {
                "id": "D001",
                "title": "方向项",
                "repo": str(repo),
                "state": "active",
                "owner": {"kind": "direction", "ask": "是否重写协议？"},
                "createdAt": iso_ago(3600),
                "updatedAt": iso_ago(3600),
                "stateSince": iso_ago(3600),
            },
            {
                "id": "Q01",
                "title": "暂缓拍板",
                "repo": str(repo),
                "state": "deferred",
                "deferReason": "下周再定",
                "deferUntil": "2099-01-01T00:00:00Z",
                "owner": {"kind": "nod", "ask": "下周发版吗？", "recommendation": "建议", "ifUndecided": "延后", "cost": "5m"},
                "createdAt": iso_ago(3600),
                "updatedAt": iso_ago(3600),
                "stateSince": iso_ago(3600),
            },
        ])
        st_zero = self.cli("status", cwd=repo, human=True)
        self.assertEqual(st_zero.returncode, 0, st_zero.stderr)
        self.assertNotIn("待拍板", st_zero.stdout)

        st_zero_j = self.cli("status", "--json", cwd=repo)
        z_sum = next(
            json.loads(ln)["statusSummary"]
            for ln in st_zero_j.stdout.splitlines()
            if ln.strip() and "statusSummary" in json.loads(ln)
        )
        self.assertEqual(z_sum["ownerPending"], 0)

        w_zero = self.cli("work", cwd=repo, human=True)
        self.assertEqual(w_zero.returncode, 0, w_zero.stderr)
        self.assertNotIn("待拍板", w_zero.stdout.splitlines()[0])

        # Default `work --owner` folds deferred Q01; `--all` expands it
        ow_zero = self.cli("work", "--owner", cwd=repo, human=True)
        self.assertEqual(ow_zero.returncode, 0, ow_zero.stderr)
        self.assertIn("暂缓 1", ow_zero.stdout.splitlines()[0])
        self.assertNotIn("[Q01]", ow_zero.stdout)
        ow_all = self.cli("work", "--owner", "--all", cwd=repo, human=True)
        self.assertIn("[Q01]", ow_all.stdout)
        self.assertIn("暂缓", ow_all.stdout)

        # 2) Populate 3 pending Q items + 1 legacy incomplete Q item + 1 downstream W blocked by Q20
        self.write_work_jsonl([
            {
                "id": "D001",
                "title": "方向项",
                "repo": str(repo),
                "state": "active",
                "owner": {"kind": "direction", "ask": "长期路线"},
                "createdAt": iso_ago(7200),
                "updatedAt": iso_ago(7200),
                "stateSince": iso_ago(7200),
            },
            {
                "id": "Q10",
                "title": "旧未阻塞项",
                "repo": str(repo),
                "state": "attention",
                "owner": {"kind": "nod", "ask": "是否清理旧日志？", "recommendation": "清理", "ifUndecided": "占空间", "cost": "2m"},
                "createdAt": iso_ago(7200),
                "updatedAt": iso_ago(7200),
                "stateSince": iso_ago(7200),
            },
            {
                "id": "Q20",
                "title": "新但阻塞下游",
                "repo": str(repo),
                "state": "attention",
                "owner": {"kind": "nod", "ask": "是否允许改端口？", "recommendation": "改 8080", "ifUndecided": "阻塞上线", "cost": "5m"},
                "createdAt": iso_ago(600),
                "updatedAt": iso_ago(600),
                "stateSince": iso_ago(600),
            },
            {
                "id": "Q30",
                "title": "缺建议旧项",
                "repo": str(repo),
                "state": "attention",
                "owner": {"kind": "nod", "ask": "老问题缺四字段"},
                "createdAt": iso_ago(300),
                "updatedAt": iso_ago(300),
                "stateSince": iso_ago(300),
            },
            {
                "id": "W100",
                "title": "改端口部署",
                "repo": str(repo),
                "state": "blocked",
                "waitOn": ["owner:Q20"],
                "createdAt": iso_ago(600),
                "updatedAt": iso_ago(600),
                "stateSince": iso_ago(600),
            },
        ])

        # `status`: top line shows 待拍板 3, tail shows Q20 (blocks W100) then Q10 (older) + 等 3 项
        st = self.cli("status", cwd=repo, human=True)
        self.assertEqual(st.returncode, 0, st.stderr)
        self.assertIn("待拍板 3", st.stdout.splitlines()[0])
        self.assertIn("待拍板：Q20", st.stdout)
        self.assertIn("Q10", st.stdout)
        self.assertIn("等 3 项", st.stdout)
        self.assertIn("delegate work --owner", st.stdout)

        # `work` L0: controller attention == 0, owner_pending == 3 (no double counting!)
        w_l0 = self.cli("work", cwd=repo, human=True).stdout.splitlines()[0]
        self.assertIn("工作表：需处理 0", w_l0)
        self.assertIn("待拍板 3", w_l0)

        # `work --owner`: Q20 before Q10 before Q30, shows age, blocking W100, backfill cmd for Q30, dual close/drop
        ow = self.cli("work", "--owner", cwd=repo, human=True)
        self.assertEqual(ow.returncode, 0, ow.stderr)
        pos_q20 = ow.stdout.find("[Q20]")
        pos_q10 = ow.stdout.find("[Q10]")
        pos_q30 = ow.stdout.find("[Q30]")
        self.assertTrue(0 <= pos_q20 < pos_q10 < pos_q30, ow.stdout)
        self.assertIn("已等 ", ow.stdout)
        self.assertIn("阻塞：W100", ow.stdout)
        self.assertIn("补齐建议：delegate work wait Q30", ow.stdout)
        self.assertIn("delegate work close Q20", ow.stdout)
        self.assertIn("delegate work drop Q20", ow.stdout)

        # `work --owner --json` carries waitingSecs, waitingAge, blocking
        ow_j = self.cli("work", "--owner", "--json", cwd=repo)
        ow_objs = [json.loads(ln) for ln in ow_j.stdout.splitlines() if ln.strip()]
        q20_j = next(o for o in ow_objs if o.get("id") == "Q20")
        self.assertEqual(q20_j["blocking"], ["W100"])
        self.assertIn("waitingSecs", q20_j)
        self.assertIn("waitingAge", q20_j)

        # `work show Q30` prints backfill suggestion and dual close/drop
        show_q30 = self.cli("work", "show", "Q30", cwd=repo, human=True)
        self.assertIn("补齐建议：delegate work wait Q30", show_q30.stdout)
        self.assertIn("delegate work close Q30", show_q30.stdout)
        self.assertIn("delegate work drop Q30", show_q30.stdout)

        # `board --resume`: shows ask text, age, blocking, excludes D001
        brd = self.cli("board", "--resume", cwd=repo, human=True)
        self.assertEqual(brd.returncode, 0, brd.stderr)
        self.assertIn("待所有者拍板 3", brd.stdout)
        self.assertNotIn("[D001]", brd.stdout)
        self.assertIn("是否允许改端口？", brd.stdout)
        self.assertIn("阻塞 W100", brd.stdout)

        # 3) `apply` tail hint when engineering prereq clears and ONLY open owner:Qxx remains
        w_up = json.loads(self.cli("work", "add", "上游改代码", "--repo", repo, "--json", human=True).stdout)
        s_up = self.cli("start", "--worktree", "--work", w_up["id"], "改 a.txt", cwd=repo)
        rid_up = json.loads(s_up.stdout)["run"]
        self.cli("wait", rid_up, cwd=repo)

        w_down = json.loads(
            self.cli(
                "work", "add", "下游发布",
                "--repo", repo,
                "--after-applied", w_up["id"],
                "--wait-owner", "Q20",
                "--json", human=True,
            ).stdout
        )
        ap = self.cli("apply", rid_up, cwd=repo, human=True)
        self.assertEqual(ap.returncode, 0, ap.stdout + ap.stderr)
        self.assertIn("待所有者拍板 [Q20]", ap.stdout)
        self.assertIn("是否允许改端口？", ap.stdout)
        self.assertIn(f"阻塞 {w_down['id']}", ap.stdout)
        self.assertIn("delegate work close Q20", ap.stdout)


if __name__ == "__main__":
    unittest.main()
