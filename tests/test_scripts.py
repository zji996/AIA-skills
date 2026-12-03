import importlib.util
import json
import os
import re
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
INSTALL = ROOT / "scripts/install.sh"
CHECK = ROOT / "scripts/check.sh"
VERIFY = ROOT / "scripts/verify.sh"
INSTALL_HOOKS = ROOT / "scripts/install-git-hooks.sh"
BOOTSTRAP = ROOT / "scripts/bootstrap.sh"
SNAPSHOT = ROOT / "skills/agent-handoff/scripts/handoff-snapshot.sh"
AUDIT = ROOT / "skills/repo-governance/scripts/audit-context.py"
ADR_INDEX = ROOT / "skills/repo-governance/scripts/adr-index.py"
ADR_ARCHIVE = ROOT / "skills/repo-governance/scripts/adr-archive.py"

EXPECTED_SKILLS = (
    "agent-handoff",
    "agent-interface-design",
    "iteration-speed",
    "openai-image-gen",
    "repo-governance",
    "scroll-gesture",
)


class ScriptTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="aia-scripts-")
        self.addCleanup(self.temp.cleanup)
        self.work = Path(self.temp.name)

    def run_script(self, script, *args, env=None, input=None):
        base = dict(env if env is not None else os.environ)
        return subprocess.run([str(script), *map(str, args)], cwd=self.work, env=base, input=input,
                              capture_output=True, text=True, timeout=15)

    def test_install_rejects_traversal_without_touching_existing_data(self):
        home = self.work / "home"
        sentinel = home / ".agents" / "keep.txt"
        sentinel.parent.mkdir(parents=True)
        sentinel.write_text("keep")
        result = self.run_script(INSTALL, "..", env={**os.environ, "HOME": str(home)})
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(sentinel.read_text(), "keep")
        self.assertFalse((home / ".kilo").exists())

    def test_install_is_idempotent_and_never_removes_directories(self):
        home = self.work / "home"
        env = {**os.environ, "HOME": str(home)}
        for _ in range(2):
            self.assertEqual(self.run_script(INSTALL, "agent-handoff", env=env).returncode, 0)
        link = home / ".agents/skills/agent-handoff"
        self.assertEqual(link.resolve(), ROOT / "skills/agent-handoff")
        link.unlink()
        link.mkdir()
        (link / "keep.txt").write_text("keep")
        result = self.run_script(INSTALL, "--force", "agent-handoff", env=env)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual((link / "keep.txt").read_text(), "keep")

    def test_install_force_replaces_only_foreign_links(self):
        home = self.work / "home"
        link = home / ".agents/skills/agent-handoff"
        link.parent.mkdir(parents=True)
        link.symlink_to(self.work / "another-skill")
        env = {**os.environ, "HOME": str(home)}
        self.assertNotEqual(self.run_script(INSTALL, "agent-handoff", env=env).returncode, 0)
        self.assertEqual(os.readlink(link), str(self.work / "another-skill"))
        self.assertEqual(self.run_script(INSTALL, "agent-handoff", "--force", env=env).returncode, 0)
        self.assertEqual(link.resolve(), ROOT / "skills/agent-handoff")

    def test_install_installs_six_skills_prunes_legacy_delegate_and_preserves_rway(self):
        home = self.work / "home"
        shared = home / ".agents/skills"
        shared.mkdir(parents=True)
        # Legacy symlinks & copies owned by this repository (now removed after delegate moved to rway).
        (shared / "delegate").symlink_to(ROOT / "skills/delegate")
        (shared / "agent-delegation").symlink_to(ROOT / "skills/agent-delegation")
        (home / ".codex/skills").mkdir(parents=True)
        (home / ".codex/skills/delegate").symlink_to(ROOT / "skills/delegate")
        legacy_copy = home / ".claude/skills/delegate"
        legacy_copy.mkdir(parents=True)
        (legacy_copy / ".aia-skills-install").write_text(f"source={ROOT / 'skills'}\nversion=6.67.0\ncommit=abc\n")
        # Renamed skill whose checkout still holds a cache directory after removal.
        leftover = ROOT / f"skills/zz-renamed-skill-test-{os.getpid()}"
        (leftover / "scripts/__pycache__").mkdir(parents=True)
        self.addCleanup(shutil.rmtree, leftover, True)
        (home / ".codex/skills/pi-delegation").symlink_to(leftover)

        # External rway skill symlinks & ~/.local/bin/{rway,delegate} must never be pruned or modified.
        ext_rway_skill = self.work / "external-rway/skill"
        ext_rway_skill.mkdir(parents=True)
        (ext_rway_skill / "SKILL.md").write_text("---\nname: rway\n---\n")
        for parent in (".agents/skills", ".claude/skills", ".gemini/config/skills"):
            (home / parent).mkdir(parents=True, exist_ok=True)
            (home / parent / "rway").symlink_to(ext_rway_skill)
        (home / ".rpi/agent/skills").mkdir(parents=True, exist_ok=True)
        (home / ".rpi/agent/skills/delegate").symlink_to(ext_rway_skill)
        local_bin = home / ".local/bin"
        local_bin.mkdir(parents=True)
        for name in ("rway", "delegate"):
            (local_bin / name).write_text(f"#!/bin/sh\necho {name}\n")

        env = {**os.environ, "HOME": str(home)}
        result = self.run_script(INSTALL, env=env)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("Installed 6 skills.", result.stdout)
        self.assertIn("[Pruned]", result.stdout)

        # All 6 retained skills are installed into all 4 primary directories.
        for primary in (".agents/skills", ".claude/skills", ".gemini/config/skills", ".rpi/agent/skills"):
            for skill in EXPECTED_SKILLS:
                self.assertEqual((home / primary / skill).resolve(), ROOT / "skills" / skill)

        # Legacy aia-skills-owned delegate links/copies and leftovers are pruned.
        self.assertFalse((shared / "delegate").is_symlink())
        self.assertFalse((shared / "agent-delegation").is_symlink())
        self.assertFalse((home / ".codex/skills/delegate").is_symlink())
        self.assertFalse((home / ".codex/skills/pi-delegation").is_symlink())
        self.assertFalse(legacy_copy.exists())
        self.assertFalse((home / ".codex/skills/repo-governance").exists())
        self.assertFalse((home / ".kilo/skills/repo-governance").exists())

        # External rway links, external delegate link, and ~/.local/bin/{rway,delegate} stay intact.
        for parent in (".agents/skills", ".claude/skills", ".gemini/config/skills"):
            rway_link = home / parent / "rway"
            self.assertTrue(rway_link.is_symlink())
            self.assertEqual(rway_link.resolve(), ext_rway_skill)
        ext_del = home / ".rpi/agent/skills/delegate"
        self.assertTrue(ext_del.is_symlink())
        self.assertEqual(ext_del.resolve(), ext_rway_skill)
        for name in ("rway", "delegate"):
            self.assertEqual((local_bin / name).read_text(), f"#!/bin/sh\necho {name}\n")

        # Skills declaring `exclude-agents: pi` skip ~/.agents/skills and ~/.rpi/agent/skills.
        mini_repo = self.work / "mini-pi-exclude"
        (mini_repo / "scripts").mkdir(parents=True)
        shutil.copy2(INSTALL, mini_repo / "scripts/install.sh")
        (mini_repo / "skills/no-pi").mkdir(parents=True)
        (mini_repo / "skills/no-pi/SKILL.md").write_text(
            "---\nname: no-pi\ndescription: 测试时使用。Use when testing.\n"
            "metadata:\n  version: \"1.0.0\"\n  exclude-agents: pi\n---\n"
        )
        home_ex = self.work / "home-ex-pi"
        res_ex = self.run_script(mini_repo / "scripts/install.sh", "no-pi", env={**os.environ, "HOME": str(home_ex)})
        self.assertEqual(res_ex.returncode, 0, res_ex.stdout + res_ex.stderr)
        self.assertFalse((home_ex / ".agents/skills/no-pi").exists())
        self.assertFalse((home_ex / ".rpi/agent/skills/no-pi").exists())
        for directory in (".codex", ".cursor", ".claude", ".kilo"):
            self.assertEqual((home_ex / directory / "skills/no-pi").resolve(), mini_repo / "skills/no-pi")

    def test_install_removes_redundant_links_and_uninstalls_only_owned(self):
        home = self.work / "home"
        kilo = home / ".kilo/skills"
        kilo.mkdir(parents=True)
        (kilo / "repo-governance").symlink_to(ROOT / "skills/repo-governance")
        foreign = home / ".agents/skills/foreign"
        foreign.mkdir(parents=True)
        env = {**os.environ, "HOME": str(home)}
        self.assertEqual(self.run_script(INSTALL, "repo-governance", env=env).returncode, 0)
        self.assertFalse((kilo / "repo-governance").is_symlink())
        result = self.run_script(INSTALL, "--uninstall", env=env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse((home / ".agents/skills/repo-governance").is_symlink())
        self.assertFalse((home / ".claude/skills/repo-governance").is_symlink())
        self.assertTrue(foreign.is_dir())

    def test_install_copy_mode_reports_outdated_and_switches_back_to_link(self):
        home = self.work / "home"
        env = {**os.environ, "HOME": str(home)}
        self.assertEqual(self.run_script(INSTALL, "--copy", "agent-handoff", env=env).returncode, 0)
        copy = home / ".agents/skills/agent-handoff"
        self.assertTrue(copy.is_dir() and not copy.is_symlink())
        marker = (copy / ".aia-skills-install").read_text()
        self.assertIn(f"source={ROOT / 'skills'}", marker)
        self.assertIn("version=2.1.3", marker)
        self.assertTrue((copy / "scripts/handoff-snapshot.sh").is_file())
        self.assertNotIn("outdated", self.run_script(INSTALL, "--status", env=env).stdout)
        (copy / ".aia-skills-install").write_text(marker.replace("version=2.1.3", "version=0.1.0"))
        self.assertIn("outdated", self.run_script(INSTALL, "--status", env=env).stdout)
        self.assertEqual(self.run_script(INSTALL, "agent-handoff", env=env).returncode, 0)
        self.assertEqual(copy.resolve(), ROOT / "skills/agent-handoff")
        self.assertTrue(copy.is_symlink())

    def test_install_recovers_copy_and_link_after_replacement_failure(self):
        home = self.work / "home"
        env = {**os.environ, "HOME": str(home)}
        dest = home / ".agents/skills/agent-handoff"
        self.assertEqual(self.run_script(INSTALL, "--copy", "agent-handoff", env=env).returncode, 0)
        (dest / "sentinel").write_text("old copy")
        failed = {**env, "AIA_SKILLS_TEST_FAIL_REPLACE": "after_backup"}
        for args in (("--copy", "agent-handoff"), ("agent-handoff",)):
            result = self.run_script(INSTALL, *args, env=failed)
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual((dest / "sentinel").read_text(), "old copy")
            self.assertFalse(dest.is_symlink())
            self.assertEqual(list(dest.parent.glob(".agent-handoff.stage.*")), [])

    def test_install_recovers_link_after_replacement_failure(self):
        home = self.work / "home"
        env = {**os.environ, "HOME": str(home)}
        dest = home / ".agents/skills/agent-handoff"
        self.assertEqual(self.run_script(INSTALL, "agent-handoff", env=env).returncode, 0)
        result = self.run_script(INSTALL, "--copy", "agent-handoff",
                                 env={**env, "AIA_SKILLS_TEST_FAIL_REPLACE": "after_backup"})
        self.assertNotEqual(result.returncode, 0)
        self.assertTrue(dest.is_symlink())
        self.assertEqual(dest.resolve(), ROOT / "skills/agent-handoff")

    def test_bootstrap_clones_with_fallback_then_updates(self):
        upstream = self.work / "upstream"
        for part in ("scripts", "skills"):
            shutil.copytree(ROOT / part, upstream / part, ignore=shutil.ignore_patterns("__pycache__"))
        git_env = {**os.environ, "GIT_AUTHOR_NAME": "t", "GIT_AUTHOR_EMAIL": "t@t",
                   "GIT_COMMITTER_NAME": "t", "GIT_COMMITTER_EMAIL": "t@t"}
        for args in (["init", "-q", "-b", "main"], ["add", "-A"], ["commit", "-q", "-m", "v1"]):
            subprocess.run(["git", "-C", str(upstream), *args], env=git_env, check=True, capture_output=True)
        home = self.work / "home"
        checkout = self.work / "checkout"
        env = {**git_env, "HOME": str(home), "AIA_SKILLS_PRIMARY": str(self.work / "missing.git"),
               "AIA_SKILLS_MIRROR": str(upstream)}
        result = self.run_script(BOOTSTRAP, "--dir", checkout, "agent-handoff", env=env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Clone failed", result.stderr)
        self.assertEqual((home / ".agents/skills/agent-handoff").resolve(), checkout / "skills/agent-handoff")
        (upstream / "NEW.md").write_text("update\n")
        for args in (["add", "-A"], ["commit", "-q", "-m", "v2"]):
            subprocess.run(["git", "-C", str(upstream), *args], env=git_env, check=True, capture_output=True)
        result = self.run_script(BOOTSTRAP, "--dir", checkout, "agent-handoff", env=env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue((checkout / "NEW.md").is_file())
        (self.work / "occupied").mkdir()
        result = self.run_script(BOOTSTRAP, "--dir", self.work / "occupied", env=env)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("not a git checkout", result.stderr)

    def test_check_rejects_invalid_metadata_and_links(self):
        repository = self.work / "repository"
        (repository / "scripts").mkdir(parents=True)
        shutil.copy2(CHECK, repository / "scripts/check.sh")
        skill = repository / "skills/example"
        skill.mkdir(parents=True)
        (repository / "evals").mkdir()
        (repository / "evals/example.md").write_text("# example\n")
        (repository / "README.md").write_text("| **`example`** | `skills/example/` | example |\n")
        skill_file = skill / "SKILL.md"
        skill_file.write_text("---\nname: example\ndescription: 测试时使用。Use when testing.\nmetadata:\n  version: \"1.0.0\"\n---\n\n# Example\n")
        check = repository / "scripts/check.sh"
        self.assertEqual(self.run_script(check).returncode, 0)
        skill_file.write_text("---\nname: example\ndescription: 测试时使用\nmetadata:\n  version: \"1.0.0\"\n---\n")
        result = self.run_script(check)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Chinese and English", result.stderr)
        skill_file.write_text("---\nname: example\ndescription: usable\n---\n\nrun ./skills/example/x.sh\n")
        result = self.run_script(check)
        self.assertIn("say when to use", result.stderr)
        self.assertIn("repo-relative", result.stderr)
        skill_file.write_text("---\nname: example\ndescription: 测试时使用\nmetadata:\n  version: \"1.0\"\n  exclude-agents: bogus\n---\n")
        result = self.run_script(check)
        self.assertIn("unknown agent", result.stderr)
        self.assertIn("metadata.version", result.stderr)
        (repository / "evals/example.md").unlink()
        self.assertIn("missing evals", self.run_script(check).stderr)
        skill_file.write_text("---\nname: example-other\ndescription: usable\n---\n\n[bad](missing.md)\n")
        result = self.run_script(check)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("frontmatter name", result.stderr)
        self.assertIn("broken link", result.stderr)
        skill_file.write_text("---\nname: [unterminated\ndescription: usable\n---\n")
        self.assertIn("invalid YAML", self.run_script(check).stderr)
        (repository / "README.md").write_text("# Empty index\n")
        self.assertIn("missing skill index", self.run_script(check).stderr)

    def test_check_rejects_flaky_timing_antipatterns(self):
        repository = self.work / "timing-gate"
        (repository / "scripts").mkdir(parents=True)
        shutil.copy2(CHECK, repository / "scripts/check.sh")
        skill = repository / "skills/example"
        skill.mkdir(parents=True)
        (repository / "evals").mkdir()
        (repository / "evals/example.md").write_text("# example\n")
        (repository / "README.md").write_text("| **`example`** | `skills/example/` | example |\n")
        (skill / "SKILL.md").write_text(
            "---\nname: example\ndescription: 测试时使用。Use when testing.\nmetadata:\n  version: \"1.0.0\"\n---\n"
        )
        (repository / "tests").mkdir()
        sample = repository / "tests/test_sample.py"
        check = repository / "scripts/check.sh"

        # All 5 antipatterns (and empty exemption reason) must fail.
        sample.write_text(
            "import os, time\n"
            "def test_bad(self, p, pid):\n"
            "    time.sleep(0.1)\n"
            "    time.sleep(0.2)  # sleep-ok:\n"
            "    while time.time() < 10:\n"
            "        pass\n"
            "    self.assertLess(elapsed, 0.5)\n"
            "    self.assertLess(best_ms, 50.0)\n"
            "    self.until(lambda: 'x' in p.read_text(), 'x')\n"
            "    os.kill(pid, 0)\n"
        )
        res = self.run_script(check)
        self.assertNotEqual(res.returncode, 0, res.stdout + res.stderr)
        for token in (
            "bare time.sleep()",
            "hand-written time.time() polling loop",
            "tight wall-clock assertion (< 0.5)",
            "tight wall-clock assertion (< 50.0)",
            "until(...read_text())",
            "bare os.kill(pid, 0)",
        ):
            self.assertIn(token, res.stderr)
        # Both unannotated and empty `# sleep-ok:` lines are rejected.
        self.assertEqual(res.stderr.count("bare time.sleep()"), 2, res.stderr)

        # Documented exemptions with reasons and helper-level sleeps pass.
        sample.write_text(
            "import os, time\n"
            "def helper_wait():\n"
            "    time.sleep(0.05)\n"
            "def test_good(self, p, pid):\n"
            "    time.sleep(0.2)  # sleep-ok: negative window check\n"
            "    while time.time() < 10:  # poll-ok: synthetic fixture\n"
            "        break\n"
            "    self.assertLess(elapsed, 0.5)  # wall-clock-ok: benchmark\n"
            "    self.assertLess(elapsed, 2.0)\n"
            "    self.until(lambda: 'x' in p.read_text(), 'x')  # until-ok: pre-existing file\n"
            "    os.kill(pid, 0)  # kill-ok: direct probe check\n"
        )
        ok = self.run_script(check)
        self.assertEqual(ok.returncode, 0, ok.stdout + ok.stderr)

    def test_check_budget_overage_warns_and_exits_zero_unless_strict(self):
        repository = self.work / "budget-repo"
        (repository / "scripts").mkdir(parents=True)
        shutil.copy2(CHECK, repository / "scripts/check.sh")
        gov_scripts = repository / "skills/repo-governance/scripts"
        gov_scripts.mkdir(parents=True)
        shutil.copy2(AUDIT, gov_scripts / "audit-context.py")
        (repository / "evals").mkdir()
        (repository / "evals/repo-governance.md").write_text("# repo-governance\n")
        (repository / "README.md").write_text(
            "| **`repo-governance`** | `skills/repo-governance/` | gov |\n"
        )
        (repository / ".repo-governance.json").write_text(
            json.dumps({"budgets": {"skills/*/SKILL.md": 10}})
        )
        skill_file = repository / "skills/repo-governance/SKILL.md"
        skill_file.write_text(
            "---\nname: repo-governance\n"
            "description: 测试时使用。Use when testing.\n"
            "metadata:\n  version: \"1.0.0\"\n---\n\n"
            + ("超出预算的内容测试。" * 20) + "\n",
            encoding="utf-8",
        )
        check = repository / "scripts/check.sh"

        # Default: budget overage prints WARN but exits 0.
        advisory = self.run_script(check)
        self.assertEqual(advisory.returncode, 0, advisory.stdout + advisory.stderr)
        self.assertIn("WARN skills/repo-governance/SKILL.md", advisory.stdout)

        # --strict flag: fails with exit 1.
        strict_flag = self.run_script(check, "--strict")
        self.assertNotEqual(strict_flag.returncode, 0, strict_flag.stdout)
        self.assertIn("WARN skills/repo-governance/SKILL.md", strict_flag.stdout)

        # AIA_SKILLS_STRICT_BUDGET=1 env var: fails with exit 1.
        strict_env = self.run_script(check, env={**os.environ, "AIA_SKILLS_STRICT_BUDGET": "1"})
        self.assertNotEqual(strict_env.returncode, 0, strict_env.stdout)
        self.assertIn("WARN skills/repo-governance/SKILL.md", strict_env.stdout)

        # True correctness error (broken link) still fails in default mode.
        skill_file.write_text(
            skill_file.read_text(encoding="utf-8") + "\n[broken](missing.md)\n",
            encoding="utf-8",
        )
        broken = self.run_script(check)
        self.assertNotEqual(broken.returncode, 0)
        self.assertIn("broken link", broken.stderr)

    def test_verify_runs_gates_in_order_and_stops_on_failure(self):
        repo = self.work / "gate"
        (repo / "scripts").mkdir(parents=True)
        shutil.copy2(VERIFY, repo / "scripts/verify.sh")
        check = repo / "scripts/check.sh"
        check.write_text('#!/bin/sh\necho check >> "$GATE_LOG"\n[ "$FAIL_GATE" != check ]\n')
        check.chmod(0o755)
        fake = self.work / "gate-bin"
        fake.mkdir()
        py = fake / "python3"
        py.write_text(
            '#!/bin/sh\n'
            'echo python3 >> "$GATE_LOG"\n'
            '[ "$FAIL_GATE" != python3 ]\n'
        )
        py.chmod(0o755)
        log = self.work / "gate.log"
        env = {**os.environ, "PATH": f"{fake}:{os.environ['PATH']}", "GATE_LOG": str(log)}
        for failure, expected in (("check", ["check"]), ("python3", ["check", "python3"]),
                                  ("none", ["check", "python3"])):
            with self.subTest(failure=failure):
                log.unlink(missing_ok=True)
                result = self.run_script(repo / "scripts/verify.sh", env={**env, "FAIL_GATE": failure})
                self.assertEqual(result.returncode == 0, failure == "none", result.stderr)
                self.assertEqual(log.read_text().splitlines(), expected)

    def test_install_git_hooks_is_local_idempotent_and_pre_push_runs_verify(self):
        repo = self.git_repo()
        (repo / "scripts").mkdir()
        (repo / ".githooks").mkdir()
        shutil.copy2(INSTALL_HOOKS, repo / "scripts/install-git-hooks.sh")
        shutil.copy2(ROOT / ".githooks/pre-push", repo / ".githooks/pre-push")
        verify = repo / "scripts/verify.sh"
        verify.write_text('#!/bin/sh\nprintf called > "$HOOK_LOG"\n')
        verify.chmod(0o755)
        for _ in range(2):
            self.assertEqual(self.run_script(repo / "scripts/install-git-hooks.sh").returncode, 0)
        config = subprocess.run(["git", "-C", str(repo), "config", "--local", "--get", "core.hooksPath"],
                                capture_output=True, text=True, check=True)
        self.assertEqual(config.stdout.strip(), ".githooks")
        log = self.work / "hook.log"
        result = self.run_script(repo / ".githooks/pre-push", env={**os.environ, "HOOK_LOG": str(log)})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(log.read_text(), "called")

    def git_repo(self):
        repo = self.work / "repo"
        repo.mkdir()
        env = {**os.environ, "GIT_AUTHOR_NAME": "t", "GIT_AUTHOR_EMAIL": "t@t", "GIT_COMMITTER_NAME": "t",
               "GIT_COMMITTER_EMAIL": "t@t"}
        for args in (["init", "-q"], ["commit", "-q", "--allow-empty", "-m", "first commit"]):
            subprocess.run(["git", "-C", str(repo), *args], env=env, check=True, capture_output=True)
        return repo

    def test_handoff_snapshot_collects_facts(self):
        repo = self.git_repo()
        (repo / "AGENTS.md").write_text("# rules\n")
        run = repo / ".local/run/pi/20260101-000000-review"
        run.mkdir(parents=True)
        (run / "meta.json").write_text("{}")
        (run / "exit_code").write_text("0")
        fallback_env = {
            **os.environ,
            "DELEGATE_BIN": "",
            "DELEGATE_COLAB_STATUS_FILE": str(self.work / "no-colab-status.json"),
        }
        result = self.run_script(SNAPSHOT, "--repo", repo, env=fallback_env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("first commit", result.stdout)
        self.assertIn("`AGENTS.md`", result.stdout)
        self.assertIn("?? AGENTS.md", result.stdout)
        self.assertIn("20260101-000000-review 已结束，结果未读取", result.stdout)
        new_run = repo / ".local/run/delegate/20260102-000000-build"
        new_run.mkdir(parents=True)
        (new_run / "meta.json").write_text("{}")
        (new_run / "exit_code").write_text("0")
        self.assertIn("20260102-000000-build 已结束，结果未读取",
                      self.run_script(SNAPSHOT, "--repo", repo, env=fallback_env).stdout)
        (new_run / ".delivered").touch()
        (run / ".delivered").touch()
        self.assertNotIn("review", self.run_script(SNAPSHOT, "--repo", repo, env=fallback_env).stdout)
        tree = repo.parent / "wt"
        tree.mkdir()
        # Any JSON formatting: the Python delegate writes ", "/": ", the Rust one compact separators.
        for separators in ((", ", ": "), (",", ":")):
            meta = {"mode": "write", "worktree": {"source": str(repo), "path": str(tree)}}
            (run / "meta.json").write_text(json.dumps(meta, separators=separators))
            out = self.run_script(SNAPSHOT, "--repo", repo, env=fallback_env).stdout
            self.assertIn(f"20260101-000000-review 的 worktree 改动未合并：{tree}", out)
            self.assertIn("delegate land 或 clean", out)
            (run / "meta.json").write_text(json.dumps({**meta, "mode": "read-only"}, separators=separators))
            self.assertNotIn("未合并", self.run_script(SNAPSHOT, "--repo", repo, env=fallback_env).stdout)  # a snapshot to read
            (run / "meta.json").write_text(json.dumps(meta, separators=separators))
        (run / ".applied").touch()
        self.assertNotIn("review", self.run_script(SNAPSHOT, "--repo", repo, env=fallback_env).stdout)

    def test_handoff_snapshot_decodes_escaped_worktree_path(self):
        repo = self.git_repo()
        tree = self.work / 'tree-"quote"-\\backslash'
        tree.mkdir()
        run = repo / ".local/run/delegate/escaped"
        run.mkdir(parents=True)
        (run / "meta.json").write_text(json.dumps({"mode": "write", "worktree": {"path": str(tree)}}))
        (run / "exit_code").write_text("0")
        (run / ".delivered").touch()
        fallback_env = {
            **os.environ,
            "DELEGATE_BIN": "",
            "DELEGATE_COLAB_STATUS_FILE": str(self.work / "no-colab-status.json"),
        }
        result = self.run_script(SNAPSHOT, "--repo", repo, env=fallback_env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"escaped 的 worktree 改动未合并：{tree}", result.stdout)

    def test_handoff_snapshot_uses_board_resume_and_flags_active_colab(self):
        repo = self.git_repo()
        mock_delegate = self.work / "mock-delegate"
        mock_delegate.write_text(
            "#!/usr/bin/env bash\n"
            "if [ \"${1:-}\" = \"board\" ] && [ \"${2:-}\" = \"--resume\" ]; then\n"
            "  echo 'Board 恢复摘要 · 推进中卡片 1 · 待合入交付 0'\n"
            "  echo '- [W01] 示例卡片 · 推进中'\n"
            "  exit 0\n"
            "fi\n"
            "exit 1\n"
        )
        mock_delegate.chmod(0o755)
        colab_file = self.work / "colab-status.json"
        colab_file.write_text(json.dumps({
            "balance": 88.5,
            "usageRate": 1.96,
            "activeAssignments": 1,
            "sessions": [{"name": "train-a100", "gpu": "A100", "runName": "exp-1"}],
        }))
        env = {
            **os.environ,
            "DELEGATE_BIN": str(mock_delegate),
            "DELEGATE_COLAB_STATUS_FILE": str(colab_file),
        }
        result = self.run_script(SNAPSHOT, "--repo", repo, env=env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("委派推进链（delegate board --resume）", result.stdout)
        self.assertIn("Board 恢复摘要 · 推进中卡片 1", result.stdout)
        self.assertIn("Colab 活跃 GPU", result.stdout)
        self.assertIn("活跃实例 1 个", result.stdout)
        self.assertIn("delegate colab stop", result.stdout)

        # Idle Colab should not emit the active GPU warning.
        colab_file.write_text(json.dumps({"balance": 88.5, "usageRate": 0.0, "activeAssignments": 0, "sessions": []}))
        idle_result = self.run_script(SNAPSHOT, "--repo", repo, env=env)
        self.assertEqual(idle_result.returncode, 0, idle_result.stderr)
        self.assertNotIn("Colab 活跃 GPU", idle_result.stdout)

        # Non-numeric or malformed colab-status.json must degrade silently without aborting the ledger.
        for bad_payload in (
            json.dumps({
                "balance": "not-a-number",
                "usageRate": "unknown",
                "activeAssignments": "unknown",
                "accounts": [{"activeAssignments": "bad", "balance": "bad"}],
            }),
            "{broken-json",
        ):
            colab_file.write_text(bad_payload)
            bad_res = self.run_script(SNAPSHOT, "--repo", repo, env=env)
            self.assertEqual(bad_res.returncode, 0, bad_res.stderr)
            self.assertIn("验证状态：", bad_res.stdout)
            self.assertIn("下一步行动：", bad_res.stdout)
            self.assertNotIn("Colab 活跃 GPU", bad_res.stdout)

    def test_audit_context_reports_drift(self):
        repo = self.git_repo()
        result = self.run_script(AUDIT, "--repo", repo)
        self.assertEqual(result.returncode, 1)
        self.assertIn("AGENTS.md: missing", result.stdout)
        self.assertIn(".local/ is not ignored", result.stdout)
        (repo / ".gitignore").write_text(".local/\n")
        (repo / "AGENTS.md").write_text("line\n" * 5 + "[doc](docs/missing.md)\n")
        (repo / "docs").mkdir()
        (repo / "docs/current.md").write_text("# 下一步\n" + "".join(f"{i}. item\n" for i in range(1, 8)) +
                                               "# Notes\n- not counted\n")
        result = self.run_script(AUDIT, "--repo", repo, "--max-entry-tokens", "3")
        self.assertRegex(result.stdout, r"AGENTS.md: ~\d+ tokens \(> 3\)")
        self.assertIn("broken link: docs/missing.md", result.stdout)
        self.assertIn("7 next actions", result.stdout)
        (repo / "AGENTS.md").write_text("# ok\n")
        (repo / "docs/current.md").write_text("# Next steps\n- one\n")
        result = self.run_script(AUDIT, "--repo", repo)
        self.assertEqual(result.returncode, 0, result.stdout)

    def test_audit_context_reports_bloat_and_names_that_do_not_exist(self):
        repo = self.git_repo()
        (repo / ".gitignore").write_text(".local/\n")
        (repo / "Makefile").write_text("check:\n\ttrue\ndev-up dev-down:\n\ttrue\n")
        (repo / "src/pkg").mkdir(parents=True)
        (repo / "src/pkg/mod.py").write_text("")
        (repo / "docs/decision").mkdir(parents=True)
        (repo / "docs/decision/0001-a.md").write_text("# a\n")
        (repo / "AGENTS.md").write_text(
            "Run `make check`, `make dev-up`, `make te-*` and `make gone`.\n"
            "See `src/pkg/mod.py`, `pkg/mod.py`, `src/pkg/old.py`, `src/missing/`, `async/await`, `3/5`, "
            "`.local/plan/plan.md`, `a/.../b`.\n"
            "```bash\nmake vanished\n```\n")
        (repo / "docs/current.md").write_text(
            "# Now\nRead `decision/0001-a.md`.\n" + "".join(f"- 2026-01-0{i} shipped\n" for i in range(1, 8))
            + "x" * 11 * 1024 + "\n")
        out = self.run_script(AUDIT, "--repo", repo).stdout
        self.assertRegex(out, r"docs/current.md: ~\d+ tokens \(> 2500\)")
        self.assertIn("docs/current.md: 7 dated entries (> 5)", out)
        missing = sorted(re.findall(r"names `([^`]+)`", out))
        self.assertEqual(missing, ["make gone", "make vanished", "src/missing/", "src/pkg/old.py"])
        out = self.run_script(AUDIT, "--repo", repo, "--max-current-kb", "16", "--max-dated-items", "10").stdout
        self.assertNotIn("KB (>", out)
        self.assertNotIn("dated entries", out)

    def test_audit_token_estimate_counts_cjk_ascii_and_mixed_text(self):
        spec = importlib.util.spec_from_file_location("audit_context", AUDIT)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        self.assertEqual(module.estimate_tokens("中文かな한글，。"), 8)
        self.assertEqual(module.estimate_tokens("abcde"), 2)
        self.assertEqual(module.estimate_tokens("中abcde文"), 4)

    def test_audit_config_glob_cli_override_and_report(self):
        repo = self.git_repo()
        (repo / "AGENTS.md").write_text("abcd" * 8)
        (repo / "docs").mkdir()
        (repo / "docs/current.md").write_text("abcd" * 4)
        (repo / "skills/demo").mkdir(parents=True)
        (repo / "skills/demo/SKILL.md").write_text("中文" * 6)
        (repo / ".repo-governance.json").write_text(json.dumps({
            "budgets": {"AGENTS.md": 7, "docs/current.md": 3, "skills/*/SKILL.md": 10},
            "maxNextActions": 1,
        }))
        result = self.run_script(AUDIT, "--repo", repo, "--only", "entry,current,budget")
        self.assertIn("AGENTS.md: ~8 tokens (> 7)", result.stdout)
        self.assertIn("docs/current.md: ~4 tokens (> 3)", result.stdout)
        self.assertIn("skills/demo/SKILL.md: ~12 tokens (> 10)", result.stdout)
        result = self.run_script(AUDIT, "--repo", repo, "--only", "entry,current,budget",
                                 "--max-entry-tokens", "9", "--max-current-tokens", "5",
                                 "--fail-on", "budget")
        self.assertNotIn("AGENTS.md: ~", result.stdout)
        self.assertNotIn("docs/current.md: ~", result.stdout)
        self.assertIn("skills/demo/SKILL.md: ~12 tokens", result.stdout)
        self.assertEqual(result.returncode, 1)
        result = self.run_script(AUDIT, "--repo", repo, "--report")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertLess(result.stdout.index("skills/demo/SKILL.md"), result.stdout.index("AGENTS.md"))
        self.assertIn("every-session baseline: ~12 tokens", result.stdout)

    def test_audit_exact_budget_overrides_a_glob_written_after_it(self):
        repo = self.git_repo()
        (repo / "AGENTS.md").write_text("ok")
        (repo / "docs").mkdir()
        (repo / "docs/big.md").write_text("abcd" * 20)
        (repo / ".repo-governance.json").write_text(
            '{"budgets": {"docs/big.md": 30, "docs/*.md": 5}}')
        result = self.run_script(AUDIT, "--repo", repo, "--report")
        self.assertIn("docs/big.md: ~20 tokens / 30", result.stdout)

    def test_audit_counts_a_symlinked_entry_file_once(self):
        repo = self.git_repo()
        (repo / "AGENTS.md").write_text("abcd" * 8)
        (repo / "CLAUDE.md").symlink_to("AGENTS.md")
        result = self.run_script(AUDIT, "--repo", repo, "--report")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("every-session baseline: ~8 tokens", result.stdout)
        self.assertNotIn("CLAUDE.md", result.stdout)

    def test_audit_only_and_configured_current_limits(self):
        repo = self.git_repo()
        (repo / "AGENTS.md").write_text("ok")
        (repo / "docs").mkdir()
        (repo / "docs/current.md").write_text("# Next steps\n- one\n- two\n- 2026-01-01 done\n")
        (repo / ".repo-governance.json").write_text(json.dumps({
            "maxNextActions": 1, "maxDatedItems": 0, "staleDays": 0,
        }))
        result = self.run_script(AUDIT, "--repo", repo, "--only", "current")
        self.assertIn("3 next actions (> 1)", result.stdout)
        self.assertIn("1 dated entries (> 0)", result.stdout)
        result = self.run_script(AUDIT, "--repo", repo, "--only", "budget")
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertNotIn("next actions", result.stdout)
        result = self.run_script(AUDIT, "--repo", repo, "--only", "current",
                                 "--max-dated-items", "2", "--stale-days", "99999")
        self.assertNotIn("dated entries", result.stdout)
        self.assertNotIn("last changed", result.stdout)

    def test_audit_provisional_markers_must_have_a_register_row(self):
        repo = self.git_repo()
        (repo / "AGENTS.md").write_text("ok")
        (repo / "docs").mkdir()
        (repo / "docs/convergence.md").write_text(
            "| 编号 | 现状 |\n| --- | --- |\n| C01 | 包名误导 |\n")
        (repo / "src.rs").write_text("// PROVISIONAL(C01): keep\nfn a() {}\n// PROVISIONAL(C09): gone\n")
        subprocess.run(["git", "-C", str(repo), "add", "-A"], check=True)
        result = self.run_script(AUDIT, "--repo", repo, "--only", "provisional")
        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn("WARN src.rs:3: PROVISIONAL(C09) has no row", result.stdout)
        self.assertNotIn("C01", result.stdout)
        (repo / "src.rs").write_text("// PROVISIONAL(C01): keep\n")
        subprocess.run(["git", "-C", str(repo), "add", "-A"], check=True)
        self.assertEqual(self.run_script(AUDIT, "--repo", repo, "--only", "provisional").returncode, 0)

    def test_audit_legacy_limits_warn_and_still_apply(self):
        repo = self.git_repo()
        (repo / "AGENTS.md").write_text("line\n" * 3)
        (repo / "docs").mkdir()
        (repo / "docs/current.md").write_text("x" * 2048)
        result = self.run_script(AUDIT, "--repo", repo, "--max-agents-lines", "2",
                                 "--max-current-kb", "1", "--only", "entry,current")
        self.assertIn("3 lines (> 2)", result.stdout)
        self.assertIn("2 KB (> 1)", result.stdout)
        self.assertIn("DEPRECATED --max-agents-lines", result.stderr)
        self.assertIn("DEPRECATED --max-current-kb", result.stderr)

    def test_audit_rejects_invalid_config_with_exit_two(self):
        repo = self.git_repo()
        config = repo / ".repo-governance.json"
        for value in ('{', '{"budgets":{"AGENTS.md":true}}', '{"maxNextActions":"5"}'):
            config.write_text(value)
            result = self.run_script(AUDIT, "--repo", repo)
            self.assertEqual(result.returncode, 2)
            self.assertEqual(len(result.stderr.splitlines()), 1)
            self.assertIn(".repo-governance.json", result.stderr)

    def test_check_uses_token_budget_without_line_warning(self):
        text = CHECK.read_text()
        self.assertNotIn("MAX_SKILL_LINES", text)
        self.assertIn("--only budget", text)
        self.assertNotIn("SKILL.md has", text)

    def test_adr_index_is_generated_from_each_adr_status_line(self):
        repo = self.git_repo()
        (repo / ".gitignore").write_text(".local/\n")
        (repo / "AGENTS.md").write_text("# ok\n")
        adr = repo / "docs/decision"
        adr.mkdir(parents=True)
        (adr / "0001-a.md").write_text("# ADR 0001: 第一 | 决定\n\n状态: active（见 0002）\n")
        (adr / "0002-b.md").write_text("# ADR-0002: Second\n\n- **Status**: Accepted（2026-06-23）\n")
        (adr / "0003-c.md").write_text("# 0003 Third\n\n- 状态：superseded by ADR 0002\n")
        (adr / "0004-d.md").write_text("# Fourth\n\nno status here\n")
        (adr / "INDEX.md").write_text("# Index\n\nintro\n")
        self.assertEqual(self.run_script(ADR_INDEX, "--repo", repo).returncode, 2)  # no markers: not managed
        (adr / "INDEX.md").write_text("# Index\n\nintro\n<!-- adr-index:start -->\nold\n<!-- adr-index:end -->\ntail\n")
        stale = self.run_script(ADR_INDEX, "--repo", repo)
        self.assertEqual(stale.returncode, 1)
        audit = self.run_script(AUDIT, "--repo", repo)
        self.assertIn("INDEX.md: out of date", audit.stdout)
        self.assertEqual(audit.returncode, 1)
        self.assertEqual(self.run_script(AUDIT, "--repo", repo, "--fail-on", "links,names").returncode, 0)
        self.assertEqual(self.run_script(AUDIT, "--repo", repo, "--fail-on", "nope").returncode, 2)
        self.assertEqual(self.run_script(ADR_INDEX, "--repo", repo, "--write").returncode, 0)
        text = (adr / "INDEX.md").read_text()
        self.assertIn("| 0001 | [第一 \\| 决定](0001-a.md) | active（见 0002） |", text)
        self.assertIn("| 0002 | [Second](0002-b.md) | Accepted（2026-06-23） |", text)
        self.assertIn("| 0003 | [Third](0003-c.md) | superseded by ADR 0002 |", text)
        self.assertIn("| 0004 | [Fourth](0004-d.md) | （未标状态） |", text)
        self.assertTrue(text.startswith("# Index\n\nintro\n") and text.endswith("\ntail\n"))
        self.assertEqual(self.run_script(ADR_INDEX, "--repo", repo).returncode, 0)
        self.assertEqual(self.run_script(AUDIT, "--repo", repo).returncode, 0)

    def test_adr_archive_moves_marks_and_relinks(self):
        repo = self.git_repo()
        adr = repo / "docs/decision"
        (adr / "history").mkdir(parents=True)
        (repo / "docs/reference").mkdir()
        (adr / "0010-main.md").write_text("# 0010：主\n\n状态：Accepted\n\n见 [0011](0011-amend.md#决策)。\n")
        (adr / "0012-other.md").write_text("# 0012：另一\n\n状态：Accepted\n")
        (adr / "0011-amend.md").write_text(
            "# 0011：修订\n\n状态：Accepted（2026-10-01）\n\n修订 [0010](0010-main.md)，"
            "参考 [x](../reference/x.md)、[web](https://example.com/a.md)。\n")
        (adr / "history/0001-old.md").write_text("# 0001：旧\n\n状态：Superseded\n")
        (adr / "history/INDEX.md").write_text("| 旧 ADR | 原状态 | Superseded by |\n| --- | --- | --- |\n| 0001 旧 | Accepted | 0010 |\n\n尾注\n")
        (repo / "docs/reference/x.md").write_text("[a](../decision/0011-amend.md) [b](../decision/0010-main.md)\n")
        (repo / "docs/page.html").write_text('<a href="decision/0011-amend.md#k">k</a>\n')
        subprocess.run(["git", "-C", str(repo), "add", "-A"], check=True, capture_output=True)
        dry = self.run_script(ADR_ARCHIVE, "--repo", repo, "11=10,12")
        self.assertEqual(dry.returncode, 0, dry.stderr)
        self.assertIn("dry run", dry.stdout)
        self.assertTrue((adr / "0011-amend.md").exists())
        self.assertEqual(self.run_script(ADR_ARCHIVE, "--repo", repo, "11=11").returncode != 0, True)
        done = self.run_script(ADR_ARCHIVE, "--repo", repo, "--write", "11=10,12")
        self.assertEqual(done.returncode, 0, done.stderr)
        moved = (adr / "history/0011-amend.md").read_text()
        self.assertIn("状态：Superseded（原状态：Accepted（2026-10-01）；并入 [ADR 0010](../0010-main.md)、[ADR 0012](../0012-other.md)）", moved)
        self.assertIn("修订 [0010](../0010-main.md)", moved)
        self.assertIn("[x](../../reference/x.md)", moved)
        self.assertIn("(https://example.com/a.md)", moved)
        self.assertIn("[0011](history/0011-amend.md#决策)", (adr / "0010-main.md").read_text())
        self.assertEqual((repo / "docs/reference/x.md").read_text(),
                         "[a](../decision/history/0011-amend.md) [b](../decision/0010-main.md)\n")
        self.assertIn('href="decision/history/0011-amend.md#k"', (repo / "docs/page.html").read_text())
        index = (adr / "history/INDEX.md").read_text()
        self.assertIn("| 0001 旧 | Accepted | 0010 |\n| 0011 修订 | Accepted（2026-10-01） | 0010、0012 |\n\n尾注", index)

    def test_install_manages_agy_skills_without_touching_hooks(self):
        # Without pre-existing ~/.gemini: skills are linked into ~/.gemini/config/skills, hooks.json is NOT created.
        home_plain = self.work / "home-no-gemini"
        env_plain = {**os.environ, "HOME": str(home_plain)}
        res_plain = self.run_script(INSTALL, "agent-handoff", "repo-governance", env=env_plain)
        self.assertEqual(res_plain.returncode, 0, res_plain.stdout + res_plain.stderr)
        self.assertEqual((home_plain / ".gemini/config/skills/agent-handoff").resolve(), ROOT / "skills/agent-handoff")
        self.assertEqual((home_plain / ".gemini/config/skills/repo-governance").resolve(), ROOT / "skills/repo-governance")
        self.assertFalse((home_plain / ".gemini/config/hooks.json").exists())

        # With pre-existing ~/.gemini/config/hooks.json (e.g. owned by rway): install & uninstall never touch it.
        home_agy = self.work / "home-with-gemini"
        hooks_path = home_agy / ".gemini/config/hooks.json"
        hooks_path.parent.mkdir(parents=True)
        original_hooks = json.dumps({"rway": {"Stop": [{"type": "command", "command": "rway hook check --format agy"}]}}) + "\n"
        hooks_path.write_text(original_hooks, encoding="utf-8")
        env_agy = {**os.environ, "HOME": str(home_agy)}
        res_agy = self.run_script(INSTALL, "repo-governance", env=env_agy)
        self.assertEqual(res_agy.returncode, 0, res_agy.stdout + res_agy.stderr)
        self.assertEqual((home_agy / ".gemini/config/skills/repo-governance").resolve(), ROOT / "skills/repo-governance")
        self.assertEqual(hooks_path.read_text(encoding="utf-8"), original_hooks)

        res_un = self.run_script(INSTALL, "--uninstall", "repo-governance", env=env_agy)
        self.assertEqual(res_un.returncode, 0, res_un.stdout + res_un.stderr)
        self.assertFalse((home_agy / ".gemini/config/skills/repo-governance").is_symlink())
        self.assertEqual(hooks_path.read_text(encoding="utf-8"), original_hooks)

        # exclude-agents: agy is accepted by check.sh and skipped from ~/.gemini/config/skills.
        mini_repo = self.work / "mini-agy-exclude"
        (mini_repo / "scripts").mkdir(parents=True)
        shutil.copy2(INSTALL, mini_repo / "scripts/install.sh")
        shutil.copy2(CHECK, mini_repo / "scripts/check.sh")
        (mini_repo / "skills/no-agy").mkdir(parents=True)
        (mini_repo / "evals").mkdir()
        (mini_repo / "evals/no-agy.md").write_text("# no-agy\n")
        (mini_repo / "README.md").write_text("| **`no-agy`** | `skills/no-agy/` | test |\n")
        (mini_repo / "skills/no-agy/SKILL.md").write_text(
            "---\nname: no-agy\ndescription: 测试时使用。Use when testing.\n"
            "metadata:\n  version: \"1.0.0\"\n  exclude-agents: agy\n---\n"
        )
        self.assertEqual(self.run_script(mini_repo / "scripts/check.sh").returncode, 0)
        home_ex = self.work / "home-ex-agy"
        res_ex = self.run_script(mini_repo / "scripts/install.sh", "no-agy", env={**os.environ, "HOME": str(home_ex)})
        self.assertEqual(res_ex.returncode, 0, res_ex.stdout + res_ex.stderr)
        self.assertEqual((home_ex / ".claude/skills/no-agy").resolve(), mini_repo / "skills/no-agy")
        self.assertFalse((home_ex / ".gemini/config/skills/no-agy").exists())

    @staticmethod
    def _path_without_rway() -> str:
        dirs = [d for d in os.environ.get("PATH", "").split(os.pathsep)
                if d and not (Path(d) / "rway").exists()]
        return os.pathsep.join(dirs)

    def test_install_w520_upgrade_cleans_dead_delegate_hooks_and_preserves_custom_and_rway_link(self):
        home = self.work / "home-w520-no-rway"
        for parent in (".gemini/config/skills", ".claude/skills", ".agents/skills"):
            (home / parent).mkdir(parents=True, exist_ok=True)
            (home / parent / "delegate").symlink_to(ROOT / "skills/delegate")

        agy_hooks = home / ".gemini/config/hooks.json"
        agy_original = json.dumps({
            "delegate": {
                "Stop": [{"type": "command", "command": '"$HOME/.gemini/config/skills/delegate/bin/delegate" hook check --format agy'}],
                "PreToolUse": [{"matcher": "run_command", "hooks": [
                    {"type": "command", "command": 'python3 "$HOME/.gemini/config/skills/delegate/hooks/claude-code-background.py" --format agy'},
                ]}],
            },
            "custom": {"PreToolUse": [{"matcher": "run_command", "hooks": [{"type": "command", "command": "echo keep-agy-custom"}]}]},
        }, indent=2) + "\n"
        agy_hooks.write_text(agy_original, encoding="utf-8")

        claude_settings = home / ".claude/settings.json"
        claude_original = json.dumps({
            "permissions": {"allow": ["Bash(git status)"]},
            "hooks": {
                "Stop": [
                    {"hooks": [
                        {"type": "command", "command": 'python3 "$HOME/.claude/skills/delegate/hooks/claude-code-stop.py"'},
                        {"type": "command", "command": "echo keep-claude-stop-sibling"},
                    ]},
                    {"hooks": [{"type": "command", "command": '"$HOME/.claude/skills/delegate/hooks/delegate-unmerged.sh"'}]},
                ],
                "PreToolUse": [
                    {"matcher": "Bash", "hooks": [{"type": "command", "command": 'python3 "$HOME/.claude/skills/delegate/hooks/claude-code-background.py"'}]},
                    {"matcher": "Edit", "hooks": [{"type": "command", "command": "echo keep-claude-edit"}]},
                ],
                "Notification": [{"hooks": [{"type": "command", "command": "echo keep-claude-notify"}]}],
            },
        }, indent=2) + "\n"
        claude_settings.write_text(claude_original, encoding="utf-8")

        codex_hooks = home / ".codex/hooks.json"
        codex_hooks.parent.mkdir(parents=True, exist_ok=True)
        codex_original = json.dumps({
            "hooks": {
                "Stop": [{"hooks": [{"type": "command", "command": '"$HOME/.agents/skills/delegate/bin/delegate" hook check --format codex'}]}],
                "PreToolUse": [
                    {"matcher": "Bash", "hooks": [{"type": "command", "command": 'python3 "$HOME/.agents/skills/delegate/hooks/claude-code-background.py" --format codex'}]},
                    {"matcher": "Bash", "hooks": [{"type": "command", "command": "echo keep-codex-custom"}]},
                ],
            },
        }, indent=2) + "\n"
        codex_hooks.write_text(codex_original, encoding="utf-8")
        codex_existing_bak = home / ".codex/hooks.json.bak"
        codex_existing_bak.write_text("existing-important-backup\n", encoding="utf-8")

        real_rway_target = self.work / "opt/rway"
        real_rway_target.parent.mkdir(parents=True, exist_ok=True)
        real_rway_target.write_text("#!/bin/sh\necho valid-rway\n", encoding="utf-8")
        real_rway_target.chmod(0o755)
        local_bin = home / ".local/bin"
        local_bin.mkdir(parents=True, exist_ok=True)
        (local_bin / "delegate").symlink_to(real_rway_target)
        (local_bin / "delegate-tui").symlink_to(ROOT / "skills/delegate/bin/delegate-tui")

        env = {**os.environ, "HOME": str(home), "PATH": self._path_without_rway()}
        res = self.run_script(INSTALL, env=env)
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)

        for parent in (".gemini/config/skills", ".claude/skills", ".agents/skills"):
            self.assertFalse((home / parent / "delegate").is_symlink())
            self.assertFalse((home / parent / "delegate").exists())

        agy_after = json.loads(agy_hooks.read_text(encoding="utf-8"))
        self.assertNotIn("delegate", agy_after)
        self.assertEqual(agy_after["custom"]["PreToolUse"][0]["hooks"][0]["command"], "echo keep-agy-custom")
        self.assertEqual((home / ".gemini/config/hooks.json.bak").read_text(encoding="utf-8"), agy_original)

        claude_after = json.loads(claude_settings.read_text(encoding="utf-8"))
        self.assertEqual(claude_after["permissions"], {"allow": ["Bash(git status)"]})
        self.assertEqual(claude_after["hooks"]["Stop"], [{"hooks": [{"type": "command", "command": "echo keep-claude-stop-sibling"}]}])
        self.assertEqual(claude_after["hooks"]["PreToolUse"], [{"matcher": "Edit", "hooks": [{"type": "command", "command": "echo keep-claude-edit"}]}])
        self.assertEqual(claude_after["hooks"]["Notification"], [{"hooks": [{"type": "command", "command": "echo keep-claude-notify"}]}])
        self.assertEqual((home / ".claude/settings.json.bak").read_text(encoding="utf-8"), claude_original)

        codex_after = json.loads(codex_hooks.read_text(encoding="utf-8"))
        self.assertNotIn("Stop", codex_after["hooks"])
        self.assertEqual(codex_after["hooks"]["PreToolUse"], [{"matcher": "Bash", "hooks": [{"type": "command", "command": "echo keep-codex-custom"}]}])
        self.assertEqual(codex_existing_bak.read_text(encoding="utf-8"), "existing-important-backup\n")
        ts_baks = list((home / ".codex").glob("hooks.json.bak.*"))
        self.assertEqual(len(ts_baks), 1)
        self.assertEqual(ts_baks[0].read_text(encoding="utf-8"), codex_original)

        self.assertTrue((local_bin / "delegate").is_symlink())
        self.assertEqual((local_bin / "delegate").resolve(), real_rway_target)
        self.assertFalse((local_bin / "delegate-tui").is_symlink())
        self.assertFalse((local_bin / "delegate-tui").exists())

        # Re-running install.sh is a no-op on already-cleaned hook configs (no extra backups).
        res2 = self.run_script(INSTALL, env=env)
        self.assertEqual(res2.returncode, 0, res2.stdout + res2.stderr)
        self.assertEqual(len(list((home / ".codex").glob("hooks.json.bak.*"))), 1)

    def test_install_w520_upgrade_migrates_via_rway(self):
        home_rway = self.work / "home-w520-with-rway"
        rway_skill = self.work / "rway-skill"
        (rway_skill / "hooks").mkdir(parents=True)
        (rway_skill / "bin").mkdir(parents=True)
        (rway_skill / "hooks/claude-code-background.py").write_text("# rway bg hook\n", encoding="utf-8")
        (rway_skill / "hooks/claude-code-stop.py").write_text("# rway stop hook\n", encoding="utf-8")
        rway_skill_bin = rway_skill / "bin/rway"
        rway_skill_bin.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        rway_skill_bin.chmod(0o755)
        for parent in (".gemini/config/skills", ".claude/skills", ".agents/skills"):
            (home_rway / parent).mkdir(parents=True, exist_ok=True)
            (home_rway / parent / "rway").symlink_to(rway_skill)
            (home_rway / parent / "delegate").symlink_to(ROOT / "skills/delegate")

        calls_log = self.work / "rway-calls.log"
        local_bin = home_rway / ".local/bin"
        local_bin.mkdir(parents=True, exist_ok=True)
        stub_rway = local_bin / "rway"
        stub_rway.write_text(
            "#!/usr/bin/env python3\n"
            "import json, os, sys\n"
            "from pathlib import Path\n"
            f"Path({str(calls_log)!r}).open('a', encoding='utf-8').write(' '.join(sys.argv[1:]) + '\\n')\n"
            "host = sys.argv[sys.argv.index('--host') + 1]\n"
            "home = Path(os.environ['HOME'])\n"
            "if host == 'agy':\n"
            "    p = home / '.gemini/config/hooks.json'\n"
            "    data = json.loads(p.read_text(encoding='utf-8'))\n"
            "    data.pop('delegate', None)\n"
            "    data['rway'] = {'Stop': [{'type': 'command', 'command': '\"$HOME/.gemini/config/skills/rway/bin/rway\" hook check --format agy'}]}\n"
            "    p.write_text(json.dumps(data, indent=2) + '\\n', encoding='utf-8')\n"
            "# For codex, deliberately leave the stale delegate hook untouched to verify fallback cleanup.\n",
            encoding="utf-8",
        )
        stub_rway.chmod(0o755)
        (local_bin / "delegate").symlink_to("rway")

        agy_hooks = home_rway / ".gemini/config/hooks.json"
        agy_hooks.write_text(json.dumps({
            "delegate": {"PreToolUse": [{"matcher": "run_command", "hooks": [
                {"type": "command", "command": 'python3 "$HOME/.gemini/config/skills/delegate/hooks/claude-code-background.py" --format agy'},
            ]}]},
            "custom": {"Stop": [{"type": "command", "command": "echo keep"}]},
        }) + "\n", encoding="utf-8")
        codex_hooks = home_rway / ".codex/hooks.json"
        codex_hooks.parent.mkdir(parents=True, exist_ok=True)
        codex_hooks.write_text(json.dumps({
            "hooks": {"PreToolUse": [{"matcher": "Bash", "hooks": [
                {"type": "command", "command": 'python3 "$HOME/.agents/skills/delegate/hooks/claude-code-background.py" --format codex'},
            ]}]},
        }) + "\n", encoding="utf-8")

        env_rway = {**os.environ, "HOME": str(home_rway), "PATH": self._path_without_rway()}
        res = self.run_script(INSTALL, env=env_rway)
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        logged = calls_log.read_text(encoding="utf-8").splitlines()
        self.assertIn("install-hooks --host agy", logged)
        self.assertIn("install-hooks --host codex", logged)
        agy_after = json.loads(agy_hooks.read_text(encoding="utf-8"))
        self.assertNotIn("delegate", agy_after)
        self.assertIn("rway", agy_after)
        self.assertIn("custom", agy_after)
        self.assertEqual(json.loads(codex_hooks.read_text(encoding="utf-8")), {})
        self.assertTrue((local_bin / "delegate").is_symlink())
        self.assertEqual(os.readlink(local_bin / "delegate"), "rway")

    def test_install_w520_upgrade_partial_rway_uninstall_and_invalid_json(self):
        # rway binary present WITHOUT host skills/rway -> must NOT call `rway install-hooks`;
        # instead cleans dead delegate hooks & prints migration hint.
        home_partial = self.work / "home-w520-partial-rway"
        (home_partial / ".local/bin").mkdir(parents=True)
        forbid_rway = home_partial / ".local/bin/rway"
        forbid_rway.write_text("#!/bin/sh\necho SHOULD_NOT_RUN >&2\nexit 99\n", encoding="utf-8")
        forbid_rway.chmod(0o755)
        (home_partial / ".gemini/config").mkdir(parents=True)
        partial_hooks = home_partial / ".gemini/config/hooks.json"
        partial_hooks.write_text(json.dumps({
            "delegate": {"PreToolUse": [{"matcher": "run_command", "hooks": [
                {"type": "command", "command": 'python3 "$HOME/.gemini/config/skills/delegate/hooks/claude-code-background.py" --format agy'},
            ]}]},
            "custom": {"Stop": [{"type": "command", "command": "echo keep-partial"}]},
        }) + "\n", encoding="utf-8")
        env_partial = {**os.environ, "HOME": str(home_partial), "PATH": self._path_without_rway()}
        res_partial = self.run_script(INSTALL, env=env_partial)
        self.assertEqual(res_partial.returncode, 0, res_partial.stdout + res_partial.stderr)
        self.assertNotIn("SHOULD_NOT_RUN", res_partial.stderr)
        self.assertIn("rway install-hooks --host agy", res_partial.stdout)
        partial_after = json.loads(partial_hooks.read_text(encoding="utf-8"))
        self.assertNotIn("delegate", partial_after)
        self.assertEqual(partial_after["custom"]["Stop"][0]["command"], "echo keep-partial")

        # --uninstall cleans dead delegate hooks & dangling delegate bin, skips invalid JSON safely,
        # and leaves live external skills/delegate hooks untouched.
        home_un = self.work / "home-w520-uninstall"
        (home_un / ".gemini/config/skills").mkdir(parents=True)
        (home_un / ".gemini/config/skills/delegate").symlink_to(ROOT / "skills/delegate")
        un_agy = home_un / ".gemini/config/hooks.json"
        un_agy.write_text(json.dumps({
            "delegate": {"Stop": [{"type": "command", "command": '"$HOME/.gemini/config/skills/delegate/bin/delegate" hook check --format agy'}]},
        }) + "\n", encoding="utf-8")
        (home_un / ".claude").mkdir(parents=True)
        bad_json = home_un / ".claude/settings.json"
        bad_raw = '{ "hooks": "skills/delegate/hooks/claude-code-background.py" \n'
        bad_json.write_text(bad_raw, encoding="utf-8")
        live_ext = self.work / "ext-delegate/hooks"
        live_ext.mkdir(parents=True)
        (live_ext / "claude-code-background.py").write_text("# live\n", encoding="utf-8")
        (home_un / ".agents/skills").mkdir(parents=True)
        (home_un / ".agents/skills/delegate").symlink_to(self.work / "ext-delegate")
        (home_un / ".codex").mkdir(parents=True)
        live_codex = home_un / ".codex/hooks.json"
        live_codex_raw = json.dumps({
            "hooks": {"PreToolUse": [{"matcher": "Bash", "hooks": [
                {"type": "command", "command": 'python3 "$HOME/.agents/skills/delegate/hooks/claude-code-background.py" --format codex'},
            ]}]},
        }) + "\n"
        live_codex.write_text(live_codex_raw, encoding="utf-8")
        (home_un / ".local/bin").mkdir(parents=True)
        (home_un / ".local/bin/delegate").symlink_to(ROOT / "skills/delegate/bin/delegate")

        env_un = {**os.environ, "HOME": str(home_un), "PATH": self._path_without_rway()}
        res_un = self.run_script(INSTALL, "--uninstall", env=env_un)
        self.assertEqual(res_un.returncode, 0, res_un.stdout + res_un.stderr)
        self.assertEqual(json.loads(un_agy.read_text(encoding="utf-8")), {})
        self.assertEqual(bad_json.read_text(encoding="utf-8"), bad_raw)
        self.assertIn("invalid JSON", res_un.stderr)
        self.assertEqual(live_codex.read_text(encoding="utf-8"), live_codex_raw)
        self.assertFalse((home_un / ".local/bin/delegate").is_symlink())


if __name__ == "__main__":
    unittest.main()
