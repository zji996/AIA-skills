"""End-to-end tests for W292: per-account `agy models` catalog discovery, caching,
8h non-blocking background refresh, version invalidation, pre-dispatch filtering/rejection,
runtime fallback re-fetch, and `agy account status/list` catalog summaries.
"""
import json
import os
import subprocess
import time
import unittest
from pathlib import Path

import test_delegate as fixtures
import test_delegate_638 as acct_fixtures

REAL_MODELS_FIXTURE = (
    Path(__file__).resolve().parent / "fixtures/agy-1.5.20/models.txt"
).read_text(encoding="utf-8")


class DelegateAgyModelCatalogTests(unittest.TestCase):
    cli = fixtures.DelegateTests.cli
    repo = fixtures.DelegateTests.repo
    until = fixtures.DelegateTests.until
    wait_json = fixtures.DelegateTests.wait_json

    def setUp(self):
        fixtures.DelegateTests.setUp(self)
        self.fake_home = self.work / "home"
        self.fake_home.mkdir(mode=0o700, exist_ok=True)
        # Sentinel file in real HOME to verify clean TempHome for `agy models` has zero symlinks.
        (self.fake_home / ".bashrc").write_text("# sentinel\n", encoding="utf-8")
        self.env["HOME"] = str(self.fake_home)
        self.env["XDG_CONFIG_HOME"] = str(self.fake_home / ".config")
        self.env.pop("DELEGATE_AGY_BIN", None)
        self.calls_log = self.work / "agy-calls.jsonl"
        self.models_log = self.work / "agy-models-calls.jsonl"
        self.models_cfg = self.work / "agy-models-cfg.json"

    def write_user_config(self, doc: dict) -> None:
        cfg_dir = Path(self.env["XDG_CONFIG_HOME"]) / "delegate"
        cfg_dir.mkdir(parents=True, exist_ok=True)
        (cfg_dir / "config.json").write_text(json.dumps(doc), encoding="utf-8")
        for k in ("DELEGATE_SCOUT_MODEL", "DELEGATE_REVIEW_MODEL", "DELEGATE_WRITE_MODEL"):
            self.env.pop(k, None)

    def _seed_two_accounts(self, auto_mode: bool = True) -> None:
        vault_dir = self.fake_home / ".gemini/agy-swap"
        vault_dir.mkdir(parents=True, exist_ok=True)
        vault = {
            "account:alpha@example.test": acct_fixtures._b64_vault_entry(
                "alpha@example.test", "AT-ALPHA", "RT-ALPHA"
            ),
            "account:beta@example.test": acct_fixtures._b64_vault_entry(
                "beta@example.test", "AT-BETA", "RT-BETA"
            ),
        }
        (vault_dir / "vault.json").write_text(json.dumps(vault), encoding="utf-8")
        (vault_dir / "accounts.json").write_text(
            json.dumps(
                {
                    "alpha@example.test": {"name": "Alpha"},
                    "beta@example.test": {"name": "Beta"},
                }
            ),
            encoding="utf-8",
        )
        acct_fixtures._write_live_creds(
            self.fake_home, "alpha@example.test", "AT-ALPHA", "RT-ALPHA"
        )
        res = self.cli("agy", "account", "import-agy-swap", "--json")
        self.assertEqual(res.returncode, 0, res.stderr)
        if auto_mode:
            res2 = self.cli("agy", "account", "use", "auto", "--json")
            self.assertEqual(res2.returncode, 0, res2.stderr)

    def _write_models_cfg(self, cfg: dict) -> None:
        self.models_cfg.write_text(json.dumps(cfg), encoding="utf-8")

    def _install_fake_agy(
        self,
        script_body: str = "emit_agy(f'ok on {acct}')",
        version: str = "1.5.20",
        pad_comment: str = "",
    ) -> Path:
        bin_dir = self.work / "agy-bin"
        bin_dir.mkdir(exist_ok=True)
        agy = bin_dir / "agy"
        counter_file = self.work / "agy-counter.txt"
        for p in (counter_file, self.calls_log, self.models_log):
            if p.exists():
                p.unlink()
        agy.write_text(
            "#!/usr/bin/env python3\n"
            f"# {pad_comment}\n"
            "import json, os, sys, time\n"
            "from pathlib import Path\n"
            "argv = sys.argv[1:]\n"
            "if '--version' in argv or '--help' in argv:\n"
            f"    print({version!r})\n"
            "    sys.exit(0)\n"
            "if argv == ['models']:\n"
            "    h = Path(os.environ['HOME'])\n"
            "    symlinks = [str(p) for p in h.rglob('*') if p.is_symlink()]\n"
            "    email = ''\n"
            "    for rel in ('.gemini/antigravity-cli/antigravity-oauth-token', '.gemini/google_accounts.json'):\n"
            "        p = h / rel\n"
            "        if p.is_file():\n"
            "            try:\n"
            "                d = json.loads(p.read_text(encoding='utf-8'))\n"
            "                email = d.get('id_token_email') or d.get('active') or email\n"
            "            except Exception:\n"
            "                pass\n"
            f"    cfg_p = Path({str(self.models_cfg)!r})\n"
            "    cfg = json.loads(cfg_p.read_text(encoding='utf-8')) if cfg_p.is_file() else {}\n"
            "    entry = cfg.get(email, cfg.get('*', []))\n"
            "    if isinstance(entry, dict):\n"
            "        delay = float(entry.get('sleep', 0))\n"
            "        if delay > 0:\n"
            "            time.sleep(delay)\n"
            f"        with open({str(self.models_log)!r}, 'a', encoding='utf-8') as f:\n"
            "            f.write(json.dumps({'email': email, 'home': str(h), 'symlinks': symlinks, 'version': " + repr(version) + "}) + '\\n')\n"
            "        if entry.get('error'):\n"
            "            sys.stderr.write(entry['error'] + '\\n')\n"
            "            sys.exit(int(entry.get('exit', 1)))\n"
            "        rows = entry.get('rows', [])\n"
            "    else:\n"
            f"        with open({str(self.models_log)!r}, 'a', encoding='utf-8') as f:\n"
            "            f.write(json.dumps({'email': email, 'home': str(h), 'symlinks': symlinks, 'version': " + repr(version) + "}) + '\\n')\n"
            "        rows = entry\n"
            "    sys.stderr.write('Fetching available models...\\n')\n"
            "    for r in rows:\n"
            "        print(r)\n"
            "    sys.exit(0)\n"
            "if '/usage' in argv:\n"
            "    print('Gemini Models\\tFive Hour Limit Remaining\\t90%\\t2099-01-01T00:00:00Z')\n"
            "    print('Gemini Models\\tWeekly Limit Remaining\\t90%\\t2099-01-07T00:00:00Z')\n"
            "    sys.exit(0)\n"
            "if not os.environ.get('DELEGATE_RUN_DIR'):\n"
            "    sys.exit(0)\n"
            f"counter = Path({str(counter_file)!r})\n"
            "call_idx = int(counter.read_text()) + 1 if counter.exists() else 1\n"
            "counter.write_text(str(call_idx))\n"
            "raw_in = sys.stdin.readline()\n"
            "acct = os.environ.get('DELEGATE_AGY_ACCOUNT', '')\n"
            "model_arg = ''\n"
            "for i, a in enumerate(argv):\n"
            "    if a == '--model' and i + 1 < len(argv):\n"
            "        model_arg = argv[i + 1]\n"
            f"with open({str(self.calls_log)!r}, 'a', encoding='utf-8') as f:\n"
            "    f.write(json.dumps({'call': call_idx, 'account': acct, 'model': model_arg}) + '\\n')\n"
            "def emit_agy(text, cid=None):\n"
            "    c = cid or f'conv-{call_idx}'\n"
            "    print(json.dumps({'event':'init','conversation_id':c}), flush=True)\n"
            "    print(json.dumps({'event':'step_update','step_update':{'step_index':1,'step_type':'agent_response','state':'DONE','text_delta':text}}), flush=True)\n"
            "    print(json.dumps({'event':'result','result':{'conversation_id':c,'status':'SUCCESS','response':text,'usage':{'input_tokens':100,'output_tokens':20,'cache_read_tokens':500}}}), flush=True)\n"
            + script_body
            + "\n",
            encoding="utf-8",
        )
        agy.chmod(0o755)
        self.env["PATH"] = f"{bin_dir}:{self.env.get('PATH', '')}"
        self.write_user_config(
            {
                "models": {
                    "neon": "agy/gemini-4-neon",
                    "hydrogen": "agy/gemini-4-hydrogen",
                },
                "tiers": {"scout": "neon", "review": "neon", "write": "neon"},
            }
        )
        return agy

    def _run_raw(self, *args: str) -> subprocess.CompletedProcess:
        return subprocess.run(
            [str(fixtures.DELEGATE), *args],
            env=self.env,
            capture_output=True,
            text=True,
            timeout=30,
        )

    def _read_jsonl(self, path: Path) -> list[dict]:
        if not path.is_file():
            return []
        return [json.loads(l) for l in path.read_text(encoding="utf-8").splitlines() if l.strip()]

    def _quota_path(self) -> Path:
        return Path(self.env["XDG_STATE_HOME"]) / "delegate/agy-quota.json"

    def _wait_done(self, run_id: str) -> dict:
        self.until(
            lambda: json.loads(self.cli("status", "--json", run_id).stdout).get("state")
            in ("answered", "delivered", "failed"),
            f"run {run_id} to reach terminal state",
            timeout=20,
        )
        return json.loads(self.cli("status", "--json", run_id).stdout)

    def test_initial_fetch_excludes_missing_account_and_status_list_show_catalogs(self):
        """Missing catalog -> sync `agy models` in clean TempHome (0 symlinks), excludes
        account lacking selected model before launching, and surfaces family + age in
        `agy account status` and `list` without extra subprocesses."""
        self._seed_two_accounts(auto_mode=True)
        repo = self.repo({"src/app.txt": "v0\n"})
        non_ultra = [
            "gemini-4-hydrogen-high\tGemini 4 Hydrogen (High)",
            "gemini-3.8-flash-high\tGemini 3.8 Flash (High)",
        ]
        ultra = [l for l in REAL_MODELS_FIXTURE.splitlines() if l.strip()]
        self._write_models_cfg(
            {
                "alpha@example.test": non_ultra,
                "beta@example.test": ultra,
            }
        )
        self._install_fake_agy()

        start = self.cli(
            "start",
            "--read-only",
            "--workdir",
            str(repo),
            "--thinking",
            "high",
            "--json",
            "check pre-dispatch model filtering",
        )
        self.assertEqual(start.returncode, 0, start.stderr)
        run_id = json.loads(start.stdout)["run"]
        st = self._wait_done(run_id)
        self.assertEqual(st.get("state"), "answered", st)

        # `agy models` ran once for alpha and once for beta, both in clean TempHome (0 symlinks).
        m_calls = self._read_jsonl(self.models_log)
        self.assertEqual(sorted(c["email"] for c in m_calls), ["alpha@example.test", "beta@example.test"])
        for c in m_calls:
            self.assertEqual(c["symlinks"], [], f"clean TempHome leaked symlinks: {c}")
            self.assertNotEqual(Path(c["home"]).resolve(), self.fake_home.resolve())

        # Dispatch excluded alpha and went straight to beta on attempt 1 (0 wasted attempts on alpha).
        run_calls = self._read_jsonl(self.calls_log)
        self.assertEqual([c["account"] for c in run_calls], ["beta"])

        # `agy account status` and `list` show model catalog summaries and are strictly read-only.
        models_count_before = len(self._read_jsonl(self.models_log))
        st_human = self._run_raw("agy", "account", "status")
        self.assertEqual(st_human.returncode, 0, st_human.stderr)
        self.assertIn("model catalogs:", st_human.stdout)
        self.assertIn("Gemini 4 Hydrogen", st_human.stdout)
        self.assertIn("Gemini 4 Neon", st_human.stdout)
        lst_human = self._run_raw("agy", "account", "list")
        self.assertEqual(lst_human.returncode, 0, lst_human.stderr)
        self.assertIn("models[", lst_human.stdout)

        st_json = json.loads(self._run_raw("agy", "account", "status", "--json").stdout)
        by_id = {a["id"]: a for a in st_json["accounts"]}
        self.assertEqual(by_id["alpha"]["modelCatalog"]["families"], ["Gemini 4 Hydrogen", "Gemini 3.8 Flash"])
        self.assertIn("Gemini 4 Neon", by_id["beta"]["modelCatalog"]["families"])
        self.assertEqual(by_id["beta"]["modelCatalog"]["count"], 27)
        self.assertEqual(by_id["beta"]["modelCatalog"]["agyVersion"], "1.5.20")
        self.assertIsNotNone(by_id["beta"]["modelCatalog"]["ageSeconds"])
        self.assertEqual(len(self._read_jsonl(self.models_log)), models_count_before)

    def test_all_accounts_missing_model_rejects_pre_launch_and_lists_catalogs(self):
        """When NO healthy account supports the selected model, reject pre-launch with 0
        `agy` run invocations and list each account's available model families."""
        self._seed_two_accounts(auto_mode=True)
        repo = self.repo({"src/app.txt": "v0\n"})
        self._write_models_cfg(
            {
                "alpha@example.test": [
                    "gemini-4-hydrogen-high\tGemini 4 Hydrogen (High)",
                    "gemini-3.8-flash-high\tGemini 3.8 Flash (High)",
                ],
                "beta@example.test": [
                    "claude-sonnet-5-5-high\tClaude Sonnet 5.5 (High)",
                ],
            }
        )
        self._install_fake_agy()

        res = self._run_raw(
            "start",
            "--read-only",
            "--workdir",
            str(repo),
            "--thinking",
            "high",
            "must reject when no slot has neon",
        )
        self.assertNotEqual(res.returncode, 0, "expected rejection when all slots lack model")
        combined = res.stdout + res.stderr
        self.assertIn("没有 agy 账号支持所选模型 gemini-4-neon-high", combined)
        self.assertIn("alpha", combined)
        self.assertIn("Gemini 4 Hydrogen", combined)
        self.assertIn("beta", combined)
        self.assertIn("Claude Sonnet 5.5", combined)
        self.assertEqual(self._read_jsonl(self.calls_log), [], "must NOT launch agy when rejected")

    def test_stale_catalog_uses_old_cache_non_blocking_and_refreshes_in_background(self):
        """When catalog is >8h stale (same agy version), dispatch uses the old catalog
        immediately without waiting for slow `agy models`, while a detached background
        refresh updates the cache."""
        self._seed_two_accounts(auto_mode=True)
        repo = self.repo({"src/app.txt": "v0\n"})
        ultra = [
            "gemini-4-neon-high\tGemini 4 Neon (High)",
            "gemini-4-hydrogen-high\tGemini 4 Hydrogen (High)",
        ]
        # Background `agy models` sleeps 2.5s and then reports alpha now HAS Neon.
        self._write_models_cfg(
            {
                "alpha@example.test": {"sleep": 2.5, "rows": ultra},
                "beta@example.test": {"sleep": 2.5, "rows": ultra},
            }
        )
        self._install_fake_agy(version="1.5.20")

        # Seed a >8h stale cache where alpha lacks Neon and beta has Neon.
        stale_ep = int(time.time()) - (9 * 3600)
        qpath = self._quota_path()
        qpath.parent.mkdir(parents=True, exist_ok=True)
        qpath.write_text(
            json.dumps(
                {
                    "schemaVersion": 1,
                    "accounts": {
                        "alpha": {
                            "ok": True,
                            "fetchedEpoch": int(time.time()),
                            "entries": [
                                {"pool": "Gemini Models", "window": "fiveHour", "remainingPct": 95.0, "resetAt": "2099-01-01T00:00:00Z"},
                                {"pool": "Gemini Models", "window": "weekly", "remainingPct": 95.0, "resetAt": "2099-01-07T00:00:00Z"},
                            ],
                            "modelCatalog": [
                                {"id": "gemini-4-hydrogen-high", "name": "Gemini 4 Hydrogen (High)"}
                            ],
                            "availableModels": ["gemini-4-hydrogen-high"],
                            "modelCatalogUpdatedEpoch": stale_ep,
                            "modelCatalogUpdatedAt": "2026-11-29T00:00:00Z",
                            "modelCatalogAgyVersion": "1.5.20",
                        },
                        "beta": {
                            "ok": True,
                            "fetchedEpoch": int(time.time()),
                            "entries": [
                                {"pool": "Gemini Models", "window": "fiveHour", "remainingPct": 85.0, "resetAt": "2099-01-01T00:00:00Z"},
                                {"pool": "Gemini Models", "window": "weekly", "remainingPct": 85.0, "resetAt": "2099-01-07T00:00:00Z"},
                            ],
                            "modelCatalog": [
                                {"id": "gemini-4-neon-high", "name": "Gemini 4 Neon (High)"}
                            ],
                            "availableModels": ["gemini-4-neon-high"],
                            "modelCatalogUpdatedEpoch": stale_ep,
                            "modelCatalogUpdatedAt": "2026-11-29T00:00:00Z",
                            "modelCatalogAgyVersion": "1.5.20",
                        },
                    },
                }
            ),
            encoding="utf-8",
        )

        t_start = time.monotonic()
        start = self.cli(
            "start",
            "--read-only",
            "--workdir",
            str(repo),
            "--thinking",
            "high",
            "--json",
            "stale catalog must not block start",
        )
        elapsed = time.monotonic() - t_start
        self.assertEqual(start.returncode, 0, start.stderr)
        self.assertLess(
            elapsed,
            2.0,
            f"delegate start blocked {elapsed:.2f}s waiting for 2.5s stale `agy models`",
        )
        run_id = json.loads(start.stdout)["run"]
        st = self._wait_done(run_id)
        self.assertEqual(st.get("state"), "answered", st)
        # Old catalog excluded alpha -> picked beta!
        run_calls = self._read_jsonl(self.calls_log)
        self.assertEqual([c["account"] for c in run_calls], ["beta"])

        # Wait for the detached background `_agy-models-refresh` to finish updating alpha.
        doc_after = self.wait_json(
            qpath,
            lambda doc: "gemini-4-neon-high" in doc["accounts"]["alpha"].get("availableModels", []),
            timeout=15,
        )
        self.assertIn("gemini-4-neon-high", doc_after["accounts"]["alpha"].get("availableModels", []))

    def test_agy_version_change_invalidates_and_refetches_catalog(self):
        """When `agy --version` changes, cached catalogs from the old version are
        invalidated globally and re-fetched via `agy models`."""
        self._seed_two_accounts(auto_mode=True)
        repo = self.repo({"src/app.txt": "v0\n"})
        non_ultra = ["gemini-4-hydrogen-high\tGemini 4 Hydrogen (High)"]
        ultra = [
            "gemini-4-neon-high\tGemini 4 Neon (High)",
            "gemini-4-hydrogen-high\tGemini 4 Hydrogen (High)",
        ]
        self._write_models_cfg(
            {
                "alpha@example.test": non_ultra,
                "beta@example.test": ultra,
            }
        )
        self._install_fake_agy(version="1.5.20", pad_comment="v1")

        s1 = self.cli("start", "--read-only", "--workdir", str(repo), "--thinking", "high", "--json", "v1 run")
        self.assertEqual(s1.returncode, 0, s1.stderr)
        r1 = json.loads(s1.stdout)["run"]
        self._wait_done(r1)
        q1 = json.loads(self._quota_path().read_text(encoding="utf-8"))
        self.assertEqual(q1["accounts"]["alpha"]["modelCatalogAgyVersion"], "1.5.20")
        self.assertNotIn("gemini-4-neon-high", q1["accounts"]["alpha"]["availableModels"])

        # Upgrade agy binary to 1.5.21 (different content length + bumped mtime); alpha now has Neon.
        self._write_models_cfg(
            {
                "alpha@example.test": ultra,
                "beta@example.test": ultra,
            }
        )
        agy_bin = self._install_fake_agy(version="1.5.21", pad_comment="upgraded-version-1.5.21-payload")
        now_t = time.time() + 5
        os.utime(agy_bin, (now_t, now_t))

        s2 = self.cli("start", "--read-only", "--workdir", str(repo), "--thinking", "high", "--json", "v2 run")
        self.assertEqual(s2.returncode, 0, s2.stderr)
        r2 = json.loads(s2.stdout)["run"]
        self._wait_done(r2)
        q2 = json.loads(self._quota_path().read_text(encoding="utf-8"))
        self.assertEqual(q2["accounts"]["alpha"]["modelCatalogAgyVersion"], "1.5.21")
        self.assertIn("gemini-4-neon-high", q2["accounts"]["alpha"]["availableModels"])
        m_calls = self._read_jsonl(self.models_log)
        self.assertEqual(sorted(c["email"] for c in m_calls), ["alpha@example.test", "beta@example.test"])

    def test_new_run_runtime_unrecognized_model_invalidates_refetches_and_switches(self):
        """Even on a brand-new run, if an account loses a model inside the 8h cache window,
        binary unrecognized-model detection invalidates that slot, re-queries `agy models`,
        and falls back once to another eligible account."""
        self._seed_two_accounts(auto_mode=True)
        repo = self.repo({"src/app.txt": "v0\n"})
        ultra = [
            "gemini-4-neon-high\tGemini 4 Neon (High)",
            "gemini-4-hydrogen-high\tGemini 4 Hydrogen (High)",
        ]
        non_ultra = ["gemini-4-hydrogen-high\tGemini 4 Hydrogen (High)"]
        self._write_models_cfg(
            {
                "alpha@example.test": non_ultra,
                "beta@example.test": ultra,
            }
        )
        self._install_fake_agy(
            script_body=(
                "if acct == 'alpha':\n"
                "    sys.stderr.write('invalid model selection (--model \"gemini-4-neon-high\"): model gemini-4-neon-high is not recognized as a known model\\n')\n"
                "    sys.exit(1)\n"
                "emit_agy(f'recovered on {acct}')\n"
            ),
            version="1.5.20",
        )
        # Pre-seed fresh cache where both alpha (active, higher quota) and beta appear to have Neon.
        now_ep = int(time.time())
        qpath = self._quota_path()
        qpath.parent.mkdir(parents=True, exist_ok=True)
        qpath.write_text(
            json.dumps(
                {
                    "schemaVersion": 1,
                    "accounts": {
                        "alpha": {
                            "ok": True,
                            "fetchedEpoch": now_ep,
                            "entries": [
                                {"pool": "Gemini Models", "window": "fiveHour", "remainingPct": 95.0, "resetAt": "2099-01-01T00:00:00Z"},
                                {"pool": "Gemini Models", "window": "weekly", "remainingPct": 95.0, "resetAt": "2099-01-07T00:00:00Z"},
                            ],
                            "modelCatalog": [{"id": "gemini-4-neon-high", "name": "Gemini 4 Neon (High)"}],
                            "availableModels": ["gemini-4-neon-high"],
                            "modelCatalogUpdatedEpoch": now_ep,
                            "modelCatalogAgyVersion": "1.5.20",
                        },
                        "beta": {
                            "ok": True,
                            "fetchedEpoch": now_ep,
                            "entries": [
                                {"pool": "Gemini Models", "window": "fiveHour", "remainingPct": 85.0, "resetAt": "2099-01-01T00:00:00Z"},
                                {"pool": "Gemini Models", "window": "weekly", "remainingPct": 85.0, "resetAt": "2099-01-07T00:00:00Z"},
                            ],
                            "modelCatalog": [{"id": "gemini-4-neon-high", "name": "Gemini 4 Neon (High)"}],
                            "availableModels": ["gemini-4-neon-high"],
                            "modelCatalogUpdatedEpoch": now_ep,
                            "modelCatalogAgyVersion": "1.5.20",
                        },
                    },
                }
            ),
            encoding="utf-8",
        )

        s = self.cli("start", "--read-only", "--workdir", str(repo), "--thinking", "high", "--json", "runtime fallback")
        self.assertEqual(s.returncode, 0, s.stderr)
        run_id = json.loads(s.stdout)["run"]
        st = self._wait_done(run_id)
        self.assertEqual(st.get("state"), "answered", st)

        # Attempt 1 failed on alpha -> invalidated & re-fetched alpha -> retried once on beta -> succeeded!
        run_calls = self._read_jsonl(self.calls_log)
        self.assertEqual([c["account"] for c in run_calls], ["alpha", "beta"])
        m_calls = self._read_jsonl(self.models_log)
        self.assertEqual([c["email"] for c in m_calls], ["alpha@example.test"])
        q_after = json.loads(qpath.read_text(encoding="utf-8"))
        self.assertEqual(q_after["accounts"]["alpha"]["availableModels"], ["gemini-4-hydrogen-high"])

    def test_pick_model_with_real_1520_catalog_and_explicit_agy_bin_version(self):
        """`agy account status --models --agy-bin <ALT>` records ALT's version (not PATH's),
        and `agy account pick --model` handles both configured alias thinking and bare
        effort-less model ids against the real 1.5.20 catalog without spawning `agy`."""
        self._seed_two_accounts(auto_mode=True)
        non_ultra = [
            "gemini-4-hydrogen-high\tGemini 4 Hydrogen (High)",
            "gemini-3.8-flash-high\tGemini 3.8 Flash (High)",
        ]
        ultra = [l for l in REAL_MODELS_FIXTURE.splitlines() if l.strip()]
        self._write_models_cfg(
            {
                "alpha@example.test": non_ultra,
                "beta@example.test": ultra,
            }
        )
        # Default PATH agy reports 1.5.20, while explicit alt_agy reports 1.5.99.
        self._install_fake_agy(version="1.5.20", pad_comment="default-path")
        alt_dir = self.work / "alt-agy-bin"
        alt_dir.mkdir(exist_ok=True)
        alt_agy = alt_dir / "agy-alt"
        alt_agy.write_text(
            (self.work / "agy-bin/agy").read_text(encoding="utf-8").replace("'1.5.20'", "'1.5.99'"),
            encoding="utf-8",
        )
        alt_agy.chmod(0o755)

        st_refresh = self._run_raw(
            "agy", "account", "status", "--models", "--agy-bin", str(alt_agy), "--json"
        )
        self.assertEqual(st_refresh.returncode, 0, st_refresh.stderr)
        st_doc = json.loads(st_refresh.stdout)
        by_id = {a["id"]: a for a in st_doc["accounts"]}
        self.assertEqual(by_id["alpha"]["modelCatalog"]["agyVersion"], "1.5.99")
        self.assertEqual(by_id["beta"]["modelCatalog"]["agyVersion"], "1.5.99")

        # Configure alias with explicit thinking ("high") like real delegate configs.
        self.write_user_config(
            {
                "models": {
                    "neon": {"model": "agy/gemini-4-neon", "thinking": "high"},
                },
                "tiers": {"scout": "neon", "review": "neon", "write": "neon"},
            }
        )
        models_count_before = len(self._read_jsonl(self.models_log))

        # 1. Alias pick (resolves thinking="high" from config) -> excludes alpha, picks beta.
        p1 = self._run_raw("agy", "account", "pick", "--model", "neon", "--json")
        self.assertEqual(p1.returncode, 0, p1.stderr)
        d1 = json.loads(p1.stdout)
        self.assertEqual(d1["selected"], "beta", d1)
        self.assertEqual(d1["thinking"], "high", d1)
        self.assertEqual(d1["effectiveModel"], "gemini-4-neon-high", d1)

        # 2. Bare model id without thinking -> matches effort variants on beta, excludes alpha.
        p2 = self._run_raw("agy", "account", "pick", "--model", "agy/gemini-4-neon", "--json")
        self.assertEqual(p2.returncode, 0, p2.stderr)
        d2 = json.loads(p2.stdout)
        self.assertEqual(d2["selected"], "beta", d2)

        # 3. Explicit --thinking xhigh on flash (absent in 1.5.20) -> selected is None.
        p3 = self._run_raw(
            "agy", "account", "pick", "--model", "agy/gemini-3.8-flash", "--thinking", "xhigh", "--json"
        )
        self.assertEqual(p3.returncode, 0, p3.stderr)
        d3 = json.loads(p3.stdout)
        self.assertIsNone(d3["selected"], d3)

        # Pick remains strictly read-only (0 additional `agy models` invocations).
        self.assertEqual(len(self._read_jsonl(self.models_log)), models_count_before)


if __name__ == "__main__":
    unittest.main()
