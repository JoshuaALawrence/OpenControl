"""Opens a test page in its own Edge window, asking for no focus."""
import base64
import ctypes
import json
import os
import shutil
import socket
import struct
import subprocess
import tempfile
import time
from ctypes import wintypes
from pathlib import Path

import mcp_client
from isolated import require_isolation

FIXTURES = Path(__file__).resolve().parent / "fixtures"

TITLE = "OC Fixture Page"


class QuietEdge:
    """Edge starts without a window; its debugging port then opens one in the background."""

    def __init__(self, page: str = "page.html"):
        if not mcp_client.on_my_desktop:
            require_isolation()
        exe = next(p for v in ("ProgramFiles(x86)", "ProgramFiles")
                   if (p := Path(os.environ.get(v, "")) / "Microsoft/Edge/Application/msedge.exe").exists())
        self.profile = Path(tempfile.mkdtemp(prefix="oc-edge-"))
        self.p = subprocess.Popen(
            [str(exe), f"--user-data-dir={self.profile}", "--no-startup-window", "--no-first-run",
             "--remote-debugging-port=0", "--disable-sync", "--disable-extensions",
             "--no-default-browser-check",
             # Edge stops drawing a page that other windows cover.
             "--disable-features=CalculateNativeWinOcclusion"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        end = time.monotonic() + 20
        port = self.profile / "DevToolsActivePort"
        while not (port.exists() and port.read_text().count("\n")):
            if time.monotonic() > end:
                raise TimeoutError("Edge did not open its debugging port")
            time.sleep(0.05)
        number, path = port.read_text().split("\n")[:2]
        self.s = socket.create_connection(("127.0.0.1", int(number)), 10)
        key = base64.b64encode(os.urandom(16)).decode()
        self.s.sendall((f"GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
                        f"Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n").encode())
        head = b""
        while not head.endswith(b"\r\n\r\n"):
            head += self.s.recv(1)
        self.n = 0
        self.target = self.call("Target.createTarget", url=(FIXTURES / page).as_uri(), newWindow=True,
                                background=True, left=30, top=30, width=1100, height=800)["targetId"]
        u = ctypes.windll.user32
        hwnd = None
        while hwnd is None and time.monotonic() < end:
            hwnd = self._window(u)
        if hwnd is None:
            self.close()
            raise TimeoutError("the test page did not appear")
        # HWND_BOTTOM without moving, sizing or activating.
        u.SetWindowPos(wintypes.HWND(hwnd), wintypes.HWND(1), 0, 0, 0, 0, 0x13)
        self.handle = hwnd
        self.session = self.call("Target.attachToTarget", targetId=self.target, flatten=True)["sessionId"]

    def _window(self, u):
        found = []

        def visit(h, _):
            title = ctypes.create_unicode_buffer(200)
            u.GetWindowTextW(wintypes.HWND(h), title, 200)
            if title.value.startswith(TITLE) and u.IsWindowVisible(wintypes.HWND(h)):
                found.append(h)
            return True

        u.EnumWindows(ctypes.WINFUNCTYPE(ctypes.c_bool, ctypes.c_void_p, ctypes.c_void_p)(visit), None)
        return found[0] if found else None

    def _recv(self, n):
        out = b""
        while len(out) < n:
            part = self.s.recv(n - len(out))
            if not part:
                raise ConnectionError("Edge closed the connection")
            out += part
        return out

    def call(self, method, session=None, **params):
        self.n += 1
        body = json.dumps({"id": self.n, "method": method, "params": params,
                           **({"sessionId": session} if session else {})}).encode()
        size = bytes([0x80 | len(body)]) if len(body) < 126 else b"\xfe" + struct.pack(">H", len(body))
        self.s.sendall(b"\x81" + size + b"\0\0\0\0" + body)
        while True:
            _, n = self._recv(2)
            if n == 126:
                n = struct.unpack(">H", self._recv(2))[0]
            elif n == 127:
                n = struct.unpack(">Q", self._recv(8))[0]
            reply = json.loads(self._recv(n))
            if reply.get("id") == self.n:
                if "error" in reply:
                    raise RuntimeError(reply["error"])
                return reply["result"]

    def run(self, script: str):
        return self.call("Runtime.evaluate", self.session, expression=script)

    def close(self):
        try:
            self.call("Browser.close")
        except (OSError, ConnectionError):
            pass
        subprocess.run(["taskkill", "/PID", str(self.p.pid), "/T", "/F"], capture_output=True)
        for _ in range(20):
            shutil.rmtree(self.profile, ignore_errors=True)
            if not self.profile.exists():
                break
            time.sleep(0.2)
