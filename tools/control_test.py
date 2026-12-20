# SPDX-License-Identifier: GPL-3.0-or-later
"""Exercise the real local controller, actual edge buttons and compositor pixels."""
import argparse
import ctypes as C
from ctypes import wintypes as W
import json
from pathlib import Path
from queue import Queue
import shutil
import subprocess
import tempfile
from threading import Thread

from PIL import Image
from media_test import expect_pixel
import smoke_test as s

hit_child = s.api(s.user, "ChildWindowFromPointEx", W.HWND, W.HWND, W.POINT, W.UINT)


class Controller:
    def __init__(self, exe, mode):
        self.process = subprocess.Popen([str(exe), mode], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                        text=True, encoding="utf-8")
        self.rows = Queue()
        self.thread = Thread(target=self.read, daemon=True)
        self.thread.start()

    def read(self):
        for line in self.process.stdout:
            self.rows.put(json.loads(line))

    def send(self, data):
        self.process.stdin.write(json.dumps(data) + "\n")
        self.process.stdin.flush()

    def request(self, method, params=None, generation=None, error=False):
        request = {"method": method}
        if params is not None:
            request["params"] = params
        if generation is not None:
            request["expected_generation"] = generation
        self.send(request)
        result = self.rows.get(timeout=5)
        assert result["ok"] != error, result
        return result.get("error") if error else result["result"]

    def poll(self, predicate, label):
        def state():
            result = self.request("state")
            return result if predicate(result) else None
        return s.wait(state, label, 5)

    def close(self):
        try:
            self.process.stdin.close()
            assert self.process.wait(timeout=5) == 0
        except subprocess.TimeoutExpired:
            self.process.kill()
            self.process.wait()
            raise
        finally:
            self.thread.join(timeout=2)
            self.process.stdout.close()


def check_edges(hwnd, viewport, previous_enabled, next_enabled):
    assert s.get_rect(hwnd, C.byref(client := W.RECT()))
    origin = W.POINT(0, 0)
    assert s.to_screen(hwnd, C.byref(origin))
    controls = [s.get_item(hwnd, id) for id in (101, 102)]
    bounds = []
    for button, name, enabled in zip(controls, ("Previous", "Next"), (previous_enabled, next_enabled)):
        assert s.text(button) == name and s.visible(button) and bool(s.enabled(button)) == enabled
        assert s.get_window_rect(button, C.byref(rect := W.RECT()))
        assert abs((rect.top + rect.bottom) / 2 - (origin.y + viewport["top"] + viewport["height"] / 2)) <= 1
        point = W.POINT((rect.left + rect.right) // 2, (rect.top + rect.bottom) // 2)
        # Query Foto's own native child hit target; an unrelated topmost window
        # may overlap an edge of the full screen without changing this geometry.
        if enabled:
            point.x -= origin.x
            point.y -= origin.y
            assert hit_child(hwnd, point, 0x0003) == button
        bounds.append(rect)
    assert bounds[0].left == origin.x and bounds[1].right == origin.x + client.right
    return controls, bounds


def click_edge(button, rect):
    point = ((rect.bottom - rect.top) // 2 << 16) | (rect.right - rect.left) // 2
    s.send(button, 0x201, 1, point)
    s.send(button, 0x202, 0, point)


def presented(state, *, revision=0):
    assert state["render_error"] is None, state
    return state["render_revision"] >= revision and state["presented_revision"] == state["render_revision"]


def exercise(exe):
    with tempfile.TemporaryDirectory(prefix="foto-control-") as directory:
        root = Path(directory)
        photo = root / "item1.png"
        next_photo = root / "item2.png"
        movie = root / "item3.mkv"
        Image.new("RGB", (1600, 1200), (214, 50, 22)).save(photo)
        Image.new("RGB", (96, 64), (20, 91, 219)).save(next_photo)
        shutil.copyfile(s.ROOT / "tests/fixtures/playback.mkv", movie)
        client = Controller(exe, "--control")
        try:
            assert client.request("state")["selection"]["count"] == 0
            hwnd = s.wait(lambda: s.windows(client.process.pid, "Foto.Native.Viewer"), "controlled native viewer")[0]
            # This owned test window must not be occluded when sampling the desktop.
            assert s.set_pos(hwnd, W.HWND(-1), 0, 0, 0, 0, 0x0013)
            opened = client.request("open", {"path": str(photo)})
            initial = client.poll(lambda state: state["photo"] and not state["browsing"]
                                  and presented(state, revision=opened["render_revision"]), "presented photo and ready folder")
            expect_pixel(hwnd, (214, 50, 22), "photo opened over control")
            controls, bounds = check_edges(hwnd, initial["viewport"], False, True)
            click_edge(controls[1], bounds[1])
            second = client.poll(lambda state: state["photo"] and state["selection"]["index"] == 1
                                 and presented(state, revision=initial["render_revision"] + 1), "edge click presented second photo")
            expect_pixel(hwnd, (20, 91, 219), "edge-selected second photo")
            assert "selection changed" in client.request("rotate", {"quarter_turns": 1}, generation=initial["generation"], error=True)
            assert client.request("state")["photo"]["quarter_turns"] == 0
            requested_full = client.request("fullscreen", {"enabled": True})
            full = client.poll(lambda state: state["fullscreen"] and state["viewport"]["top"] == 0
                               and presented(state, revision=requested_full["render_revision"]), "presented fullscreen layout")
            expect_pixel(hwnd, (20, 91, 219), "fullscreen photo after presentation acknowledgement")
            controls, bounds = check_edges(hwnd, full["viewport"], True, True)
            click_edge(controls[0], bounds[0])
            client.poll(lambda state: state["photo"] and state["selection"]["index"] == 0, "fullscreen edge click")
            client.request("fullscreen", {"enabled": False})
            assert client.request("zoom", {"scale": 2})["photo"]["scale"] == 2
            assert client.request("pan", {"x": 70, "y": -80})["photo"]["pan"] == [70, -80]
            assert client.request("rotate", {"quarter_turns": -1})["photo"]["quarter_turns"] == 3
            assert client.request("actual")["photo"]["scale"] == 1
            assert client.request("fit")["photo"]["scale"] < 1
            client.request("navigate", {"target": {"index": 2}})
            pressed = client.poll(lambda state: state["video"] and not state["loading"], "ready Matroska from API")
            assert pressed["video"]["duration_seconds"] >= 29
            assert client.request("volume", {"level": .25})["video"]["volume"] == .25
            assert client.request("mute", {"enabled": True})["video"]["muted"]
            client.request("playback", {"paused": True})
            requested_seek = client.request("seek", {"seconds": 12.0})
            sought = client.poll(lambda state: state["video"]["paused"] and not state["video"]["seeking"]
                                 and abs(state["video"]["position_seconds"] - 12) < 0.3
                                 and presented(state, revision=requested_seek["render_revision"]), "presented paused seek over control")
            expect_pixel(hwnd, (0, 128, 0), "paused frame sought over control")
            client.send({"method": "hdr", "params": {"enabled": True}})
            hdr = client.rows.get(timeout=5)
            if hdr["ok"]:
                assert hdr["result"]["hdr"]["enabled"]
                assert not client.request("hdr", {"enabled": False})["hdr"]["enabled"]
            else:
                assert "Windows HDR" in hdr["error"], hdr
                assert not client.request("state")["hdr"]["enabled"]
            for name in ("photo.avif", "photo.heic"):
                destination = root / name
                shutil.copyfile(s.ROOT / "tests/fixtures" / name, destination)
                opened = client.request("open", {"path": str(destination)})
                decoded = client.poll(lambda state: state["error"] or presented(
                    state, revision=opened["render_revision"]), f"{name} presentation")
                assert not decoded["error"] and decoded["photo"]["dimensions"] == [128, 96], decoded
                expect_pixel(hwnd, (255, 0, 0), name)

            webm = root / "item4.webm"
            shutil.copyfile(s.ROOT / "tests/fixtures/playback.webm", webm)
            opened = client.request("open", {"path": str(webm)})
            vp9 = client.poll(lambda state: state["error"] or (
                state["video"] and presented(state, revision=opened["render_revision"])), "WebM presentation")
            assert not vp9["error"] and vp9["video"]["has_audio"] and not vp9["video"]["paused"], vp9
            expect_pixel(hwnd, (255, 0, 0), "autoplaying VP9 frame")
            client.request("playback", {"paused": True})
            requested_seek = client.request("seek", {"seconds": 12.0})
            vp9_sought = client.poll(lambda state: state["error"] or (
                state["video"]["paused"] and not state["video"]["seeking"]
                and presented(state, revision=requested_seek["render_revision"])), "presented paused VP9 seek")
            assert not vp9_sought["error"] and abs(vp9_sought["video"]["position_seconds"] - 12) < .3, vp9_sought
            expect_pixel(hwnd, (0, 128, 0), "paused VP9 seek frame")
            reopened = client.request("open", {"path": str(next_photo)})
            client.poll(lambda state: state["photo"] and presented(
                state, revision=reopened["render_revision"]), "photo presented after portable video")
            expect_pixel(hwnd, (20, 91, 219), "photo after VP9 video")
            client.request("exit")
        finally:
            client.close()
        mcp = Controller(exe, "--mcp")
        try:
            mcp.send({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}})
            assert "tools" in mcp.rows.get(timeout=5)["result"]["capabilities"]
            mcp.send({"jsonrpc": "2.0", "method": "notifications/initialized"})
            mcp.send({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})
            assert mcp.rows.get(timeout=5)["result"]["tools"][0]["name"] == "foto"
            for ident, method in [(3, "state"), (4, "exit")]:
                mcp.send({"jsonrpc": "2.0", "id": ident, "method": "tools/call", "params": {"name": "foto", "arguments": {"method": method}}})
                result = mcp.rows.get(timeout=5)
                assert result["id"] == ident and json.loads(result["result"]["content"][0]["text"])["selection"]["count"] == 0
        finally:
            mcp.close()
        return {"edge_buttons": "matched real left/right viewport edges and hit-tested in both layouts",
                "mcp": "initialise, list, state and exit", "paused_position": sought["video"]["position_seconds"],
                "presented_revisions": [initial["presented_revision"], second["presented_revision"],
                                        full["presented_revision"], sought["presented_revision"]],
                "photo_pixels": ["AVIF", "HEIC"],
                "webm": {"vp9_pixels": ["autoplay", "paused seek"], "opus_track": vp9["video"]["has_audio"],
                         "paused_position": vp9_sought["video"]["position_seconds"],
                         "presented_revision": vp9_sought["presented_revision"]},
                "hdr": "enabled and disabled" if hdr["ok"] else "unavailable; error observed"}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--exe", type=Path, default=s.ROOT / "target/release/foto.exe")
    print(exercise(parser.parse_args().exe))
    print("FOTO_CONTROL_PASS")
