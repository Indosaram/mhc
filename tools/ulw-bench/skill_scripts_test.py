# SPDX-License-Identifier: MIT
"""Tests for the shipped Python skill scripts in a system whose text encoding is not UTF-8.

Run: uv run --no-project --python 3.12 --with typer python -B tools/ulw-bench/skill_scripts_test.py
"""
from __future__ import annotations

import contextlib
import importlib.util
import io
import json
import os
import subprocess
import sys
import tempfile
import types
import unittest
from pathlib import Path
from unittest import mock

sys.dont_write_bytecode = True
SKILLS = Path(__file__).resolve().parents[2] / "assets/omo-latest/skills"
PROGRAMMING = SKILLS / "programming/scripts"
# cp949 has neither of the first two characters; U+D504 is Korean.
TEXT = "\u2713 \u00e9 \ud504"

# Prepended to code run by run_legacy(): load(path) imports a script by file path.
PRELUDE = """
import importlib.util, json, subprocess, sys
from pathlib import Path
def load(path):
    spec = importlib.util.spec_from_file_location("script", path)
    module = importlib.util.module_from_spec(spec)
    sys.modules["script"] = module
    spec.loader.exec_module(module)
    return module
TEXT = json.loads(sys.argv[1])
EMIT = f"import sys; sys.stdout.buffer.write({TEXT.encode()!r})"
"""


def legacy_env(**extra: str) -> dict[str, str]:
    """An environment without UTF-8 defaults: ASCII or the ANSI code page for files and pipes, cp949 for output."""
    return {
        **os.environ, "PYTHONUTF8": "0", "PYTHONCOERCECLOCALE": "0", "LC_ALL": "C",
        "PYTHONIOENCODING": "cp949", "PYTHONDONTWRITEBYTECODE": "1", **extra,
    }


def run_python(*args: str, env: dict[str, str] | None = None, cwd: Path | None = None) -> str:
    done = subprocess.run([sys.executable, *args], capture_output=True, env=env or legacy_env(), cwd=cwd)
    if done.returncode != 0:
        raise AssertionError(done.stderr.decode("utf-8", "replace"))
    return done.stdout.decode("utf-8")


def run_legacy(code: str, *args: str) -> str:
    return run_python("-c", PRELUDE + code, json.dumps(TEXT), *args)


def load(path: Path) -> types.ModuleType:
    spec = importlib.util.spec_from_file_location(path.stem.replace("-", "_"), path)
    if spec is None or spec.loader is None:
        raise AssertionError(f"cannot load {path}")
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


class TempDirCase(unittest.TestCase):
    def setUp(self) -> None:
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)


class LegacyEncodingTests(TempDirCase):
    def test_ast_grep_reads_and_prints_matches(self) -> None:
        out = run_legacy(
            """
helper = load(sys.argv[2])
matches = json.dumps([{"file": "a.ts", "text": TEXT}], ensure_ascii=False)
real = helper.run_sg
fake = f"import sys; sys.stdout.buffer.write({matches.encode()!r})"
helper.require_binary = lambda: Path(sys.executable)
helper.run_sg = lambda binary, args, **options: real(binary, ["-c", fake], **options)
sys.exit(helper.main(["search", "foo($A)", "--lang", "ts"]))
""",
            str(SKILLS / "ast-grep/scripts/ast_grep_helper.py"),
        )
        self.assertIn(TEXT, out)

    def test_opencode_output_is_read_as_utf8(self) -> None:
        out = run_legacy(
            """
sys.path.insert(0, sys.argv[2])
from agent_sessions import opencode
opencode.shutil.which = lambda name: sys.executable
print(json.dumps(opencode._opencode_text(["-c", EMIT])))
""",
            str(SKILLS / "coding-agent-sessions/scripts"),
        )
        self.assertEqual(json.loads(out), TEXT)

    def test_session_finder_prints_any_text(self) -> None:
        out = run_legacy(
            """
import runpy
runpy.run_module = lambda name, run_name: print(TEXT)
runpy.run_path(sys.argv[2], run_name="__main__")
""",
            str(SKILLS / "coding-agent-sessions/scripts/find-agent-sessions.py"),
        )
        self.assertEqual(out.strip(), TEXT)

    def test_browser_template_output_is_read_as_utf8(self) -> None:
        (self.root / "page.js").write_text(f"process.stdout.write({json.dumps(TEXT)})", encoding="utf-8")
        out = run_legacy(
            """
sys.path.insert(0, sys.argv[2])
from engine import executor
executor.TEMPLATES_DIR = sys.argv[3]
print(json.dumps(executor._run_node_template("page.js", {})))
""",
            str(SKILLS / "ultimate-browsing"), str(self.root),
        )
        self.assertEqual(json.loads(out), [0, TEXT, ""])

    def test_browsing_engine_prints_any_page(self) -> None:
        out = run_legacy(
            """
import runpy, types
sys.path.insert(0, sys.argv[2])
import engine
result = types.SimpleNamespace(content=TEXT, summary="", ok=True, verdict="", profile_used="", trace=[], provenance="", snapshot_timestamp=None)
engine.fetch = lambda *args, **options: result
sys.argv = ["engine", "https://example.com/"]
runpy.run_module("engine", run_name="__main__")
""",
            str(SKILLS / "ultimate-browsing"),
        )
        self.assertEqual(out.strip(), TEXT)

    def test_agents_file_report_is_printed_and_saved(self) -> None:
        (self.root / ".mhc/init-deep").mkdir(parents=True)
        # One parent and one child share a block, so the report quotes a line of it.
        block = "".join(f"- {TEXT} shared rule number {n}\n" for n in range(3))
        (self.root / "AGENTS.md").write_text(block + "x\n" * 57, encoding="utf-8")
        (self.root / "sub").mkdir()
        (self.root / "sub/AGENTS.md").write_text("distinct domain\n" + block + "y\n" * 36, encoding="utf-8")
        done = subprocess.run(
            [sys.executable, str(SKILLS / "init-deep/scripts/verify.py"), "--all"],
            capture_output=True, env=legacy_env(), cwd=self.root,
        )
        report = done.stdout.decode("utf-8")
        self.assertEqual(done.returncode, 1, done.stderr.decode("utf-8", "replace"))
        self.assertIn(TEXT, report)
        saved = (self.root / ".mhc/init-deep/verify.txt").read_text(encoding="utf-8")
        self.assertEqual(saved.splitlines(), report.splitlines())

    def test_go_project_holds_the_template_text(self) -> None:
        # No go program on PATH: the script writes go.mod itself.
        run_python(
            str(PROGRAMMING / "go/new-project.py"), "demo", "--path", str(self.root),
            env=legacy_env(PATH=str(self.root)),
        )
        template = (PROGRAMMING / "go/templates/ci.yml").read_text(encoding="utf-8")
        self.assertEqual((self.root / "demo/.github/workflows/ci.yml").read_text(encoding="utf-8"), template)
        self.assertIn("\u2014", (self.root / "demo/AGENTS.md").read_text(encoding="utf-8"))
        self.assertIn("module demo", (self.root / "demo/go.mod").read_text(encoding="utf-8"))

    def test_python_project_keeps_the_existing_text(self) -> None:
        out = run_legacy(
            """
script = load(sys.argv[2])
root = Path(sys.argv[3])
def fake_run(cmd, **options):
    if cmd[1] == "init":
        project = Path(cmd[-1])
        project.mkdir()
        (project / "pyproject.toml").write_text(f'description = "{TEXT}"\\n', encoding="utf-8")
    return subprocess.CompletedProcess(cmd, 0, "", "")
script.subprocess = type("Fake", (), {"run": staticmethod(fake_run)})
script.main("demo", path=root, lib=False)
""",
            str(PROGRAMMING / "python/new-project.py"), str(self.root),
        )
        self.assertIn("\u2713 Created", out)
        self.assertIn(f'description = "{TEXT}"', (self.root / "demo/pyproject.toml").read_text(encoding="utf-8"))

    def test_rust_project_keeps_the_existing_text(self) -> None:
        run_legacy(
            """
script = load(sys.argv[2])
root = Path(sys.argv[3])
def fake_run(cmd, **options):
    project = Path(cmd[2])
    (project / "src").mkdir(parents=True)
    (project / "Cargo.toml").write_text(f'# {TEXT}\\nedition = "2024"\\n', encoding="utf-8")
script.subprocess.run = fake_run
script.main("demo", path=root)
""",
            str(PROGRAMMING / "rust/new-project.py"), str(self.root),
        )
        manifest = (self.root / "demo/Cargo.toml").read_text(encoding="utf-8")
        self.assertIn(f"# {TEXT}\n", manifest)
        self.assertIn('rust-version = "1.85"', manifest)

    def test_new_script_is_written_as_utf8(self) -> None:
        dest = self.root / "demo.py"
        out = run_python(str(PROGRAMMING / "python/new-script.py"), "demo", "--output", str(dest))
        self.assertIn("\u2713 Created", out)
        self.assertIn("# \u2500\u2500\u2500 How to run", dest.read_text(encoding="utf-8"))


class ProgramLookupTests(unittest.TestCase):
    def test_ast_grep_installer_on_windows_falls_back_to_powershell(self) -> None:
        helper = load(SKILLS / "ast-grep/scripts/ast_grep_helper.py")
        for found, program in ((None, "powershell"), ("C:/pwsh.exe", "C:/pwsh.exe")):
            with (
                self.subTest(program),
                mock.patch.object(helper, "os", types.SimpleNamespace(name="nt")),
                mock.patch.object(helper.shutil, "which", return_value=found),
                mock.patch.object(helper.subprocess, "run", return_value=mock.Mock(returncode=0)) as run,
                contextlib.redirect_stderr(io.StringIO()),
            ):
                self.assertEqual(helper.cmd_install(mock.Mock()), 0)
                installer = str(SKILLS / "ast-grep/install.ps1")
                run.assert_called_once_with([program, "-ExecutionPolicy", "Bypass", "-File", installer])

    def test_ast_grep_installer_names_a_missing_shell(self) -> None:
        helper = load(SKILLS / "ast-grep/scripts/ast_grep_helper.py")
        stderr = io.StringIO()
        with (
            mock.patch.object(helper, "os", types.SimpleNamespace(name="nt")),
            mock.patch.object(helper.shutil, "which", return_value=None),
            mock.patch.object(helper.subprocess, "run", side_effect=FileNotFoundError(2, "not found")),
            contextlib.redirect_stderr(stderr),
        ):
            self.assertEqual(helper.cmd_install(mock.Mock()), 1)
        self.assertIn("cannot start powershell", stderr.getvalue())

    def test_lighthouse_starts_npm_by_its_full_path(self) -> None:
        script = load(SKILLS / "frontend/scripts/perfection/lighthouse-audit.py")
        with (
            mock.patch.object(script.shutil, "which", return_value="C:/node/npm.CMD"),
            mock.patch.object(script.subprocess, "run") as run,
            contextlib.redirect_stdout(io.StringIO()),
        ):
            script._install_node_deps()
        self.assertEqual(run.call_args.args[0][0], "C:/node/npm.CMD")

    def test_lighthouse_names_a_missing_program(self) -> None:
        script = load(SKILLS / "frontend/scripts/perfection/lighthouse-audit.py")
        stdout = io.StringIO()
        with (
            mock.patch.object(script.shutil, "which", return_value=None),
            contextlib.redirect_stdout(stdout),
            self.assertRaises(SystemExit),
        ):
            script._check_node_deps()
        self.assertIn("node not found on PATH", stdout.getvalue())


if __name__ == "__main__":
    unittest.main()
