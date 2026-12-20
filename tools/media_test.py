# SPDX-License-Identifier: GPL-3.0-or-later
"""Exercise the release executable, including compositor pixels, on an unlocked Windows desktop."""
import argparse
import ctypes as C
from ctypes import wintypes as W
import hashlib
from pathlib import Path
import shutil
import tempfile
import time

from PIL import Image
import smoke_test as s

find_child = s.api(s.user, "FindWindowExW", W.HWND, W.HWND, W.HWND, W.LPCWSTR, W.LPCWSTR)
child_of = s.api(s.user, "IsChild", W.BOOL, W.HWND, W.HWND)
window_from_point = s.api(s.user, "WindowFromPoint", W.HWND, W.POINT)


def visible_pixel(hwnd):
    box = W.RECT()
    assert s.get_rect(hwnd, C.byref(box))
    point = W.POINT(box.right // 2, box.bottom // 2)
    assert s.to_screen(hwnd, C.byref(point))
    owner = window_from_point(point)
    if owner != hwnd and not child_of(hwnd, owner):
        return None
    dc = s.get_dc(None)
    try:
        p = s.get_pixel(dc, point.x, point.y)
        assert p != 0xFFFFFFFF
        return p & 255, p >> 8 & 255, p >> 16 & 255
    finally:
        s.release_dc(None, dc)


def expect_pixel(hwnd, rgb, label):
    def sample():
        pixel = visible_pixel(hwnd)
        return pixel if pixel is not None and max(abs(x-y) for x, y in zip(pixel, rgb)) <= 12 else None
    return s.wait(sample, f"visible native {label} pixel near {rgb}", 4)


def exercise(exe):
    with tempfile.TemporaryDirectory(prefix="foto-media-") as directory:
        files = Path(directory)
        movie = files / "media1.MKV"
        svg = files / "media2.SvG"
        invalid = files / "media3.svg"
        webp = files / "media4.webp"
        shutil.copyfile(s.ROOT / "tests/fixtures/playback.mkv", movie)
        svg.write_text('<svg xmlns="http://www.w3.org/2000/svg" width="140" height="100">'
                       '<rect width="140" height="100" fill="#2cb659"/></svg>', encoding="utf-8")
        invalid.write_text('<svg xmlns="http://www.w3.org/2000/svg"><use/></svg>', encoding="utf-8")
        Image.new('RGB', (140, 100), (19, 70, 216)).save(webp, lossless=True)
        hashes = {p: hashlib.sha256(p.read_bytes()).hexdigest() for p in (movie, svg, invalid, webp)}
        log = files / "timings.csv"
        process, hwnd, _ = s.launch(exe, svg, log)
        try:
            green_svg = expect_pixel(hwnd, (44, 182, 89), "SVG")
            s.wait(lambda: s.enabled(s.get_item(hwnd, 102)), "media folder enumeration")
            s.key(hwnd, 0x22)  # Page Down uses real folder routing, including mixed-case extension.
            s.wait(lambda: s.events(log, "error"), "invalid SVG rejection")
            s.key(hwnd, 0x22)
            blue_webp = expect_pixel(hwnd, (19, 70, 216), "WebP after failed selection")
            s.drop_file(hwnd, movie)
            s.wait(lambda: s.events(log, "video_ready"), "native MKV frame transfer")
            red = expect_pixel(hwnd, (255, 0, 0), "autoplay Matroska")
            panel = s.wait(lambda: find_child(hwnd, None, "Foto.Player.Controls", None), "player strip")
            play = s.get_item(panel, 115)
            clock = s.get_item(panel, 149)
            s.wait(lambda: s.text(play) == "Pause", "autoplay transport state")
            starts = s.text(clock)
            s.wait(lambda: s.text(clock) != starts, "running video clock", 3)
            s.key(hwnd, ord('K'))
            s.wait(lambda: s.text(play) == "Play", "paused transport state")
            before_seek = s.text(clock)
            for _ in range(3):
                previous = s.text(clock)
                s.key(hwnd, ord('L'))
                s.wait(lambda: s.text(clock) != previous, "paused five-second seek")
            green = expect_pixel(hwnd, (0, 128, 0), "paused Matroska after seeking")
            assert s.text(play) == "Play" and s.text(clock) != before_seek
            paused = s.text(clock)
            time.sleep(0.35)
            assert s.text(clock) == paused and visible_pixel(hwnd) == green
            s.wait(lambda: s.enabled(s.get_item(hwnd, 102)), "folder navigation after drop")
            s.key(hwnd, 0x22)
            recovered = expect_pixel(hwnd, (44, 182, 89), "SVG after video retirement")
            assert not s.events(log, "graphics_error")
        finally:
            s.close(process, hwnd)
        assert all(hashlib.sha256(p.read_bytes()).hexdigest() == digest for p, digest in hashes.items())
        return {"svg": green_svg, "webp_after_error": blue_webp, "mkv_playing": red,
                "mkv_paused_seek": green, "svg_after_mkv": recovered, "paused_clock": paused}


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument('--exe', type=Path, default=s.ROOT / 'target/release/foto.exe')
    print(exercise(cli.parse_args().exe))
    print('FOTO_MEDIA_PASS')
