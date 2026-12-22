#!/usr/bin/env python3
"""Drive Moblin on an iOS simulator through Appium.

Moblin documents a settings import through its URL scheme,
`moblin://?<URL-encoded JSON>` (README, "Import settings using moblin://"). The
JSON creates a selected SRTLA (or, with TRANSPORT=srt, plain SRT) stream with the profile's video bitrate and SRT
latency, so no form has to be filled. The app asks before it applies imported
settings; Appium taps that confirmation and then the go-live control.

Every screen is saved to the artifact directory, so a failing run shows where
it stopped. Whether the run passed is decided by the server (interop-server.sh
assert), not by this script.

Usage: moblin-app-stream.py <bundle-id> <stream-key> <port> [artifact-dir]
Profile: PROFILE_BITRATE_KBPS, PROFILE_LATENCY_MS. TRANSPORT: srtla (default)
or srt; <port> is the server's SRTLA port or its SRT ingest port accordingly.
"""
import json
import os
import re
import subprocess
import sys
import time
import urllib.parse

from appium import webdriver
from appium.options.ios import XCUITestOptions
from appium.webdriver.common.appiumby import AppiumBy

BUNDLE = sys.argv[1]
KEY = sys.argv[2]
PORT = sys.argv[3]
ARTIFACTS = sys.argv[4] if len(sys.argv) > 4 else "artifacts/moblin"
UDID = os.environ.get("SIMULATOR_UDID", "")
APPIUM_URL = os.environ.get("APPIUM_URL", "http://127.0.0.1:4723")
SERVER_HOST = os.environ.get("SERVER_HOST", "127.0.0.1")
BITRATE_KBPS = int(os.environ.get("PROFILE_BITRATE_KBPS", "2500"))
LATENCY_MS = int(os.environ.get("PROFILE_LATENCY_MS", "500"))
TRANSPORT = os.environ.get("TRANSPORT", "srtla")
if TRANSPORT not in ("srtla", "srt"):
    raise SystemExit(f"unknown TRANSPORT={TRANSPORT!r} (srtla, srt)")

CONFIRM = re.compile(r"(?i)^(import|ok|yes|accept|add|confirm|allow|continue|done)$")
DISMISS = re.compile(r"(?i)^(skip|not now|later|close|got it|dismiss|allow while using app)$")
GO_LIVE = re.compile(r"(?i)go ?live")

# The simulator renders and encodes in software on a small macOS VM. At
# Moblin's default 1080p30 the app has stalled for longer than the 5 s after
# which it gives up a connection, so it kept reconnecting. A `live` cell only
# needs media, not a picture size. The over-limit cell keeps the default,
# because its threshold was measured with it.
LIGHT_VIDEO = {"resolution": "640x360", "fps": 15}
EXPECT = os.environ.get("PROFILE_EXPECT", "live")
# Seconds the server's verdict waits for the first connection.
CONNECT_WAIT_S = "120"
os.makedirs(ARTIFACTS, exist_ok=True)


def settings_url():
    blob = {
        "streams": [
            {
                "name": "sls-srtla matrix",
                "url": f"{TRANSPORT}://{SERVER_HOST}:{PORT}?streamid={KEY}",
                "selected": True,
                # Moblin validates 50 000..50 000 000 bit/s.
                "video": {
                    "bitrate": max(50_000, BITRATE_KBPS * 1000),
                    **(LIGHT_VIDEO if EXPECT == "live" else {}),
                },
                "srt": {"latency": LATENCY_MS, "adaptiveBitrateEnabled": False},
            }
        ]
    }
    return "moblin://?" + urllib.parse.quote(json.dumps(blob, separators=(",", ":")))


options = XCUITestOptions()
options.platform_name = "iOS"
options.automation_name = "XCUITest"
options.bundle_id = BUNDLE
if UDID:
    options.udid = UDID
options.set_capability("noReset", True)
# Keep the stream alive while the server evaluates media and stability.
options.set_capability("shouldTerminateApp", False)
options.set_capability("newCommandTimeout", 600)
options.set_capability("autoAcceptAlerts", True)
# WebDriverAgent is prebuilt by the workflow; launching it on a cold simulator
# can still take well over Appium's default 60 s.
options.set_capability("wdaLaunchTimeout", 300_000)
options.set_capability("wdaConnectionTimeout", 300_000)
options.set_capability("wdaStartupRetries", 2)
# Appium checks the boot itself with a 120 s default; a loaded macOS runner
# has exceeded that even after `simctl bootstatus` returned.
options.set_capability("simulatorStartupTimeout", 300_000)


def start_session():
    """One retry: the first session on a cold runner is the slow one."""
    for attempt in (1, 2):
        try:
            return webdriver.Remote(APPIUM_URL, options=options)
        except Exception as e:  # noqa: BLE001 - selenium raises plain WebDriverException
            if attempt == 2:
                raise
            print(f"session start failed ({e.__class__.__name__}: {str(e)[:200]}); retrying", flush=True)
            time.sleep(10)


driver = start_session()
driver.implicitly_wait(1)


def save(label, tree=True):
    if tree:
        with open(os.path.join(ARTIFACTS, f"ui-{label}.xml"), "w") as f:
            f.write(driver.page_source)
    driver.save_screenshot(os.path.join(ARTIFACTS, f"ui-{label}.png"))


def controls():
    """Buttons and other tappable elements with their labels."""
    found = []
    for el in driver.find_elements(
        AppiumBy.IOS_PREDICATE,
        "type IN {'XCUIElementTypeButton','XCUIElementTypeCell','XCUIElementTypeStaticText'}",
    ):
        try:
            label = (el.get_attribute("label") or el.get_attribute("name") or "").strip()
        except Exception:  # elements can vanish while the tree is read
            continue
        if label:
            found.append((label, el))
    return found


def tap_matching(pattern, what):
    for label, el in controls():
        if pattern.search(label):
            print(f"{what}: tapping {label!r}", flush=True)
            try:
                el.click()
            except Exception as e:
                print(f"  tap failed: {e}", flush=True)
                continue
            time.sleep(1.5)
            return True
    return False


def main():
    time.sleep(5)
    save("start")
    for _ in range(4):
        if not tap_matching(DISMISS, "first run"):
            break

    url = settings_url()
    print(f"importing settings: {urllib.parse.unquote(url)}", flush=True)
    driver.execute_script("mobile: deepLink", {"url": url, "bundleId": BUNDLE})
    time.sleep(3)
    save("after-import")
    for _ in range(3):
        if not tap_matching(CONFIRM, "confirm import"):
            break
    save("after-confirm")

    for _ in range(3):
        if tap_matching(GO_LIVE, "go live"):
            time.sleep(2)
            # Moblin may ask once more before it starts streaming.
            tap_matching(CONFIRM, "confirm go live")
            # Reading the UI tree blocks the app's main thread; the stream is
            # already running, so only take the picture.
            save("after-go-live", tree=False)
            return
        tap_matching(DISMISS, "dismiss")
    save("no-go-live")
    labels = [label for label, _ in controls()]
    raise SystemExit(f"no go-live control found; visible: {labels[:40]}")


if __name__ == "__main__":
    try:
        main()
        # Verify the stream before quitting WebDriverAgent; quitting the UI
        # session can disrupt an otherwise live app on a loaded simulator.
        work = os.environ.get("INTEROP_WORK")
        if work:
            raise SystemExit(subprocess.run(
                ["bash", "scripts/interop-server.sh", "assert", work, CONNECT_WAIT_S],
                check=False,
            ).returncode)
    finally:
        driver.quit()
