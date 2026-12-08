#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
# SPDX-FileCopyrightText: 2026 Alexander Wagner
"""Drive a streaming app on an Android emulator without knowing its layout.

The app is closed source, so the script adapts: it reads the UI hierarchy with
uiautomator, fills the text fields it finds (server URL, stream key), then taps
the first control whose text looks like "start streaming". Every step is dumped,
so a failing run shows exactly which screen it could not handle.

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


def adb(*args):
    return subprocess.run(
        ["adb", *args], capture_output=True, text=True, timeout=60
    ).stdout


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


def fill(node, text):
    tap(node)
    adb("shell", "input", "keyevent", "KEYCODE_MOVE_END")
    # `input text` does not take every character literally; spaces must be %s.
    adb("shell", "input", "text", text.replace(" ", "%s"))
    time.sleep(0.5)


def main():
    adb("shell", "am", "force-stop", PACKAGE)
    adb("shell", "monkey", "-p", PACKAGE, "-c", "android.intent.category.LAUNCHER", "1")
    time.sleep(6)

    nodes = dump("home")
    fields = [n for n in nodes if "EditText" in n["class"] or n["focusable"] and not n["text"]]
    if not fields:
        raise SystemExit("no text field found: the app's first screen is not understood")
    fill(fields[0], f"srt://{HOST}:{PORT}")
    if len(fields) > 1:
        fill(fields[1], KEY)
    else:
        # One field only: the app may want the full URL with the key.
        fill(fields[0], f"srt://{HOST}:{PORT}/{KEY}")

    nodes = dump("after filling")
    button = next(
        (n for n in nodes if n["clickable"] and START_WORDS.search(n["text"] + " " + n["desc"])),
        None,
    )
    if button is None:
        raise SystemExit("no start button found: add its wording to START_WORDS")
    print(f"tapping {button['text'] or button['desc']!r}", flush=True)
    tap(button)
    time.sleep(3)
    dump("after tapping start")


if __name__ == "__main__":
    main()
