import hashlib
import importlib.util
import json
import shlex
import re
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
INSTALL = ROOT / "scripts/install.sh"
SYNC_HOSTS = ROOT / "scripts/sync-hosts.sh"
CHECK = ROOT / "scripts/check.sh"
FETCH = ROOT / "scripts/fetch-binary.sh"
RELEASE = ROOT / "scripts/release-binary.sh"
VERIFY = ROOT / "scripts/verify.sh"
INSTALL_HOOKS = ROOT / "scripts/install-git-hooks.sh"
INSTALL_CLAUDE_HOOKS = ROOT / "scripts/install-claude-hooks.sh"
INSTALL_AGY_HOOKS = ROOT / "scripts/install-agy-hooks.sh"
BOOTSTRAP = ROOT / "scripts/bootstrap.sh"
SNAPSHOT = ROOT / "skills/agent-handoff/scripts/handoff-snapshot.sh"
AUDIT = ROOT / "skills/repo-governance/scripts/audit-context.py"
BACKGROUND_HOOK = ROOT / "skills/delegate/hooks/claude-code-background.py"
ADR_INDEX = ROOT / "skills/repo-governance/scripts/adr-index.py"
ADR_ARCHIVE = ROOT / "skills/repo-governance/scripts/adr-archive.py"

_DELEGATE_BIN_CACHE: Path | None = None


def _delegate_bin() -> Path:
    global _DELEGATE_BIN_CACHE
    if _DELEGATE_BIN_CACHE is not None:
        return _DELEGATE_BIN_CACHE
    if os.environ.get("DELEGATE_BIN"):
        _DELEGATE_BIN_CACHE = Path(os.environ["DELEGATE_BIN"]).resolve()
        return _DELEGATE_BIN_CACHE
    tests_dir = str(Path(__file__).resolve().parent)
    if tests_dir not in sys.path:
        sys.path.insert(0, tests_dir)
    import test_delegate as delegate_fixtures
    _DELEGATE_BIN_CACHE = delegate_fixtures.DELEGATE
    return _DELEGATE_BIN_CACHE


class ScriptTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="aia-scripts-")
        self.addCleanup(self.temp.cleanup)
        self.work = Path(self.temp.name)

    def run_script(self, script, *args, env=None, input=None):
        # The installer's own tests must not reach the network or a compiler for delegate's binary.
        base = dict(env if env is not None else os.environ)
        base["AIA_SKILLS_SKIP_BINARIES"] = "1"
        base.setdefault("DELEGATE_BIN", str(_delegate_bin()))
        return subprocess.run([str(script), *map(str, args)], cwd=self.work, env=base, input=input,
                              capture_output=True, text=True, timeout=15)

    def test_sync_hosts_runs_each_host_and_reports_failures(self):
        bin_dir = self.work / "bin"
        bin_dir.mkdir()
        ssh = bin_dir / "ssh"
        # Fake ssh: the host is the argument before the remote command; "bad" fails.
        ssh.write_text('#!/bin/sh\nfor a; do host=$prev; prev=$a; done\n'
                       'case $host in *bad*) echo "pull failed" >&2; exit 1;; esac\n'
                       'case $a in *"install.sh --copy"*) echo "abc1234 delegate 9.9.9 copy";; *) echo "abc1234 delegate 9.9.9";; esac\n')
        ssh.chmod(0o755)
        env = {**os.environ, "PATH": f"{bin_dir}:{os.environ['PATH']}",
               "AIA_SKILLS_HOSTS_FILE": str(self.work / "none")}
        none = self.run_script(SYNC_HOSTS, env=env)
        self.assertEqual(none.returncode, 2)
        self.assertIn("no hosts", none.stderr)
        result = self.run_script(SYNC_HOSTS, "u@good", "u@bad", env=env)
        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertRegex(result.stdout, r"ok    u@good  abc1234 delegate 9\.9\.9")
        self.assertIn("FAIL  u@bad", result.stdout)
        self.assertIn("pull failed", result.stdout)
        hosts = self.work / "hosts"
        hosts.write_text("# targets\nu@good  # main box\n\n")
        listed = self.run_script(SYNC_HOSTS, "--", "--copy", env={**env, "AIA_SKILLS_HOSTS_FILE": str(hosts)})
        self.assertEqual(listed.returncode, 0, listed.stdout)
        self.assertIn("delegate 9.9.9 copy", listed.stdout)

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

    def test_install_installs_delegate_to_all_primary_dirs_and_respects_exclude_agents_pi(self):
        home = self.work / "home"
        shared = home / ".agents/skills"
        shared.mkdir(parents=True)
        (shared / "agent-delegation").symlink_to(ROOT / "skills/agent-delegation")
        (home / ".codex/skills").mkdir(parents=True)
        (home / ".codex/skills/delegate").symlink_to(ROOT / "skills/delegate")
        # Pre-4.0 name whose checkout still holds a cache directory after the rename.
        leftover = ROOT / f"skills/zz-renamed-skill-test-{os.getpid()}"
        (leftover / "scripts/__pycache__").mkdir(parents=True)
        self.addCleanup(shutil.rmtree, leftover, True)
        (home / ".codex/skills/pi-delegation").symlink_to(leftover)
        env = {**os.environ, "HOME": str(home)}
        result = self.run_script(INSTALL, "delegate", "repo-governance", env=env)
        self.assertEqual(result.returncode, 0, result.stderr)
        # delegate now installs into all primary skill dirs (including ~/.agents/skills & ~/.rpi/agent/skills)
        # and prunes old redundant per-agent links + renamed leftovers.
        for primary in (".agents/skills", ".claude/skills", ".gemini/config/skills", ".rpi/agent/skills"):
            self.assertEqual((home / primary / "delegate").resolve(), ROOT / "skills/delegate")
            self.assertEqual((home / primary / "repo-governance").resolve(), ROOT / "skills/repo-governance")
        self.assertFalse((home / ".codex/skills/delegate").is_symlink())
        self.assertFalse((home / ".codex/skills/pi-delegation").is_symlink())
        self.assertFalse((shared / "agent-delegation").is_symlink())
        self.assertFalse((home / ".codex/skills/repo-governance").exists())
        self.assertFalse((home / ".kilo/skills/repo-governance").exists())
        # Pre-existing ~/.codex triggers Codex hook installation automatically.
        codex_hooks = home / ".codex/hooks.json"
        self.assertTrue(codex_hooks.is_file(), "expected ~/.codex/hooks.json when ~/.codex pre-existed")
        codex_doc = json.loads(codex_hooks.read_text(encoding="utf-8"))
        self.assertIn("Stop", codex_doc["hooks"])
        self.assertIn("PreToolUse", codex_doc["hooks"])

        # Skills declaring `exclude-agents: pi` still skip ~/.agents/skills and ~/.rpi/agent/skills.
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

    def binary_fixture(self, name):
        repo = self.work / name
        skill = repo / "skills/demo"
        crate = repo / "crates/demo"
        dist = repo / "dist/demo-v1.2.3"
        for directory in (skill, crate, dist):
            directory.mkdir(parents=True)
        (skill / "SKILL.md").write_text('---\nname: demo\nbinary: demo\nmetadata:\n  version: "1.2.3"\n---\n')
        (crate / "Cargo.toml").write_text('[package]\nname = "demo"\nversion = "1.2.3"\n')
        (crate / "Cargo.lock").write_text("# lock\n")
        asset = "demo-x86_64-unknown-linux-musl"
        (dist / asset).write_bytes(b"published")
        checksum = hashlib.sha256(b"published").hexdigest()
        (skill / "bin.sha256").write_text(f"{checksum}  {asset}\n")
        subprocess.run(["git", "-C", str(repo), "init", "-q"], check=True)
        subprocess.run(["git", "-C", str(repo), "add", "skills", "crates"], check=True)
        self.git_commit(repo)
        return repo, skill, crate, dist, asset

    def git_commit(self, repo):
        subprocess.run(["git", "-C", str(repo), "-c", "user.name=Test", "-c", "user.email=test@example.com",
                        "commit", "-q", "-m", "fixture", "--allow-empty"], check=True)

    def test_release_verify_accepts_committed_matching_artifacts(self):
        repo, _, _, _, _ = self.binary_fixture("release-good")
        env = {**os.environ, "AIA_SKILLS_REPO_ROOT": str(repo)}
        self.assertEqual(self.run_script(RELEASE, "verify", "demo", env=env).returncode, 0)
        subprocess.run(["git", "-C", str(repo), "tag", "demo-v1.2.3"], check=True)
        self.assertEqual(self.run_script(RELEASE, "verify", "demo", env=env).returncode, 0)

    def test_release_verify_rejects_version_dirty_paths_checksum_and_tag(self):
        cases = {
            "version": lambda r, s, c, d, a: (c / "Cargo.toml").write_text('[package]\nversion = "9.0.0"\n'),
            "skill-untracked": lambda r, s, c, d, a: (s / "extra").write_text("dirty"),
            "crate-staged": lambda r, s, c, d, a: self.stage_dirty_crate(r, c),
            "lock-missing": lambda r, s, c, d, a: (c / "Cargo.lock").unlink(),
            "checksum": lambda r, s, c, d, a: (d / a).write_bytes(b"tampered"),
            "tag": lambda r, s, c, d, a: self.tag_previous_commit(r),
        }
        for name, change in cases.items():
            with self.subTest(name=name):
                fixture = self.binary_fixture(f"release-{name}")
                change(*fixture)
                result = self.run_script(RELEASE, "verify", "demo",
                                         env={**os.environ, "AIA_SKILLS_REPO_ROOT": str(fixture[0])})
                self.assertNotEqual(result.returncode, 0, result.stdout)

    def stage_dirty_crate(self, repo, crate):
        (crate / "Cargo.lock").write_text("changed\n")
        subprocess.run(["git", "-C", str(repo), "add", "crates/demo/Cargo.lock"], check=True)

    def tag_previous_commit(self, repo):
        self.git_commit(repo)
        subprocess.run(["git", "-C", str(repo), "tag", "demo-v1.2.3", "HEAD~1"], check=True)

    def test_release_publish_stops_before_tagging_when_verify_fails(self):
        repo, skill, _, _, _ = self.binary_fixture("release-publish")
        (skill / "extra").write_text("dirty")
        result = self.run_script(RELEASE, "publish", "demo",
                                 env={**os.environ, "AIA_SKILLS_REPO_ROOT": str(repo)})
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Commit all changes", result.stderr)
        tag = subprocess.run(["git", "-C", str(repo), "tag", "-l", "demo-v1.2.3"],
                             capture_output=True, text=True, check=True)
        self.assertEqual(tag.stdout, "")

    def test_release_bump_allocates_version_and_stamps_unreleased_changelog(self):
        repo, skill, crate, _, _ = self.binary_fixture("release-bump")
        (crate / "Cargo.lock").write_text('version = 4\n\n[[package]]\nname = "demo"\nversion = "1.2.3"\n')
        other_skill = repo / "skills/other"
        other_skill.mkdir(parents=True)
        (other_skill / "SKILL.md").write_text('---\nname: other\nmetadata:\n  version: "0.1.0"\n---\n')
        (repo / "CHANGELOG.md").write_text(
            "# Changelog\n\n## Unreleased\n\n"
            "- `demo`：新增功能 A。\n"
            "- `other`：其他技能改动。\n\n"
            "## 未发布\n\n- 旧条目\n",
            encoding="utf-8",
        )
        env = {**os.environ, "AIA_SKILLS_REPO_ROOT": str(repo)}

        # Bump minor: updates SKILL.md, Cargo.toml, Cargo.lock, and stamps CHANGELOG.md
        # while leaving other-skill entries under ## Unreleased.
        res = self.run_script(RELEASE, "bump", "demo", "minor", env=env)
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertIn("Bumped demo: 1.2.3 -> 1.3.0", res.stdout)
        self.assertIn('version: "1.3.0"', (skill / "SKILL.md").read_text(encoding="utf-8"))
        self.assertIn('version = "1.3.0"', (crate / "Cargo.toml").read_text(encoding="utf-8"))
        self.assertIn('version = "1.3.0"', (crate / "Cargo.lock").read_text(encoding="utf-8"))
        changelog = (repo / "CHANGELOG.md").read_text(encoding="utf-8")
        self.assertIn("## Unreleased\n\n- `other`：其他技能改动。", changelog)
        self.assertRegex(changelog, r"## demo 1\.3\.0 - \d{4}-\d{2}-\d{2}\n\n- `demo` 1\.3\.0：新增功能 A。")

        # Second bump without new Unreleased entries for demo fails closed without touching files.
        fail = self.run_script(RELEASE, "bump", "demo", "patch", env=env)
        self.assertNotEqual(fail.returncode, 0)
        self.assertIn("No unreleased entries for demo", fail.stderr)
        self.assertIn('version: "1.3.0"', (skill / "SKILL.md").read_text(encoding="utf-8"))

        # Explicit version with --allow-empty succeeds, and non-binary skill bump works too.
        ok_empty = self.run_script(RELEASE, "bump", "demo", "1.3.1", "--allow-empty", env=env)
        self.assertEqual(ok_empty.returncode, 0, ok_empty.stdout + ok_empty.stderr)
        self.assertIn('version: "1.3.1"', (skill / "SKILL.md").read_text(encoding="utf-8"))

        ok_doc = self.run_script(RELEASE, "bump", "other", "patch", env=env)
        self.assertEqual(ok_doc.returncode, 0, ok_doc.stdout + ok_doc.stderr)
        self.assertIn('version: "0.1.1"', (other_skill / "SKILL.md").read_text(encoding="utf-8"))

    def make_origin_bare(self, repo, name):
        origin = self.work / f"{name}-origin.git"
        subprocess.run(["git", "init", "--bare", "-q", str(origin)], check=True)
        subprocess.run(["git", "-C", str(repo), "remote", "add", "origin", str(origin)], check=True)
        subprocess.run(["git", "-C", str(repo), "branch", "-M", "main"], check=True)
        subprocess.run(["git", "-C", str(repo), "push", "-q", "-u", "origin", "main"], check=True)
        return origin

    def test_release_publish_rejects_unpushed_head_and_tag_conflict_and_reuses_head_tag(self):
        repo, _, _, _, _ = self.binary_fixture("release-publish-guard")
        origin = self.make_origin_bare(repo, "release-publish-guard")
        # Create a second local commit that has NOT been pushed to origin/main.
        self.git_commit(repo)

        fake = self.work / "fake-gh-publish"
        fake.mkdir()
        gh_log = self.work / "gh-publish.log"
        gh = fake / "gh"
        gh.write_text(f"#!/bin/sh\necho \"$*\" >> {gh_log}\nexit 1\n")
        gh.chmod(0o755)
        fake_home = self.work / "home-publish"
        fake_home.mkdir()
        env = {
            **os.environ,
            "HOME": str(fake_home),
            "PATH": f"{fake}:{os.environ['PATH']}",
            "AIA_SKILLS_REPO_ROOT": str(repo),
            "FORGEJO_TOKEN": "",
            "FORGEJO_TOKEN_SSH": "",
        }

        # 1. HEAD is ahead of origin/main -> publish must refuse without tagging or uploading.
        res = self.run_script(RELEASE, "publish", "demo", env=env)
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("当前提交还没推到 origin/main，先推送再 publish", res.stderr)
        local_tags = subprocess.run(["git", "-C", str(repo), "tag", "-l", "demo-v1.2.3"],
                                    capture_output=True, text=True, check=True)
        self.assertEqual(local_tags.stdout.strip(), "")
        remote_tags = subprocess.run(["git", "--git-dir", str(origin), "tag", "-l", "demo-v1.2.3"],
                                     capture_output=True, text=True, check=True)
        self.assertEqual(remote_tags.stdout.strip(), "")
        self.assertFalse(gh_log.exists())

        # 2. Push HEAD to origin/main, then create a conflicting tag pointing to HEAD~1 -> must refuse.
        subprocess.run(["git", "-C", str(repo), "push", "-q", "origin", "HEAD:main"], check=True)
        subprocess.run(["git", "-C", str(repo), "tag", "demo-v1.2.3", "HEAD~1"], check=True)
        conflict = self.run_script(RELEASE, "publish", "demo", env=env)
        self.assertNotEqual(conflict.returncode, 0)
        self.assertIn("Tag demo-v1.2.3 does not point to HEAD", conflict.stderr)
        remote_tags = subprocess.run(["git", "--git-dir", str(origin), "tag", "-l", "demo-v1.2.3"],
                                     capture_output=True, text=True, check=True)
        self.assertEqual(remote_tags.stdout.strip(), "")
        self.assertFalse(gh_log.exists())

        # 3. Point existing local tag to HEAD -> publish reuses it and pushes the tag to origin.
        subprocess.run(["git", "-C", str(repo), "tag", "-f", "-a", "demo-v1.2.3", "-m", "existing-tag", "HEAD"],
                       check=True)
        ok = self.run_script(RELEASE, "publish", "demo", env=env)
        self.assertEqual(ok.returncode, 0, ok.stdout + ok.stderr)
        head_sha = subprocess.run(["git", "-C", str(repo), "rev-parse", "HEAD"],
                                  capture_output=True, text=True, check=True).stdout.strip()
        remote_tag_sha = subprocess.run(["git", "--git-dir", str(origin), "rev-parse", "refs/tags/demo-v1.2.3^{}"],
                                        capture_output=True, text=True, check=True).stdout.strip()
        self.assertEqual(remote_tag_sha, head_sha)
        tag_msg = subprocess.run(["git", "-C", str(repo), "tag", "-l", "-n1", "demo-v1.2.3"],
                                 capture_output=True, text=True, check=True).stdout
        self.assertIn("existing-tag", tag_msg)

    def test_release_one_step_stops_on_push_failure_and_resumes_with_from(self):
        repo, skill, crate, _, _ = self.binary_fixture("release-one-step")
        (crate / "Cargo.lock").write_text('version = 4\n\n[[package]]\nname = "demo"\nversion = "1.2.3"\n')
        (repo / "CHANGELOG.md").write_text(
            "# Changelog\n\n## Unreleased\n\n- `demo`：一步发版测试。\n",
            encoding="utf-8",
        )
        (repo / ".gitignore").write_text("target/\ndist/\n")
        (repo / "other.txt").write_text("base\n")
        scripts_dir = repo / "scripts"
        scripts_dir.mkdir()
        trace = self.work / "release-trace.log"
        for script_name in ("install.sh", "sync-hosts.sh"):
            p = scripts_dir / script_name
            p.write_text(f"#!/bin/sh\necho {script_name} >> {trace}\n")
            p.chmod(0o755)
        subprocess.run(["git", "-C", str(repo), "config", "user.name", "Test"], check=True)
        subprocess.run(["git", "-C", str(repo), "config", "user.email", "test@example.com"], check=True)
        subprocess.run(["git", "-C", str(repo), "add", ".gitignore", "crates/demo/Cargo.lock", "CHANGELOG.md", "other.txt", "scripts"],
                       check=True)
        self.git_commit(repo)
        origin = self.make_origin_bare(repo, "release-one-step")

        # Add unrelated dirty changes (both modified tracked and untracked) that commit step must NOT include.
        (repo / "other.txt").write_text("unrelated-edit\n")
        (repo / "notes.txt").write_text("untracked\n")

        # Fake rustup, cargo, and gh.
        fake = self.work / "fake-release-bin"
        fake.mkdir()
        (fake / "rustup").write_text("#!/bin/sh\nexit 0\n")
        (fake / "rustup").chmod(0o755)
        (fake / "cargo").write_text(
            "#!/bin/sh\n"
            "target=''\n"
            "while [ $# -gt 0 ]; do\n"
            "  if [ \"$1\" = '--target' ]; then target=\"$2\"; shift 2; else shift; fi\n"
            "done\n"
            "mkdir -p \"target/$target/release\"\n"
            "printf 'bin-%s' \"$target\" > \"target/$target/release/demo\"\n"
        )
        (fake / "cargo").chmod(0o755)
        (fake / "gh").write_text("#!/bin/sh\nexit 1\n")
        (fake / "gh").chmod(0o755)

        fake_home = self.work / "home-release"
        fake_home.mkdir()
        env = {
            **os.environ,
            "HOME": str(fake_home),
            "PATH": f"{fake}:{os.environ['PATH']}",
            "AIA_SKILLS_REPO_ROOT": str(repo),
            "FORGEJO_TOKEN": "",
            "FORGEJO_TOKEN_SSH": "",
        }

        # Install a failing pre-push hook to simulate push failure.
        hook = repo / ".git/hooks/pre-push"
        hook.write_text("#!/bin/sh\necho 'pre-push blocked' >&2\nexit 1\n")
        hook.chmod(0o755)

        res = self.run_script(RELEASE, "release", "demo", "minor", env=env)
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("failed at step 'push'", res.stderr)
        self.assertIn("--from push", res.stderr)

        # Verify bump/build/commit happened and ONLY version files were committed.
        self.assertIn('version: "1.3.0"', (skill / "SKILL.md").read_text(encoding="utf-8"))
        committed = subprocess.run(["git", "-C", str(repo), "show", "--name-only", "--pretty=format:", "HEAD"],
                                   capture_output=True, text=True, check=True).stdout.splitlines()
        committed_set = {line.strip() for line in committed if line.strip()}
        self.assertEqual(
            committed_set,
            {
                "CHANGELOG.md",
                "crates/demo/Cargo.lock",
                "crates/demo/Cargo.toml",
                "skills/demo/SKILL.md",
                "skills/demo/bin.sha256",
            },
        )
        # Verify publish, install, and sync did NOT run.
        local_tags = subprocess.run(["git", "-C", str(repo), "tag", "-l", "demo-v1.3.0"],
                                    capture_output=True, text=True, check=True)
        self.assertEqual(local_tags.stdout.strip(), "")
        remote_tags = subprocess.run(["git", "--git-dir", str(origin), "tag", "-l", "demo-v1.3.0"],
                                     capture_output=True, text=True, check=True)
        self.assertEqual(remote_tags.stdout.strip(), "")
        self.assertFalse(trace.exists())

        # Remove the failing hook and resume from push -> completes push, publish, install, sync.
        hook.unlink()
        resumed = self.run_script(RELEASE, "release", "demo", "--from", "push", env=env)
        self.assertEqual(resumed.returncode, 0, resumed.stdout + resumed.stderr)
        head_sha = subprocess.run(["git", "-C", str(repo), "rev-parse", "HEAD"],
                                  capture_output=True, text=True, check=True).stdout.strip()
        remote_main = subprocess.run(["git", "--git-dir", str(origin), "rev-parse", "refs/heads/main"],
                                     capture_output=True, text=True, check=True).stdout.strip()
        remote_tag = subprocess.run(["git", "--git-dir", str(origin), "rev-parse", "refs/tags/demo-v1.3.0^{}"],
                                    capture_output=True, text=True, check=True).stdout.strip()
        self.assertEqual(remote_main, head_sha)
        self.assertEqual(remote_tag, head_sha)
        self.assertEqual(trace.read_text(encoding="utf-8").splitlines(), ["install.sh", "sync-hosts.sh"])

    def test_fetch_binary_fallback_marks_unverified_and_strict_mode_preserves_old(self):
        repo, skill, crate, _, _ = self.binary_fixture("fetch-fallback")
        fake = self.work / "fake-bin"
        fake.mkdir()
        for name, body in {
            "curl": "#!/bin/sh\nexit 22\n",
            "cargo": "#!/bin/sh\nmkdir -p target/release\nprintf local-build > target/release/demo\n",
        }.items():
            path = fake / name
            path.write_text(body)
            path.chmod(0o755)
        env = {**os.environ, "PATH": f"{fake}:{os.environ['PATH']}",
               "AIA_SKILLS_REPO_ROOT": str(repo), "AIA_SKILLS_RELEASES": "http://invalid.local"}
        old = skill / "bin/demo"
        old.parent.mkdir()
        old.write_bytes(b"old")
        result = self.run_script(FETCH, "demo", env={**env, "AIA_SKILLS_REQUIRE_VERIFIED": "1"})
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("本机构建，未经发布校验", result.stderr)
        self.assertEqual(old.read_bytes(), b"old")
        result = self.run_script(FETCH, "demo", env=env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(old.read_bytes(), b"local-build")
        self.assertTrue((skill / "bin/.demo.installed").read_text().startswith("source-unverified "))

    def test_fetch_binary_matching_local_build_is_marked_verified(self):
        repo, skill, _, _, asset = self.binary_fixture("fetch-verified")
        checksum = hashlib.sha256(b"local-build").hexdigest()
        (skill / "bin.sha256").write_text(f"{checksum}  {asset}\n")
        fake = self.work / "fake-verified"
        fake.mkdir()
        cargo = fake / "cargo"
        cargo.write_text("#!/bin/sh\nmkdir -p target/release\nprintf local-build > target/release/demo\n")
        cargo.chmod(0o755)
        env = {**os.environ, "PATH": f"{fake}:{os.environ['PATH']}",
               "AIA_SKILLS_REPO_ROOT": str(repo), "AIA_SKILLS_REQUIRE_VERIFIED": "1"}
        result = self.run_script(FETCH, "--build", "demo", env=env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((skill / "bin/.demo.installed").read_text(), f"source-verified 1.2.3 {checksum}\n")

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

    def test_bootstrap_with_pi_fetches_relative_pi_kit_submodule(self):
        git_env = {**os.environ, "GIT_AUTHOR_NAME": "t", "GIT_AUTHOR_EMAIL": "t@t",
                   "GIT_COMMITTER_NAME": "t", "GIT_COMMITTER_EMAIL": "t@t",
                   # Local test remotes use the file transport, which Git blocks for submodules by default.
                   "GIT_CONFIG_COUNT": "1", "GIT_CONFIG_KEY_0": "protocol.file.allow",
                   "GIT_CONFIG_VALUE_0": "always"}

        def git(repo, *args):
            subprocess.run(["git", "-C", str(repo), *args], env=git_env, check=True, capture_output=True)

        pi_kit = self.work / "pi-kit"
        pi_kit.mkdir()
        (pi_kit / "install.sh").write_text('#!/bin/sh\nprintf "%s\\n" "$*" >> "$PI_KIT_LOG"\n')
        for args in (["init", "-q", "-b", "main"], ["add", "-A"], ["commit", "-q", "-m", "kit"]):
            git(pi_kit, *args)
        upstream = self.work / "upstream"
        for part in ("scripts", "skills"):
            shutil.copytree(ROOT / part, upstream / part, ignore=shutil.ignore_patterns("__pycache__"))
        git(upstream, "init", "-q", "-b", "main")
        git(upstream, "submodule", "add", "-q", str(pi_kit), "third_party/pi-kit")
        git(upstream, "config", "-f", ".gitmodules", "submodule.third_party/pi-kit.url", "../pi-kit")
        for args in (["add", "-A"], ["commit", "-q", "-m", "v1"]):
            git(upstream, *args)

        home = self.work / "home"
        checkout = self.work / "checkout"
        log = self.work / "pi-kit.log"
        env = {**git_env, "HOME": str(home), "AIA_SKILLS_PRIMARY": str(upstream),
               "AIA_SKILLS_MIRROR": str(self.work / "missing.git"), "PI_KIT_LOG": str(log)}
        result = self.run_script(BOOTSTRAP, "--dir", checkout, "agent-handoff", env=env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse((checkout / "third_party/pi-kit/install.sh").exists())
        self.assertFalse(log.exists())
        result = self.run_script(BOOTSTRAP, "--dir", checkout, "--with-pi", "agent-handoff", env=env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue((checkout / "third_party/pi-kit/install.sh").is_file())
        result = self.run_script(BOOTSTRAP, "--dir", checkout, "--with-pi-sync", "agent-handoff", env=env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(log.read_text().splitlines(), ["--additive", "--sync"])
        self.assertEqual((home / ".agents/skills/agent-handoff").resolve(), checkout / "skills/agent-handoff")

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
        (repo / "crates/delegate").mkdir(parents=True)
        shutil.copy2(VERIFY, repo / "scripts/verify.sh")
        (repo / "scripts/eval-novice.py").write_text("#!/usr/bin/env python3\n", encoding="utf-8")
        check = repo / "scripts/check.sh"
        check.write_text('#!/bin/sh\necho check >> "$GATE_LOG"\n[ "$FAIL_GATE" != check ]\n')
        check.chmod(0o755)
        fake = self.work / "gate-bin"
        fake.mkdir()
        py = fake / "python3"
        py.write_text(
            '#!/bin/sh\n'
            'gate=python3\n'
            'case "$1" in *eval-novice.py) gate=novice ;; esac\n'
            'echo "$gate" >> "$GATE_LOG"\n'
            '[ "$FAIL_GATE" != "$gate" ]\n'
        )
        py.chmod(0o755)
        cargo = fake / "cargo"
        cargo.write_text(
            '#!/bin/sh\n'
            'gate="cargo-$1"\n'
            'echo "$gate" >> "$GATE_LOG"\n'
            '[ "$FAIL_GATE" != "$gate" ]\n'
        )
        cargo.chmod(0o755)
        log = self.work / "gate.log"
        env = {**os.environ, "PATH": f"{fake}:{os.environ['PATH']}", "GATE_LOG": str(log)}
        for failure, expected in (("check", ["check"]), ("python3", ["check", "python3"]),
                                  ("novice", ["check", "python3", "novice"]),
                                  ("cargo-test", ["check", "python3", "novice", "cargo-test"]),
                                  ("cargo-clippy", ["check", "python3", "novice", "cargo-test", "cargo-clippy"]),
                                  ("none", ["check", "python3", "novice", "cargo-test", "cargo-clippy"])):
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

    def test_background_hook_denies_only_foreground_blocking_delegate_calls(self):
        hook_env = {k: v for k, v in os.environ.items() if k not in ("PI_DELEGATE_ACTIVE", "DELEGATE_AGENT")}
        def decision(command, background=False, tool="Bash"):
            payload = json.dumps({"tool_name": tool, "tool_input": {"command": command, "run_in_background": background}})
            result = subprocess.run([sys.executable, str(BACKGROUND_HOOK)], input=payload, env=hook_env, capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            return json.loads(result.stdout)["hookSpecificOutput"]["permissionDecision"] if result.stdout else "allow"

        d = "$" + "D"  # keeps this file's own text from looking like an invocation
        deny = [f"~/.claude/skills/delegate/bin/delegate wait --max 9m", f'{d} run --accept "make check" "x"',
                f'${{D}} reply impl --wait "fix"', 'ssh h "~/s/bin/delegate wait r1"', f"{d} run --help; {d} wait",
                f"{d} run --prompt-file - <<'EOF'\nfix it\nEOF"]
        allow = [f'{d} start --read-only "x"', f'{d} reply impl "more"', f"{d} status; {d} result r", f"{d} wait --help",
                 'git commit -m "a bare delegate wait now collects only this session"',
                 f"python3 - <<'EOF'\ncases = ['{d} wait', '{d} run x']\nEOF\necho done"]
        for command in deny:
            self.assertEqual(decision(command), "deny", command)
        for command in allow:
            self.assertEqual(decision(command), "allow", command)
        self.assertEqual(decision(f"{d} wait", background=True), "allow")
        self.assertEqual(decision(f"{d} wait", tool="Read"), "allow")

    def test_background_hook_reply_message_is_not_command_or_option(self):
        hook_env = {k: v for k, v in os.environ.items() if k not in ("PI_DELEGATE_ACTIVE", "DELEGATE_AGENT")}
        def denied(command):
            result = subprocess.run([sys.executable, str(BACKGROUND_HOOK)], input=json.dumps({
                "tool_name": "Bash", "tool_input": {"command": command}}), env=hook_env, capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            return bool(result.stdout)
        for invocation in ("$D", "${D}", "/skills/delegate/bin/delegate"):
            for message in ("compose up -d --wait please", "example: /skills/delegate/bin/delegate wait",
                            "$D wait --all; reply without --wait", "use --help then retry"):
                self.assertFalse(denied(f"{invocation} reply job {shlex.quote(message)}"), message)
                self.assertTrue(denied(f"{invocation} reply --wait job {shlex.quote(message)}"), message)
            self.assertTrue(denied(f'{invocation} reply job "message"; {invocation} wait'))
        self.assertFalse(denied('echo "/skills/delegate/bin/delegate wait"'))
        # Environment prefixes do not hide the command word.
        self.assertTrue(denied("DELEGATE_REMOTE=0 /skills/delegate/bin/delegate wait --any"))
        self.assertTrue(denied("cd /repo && env A=1 B=2 $D wait job"))
        self.assertFalse(denied("DELEGATE_REMOTE=0 $D reply job 'compose up --wait'"))

    def test_background_hook_denies_foreground_timeout_around_builds(self):
        hook_env = {k: v for k, v in os.environ.items() if k not in ("PI_DELEGATE_ACTIVE", "DELEGATE_AGENT")}
        def decision(command, background=False):
            payload = json.dumps({"tool_name": "Bash", "tool_input": {"command": command, "run_in_background": background}})
            result = subprocess.run([sys.executable, str(BACKGROUND_HOOK)], input=payload, env=hook_env, capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            return json.loads(result.stdout)["hookSpecificOutput"]["permissionDecision"] if result.stdout else "allow"

        t = "time" + "out"  # keeps this file's own text from looking like an invocation
        deny = [f"{t} 110 cargo xtask docs-audit 2>&1 | tail -1", f"cd /r && {t} 170 pnpm exec vitest run a.ts",
                f"{t} -k 5 300 cargo test -p x", f"{t} 900 delegate lane 'pnpm check:web'",
                f"X=1 {t} 60s env A=2 /usr/bin/cargo build", f"{t} 120 npx playwright test"]
        allow = [f"{t} 20 delegate status", f"{t} 3000 git fetch", "cargo build -p x",
                 f"rg -n '{t} 110 cargo' docs", f'git commit -m "no {t} 110 cargo"',
                 f"cat > n.md <<'EOF'\n{t} 60 cargo test\nEOF"]
        for command in deny:
            self.assertEqual(decision(command), "deny", command)
        for command in allow:
            self.assertEqual(decision(command), "allow", command)
        self.assertEqual(decision(f"{t} 900 delegate lane 'pnpm check:web'", background=True), "allow")

    def test_background_hook_denies_pgrep_patterns_that_match_their_own_shell(self):
        def decision(command, background=False):
            payload = json.dumps({"tool_name": "Bash", "tool_input": {"command": command, "run_in_background": background}})
            result = subprocess.run([sys.executable, str(BACKGROUND_HOOK)], input=payload, capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            return json.loads(result.stdout)["hookSpecificOutput"]["permissionDecision"] if result.stdout else "allow"

        p = "pg" + "rep"  # keeps this file's own text from looking like an invocation
        deny = [f'until [ -x out/bench ] || ! {p} -f "bench" >/dev/null; do sleep 3; done',
                f"while {p} -af cargo; do sleep 5; done", f"n=$({p} -fc serve.py)",
                f"/usr/bin/pkill -f 'until \\[ -x /tmp'", f"{p} --full -u zji worker",
                f"{p} -f '[w]orker'", f"sleep 1\n{p} -f worker"]
        allow = [f"{p} -f '^python3 .*serve.py'", f"{p} -x cargo", f"{p} cargo", f'{p} -fx "python3 a.py"',
                 "pkill -9 -f ^node", f'git commit -m "{p} -f loops never end"', f"rg -n '{p} -f' docs",
                 f"echo {p} -f x", f"cat > notes.md <<'EOF'\n{p} -f x\nEOF"]
        for command in deny:
            self.assertEqual(decision(command, background=True), "deny", command)
        for command in allow:
            self.assertEqual(decision(command, background=True), "allow", command)

    def test_background_hook_denies_git_prune_in_delegate_repos_and_allows_safe_gc(self):
        def init_repo(name):
            repo = self.work / name
            repo.mkdir()
            subprocess.run(["git", "-C", str(repo), "init", "-q"], check=True)
            subprocess.run(["git", "-C", str(repo), "config", "user.name", "t"], check=True)
            subprocess.run(["git", "-C", str(repo), "config", "user.email", "t@t"], check=True)
            (repo / "a.txt").write_text("v1\n")
            subprocess.run(["git", "-C", str(repo), "add", "a.txt"], check=True)
            subprocess.run(["git", "-C", str(repo), "commit", "-qm", "init"], check=True)
            return repo

        repo_runs = init_repo("repo-runs")
        (repo_runs / ".local/run/delegate").mkdir(parents=True)

        repo_refs = init_repo("repo-refs")
        tree = subprocess.check_output(
            ["git", "-C", str(repo_refs), "rev-parse", "HEAD^{tree}"], text=True
        ).strip()
        subprocess.run(
            ["git", "-C", str(repo_refs), "update-ref", "refs/delegate/r1/base", tree],
            check=True,
        )

        repo_plain = init_repo("repo-plain")

        def run_hook(command, cwd, background=False):
            payload = json.dumps({
                "cwd": str(cwd),
                "tool_name": "Bash",
                "tool_input": {"command": command, "run_in_background": background},
            })
            result = subprocess.run(
                [sys.executable, str(BACKGROUND_HOOK)],
                input=payload, cwd=str(cwd), capture_output=True, text=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            if not result.stdout:
                return "allow", ""
            out = json.loads(result.stdout)["hookSpecificOutput"]
            return out["permissionDecision"], out["permissionDecisionReason"]

        deny_cmds = [
            "git prune",
            "git prune --expire=now",
            "git prune -v",
            "git gc --prune=now",
            "git gc --prune=all",
            "git -c gc.pruneExpire=now gc",
            "git reflog expire --expire-unreachable=now --all",
            "git reflog expire --expire-unreachable=all HEAD",
            "git reflog expire --expire-unreachable now --all",
            "git repack -a -d",
            "git repack -ad",
            "git repack -a -d --prune",
            "git repack -A -d --unpack-unreachable=now",
            "git repack --cruft -d --cruft-expiration=all",
            "bash -c 'git prune'",
        ]
        allow_cmds = [
            "git gc",
            "git gc --auto",
            "git gc --aggressive",
            "git gc --no-prune",
            "git gc --prune=2.weeks.ago",
            "git prune -n",
            "git prune --dry-run",
            "git prune --help",
            "git worktree prune",
            "git remote prune origin",
            "git prune-packed",
            "git reflog expire --expire=90.days.ago --all",
            "git reflog expire --dry-run --expire-unreachable=now --all",
            "git repack -d",
            "git repack -a",
            "git repack -A -d",
            "git repack -a -d -k",
            "git repack -ad --keep-unreachable",
            "git repack --cruft -d",
            'git commit -m "never run git prune or git gc --prune=now"',
            "cat > note.md <<'EOF'\ngit prune\nEOF",
        ]

        for repo in (repo_runs, repo_refs):
            for cmd in deny_cmds:
                dec, reason = run_hook(cmd, repo, background=True)
                self.assertEqual(dec, "deny", f"{repo.name}: {cmd}")
                self.assertIn("refs/delegate/", reason)
                self.assertIn("git gc", reason)
                self.assertIn(".git/gc.log", reason)
            for cmd in allow_cmds:
                dec, _ = run_hook(cmd, repo)
                self.assertEqual(dec, "allow", f"{repo.name}: {cmd}")

        # Packed refs/delegate/ (after pack-refs --all) is still detected.
        subprocess.run(["git", "-C", str(repo_refs), "pack-refs", "--all"], check=True)
        self.assertEqual(run_hook("git prune", repo_refs)[0], "deny")

        # Targeting a delegate repo from outside via -C, cd, or --git-dir is denied.
        self.assertEqual(run_hook(f"git -C {shlex.quote(str(repo_runs))} prune", repo_plain)[0], "deny")
        self.assertEqual(run_hook(f"cd {shlex.quote(str(repo_refs))} && git gc --prune=now", repo_plain)[0], "deny")
        self.assertEqual(run_hook(f"git --git-dir={shlex.quote(str(repo_refs / '.git'))} prune", repo_plain)[0], "deny")

        # Plain repo without .local/run/delegate or refs/delegate/ allows all prune commands.
        for cmd in ("git prune", "git gc --prune=now", "git repack -a -d"):
            self.assertEqual(run_hook(cmd, repo_plain)[0], "allow", cmd)

    def test_background_hook_denies_foreground_delegate_polling_and_allows_bounded_retries(self):
        hook_env = {k: v for k, v in os.environ.items() if k not in ("PI_DELEGATE_ACTIVE", "DELEGATE_AGENT")}
        def run_hook(command, background=False):
            payload = json.dumps({
                "tool_name": "Bash",
                "tool_input": {"command": command, "run_in_background": background},
            })
            result = subprocess.run(
                [sys.executable, str(BACKGROUND_HOOK)],
                input=payload, env=hook_env, capture_output=True, text=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            if not result.stdout:
                return "allow", ""
            out = json.loads(result.stdout)["hookSpecificOutput"]
            return out["permissionDecision"], out["permissionDecisionReason"]

        d = "$" + "D"
        deny_cmds = [
            "until [ -f .local/run/delegate/20261122-112300-task/exit_code ]; do sleep 5; done",
            "while [ ! -s .local/run/delegate/r1/result.md ]; do sleep 10; done",
            f"while {d} status | grep -q 运行中; do sleep 5; done",
            "until ~/.claude/skills/delegate/bin/delegate status r1 | grep -q delivered; do sleep 5; done",
            "while delegate status r1 | grep -q running; do sleep 3; done",
            f"while sleep 5; do {d} status | grep -q running || break; done",
            "RUN=.local/run/delegate/r1; until [ -f \"$RUN/exit_code\" ]; do sleep 5; done",
            "until [ -f \"$DELEGATE_RUNS/r1/summary.json\" ]; do sleep 5; done",
            "while [ ! -f /tmp/runs/20261122-112300-job/exit_code ]; do sleep 2; done",
            "bash -c 'until [ -f .local/run/delegate/r1/exit_code ]; do sleep 5; done'",
        ]
        allow_cmds = [
            # Ordinary bounded retries are allowed.
            f"i=0; while [ $i -lt 5 ]; do {d} status | grep -q delivered && break; i=$((i+1)); sleep 1; done",
            "n=0; while ((n < 3)); do delegate status r1 && break; ((n++)); sleep 1; done",
            f"for i in 1 2 3; do {d} status; sleep 1; done",
            "for i in $(seq 1 5); do [ -f .local/run/delegate/r1/exit_code ] && break; sleep 1; done",
            # Non-delegate loops are allowed.
            "until curl -sf http://127.0.0.1:8080/health; do sleep 1; done",
            "while ! pg_isready -q; do sleep 1; done",
            "while [ -f /tmp/build.lock ]; do sleep 2; done",
            # No sleep / not a real loop command.
            "while [ -f .local/run/delegate/r1/exit_code ]; do cat .local/run/delegate/r1/result.md; break; done",
            'git commit -m "until [ -f .local/run/delegate/r1/exit_code ]; do sleep 5; done"',
            "cat > note.sh <<'EOF'\nuntil [ -f .local/run/delegate/r1/exit_code ]; do sleep 5; done\nEOF",
        ]
        for cmd in deny_cmds:
            dec, reason = run_hook(cmd, background=False)
            self.assertEqual(dec, "deny", cmd)
            self.assertIn("delegate wait --any", reason)
            # Same command in background is not blocked by the foreground polling rule.
            self.assertEqual(run_hook(cmd, background=True)[0], "allow", f"bg: {cmd}")
        for cmd in allow_cmds:
            self.assertEqual(run_hook(cmd, background=False)[0], "allow", cmd)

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

    def test_install_claude_hooks_replaces_legacy_stop_hooks_and_is_idempotent(self):
        settings = self.work / "claude-settings.json"
        settings.write_text(json.dumps({
            "model": "keep-me",
            "hooks": {
                "Stop": [
                    {"hooks": [{"type": "command", "command": "bash ~/.claude/hooks/delegate-unmerged.sh"}]},
                    {"hooks": [{"type": "command", "command": "bash ~/.claude/hooks/delegate-waiter.sh"}]},
                    {"hooks": [{"type": "command", "command": "echo unrelated-stop"}]},
                ],
                "PreToolUse": [
                    {"matcher": "Write", "hooks": [{"type": "command", "command": "echo unrelated-pre"}]},
                ],
            },
        }, indent=2))

        first = self.run_script(INSTALL_CLAUDE_HOOKS, "--settings", settings)
        self.assertEqual(first.returncode, 0, first.stdout + first.stderr)
        data = json.loads(settings.read_text())
        self.assertEqual(data["model"], "keep-me")
        stop_cmds = [h["command"] for entry in data["hooks"]["Stop"] for h in entry.get("hooks", [])]
        self.assertIn("echo unrelated-stop", stop_cmds)
        self.assertFalse(any("delegate-unmerged.sh" in c or "delegate-waiter.sh" in c for c in stop_cmds), stop_cmds)
        self.assertEqual(sum("claude-code-stop.py" in c for c in stop_cmds), 1, stop_cmds)
        pre_cmds = [h["command"] for entry in data["hooks"]["PreToolUse"] for h in entry.get("hooks", [])]
        self.assertIn("echo unrelated-pre", pre_cmds)
        self.assertEqual(sum("claude-code-background.py" in c for c in pre_cmds), 1, pre_cmds)

        # Running again is idempotent (no duplicate entries).
        second = self.run_script(INSTALL_CLAUDE_HOOKS, "--settings", settings)
        self.assertEqual(second.returncode, 0, second.stdout + second.stderr)
        data2 = json.loads(settings.read_text())
        stop_cmds2 = [h["command"] for entry in data2["hooks"]["Stop"] for h in entry.get("hooks", [])]
        self.assertEqual(sum("claude-code-stop.py" in c for c in stop_cmds2), 1, stop_cmds2)
        pre_cmds2 = [h["command"] for entry in data2["hooks"]["PreToolUse"] for h in entry.get("hooks", [])]
        self.assertEqual(sum("claude-code-background.py" in c for c in pre_cmds2), 1, pre_cmds2)

        # Uninstall removes only delegate hooks and keeps unrelated hooks + other settings.
        removed = self.run_script(INSTALL_CLAUDE_HOOKS, "--settings", settings, "--uninstall")
        self.assertEqual(removed.returncode, 0, removed.stdout + removed.stderr)
        data3 = json.loads(settings.read_text())
        self.assertEqual(data3["model"], "keep-me")
        stop_cmds3 = [h["command"] for entry in data3["hooks"]["Stop"] for h in entry.get("hooks", [])]
        self.assertEqual(stop_cmds3, ["echo unrelated-stop"])
        pre_cmds3 = [h["command"] for entry in data3["hooks"]["PreToolUse"] for h in entry.get("hooks", [])]
        self.assertEqual(pre_cmds3, ["echo unrelated-pre"])

    def test_install_agy_hooks_is_idempotent_backs_up_and_preserves_user_hooks(self):
        hooks = self.work / "agy-hooks.json"
        original = json.dumps({
            "lint-checker": {
                "PostToolUse": [
                    {"matcher": "run_command", "hooks": [{"type": "command", "command": "./lint.sh"}]}
                ]
            },
            "delegate": {
                "Stop": [{"type": "command", "command": "old delegate hook check --format agy"}],
                "PostToolUse": [
                    {"matcher": "run_command", "hooks": [{"type": "command", "command": "echo keep-extra"}]}
                ],
            },
        }, indent=2) + "\n"
        hooks.write_text(original, encoding="utf-8")

        first = self.run_script(INSTALL_AGY_HOOKS, "--hooks", hooks)
        self.assertEqual(first.returncode, 0, first.stdout + first.stderr)
        backup = hooks.with_name(hooks.name + ".bak")
        self.assertTrue(backup.is_file())
        self.assertEqual(backup.read_text(encoding="utf-8"), original)

        data = json.loads(hooks.read_text(encoding="utf-8"))
        self.assertIn("lint-checker", data)
        self.assertEqual(data["lint-checker"]["PostToolUse"][0]["hooks"][0]["command"], "./lint.sh")
        self.assertIn("PostToolUse", data["delegate"])
        stop_entries = data["delegate"]["Stop"]
        self.assertEqual(len(stop_entries), 1)
        self.assertEqual(stop_entries[0]["type"], "command")
        self.assertIn("hook check --format agy", stop_entries[0]["command"])
        pre_entries = data["delegate"]["PreToolUse"]
        self.assertEqual(len(pre_entries), 1)
        self.assertEqual(pre_entries[0]["matcher"], "run_command")
        self.assertIn("claude-code-background.py", pre_entries[0]["hooks"][0]["command"])
        self.assertIn("--format agy", pre_entries[0]["hooks"][0]["command"])

        # Running again is idempotent and does not clobber the original .bak backup.
        second = self.run_script(INSTALL_AGY_HOOKS, "--hooks", hooks)
        self.assertEqual(second.returncode, 0, second.stdout + second.stderr)
        self.assertEqual(backup.read_text(encoding="utf-8"), original)
        data2 = json.loads(hooks.read_text(encoding="utf-8"))
        self.assertEqual(len(data2["delegate"]["Stop"]), 1)
        self.assertEqual(len(data2["delegate"]["PreToolUse"]), 1)

        # --uninstall removes delegate Stop/PreToolUse while preserving user hooks and extra events.
        removed = self.run_script(INSTALL_AGY_HOOKS, "--hooks", hooks, "--uninstall")
        self.assertEqual(removed.returncode, 0, removed.stdout + removed.stderr)
        data3 = json.loads(hooks.read_text(encoding="utf-8"))
        self.assertIn("lint-checker", data3)
        self.assertNotIn("Stop", data3["delegate"])
        self.assertNotIn("PreToolUse", data3["delegate"])
        self.assertIn("PostToolUse", data3["delegate"])

        # Fresh file: --stop-only writes only Stop, and --uninstall removes the whole "delegate" key.
        fresh = self.work / "fresh-agy-hooks.json"
        self.assertEqual(self.run_script(INSTALL_AGY_HOOKS, "--hooks", fresh, "--stop-only").returncode, 0)
        fresh_data = json.loads(fresh.read_text(encoding="utf-8"))
        self.assertIn("Stop", fresh_data["delegate"])
        self.assertNotIn("PreToolUse", fresh_data["delegate"])
        self.assertEqual(self.run_script(INSTALL_AGY_HOOKS, "--hooks", fresh, "--uninstall").returncode, 0)
        self.assertEqual(json.loads(fresh.read_text(encoding="utf-8")), {})

    def test_install_manages_agy_skills_and_hooks_when_gemini_exists(self):
        # Without pre-existing ~/.gemini: skills are linked into ~/.gemini/config/skills, hooks.json is NOT created.
        home_plain = self.work / "home-no-gemini"
        env_plain = {**os.environ, "HOME": str(home_plain)}
        res_plain = self.run_script(INSTALL, "delegate", "repo-governance", env=env_plain)
        self.assertEqual(res_plain.returncode, 0, res_plain.stdout + res_plain.stderr)
        self.assertEqual((home_plain / ".gemini/config/skills/delegate").resolve(), ROOT / "skills/delegate")
        self.assertEqual((home_plain / ".gemini/config/skills/repo-governance").resolve(), ROOT / "skills/repo-governance")
        self.assertFalse((home_plain / ".gemini/config/hooks.json").exists())

        # With pre-existing ~/.gemini: install.sh wires hooks.json and --uninstall cleanly removes them.
        home_agy = self.work / "home-with-gemini"
        hooks_path = home_agy / ".gemini/config/hooks.json"
        hooks_path.parent.mkdir(parents=True)
        hooks_path.write_text(json.dumps({"user-hook": {"Stop": [{"type": "command", "command": "true"}]}}) + "\n")
        env_agy = {**os.environ, "HOME": str(home_agy)}
        res_agy = self.run_script(INSTALL, "delegate", env=env_agy)
        self.assertEqual(res_agy.returncode, 0, res_agy.stdout + res_agy.stderr)
        self.assertEqual((home_agy / ".gemini/config/skills/delegate").resolve(), ROOT / "skills/delegate")
        hooks_after = json.loads(hooks_path.read_text(encoding="utf-8"))
        self.assertIn("user-hook", hooks_after)
        self.assertIn("delegate", hooks_after)
        self.assertIn("Stop", hooks_after["delegate"])
        self.assertIn("PreToolUse", hooks_after["delegate"])

        res_un = self.run_script(INSTALL, "--uninstall", "delegate", env=env_agy)
        self.assertEqual(res_un.returncode, 0, res_un.stdout + res_un.stderr)
        self.assertFalse((home_agy / ".gemini/config/skills/delegate").is_symlink())
        hooks_un = json.loads(hooks_path.read_text(encoding="utf-8"))
        self.assertIn("user-hook", hooks_un)
        self.assertNotIn("delegate", hooks_un)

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


if __name__ == "__main__":
    unittest.main()
