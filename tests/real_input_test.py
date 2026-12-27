"""Real mouse and keyboard test. It MOVES THE MOUSE, TYPES and takes the focus.

Run it only on a desktop nobody is using, after `cargo build --release`:

    python tests/real_input_test.py --use-my-desktop [--exe target/release/OpenControl.exe]

It opens its own test windows and only clicks and types in those. It never touches the
clipboard. The last step asks you to press the physical Escape key; skip it with --no-escape.
"""
import argparse
import json
import re
import subprocess
import sys
import time

from mcp_client import Client, ToolError, allow_my_desktop, find_window, start_fixture, stop_fixture, text

TITLE = "OC Real Input"
PRIVATE = "OC Private Window"
SECOND = "OC Second Window"


def check(name, ok, detail=""):
    print(f"[{'PASS' if ok else 'FAIL'}] {name}{'' if ok else ': ' + str(detail)[:400]}", flush=True)
    results.append(bool(ok))


def refused(client, word, name, **args):
    try:
        client.call(name, **args)
    except ToolError as e:
        return word in str(e), e
    return False, "the call was accepted"


def point(body, needle):
    m = re.search(re.escape(needle) + r".*@(-?\d+),(-?\d+)", body)
    return {"x": int(m[1]), "y": int(m[2])}


def index(body, needle):
    return int(re.search(r"\[(\d+)\] \w+ " + re.escape(needle), body)[1])


def switches(c, h):
    """Windows refuses a foreground change from a process that did not send the last input."""
    second = start_fixture("forms", "-Interactive", "-X", "90", "-Y", "90", "-Title", SECOND, "-Items", "5")
    try:
        other = find_window(c, SECOND)
        time.sleep(0.5)
        for n in range(1, 5):
            # An empty mouse event from another process, as if the user had just used the PC.
            subprocess.run([sys.executable, "-c", "import ctypes; ctypes.windll.user32.mouse_event(1, 0, 0, 0, 0)"],
                           check=True)
            target = (h, other)[n % 2]
            said = text(c.call("focus_window", window_handle=target))
            active = json.loads(text(c.call("get_active_window")))
            check(f"focus_window after input elsewhere ({n})", "ok=true" in said and active["id"] == target,
                  f"{said}, active: {active}")
    finally:
        stop_fixture(second)


def run(c, h, opts):
    def tree():
        return text(c.call("get_ui_tree", window_handle=h))

    look = text(c.call("observe", window_handle=h))
    active = json.loads(text(c.call("get_active_window")))
    check("observe brings the window forward", TITLE in json.dumps(active), active)

    c.call("click", **point(look, '"Save as"'))
    time.sleep(0.3)
    check("click with the tree's coordinates", "Status: saved 1" in tree(), tree()[:300])
    small = text(c.call("observe", window_handle=h, max_dimension=500))
    c.call("click", **point(small, '"Save as"'))
    time.sleep(0.3)
    check("click after a shrunken screenshot", "Status: saved 2" in tree(), tree()[:300])

    c.call("click_element", element_index=index(look, '"User name"'))
    typed = "Grüße 你好 😀 " + "abcdefghij" * 30
    c.call("type_text", text=typed)
    time.sleep(0.5)
    box = json.loads(text(c.call("get_focused_element")))
    check("typed text arrives complete", typed in json.dumps(box, ensure_ascii=False), box)
    c.call("press_key", keys="ctrl+a")
    c.call("type_text", text="x")
    time.sleep(0.3)
    check("ctrl+a then typing replaces the text", 'Edit "User name"="x"' in tree(), tree()[:900])

    r = text(c.call("act", window_handle=h, steps=[
        {"do": "click", "name": "Option 1", "control_type": "CheckBox"},
        {"do": "type", "name": "User name", "text": "yz"},
        {"do": "click", "name": "Slow load"},
        {"do": "wait_for", "text": "load complete"}]))
    check("act clicks, types and waits", "FAILED" not in r and "load complete" in r, r)

    records = point(tree(), 'List "Records"')
    c.call("scroll", **records, scroll_y=5)
    time.sleep(0.5)
    down = re.findall(r'"Record number (\d+)"', tree())
    check("positive scroll_y goes down", down and int(down[0]) > 1, down[:3])
    c.call("scroll", **records, scroll_y=-10)
    time.sleep(0.5)
    up = re.findall(r'"Record number (\d+)"', tree())
    check("negative scroll_y goes up", up and int(up[0]) == 1, up[:3])

    private = start_fixture("forms", "-Interactive", "-X", "60", "-Y", "60", "-Title", PRIVATE, "-Items", "5")
    b = Client(opts.exe, env={"OPENCONTROL_BLOCK_TITLE": PRIVATE})
    try:
        ph = find_window(c, PRIVATE)
        c.call("observe", window_handle=ph)
        save = json.loads(text(c.call("find_elements", window_handle=ph, name="Save as")))["elements"][0]
        spot = save["center"]
        origin = json.loads(text(b.call("take_screenshot", max_dimension=0)).split("\n", 1)[1])
        spot = {"x": spot["x"] - origin["origin_x"], "y": spot["y"] - origin["origin_y"]}
        for name, args in (("click", spot), ("right_click", spot), ("scroll", {**spot, "scroll_y": 1}),
                           ("type_text", {"text": "secret"}), ("press_key", {"keys": "Tab"})):
            ok, why = refused(b, "blocklist", name, **args)
            check(f"{name} into a blocked window is refused", ok, why)
        c.call("get_ui_tree", window_handle=ph)
        check("the blocked window did not change",
              "Status: ready" in text(c.call("get_ui_tree", window_handle=ph)))
    finally:
        b.close()
        private.kill()

    if opts.no_escape:
        print("[SKIP] physical Escape")
        return
    print("\n>>> Press the physical ESCAPE key within 20 seconds <<<", flush=True)
    ok, why = refused(c, "Escape", "wait_for", window_handle=h, text="never there", timeout=20)
    check("physical Escape stops a running call", ok, why)


if __name__ == "__main__":
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--use-my-desktop", action="store_true", help="confirm that mouse and keyboard are free")
    ap.add_argument("--no-escape", action="store_true")
    ap.add_argument("--exe", default="target/release/OpenControl.exe")
    opts = ap.parse_args()
    if not opts.use_my_desktop:
        ap.error("this test takes over mouse and keyboard; add --use-my-desktop to confirm")
    allow_my_desktop()
    results = []
    form = start_fixture("forms", "-Interactive", "-Title", TITLE)
    client = Client(opts.exe)
    try:
        handle = find_window(client, TITLE)
        switches(client, handle)
        run(client, handle, opts)
    finally:
        client.close()
        form.kill()
    print(f"\n{sum(results)}/{len(results)} passed")
    sys.exit(0 if all(results) else 1)
