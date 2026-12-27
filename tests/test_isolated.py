"""Behaviour tests against private fixture windows on a hidden desktop.

    python tests/isolated.py python tests/test_isolated.py [--exe target/release/OpenControl.exe] [test names]

Real mouse and keyboard input has no effect there, so clicking and typing are covered by
tests/real_input_test.py, which needs a free desktop.
"""
import argparse
import json
import re
import subprocess
import sys
import time
import unittest
from pathlib import Path

from isolated import require_isolation
from mcp_client import (FIXTURES, TITLES, Client, ToolError, clean_fixture_profile, find_window,
                        image_bytes, start_fixture, text)

EXE = "target/release/OpenControl.exe"
SECRET = "hunter2secret"


def lines(body):
    return [l for l in body.splitlines() if re.match(r"\s*\[\d+\]", l)]


def index_of(body, needle):
    hits = [l for l in lines(body) if needle in l]
    assert hits, f"{needle!r} not in:\n{body}"
    return int(re.search(r"\[(\d+)\]", hits[0]).group(1))


class Base(unittest.TestCase):
    kind = "forms"

    def setUp(self):
        self.procs = [start_fixture(self.kind)]
        self.clients = []
        self.c = self.client()
        self.h = find_window(self.c, TITLES[self.kind])

    def client(self, **kw):
        c = Client(EXE, **kw)
        self.clients.append(c)
        return c

    def tearDown(self):
        for c in self.clients:
            c.close()
        for p in self.procs:
            p.kill()
            p.wait()
        if self.kind == "web":
            time.sleep(0.5)
            clean_fixture_profile()

    def tree(self, **kw):
        return text(self.c.call("get_ui_tree", window_handle=self.h, **kw))

    def act(self, *steps, **kw):
        return text(self.c.call("act", window_handle=self.h, steps=list(steps), **kw))

    def fails(self, pattern, name, **args):
        with self.assertRaisesRegex(ToolError, pattern):
            self.c.call(name, **args)


class Protocol(unittest.TestCase):
    def setUp(self):
        self.clients = []

    def tearDown(self):
        for c in self.clients:
            c.close()

    def client(self, **kw):
        self.clients.append(Client(EXE, **kw))
        return self.clients[-1]

    def test_old_and_new_clients_get_the_revision_they_ask_for(self):
        for version in ("2024-11-05", "2025-06-18", "2025-11-25"):
            self.assertEqual(self.client(protocol=version).init["protocolVersion"], version)

    def test_the_newest_revision_needs_no_handshake(self):
        c = self.client(handshake=False)
        meta = {"_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28",
                          "io.modelcontextprotocol/clientInfo": {"name": "oc-test", "version": "0"},
                          "io.modelcontextprotocol/clientCapabilities": {}}}
        found = c.request("server/discover", meta)
        self.assertIn("2026-07-28", found["supportedVersions"])
        listed = c.request("tools/list", meta)
        self.assertGreater(listed["ttlMs"], 0)
        r = c.request("tools/call", {"name": "list_windows", "arguments": {}, **meta})
        self.assertIn("windows", text(r))

    def test_every_earlier_tool_and_argument_still_exists(self):
        old = json.loads((FIXTURES / "tools-0.1.json").read_text())
        now = {t["name"]: t["inputSchema"] for t in self.client().request("tools/list")["tools"]}
        for name, spec in old.items():
            self.assertIn(name, now)
            self.assertLessEqual(set(spec["properties"]), set(now[name].get("properties", {})), name)
            self.assertLessEqual(set(now[name].get("required", [])), set(spec["required"]), name)

    def test_tool_list_is_compact_and_annotated(self):
        tools = self.client().request("tools/list")["tools"]
        blob = json.dumps(tools)
        self.assertNotIn("$schema", blob)
        self.assertNotIn("$ref", blob)
        by = {t["name"]: t for t in tools}
        self.assertTrue(by["get_ui_tree"]["annotations"]["readOnlyHint"])
        self.assertNotIn("annotations", by["kill_process"])
        self.assertLess(len(self.client().init["instructions"]), 2048)

    def test_short_tool_list_hides_and_refuses_the_rest(self):
        c = self.client(env={"OPENCONTROL_TOOLS": "core"})
        names = {t["name"] for t in c.request("tools/list")["tools"]}
        self.assertIn("act", names)
        self.assertNotIn("run_powershell", names)
        with self.assertRaisesRegex(ToolError, "not found"):
            c.call("run_powershell", script="1")

    def test_commands_on_the_hidden_console_do_not_disturb_each_other(self):
        # The way desktop apps start a server: a console without a window.
        c = self.client(creationflags=subprocess.CREATE_NO_WINDOW)

        def cmd(line):
            return json.loads(text(c.call("run_command", program="cmd", args=["/c", line])))

        before = cmd("chcp")["stdout"]
        self.assertIn("1252", cmd("chcp 1252")["stdout"])
        self.assertEqual(cmd("chcp")["stdout"], before)
        # One that is still running keeps its code page when others end.
        slow = c.start("tools/call", {"name": "run_command", "arguments": {
            "program": "cmd", "args": ["/c", "chcp 1252 >nul & ping -n 3 127.0.0.1 >nul & chcp"]}})
        time.sleep(0.5)
        self.assertEqual(cmd("chcp")["stdout"], before)
        self.assertIn("1252", text(c.finish(slow)))
        # Ctrl+C sent to everything on the console ends neither the server nor the next command.
        c.call("run_powershell", script="""
            $k = Add-Type -PassThru -Name K -Namespace OC -MemberDefinition \
                '[DllImport("kernel32.dll")] public static extern bool GenerateConsoleCtrlEvent(uint e, uint g);'
            [void]$k::GenerateConsoleCtrlEvent(0, 0); Start-Sleep -Milliseconds 300""".replace("\\\n", ""))
        self.assertEqual(cmd("echo still here")["stdout"].strip(), "still here")


class Forms(Base):
    def test_indexes_stay_with_their_control(self):
        first = self.tree()
        save = index_of(first, '"Save as"')
        found = json.loads(text(self.c.call("find_elements", window_handle=self.h, name="save as")))
        self.assertEqual(found["elements"][0]["index"], save)
        self.assertEqual(index_of(self.tree(), '"Save as"'), save)

    def test_removed_and_renamed_controls_are_not_confused_with_others(self):
        t = self.tree()
        victim, remove, rename = (index_of(t, n) for n in ('"Victim"', '"Remove next"', '"Rename me"'))
        self.c.call("invoke_element", element_index=remove)
        self.fails("no longer exists", "invoke_element", element_index=victim)
        self.c.call("invoke_element", element_index=rename)
        self.fails('is now Button "Renamed"', "click_element", element_index=rename)
        self.c.call("invoke_element", element_index=rename)
        self.fails("unknown element_index", "invoke_element", element_index=999999)

    def test_disabled_controls_are_refused(self):
        t = self.tree()
        i = index_of(t, '"Disabled one"')
        self.assertIn("(disabled)", next(l for l in lines(t) if f"[{i}]" in l))
        self.fails("disabled", "invoke_element", element_index=i)
        self.fails("disabled", "click_element", element_index=i)

    def test_password_is_never_returned(self):
        seen = [self.tree(), self.tree(response_format="detailed"), self.tree(include_offscreen=True),
                text(self.c.call("find_elements", window_handle=self.h, name="Password")),
                self.act({"do": "set_value", "name": "Password", "text": SECRET + "X"}, observe="full"),
                text(self.c.call("wait_for", window_handle=self.h, text=SECRET, timeout=0.3))]
        self.assertIn("(password)", seen[0])
        self.assertIn('"met":false', seen[-1].replace(" ", ""))
        for body in seen[:-1]:
            self.assertNotIn(SECRET, body)

    def test_states_and_values_are_shown(self):
        t = self.tree()
        self.assertRegex(t, r'CheckBox "Option 0" checked')
        self.assertRegex(t, r'CheckBox "Option 1" unchecked')
        self.assertRegex(t, r'TreeItem "Folder 1" expanded')
        self.assertRegex(t, r'TreeItem "Folder 2" collapsed')
        i = index_of(t, '"Option 1"')
        self.assertIn("now on", text(self.c.call("invoke_element", element_index=i)))

    def test_set_value_reports_what_the_control_holds(self):
        t = self.tree()
        user, limited = index_of(t, '"User name"'), index_of(t, '"Limited"')
        self.assertIn("exactly", text(self.c.call("set_element_value", element_index=user, value="ann")))
        self.assertIn('"ABC"', text(self.c.call("set_element_value", element_index=limited, value="abc")))

    def test_visible_list_is_complete_and_the_rest_can_be_found(self):
        shown = set(re.findall(r"Record number \d+", self.tree()))
        rows = json.loads(text(self.c.call("find_elements", window_handle=self.h, name="Record number",
                                           include_offscreen=True, max_results=700)))["elements"]
        self.assertEqual(len(rows), 600)
        visible = {r["name"] for r in rows if not r.get("offscreen")}
        self.assertGreater(len(visible), 10)
        self.assertLessEqual(visible, shown)
        far = json.loads(text(self.c.call("find_elements", window_handle=self.h, name="Record number 599")))
        self.assertEqual(far["elements"][0]["name"], "Record number 599")

    def test_changes_only_returns_the_difference(self):
        full = self.tree()
        self.assertIn("no control changed", self.tree(changes_only=True))
        self.c.call("invoke_element", element_index=index_of(full, '"Save as"'))
        diff = self.tree(changes_only=True)
        self.assertRegex(diff, r"~ \[\d+\] Text \"Status: saved 1\"")
        self.assertLess(len(diff), len(full) / 5)

    def test_act_runs_a_whole_task_in_one_call(self):
        self.tree()
        r = self.act({"do": "set_value", "name": "User name", "text": "ann"},
                     {"do": "toggle", "name": "Option 1", "control_type": "CheckBox"},
                     {"do": "invoke", "name": "Slow load"},
                     {"do": "wait_for", "text": "load complete"})
        self.assertNotIn("FAILED", r)
        self.assertRegex(r, r"4\. Found after")
        self.assertRegex(r, r'~ \[\d+\] Edit "User name"="ann"')
        self.assertRegex(r, r'~ \[\d+\] CheckBox "Option 1" checked')

    def test_act_accepts_steps_as_a_json_string(self):
        r = text(self.c.call("act", window_handle=str(self.h),
                             steps='{"action":"invoke","name":"Save as"}'))
        self.assertIn("Status: saved 1", r)

    def test_act_stops_at_the_first_failure(self):
        r = self.act({"do": "invoke", "name": "Save as"},
                     {"do": "invoke", "name": "No such button", "seconds": 0.3},
                     {"do": "set_value", "name": "User name", "text": "never"}, observe="full")
        self.assertIn("2. FAILED: no such control", r)
        self.assertIn("Steps 3-3 were not run", r)
        self.assertNotIn("never", r)
        self.assertIn("Status: saved 1", r)

    def test_act_rejects_bad_steps_before_doing_anything(self):
        self.fails("step 2.*unknown step", "act", window_handle=self.h,
                   steps=[{"do": "invoke", "name": "Save as"}, {"do": "explode"}])
        self.assertIn("Status: ready", self.tree())

    def test_act_does_not_guess_between_equal_matches(self):
        r = self.act({"do": "toggle", "name": "Option 1", "control_type": "CheckBox"},
                     {"do": "toggle", "name": "ption 2", "control_type": "CheckBox", "seconds": 0.2})
        self.assertIn("1. ", r)
        self.assertRegex(r, r"2\. FAILED: \d+ controls match")

    def test_wait_for(self):
        def wait(**kw):
            return json.loads(text(self.c.call("wait_for", **kw)))
        slow = index_of(self.tree(), '"Slow load"')
        self.c.call("invoke_element", element_index=slow)
        r = wait(window_handle=self.h, text="Load Complete", timeout=5)
        self.assertTrue(r["met"])
        self.assertLess(r["elapsed_seconds"], 3)
        self.assertTrue(wait(window_handle=self.h, text="loading", gone=True, timeout=2)["met"])
        self.assertFalse(wait(window_handle=self.h, text="never there", timeout=0.4)["met"])
        self.assertTrue(wait(window_title="fixture forms", timeout=1)["met"])
        self.assertTrue(wait(window_handle=self.h, timeout=5)["met"])

    def test_observe_without_activation_and_repeats(self):
        a = self.c.call("observe", window_handle=self.h, activate=False)
        self.assertGreater(image_bytes(a), 1000)
        self.assertIn('Button "Save as"', text(a))
        b = self.c.call("observe", window_handle=self.h, activate=False, changes_only=True)
        self.assertEqual(image_bytes(b), 0)
        self.assertIn("identical", text(b))
        self.assertIn("no control changed", text(b))
        c = self.c.call("observe", window_handle=self.h, activate=False, image=False)
        self.assertEqual(image_bytes(c), 0)

    def test_positions_are_in_the_pixels_of_the_latest_image(self):
        def at(body):
            m = re.search(r'"Record number 1".*@(-?\d+),(-?\d+)', body)
            return int(m[1]), int(m[2])
        big = at(text(self.c.call("observe", window_handle=self.h, activate=False, max_dimension=0)))
        small = at(text(self.c.call("observe", window_handle=self.h, activate=False, max_dimension=558)))
        self.assertAlmostEqual(big[0] / 2, small[0], delta=3)
        self.assertAlmostEqual(big[1] / 2, small[1], delta=3)
        self.assertEqual(at(self.tree()), small)
        f = json.loads(text(self.c.call("find_elements", window_handle=self.h, name="Record number 1")))
        click = f["elements"][0]["click"]
        self.assertEqual((click["x"], click["y"]), small)

    def test_a_frozen_app_does_not_block_the_server(self):
        hang = index_of(self.tree(), '"Hang 20s"')
        self.procs.append(start_fixture("forms", "-X", "700", "-Title", "Second Form", "-Items", "5"))
        other = find_window(self.c, "Second Form")
        t = time.monotonic()
        self.c.call("invoke_element", element_index=hang)
        self.assertLess(time.monotonic() - t, 12)
        t = time.monotonic()
        try:
            self.c.call("get_ui_tree", window_handle=self.h)
        except ToolError as e:
            self.assertRegex(str(e), "not respond|did not answer|abandoned")
        self.assertLess(time.monotonic() - t, 12)
        t = time.monotonic()
        self.assertIn("Save as", text(self.c.call("get_ui_tree", window_handle=other)))
        self.assertLess(time.monotonic() - t, 8)

    def test_a_cancelled_wait_frees_the_server(self):
        n = self.c.start("tools/call", {"name": "wait_for", "arguments": {
            "window_handle": self.h, "text": "never there", "timeout": 60}})
        time.sleep(0.5)
        self.c.notify("notifications/cancelled", {"requestId": n, "reason": "test"})
        t = time.monotonic()
        self.assertIn("Save as", self.tree())
        self.assertLess(time.monotonic() - t, 5)

    def test_blocked_window_is_refused_by_every_path(self):
        self.procs.append(start_fixture("forms", "-X", "700", "-Title", "Private Notes", "-Items", "5"))
        private = find_window(self.c, "Private Notes")
        b = self.client(env={"OPENCONTROL_BLOCK_TITLE": "Private Notes"})
        calls = {
            "observe": {}, "get_ui_tree": {}, "find_elements": {"name": "Save"}, "focus_window": {},
            "window_state": {"state": "minimize"}, "close_window": {},
            "act": {"steps": [{"do": "invoke", "name": "Save as"}]},
            "wait_for": {"text": "Save", "timeout": 0.5}, "set_window_topmost": {"enabled": False},
            "wait_for_screen_change": {"timeout": 0.5},
        }
        for name, args in calls.items():
            with self.subTest(name), self.assertRaisesRegex(ToolError, "blocklist"):
                b.call(name, window_handle=private, **args)
        with self.assertRaisesRegex(ToolError, "blocklist"):
            b.call("wait_for", window_handle=private, text="Save", ocr=True, timeout=0.5)
        listed = text(b.call("list_windows"))
        self.assertNotIn("Private Notes", listed)
        r = json.loads(text(b.call("wait_for", window_title="Private Notes", timeout=0.5)))
        self.assertFalse(r["met"])
        # The window becomes private only after its controls were listed.
        self.assertIn("Save as", text(b.call("get_ui_tree", window_handle=self.h)))

    def test_a_window_that_becomes_blocked_loses_its_indexes(self):
        b = self.client(env={"OPENCONTROL_BLOCK_TITLE": "Now Private"})
        t = text(b.call("get_ui_tree", window_handle=self.h))
        save, user = index_of(t, '"Save as"'), index_of(t, '"User name"')
        import ctypes
        ctypes.windll.user32.SetWindowTextW(ctypes.c_void_p(self.h), "Now Private")
        for name, args in (("invoke_element", {"element_index": save}),
                           ("click_element", {"element_index": save}),
                           ("set_element_value", {"element_index": user, "value": "x"})):
            with self.subTest(name), self.assertRaisesRegex(ToolError, "blocklist"):
                b.call(name, **args)
        with self.assertRaisesRegex(ToolError, "blocklist"):
            b.call("act", steps=[{"do": "invoke", "index": save}])


class Wpf(Base):
    kind = "wpf"

    def test_visible_rows_are_complete(self):
        time.sleep(1)
        body = self.tree()
        rows = [int(n) for n in re.findall(r'"Row (\d+)', body)] or \
               [int(n) for n in re.findall(r'(?:DataItem|ListItem) "[^"]*?(\d+)', body)]
        self.assertTrue(rows, body)
        self.assertEqual(sorted(set(rows)), list(range(min(rows), max(rows) + 1)))

    def test_an_open_popup_is_part_of_the_window(self):
        body = self.tree()
        self.assertNotIn("Brush size", body)
        plain = image_bytes(self.c.call("observe", window_handle=self.h, activate=False, marks=False))
        r = self.act({"do": "toggle", "name": "Palette"}, {"do": "wait_for", "text": "Brush size"})
        self.assertIn('Button "Brush size"', r)
        shot = self.c.call("observe", window_handle=self.h, activate=False, marks=False)
        self.assertIn('Button "Brush size"', text(shot))
        self.assertNotEqual(image_bytes(shot), plain)


class Web(Base):
    kind = "web"

    def test_first_look_already_has_the_page(self):
        body = self.tree()
        self.assertIn("Apply filter", body)
        self.assertRegex(body, r'Hyperlink "Order 10\d\d"')

    def test_act_on_a_page(self):
        r = self.act({"do": "set_value", "name": "Search", "text": "red"},
                     {"do": "invoke", "name": "Apply filter"},
                     {"do": "wait_for", "text": "Filtered by"})
        self.assertIn("Filtered by red", r)

    def test_scrolled_away_control_is_found_by_name(self):
        r = json.loads(text(self.c.call("find_elements", window_handle=self.h, name="Ship 240")))
        self.assertEqual(r["elements"][0]["name"], "Ship 240")


if __name__ == "__main__":
    ap = argparse.ArgumentParser()
    ap.add_argument("--exe", default=EXE)
    a, rest = ap.parse_known_args()
    EXE = str(Path(a.exe).resolve())
    require_isolation()
    unittest.main(argv=[sys.argv[0], *rest], verbosity=2)
