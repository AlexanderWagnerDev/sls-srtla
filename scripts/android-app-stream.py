#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
# SPDX-FileCopyrightText: 2026 Alexander Wagner
"""Drive a streaming app on an Android emulator without knowing its layout.

The app is closed source, so the script adapts: it reads the UI hierarchy with
uiautomator, selects SRTLA when the app offers a protocol choice, fills the empty
text fields in order (server, port, stream key) and taps the first control whose
text looks like "start streaming". Every step is dumped, so a failing run shows
exactly which screen it could not handle.

This is a best-effort harness. It can be wrong about an app's wording, and the
workflow's assertion (did a publisher reach the server?) is what decides pass or
fail, not this script alone.

Usage: android-app-stream.py <package> <stream-key> <srtla-port>
"""
import os
import re
import subprocess
import sys
import time
import xml.etree.ElementTree as ET

PACKAGE = sys.argv[1]
KEY = sys.argv[2]
PORT = sys.argv[3]
HOST = os.environ.get("EMULATOR_HOST", "10.0.2.2")

START_WORDS = re.compile(r"(?i)\b(start|go live|stream|connect|live|publish|begin)\b")
ONBOARD_WORDS = re.compile(
    r"(?i)(skip setup|^skip$|^later$|^continue$|^next$|^allow$|get started)"
)
CONNECTION_WORDS = re.compile(r"(?i)(add one|connection:)")
BUILD_WORDS = re.compile(r"(?i)(build\.|pick your relay|fill in the blanks)")


def adb(*args):
    return subprocess.run(
        ["adb", *args], capture_output=True, text=True, timeout=60
    ).stdout


def screen_size():
    m = re.search(r"(\d+)x(\d+)", adb("shell", "wm", "size"))
    return (int(m.group(1)), int(m.group(2))) if m else (1080, 1920)


def parse_ui(xml):
    """Turn a uiautomator dump into nodes with a tap point."""
    root = ET.fromstring(xml)
    nodes = []
    for node in root.iter("node"):
        bounds = node.get("bounds", "")
        m = re.match(r"\[(\d+),(\d+)\]\[(\d+),(\d+)\]", bounds)
        if not m:
            continue
        x1, y1, x2, y2 = map(int, m.groups())
        nodes.append(
            {
                "class": node.get("class", ""),
                "text": node.get("text", ""),
                "desc": node.get("content-desc", ""),
                "focusable": node.get("focusable") == "true",
                "clickable": node.get("clickable") == "true",
                "center": ((x1 + x2) // 2, (y1 + y2) // 2),
            }
        )
    return nodes


def dump(label):
    """Return the UI nodes, printing the tree for the log."""
    adb("shell", "uiautomator", "dump", "/sdcard/ui.xml")
    xml = adb("shell", "cat", "/sdcard/ui.xml")
    print(f"--- {label}: {len(xml)} bytes of UI ---", flush=True)
    try:
        nodes = parse_ui(xml)
    except ET.ParseError as e:
        print(xml[:2000])
        raise SystemExit(f"cannot parse the UI dump: {e}")
    for n in nodes:
        if n["text"] or n["desc"] or "EditText" in n["class"]:
            print(
                f"  {n['class'].split('.')[-1]:20} text={n['text'][:40]!r:42} desc={n['desc'][:30]!r:32} at={n['center']}",
                flush=True,
            )
    return nodes


def tap(node):
    adb("shell", "input", "tap", str(node["center"][0]), str(node["center"][1]))
    time.sleep(0.5)


def fill(node, text, clear=False):
    tap(node)
    adb("shell", "input", "keyevent", "KEYCODE_MOVE_END")
    if clear:
        # The field may already hold a default; DEL has no "clear all".
        for _ in range(32):
            adb("shell", "input", "keyevent", "KEYCODE_DEL")
    # `input text` does not take every character literally; spaces must be %s.
    adb("shell", "input", "text", text.replace(" ", "%s"))
    time.sleep(0.5)


def is_field(node):
    return "EditText" in node["class"]


def empty_field(nodes):
    return next((n for n in nodes if is_field(n) and not n["text"].strip()), None)


def start_button(nodes):
    return next(
        (n for n in nodes if n["clickable"] and START_WORDS.search(n["text"] + " " + n["desc"])),
        None,
    )


def open_connection(nodes):
    """Tap the connection chip when the app starts on its main screen."""
    opener = next(
        (
            n
            for n in nodes
            if CONNECTION_WORDS.search(n["text"] + " " + n["desc"])
        ),
        None,
    )
    if opener is None:
        return nodes
    print(f"opening {opener['text'] or opener['desc']!r}", flush=True)
    tap(opener)
    time.sleep(1)
    return dump("after opening the connection")


def fill_next(nodes, value, label):
    node = empty_field(nodes)
    if node is None:
        print(f"no empty field for the {label}", flush=True)
        return False, nodes
    fill(node, value)
    return True, dump(f"after filling {label}")


def main():
    adb("shell", "am", "force-stop", PACKAGE)
    adb("shell", "monkey", "-p", PACKAGE, "-c", "android.intent.category.LAUNCHER", "1")
    time.sleep(6)

    nodes = dump("home")
    # First-run onboarding: permissions are already granted with pm grant, so
    # the app only needs its intro screens dismissed.
    for _ in range(8):
        # Stop as soon as the real form is visible: a "Continue" there would
        # submit it empty.
        if any(is_field(n) for n in nodes):
            break
        step = next(
            (
                n
                for n in nodes
                if ONBOARD_WORDS.search(n["text"].strip())
                or ONBOARD_WORDS.search(n["desc"].strip())
            ),
            None,
        )
        if step is None:
            break
        print(f"onboarding: tapping {step['text'] or step['desc']!r}", flush=True)
        tap(step)
        time.sleep(1)
        nodes = dump("after onboarding")

    for _ in range(2):
        if any(is_field(n) for n in nodes):
            break
        nodes = open_connection(nodes)

    # A chooser may sit between the main screen and the form: scan, paste or
    # build manually. Only the manual path can be driven here.
    builder = next((n for n in nodes if BUILD_WORDS.search(n["text"] + " " + n["desc"])), None)
    if builder is not None:
        print(f"builder: tapping {builder['text'] or builder['desc']!r}", flush=True)
        tap(builder)
        time.sleep(1)
        nodes = dump("after choosing the manual builder")

    # The builder may ask which relay first; only our own server is usable here.
    for choice in ("MY OWN SERVER", "SOMETHING ELSE"):
        relay = next((n for n in nodes if n["text"].strip().upper() == choice), None)
        if relay is not None:
            print(f"relay: tapping {choice!r}", flush=True)
            tap(relay)
            time.sleep(1)
            nodes = dump("after choosing the relay")
            break

    # Then which software runs on it. `srtla_rec` is the SRTLA receiver this
    # server speaks for; the others are plain SRT relays.
    software = next(
        (n for n in nodes if n["text"].strip().lower() in ("srtla_rec", "srt live server")),
        None,
    )
    if software is not None:
        print(f"relay software: tapping {software['text']!r}", flush=True)
        tap(software)
        time.sleep(1)
        nodes = dump("after choosing the relay software")

    srtla = next((n for n in nodes if n["text"].strip().upper() == "SRTLA"), None)
    if srtla is not None:
        tap(srtla)
        time.sleep(1)
        nodes = dump("after selecting SRTLA")

    for value, label in ((HOST, "server"),):
        _, nodes = fill_next(nodes, value, label)

    # The port field is last and may already show a default, so it is set
    # explicitly instead of filled only when empty.
    port_field = next((n for n in reversed(nodes) if is_field(n)), None)
    if port_field is not None:
        fill(port_field, PORT, clear=True)
        nodes = dump("after filling the port")

    NEXT_WORDS = re.compile(r"(?i)(next|save|done|create|add)")
    for _ in range(3):
        nxt = next(
            (
                n
                for n in nodes
                if not is_field(n)
                and NEXT_WORDS.search(n["text"] + " " + n["desc"])
                and (n["clickable"] or n["text"])
            ),
            None,
        )
        if nxt is None:
            break
        print(f"advancing: tapping {nxt['text'] or nxt['desc']!r}", flush=True)
        tap(nxt)
        time.sleep(1)
        nodes = dump("after advancing")

    # The stream key and the start control may be below the fold.
    width, height = screen_size()
    key_filled = False
    button = start_button(nodes)
    for _ in range(4):
        if not key_filled:
            key_filled, nodes = fill_next(nodes, KEY, "stream key")
        button = start_button(nodes)
        if button is not None:
            break
        adb("shell", "input", "swipe", str(width // 2), str(height * 3 // 4),
            str(width // 2), str(height // 4))
        time.sleep(1)
        nodes = dump("scrolled")

    if button is None:
        raise SystemExit("no start button found: add its wording to START_WORDS")
    print(f"tapping {button['text'] or button['desc']!r}", flush=True)
    tap(button)
    time.sleep(3)
    dump("after tapping start")


if __name__ == "__main__":
    main()
