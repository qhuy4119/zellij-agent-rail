"""Tests for the platform-independent logic of claude-zellij-status.py.

Run with `python -m unittest discover -s contrib` from the repository root.
"""

import importlib.util
import io
import os
import pathlib
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

_PATH = pathlib.Path(__file__).with_name("claude-zellij-status.py")
_SPEC = importlib.util.spec_from_file_location("claude_zellij_status", _PATH)
status = importlib.util.module_from_spec(_SPEC)
_SPEC.loader.exec_module(status)


def stdin_of(text):
    return lambda: text


def no_stdin():
    raise AssertionError("stdin must not be read for this command")


class OscBodyTest(unittest.TestCase):
    def test_plain_states(self):
        for state in ("working", "done", "error", "idle"):
            self.assertEqual(status.osc_body(state, no_stdin), f"state={state}:app=claude")

    def test_blocked_is_a_permission_wait(self):
        self.assertEqual(
            status.osc_body("blocked", no_stdin), "state=blocked:app=claude:kind=permission"
        )

    def test_clear_carries_no_app(self):
        self.assertEqual(status.osc_body("clear", no_stdin), "state=clear")

    def test_unknown_command(self):
        self.assertIsNone(status.osc_body("blocked;evil", no_stdin))
        self.assertIsNone(status.osc_body("", no_stdin))


class NotifyTest(unittest.TestCase):
    def body(self, text):
        return status.osc_body("notify", stdin_of(text))

    def test_permission_prompt(self):
        self.assertEqual(
            self.body('{"notification_type": "permission_prompt"}'),
            "state=blocked:app=claude:kind=permission",
        )

    def test_elicitation_dialog(self):
        self.assertEqual(
            self.body('{"notification_type": "elicitation_dialog"}'),
            "state=blocked:app=claude:kind=question",
        )

    def test_other_notifications_report_nothing(self):
        self.assertIsNone(self.body('{"notification_type": "idle_prompt"}'))
        self.assertIsNone(self.body('{"message": "no type"}'))

    def test_malformed_input_reports_nothing(self):
        self.assertIsNone(self.body("not json"))
        self.assertIsNone(self.body('["permission_prompt"]'))
        self.assertIsNone(self.body(""))
        self.assertIsNone(self.body('{"notification_type": ["permission_prompt"]}'))


class SessionStartTest(unittest.TestCase):
    def body(self, text):
        return status.osc_body("session-start", stdin_of(text))

    def test_fresh_prompt_sources_report_idle(self):
        for source in ("startup", "resume", "clear"):
            self.assertEqual(
                self.body(f'{{"source": "{source}"}}'), "state=idle:app=claude", source
            )

    def test_other_sources_report_nothing(self):
        for source in ("compact", "fork", "", "STARTUP"):
            self.assertIsNone(self.body(f'{{"source": "{source}"}}'), source)

    def test_missing_or_malformed_source(self):
        self.assertIsNone(self.body("{}"))
        self.assertIsNone(self.body('{"source": null}'))
        self.assertIsNone(self.body('{"source": ["startup"]}'))
        self.assertIsNone(self.body("garbage"))


NPM_CLI = r"C:\Users\me\AppData\Roaming\npm\node_modules\@anthropic-ai\claude-code\cli.js"


class CommandLineMatcherTest(unittest.TestCase):
    def test_claude_exe_needs_no_command_line(self):
        self.assertTrue(status.is_claude_process("claude.exe", None))
        self.assertTrue(status.is_claude_process("Claude.EXE", None))

    def test_node_running_the_npm_package(self):
        for command_line in (
            f'"C:\\Program Files\\nodejs\\node.exe" "{NPM_CLI}" --resume',
            # npm's claude.cmd shim doubles the separator after %~dp0.
            r'"C:\Program Files\nodejs\node.exe"  "C:\Users\me\AppData\Roaming\npm\\node_modules\@anthropic-ai\claude-code\cli.js"',
            f"node --max-old-space-size=8192 {NPM_CLI}",
            "node /home/me/.npm-global/lib/node_modules/@anthropic-ai/claude-code/cli.js",
            r'node "C:\nvm\v22\node_modules\@anthropic-ai\claude-code\cli-wrapper.cjs"',
        ):
            self.assertTrue(status.is_claude_process("node.exe", command_line), command_line)

    def test_node_running_something_else(self):
        for command_line in (
            None,
            "",
            "node.exe",
            r'node C:\npm\node_modules\@earendil-works\pi-coding-agent\dist\bundle\cli.js',
            r"node C:\npm\node_modules\claude-code-router\cli.js",
            r"node C:\projects\claude-code\cli.js",
            # The package path only as a later argument, not the script run.
            f"node other.js {NPM_CLI}",
            # An option whose value is a separate token is not skipped, so
            # the match fails closed.
            f"node --require hook.js {NPM_CLI}",
            r"node C:\npm\node_modules\@anthropic-ai\claude-code\README.md",
        ):
            self.assertFalse(status.is_claude_process("node.exe", command_line), command_line)

    def test_other_executables_never_match(self):
        self.assertFalse(status.is_claude_process("python.exe", f"python {NPM_CLI}"))
        self.assertFalse(status.is_claude_process("claude-code.exe", None))


class FindAncestorTest(unittest.TestCase):
    PROCESSES = {
        10: (9, "python.exe"),
        9: (8, "bash.exe"),
        8: (7, "node.exe"),  # an MCP server, not Claude Code
        7: (6, "node.exe"),  # Claude Code from npm
        6: (5, "claude.exe"),
        5: (0, "explorer.exe"),
    }
    COMMAND_LINES = {8: r"node C:\tools\server.js", 7: f"node {NPM_CLI}"}

    def command_line_of(self, pid):
        return self.COMMAND_LINES.get(pid)

    def test_nearest_claude_ancestor_wins(self):
        self.assertEqual(status.find_claude_ancestor(10, self.PROCESSES, self.command_line_of), 7)

    def test_unreadable_command_line_skips_node(self):
        self.assertEqual(status.find_claude_ancestor(10, self.PROCESSES, lambda pid: None), 6)

    def test_no_ancestor(self):
        processes = {3: (2, "python.exe"), 2: (1, "cmd.exe")}
        self.assertIsNone(status.find_claude_ancestor(3, processes, self.command_line_of))

    def test_parent_cycle_terminates(self):
        processes = {3: (2, "python.exe"), 2: (3, "cmd.exe")}
        self.assertIsNone(status.find_claude_ancestor(3, processes, self.command_line_of))

    def test_command_line_read_only_for_node(self):
        seen = []
        status.find_claude_ancestor(10, self.PROCESSES, lambda pid: seen.append(pid))
        self.assertEqual(seen, [8, 7])


class MainTest(unittest.TestCase):
    """main() and the top-level guard, with the WinAPI layer replaced."""

    def setUp(self):
        handle, self.log_path = tempfile.mkstemp()
        os.close(handle)
        self.addCleanup(os.remove, self.log_path)

    def run_main(self, argv, environ, stdin=""):
        stdout = io.StringIO()
        with mock.patch.object(status.sys, "argv", ["status.py", *argv]), \
             mock.patch.dict(status.os.environ, environ, clear=True), \
             mock.patch.object(status.os, "name", "nt"), \
             mock.patch.object(status, "read_stdin", lambda: stdin), \
             mock.patch.object(status, "report") as report, \
             mock.patch.object(sys, "stdout", stdout):
            status.main()
        self.assertEqual(stdout.getvalue(), "")
        return report

    def log_text(self):
        with open(self.log_path, encoding="utf-8") as log_file:
            return log_file.read()

    def test_outside_zellij_does_nothing(self):
        report = self.run_main(["working"], {status.LOG_ENV: self.log_path})
        report.assert_not_called()
        self.assertEqual(self.log_text(), "")

    def test_reports_in_zellij(self):
        report = self.run_main(["working"], {"ZELLIJ": "0"})
        report.assert_called_once_with("state=working:app=claude")

    def test_session_start_reads_stdin(self):
        report = self.run_main(["session-start"], {"ZELLIJ": "0"}, '{"source": "resume"}')
        report.assert_called_once_with("state=idle:app=claude")

    def test_unknown_command_is_logged(self):
        report = self.run_main(["bogus"], {"ZELLIJ": "0", status.LOG_ENV: self.log_path})
        report.assert_not_called()
        self.assertIn("unknown command 'bogus'", self.log_text())

    def test_log_appends_one_line_per_call(self):
        env = {"ZELLIJ": "0", status.LOG_ENV: self.log_path}
        self.run_main(["bogus"], env)
        self.run_main(["bogus"], env)
        self.assertEqual(len(self.log_text().splitlines()), 2)

    def test_unwritable_log_is_ignored(self):
        missing = os.path.join(self.log_path + ".dir", "status.log")
        self.run_main(["bogus"], {"ZELLIJ": "0", status.LOG_ENV: missing})

    def run_failing(self, error):
        stdout = io.StringIO()
        env = {"ZELLIJ": "0", status.LOG_ENV: self.log_path}
        with mock.patch.object(status.sys, "argv", ["status.py", "working"]), \
             mock.patch.dict(status.os.environ, env, clear=True), \
             mock.patch.object(status.os, "name", "nt"), \
             mock.patch.object(status, "report", side_effect=error), \
             mock.patch.object(sys, "stdout", stdout):
            status.run()
        self.assertEqual(stdout.getvalue(), "")

    def test_report_failure_is_logged_not_raised(self):
        self.run_failing(status.ReportError("no Claude Code ancestor process"))
        self.assertIn("failed: no Claude Code ancestor process", self.log_text())

    def test_unexpected_error_is_logged_not_raised(self):
        self.run_failing(OSError("access denied"))
        self.assertIn("failed: OSError: access denied", self.log_text())

    def test_interrupt_is_logged_not_raised(self):
        self.run_failing(KeyboardInterrupt())
        self.assertIn("stopped: KeyboardInterrupt", self.log_text())

    def test_exit_request_is_logged_not_raised(self):
        self.run_failing(SystemExit(2))
        self.assertIn("stopped: SystemExit", self.log_text())


class EntryPointTest(unittest.TestCase):
    """The script's top level always ends the process with exit code 0."""

    def test_exits_zero_after_a_normal_run(self):
        with mock.patch.object(status, "run"), \
             mock.patch.object(status.os, "_exit") as exit_:
            status.entry_point()
        exit_.assert_called_once_with(0)

    def test_exits_zero_when_interrupted_while_logging(self):
        # A second interrupt landing in the handler of the first escapes
        # run(); the process still ends with 0 (os._exit is mocked here, so
        # the interrupt is seen again afterwards).
        with mock.patch.object(status, "main", side_effect=KeyboardInterrupt), \
             mock.patch.object(status, "log", side_effect=KeyboardInterrupt), \
             mock.patch.object(status.os, "_exit") as exit_:
            with self.assertRaises(KeyboardInterrupt):
                status.entry_point()
        exit_.assert_called_once_with(0)

    def test_interrupted_process_exits_zero_silently(self):
        program = (
            "import importlib.util, sys\n"
            "spec = importlib.util.spec_from_file_location('status', sys.argv[1])\n"
            "status = importlib.util.module_from_spec(spec)\n"
            "spec.loader.exec_module(status)\n"
            "def interrupted():\n"
            "    raise KeyboardInterrupt\n"
            "status.main = interrupted\n"
            "status.log = lambda message: (_ for _ in ()).throw(KeyboardInterrupt())\n"
            "status.entry_point()\n"
        )
        result = subprocess.run(
            [sys.executable, "-I", "-c", program, str(_PATH)],
            capture_output=True,
            env={k: v for k, v in os.environ.items() if k != status.LOG_ENV},
            timeout=60,
        )
        self.assertEqual(result.returncode, 0)
        self.assertEqual(result.stdout, b"")
        self.assertEqual(result.stderr, b"")


if __name__ == "__main__":
    unittest.main()
