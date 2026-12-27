"""Checks that fast repeated reads never return an outdated window.

    python tests/live_window_test.py --use-my-desktop [--exe target/release/OpenControl.exe]

The copies behind those reads need real window capture, which the hidden test desktop does
not have. This test therefore opens windows on your desktop, and they CAN TAKE THE FOCUS.
Run it only while nobody is working there. It uses no mouse, keyboard or clipboard.
"""
import argparse
import ctypes
import difflib
import re
import sys
import time

from mcp_client import Client, ToolError, allow_my_desktop, find_window, start_fixture, stop_fixture, text
from quiet_edge import QuietEdge

FORMS, WPF = "OC Live Forms", "OC Live WPF"
results = []
lags = []


def check(name, ok, detail=""):
    print(f"[{'PASS' if ok else 'FAIL'}] {name}{'' if ok else ': ' + str(detail)[:600]}", flush=True)
    results.append(ok)


def sees(name, test):
    """After a change by another program, when did the last outdated answer begin? A copy
    may lag by the few screen refreshes the window takes to redraw, never more."""
    changed = time.perf_counter()
    lag = 0.0
    while True:
        began = time.perf_counter()
        if ok := test():
            break
        lag = began - changed
        if lag > 2:
            break
    lags.append(lag)
    check(f"{name} is seen in time ({lag * 1000:.0f} ms late)", ok and lag < 0.1)
    return ok


def state(client, h, name):
    body = tree(client, h)
    if ctypes.windll.user32.IsIconic(ctypes.c_void_p(h)):
        sys.exit("a test window was minimized during the test: run it again")
    line = next(x for x in body.splitlines() if f'"{name}"' in x and "focused:" not in x)
    return "checked" if " checked" in line else "unchecked"


def tree(client, h):
    return text(client.call("get_ui_tree", window_handle=h))


def invoke(client, h, name):
    client.call("act", window_handle=h, steps=[{"do": "invoke", "name": name}], observe="none")


def toggle(client, h, name):
    client.call("act", window_handle=h, steps=[{"do": "toggle", "name": name}], observe="none")


def full_read(exe, h):
    c = Client(exe)
    try:
        return tree(c, h)
    finally:
        c.close()


def plain(body):
    """Without indexes, which differ between servers."""
    return [re.sub(r"^(focused: |\s*)\[\d+\]", r"\1", line) for line in body.splitlines()]


def same(name, copy, full):
    lines = difflib.unified_diff(plain(full), plain(copy), "full read", "copy", n=0, lineterm="")
    check(name, plain(copy) == plain(full), "\n".join(lines))


def quickest(client, h):
    took = []
    for _ in range(8):
        started = time.perf_counter()
        tree(client, h)
        took.append((time.perf_counter() - started) * 1000)
    return min(took)


def warm(client, h):
    for _ in range(3):
        tree(client, h)
        time.sleep(0.4)


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--exe", default="target/release/OpenControl.exe")
    p.add_argument("--use-my-desktop", action="store_true", help="confirm that nobody is working on it")
    opts = p.parse_args()
    if not opts.use_my_desktop:
        p.error("this opens windows on your desktop and can take the focus; add --use-my-desktop")
    allow_my_desktop()
    exe = opts.exe
    windows = [start_fixture("forms", "-Behind", "-Title", FORMS),
               start_fixture("wpf", "-Behind", "-Title", WPF)]
    reader, other, page = Client(exe), Client(exe), None
    try:
        h, w = find_window(other, FORMS), find_window(other, WPF)
        time.sleep(1)
        for handle, title in ((h, FORMS), (w, WPF)):
            warm(reader, handle)
            times = []
            for _ in range(10):
                s = time.perf_counter()
                tree(reader, handle)
                times.append((time.perf_counter() - s) * 1000)
            check(f"{title}: an unchanged window answers from its copy ({min(times):.1f} ms)",
                  sorted(times)[5] < 40, times)

        for n in range(1, 13):
            invoke(other, h, "Save as")
            time.sleep([0, 0.005, 0.03, 0.2][n % 4])
            if not sees(f"a changed label ({n})", lambda: f"saved {n}" in tree(reader, h)):
                break
        for wanted in ("unchecked", "checked"):
            toggle(other, h, "Option 0")
            sees(f"a box that is now {wanted}", lambda: state(reader, h, "Option 0") == wanted)
        invoke(other, h, "Rename me")
        sees("a renamed control", lambda: '"Renamed"' in (b := tree(reader, h)) and "Rename me" not in b)
        invoke(other, h, "Remove next")
        sees("a removed control", lambda: '"Victim"' not in tree(reader, h))
        invoke(other, h, "Slow load")
        started = time.time()
        while "load complete" not in tree(reader, h) and time.time() - started < 5:
            time.sleep(0.02)
        check("a change by the app itself is seen", 0.3 < time.time() - started < 1.5, time.time() - started)
        print(f"changes by another program were missed for {max(lags) * 1000:.0f} ms at most")

        warm(reader, h)
        same("a copy equals a full read", tree(reader, h), full_read(exe, h))

        for wanted in ("checked", "unchecked"):
            toggle(other, w, "Palette")
            sees(f"WPF: a box that is now {wanted}", lambda: state(reader, w, "Palette") == wanted)
            sees("WPF: its popup " + ("opening" if wanted == "checked" else "closing"),
                 lambda: ("Brush size" in tree(reader, w)) == (wanted == "checked"))
        toggle(other, w, "Palette")
        warm(reader, w)
        warm(reader, w)
        for wanted in ("checked", "unchecked"):
            took = quickest(reader, w)
            check(f"WPF: an open popup answers from its copy ({took:.1f} ms)", took < 50, took)
            toggle(other, w, "Soft edge")
            sees(f"WPF: a box in an open popup that is now {wanted}",
                 lambda: state(reader, w, "Soft edge") == wanted)
            time.sleep(2)
        toggle(other, w, "Palette")
        other.call("act", window_handle=w, steps=[{"do": "select", "name": "Other"}], observe="none")
        sees("WPF: another tab", lambda: "Second tab body" in (b := tree(reader, w)) and "Edit 1" not in b)

        # What the server does itself must be in its very next answer.
        for n in range(1, 11):
            toggle(reader, w, "Palette")
            if state(reader, w, "Palette") != ("checked" if n % 2 else "unchecked"):
                break
        check("WPF: its own action is in the next answer", n == 10, n)
        for n in range(13, 23):
            invoke(reader, h, "Save as")
            body = tree(reader, h)
            if f"saved {n}" not in body:
                break
        check("its own action is in the next answer", n == 22, body)
        page = QuietEdge()
        warm(reader, page.handle)
        for n in range(1, 9):
            page.run(f"document.getElementById('out').textContent = 'step {n}'")
            time.sleep([0, 0.02][n % 2])
            if not sees(f"browser: a changed text ({n})", lambda: f"step {n}" in tree(reader, page.handle)):
                break
        page.run("document.getElementById('go').remove()")
        sees("browser: a removed button", lambda: "Apply filter" not in tree(reader, page.handle))
        page.run("scrollTo(0, 900)")
        time.sleep(0.5)
        warm(reader, page.handle)
        same("browser: a copy equals a full read after scrolling",
             tree(reader, page.handle), full_read(exe, page.handle))

        warm(reader, w)
        same("WPF: a copy equals a full read", tree(reader, w), full_read(exe, w))

        stop_fixture(windows[1])
        end = time.time() + 10
        while ctypes.windll.user32.IsWindow(ctypes.c_void_p(w)) and time.time() < end:
            time.sleep(0.05)
        try:
            check("a closed window is refused", False, tree(reader, w))
        except ToolError as e:
            check("a closed window is refused", True, e)

        blocked = Client(exe, env={"OPENCONTROL_BLOCK_TITLE": FORMS})
        for tool in ("get_ui_tree", "observe", "find_elements"):
            for _ in range(2):
                try:
                    blocked.call(tool, window_handle=h, **({"name": "Save"} if tool == "find_elements" else {}))
                    ok, e = False, "it answered"
                except ToolError as err:
                    ok, e = "block" in str(err), err
            check(f"{tool} refuses a blocked window", ok, e)
        blocked.close()
    finally:
        reader.close()
        other.close()
        if page:
            page.close()
        for x in windows:
            stop_fixture(x)
    print(f"{sum(results)}/{len(results)} passed")
    return 0 if all(results) else 1


if __name__ == "__main__":
    sys.exit(main())
