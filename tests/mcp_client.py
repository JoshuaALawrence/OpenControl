"""Minimal MCP stdio client and fixture helpers shared by the isolated tests."""
from __future__ import annotations

import json
import os
import queue
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

from isolated import require_isolation

HERE = Path(__file__).resolve().parent
FIXTURES = HERE / "fixtures"
TITLES = {"forms": "OC Fixture Forms", "wpf": "OC Fixture WPF", "web": "OC Fixture Page"}

on_my_desktop = False


class ToolError(RuntimeError):
    pass


class Client:
    def __init__(self, exe: str | Path, env: dict | None = None, protocol: str = "2024-11-05",
                 handshake: bool = True, creationflags: int = 0):
        base = {k: v for k, v in os.environ.items() if not k.startswith("OPENCONTROL_")}
        # Never pick up the user's own blocklist file.
        base["OPENCONTROL_BLOCKLIST"] = str(HERE / "no-such-blocklist.json")
        base.update(env or {})
        self.p = subprocess.Popen([str(exe)], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                  stderr=subprocess.DEVNULL, env=base, creationflags=creationflags)
        self.q: queue.Queue = queue.Queue()
        threading.Thread(target=self._pump, daemon=True).start()
        self.n = 0
        if not handshake:
            return
        self.init = self.request("initialize", {"protocolVersion": protocol, "capabilities": {},
                                                "clientInfo": {"name": "oc-test", "version": "0"}})
        self.notify("notifications/initialized")

    def _pump(self):
        for line in self.p.stdout:
            self.q.put(line)
        self.q.put(None)

    def notify(self, method, params=None):
        self._send({"jsonrpc": "2.0", "method": method, "params": params or {}})

    def _send(self, msg):
        self.p.stdin.write(json.dumps(msg).encode() + b"\n")
        self.p.stdin.flush()

    def start(self, method, params=None) -> int:
        self.n += 1
        self._send({"jsonrpc": "2.0", "id": self.n, "method": method, "params": params or {}})
        return self.n

    def finish(self, want, timeout=60.0):
        end = time.monotonic() + timeout
        while True:
            line = self.q.get(timeout=max(0.01, end - time.monotonic()))
            if line is None:
                raise RuntimeError("server closed its output")
            msg = json.loads(line)
            if msg.get("id") == want:
                if "error" in msg:
                    raise ToolError(msg["error"]["message"])
                return msg["result"]

    def request(self, method, params=None, timeout=60.0):
        return self.finish(self.start(method, params), timeout)

    def call(self, name, /, client_timeout=60.0, **args):
        r = self.request("tools/call", {"name": name, "arguments": args}, client_timeout)
        if r.get("isError"):
            raise ToolError(text(r))
        return r

    def close(self):
        self.p.kill()
        self.p.wait()


def text(result) -> str:
    return "\n".join(c["text"] for c in result["content"] if c["type"] == "text")


def image_bytes(result) -> int:
    return sum(len(c["data"]) for c in result["content"] if c["type"] == "image")


def allow_my_desktop():
    """Only for tests that ask for it on the command line: windows there can take the focus."""
    global on_my_desktop
    on_my_desktop = True


def start_fixture(kind: str, *args: str) -> subprocess.Popen:
    if not on_my_desktop:
        require_isolation()
    if kind == "web":
        edge = next((p for p in (
            Path(os.environ.get("ProgramFiles(x86)", "")) / "Microsoft/Edge/Application/msedge.exe",
            Path(os.environ.get("ProgramFiles", "")) / "Microsoft/Edge/Application/msedge.exe",
        ) if p.exists()), None)
        if not edge:
            raise FileNotFoundError("Microsoft Edge")
        profile = Path(tempfile.gettempdir()) / f"oc-edge-{os.getpid()}"
        return subprocess.Popen([str(edge), f"--user-data-dir={profile}", "--no-first-run",
                                 "--disable-sync", "--disable-extensions", "--window-size=1100,800",
                                 "--no-default-browser-check", *args,
                                 "--app=" + (FIXTURES / "page.html").as_uri()],
                                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    script = {"forms": "winforms.ps1", "wpf": "wpf.ps1"}[kind]
    return subprocess.Popen(["powershell", "-NoProfile", "-STA", "-ExecutionPolicy", "Bypass", "-File",
                             str(FIXTURES / script), *args],
                            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def stop_fixture(p: subprocess.Popen):
    """End a fixture and what it started: `powershell` can be a launcher for another process."""
    subprocess.run(["taskkill", "/PID", str(p.pid), "/T", "/F"], capture_output=True)
    p.wait()


def clean_fixture_profile():
    shutil.rmtree(Path(tempfile.gettempdir()) / f"oc-edge-{os.getpid()}", ignore_errors=True)


def find_window(client: Client, title: str, timeout=25.0) -> int:
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        for item in json.loads(text(client.call("list_windows")))["windows"]:
            if title in (item.get("title") or ""):
                return item["id"]
        time.sleep(0.2)
    raise TimeoutError(f"window '{title}' did not appear")


if hasattr(sys.stdout, "reconfigure"):
    sys.stdout.reconfigure(encoding="utf-8", errors="replace")
