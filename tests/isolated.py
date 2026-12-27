"""Run a command on a private, invisible Windows desktop.

    python tests/isolated.py python tests/bench_isolated.py --exe path/to/OpenControl.exe

The command and everything it starts live on their own desktop object, so windows never
appear on the user's screen, never take focus, and synthetic mouse or keyboard input
cannot reach the user's session. UI Automation and PrintWindow work there. The clipboard
is shared by the whole session, so tests that run here must not touch it.
"""
from __future__ import annotations

import ctypes
import os
import shutil
import subprocess
import sys
from ctypes import wintypes as w

k32 = ctypes.WinDLL("kernel32", use_last_error=True)
u32 = ctypes.WinDLL("user32", use_last_error=True)


class STARTUPINFO(ctypes.Structure):
    _fields_ = [
        ("cb", w.DWORD), ("lpReserved", w.LPWSTR), ("lpDesktop", w.LPWSTR), ("lpTitle", w.LPWSTR),
        ("dwX", w.DWORD), ("dwY", w.DWORD), ("dwXSize", w.DWORD), ("dwYSize", w.DWORD),
        ("dwXCountChars", w.DWORD), ("dwYCountChars", w.DWORD), ("dwFillAttribute", w.DWORD),
        ("dwFlags", w.DWORD), ("wShowWindow", w.WORD), ("cbReserved2", w.WORD),
        ("lpReserved2", ctypes.c_void_p), ("hStdInput", w.HANDLE), ("hStdOutput", w.HANDLE),
        ("hStdError", w.HANDLE),
    ]


class PROCESS_INFORMATION(ctypes.Structure):
    _fields_ = [("hProcess", w.HANDLE), ("hThread", w.HANDLE), ("pid", w.DWORD), ("tid", w.DWORD)]


class JOB_BASIC(ctypes.Structure):
    _fields_ = [
        ("PerProcessUserTimeLimit", ctypes.c_int64), ("PerJobUserTimeLimit", ctypes.c_int64),
        ("LimitFlags", w.DWORD), ("MinimumWorkingSetSize", ctypes.c_size_t),
        ("MaximumWorkingSetSize", ctypes.c_size_t), ("ActiveProcessLimit", w.DWORD),
        ("Affinity", ctypes.c_size_t), ("PriorityClass", w.DWORD), ("SchedulingClass", w.DWORD),
    ]


class JOB_EXT(ctypes.Structure):
    _fields_ = [("Basic", JOB_BASIC), ("Io", ctypes.c_uint64 * 6), ("Mem", ctypes.c_size_t * 4)]


def current_desktop_name() -> str:
    u32.GetThreadDesktop.restype = w.HANDLE
    handle = u32.GetThreadDesktop(k32.GetCurrentThreadId())
    buf = ctypes.create_unicode_buffer(256)
    u32.GetUserObjectInformationW(w.HANDLE(handle), 2, buf, 512, None)
    return buf.value


def require_isolation() -> None:
    """Refuse to continue on the user's own desktop."""
    name = current_desktop_name()
    if not name.startswith("oc-test"):
        sys.exit(f"refusing to run on desktop '{name}'; start this through tests/isolated.py")


def end_leftovers(desktop) -> None:
    """Store apps such as Notepad run outside the job, so end what still has a window here."""
    pids = set()

    @ctypes.WINFUNCTYPE(ctypes.c_bool, w.HWND, w.LPARAM)
    def visit(hwnd, _):
        pid = w.DWORD()
        u32.GetWindowThreadProcessId(hwnd, ctypes.byref(pid))
        pids.add(pid.value)
        return True

    u32.EnumDesktopWindows(w.HANDLE(desktop), visit, 0)
    for pid in pids - {0, os.getpid()}:
        subprocess.run(["taskkill", "/PID", str(pid), "/F"], capture_output=True)


def run(argv: list[str]) -> int:
    name = f"oc-test-{os.getpid()}"
    u32.CreateDesktopW.restype = w.HANDLE
    u32.CreateDesktopW.argtypes = [w.LPCWSTR, w.LPCWSTR, w.LPVOID, w.DWORD, w.DWORD, w.LPVOID]
    desktop = u32.CreateDesktopW(name, None, None, 0, 0x10000000, None)  # GENERIC_ALL
    if not desktop:
        raise ctypes.WinError(ctypes.get_last_error())

    # A kill-on-close job makes sure no fixture outlives the run.
    k32.CreateJobObjectW.restype = w.HANDLE
    job = k32.CreateJobObjectW(None, None)
    limits = JOB_EXT()
    limits.Basic.LimitFlags = 0x2000
    k32.SetInformationJobObject(w.HANDLE(job), 9, ctypes.byref(limits), ctypes.sizeof(limits))

    k32.GetStdHandle.restype = w.HANDLE
    si = STARTUPINFO()
    si.cb = ctypes.sizeof(si)
    si.lpDesktop = f"WinSta0\\{name}"
    si.dwFlags = 0x100  # STARTF_USESTDHANDLES
    handles = [k32.GetStdHandle(w.DWORD(n & 0xFFFFFFFF)) for n in (-10, -11, -12)]
    for h in handles:
        k32.SetHandleInformation(w.HANDLE(h), 1, 1)
    si.hStdInput, si.hStdOutput, si.hStdError = handles
    pi = PROCESS_INFORMATION()
    argv = [shutil.which(argv[0]) or argv[0], *argv[1:]]
    cmd = ctypes.create_unicode_buffer(subprocess.list2cmdline(argv))
    # CREATE_NO_WINDOW | CREATE_SUSPENDED | BELOW_NORMAL_PRIORITY_CLASS
    flags = 0x08000000 | 0x4 | 0x4000
    if not k32.CreateProcessW(None, cmd, None, None, True, flags, None, None,
                              ctypes.byref(si), ctypes.byref(pi)):
        raise ctypes.WinError(ctypes.get_last_error())
    k32.AssignProcessToJobObject(w.HANDLE(job), w.HANDLE(pi.hProcess))
    k32.ResumeThread(w.HANDLE(pi.hThread))
    k32.WaitForSingleObject(w.HANDLE(pi.hProcess), 0xFFFFFFFF)
    code = w.DWORD()
    k32.GetExitCodeProcess(w.HANDLE(pi.hProcess), ctypes.byref(code))
    k32.CloseHandle(w.HANDLE(job))
    end_leftovers(desktop)
    u32.CloseDesktop(w.HANDLE(desktop))
    return code.value


if __name__ == "__main__":
    if len(sys.argv) < 2:
        sys.exit(__doc__)
    sys.exit(run(sys.argv[1:]))
