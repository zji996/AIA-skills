import csv
import importlib.util
import json
import os
import shutil
import stat
import subprocess
import tempfile
import unittest
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "skills/iteration-speed/scripts/iteration-speed"
SPEC = importlib.util.spec_from_file_location("iteration_gate", SCRIPT.with_name("gate.py"))
GATE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(GATE)


def source_binary():
    for var in ("ITERATION_SPEED_NATIVE_BIN", "RWAY_BIN", "DELEGATE_BIN"):
        override = os.environ.get(var)
        if override:
            return Path(override).resolve()
    return None


NATIVE_BIN = source_binary()

CARGO_OUTPUT = """    Finished `test` profile [unoptimized + debuginfo] target(s) in 3.00s
     Running unittests src/lib.rs (target/debug/deps/runtime-123)
test runtime::SECRET_TOKEN ... ok <12.30s>
test runtime::fast ... ok <0.01s>
test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 20.00s
     Running tests/schema.rs (target/debug/deps/schema-123)
test schema::validate ... ok <5.00s>
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 10.00s
     Running tests/hash.rs (target/debug/deps/hash-123)
test hash::calculate ... FAILED <6.00s>
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 8.00s
     Running tests/regex.rs (target/debug/deps/regex-123)
test regex::match ... ok <4.00s>
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 7.00s
     Running tests/json.rs (target/debug/deps/json-123)
test json::decode ... ok <3.00s>
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 6.00s
     Running tests/tiny.rs (target/debug/deps/tiny-123)
test tiny::quick ... ok <0.02s>
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.02s
   Doc-tests sample
test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 30.00s
unrecognized credentials: SECRET_PASSWORD
"""


class IterationSpeedTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="iteration-speed-")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.repo = self.root / "fake-repo"
        self.home = self.root / "home"
        self.repo.mkdir()
        self.home.mkdir()
        self.env = {key: value for key, value in os.environ.items()
                    if not key.startswith(("CARGO_", "RUST", "UV_", "XDG_", "ITERATION_SPEED_"))}
        self.env.pop("RWAY_BIN", None)
        self.env.pop("DELEGATE_BIN", None)
        self.env.update(
            HOME=str(self.home),
            XDG_STATE_HOME=str(self.root / "state"),
            ITERATION_SPEED_NO_NATIVE="1",
        )

    def write(self, relative, text):
        path = self.repo / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)

    def run_script(self, *args):
        return subprocess.run([str(SCRIPT), *args], cwd=self.repo, env=self.env,
                              capture_output=True, text=True, timeout=15)

    def snapshot(self, path):
        return {str(file.relative_to(path)): file.read_bytes()
                for file in path.rglob("*") if file.is_file()}

    def gate_rows(self):
        log = self.root / "state/iteration-speed/fake-repo.tsv"
        with log.open() as file:
            return list(csv.reader(file, delimiter="\t"))

    def test_gate_budget_exit_codes_and_history_privacy(self):
        result = self.run_script("gate", "--name", "full", "--budget", "1m30s", "--",
                                 "sh", "-c", "printf SECRET_TOKEN; printf SECRET_ERROR >&2; exit 7")
        self.assertEqual(result.returncode, 7)
        self.assertEqual(result.stdout, "SECRET_TOKEN")
        self.assertIn("SECRET_ERROR", result.stderr)
        row = self.gate_rows()[-1]
        self.assertEqual(row[2:5], ["7", "gate", "full"])
        self.assertNotIn("SECRET", "".join(row))
        self.assertNotIn(str(self.repo), "".join(row))
        for command_status, expected in ((0, 3), (7, 7), (3, 3)):
            with self.subTest(command_status=command_status):
                result = self.run_script("gate", "--budget", "0.000001s", "--",
                                         "sh", "-c", f"exit {command_status}")
                self.assertEqual(result.returncode, expected, result.stderr)
                self.assertEqual(self.gate_rows()[-1][2], str(command_status))
                if command_status == 0:
                    for text in ("over budget", "exceeded by", "slowest steps/tests", "SKILL.md"):
                        self.assertIn(text, result.stderr)
                else:
                    self.assertNotIn("over budget", result.stderr)
        result = self.run_script("gate", "--", "sh", "-c", "exit 0")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("over budget", result.stderr)
        self.assertIn("\tgate\tdefault\t", self.run_script("history").stdout)

    def test_gate_repository_budget_and_explicit_override_from_subdirectory(self):
        subprocess.run(["git", "init", "-q", str(self.repo)], check=True)
        self.write(".iteration-speed.json", '{"gates":{"full":"0.000001s"}}')
        self.write("nested/marker", "")
        self.repo = self.repo / "nested"
        result = self.run_script("gate", "--name", "full", "--", "sh", "-c", "exit 0")
        self.assertEqual(result.returncode, 3, result.stderr)
        result = self.run_script("gate", "--name", "full", "--budget", "1h", "--", "sh", "-c", "exit 0")
        self.assertEqual(result.returncode, 0, result.stderr)
        result = self.run_script("gate", "--name", "unconfigured", "--", "sh", "-c", "exit 0")
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_gate_invalid_budget_and_arguments_do_not_run(self):
        for options in (("--budget", "bogus"), ("--budget", "0s"),
                        ("--budget", "-1m"), ("--budget", "NaN"), ("--name", "bad\tname")):
            with self.subTest(options=options):
                result = self.run_script("gate", *options, "--", "sh", "-c", "touch marker")
                self.assertEqual(result.returncode, 2)
                self.assertFalse((self.repo / "marker").exists())
        for args in (("gate",), ("gate", "--")):
            self.assertEqual(self.run_script(*args).returncode, 2)
        self.write(".iteration-speed.json", '{"gates":{"default":12}}')
        self.assertEqual(self.run_script("gate", "--", "sh", "-c", "touch marker").returncode, 2)
        self.assertFalse((self.repo / "marker").exists())
        self.assertFalse((self.root / "state").exists())

    def test_gate_missing_command_and_signal_status(self):
        self.assertEqual(self.run_script("gate", "--", "./missing").returncode, 127)
        self.assertEqual(self.gate_rows()[-1][2], "127")
        result = self.run_script("gate", "--", "sh", "-c", "kill -TERM $$")
        self.assertEqual(result.returncode, 143)
        self.assertEqual(self.gate_rows()[-1][2], "143")

    def test_gate_recent_five_successful_median_and_regression(self):
        log = self.root / "state/iteration-speed/fake-repo.tsv"
        log.parent.mkdir(parents=True)
        rows = [["UTC", str(seconds), "0", "gate", "full", "{}"]
                for seconds in (100, .000001, .000002, .000003, .000004, .000005)]
        rows += [["UTC", "100", "7", "gate", "full", "{}"],
                 ["UTC", "100", "0", "gate", "other", "{}"],
                 ["UTC", "100", "0", "cwd", "full"],
                 ["UTC", "invalid", "0", "gate", "full", "{}"]]
        with log.open("w", newline="") as file:
            csv.writer(file, delimiter="\t", lineterminator="\n").writerows(rows)
        self.assertEqual(GATE.recent_median(log, "full"), .000003)
        result = self.run_script("gate", "--name", "full", "--", "sh", "-c", "exit 0")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Gate regression", result.stderr)
        self.assertNotIn("Gate regression", self.run_script("gate", "--name", "other", "--",
                                                          "sh", "-c", "exit 0").stderr)

    def test_gate_budget_and_regression_boundaries(self):
        self.assertEqual(GATE.conclusion(10, 10, 0, None), (0, []))
        self.assertEqual(GATE.conclusion(13, None, 0, 10), (0, []))
        code, messages = GATE.conclusion(13.01, 20, 0, 10)
        self.assertEqual(code, 0)
        self.assertEqual(len(messages), 1)
        self.assertIn("regression", messages[0])
        code, messages = GATE.conclusion(12, 10, 0, None)
        self.assertEqual(code, 3)
        self.assertIn("20.0%", messages[0])

    def test_gate_cargo_fixture_top_five_and_numeric_history(self):
        self.write("cargo-output.txt", CARGO_OUTPUT)
        result = self.run_script("gate", "--", "cat", "cargo-output.txt")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, CARGO_OUTPUT)
        binaries = result.stderr.split("Slowest test binaries: ")[1].splitlines()[0]
        tests = result.stderr.split("Slowest tests: ")[1].splitlines()[0]
        self.assertEqual(binaries.split("; "), ["runtime-123 20.000s", "schema-123 10.000s",
                                               "hash-123 8.000s", "regex-123 7.000s", "json-123 6.000s"])
        self.assertEqual(tests.split("; "), ["runtime::SECRET_TOKEN 12.300s", "hash::calculate 6.000s",
                                            "schema::validate 5.000s", "regex::match 4.000s", "json::decode 3.000s"])
        row = self.gate_rows()[-1]
        self.assertEqual(json.loads(row[5]), {"binary_seconds": [20, 10, 8, 7, 6],
                                            "test_seconds": [12.3, 6, 5, 4, 3]})
        self.assertNotIn("SECRET", "".join(row))
        self.assertNotIn("runtime", "".join(row))

    def test_cargo_parser_handles_split_streams_ansi_and_unknown_output(self):
        summary = GATE.CargoSummary()
        stderr = GATE.OutputLines(summary)
        stdout = GATE.OutputLines(summary)
        stderr.feed(b"\x1b[32m     Running unittests src/lib.rs (target/debug/deps/sample-123)\x1b[0m\n")
        stdout.feed(b"test sample::slow ... ok <1.")
        stdout.feed(b"23s>\ntest result: ok. 1 passed; 0 failed; finished in 2.34s", final=True)
        self.assertEqual(summary.slowest(), ([(2.34, "sample-123")], [(1.23, "sample::slow")]))
        unknown = GATE.CargoSummary()
        for line in ("ordinary output", "finished in 100s", "test malformed ... ok <oops>",
                     "Running custom (target/debug/custom)"):
            unknown.feed(line)
        self.assertEqual(unknown.slowest(), ([], []))
        parser = GATE.OutputLines(unknown)
        parser.feed(b"x" * 70000)
        self.assertLessEqual(len(parser.pending), 65536)
        parser.feed(b"\n", final=True)
        self.assertEqual(unknown.slowest(), ([], []))

    def test_detect_mixed_repo_read_only_and_workspace_chain(self):
        self.write("Cargo.toml", '[workspace]\nmembers = ["packages/*"]\n'
                   '[profile.dev]\ndebug = "line-tables-only"\n')
        self.write("packages/up/Cargo.toml", '[package]\nname = "up"\nversion = "0.1.0"\n')
        self.write("packages/up/src/lib.rs", "// upstream\npub fn up() {}\n")
        self.write("packages/down/Cargo.toml", '[package]\nname = "down"\nversion = "0.1.0"\n'
                   '[dependencies.renamed]\npackage = "up"\npath = "../up"\n')
        self.write("package.json", '{"packageManager": "pnpm@10.0.0"}\n')
        self.write("pnpm-lock.yaml", "lockfileVersion: '9.0'\n")
        self.write(".npmrc", f"store-dir={self.root / 'store'}\n")
        self.write("tsconfig.json", '{"compilerOptions": {"incremental": true}}\n')
        self.write("pyproject.toml", '[project]\nname = "fake"\n')
        self.write("go.mod", "module example.test/fake\n")
        self.write("Dockerfile", "FROM scratch\n")
        self.write("third_party/hidden/Cargo.toml", '[package]\nname = "hidden"\n')
        before = self.snapshot(self.repo)
        result = self.run_script("detect")
        self.assertEqual(result.returncode, 0, result.stderr)
        for ecosystem in ("Rust", "Node", "Python", "Go", "Docker"):
            self.assertIn(ecosystem, result.stdout)
        self.assertIn("up -> down", result.stdout)
        self.assertIn("2 行", result.stdout)
        self.assertIn("pnpm", result.stdout)
        self.assertIn("同一文件系统", result.stdout)
        self.assertNotIn("hidden", result.stdout)
        self.assertEqual(before, self.snapshot(self.repo))
        self.assertEqual({}, self.snapshot(self.home))

    def test_time_exit_status_output_and_history(self):
        result = self.run_script("time", "--", "sh", "-c", "printf 'output'; printf 'error' >&2; exit 7")
        self.assertEqual(result.returncode, 7)
        self.assertEqual(result.stdout, "output")
        self.assertIn("error", result.stderr)
        log = self.root / "state/iteration-speed/fake-repo.tsv"
        fields = log.read_text().rstrip("\n").split("\t")
        self.assertEqual(len(fields), 5)
        self.assertGreaterEqual(float(fields[1]), 0)
        self.assertEqual(fields[2], "7")
        self.assertIn("exit", fields[4])
        self.assertIn(log.read_text(), self.run_script("history").stdout)
        self.assertEqual([], list(log.parent.glob(".timing.*")))
        self.assertEqual(self.run_script("time", "--", "exit", "3").returncode, 3)
        self.assertEqual(log.read_text().splitlines()[-1].split("\t")[2], "3")

    def test_workspace_inherited_alias_and_excluded_member(self):
        self.write("Cargo.toml", '[workspace]\nmembers = ["packages/*"]\n'
                   'exclude = ["packages/ignored"]\n[workspace.dependencies]\n'
                   'alias = { package = "base", path = "packages/base" }\n')
        self.write("packages/base/Cargo.toml", '[package]\nname = "base"\n')
        self.write("packages/leaf/Cargo.toml", '[package]\nname = "leaf"\n'
                   '[dependencies]\nalias = { workspace = true }\n')
        self.write("packages/ignored/Cargo.toml", '[package]\nname = "ignored"\n')
        result = self.run_script("detect")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("base -> leaf", result.stdout)
        self.assertNotIn("packages/ignored", result.stdout)

    def test_setup_print_write_preserves_settings_and_backs_up(self):
        cargo = self.home / ".cargo/config.toml"
        cache = self.home / ".config/sccache/config"
        cargo.parent.mkdir()
        cache.parent.mkdir(parents=True)
        original = ('[build]\njobs = 2\n[alias]\nquick = "test -p fake"\n'
                    '[target.x86_64-unknown-linux-gnu]\nrustflags = ["-C", "debuginfo=1"]\n')
        cargo.write_text(original)
        cache.write_text('[cache.disk]\nsize = 42\ndir = "/tmp/example"\n')
        before = self.snapshot(self.root)
        result = self.run_script("rust-setup", "--print")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(before, self.snapshot(self.root))
        result = self.run_script("rust-setup", "--write")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn('rustc-wrapper = "sccache"', cargo.read_text())
        self.assertIn("jobs = 2", cargo.read_text())
        self.assertIn('quick = "test -p fake"', cargo.read_text())
        self.assertIn('"debuginfo=1"', cargo.read_text())
        self.assertIn('dir = "/tmp/example"', cache.read_text())
        self.assertIn("10737418240", cache.read_text())
        self.assertEqual(list(cargo.parent.glob("config.toml.bak.*"))[0].read_text(), original)
        content = cargo.read_text()
        self.assertEqual(self.run_script("rust-setup", "--write").returncode, 0)
        self.assertEqual(cargo.read_text(), content)
        self.assertEqual(len(list(cargo.parent.glob("config.toml.bak.*"))), 2)
        self.assertEqual({}, self.snapshot(self.repo))

    def test_setup_refuses_symlink_into_repository(self):
        target = self.repo / "config.toml"
        target.write_text("# keep\n")
        (self.home / ".cargo").mkdir()
        (self.home / ".cargo/config.toml").symlink_to(target)
        self.assertNotEqual(self.run_script("rust-setup", "--write").returncode, 0)
        self.assertEqual(target.read_text(), "# keep\n")
        self.assertFalse((self.home / ".config").exists())

    def test_setup_conflicting_linker_does_not_write(self):
        if os.uname().sysname != "Linux":
            self.skipTest("Linux target configuration")
        cargo = self.home / ".cargo/config.toml"
        cargo.parent.mkdir()
        cargo.write_text(f'[target.{os.uname().machine}-unknown-linux-gnu]\n'
                         'rustflags = ["-C", "link-arg=-fuse-ld=lld"]\n')
        before = self.snapshot(self.home)
        self.assertNotEqual(self.run_script("rust-setup", "--write").returncode, 0)
        self.assertEqual(before, self.snapshot(self.home))

    def test_time_missing_command_does_not_write(self):
        self.assertNotEqual(self.run_script("time", "--").returncode, 0)
        self.assertFalse((self.root / "state").exists())

    def git_init(self):
        for args in (["init", "-q"], ["add", "-A"], ["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "first"]):
            subprocess.run(["git", *args], cwd=self.repo, env=self.env, check=True, capture_output=True)

    def test_step_reuses_a_pass_only_for_identical_scoped_inputs(self):
        self.write("src/lib.rs", "fn a() {}\n")
        self.write("docs/a.md", "doc\n")
        self.write(".gitignore", "target/\n")
        self.git_init()
        counter = self.root / "runs"
        run = ["step", "--name", "rust", "--exclude", "docs/", "--key", "echo v1", "--",
               "sh", "-c", f"echo x >> {counter}; printf SECRET_OUTPUT"]
        first = self.run_script(*run)
        self.assertEqual(first.returncode, 0, first.stderr)
        self.assertIn("rust exit=0", first.stderr)
        self.assertIn("reused", self.run_script(*run).stderr)
        self.write("docs/a.md", "changed doc\n")          # out of scope: still reused
        self.assertIn("reused", self.run_script(*run).stderr)
        self.write("target/out", "ignored build output\n")  # ignored: still reused
        self.assertIn("reused", self.run_script(*run).stderr)
        self.write("src/lib.rs", "fn b() {}\n")            # dirty edit in scope: rerun
        self.assertNotIn("reused", self.run_script(*run).stderr)
        self.write("src/new.rs", "fn c() {}\n")            # untracked file in scope: rerun
        self.assertNotIn("reused", self.run_script(*run).stderr)
        self.assertIn("reused", self.run_script(*run).stderr)
        changed_key = [*run[:6], "echo v2", *run[7:]]
        self.assertNotIn("reused", self.run_script(*changed_key).stderr)
        self.assertNotIn("reused", self.run_script(*changed_key[:7], "--force", *changed_key[7:]).stderr)
        self.assertEqual(len(counter.read_text().splitlines()), 5)
        failing = ["step", "--name", "flaky", "--", "sh", "-c", "exit 4"]
        self.assertEqual(self.run_script(*failing).returncode, 4)
        self.assertEqual(self.run_script(*failing).returncode, 4)   # failures are never reused
        log = self.root / "state/iteration-speed/steps.jsonl"
        text = log.read_text()
        self.assertNotIn("SECRET_OUTPUT", text)
        self.assertNotIn("sh -c", text)
        self.assertNotIn("lib.rs", text)
        with log.open("a") as file:
            file.write("not json\n")
        report = self.run_script("steps")
        self.assertEqual(report.returncode, 0, report.stderr)
        self.assertIn("rust\t", report.stdout)
        self.assertIn("flaky\t", report.stdout)

    def test_shim_prefers_rway_then_falls_back_to_delegate_and_python(self):
        fake_bin = self.root / "fake-bin"
        fake_bin.mkdir()
        rway_bin = fake_bin / "rway"
        delegate_bin = fake_bin / "delegate"
        rway_bin.write_text("#!/bin/sh\nif [ \"$2\" = '--help' ]; then exit 0; fi\necho VIA_RWAY\n")
        delegate_bin.write_text("#!/bin/sh\nif [ \"$2\" = '--help' ]; then exit 0; fi\necho VIA_DELEGATE\n")
        rway_bin.chmod(0o755)
        delegate_bin.chmod(0o755)

        shim_env = dict(self.env)
        shim_env.pop("ITERATION_SPEED_NO_NATIVE", None)
        # Keep system utilities (python3, git, sh) while shadowing rway/delegate with fake_bin first.
        shim_env["PATH"] = f"{fake_bin}:{shim_env.get('PATH', '')}"

        # 1. Both rway and delegate available -> prefers rway.
        res_rway = subprocess.run([str(SCRIPT), "gate", "--name", "shim", "--", "true"],
                                  cwd=self.repo, env=shim_env, capture_output=True, text=True, timeout=15)
        self.assertEqual(res_rway.returncode, 0, res_rway.stderr)
        self.assertEqual(res_rway.stdout.strip(), "VIA_RWAY")

        # 2. rway lacks subcommand -> falls back to delegate.
        rway_bin.write_text("#!/bin/sh\nexit 2\n")
        res_del = subprocess.run([str(SCRIPT), "gate", "--name", "shim", "--", "true"],
                                 cwd=self.repo, env=shim_env, capture_output=True, text=True, timeout=15)
        self.assertEqual(res_del.returncode, 0, res_del.stderr)
        self.assertEqual(res_del.stdout.strip(), "VIA_DELEGATE")

        # 3. Neither supports subcommand -> falls back to built-in Python gate.py.
        delegate_bin.write_text("#!/bin/sh\nexit 2\n")
        res_py = subprocess.run([str(SCRIPT), "gate", "--name", "shim", "--", "true"],
                                cwd=self.repo, env=shim_env, capture_output=True, text=True, timeout=15)
        self.assertEqual(res_py.returncode, 0, res_py.stderr)
        self.assertIn("Gate shim:", res_py.stderr)


@unittest.skipIf(NATIVE_BIN is None, "ITERATION_SPEED_NATIVE_BIN / RWAY_BIN / DELEGATE_BIN not set")
class NativeIterationSpeedTests(IterationSpeedTests):
    """Run all gate/step/steps tests through the native `delegate` binary plus native-only parity checks."""

    def setUp(self):
        super().setUp()
        self.env.pop("ITERATION_SPEED_NO_NATIVE", None)
        self.env["ITERATION_SPEED_NATIVE_BIN"] = str(NATIVE_BIN)

    def run_native(self, *args):
        return subprocess.run(
            [str(NATIVE_BIN), *args],
            cwd=self.repo,
            env=self.env,
            capture_output=True,
            text=True,
            timeout=15,
        )

    # Non-native bash subcommands are already covered in IterationSpeedTests; skip duplicates here.
    test_detect_mixed_repo_read_only_and_workspace_chain = None
    test_time_exit_status_output_and_history = None
    test_workspace_inherited_alias_and_excluded_member = None
    test_setup_print_write_preserves_settings_and_backs_up = None
    test_setup_refuses_symlink_into_repository = None
    test_setup_conflicting_linker_does_not_write = None
    test_time_missing_command_does_not_write = None
    test_gate_budget_and_regression_boundaries = None
    test_cargo_parser_handles_split_streams_ansi_and_unknown_output = None
    test_shim_prefers_rway_then_falls_back_to_delegate_and_python = None

    def test_native_gate_delegate_json_budget_precedence(self):
        subprocess.run(["git", "init", "-q", str(self.repo)], check=True)
        self.write(".iteration-speed.json", '{"gates":{"full":"1h","quick":"0.000001s"}}')
        self.write(".delegate.json", '{"gates":{"full":"0.000001s"}}')
        # .delegate.json overrides .iteration-speed.json for `full`.
        res = self.run_script("gate", "--name", "full", "--", "sh", "-c", "exit 0")
        self.assertEqual(res.returncode, 3, res.stderr)
        # CLI --budget overrides .delegate.json.
        res = self.run_script("gate", "--name", "full", "--budget", "1h", "--", "sh", "-c", "exit 0")
        self.assertEqual(res.returncode, 0, res.stderr)
        # `quick` falls back to .iteration-speed.json.
        res = self.run_script("gate", "--name", "quick", "--", "sh", "-c", "exit 0")
        self.assertEqual(res.returncode, 3, res.stderr)

    def test_native_and_python_step_cache_interoperability(self):
        self.write("src/lib.rs", "fn a() {}\n")
        self.write("docs/a.md", "doc\n")
        self.git_init()
        counter = self.root / "runs"
        cmd = ["step", "--name", "interop", "--exclude", "docs/", "--key", "echo k1", "--",
               "sh", "-c", f"echo x >> {counter}"]

        py_env = dict(self.env)
        py_env.pop("ITERATION_SPEED_NATIVE_BIN", None)
        py_env["ITERATION_SPEED_NO_NATIVE"] = "1"

        # 1. Python records a pass; native immediately reuses it!
        r1 = subprocess.run([str(SCRIPT), *cmd], cwd=self.repo, env=py_env,
                            capture_output=True, text=True, timeout=15)
        self.assertEqual(r1.returncode, 0, r1.stderr)
        self.assertIn("interop exit=0", r1.stderr)

        r2 = self.run_script(*cmd)
        self.assertEqual(r2.returncode, 0, r2.stderr)
        self.assertIn("reused", r2.stderr)

        # 2. Dirty edit -> native runs & records; Python immediately reuses native's record!
        self.write("src/lib.rs", "fn b() {}\n")
        r3 = self.run_script(*cmd)
        self.assertEqual(r3.returncode, 0, r3.stderr)
        self.assertNotIn("reused", r3.stderr)

        r4 = subprocess.run([str(SCRIPT), *cmd], cwd=self.repo, env=py_env,
                            capture_output=True, text=True, timeout=15)
        self.assertEqual(r4.returncode, 0, r4.stderr)
        self.assertIn("reused", r4.stderr)
        self.assertEqual(len(counter.read_text().splitlines()), 2)

    def test_native_state_dir_override_json_and_cpu_usage(self):
        self.write("src/lib.rs", "fn a() {}\n")
        self.git_init()
        custom_state = self.root / "custom-state"
        self.env["ITERATION_SPEED_STATE_DIR"] = str(custom_state)

        step_res = self.run_native("step", "--name", "build", "--json", "--", "sh", "-c", "echo hi")
        self.assertEqual(step_res.returncode, 0, step_res.stderr)
        step_json = json.loads(step_res.stdout)
        self.assertEqual(step_json["name"], "build")
        self.assertFalse(step_json["reused"])
        self.assertTrue((custom_state / "steps.jsonl").is_file())

        step_reused = self.run_native("step", "--name", "build", "--json", "--", "sh", "-c", "echo hi")
        self.assertEqual(step_reused.returncode, 0, step_reused.stderr)
        self.assertTrue(json.loads(step_reused.stdout)["reused"])

        # ITERATION_SPEED_FORCE=1 forces rerun on identical inputs.
        forced_env = dict(self.env, ITERATION_SPEED_FORCE="1")
        step_forced = subprocess.run(
            [str(NATIVE_BIN), "step", "--name", "build", "--json", "--", "sh", "-c", "echo hi"],
            cwd=self.repo,
            env=forced_env,
            capture_output=True,
            text=True,
            timeout=15,
        )
        self.assertEqual(step_forced.returncode, 0, step_forced.stderr)
        self.assertFalse(json.loads(step_forced.stdout)["reused"])

        steps_res = self.run_native("steps", "--json")
        self.assertEqual(steps_res.returncode, 0, steps_res.stderr)
        steps_json = json.loads(steps_res.stdout)
        self.assertEqual([s["name"] for s in steps_json["steps"]], ["build"])

        gate_res = self.run_native("gate", "--name", "unit", "--budget", "0.000001s", "--json",
                                   "--", "sh", "-c", "echo out")
        self.assertEqual(gate_res.returncode, 3, gate_res.stderr)
        gate_json = json.loads(gate_res.stdout)
        self.assertEqual(gate_json["name"], "unit")
        self.assertEqual(gate_json["commandExit"], 0)
        self.assertEqual(gate_json["exit"], 3)
        self.assertTrue(gate_json["overBudget"])
        self.assertIsInstance(gate_json["cpuMs"], (int, float))
        self.assertGreaterEqual(gate_json["cpuMs"], 0)
        self.assertTrue((custom_state / "fake-repo.tsv").is_file())

        # `iteration-speed history` respects ITERATION_SPEED_STATE_DIR too.
        hist = self.run_script("history")
        self.assertEqual(hist.returncode, 0, hist.stderr)
        self.assertIn("\tgate\tunit\t", hist.stdout)

    def test_shim_falls_back_to_python_when_native_lacks_subcommand(self):
        fake_old = self.root / "old-delegate"
        fake_old.write_text("#!/bin/sh\nexit 2\n")
        fake_old.chmod(fake_old.stat().st_mode | stat.S_IXUSR)
        self.env["ITERATION_SPEED_NATIVE_BIN"] = str(fake_old)

        res = self.run_script("gate", "--name", "fallback", "--", "sh", "-c", "exit 0")
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertIn("Gate fallback:", res.stderr)
        self.assertEqual(self.gate_rows()[-1][2:5], ["0", "gate", "fallback"])


if __name__ == "__main__":
    unittest.main()
