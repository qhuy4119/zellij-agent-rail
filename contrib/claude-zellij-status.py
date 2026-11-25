"""Report Claude Code's state to Zellij from Claude Code hooks (Windows).

Claude Code reports working / blocked / done to Zellij with OSC 7501 only
when the terminal answers its `OSC 7501 ; ?` probe. On Windows the answer
from Zellij does not get back through ConPTY, so Claude Code never reports
and the rail cannot list it as an agent. This script sends the same reports
from hooks instead.

Hooks run in a hidden console of their own, so the script attaches to the
console of its claude.exe ancestor before writing; output written there
reaches the Zellij pane like any other program output.

Usage in ~/.claude/settings.json: run `python -I <this file> <state>` from
the hooks listed in the README. It does nothing outside Zellij or off
Windows, never prints to stdout (UserPromptSubmit output would become
prompt context), and always exits 0 so it can never block Claude Code.
"""

import ctypes
import json
import os
import sys

STATES = {"working", "blocked", "done", "error", "idle", "clear"}

# Notification types that mean Claude Code is waiting for the user.
BLOCKING_NOTIFICATIONS = {
    "permission_prompt": "permission",
    "elicitation_dialog": "question",
}


def claude_ancestor_pid():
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

    kernel32 = ctypes.windll.kernel32
    snapshot = kernel32.CreateToolhelp32Snapshot(0x2, 0)  # TH32CS_SNAPPROCESS
    parents = {}
    entry = ProcessEntry()
    entry.dwSize = ctypes.sizeof(ProcessEntry)
    found = kernel32.Process32FirstW(snapshot, ctypes.byref(entry))
    while found:
        parents[entry.th32ProcessID] = (entry.th32ParentProcessID, entry.szExeFile)
        found = kernel32.Process32NextW(snapshot, ctypes.byref(entry))
    kernel32.CloseHandle(snapshot)

    pid = os.getpid()
    for _ in range(16):
        if pid not in parents:
            return None
        parent, exe = parents[pid]
        if exe.lower() == "claude.exe":
            return pid
        pid = parent
    return None


def report(body):
    kernel32 = ctypes.windll.kernel32
    claude = claude_ancestor_pid()
    if claude is None:
        return
    kernel32.FreeConsole()
    if not kernel32.AttachConsole(claude):
        return
    handle = kernel32.CreateFileW("CONOUT$", 0xC0000000, 0x3, None, 3, 0, None)
    if handle in (0, -1, ctypes.c_void_p(-1).value):
        return
    sequence = f"\x1b]7501;{body}\x1b\\"
    written = ctypes.c_ulong()
    kernel32.WriteConsoleW(handle, sequence, len(sequence), ctypes.byref(written), None)
    kernel32.CloseHandle(handle)


def main():
    if os.name != "nt" or "ZELLIJ" not in os.environ or len(sys.argv) < 2:
        return
    state = sys.argv[1]
    if state not in STATES and state != "notify":
        return

    if state == "notify":
        try:
            event = json.load(sys.stdin)
        except ValueError:
            return
        kind = BLOCKING_NOTIFICATIONS.get(event.get("notification_type", ""))
        if kind is None:
            return
        report(f"state=blocked:app=claude:kind={kind}")
    elif state == "blocked":
        report("state=blocked:app=claude:kind=permission")
    elif state == "clear":
        report("state=clear")
    else:
        report(f"state={state}:app=claude")


if __name__ == "__main__":
    try:
        main()
    except Exception:
        pass
    sys.exit(0)
