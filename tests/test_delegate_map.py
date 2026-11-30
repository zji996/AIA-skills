"""End-to-end tests for shared scout map reuse (`delegate start --map <run-id|file>`).

Covers:
- `--map <scout-run>`: injects map in existing scout-first format, skips self-scout,
  allows one scout map to be shared by multiple writers
- `--map <file>`: injects file content, skips self-scout, records HEAD as `mapBaseCommit`,
  omits drift section when no drift
- Drift detection: commits changing only unrelated files add no drift section; commits
  changing a mentioned file append the drift section below the map (before contract `---`)
  listing changed files, commit summaries, and the required guidance sentence
- Fail-closed: nonexistent source, empty file, or run missing `result.md` refuse to start
  without falling back to self-scout and leave zero new run directories
- Display: `card`, `status` (list + detail + JSON), and `show` (live & post-clean) show
  `地图复用自 <source>` and drifted file count
- Stats + fake `agy`: `delegate usage --by scout` distinguishes `reused-map`, `self-scout`,
  and `no-scout` runs with rework rate and token cost
"""
import json
import subprocess
import unittest
from pathlib import Path

import test_delegate as fixtures


SHARED_MAP = """\
### 改动位置
核心逻辑在 [src/alpha.rs](src/alpha.rs#L1-L3) 的 `alpha_fn` 与 `src/beta.rs` 的 `beta_fn`。

### 验证
最快验证命令为 `true`。
"""


def _pi_answer_with_usage(text: str, inp: int = 1000, out: int = 500, cache_read: int = 0) -> dict:
    return {
        "type": "message_end",
        "message": {
            "role": "assistant",
            "stopReason": "stop",
            "model": "fake-model",
            "content": [{"type": "text", "text": text}],
            "usage": {"input": inp, "output": out, "cacheRead": cache_read, "cacheWrite": 0},
        },
    }


class DelegateMapTests(unittest.TestCase):
    cli = fixtures.DelegateTests.cli
    fake_pi = fixtures.DelegateTests.fake_pi
    repo = fixtures.DelegateTests.repo
    user_config = fixtures.DelegateTests.user_config
    until = fixtures.DelegateTests.until

    def setUp(self):
        fixtures.DelegateTests.setUp(self)
        # Exercise real scout-first default (ON) so skipping self-scout is genuinely tested.
        self.env.pop("DELEGATE_SCOUT_FIRST", None)
        models = dict(fixtures.REGISTERED_MODELS)
        models["scout"] = {"model": "p/scout-m", "thinking": "medium"}
        models["review"] = {"model": "p/review-m", "thinking": "medium"}
        models["write"] = {"model": "p/write-m", "thinking": "high"}
        self.user_config({
            "models": models,
            "tiers": {
                "scout": "scout",
                "review": "review",
                "write": "write",
            },
        })
        for k in ("DELEGATE_SCOUT_MODEL", "DELEGATE_REVIEW_MODEL", "DELEGATE_WRITE_MODEL"):
            self.env.pop(k, None)

    def _base_repo(self) -> str:
        repo = self.repo({
            "src/alpha.rs": "pub fn alpha_fn() -> i32 {\n    1\n}\n",
            "src/beta.rs": "pub fn beta_fn() -> i32 {\n    2\n}\n",
            "src/other.rs": "pub fn other_fn() -> i32 {\n    3\n}\n",
        })
        subprocess.run(["git", "-C", repo, "config", "user.name", "Test"], check=True)
        subprocess.run(["git", "-C", repo, "config", "user.email", "test@example.com"], check=True)
        return repo

    def _run_dir(self, run_id: str) -> Path:
        return self.work / "runs" / run_id

    def _run_ids(self) -> set[str]:
        runs_dir = self.work / "runs"
        if not runs_dir.is_dir():
            return set()
        return {p.name for p in runs_dir.iterdir() if p.is_dir() and not p.name.startswith(".")}

    def test_map_from_scout_run_shared_by_two_writers_no_extra_scout(self):
        self.fake_pi(
            [_pi_answer_with_usage(SHARED_MAP, inp=2000, out=800), fixtures.SETTLED],
            [_pi_answer_with_usage("writer 1 done", inp=3000, out=900), fixtures.SETTLED],
            [_pi_answer_with_usage("writer 2 done", inp=3200, out=950), fixtures.SETTLED],
            pre='if [ -f "$DELEGATE_RUN_DIR/scout-map.md" ]; then echo "// w" >> src/alpha.rs; fi',
        )
        repo = self._base_repo()

        # 1. Run one read-only scout
        s_res = self.cli("start", "--tier", "scout", "--workdir", repo, "摸清 alpha 和 beta 的结构")
        self.assertEqual(s_res.returncode, 0, s_res.stderr)
        scout_run = json.loads(s_res.stdout.splitlines()[0])["run"]
        self.assertEqual(self.cli("wait", scout_run).returncode, 0)
        scout_wt_base = (self._run_dir(scout_run) / "worktree-base-commit").read_text(encoding="utf-8").strip()
        self.assertTrue(scout_wt_base)

        # 2. Reuse the same scout map across two writers
        writers = []
        for idx, brief in enumerate(("改写 alpha 返回值", "补充 beta 调用测试"), start=1):
            w_res = self.cli(
                "start", "--worktree", "--workdir", repo, "--accept", "true",
                "--map", scout_run, "--allow-parallel-writes", brief,
            )
            self.assertEqual(w_res.returncode, 0, w_res.stderr)
            self.assertIn(f"探路：复用地图（{scout_run}）", w_res.stderr)
            self.assertNotIn("探路：先探路", w_res.stderr)
            started = json.loads(w_res.stdout.splitlines()[0])
            self.assertNotIn("scoutRun", started)
            writers.append(started["run"])

        for w_id in writers:
            self.assertEqual(self.cli("wait", w_id).returncode, 0)
            w_dir = self._run_dir(w_id)
            meta = json.loads((w_dir / "meta.json").read_text(encoding="utf-8"))
            self.assertEqual(meta["mapSource"], scout_run)
            self.assertEqual(meta["mapBaseCommit"], scout_wt_base)
            self.assertEqual(meta["mapDriftedFiles"], [])
            self.assertIsNone(meta.get("scoutRun"))
            self.assertTrue(meta["scout"]["reused"])
            self.assertIn("scoutMapEnd", meta)

            prompt_md = (w_dir / "prompt.md").read_text(encoding="utf-8")
            self.assertIn("## 探路交接笔记", prompt_md)
            self.assertIn("src/alpha.rs", prompt_md)
            self.assertNotIn("这些文件在地图之后改过", prompt_md)

        # Only 3 Pi invocations total (1 scout + 2 writers; zero extra scouts)
        pi_log = (self.work / "pi.log").read_text(encoding="utf-8").splitlines()
        self.assertEqual(len(pi_log), 3)

        # Verify card / status / show (live & post-clean) on writer 1
        w1 = writers[0]
        card_out = self.cli("card", w1, human=True)
        self.assertEqual(card_out.returncode, 0, card_out.stderr)
        self.assertIn(f"地图复用自 {scout_run}", card_out.stdout)
        self.assertIn("漂移文件 0", card_out.stdout)

        st_out = self.cli("status", w1, human=True)
        self.assertEqual(st_out.returncode, 0, st_out.stderr)
        self.assertIn(f"地图复用自 {scout_run}", st_out.stdout)
        self.assertIn("漂移文件 0", st_out.stdout)

        st_json = json.loads(self.cli("status", w1).stdout)
        self.assertEqual(st_json["mapSource"], scout_run)
        self.assertEqual(st_json["mapBaseCommit"], scout_wt_base)
        self.assertEqual(st_json["mapDriftedFiles"], [])

        show_out = self.cli("show", w1, human=True)
        self.assertEqual(show_out.returncode, 0, show_out.stderr)
        self.assertIn(f"地图复用自 {scout_run}", show_out.stdout)
        self.assertIn("漂移文件 0", show_out.stdout)

        # Clean and verify `show` still displays mapSource from archive/history
        self.assertEqual(self.cli("clean", "--sync", "--force", w1).returncode, 0)
        show_after = self.cli("show", w1, human=True)
        self.assertEqual(show_after.returncode, 0, show_after.stderr)
        self.assertIn(f"地图复用自 {scout_run}", show_after.stdout)

    def test_map_from_file_injects_without_scout_and_omits_drift_when_clean(self):
        self.fake_pi(
            [_pi_answer_with_usage("file-map writer done", inp=2500, out=700), fixtures.SETTLED],
            pre='if [ -f "$DELEGATE_RUN_DIR/scout-map.md" ]; then echo "// filemap" >> src/beta.rs; fi',
        )
        repo = self._base_repo()
        head = subprocess.check_output(["git", "-C", repo, "rev-parse", "HEAD"], text=True).strip()
        map_file = self.work / "shared-map.md"
        map_file.write_text(SHARED_MAP, encoding="utf-8")

        res = self.cli(
            "start", "--worktree", "--workdir", repo, "--accept", "true",
            "--map", str(map_file), "按地图修改 beta",
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertIn(f"探路：复用地图（{map_file}）", res.stderr)
        w_id = json.loads(res.stdout.splitlines()[0])["run"]
        self.assertEqual(self.cli("wait", w_id).returncode, 0)

        # Exactly 1 Pi call (no scout)
        pi_log = (self.work / "pi.log").read_text(encoding="utf-8").splitlines()
        self.assertEqual(len(pi_log), 1)

        meta = json.loads((self._run_dir(w_id) / "meta.json").read_text(encoding="utf-8"))
        self.assertEqual(meta["mapSource"], str(map_file))
        self.assertEqual(meta["mapBaseCommit"], head)
        self.assertEqual(meta["mapDriftedFiles"], [])

        prompt_md = (self._run_dir(w_id) / "prompt.md").read_text(encoding="utf-8")
        self.assertIn("## 探路交接笔记", prompt_md)
        self.assertIn("`beta_fn`", prompt_md)
        self.assertNotIn("这些文件在地图之后改过", prompt_md)

        card_out = self.cli("card", w_id, human=True)
        self.assertIn(f"地图复用自 {map_file}", card_out.stdout)
        self.assertIn("漂移文件 0", card_out.stdout)

    def test_map_drift_appends_only_changed_mentioned_files_and_commits(self):
        self.fake_pi(
            [_pi_answer_with_usage(SHARED_MAP), fixtures.SETTLED],
            [_pi_answer_with_usage("writer no drift"), fixtures.SETTLED],
            [_pi_answer_with_usage("writer with drift"), fixtures.SETTLED],
            pre='if [ -f "$DELEGATE_RUN_DIR/scout-map.md" ]; then echo "// edit" >> src/beta.rs; fi',
        )
        repo = self._base_repo()

        # 1. Run scout at C1
        s_res = self.cli("start", "--tier", "scout", "--workdir", repo, "侦察 alpha 和 beta")
        self.assertEqual(s_res.returncode, 0, s_res.stderr)
        scout_run = json.loads(s_res.stdout.splitlines()[0])["run"]
        self.assertEqual(self.cli("wait", scout_run).returncode, 0)

        # 2. Commit change to UNRELATED file `src/other.rs` -> still no drift!
        (Path(repo) / "src/other.rs").write_text("pub fn other_fn() -> i32 { 99 }\n", encoding="utf-8")
        subprocess.run(["git", "-C", repo, "commit", "-qam", "touch unrelated other"], check=True)

        w_clean_res = self.cli(
            "start", "--worktree", "--workdir", repo, "--accept", "true",
            "--map", scout_run, "无关改动后的写手",
        )
        self.assertEqual(w_clean_res.returncode, 0, w_clean_res.stderr)
        w_clean = json.loads(w_clean_res.stdout.splitlines()[0])["run"]
        self.assertEqual(self.cli("wait", w_clean).returncode, 0)
        clean_prompt = (self._run_dir(w_clean) / "prompt.md").read_text(encoding="utf-8")
        self.assertNotIn("这些文件在地图之后改过", clean_prompt)

        # 3. Commit change to MENTIONED file `src/alpha.rs` -> drift detected!
        (Path(repo) / "src/alpha.rs").write_text("pub fn alpha_fn() -> i32 {\n    42\n}\n", encoding="utf-8")
        subprocess.run(["git", "-C", repo, "commit", "-qam", "refactor alpha return value"], check=True)

        w_drift_res = self.cli(
            "start", "--worktree", "--workdir", repo, "--accept", "true",
            "--map", scout_run, "--allow-parallel-writes", "漂移后的写手",
        )
        self.assertEqual(w_drift_res.returncode, 0, w_drift_res.stderr)
        w_drift = json.loads(w_drift_res.stdout.splitlines()[0])["run"]
        self.assertEqual(self.cli("wait", w_drift).returncode, 0)

        drift_meta = json.loads((self._run_dir(w_drift) / "meta.json").read_text(encoding="utf-8"))
        self.assertEqual(drift_meta["mapDriftedFiles"], ["src/alpha.rs"])

        drift_prompt = (self._run_dir(w_drift) / "prompt.md").read_text(encoding="utf-8")
        self.assertIn("这些文件在地图之后改过，先核对再用；其余照用", drift_prompt)
        self.assertIn("`src/alpha.rs`", drift_prompt)
        self.assertIn("refactor alpha return value", drift_prompt)
        self.assertNotIn("touch unrelated other", drift_prompt)
        # Drift section must sit below the map and before contract separator `---`
        idx_map = drift_prompt.index("最快验证命令为 `true`。")
        idx_drift = drift_prompt.index("这些文件在地图之后改过，先核对再用；其余照用")
        idx_sep = drift_prompt.index("\n\n---\n")
        self.assertLess(idx_map, idx_drift)
        self.assertLess(idx_drift, idx_sep)

        card_out = self.cli("card", w_drift, human=True)
        self.assertIn(f"地图复用自 {scout_run}", card_out.stdout)
        self.assertIn("漂移文件 1", card_out.stdout)

        st_out = self.cli("status", w_drift, human=True)
        self.assertIn(f"地图复用自 {scout_run}", st_out.stdout)
        self.assertIn("漂移文件 1", st_out.stdout)
        self.assertIn("src/alpha.rs", st_out.stdout)

        show_out = self.cli("show", w_drift, human=True)
        self.assertIn(f"地图复用自 {scout_run}", show_out.stdout)
        self.assertIn("漂移文件 1（src/alpha.rs）", show_out.stdout)

    def test_map_drift_detects_file_urls_and_abs_paths_in_scout_worktree(self):
        # Dynamic fake pi emits `[alpha.rs](file://<scout-wt>/src/alpha.rs#L1-L3)` and
        # `` `<scout-wt>/src/beta.rs` `` verbatim (no agy link-rewriting), genuinely
        # exercising `sourceRoots` stripping during `--map <run>` drift detection even after
        # the scout run is cleaned and its worktree no longer exists on disk.
        pi_bin = self.bin / "pi"
        pi_bin.write_text(
            "#!/usr/bin/env python3\n"
            "import json, os, sys\n"
            "from pathlib import Path\n"
            "argv = sys.argv[1:]\n"
            "if '--version' in argv or '--help' in argv:\n"
            "    print('pi 0.0.0-test')\n"
            "    sys.exit(0)\n"
            "if '--list-models' in argv:\n"
            "    print('provider  model  context  max-out  thinking  images')\n"
            "    print('p  scout-m  200K  16K  yes  yes')\n"
            "    print('p  review-m  200K  16K  yes  yes')\n"
            "    print('p  write-m  200K  16K  yes  yes')\n"
            "    sys.exit(0)\n"
            "sys.stdin.read()\n"
            "sdir, sid = '', ''\n"
            "for i, a in enumerate(argv):\n"
            "    if a == '--session-dir' and i + 1 < len(argv): sdir = argv[i + 1]\n"
            "    if a == '--session-id' and i + 1 < len(argv): sid = argv[i + 1]\n"
            "if sdir:\n"
            "    Path(sdir).mkdir(parents=True, exist_ok=True)\n"
            "    (Path(sdir) / f't_{sid or os.getpid()}.jsonl').write_text('', encoding='utf-8')\n"
            "run_dir = Path(os.environ['DELEGATE_RUN_DIR'])\n"
            "meta = json.loads((run_dir / 'meta.json').read_text(encoding='utf-8'))\n"
            "cwd = os.getcwd()\n"
            "if meta.get('mode') == 'read-only':\n"
            "    resp = (\n"
            "        '### 改动位置\\n'\n"
            "        f'- 改 [alpha.rs](file://{cwd}/src/alpha.rs#L1-L3) 的 `alpha_fn`\\n'\n"
            "        f'- 核对 `{cwd}/src/beta.rs` 的 `beta_fn`\\n'\n"
            "        f'- 参考 `{cwd}/src/other.rs` 的 `other_fn`\\n'\n"
            "    )\n"
            "else:\n"
            "    with open('src/other.rs', 'a', encoding='utf-8') as fh:\n"
            "        fh.write('// writer edit\\n')\n"
            "    resp = 'writer done'\n"
            "print(json.dumps({\n"
            "    'type': 'message_end',\n"
            "    'message': {\n"
            "        'role': 'assistant',\n"
            "        'stopReason': 'stop',\n"
            "        'model': 'fake-model',\n"
            "        'content': [{'type': 'text', 'text': resp}],\n"
            "        'usage': {'input': 1000, 'output': 500, 'cacheRead': 0, 'cacheWrite': 0},\n"
            "    },\n"
            "}), flush=True)\n"
            "print(json.dumps({'type': 'agent_settled'}), flush=True)\n",
            encoding="utf-8",
        )
        pi_bin.chmod(0o755)

        repo = self._base_repo()

        # 1. Run scout in its own read-only worktree; scout outputs file://<scout-wt>/src/alpha.rs and `<scout-wt>/src/beta.rs`
        s_res = self.cli("start", "--tier", "scout", "--workdir", repo, "用 file:// 链接输出侦察地图")
        self.assertEqual(s_res.returncode, 0, s_res.stderr)
        scout_run = json.loads(s_res.stdout.splitlines()[0])["run"]
        self.assertEqual(self.cli("wait", scout_run).returncode, 0)

        scout_meta = json.loads((self._run_dir(scout_run) / "meta.json").read_text(encoding="utf-8"))
        scout_wt = scout_meta["worktree"]["path"]
        scout_result = (self._run_dir(scout_run) / "result.md").read_text(encoding="utf-8")
        self.assertIn(f"file://{scout_wt}/src/alpha.rs#L1-L3", scout_result)
        self.assertIn(f"`{scout_wt}/src/beta.rs`", scout_result)

        # 2. Modify & commit `src/alpha.rs` (file:// link) and `src/beta.rs` (backtick abs path); leave `src/other.rs` unchanged
        (Path(repo) / "src/alpha.rs").write_text("pub fn alpha_fn() -> i32 {\n    777\n}\n", encoding="utf-8")
        (Path(repo) / "src/beta.rs").write_text("pub fn beta_fn() -> i32 {\n    888\n}\n", encoding="utf-8")
        subprocess.run(["git", "-C", repo, "commit", "-qam", "change alpha and beta after scout file-url map"], check=True)

        # 3. Clean the scout run so its worktree is gone on disk before writer starts (archived record still has worktree.path)
        self.assertEqual(self.cli("clean", "--sync", "--force", scout_run).returncode, 0)
        self.assertFalse(Path(scout_wt).exists())

        # 4. Launch writer reusing the archived scout map -> drift MUST still be detected for both formats!
        w_res = self.cli(
            "start", "--worktree", "--workdir", repo, "--accept", "true",
            "--map", scout_run, "基于 file:// 地图修改",
        )
        self.assertEqual(w_res.returncode, 0, w_res.stderr)
        w_id = json.loads(w_res.stdout.splitlines()[0])["run"]
        self.assertEqual(self.cli("wait", w_id).returncode, 0)

        w_meta = json.loads((self._run_dir(w_id) / "meta.json").read_text(encoding="utf-8"))
        self.assertIn(scout_wt, w_meta["scout"].get("sourceRoots", []))
        self.assertEqual(w_meta["mapDriftedFiles"], ["src/alpha.rs", "src/beta.rs"])

        prompt_md = (self._run_dir(w_id) / "prompt.md").read_text(encoding="utf-8")
        self.assertIn("这些文件在地图之后改过，先核对再用；其余照用", prompt_md)
        self.assertIn("`src/alpha.rs`、`src/beta.rs`", prompt_md)
        self.assertIn("change alpha and beta after scout file-url map", prompt_md)
        drift_section = prompt_md.split("### 地图基线漂移提示", 1)[1].split("\n\n---\n", 1)[0]
        self.assertNotIn("src/other.rs", drift_section)

        card_out = self.cli("card", w_id, human=True)
        self.assertIn(f"地图复用自 {scout_run}", card_out.stdout)
        self.assertIn("漂移文件 2", card_out.stdout)

        st_out = self.cli("status", w_id, human=True)
        self.assertIn(f"地图复用自 {scout_run}", st_out.stdout)
        self.assertIn("漂移文件 2", st_out.stdout)

        show_out = self.cli("show", w_id, human=True)
        self.assertIn(f"地图复用自 {scout_run}", show_out.stdout)
        self.assertIn("漂移文件 2（src/alpha.rs, src/beta.rs）", show_out.stdout)

    def test_map_fail_closed_refuses_invalid_sources_and_leaves_no_run(self):
        self.fake_pi([fixtures.answer("should never run"), fixtures.SETTLED])
        repo = self._base_repo()

        # Create a finished run with NO result.md
        no_res_id = "20261129-000001-empty-scout"
        no_res_dir = self._run_dir(no_res_id)
        no_res_dir.mkdir(parents=True, exist_ok=True)
        (no_res_dir / "meta.json").write_text(
            json.dumps({"run": no_res_id, "name": "empty-scout", "mode": "read-only"}),
            encoding="utf-8",
        )
        (no_res_dir / "summary.json").write_text(json.dumps({"state": "failed"}), encoding="utf-8")
        (no_res_dir / "exit_code").write_text("1\n", encoding="utf-8")

        empty_file = self.work / "empty-map.md"
        empty_file.write_text("   \n", encoding="utf-8")

        before_ids = self._run_ids()
        for bad_arg in ("does-not-exist-run-id", str(self.work / "missing.md"), str(empty_file), no_res_id):
            with self.subTest(bad_arg=bad_arg):
                res = self.cli(
                    "start", "--worktree", "--workdir", repo, "--accept", "true",
                    "--map", bad_arg, "不应启动的写手",
                )
                self.assertNotEqual(res.returncode, 0, f"expected refusal for {bad_arg}")
                self.assertIn("--map", res.stderr)
                self.assertEqual(self._run_ids(), before_ids, f"should not leave a run dir for {bad_arg}")
        self.assertFalse((self.work / "pi.log").exists())

    def test_usage_by_scout_with_fake_agy_distinguishes_reused_map_and_self_scout(self):
        fake_home = self.work / "agy-home"
        fake_home.mkdir(mode=0o700, exist_ok=True)
        self.env["HOME"] = str(fake_home)
        self.env["XDG_CONFIG_HOME"] = str(fake_home / ".config")
        self.env.pop("DELEGATE_AGY_BIN", None)
        counter_file = self.work / "agy-counter.txt"

        cfg_dir = fake_home / ".config" / "delegate"
        cfg_dir.mkdir(parents=True, exist_ok=True)
        fixtures.seed_test_agy_slot(fake_home / ".config")
        (cfg_dir / "config.json").write_text(
            json.dumps({
                "models": {
                    "neon": {"model": "agy/gemini-4-neon", "thinking": "high"},
                    "neon-med": {"model": "agy/gemini-4-neon", "thinking": "medium"},
                },
                "tiers": {
                    "scout": "neon-med",
                    "review": "neon-med",
                    "write": "neon",
                },
            }),
            encoding="utf-8",
        )

        agy_bin = self.bin / "agy"
        agy_bin.write_text(
            "#!/usr/bin/env python3\n"
            "import json, os, sys\n"
            "from pathlib import Path\n"
            "argv = sys.argv[1:]\n"
            "if '--version' in argv or '--help' in argv:\n"
            "    print('1.6.0')\n"
            "    sys.exit(0)\n"
            "if not os.environ.get('DELEGATE_RUN_DIR'):\n"
            "    sys.exit(0)\n"
            f"counter = Path({str(counter_file)!r})\n"
            "idx = int(counter.read_text()) + 1 if counter.exists() else 1\n"
            "counter.write_text(str(idx))\n"
            "sys.stdin.readline()\n"
            "run_dir = Path(os.environ['DELEGATE_RUN_DIR'])\n"
            "meta = json.loads((run_dir / 'meta.json').read_text(encoding='utf-8'))\n"
            "conv_id = f'agy-conv-{idx}'\n"
            "print(json.dumps({'event': 'init', 'conversation_id': conv_id}), flush=True)\n"
            "if meta.get('mode') == 'read-only':\n"
            f"    resp = {SHARED_MAP!r}\n"
            "    usage = {'input_tokens': 10000, 'output_tokens': 2000, 'cache_read_tokens': 0}\n"
            "else:\n"
            "    with open('src/alpha.rs', 'a', encoding='utf-8') as fh:\n"
            "        fh.write(f'// agy edit {idx}\\n')\n"
            "    resp = f'agy writer {idx} done'\n"
            "    usage = {'input_tokens': 20000, 'output_tokens': 4000, 'cache_read_tokens': 0}\n"
            "print(json.dumps({'event': 'step_update', 'step_update': {'step_index': 1, 'step_type': 'agent_response', 'state': 'DONE', 'text_delta': resp}}), flush=True)\n"
            "print(json.dumps({'event': 'result', 'result': {'conversation_id': conv_id, 'status': 'SUCCESS', 'response': resp, 'usage': usage}}), flush=True)\n",
            encoding="utf-8",
        )
        agy_bin.chmod(0o755)

        repo = self._base_repo()

        # 1. Self-scout write run (1 scout + 1 writer = 12k + 24k = 36k)
        r_self = self.cli("start", "--worktree", "--workdir", repo, "--accept", "true", "自带侦察写手")
        self.assertEqual(r_self.returncode, 0, r_self.stderr)
        w_self = json.loads(r_self.stdout.splitlines()[0])["run"]
        self.assertEqual(self.cli("wait", w_self).returncode, 0)

        # 2. Standalone scout + reused-map write run (writer = 24k)
        r_scout = self.cli("start", "--tier", "scout", "--workdir", repo, "共享地图探路")
        self.assertEqual(r_scout.returncode, 0, r_scout.stderr)
        scout_id = json.loads(r_scout.stdout.splitlines()[0])["run"]
        self.assertEqual(self.cli("wait", scout_id).returncode, 0)

        r_map = self.cli(
            "start", "--worktree", "--workdir", repo, "--accept", "true",
            "--map", scout_id, "--allow-parallel-writes", "复用地图写手",
        )
        self.assertEqual(r_map.returncode, 0, r_map.stderr)
        w_map = json.loads(r_map.stdout.splitlines()[0])["run"]
        self.assertEqual(self.cli("wait", w_map).returncode, 0)

        # 3. No-scout write run
        r_no = self.cli(
            "start", "--worktree", "--workdir", repo, "--accept", "true",
            "--no-scout", "--allow-parallel-writes", "无侦察写手",
        )
        self.assertEqual(r_no.returncode, 0, r_no.stderr)
        w_no = json.loads(r_no.stdout.splitlines()[0])["run"]
        self.assertEqual(self.cli("wait", w_no).returncode, 0)

        u_json_res = self.cli("usage", "--since", "24h", "--by", "scout", "--json")
        self.assertEqual(u_json_res.returncode, 0, u_json_res.stderr)
        doc = json.loads(u_json_res.stdout)
        cmp_map = doc["scoutComparison"]
        self.assertEqual(cmp_map["reused-map"]["runs"], 1)
        self.assertEqual(cmp_map["reused-map"]["label"], "复用地图")
        self.assertEqual(cmp_map["reused-map"]["totalTokens"], 24000)
        self.assertEqual(cmp_map["self-scout"]["runs"], 1)
        self.assertEqual(cmp_map["self-scout"]["label"], "自带侦察")
        # Includes both scout-for-write (12k) and writer (24k)
        self.assertEqual(cmp_map["self-scout"]["totalTokens"], 36000)
        self.assertEqual(cmp_map["no-scout"]["runs"], 1)
        self.assertEqual(cmp_map["no-scout"]["label"], "无侦察")

        u_human = self.cli("usage", "--since", "24h", "--by", "scout", human=True)
        self.assertEqual(u_human.returncode, 0, u_human.stderr)
        self.assertIn("复用地图 (reused-map)", u_human.stdout)
        self.assertIn("自带侦察 (self-scout)", u_human.stdout)
        self.assertIn("无侦察 (no-scout)", u_human.stdout)

    def test_read_only_reuse_hint_preflight_discovery_and_shared_active_scout_wait(self):
        gate = self.work / "scout-release.gate"
        scout_started = self.work / "scout-started.flag"
        self.fake_pi(
            # 1st call: standalone finished scout
            [_pi_answer_with_usage(SHARED_MAP, inp=1000, out=400), fixtures.SETTLED],
            # 2nd & 3rd calls: write without --map still runs its own scout + writer
            [_pi_answer_with_usage(SHARED_MAP, inp=1000, out=400), fixtures.SETTLED],
            [_pi_answer_with_usage("self writer done", inp=1500, out=500), fixtures.SETTLED],
            # 4th call: long-running scout gated by `gate`
            [_pi_answer_with_usage(SHARED_MAP, inp=1000, out=400), fixtures.SETTLED],
            # 5th & 6th calls: two parallel writers sharing the 4th scout
            [_pi_answer_with_usage("shared writer 1 done", inp=1500, out=500), fixtures.SETTLED],
            [_pi_answer_with_usage("shared writer 2 done", inp=1500, out=500), fixtures.SETTLED],
            pre=(
                f'if [ -f "$DELEGATE_RUN_DIR/scout-map.md" ]; then echo "// edit" >> src/alpha.rs; fi; '
                f'if grep -q "GATED-ACTIVE-SCOUT" "$DELEGATE_RUN_DIR/prompt.md" 2>/dev/null; then '
                f'  touch "{scout_started}"; '
                f'  while [ ! -f "{gate}" ]; do sleep 0.05; done; '
                f'fi'
            ),
        )
        repo = self._base_repo()

        # 1. Read-only scout delivery shows `--map` next-step in wait, status, and show
        s1_res = self.cli("start", "--tier", "scout", "--workdir", repo, "摸清 `src/alpha.rs` 结构")
        self.assertEqual(s1_res.returncode, 0, s1_res.stderr)
        s1_id = json.loads(s1_res.stdout.splitlines()[0])["run"]
        wait_h = self.cli("wait", s1_id, human=True)
        self.assertEqual(wait_h.returncode, 0, wait_h.stderr)
        expected_hint = f"复用地图：delegate start --tier write --map {s1_id} ..."
        self.assertIn(expected_hint, wait_h.stdout)
        show_h = self.cli("show", s1_id, human=True)
        self.assertEqual(show_h.returncode, 0, show_h.stderr)
        self.assertIn(expected_hint, show_h.stdout)
        show_j = json.loads(self.cli("show", s1_id, "--json").stdout)
        self.assertEqual(show_j["next"].get("reuseMap"), f"delegate start --tier write --map {s1_id} ...")

        # 2. Write start without --map/--no-scout prints preflight hint to stderr and does NOT skip scout
        w_self_res = self.cli(
            "start", "--worktree", "--workdir", repo, "--accept", "true",
            "修改 `src/alpha.rs` 返回值",
        )
        self.assertEqual(w_self_res.returncode, 0, w_self_res.stderr)
        self.assertIn(f"可复用地图：{s1_id}（重叠 1 路径，同 HEAD）· 下次可传 --map {s1_id} 省探路", w_self_res.stderr)
        self.assertIn("探路：先探路", w_self_res.stderr)
        w_self_id = json.loads(w_self_res.stdout.splitlines()[0])["run"]
        self.assertEqual(self.cli("wait", w_self_id).returncode, 0)

        # 3. Start an active read-only scout and share it across 2 writers via `--map <active-scout>`
        s2_res = self.cli("start", "--tier", "scout", "--workdir", repo, "GATED-ACTIVE-SCOUT 检查 `src/beta.rs`")
        self.assertEqual(s2_res.returncode, 0, s2_res.stderr)
        s2_id = json.loads(s2_res.stdout.splitlines()[0])["run"]
        self.until(lambda: scout_started.exists(), "gated scout should start")

        shared_writers = []
        for brief in ("共享写手 1 改 `src/alpha.rs`", "共享写手 2 改 `src/beta.rs`"):
            wr = self.cli(
                "start", "--worktree", "--workdir", repo, "--accept", "true",
                "--map", s2_id, "--allow-parallel-writes", brief,
            )
            self.assertEqual(wr.returncode, 0, wr.stderr)
            self.assertIn(f"探路：共享等待地图（{s2_id}）", wr.stderr)
            started = json.loads(wr.stdout.splitlines()[0])
            self.assertEqual(started["state"], "scouting")
            self.assertEqual(started["mapSource"], s2_id)
            shared_writers.append(started["run"])

        # Release the gated scout -> both writers automatically adopt the map and finish
        gate.write_text("go\n", encoding="utf-8")
        self.assertEqual(self.cli("wait", s2_id).returncode, 0)
        for wid in shared_writers:
            self.assertEqual(self.cli("wait", wid).returncode, 0)
            wmeta = json.loads((self._run_dir(wid) / "meta.json").read_text(encoding="utf-8"))
            self.assertEqual(wmeta["mapSource"], s2_id)
            self.assertTrue(wmeta["scout"]["reused"])
            self.assertEqual(wmeta["scout"]["status"], "accepted")
            self.assertTrue((self._run_dir(wid) / "scout-map.md").is_file())

        # Shared scout must NOT be marked consumed/adopted by the sharing writers
        s2_meta = json.loads((self._run_dir(s2_id) / "meta.json").read_text(encoding="utf-8"))
        self.assertFalse(s2_meta.get("scoutAdoptedBy"))


if __name__ == "__main__":
    unittest.main()
