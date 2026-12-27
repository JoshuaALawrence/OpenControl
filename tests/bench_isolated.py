"""Repeatable benchmark on private fixture windows.

    python tests/isolated.py python tests/bench_isolated.py --exe target/release/OpenControl.exe --out new.json
"""
import argparse
import json
import re
import statistics
import time

from isolated import require_isolation
from mcp_client import (Client, TITLES, ToolError, clean_fixture_profile, find_window, image_bytes,
                        start_fixture, text)


def timed(fn, n):
    ms, last = [], None
    for _ in range(n):
        t = time.perf_counter()
        last = fn()
        ms.append((time.perf_counter() - t) * 1000)
    return ms, last


def index_of(body, label):
    return int(re.search(rf"\[(\d+)\] {label}", body).group(1))


class Tally:
    """Counts what a task costs the client: calls, bytes sent back and time."""

    def __init__(self, client):
        self.client, self.calls, self.bytes, self.start = client, 0, 0, time.perf_counter()

    def __call__(self, name, **args):
        body = text(self.client.call(name, **args))
        self.calls += 1
        self.bytes += len(body.encode())
        return body

    def report(self):
        return {"calls": self.calls, "text_bytes": self.bytes,
                "ms": round((time.perf_counter() - self.start) * 1000, 1)}


def form_task(client, h, batched):
    """Look, fill a field, tick a box, press a button, see that it worked."""
    t = Tally(client)
    tree = t("get_ui_tree", window_handle=h)
    if batched:
        done = t("act", window_handle=h, steps=[
            {"do": "set_value", "index": index_of(tree, 'Edit "User name'), "text": "ann"},
            {"do": "toggle", "index": index_of(tree, 'CheckBox "Option 1"')},
            {"do": "invoke", "index": index_of(tree, 'Button "Save as"')}])
    else:
        t("set_element_value", element_index=index_of(tree, 'Edit "User name'), value="ann")
        t("invoke_element", element_index=index_of(tree, 'CheckBox "Option 1"'), action="toggle")
        t("invoke_element", element_index=index_of(tree, 'Button "Save as"'))
        done = t("get_ui_tree", window_handle=h)
    assert "Status: saved" in done, done
    return t.report()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--exe", required=True)
    ap.add_argument("--out")
    ap.add_argument("-n", type=int, default=15)
    ap.add_argument("--fixtures", default="forms,wpf,web")
    a = ap.parse_args()
    require_isolation()
    kinds = a.fixtures.split(",")
    procs = [start_fixture(k) for k in kinds]
    out = {}

    def record(name, ms, result):
        body = text(result)
        out[name] = {"median_ms": round(statistics.median(ms), 1), "min_ms": round(min(ms), 1),
                     "max_ms": round(max(ms), 1), "text_bytes": len(body.encode()),
                     "image_b64": image_bytes(result),
                     "elements": len(re.findall(r"^\s*\[\d+\]", body, re.M))}
        print(name, json.dumps(out[name]), flush=True)

    c = Client(a.exe)
    try:
        ms, tools = timed(lambda: c.request("tools/list"), 5)
        schemas = {t["name"]: t["inputSchema"].get("properties", {}) for t in tools["tools"]}
        blob = json.dumps(tools["tools"], separators=(",", ":"))
        out["tools_list"] = {"median_ms": round(statistics.median(ms), 1), "tools": len(tools["tools"]),
                             "bytes": len(blob), "instructions_bytes": len(c.init.get("instructions", ""))}
        print("tools_list", out["tools_list"], flush=True)
        ms, r = timed(lambda: c.call("list_windows"), a.n)
        record("list_windows", ms, r)
        for kind in kinds:
            h = find_window(c, TITLES[kind])
            time.sleep(2.0)
            t = time.perf_counter()
            first = c.call("get_ui_tree", window_handle=h)
            record(f"{kind}.first_tree", [(time.perf_counter() - t) * 1000], first)
            time.sleep(1.0)
            ms, r = timed(lambda: c.call("get_ui_tree", window_handle=h), a.n)
            record(f"{kind}.tree", ms, r)
            ms, r = timed(lambda: c.call("find_elements", window_handle=h, name="7"), a.n)
            record(f"{kind}.find_name", ms, r)
            ms, r = timed(lambda: c.call("find_elements", window_handle=h, control_type="Button"), a.n)
            record(f"{kind}.find_buttons", ms, r)
            if "changes_only" in schemas["get_ui_tree"]:
                ms, r = timed(lambda: c.call("get_ui_tree", window_handle=h, changes_only=True), a.n)
                record(f"{kind}.tree_unchanged", ms, r)
            try:
                ms, r = timed(lambda: c.call("observe", window_handle=h), max(3, a.n // 3))
                record(f"{kind}.observe", ms, r)
            except ToolError as e:
                print(f"{kind}.observe unavailable: {e}")
            if kind == "forms":
                for how in ["separate", "act"][:1 + ("act" in schemas)]:
                    runs = [form_task(c, h, how == "act") for _ in range(3)]
                    out[f"task.{how}"] = min(runs, key=lambda r: r["ms"])
                    print(f"task.{how}", json.dumps(out[f"task.{how}"]), flush=True)
    finally:
        c.close()
        for p in procs:
            p.kill()
        time.sleep(0.5)
        clean_fixture_profile()
    if a.out:
        with open(a.out, "w") as f:
            json.dump(out, f, indent=1)


if __name__ == "__main__":
    main()
