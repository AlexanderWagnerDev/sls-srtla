#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
# SPDX-FileCopyrightText: 2026 Alexander Wagner
"""Drive Moblin on an iOS simulator through Appium, without knowing its UI.

Moblin is open source but its SRTLA sender is not a standalone binary, and its
Xcode project has no UI-test target. Appium's XCUITest driver sidesteps both: it
drives any installed app, so nothing in Moblin has to be modified.

The flow is adaptive, like the Android one: dump the accessibility tree, fill
the text fields that exist, tap the control that looks like "start streaming".
Every screen is dumped to the artifact directory, so a failing run shows exactly
where it stopped.

This is a draft. It has not run against the real app, and the UI wording may
need one or two rounds of adjustment on a macOS runner.

Usage: moblin-app-stream.py <app-path> <stream-key> <srtla-port> [artifact-dir]
"""
import os
import re
import sys
import time
import xml.etree.ElementTree as ET

from appium import webdriver
from appium.options.ios import XCUITestOptions
from appium.webdriver.common.appiumby import AppiumBy

APP = sys.argv[1]
KEY = sys.argv[2]
PORT = sys.argv[3]
ARTIFACTS = sys.argv[4] if len(sys.argv) > 4 else "artifacts/moblin"
HOST = os.environ.get("APPIUM_HOST", "127.0.0.1")
UDID = os.environ.get("SIMULATOR_UDID", "")
APPIUM_URL = os.environ.get("APPIUM_URL", f"http://{HOST}:4723")

START_WORDS = re.compile(r"(?i)\b(start|go live|stream|connect|live|publish|begin)\b")
os.makedirs(ARTIFACTS, exist_ok=True)

options = XCUITestOptions()
options.platform_name = "iOS"
options.automation_name = "XCUITest"
options.app = APP
if UDID:
    options.udid = UDID
options.set_capability("noReset", True)
options.set_capability("newCommandTimeout", 120)

driver = webdriver.Remote(APPIUM_URL, options=options)
driver.implicitly_wait(2)


def dump(label):
    """Save and parse the tree; print the interesting elements."""
    xml = driver.page_source
    path = os.path.join(ARTIFACTS, f"ui-{label}.xml")
    with open(path, "w") as f:
        f.write(xml)
    try:
        root = ET.fromstring(xml)
    except ET.ParseError:
        print(f"--- {label}: unparsable tree saved to {path}")
        return []
    nodes = []
    for node in root.iter():
        if node.get("type") is None:
            continue
        nodes.append(node)
    print(f"--- {label}: {len(nodes)} elements, saved to {path}")
    for n in nodes:
        label_text = n.get("label") or n.get("name") or n.get("value") or ""
        if label_text:
            print(f"  {n.get('type',''):28} {label_text[:60]!r}")
    return nodes


def element_for(node):
    return driver.find_element(AppiumBy.XPATH, node.get("xpath") or "")


def fill(node, text):
    el = element_for(node)
    el.click()
    el.clear()
    el.send_keys(text)
    time.sleep(0.5)


def tap(node):
    element_for(node).click()
    time.sleep(1.0)


def main():
    time.sleep(4)
    nodes = dump("home")

    fields = [
        n
        for n in nodes
        if n.get("type") in ("XCUIElementTypeTextField", "XCUIElementTypeSecureTextField", "XCUIElementTypeTextView")
    ]
    if not fields:
        raise SystemExit("no text field on the first screen; see the saved tree")
    fill(fields[0], f"srt://{os.environ.get('SERVER_HOST', '127.0.0.1')}:{PORT}")
    if len(fields) > 1:
        fill(fields[1], KEY)
    else:
        fill(fields[0], f"srt://{os.environ.get('SERVER_HOST', '127.0.0.1')}:{PORT}/{KEY}")

    nodes = dump("after-filling")
    button = next(
        (
            n
            for n in nodes
            if n.get("type") in ("XCUIElementTypeButton", "XCUIElementTypeCell", "XCUIElementTypeSwitch")
            and START_WORDS.search((n.get("label") or "") + " " + (n.get("name") or ""))
        ),
        None,
    )
    if button is None:
        raise SystemExit("no start control found; add its wording to START_WORDS")
    print(f"tapping {button.get('label') or button.get('name')!r}")
    tap(button)
    time.sleep(3)
    dump("after-start")
    driver.save_screenshot(os.path.join(ARTIFACTS, "moblin-final.png"))


if __name__ == "__main__":
    try:
        main()
    finally:
        driver.quit()
