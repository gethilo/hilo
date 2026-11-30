"""Live GitReins configuration regression; run with python3 -m unittest discover -s tests.

Requires gitreins, git and Rust/Clippy on PATH. Uses an isolated dependency-free
Rust crate, never mutating product sources or invoking the LLM evaluator.
"""

import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


# ch:trace row=RELEASE-018 spec=.coding-hermes/board/tasks.jsonl#RELEASE-018 wave=none:serial test=tests/test_gitreins_rust_guard.py::RustGuardTest.test_timeout_reaps_cargo_process_group_and_lock doc=none:no-document-change evidence=tests/test_gitreins_rust_guard.py witness=local:process-group-regression verdict=none:foreman-will-run-judge commit=none:worker-commit-pending memory=none:foreman-closeout-pending
# STATUS: complete | TIER: T2 | EVIDENCE: tests/test_gitreins_rust_guard.py and command captures
class RustGuardTest(unittest.TestCase):
    def _fixture(self, root):
        """Isolated, dependency-free Rust fixture (never touches product sources).

        Copies the REAL .gitreins/config.yaml + scripts/rust-lint.sh so the
        checks below exercise the shipped gate, not a paraphrase of it.
        """
        repo = Path(__file__).resolve().parents[1]
        (root / "src").mkdir()
        (root / ".gitreins").mkdir()
        (root / "scripts").mkdir()
        shutil.copyfile(repo / ".gitreins/config.yaml", root / ".gitreins/config.yaml")
        shutil.copyfile(repo / "scripts/rust-lint.sh", root / "scripts/rust-lint.sh")
        shutil.copyfile(
            repo / "scripts/check_usage_skill.py", root / "scripts/check_usage_skill.py"
        )
        (root / "Cargo.toml").write_text(
            '[package]\nname = "hilo_graph"\nversion = "0.1.0"\nedition = "2021"\n'
        )
        # The Makefile triggered the historical C++ misclassification.
        (root / "Makefile").write_text("all:\n\t@true\n")
        (root / "src/lib.rs").write_text("pub fn answer() -> bool { true }\n")
        # The final shipped-surface check is part of the real gate. Keep the
        # isolated fixture honest enough to reach the Cargo assertions.
        (root / "skills/hilo-usage").mkdir(parents=True)
        (root / "skills/hilo-usage/SKILL.md").write_text("fixture\n")
        (root / "hilo-cli/src/commands").mkdir(parents=True)
        (root / "hilo-cli/src/commands/init.rs").write_text(
            'const HILO_MANAGED_IGNORE_HEADER: &str = "fixture";\n'
            'const HILO_DUCKDB_IGNORE_ENTRY: &str = "fixture";\n'
        )
        (root / "hilo-mcp/src/tools").mkdir(parents=True)
        (root / "hilo-mcp/src/tools/mod.rs").write_text('name: "vfs_fixture".into(),\n')

    def _env_with_rust_analyzer_on_path(self, stub_dir):
        """Caller env with *stub_dir* prepended to PATH.

        The gate resolves rust-analyzer from the CALLER PATH first, so a stub
        dir here must win over the real ~/.cargo/bin tool.
        """
        env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
        env.pop("CARGO_TARGET_DIR", None)
        env["PATH"] = f"{stub_dir}{os.pathsep}{env.get('PATH', '')}"
        return env

    def _stub_cargo(self, stub_dir, body):
        cargo = stub_dir / "cargo"
        cargo.write_text(
            "#!/usr/bin/env bash\n"
            'if [ "$1" = "clippy" ] && [ "$2" = "--version" ]; then\n'
            "  echo 'clippy 1.98.0 (stub)'\n  exit 0\nfi\n"
            f"{body}\n"
        )
        cargo.chmod(0o755)

    def test_broken_ambient_cargo_paths_fall_back_and_are_reported(self):
        with tempfile.TemporaryDirectory(prefix="hilo-cargo-paths-") as tmp:
            root = Path(tmp)
            self._fixture(root)
            stub_dir = root / "stub"
            stub_dir.mkdir()
            (stub_dir / "rust-analyzer").write_text(
                "#!/usr/bin/env bash\necho 'rust-analyzer 1.98.0 (stub)'\n"
            )
            (stub_dir / "rust-analyzer").chmod(0o755)
            bad_target = root / "dangling-target"
            bad_target.symlink_to(root / "missing-target")
            self._stub_cargo(
                stub_dir,
                'if [ "$1" = "clippy" ]; then exit 0; fi\necho \'running 0 tests\'\nexit 0',
            )
            env = self._env_with_rust_analyzer_on_path(stub_dir)
            env["CARGO_HOME"] = str(root / "missing-cargo-home")
            env["CARGO_TARGET_DIR"] = str(bad_target / "target")
            self.assertEqual(
                subprocess.run(("git", "init", "-q"), cwd=root).returncode, 0
            )
            result = subprocess.run(
                ("bash", "scripts/rust-lint.sh"),
                cwd=root,
                env=env,
                text=True,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                timeout=360,
            )
            self.assertEqual(result.returncode, 0, result.stdout)
            self.assertIn("rust-lint: CARGO_HOME=", result.stdout)
            self.assertIn("rust-lint: CARGO_TARGET_DIR=", result.stdout)
            self.assertNotIn(str(env["CARGO_HOME"]), result.stdout)
            self.assertNotIn(str(env["CARGO_TARGET_DIR"]), result.stdout)

    def test_timeout_reaps_cargo_process_group_and_lock(self):
        """A timed-out Cargo tree must not leave descendants or its lock behind.

        The stub deliberately ignores TERM in its descendants. A timeout that
        kills only the direct cargo process therefore leaves the marker PID
        alive; the production gate must escalate KILL to the whole process
        group. The lock is created by the stub so this test is independent of
        the product workspace's compile time.
        """
        with tempfile.TemporaryDirectory(prefix="hilo-cargo-timeout-") as tmp:
            root = Path(tmp)
            self._fixture(root)
            stub_dir = root / "stub"
            stub_dir.mkdir()
            rust_analyzer = stub_dir / "rust-analyzer"
            rust_analyzer.write_text(
                "#!/usr/bin/env bash\n"
                "echo 'rust-analyzer 1.98.0 (stub)'\n"
            )
            rust_analyzer.chmod(0o755)
            grandchild = stub_dir / "cargo-grandchild"
            grandchild.write_text(
                "#!/usr/bin/env bash\n"
                "trap '' TERM\n"
                "echo $BASHPID > \"$PID_DIR/grandchild.pid\"\n"
                "sleep 30 &\n"
                "echo $! > \"$PID_DIR/sleep.pid\"\n"
                "wait\n"
            )
            grandchild.chmod(0o755)
            cargo = stub_dir / "cargo"
            cargo.write_text(
                "#!/usr/bin/env bash\n"
                'if [ "$1" = "clippy" ] && [ "$2" = "--version" ]; then\n'
                "  echo 'clippy 1.98.0 (stub)'\n  exit 0\nfi\n"
                'if [ "$1" = "clippy" ]; then\n'
                '  mkdir -p "$CARGO_TARGET_DIR/debug"\n'
                '  : > "$CARGO_TARGET_DIR/debug/.cargo-lock"\n'
                '  "$STUB_GRANDCHILD" &\n'
                '  echo $! > "$PID_DIR/child.pid"\n'
                '  wait\n'
                "fi\n"
            )
            cargo.chmod(0o755)
            cargo_home = root / "cargo-home"
            (cargo_home / "bin").mkdir(parents=True)
            shutil.copyfile(cargo, cargo_home / "bin/cargo")
            (cargo_home / "bin/cargo").chmod(0o755)
            pid_dir = root / "pids"
            pid_dir.mkdir()
            target = root / "target"
            env = self._env_with_rust_analyzer_on_path(stub_dir)
            env.update(
                {
                    "CARGO_HOME": str(root / "cargo-home"),
                    "CARGO_TARGET_DIR": str(target),
                    "PID_DIR": str(pid_dir),
                    "STUB_GRANDCHILD": str(grandchild),
                    "RUST_LINT_TIMEOUT": "1",
                }
            )
            self.assertEqual(
                subprocess.run(("git", "init", "-q"), cwd=root).returncode, 0
            )
            result = subprocess.run(
                ("bash", "scripts/rust-lint.sh"),
                cwd=root,
                env=env,
                text=True,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                timeout=15,
            )
            self.assertEqual(result.returncode, 3, result.stdout)
            self.assertIn("clippy was killed by the 1s budget", result.stdout)
            child_pid = int((pid_dir / "child.pid").read_text())
            grandchild_pid = int((pid_dir / "grandchild.pid").read_text())
            sleep_pid = int((pid_dir / "sleep.pid").read_text())
            for name, pid in (
                ("cargo child", child_pid),
                ("cargo grandchild", grandchild_pid),
                ("cargo grandchild sleeper", sleep_pid),
            ):
                self.assertFalse(
                    self._pid_exists(pid),
                    f"{name} survived timeout: pid={pid}\\n{result.stdout}",
                )
            self.assertFalse(
                (target / "debug/.cargo-lock").exists(),
                result.stdout,
            )

    @staticmethod
    def _pid_exists(pid):
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            return False
        except PermissionError:
            return True
        return True

    def test_dependency_failure_is_not_reported_as_clippy_finding(self):
        with tempfile.TemporaryDirectory(prefix="hilo-cargo-classification-") as tmp:
            root = Path(tmp)
            self._fixture(root)
            stub_dir = root / "stub"
            stub_dir.mkdir()
            (stub_dir / "rust-analyzer").write_text(
                "#!/usr/bin/env bash\necho 'rust-analyzer 1.98.0 (stub)'\n"
            )
            (stub_dir / "rust-analyzer").chmod(0o755)
            self._stub_cargo(
                stub_dir,
                "echo 'error: failed to get dependency: permission denied'\nexit 101",
            )
            cargo_home = root / "fake-cargo-home"
            (cargo_home / "bin").mkdir(parents=True)
            shutil.copyfile(stub_dir / "cargo", cargo_home / "bin/cargo")
            (cargo_home / "bin/cargo").chmod(0o755)
            env = self._env_with_rust_analyzer_on_path(stub_dir)
            env["CARGO_HOME"] = str(cargo_home)
            self.assertEqual(
                subprocess.run(("git", "init", "-q"), cwd=root).returncode, 0
            )
            result = subprocess.run(
                ("bash", "scripts/rust-lint.sh"),
                cwd=root,
                env=env,
                text=True,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                timeout=30,
            )
            self.assertEqual(result.returncode, 2, result.stdout)
            self.assertIn("infrastructure unavailable", result.stdout)
            self.assertNotIn("clippy reported findings", result.stdout)

    # ch:trace row=DF-WARPFS-188 spec=.coding-hermes/board/tasks.jsonl#DF-WARPFS-188 wave=warpfs-foreman-2026-11-30-17-20-36.json#rework test=tests/test_gitreins_rust_guard.py::RustGuardTest.test_untracked_rust_file_blocks_the_skip doc=none:no-document-change-in-scope-grep-found-no-docs-referencing-the-skip-line evidence=/home/kara/.hermes/cache/scratch/warpfs-188-acceptance-battery.log witness=.gitreins/logs/guard-20261130T183844.051094Z.log verdict=none:foreman-will-run-judge commit=none:worker-commit-pending
    # Fix + contract pins for the scope-aware rust-lint skip: the skip's
    # rust_changed set must include UNTRACKED rust files (git ls-files
    # --others --exclude-standard) or a brand-new untracked .rs ships green
    # past the gate (tier-2 judge FAIL, history ddcde6b7). Detection fix
    # landed in dc70110; the skip line wording and fast-path semantics are
    # pinned verbatim below.
    # ── DF-WARPFS-188 skip behavior: contract pins + regression arms ────────
    _SKIP_LINE = (
        "rust-lint: skipped: no rust changes in the graded diff "
        "(board-only commit; DF-WARPFS-188)"
    )

    def _working_stub_env(self, root):
        """Fast full-lane environment: green rust-analyzer + cargo stubs.

        The stub cargo is ALSO copied into CARGO_HOME/bin because
        rust-lint.sh prepends CARGO_HOME/bin ahead of the caller PATH, so a
        stub only on PATH would lose to the (already resolved) cargo-home.
        The clippy stub sleeps briefly before exiting 0: rust-lint.sh
        verifies the setsid'd cargo process group with `ps -o pgid=` a
        moment after the fork, and an instant-exit stub can be dead — or
        worse, PID-recycled on this loaded shared host — before that probe,
        flaking the check as "could not isolate cargo process group". A
        short sleep guarantees the probe sees a live child. Both toolchain
        stubs answer green so the entire lint lane runs in about a second
        entirely inside *root* — never the real toolchain.
        """
        stub_dir = root / "stub"
        stub_dir.mkdir()
        rust_analyzer = stub_dir / "rust-analyzer"
        rust_analyzer.write_text(
            "#!/usr/bin/env bash\necho 'rust-analyzer 1.98.0 (stub)'\n"
        )
        rust_analyzer.chmod(0o755)
        self._stub_cargo(
            stub_dir,
            'if [ "$1" = "clippy" ]; then sleep 0.5; exit 0; fi\n'
            "echo 'running 0 tests'\nexit 0",
        )
        cargo_home = root / "cargo-home"
        (cargo_home / "bin").mkdir(parents=True)
        shutil.copyfile(stub_dir / "cargo", cargo_home / "bin/cargo")
        (cargo_home / "bin/cargo").chmod(0o755)
        # rust-lint.sh only keeps a usable CARGO_TARGET_DIR; pre-create it so
        # the run stays inside the tempdir instead of the shared account cache.
        (root / "target").mkdir()
        env = self._env_with_rust_analyzer_on_path(stub_dir)
        env["CARGO_HOME"] = str(cargo_home)
        env["CARGO_TARGET_DIR"] = str(root / "target")
        return env

    def _commit_fixture(self, root):
        """git init + add + commit so the fixture tree is clean (porcelain empty).

        Identity is passed with -c flags: the shared env builder strips GIT_*
        variables, and the tests must not touch the account gitconfig.
        """
        args = ("git", "-c", "user.name=fixture", "-c",
                "user.email=fixture@example.com")

        def git(*rest):
            return subprocess.run(
                (*args, *rest),
                cwd=root,
                text=True,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
            )

        self.assertEqual(git("init", "-q").returncode, 0)
        self.assertEqual(git("add", ".").returncode, 0)
        self.assertEqual(git("commit", "-q", "-m", "fixture init").returncode, 0)

    def _dirty_board_file(self, root):
        """Leave a board-only untracked file: porcelain non-empty, no rust."""
        board = root / ".coding-hermes" / "board"
        board.mkdir(parents=True)
        (board / "tasks.jsonl").write_text('{"id": "DF-WARPFS-188"}\n')

    def _run_gate(self, root, env):
        return subprocess.run(
            ("bash", "scripts/rust-lint.sh"),
            cwd=root,
            env=env,
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            timeout=120,
        )

    def test_board_only_dirty_tree_skips_fast_with_visible_line(self):
        """Board-only dirty tree: the skip fires fast with the visible line.

        Pins the intended DF-WARPFS-188 fast path: when the ONLY local change
        is grading paperwork (.coding-hermes/board/tasks.jsonl), the script
        exits 0 with the machine-readable skip line before the rust-analyzer
        or clippy legs do any work.
        """
        with tempfile.TemporaryDirectory(prefix="hilo-skip-board-only-") as tmp:
            root = Path(tmp)
            self._fixture(root)
            self._commit_fixture(root)
            self._dirty_board_file(root)
            (root / "cargo-home").mkdir()
            (root / "target").mkdir()
            env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
            env["CARGO_HOME"] = str(root / "cargo-home")
            env["CARGO_TARGET_DIR"] = str(root / "target")
            result = self._run_gate(root, env)
            self.assertEqual(result.returncode, 0, result.stdout)
            self.assertIn(self._SKIP_LINE, result.stdout)
            # Skipped BEFORE the lint lanes ran: no rust-analyzer/clippy work.
            self.assertNotIn("rust-lint: rust-analyzer ran:", result.stdout)
            self.assertNotIn("clippy --workspace", result.stdout)

    def test_untracked_rust_file_blocks_the_skip(self):
        """DEFECT arm (judge FAIL, history ddcde6b7): an untracked .rs lints.

        Pre-fix, the skip detected rust only in the tracked diffs, so a
        fixture whose src/lib.rs was never git-added (porcelain non-empty,
        index empty) hit the skip and exited 0 — exactly how the two
        timeout/classification tests above were silently bypassing the very
        lane they exist to verify, and how broken untracked code shipped
        green. The lint lanes must run instead.
        """
        with tempfile.TemporaryDirectory(prefix="hilo-skip-untracked-") as tmp:
            root = Path(tmp)
            self._fixture(root)
            env = self._working_stub_env(root)
            self.assertEqual(
                subprocess.run(("git", "init", "-q"), cwd=root).returncode, 0
            )
            result = self._run_gate(root, env)
            self.assertEqual(result.returncode, 0, result.stdout)
            self.assertNotIn(self._SKIP_LINE, result.stdout)
            # The lint lanes actually ran: the untracked rust surface is
            # proven, not assumed (rust-analyzer leg precedes clippy).
            self.assertIn("rust-lint: rust-analyzer ran:", result.stdout)
            self.assertIn("rust-lint: clippy --workspace", result.stdout)
            self.assertIn("running 0 tests", result.stdout)

    def test_mixed_diff_with_staged_rust_never_skips(self):
        """Board files in the change set never excuse a staged rust surface."""
        with tempfile.TemporaryDirectory(prefix="hilo-skip-mixed-") as tmp:
            root = Path(tmp)
            self._fixture(root)
            env = self._working_stub_env(root)
            self.assertEqual(
                subprocess.run(("git", "init", "-q"), cwd=root).returncode, 0
            )
            subprocess.run(("git", "add", "."), cwd=root, check=True)
            self._dirty_board_file(root)
            result = self._run_gate(root, env)
            self.assertEqual(result.returncode, 0, result.stdout)
            self.assertNotIn(self._SKIP_LINE, result.stdout)
            self.assertIn("rust-lint: rust-analyzer ran:", result.stdout)
            self.assertIn("running 0 tests", result.stdout)

    def test_clean_tree_gets_full_lint(self):
        """guards.test_on_clean contract: a committed tree pays the full lint."""
        with tempfile.TemporaryDirectory(prefix="hilo-skip-clean-") as tmp:
            root = Path(tmp)
            self._fixture(root)
            env = self._working_stub_env(root)
            self._commit_fixture(root)
            result = self._run_gate(root, env)
            self.assertEqual(result.returncode, 0, result.stdout)
            self.assertNotIn(self._SKIP_LINE, result.stdout)
            self.assertIn("rust-lint: rust-analyzer ran:", result.stdout)
            self.assertIn("rust-lint: clippy --workspace", result.stdout)
            self.assertIn("running 0 tests", result.stdout)

    def test_clippy_warning_blocks_real_guard(self):
        repo = Path(__file__).resolve().parents[1]
        for tool in ("gitreins", "cargo", "git"):
            self.assertIsNotNone(shutil.which(tool), f"required tool missing: {tool}")
        env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
        env.pop("CARGO_TARGET_DIR", None)
        with tempfile.TemporaryDirectory(prefix="hilo-guard-test-") as tmp:
            root = Path(tmp)
            (root / "src").mkdir()
            (root / ".gitreins").mkdir()
            (root / "scripts").mkdir()
            shutil.copyfile(
                repo / ".gitreins/config.yaml", root / ".gitreins/config.yaml"
            )
            shutil.copyfile(
                repo / "scripts/rust-lint.sh", root / "scripts/rust-lint.sh"
            )
            shutil.copyfile(
                repo / "scripts/check_usage_skill.py",
                root / "scripts/check_usage_skill.py",
            )
            (root / "Cargo.toml").write_text(
                '[package]\nname = "hilo_graph"\nversion = "0.1.0"\nedition = "2021"\n'
            )
            # The Makefile triggered the historical C++ misclassification.
            (root / "Makefile").write_text("all:\n\t@true\n")
            source = root / "src/lib.rs"
            source.write_text("pub fn answer() -> bool { true }\n")
            (root / "skills/hilo-usage").mkdir(parents=True)
            (root / "skills/hilo-usage/SKILL.md").write_text("fixture\n")
            (root / "hilo-cli/src/commands").mkdir(parents=True)
            (root / "hilo-cli/src/commands/init.rs").write_text(
                'const HILO_MANAGED_IGNORE_HEADER: &str = "fixture";\n'
                'const HILO_DUCKDB_IGNORE_ENTRY: &str = "fixture";\n'
            )
            (root / "hilo-mcp/src/tools").mkdir(parents=True)
            (root / "hilo-mcp/src/tools/mod.rs").write_text(
                'name: "vfs_fixture".into(),\n'
            )
            shutil.copyfile(
                repo / "scripts/check_usage_skill.py",
                root / "scripts/check_usage_skill.py",
            )

            def run(*args):
                return subprocess.run(
                    args,
                    cwd=root,
                    env=env,
                    text=True,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.STDOUT,
                    timeout=360,
                )

            self.assertEqual(run("git", "init", "-q").returncode, 0)
            self.assertEqual(run("git", "add", ".").returncode, 0)
            clean = run("gitreins", "guard")
            self.assertEqual(clean.returncode, 0, clean.stdout)
            self.assertIn("Tier 1 Guards: PASS", clean.stdout)
            self.assertNotIn("cppcheck", clean.stdout)
            # Valid Rust with a Clippy warning, not a compiler/type error.
            source.write_text("pub fn answer() -> bool { true == true }\n")
            self.assertEqual(run("cargo", "check", "--quiet").returncode, 0)
            self.assertEqual(run("git", "add", "src/lib.rs").returncode, 0)
            bad = run("gitreins", "guard")
            self.assertNotEqual(bad.returncode, 0, bad.stdout)
            self.assertIn("Tier 1 Guards: FAIL", bad.stdout)
            self.assertNotIn("cppcheck", bad.stdout)
            # Print bounded real evidence for reviewers, not fabricated output.
            print(
                "clean guard exit:",
                clean.returncode,
                "Clippy-violating guard exit:",
                bad.returncode,
            )

    def test_broken_rust_analyzer_fails_real_guard(self):
        """NEGATIVE CONTROL (INT-GITREINS-003): an unusable rust-analyzer FAILS.

        Pre-change this scenario PASSED: engine/lsp.py run_lsp_check() returns
        [] when the tool fails to initialize (and when it is not on PATH at
        all), and guard_manager.py _check_lsp() turns that empty list into
        "  rust-analyzer — clean" with passed=True. The gate now proves the
        tool runs, so a present-but-broken binary must block the commit.
        """
        for tool in ("gitreins", "cargo", "git"):
            self.assertIsNotNone(shutil.which(tool), f"required tool missing: {tool}")
        with tempfile.TemporaryDirectory(prefix="hilo-ra-broken-") as tmp:
            root = Path(tmp)
            fixture = root / "fixture"
            fixture.mkdir()
            self._fixture(fixture)
            # A rustup shim with no component installed: present + executable,
            # exits non-zero with the real toolchain's error text.
            stub_dir = root / "stub"
            stub_dir.mkdir()
            stub = stub_dir / "rust-analyzer"
            stub.write_text(
                "#!/usr/bin/env bash\n"
                "echo \"error: Unknown binary 'rust-analyzer' in official toolchain"
                " 'stable-x86_64-unknown-linux-gnu'.\" >&2\n"
                "exit 101\n"
            )
            stub.chmod(0o755)
            env = self._env_with_rust_analyzer_on_path(stub_dir)

            def run(*args):
                return subprocess.run(
                    args,
                    cwd=fixture,
                    env=env,
                    text=True,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.STDOUT,
                    timeout=360,
                )

            self.assertEqual(run("git", "init", "-q").returncode, 0)
            self.assertEqual(run("git", "add", ".").returncode, 0)
            guard = run("gitreins", "guard")
            self.assertNotEqual(guard.returncode, 0, guard.stdout)
            self.assertIn("Tier 1 Guards: FAIL", guard.stdout)
            # The failing leg must be identifiable as the rust-analyzer leg,
            # and the summary must carry the remedy (the guard echoes only the
            # LAST line of a failing leg's output).
            self.assertIn("rust-analyzer", guard.stdout)
            self.assertIn("rustup component add rust-analyzer", guard.stdout)
            # The phantom green tick, and the native lsp leg, are gone.
            self.assertNotIn("rust-analyzer — clean", guard.stdout)
            self.assertNotIn("true == true", guard.stdout)
            print(
                "broken rust-analyzer guard exit:",
                guard.returncode,
                "|",
                [ln for ln in guard.stdout.splitlines() if "rust-lint" in ln],
            )

    def test_working_rust_analyzer_passes_and_reports_version(self):
        """The gate must name the binary it proved AND let a healthy tree through.

        The stub is deliberate: the point of this row is that a toolchain
        component's presence must not be assumed, so the test cannot itself
        depend on one being installed. It pins the script contract — exit 0
        only after printing "rust-analyzer ran: <resolved path> — <version>".
        """
        for tool in ("gitreins", "cargo", "git"):
            self.assertIsNotNone(shutil.which(tool), f"required tool missing: {tool}")
        with tempfile.TemporaryDirectory(prefix="hilo-ra-working-") as tmp:
            root = Path(tmp)
            fixture = root / "fixture"
            fixture.mkdir()
            self._fixture(fixture)
            stub_dir = root / "stub"
            stub_dir.mkdir()
            stub = stub_dir / "rust-analyzer"
            stub.write_text(
                "#!/usr/bin/env bash\n"
                "echo 'rust-analyzer 1.98.0 (stub-for-test)'\n"
                "exit 0\n"
            )
            stub.chmod(0o755)
            env = self._env_with_rust_analyzer_on_path(stub_dir)

            def run(*args):
                return subprocess.run(
                    args,
                    cwd=fixture,
                    env=env,
                    text=True,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.STDOUT,
                    timeout=360,
                )

            self.assertEqual(run("git", "init", "-q").returncode, 0)
            self.assertEqual(run("git", "add", ".").returncode, 0)
            # (1) The gate's own output proves the tool ran: resolved path +
            # reported version. (gitreins guard prints only a per-leg status
            # line for a PASSING leg, so the proof is asserted here.)
            gate = run("bash", "scripts/rust-lint.sh")
            self.assertEqual(gate.returncode, 0, gate.stdout)
            self.assertIn("rust-lint: rust-analyzer ran:", gate.stdout)
            self.assertIn(str(stub), gate.stdout)
            self.assertIn("rust-analyzer 1.98.0 (stub-for-test)", gate.stdout)
            # clippy + the graph lib suite stay enforced behind it.
            self.assertIn("rust-lint: clippy --workspace", gate.stdout)
            self.assertIn("running 0 tests", gate.stdout)
            # (2) The real guard passes with the healthy tool.
            guard = run("gitreins", "guard")
            self.assertEqual(guard.returncode, 0, guard.stdout)
            self.assertIn("Tier 1 Guards: PASS", guard.stdout)
            print(
                "working rust-analyzer gate exit:",
                gate.returncode,
                "guard exit:",
                guard.returncode,
                "|",
                [ln for ln in gate.stdout.splitlines() if "rust-lint" in ln],
            )


if __name__ == "__main__":
    unittest.main()
