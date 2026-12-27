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
            try:
                ms, r = timed(lambda: c.call("observe", window_handle=h), max(3, a.n // 3))
                record(f"{kind}.observe", ms, r)
            except ToolError as e:
                print(f"{kind}.observe unavailable: {e}")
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
