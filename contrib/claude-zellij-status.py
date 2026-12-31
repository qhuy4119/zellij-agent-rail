"""Report Claude Code's state to Zellij from Claude Code hooks (Windows).

Claude Code reports working / blocked / done to Zellij with OSC 7501 only
when the terminal answers its `OSC 7501 ; ?` probe. On Windows the answer
from Zellij does not get back through ConPTY, so Claude Code never reports
and the rail cannot list it as an agent. This script sends the same reports
from hooks instead.

Hooks run in a hidden console of their own, so the script attaches to the
console of its Claude Code ancestor (claude.exe, or node.exe running the npm
package) before writing; output written there reaches the Zellij pane like
any other program output.

Usage in ~/.claude/settings.json: run `python -I <this file> <command>` from
the hooks listed in the README. It does nothing outside Zellij or off
Windows, never prints to stdout (UserPromptSubmit and SessionStart output
would become prompt context), and always exits 0 so it can never block
Claude Code. Set CLAUDE_ZELLIJ_STATUS_LOG to a file path to have every
report and every failure appended to that file.
"""

import ctypes
import datetime
import json
import os
import re
import sys

LOG_ENV = "CLAUDE_ZELLIJ_STATUS_LOG"

STATES = {"working", "blocked", "done", "error", "idle", "clear"}

# Notification types that mean Claude Code is waiting for the user.
BLOCKING_NOTIFICATIONS = {
    "permission_prompt": "permission",
    "elicitation_dialog": "question",
}

# SessionStart sources after which Claude Code sits at an empty prompt.
# "compact" is left out because compaction happens in the middle of a turn.
IDLE_SESSION_SOURCES = {"startup", "resume", "clear"}

# How many parents to walk up from the hook before giving up; hooks run a few
# shells deep at most.
ANCESTOR_DEPTH = 16

# The npm package's entry script, as the first non-option argument to node.
CLAUDE_CODE_SCRIPT = re.compile(
    r"/node_modules/@anthropic-ai/claude-code/[^/]+(/[^/]+)*\.[cm]?js$",
    re.IGNORECASE,
)


class ReportError(Exception):
    pass


def parse_event(text):
    try:
        event = json.loads(text)
    except ValueError:
        return {}
    return event if isinstance(event, dict) else {}


def osc_body(command, read_stdin):
    """The OSC 7501 body to send for a hook command, or None to send nothing.

    `read_stdin` is called only for commands that take the hook's JSON event.
    """
    if command == "notify":
        event = parse_event(read_stdin())
        kind = BLOCKING_NOTIFICATIONS.get(str(event.get("notification_type")))
        return None if kind is None else f"state=blocked:app=claude:kind={kind}"
    if command == "session-start":
        event = parse_event(read_stdin())
        if str(event.get("source")) in IDLE_SESSION_SOURCES:
            return "state=idle:app=claude"
        return None
    if command == "blocked":
        return "state=blocked:app=claude:kind=permission"
    if command == "clear":
        return "state=clear"
    if command in STATES:
        return f"state={command}:app=claude"
    return None


def script_argument(command_line):
    """The first non-option argument of a Windows command line, or None.

    Quoting is handled only as far as paths need it; anything unusual yields
    a token that will not match, which errs on the side of not attaching.
    """
    tokens = re.findall(r'"([^"]*)"|(\S+)', command_line)
    for quoted, bare in tokens[1:]:
        token = quoted or bare
        if not token.startswith("-"):
            return token
    return None


def is_claude_process(exe, command_line):
    """Whether a process is Claude Code, from its image name and command line.

    node.exe hosts many programs, so it counts only when its script is the
    Claude Code npm package.
    """
    exe = exe.lower()
    if exe == "claude.exe":
        return True
    if exe != "node.exe" or not command_line:
        return False
    script = script_argument(command_line)
    return script is not None and bool(
        CLAUDE_CODE_SCRIPT.search(script.replace("\\", "/"))
    )


def find_claude_ancestor(pid, processes, command_line_of):
    """Walk up from `pid` through `processes` ({pid: (parent pid, exe)})."""
    for _ in range(ANCESTOR_DEPTH):
        if pid not in processes:
            return None
        parent, exe = processes[pid]
        command_line = command_line_of(pid) if exe.lower() == "node.exe" else None
        if is_claude_process(exe, command_line):
            return pid
        pid = parent
    return None


def log(message):
    path = os.environ.get(LOG_ENV)
    if not path:
        return
    stamp = datetime.datetime.now().isoformat(timespec="milliseconds")
    try:
        with open(path, "a", encoding="utf-8") as log_file:
            log_file.write(f"{stamp} pid={os.getpid()} {' '.join(sys.argv[1:])}: {message}\n")
    except OSError:
        pass


class WinApi:
    TH32CS_SNAPPROCESS = 0x2
    PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
    PROCESS_COMMAND_LINE_INFORMATION = 60
    GENERIC_READ_WRITE = 0x80000000 | 0x40000000
    FILE_SHARE_READ_WRITE = 0x1 | 0x2
    OPEN_EXISTING = 3
    INVALID_HANDLE_VALUE = ctypes.c_void_p(-1).value

    def __init__(self):
        from ctypes import wintypes

        class ProcessEntry(ctypes.Structure):
            _fields_ = [
                ("dwSize", wintypes.DWORD),
                ("cntUsage", wintypes.DWORD),
                ("th32ProcessID", wintypes.DWORD),
                ("th32DefaultHeapID", ctypes.c_void_p),
                ("th32ModuleID", wintypes.DWORD),
                ("cntThreads", wintypes.DWORD),
                ("th32ParentProcessID", wintypes.DWORD),
                ("pcPriClassBase", ctypes.c_long),
                ("dwFlags", wintypes.DWORD),
                ("szExeFile", ctypes.c_wchar * 260),
            ]

        class UnicodeString(ctypes.Structure):
            _fields_ = [
                ("Length", wintypes.USHORT),
                ("MaximumLength", wintypes.USHORT),
                ("Buffer", ctypes.c_void_p),
            ]

        self.ProcessEntry = ProcessEntry
        self.UnicodeString = UnicodeString

        k = ctypes.WinDLL("kernel32", use_last_error=True)
        k.CreateToolhelp32Snapshot.argtypes = [wintypes.DWORD, wintypes.DWORD]
        k.CreateToolhelp32Snapshot.restype = wintypes.HANDLE
        for name in ("Process32FirstW", "Process32NextW"):
            getattr(k, name).argtypes = [wintypes.HANDLE, ctypes.POINTER(ProcessEntry)]
            getattr(k, name).restype = wintypes.BOOL
        k.CloseHandle.argtypes = [wintypes.HANDLE]
        k.CloseHandle.restype = wintypes.BOOL
        k.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
        k.OpenProcess.restype = wintypes.HANDLE
        k.FreeConsole.argtypes = []
        k.FreeConsole.restype = wintypes.BOOL
        k.AttachConsole.argtypes = [wintypes.DWORD]
        k.AttachConsole.restype = wintypes.BOOL
        k.CreateFileW.argtypes = [
            wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD, wintypes.LPVOID,
            wintypes.DWORD, wintypes.DWORD, wintypes.HANDLE,
        ]
        k.CreateFileW.restype = wintypes.HANDLE
        k.WriteConsoleW.argtypes = [
            wintypes.HANDLE, wintypes.LPCWSTR, wintypes.DWORD,
            ctypes.POINTER(wintypes.DWORD), wintypes.LPVOID,
        ]
        k.WriteConsoleW.restype = wintypes.BOOL
        self.kernel32 = k

        nt = ctypes.WinDLL("ntdll")
        nt.NtQueryInformationProcess.argtypes = [
            wintypes.HANDLE, wintypes.ULONG, wintypes.LPVOID, wintypes.ULONG,
            ctypes.POINTER(wintypes.ULONG),
        ]
        nt.NtQueryInformationProcess.restype = ctypes.c_long
        self.ntdll = nt

    def _invalid(self, handle):
        return handle is None or handle == self.INVALID_HANDLE_VALUE

    def processes(self):
        """{pid: (parent pid, exe name)} for every running process."""
        k = self.kernel32
        snapshot = k.CreateToolhelp32Snapshot(self.TH32CS_SNAPPROCESS, 0)
        if self._invalid(snapshot):
            raise ReportError(f"CreateToolhelp32Snapshot failed ({ctypes.get_last_error()})")
        try:
            table = {}
            entry = self.ProcessEntry()
            entry.dwSize = ctypes.sizeof(self.ProcessEntry)
            found = k.Process32FirstW(snapshot, ctypes.byref(entry))
            while found:
                table[entry.th32ProcessID] = (entry.th32ParentProcessID, entry.szExeFile)
                found = k.Process32NextW(snapshot, ctypes.byref(entry))
            return table
        finally:
            k.CloseHandle(snapshot)

    def command_line(self, pid):
        """The process's command line, or None if it cannot be read."""
        from ctypes import wintypes

        k = self.kernel32
        handle = k.OpenProcess(self.PROCESS_QUERY_LIMITED_INFORMATION, False, pid)
        if not handle:
            return None
        try:
            size = wintypes.ULONG(0)
            self.ntdll.NtQueryInformationProcess(
                handle, self.PROCESS_COMMAND_LINE_INFORMATION, None, 0, ctypes.byref(size)
            )
            if size.value < ctypes.sizeof(self.UnicodeString):
                return None
            buffer = ctypes.create_string_buffer(size.value)
            status = self.ntdll.NtQueryInformationProcess(
                handle, self.PROCESS_COMMAND_LINE_INFORMATION, buffer, size, ctypes.byref(size)
            )
            if status != 0:
                return None
            text = self.UnicodeString.from_buffer(buffer)
            if not text.Buffer:
                return ""
            return ctypes.wstring_at(text.Buffer, text.Length // 2)
        finally:
            k.CloseHandle(handle)

    def write_to_console_of(self, pid, sequence):
        from ctypes import wintypes

        k = self.kernel32
        k.FreeConsole()
        if not k.AttachConsole(pid):
            raise ReportError(f"AttachConsole({pid}) failed ({ctypes.get_last_error()})")
        handle = k.CreateFileW(
            "CONOUT$", self.GENERIC_READ_WRITE, self.FILE_SHARE_READ_WRITE, None,
            self.OPEN_EXISTING, 0, None,
        )
        if self._invalid(handle):
            raise ReportError(f"CreateFileW(CONOUT$) failed ({ctypes.get_last_error()})")
        try:
            units = len(sequence.encode("utf-16-le")) // 2
            written = wintypes.DWORD(0)
            if not k.WriteConsoleW(handle, sequence, units, ctypes.byref(written), None):
                raise ReportError(f"WriteConsoleW failed ({ctypes.get_last_error()})")
            if written.value != units:
                raise ReportError(f"WriteConsoleW wrote {written.value} of {units} characters")
        finally:
            k.CloseHandle(handle)


def report(body):
    api = WinApi()
    claude = find_claude_ancestor(os.getpid(), api.processes(), api.command_line)
    if claude is None:
        raise ReportError("no Claude Code ancestor process (claude.exe or node.exe running @anthropic-ai/claude-code)")
    api.write_to_console_of(claude, f"\x1b]7501;{body}\x1b\\")
    log(f"reported {body} to pid {claude}")


def read_stdin():
    return sys.stdin.buffer.read().decode("utf-8", "replace")


def main():
    if os.name != "nt" or "ZELLIJ" not in os.environ:
        return
    if len(sys.argv) < 2:
        log("no command given")
        return
    command = sys.argv[1]
    if command not in STATES and command not in ("notify", "session-start"):
        log(f"unknown command {command!r}")
        return
    body = osc_body(command, read_stdin)
    if body is not None:
        report(body)


def run():
    try:
        main()
    except ReportError as error:
        log(f"failed: {error}")
    except Exception as error:
        log(f"failed: {type(error).__name__}: {error}")
    except BaseException as error:
        # While attached to Claude Code's console, a Ctrl+C typed there
        # interrupts this script too.
        log(f"stopped: {type(error).__name__}")


def entry_point():
    """Run the hook and exit 0 whatever happens, without a traceback.

    os._exit ends the process even when a second interrupt arrives while
    the first is being logged, and leaves nothing for interpreter shutdown
    to report.
    """
    try:
        run()
    finally:
        os._exit(0)


if __name__ == "__main__":
    entry_point()
