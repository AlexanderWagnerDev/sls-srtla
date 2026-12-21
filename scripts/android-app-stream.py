#!/usr/bin/env python3
"""Drive a streaming app on an Android emulator without knowing its layout.

The app is closed source, so the script follows the wizard it shows: it
dismisses the onboarding, opens the connection editor, picks the transport
(SRTLA with the srtla_rec relay software, or plain SRT with SRT Live Server),
fills server, port and stream id, then goes live.
Every step is dumped, so a failing run shows exactly which screen it could not
handle.

IRL4YOU Cam is not driven through its forms: it imports a connection from its
own share link (irl4youcam://c/...), the same link its "Copy link" button
produces, so the script builds that link, opens it, confirms the import and
taps Start.

This is a best-effort harness. It can be wrong about an app's wording, and the
workflow's assertion (did a publisher reach the server?) is what decides pass or
fail, not this script alone.

Usage: android-app-stream.py <package> <stream-key> <port>
       android-app-stream.py --self-test

TRANSPORT (environment): srtla (default) or srt. <port> is the server's SRTLA
port or its SRT ingest port accordingly.
"""
import base64
import json
import os
import re
import subprocess
import sys
import time
import xml.etree.ElementTree as ET
from urllib.parse import urlencode
import zlib

if len(sys.argv) > 1 and sys.argv[1] == "--self-test":
    PACKAGE, KEY, PORT = "self-test", "live_test", "5000"
else:
    PACKAGE = sys.argv[1]
    KEY = sys.argv[2]
    PORT = sys.argv[3]
HOST = os.environ.get("EMULATOR_HOST", "10.0.2.2")
TRANSPORT = os.environ.get("TRANSPORT", "srtla")
LAUNCHER = "android.intent.category.LAUNCHER"
if TRANSPORT not in ("srtla", "srt"):
    raise SystemExit(f"unknown TRANSPORT={TRANSPORT!r} (srtla, srt)")
# The relay software and protocol labels the IRLwhatever wizard offers.
SOFTWARE = "srtla_rec" if TRANSPORT == "srtla" else "srt live server"
PROTOCOL = TRANSPORT.upper()

ONBOARD_WORDS = re.compile(
    r"(?i)(skip setup|^skip$|^later$|^continue$|^next$|^allow$|^ok$|get started)"
)
CONNECTION_WORDS = re.compile(r"(?i)^(?:add one\b|connection:)")
BUILD_WORDS = re.compile(r"(?i)(build\.|pick your relay|fill in the blanks)")
SETTINGS_WORDS = re.compile(r"(?i)(settings|config|srtla|server|stream|network)")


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
                "package": node.get("package", ""),
                "id": node.get("resource-id", ""),
                "text": node.get("text", ""),
                "desc": node.get("content-desc", ""),
                "focusable": node.get("focusable") == "true",
                "clickable": node.get("clickable") == "true",
                "center": ((x1 + x2) // 2, (y1 + y2) // 2),
                "box": (x1, y1, x2, y2),
                "checkable": node.get("checkable") == "true",
                "checked": node.get("checked") == "true",
            }
        )
    return nodes


UI_DUMP = "/sdcard/ui.xml"


class UiDumpError(Exception):
    """uiautomator gave no usable dump, not even after the retries."""


def fetch_ui():
    """One uiautomator dump. The old file is removed first, so a dump that
    fails leaves nothing behind instead of the previous screen."""
    adb("shell", "rm", "-f", UI_DUMP)
    adb("shell", "uiautomator", "dump", UI_DUMP)
    return adb("shell", "cat", UI_DUMP)


def read_ui(fetch, attempts=4):
    """Return (xml, nodes), dumping again while the dump is empty or broken.

    Right after an app starts, the emulator's uiautomator sometimes returns
    nothing (seen with GPU errors in the emulator log); a moment later it works.
    """
    for attempt in range(1, attempts + 1):
        xml = fetch()
        try:
            return xml, parse_ui(xml)
        except ET.ParseError as e:
            print(f"UI dump {attempt}/{attempts} unusable ({len(xml)} bytes): {e}", flush=True)
            if attempt == attempts:
                print(xml[:2000])
                raise UiDumpError(f"cannot parse the UI dump: {e}") from e
            time.sleep(2)


def dump(label):
    """Return the UI nodes, printing the tree for the log."""
    try:
        xml, nodes = read_ui(fetch_ui)
    except UiDumpError as e:
        raise SystemExit(str(e)) from e
    print(f"--- {label}: {len(xml)} bytes of UI ---", flush=True)
    for n in nodes:
        if n["text"] or n["desc"] or "EditText" in n["class"]:
            print(
                f"  {n['class'].split('.')[-1]:20} id={n['id'][:34]!r:36} text={n['text'][:40]!r:42} desc={n['desc'][:30]!r:32} at={n['center']}",
                flush=True,
            )
        elif n["clickable"]:
            # Icon-only controls have no label; their position is the only handle.
            print(f"  {n['class'].split('.')[-1]:20} (icon) at={n['center']}", flush=True)
    return nodes


def tap(node):
    adb("shell", "input", "tap", str(node["center"][0]), str(node["center"][1]))
    time.sleep(0.5)


def fill(node, text, clear=False):
    tap(node)
    adb("shell", "input", "keyevent", "KEYCODE_MOVE_END")
    if clear:
        # The field may already hold a default; select all, then delete.
        adb("shell", "input", "keycombination", "KEYCODE_CTRL_LEFT", "KEYCODE_A")
        adb("shell", "input", "keyevent", "KEYCODE_DEL")
    # `input text` does not take every character literally; spaces must be %s.
    adb("shell", "input", "text", text.replace(" ", "%s"))
    time.sleep(0.5)


def scroll_until(nodes, predicate, label, tries=4):
    """Return the first node matching `predicate`, scrolling down for it.

    Forms taller than the screen keep their lower fields out of the dump until
    they are scrolled into view. Swipes inside the window's middle column.
    """
    for attempt in range(tries + 1):
        found = next((n for n in nodes if predicate(n)), None)
        if found is not None or attempt == tries or not nodes:
            return found, nodes
        x1, y1, x2, y2 = nodes[0]["box"]
        x = (x1 + x2) // 2
        adb("shell", "input", "swipe", str(x), str(y1 + (y2 - y1) * 3 // 4),
            str(x), str(y1 + (y2 - y1) // 4), "400")
        time.sleep(0.8)
        nodes = dump(f"scrolled for {label}")
    return None, nodes


def is_field(node):
    return "EditText" in node["class"]


def empty_field(nodes):
    return next((n for n in nodes if is_field(n) and not n["text"].strip()), None)


def open_connection(nodes):
    """Tap the connection chip when the app starts on its main screen."""
    opener = next(
        (
            n
            for n in nodes
            if any(CONNECTION_WORDS.search(label.strip()) for label in (n["text"], n["desc"]))
        ),
        None,
    )
    if opener is None:
        return nodes
    print(f"opening {opener['text'] or opener['desc']!r}", flush=True)
    tap(opener)
    time.sleep(1)
    return dump("after opening the connection")


def skip_setup(nodes):
    """The wizard's "Skip setup" control, if it is on screen."""
    return next(
        (n for n in nodes if re.fullmatch(r"(?i)skip setup", n["text"].strip() or n["desc"].strip())),
        None,
    )


def fill_next(nodes, value, label):
    node = empty_field(nodes)
    if node is None:
        print(f"no empty field for the {label}", flush=True)
        return False, nodes
    fill(node, value)
    return True, dump(f"after filling {label}")


def find_text(nodes, pattern):
    rx = re.compile(pattern)
    return next((n for n in nodes if rx.search(n["text"].strip() or n["desc"].strip())), None)


IRLWHATEVER_V2_PACKAGE = "com.irlwhatever.v2"
IRLWHATEVER_RELAY = r"(?i)^use a relay or obs\b"
IRLWHATEVER_PASTE = r"(?i)^paste(?:\s+(?:(?:a|the|your)\s+)?(?:link|url|destination|preset|connection|from clipboard))?\b"


def irlwhatever_link(transport, host, port, key, latency_ms=None):
    """IRLwhatever v2's public preset-builder format (connection only).

    https://irlwhatever.com/deeplink/index.html generates an unpadded
    base64url JSON payload with destination, connectionName and, optionally,
    srtLatency in milliseconds. Encoding the whole destination also keeps
    the link safe to type through the Android shell without quoting '&'.
    """
    query = {"streamid": key}
    preset = {
        "destination": f"{transport}://{host}:{port}?{urlencode(query)}",
        "connectionName": "sls-srtla",
    }
    if latency_ms:
        preset["srtLatency"] = int(latency_ms)
    packed = json.dumps(preset, separators=(",", ":")).encode()
    return "irlwhatever://import/" + base64.urlsafe_b64encode(packed).decode().rstrip("=")


def irlwhatever_action(nodes, pattern):
    """Find an actual control, not a help sentence mentioning that control."""
    rx = re.compile(pattern)
    matches = [
        n for n in nodes
        if not is_field(n)
        and any(rx.search(label.strip()) for label in (n["text"], n["desc"]))
    ]
    return next((n for n in matches if n["clickable"]), None) or next(iter(matches), None)


def irlwhatever_live_control(nodes):
    return irlwhatever_action(nodes, r"(?i)^go live\b(?!.*not set up)")


def irlwhatever_v2_setup(nodes, link):
    """Follow the new v2 onboarding's relay / paste route, then go live.

    Alpha 31 no longer opens the old manual connection editor on Add one.
    It opens SETUP 1 OF 4, whose relay card is identified by its accessible
    description. Never select the 'Just try the camera' hint beneath it.
    The public v2 preset builder documents pasting a generated import link.
    """
    entered = False
    intent_tried = False
    for _ in range(16):
        if irlwhatever_live_control(nodes) is not None:
            return nodes

        relay = irlwhatever_action(nodes, IRLWHATEVER_RELAY)
        fields = [n for n in nodes if is_field(n)]
        paste = irlwhatever_action(nodes, IRLWHATEVER_PASTE)
        if relay is not None:
            target = relay
        elif fields and not entered:
            # The paste dialog has one input. On a larger form, insist on an
            # identifiable link/URL input rather than overwriting a name/key.
            field = next(
                (n for n in fields if re.search(r"(?i)link|url|destination",
                                               " ".join((n["id"], n["text"], n["desc"])))),
                fields[0] if len(fields) == 1 else None,
            )
            if field is None:
                raise SystemExit("irlwhatever v2: no identifiable preset link field")
            print("irlwhatever v2: entering the generated connection preset", flush=True)
            fill(field, link, clear=True)
            entered = True
            adb("shell", "input", "keyevent", "KEYCODE_BACK")
            nodes = dump("irlwhatever v2: after entering the preset")
            continue
        elif paste is not None and not entered:
            target = paste
        else:
            # Import/Save/Continue/Done may be on successive wizard pages.
            # Do not choose a generic Skip setup before importing the link:
            # it returns to the preview without a connection.
            target = irlwhatever_action(
                nodes, r"(?i)^(?:import(?: connection| preset| link)?|add connection|"
                r"save(?: connection)?|use (?:this )?connection|"
                r"connect|confirm|ok)$"
            ) if entered or intent_tried else None
            if target is None:
                target = irlwhatever_action(
                    nodes, r"(?i)^(?:continue|next|done|finish(?: setup)?|start preview)$"
                )
            if target is None and (entered or intent_tried):
                target = skip_setup(nodes)
        if target is None:
            if intent_tried:
                raise SystemExit("irlwhatever v2: unrecognized connection setup screen")
            # Some builds accept the same preset as an Android VIEW link.
            # Try that only if the paste form cannot be reached. Still require
            # an actual configured connection and the server-side assertion.
            intent_tried = True
            print("irlwhatever v2: trying the preset VIEW intent", flush=True)
            adb("shell", "am", "start", "-W", "-a", "android.intent.action.VIEW",
                "-d", link, PACKAGE)
            time.sleep(2)
            nodes = dump("irlwhatever v2: after preset intent")
            continue
        before = screen_signature(nodes)
        print(f"irlwhatever v2: tapping {target['text'] or target['desc']!r}", flush=True)
        tap(target)
        nodes = wait_for_change(before, "irlwhatever v2: after setup action")
        if screen_signature(nodes) == before:
            if intent_tried:
                raise SystemExit("irlwhatever v2: setup action did not change the screen")
            # If Paste depends on the clipboard, fall back to the VIEW intent.
            intent_tried = True
            adb("shell", "am", "start", "-W", "-a", "android.intent.action.VIEW",
                "-d", link, PACKAGE)
            time.sleep(2)
            nodes = dump("irlwhatever v2: after preset intent")
    raise SystemExit("irlwhatever v2: connection setup did not finish")


def screen_signature(nodes):
    """What identifies a screen well enough to tell whether a tap changed it."""
    return tuple((n["class"], n["id"], n["text"], n["desc"]) for n in nodes)


def broadcast_button(nodes):
    """IRL Pro's round start button: the main screen's only plain Button (the
    others are ImageButtons: settings, camera, menu). Take the lowest one."""
    buttons = [
        n
        for n in nodes
        if n["class"] == "android.widget.Button" and n["clickable"] and n["package"] == PACKAGE
    ]
    return max(buttons, key=lambda n: n["center"][1], default=None)


def foreground_package(nodes):
    """The package that owns most of the dumped nodes: the app on screen."""
    counts = {}
    for n in nodes:
        if n["package"]:
            counts[n["package"]] = counts.get(n["package"], 0) + 1
    return max(counts, key=counts.get, default="")


def in_app(nodes):
    """Whether the app is on screen. Its own nodes decide, not the majority:
    a system dialog or the keyboard can outnumber them while it is in front."""
    return any(n["package"] == PACKAGE for n in nodes)


def wait_for_change(before, label, timeout=8.0):
    """Dump until the screen differs from `before` or `timeout` runs out.

    On a slow emulator an activity transition can take seconds; a single dump
    right after a tap often still shows the old screen, and acting on that
    stale view (another back press) walks out of the app.
    """
    deadline = time.monotonic() + timeout
    while True:
        time.sleep(1)
        nodes = dump(label)
        if screen_signature(nodes) != before or time.monotonic() >= deadline:
            return nodes


def relaunch(label):
    """Bring the app back to the front without resetting it.

    `monkey` resumes the existing task, so the saved connection stays.
    """
    print(f"irl pro: left the app (now in {label}), bringing {PACKAGE} back", flush=True)
    adb("shell", "monkey", "-p", PACKAGE, "-c", LAUNCHER, "1")
    time.sleep(3)
    return dump("irl pro: relaunched")


def irl_pro_main_screen(nodes):
    """Walk from the settings back to IRL Pro's main screen.

    Each step waits until the screen really changed before deciding again, and
    the system back key is only pressed when "Navigate up" verifiably did
    nothing; if the app is left anyway, it is brought back to the front.
    """
    for _ in range(6):
        if not in_app(nodes):
            nodes = relaunch(foreground_package(nodes) or "nothing")
            continue
        up = next((n for n in nodes if n["desc"].strip().lower() == "navigate up"), None)
        if up is None:
            return nodes
        before = screen_signature(nodes)
        tap(up)
        nodes = wait_for_change(before, "irl pro: back")
        if screen_signature(nodes) == before:
            print("irl pro: 'Navigate up' did nothing, pressing back", flush=True)
            adb("shell", "input", "keyevent", "KEYCODE_BACK")
            nodes = wait_for_change(before, "irl pro: back key")
    return nodes


def irl_pro(nodes):
    """IRL Pro: Settings > Connections > New connection, then broadcast.

    The steps follow the public setup guides: the URL takes
    srtla://host:port (or srt://host:port for plain SRT), the key goes into the separate streamid field (a URL
    with ?streamid= is refused), Save, tick the connection, go back and start
    the broadcast with the round button.
    """
    tap(find_text(nodes, r"(?i)^connections$"))
    time.sleep(1)
    nodes = dump("irl pro: connections")
    new = find_text(nodes, r"(?i)new connection|add connection|^add$|^\+$")
    if new is None:
        new = next((n for n in nodes if "fab" in n["id"].lower() or "add" in n["id"].lower()), None)
    if new is None:
        raise SystemExit("irl pro: no 'New connection' control")
    tap(new)
    time.sleep(1)
    nodes = dump("irl pro: new connection")

    # The form's fields have stable resource ids. The latency and streamid
    # fields only appear once the URL names a protocol, so they are looked up
    # again after each step.
    latency = os.environ.get("PROFILE_LATENCY_MS", "")
    for suffix, value in (
        ("conn_name", "sls-srtla"),
        ("conn_uri", f"{TRANSPORT}://{HOST}:{PORT}"),
        ("conn_latency", latency),
        ("conn_streamid", KEY),
    ):
        if not value:
            continue
        field, nodes = scroll_until(
            nodes, lambda n, s=suffix: is_field(n) and n["id"].endswith(s), suffix
        )
        if field is None:
            raise SystemExit(f"irl pro: no field {suffix} in the connection form")
        fill(field, value, clear=True)
        adb("shell", "input", "keyevent", "KEYCODE_BACK")  # close the keyboard
        time.sleep(0.5)
        nodes = dump(f"irl pro: filled {suffix}")
        check = next((n for n in nodes if n["id"].endswith(suffix)), None)
        if check is not None and check["text"] != value:
            raise SystemExit(f"irl pro: {suffix} holds {check['text']!r}, not {value!r}")

    save, nodes = scroll_until(
        nodes,
        lambda n: re.fullmatch(r"(?i)save", n["text"].strip() or n["desc"].strip()) is not None,
        "Save",
    )
    if save is None:
        raise SystemExit("irl pro: no Save control in the connection form")
    tap(save)
    time.sleep(1)
    nodes = dump("irl pro: saved")
    # The checkbox picks the active connection.
    for n in nodes:
        if n["checkable"]:
            print(f"  checkable {n['class']} at={n['center']} checked={n['checked']}", flush=True)
    title = find_text(nodes, r"^sls-srtla$")
    box = next(
        (
            n
            for n in nodes
            if n["checkable"]
            and not n["checked"]
            and title is not None
            and abs(n["center"][1] - title["center"][1]) < 40
        ),
        None,
    )
    if box is not None:
        print("irl pro: activating the connection", flush=True)
        tap(box)
        nodes = dump("irl pro: activated")

    # Back to the main screen, then look for the start button a few times: the
    # camera preview can keep the main screen busy for a moment.
    start = None
    for attempt in range(3):
        nodes = irl_pro_main_screen(nodes)
        start = broadcast_button(nodes) if in_app(nodes) else None
        if start is not None:
            break
        print(f"irl pro: no broadcast button yet (attempt {attempt + 1}/3)", flush=True)
        if attempt < 2:
            time.sleep(2)
            nodes = dump("irl pro: main screen")
    if start is None:
        raise SystemExit(
            f"irl pro: no broadcast button on the main screen "
            f"(foreground: {foreground_package(nodes) or 'unknown'})"
        )
    print(f"irl pro: tapping {start['id'] or start['class']} at {start['center']}", flush=True)
    tap(start)
    time.sleep(2)
    nodes = dump("irl pro: after the broadcast button")
    for _ in range(2):
        confirm = find_text(nodes, r"(?i)^(start broadcast|start|ok|allow)$")
        if confirm is None:
            break
        print(f"irl pro: confirming {confirm['text'] or confirm['desc']!r}", flush=True)
        tap(confirm)
        time.sleep(3)
        nodes = dump("irl pro: after confirming")
    if not in_app(nodes):
        raise SystemExit(
            f"irl pro: the app is gone after starting the broadcast "
            f"(foreground: {foreground_package(nodes) or 'unknown'})"
        )
    print("irl pro: broadcast started, the server decides whether it arrived", flush=True)


# IRL4YOU Cam (package de.irl4you.cam.net). Its share link is
# irl4youcam://c/ + base64url without padding of the raw-deflated JSON of one
# connection: n name, t target (1 RTMP, 2 SRT, 3 SRTLA), su server URL,
# si stream id, sl latency as an index into the app's list below. Fields left
# out keep the app's defaults (Wi-Fi and mobile data bonded, USB network off).
IRL4YOU_PACKAGE = "de.irl4you.cam"
IRL4YOU_TARGETS = {"srt": 2, "srtla": 3}
IRL4YOU_LATENCIES = (120, 250, 500, 1000, 2000, 4000, 6000)
# The app's latency menu starts at the third entry (500 ms).
IRL4YOU_LATENCY_MIN_INDEX = 2
# The import dialog's title ("Add connection sls-srtla?").
IRL4YOU_IMPORT_DIALOG = r"(?i)add connection"
IRL4YOU_START = r"(?i)^start\s*/\s*stop$"
IRL4YOU_FLIP = r"(?i)^switch camera"


def irl4you_link(transport, host, port, key, latency_ms=None):
    """The app's share link for one connection to this server.

    The latency also goes into the URL (?latency=): the app takes it from
    there over its menu, which has no entry below 500 ms. The menu index is set
    to the nearest entry so the connection editor shows a sensible value.
    """
    url = f"{transport}://{host}:{port}"
    conn = {"n": "sls-srtla", "t": IRL4YOU_TARGETS[transport], "su": url, "si": key}
    if latency_ms:
        latency = int(latency_ms)
        conn["su"] = f"{url}?latency={latency}"
        index = min(
            range(IRL4YOU_LATENCY_MIN_INDEX, len(IRL4YOU_LATENCIES)),
            key=lambda i: abs(IRL4YOU_LATENCIES[i] - latency),
        )
        conn["sl"] = index
    raw = zlib.compressobj(9, zlib.DEFLATED, -15)
    packed = raw.compress(json.dumps(conn, separators=(",", ":")).encode()) + raw.flush()
    return "irl4youcam://c/" + base64.urlsafe_b64encode(packed).decode().rstrip("=")


def irl4you_parse(link):
    """Decode a share link again (self-test only)."""
    payload = link.split("irl4youcam://c/", 1)[1]
    packed = base64.urlsafe_b64decode(payload + "=" * (-len(payload) % 4))
    return json.loads(zlib.decompress(packed, -15))


def wait_for(pattern, label, timeout=20.0):
    """Dump until a node's text or description matches `pattern`."""
    deadline = time.monotonic() + timeout
    while True:
        nodes = dump(label)
        found = find_text(nodes, pattern)
        if found is not None or time.monotonic() >= deadline:
            return found, nodes
        time.sleep(1.5)


def allow_permissions(nodes, label):
    """Tap system permission prompts away (notifications on API 33+)."""
    for _ in range(3):
        allow = next(
            (n for n in nodes if n["clickable"] and n["text"].strip().lower() == "allow"),
            None,
        )
        if allow is None:
            return nodes
        print(f"{label}: permission prompt, tapping 'Allow'", flush=True)
        tap(allow)
        time.sleep(1.5)
        nodes = dump(f"{label}: after the permission")
    return nodes


IRL4YOU_NO_CAMERA = r"(?i)no suitable camera"


class Irl4youStartError(Exception):
    """irl4you_start() gave up; irl4you() ends the script with it."""


def irl4you_start():
    """Tap Start; on "No suitable camera found (needs 1080p)" switch the app
    to its front camera and tap Start again. Returns the screen after Start.

    The app streams from a rear camera that records 1920x1080 unless it is
    switched to the front one. The emulator's rear camera has no 1920x1080
    size; the cell adds the emulated front camera, which has one. The switch
    is a toggle, so it is tapped only when Start asked for it.
    """
    start, nodes = wait_for(IRL4YOU_START, "irl4you: main screen")
    for camera in ("default", "front"):
        if start is None:
            raise Irl4youStartError(
                f"irl4you: no 'Start / Stop' button "
                f"(foreground: {foreground_package(nodes) or 'unknown'})"
            )
        print(f"irl4you: tapping 'Start / Stop' at {start['center']} ({camera} camera)", flush=True)
        tap(start)
        time.sleep(4)
        nodes = allow_permissions(dump(f"irl4you: after Start ({camera} camera)"), "irl4you")
        if find_text(nodes, IRL4YOU_NO_CAMERA) is None:
            return nodes
        if camera == "front":
            break
        flip = find_text(nodes, IRL4YOU_FLIP)
        if flip is None:
            raise Irl4youStartError("irl4you: no camera records 1080p and there is no 'Switch camera' button")
        print(f"irl4you: switching to the front camera at {flip['center']}", flush=True)
        tap(flip)
        time.sleep(3)
        nodes = dump("irl4you: front camera")
        if find_text(nodes, r"(?i)no front camera") is not None:
            raise Irl4youStartError("irl4you: the app found no front camera")
        start = find_text(nodes, IRL4YOU_START)
    raise Irl4youStartError("irl4you: the app found no camera that records 1080p")


def irl4you():
    """IRL4YOU Cam: import the connection from its share link, then Start.

    The link opens the app with "Add connection sls-srtla?"; OK adds the
    connection and selects it. The round start button carries the content
    description "Start / Stop".
    """
    link = irl4you_link(TRANSPORT, HOST, PORT, KEY, os.environ.get("PROFILE_LATENCY_MS"))
    print(f"irl4you: importing {TRANSPORT}://{HOST}:{PORT} through the share link", flush=True)
    adb("shell", "am", "force-stop", PACKAGE)
    # Start the app first and let it settle: opened cold by the link, the
    # first run recreates its activity right after onCreate, which drops the
    # import dialog (logcat: WindowLeaked in importLink) and the link with it.
    # Sent to the running app, the link arrives through onNewIntent instead.
    adb("shell", "monkey", "-p", PACKAGE, "-c", LAUNCHER, "1")
    time.sleep(8)
    allow_permissions(dump("irl4you: started"), "irl4you")

    ask = None
    for attempt in (1, 2):
        # The link is base64url, so the device shell sees no special characters.
        adb("shell", "am", "start", "-W", "-a", "android.intent.action.VIEW",
            "-d", link, PACKAGE)
        time.sleep(3)
        # The dialogs are looked up again by wait_for; only the prompts go here.
        allow_permissions(dump(f"irl4you: opened the link ({attempt})"), "irl4you")
        ask, nodes = wait_for(IRL4YOU_IMPORT_DIALOG, "irl4you: import dialog", timeout=12)
        if ask is not None:
            break
        print("irl4you: no import dialog, sending the link again", flush=True)
    if ask is None:
        raise SystemExit("irl4you: the app did not offer to add the connection")
    ok = find_text(nodes, r"(?i)^ok$")
    if ok is None:
        raise SystemExit("irl4you: no OK in the import dialog")
    tap(ok)
    time.sleep(2)
    allow_permissions(dump("irl4you: imported"), "irl4you")

    try:
        nodes = irl4you_start()
    except Irl4youStartError as e:
        raise SystemExit(str(e)) from None
    if not in_app(nodes):
        raise SystemExit(
            f"irl4you: the app is gone after Start "
            f"(foreground: {foreground_package(nodes) or 'unknown'})"
        )
    print("irl4you: stream started, the server decides whether it arrived", flush=True)


START_DESC = "Start / Stop"
FLIP_DESC = "Switch camera (front/rear)"


class _FakeUi:
    """Scripted screens, taps and a clock for the self-test: no emulator."""

    def __init__(self, screens):
        self.screens = list(screens)
        self.taps = []
        self.now = 0.0

    def node(self, text="", desc="", clickable=True, kind="android.widget.Button"):
        return {"class": kind, "package": PACKAGE, "id": "",
                "text": text, "desc": desc, "clickable": clickable,
                "focusable": False, "center": (1, 1), "box": (0, 0, 2, 2),
                "checkable": False, "checked": False}

    def dump(self, _label):
        # The last screen stays on display once the script runs out.
        return self.screens.pop(0) if len(self.screens) > 1 else self.screens[0]

    def tap(self, node):
        # The next dump shows what the tap led to.
        self.taps.append(node["text"] or node["desc"])

    def sleep(self, seconds):
        self.now += seconds

    def monotonic(self):
        return self.now


def _with_fake_ui(screens, run):
    """Run `run(ui)` with dump, tap and the clock replaced by a _FakeUi."""
    ui = _FakeUi([])
    ui.screens = [[ui.node(**n) for n in screen] for screen in screens]
    saved = (globals()["dump"], globals()["tap"], time.sleep, time.monotonic)
    globals()["dump"], globals()["tap"] = ui.dump, ui.tap
    time.sleep, time.monotonic = ui.sleep, ui.monotonic
    try:
        return run(ui), ui
    finally:
        globals()["dump"], globals()["tap"], time.sleep, time.monotonic = saved


def test_wait_for_finds_a_dialog_that_appears_late():
    found, ui = _with_fake_ui(
        [[{"text": "Loading"}], [{"text": "Loading"}], [{"text": "Add connection sls-srtla?"}]],
        lambda ui: wait_for(IRL4YOU_IMPORT_DIALOG, "test")[0],
    )
    assert found is not None and found["text"].startswith("Add connection"), found
    assert ui.now < 20, ui.now


def test_wait_for_gives_up_after_its_timeout():
    found, ui = _with_fake_ui(
        [[{"text": "Loading"}]], lambda ui: wait_for(IRL4YOU_IMPORT_DIALOG, "test", timeout=5)[0]
    )
    assert found is None
    assert 5 <= ui.now < 5 + 3, ui.now


def test_allow_permissions_taps_successive_prompts_then_returns_the_app():
    nodes, ui = _with_fake_ui(
        [[{"text": "Allow"}], [{"text": "Allow"}], [{"desc": START_DESC}]],
        lambda ui: allow_permissions(dump("first"), "test"),
    )
    assert ui.taps == ["Allow", "Allow"], ui.taps
    assert find_text(nodes, r"(?i)^start\s*/\s*stop$") is not None, nodes


def test_allow_permissions_ignores_a_label_that_is_not_a_button():
    _, ui = _with_fake_ui(
        [[{"text": "Allow", "clickable": False}]],
        lambda ui: allow_permissions(dump("first"), "test"),
    )
    assert ui.taps == [], ui.taps


def test_allow_permissions_stops_after_three_prompts():
    _, ui = _with_fake_ui(
        [[{"text": "Allow"}]] * 6, lambda ui: allow_permissions(dump("first"), "test")
    )
    assert ui.taps == ["Allow"] * 3, ui.taps


MAIN_SCREEN = [{"desc": FLIP_DESC}, {"desc": START_DESC}]
NO_CAMERA = [{"text": "No suitable camera found (needs 1080p)", "clickable": False}]


def test_irl4you_start_keeps_a_camera_that_works():
    _, ui = _with_fake_ui([MAIN_SCREEN, MAIN_SCREEN], lambda ui: irl4you_start())
    assert ui.taps == [START_DESC], ui.taps


def test_irl4you_start_switches_to_the_front_camera_when_asked():
    _, ui = _with_fake_ui(
        [MAIN_SCREEN, MAIN_SCREEN + NO_CAMERA, MAIN_SCREEN, MAIN_SCREEN],
        lambda ui: irl4you_start(),
    )
    assert ui.taps == [START_DESC, FLIP_DESC, START_DESC], ui.taps


def _irl4you_start_fails(screens, message):
    try:
        _with_fake_ui(screens, lambda ui: irl4you_start())
    except Irl4youStartError as e:
        assert message in str(e), e
    else:
        raise AssertionError(f"irl4you_start did not fail with {message!r}")


def test_irl4you_start_fails_without_a_front_camera():
    no_front = [{"text": "No front camera found", "clickable": False}]
    _irl4you_start_fails(
        [MAIN_SCREEN, MAIN_SCREEN + NO_CAMERA, MAIN_SCREEN + no_front], "no front camera"
    )


def test_irl4you_start_fails_when_the_front_camera_does_not_fit_either():
    _irl4you_start_fails(
        [MAIN_SCREEN, MAIN_SCREEN + NO_CAMERA, MAIN_SCREEN, MAIN_SCREEN + NO_CAMERA],
        "no camera that records 1080p",
    )


def test_read_ui_dumps_again_after_an_empty_dump():
    xml = '<hierarchy><node bounds="[0,0][2,2]" text="Start" /></hierarchy>'
    answers = ["", "<hierarchy", xml]
    saved = time.sleep
    time.sleep = lambda _s: None
    try:
        got, nodes = read_ui(lambda: answers.pop(0))
    finally:
        time.sleep = saved
    assert got == xml and nodes[0]["text"] == "Start", nodes
    assert answers == []


def test_read_ui_gives_up_after_its_attempts():
    calls = []
    saved = time.sleep
    time.sleep = lambda _s: None
    try:
        read_ui(lambda: calls.append(1) or "", attempts=3)
    except UiDumpError as e:
        assert "cannot parse the UI dump" in str(e), e
    else:
        raise AssertionError("an always empty dump was accepted")
    finally:
        time.sleep = saved
    assert len(calls) == 3, calls


def test_irlwhatever_v2_link_matches_public_builder():
    expected = {
        "destination": "srtla://10.0.2.2:5000?streamid=live_test",
        "connectionName": "sls-srtla",
        "srtLatency": 200,
    }
    for transport in ("srtla", "srt"):
        link = irlwhatever_link(transport, "10.0.2.2", "5000", "live_test", "200")
        assert re.fullmatch(r"irlwhatever://import/[A-Za-z0-9_-]+", link), link
        payload = link.rsplit("/", 1)[1]
        decoded = json.loads(base64.urlsafe_b64decode(payload + "=" * (-len(payload) % 4)))
        expected["destination"] = f"{transport}://10.0.2.2:5000?streamid=live_test"
        assert decoded == expected, decoded


def test_irlwhatever_v2_setup_chooses_relay_not_camera_help():
    relay = "Use a relay or obs. Paste a link to connect."
    setup = [
        {"text": "SETUP", "clickable": False},
        {"text": "SKIP SETUP"},
        {"text": "JUST TRY THE CAMERA"},
        {"text": "Tap ADD ONE in preview to return.", "clickable": False},
        {"desc": relay},
    ]
    not_ready = [{"desc": "Go live, not set up yet"}]
    field = [{"text": "Paste link", "kind": "android.widget.EditText"}]
    ready = [{"desc": "Go live"}]
    link = irlwhatever_link("srtla", "10.0.2.2", "5000", "live_test")
    filled = []

    def drive(ui):
        # The real logs show this misleading help sentence, which must not
        # be treated like the Connection chip.
        nodes = dump("setup")
        assert open_connection(nodes) is nodes
        assert irlwhatever_live_control([ui.node(**not_ready[0])]) is None
        saved = globals()["fill"], globals()["adb"]
        globals()["fill"] = lambda node, value, clear=False: filled.append((value, clear))
        globals()["adb"] = lambda *args: ""
        try:
            return irlwhatever_v2_setup(nodes, link)
        finally:
            globals()["fill"], globals()["adb"] = saved

    nodes, ui = _with_fake_ui(
        [setup, [{"text": "Paste link"}], field,
         [{"text": "SKIP SETUP"}, {"text": "Import"}],
         [{"text": "SKIP SETUP"}, {"text": "Continue"}], ready],
        drive,
    )
    assert filled == [(link, True)], filled
    assert ui.taps == [relay, "Paste link", "Import", "Continue"], ui.taps
    assert irlwhatever_live_control(nodes) is not None, nodes


def self_test():
    test_irlwhatever_v2_link_matches_public_builder()
    test_irlwhatever_v2_setup_chooses_relay_not_camera_help()
    test_read_ui_dumps_again_after_an_empty_dump()
    test_read_ui_gives_up_after_its_attempts()
    test_wait_for_finds_a_dialog_that_appears_late()
    test_wait_for_gives_up_after_its_timeout()
    test_allow_permissions_taps_successive_prompts_then_returns_the_app()
    test_allow_permissions_ignores_a_label_that_is_not_a_button()
    test_allow_permissions_stops_after_three_prompts()
    test_irl4you_start_keeps_a_camera_that_works()
    test_irl4you_start_switches_to_the_front_camera_when_asked()
    test_irl4you_start_fails_without_a_front_camera()
    test_irl4you_start_fails_when_the_front_camera_does_not_fit_either()
    for transport in ("srtla", "srt"):
        link = irl4you_link(transport, "10.0.2.2", "5000", "live_test", "200")
        assert re.fullmatch(r"irl4youcam://c/[A-Za-z0-9_-]+", link), link
        conn = irl4you_parse(link)
        assert conn["t"] == IRL4YOU_TARGETS[transport], conn
        assert conn["su"] == f"{transport}://10.0.2.2:5000?latency=200", conn
        assert conn["si"] == "live_test", conn
        # 200 ms is below the menu: its first entry, 500 ms.
        assert conn["sl"] == IRL4YOU_LATENCY_MIN_INDEX, conn
    assert irl4you_parse(irl4you_link("srtla", "h", "1", "k", "2000"))["sl"] == 4
    plain = irl4you_parse(irl4you_link("srtla", "h", "1", "k"))
    assert plain["su"] == "srtla://h:1" and "sl" not in plain, plain
    print("android-app-stream: self-test passed")


def go_live(nodes):
    # Walk back to the main screen, where "Go live" is.
    for _ in range(6):
        # A missed tap during onboarding can leave the setup wizard open behind
        # the saved connection; the connection is kept, the wizard is skipped.
        wizard = skip_setup(nodes)
        if wizard is not None:
            print("setup wizard: tapping 'SKIP SETUP'", flush=True)
            tap(wizard)
            time.sleep(1)
            nodes = dump("after skipping the setup wizard")
            continue
        save = next((n for n in nodes if n["text"].strip().upper() == "SAVE"), None)
        if save is not None:
            print("saving the connection", flush=True)
            tap(save)
            time.sleep(1)
            nodes = dump("after saving")
            continue
        live = next(
            (n for n in nodes if re.search(r"(?i)go live", n["text"] + " " + n["desc"])
                and "not set up" not in (n["text"] + " " + n["desc"]).lower()),
            None,
        )
        if live is not None:
            print(f"going live: tapping {live['text'] or live['desc']!r}", flush=True)
            tap(live)
            time.sleep(3)
            nodes = dump("after going live")
            # The first go-live asks for notification permission.
            for _ in range(3):
                # The button, not the dialog's text label above it.
                allow = next(
                    (
                        n
                        for n in nodes
                        if n["clickable"] and n["text"].strip().lower() == "allow"
                    ),
                    None,
                )
                if allow is None:
                    allow = next(
                        (
                            n
                            for n in nodes
                            if n["text"].strip().lower().startswith("allow")
                        ),
                        None,
                    )
                if allow is None:
                    break
                print(f"permission: tapping {allow['text']!r}", flush=True)
                tap(allow)
                time.sleep(2)
                nodes = dump("after the permission")
            # A last confirmation: "Start streaming?"
            for _ in range(2):
                start = next(
                    (
                        n
                        for n in nodes
                        if re.match(r"(?i)^start streaming$", n["text"].strip())
                    ),
                    None,
                )
                if start is None:
                    break
                print(f"confirming: tapping {start['text']!r}", flush=True)
                tap(start)
                time.sleep(3)
                nodes = dump("after confirming")
            return
        back = next((n for n in nodes if n["desc"].strip().lower() == "back"), None)
        if back is None:
            break
        tap(back)
        time.sleep(1)
        nodes = dump("after the back arrow")
    raise SystemExit("no go-live control found")



def main():
    # IRL4YOU Cam takes its connection from a link; it has its own path.
    if PACKAGE.startswith(IRL4YOU_PACKAGE):
        irl4you()
        return

    adb("shell", "am", "force-stop", PACKAGE)
    adb("shell", "monkey", "-p", PACKAGE, "-c", LAUNCHER, "1")
    time.sleep(6)

    nodes = dump("home")
    # First-run onboarding: permissions are already granted with pm grant, so
    # the app only needs its intro screens dismissed.
    for _ in range(8):
        # Stop as soon as the real form is visible: a "Continue" there would
        # submit it empty.
        if any(is_field(n) for n in nodes):
            break
        # "Skip setup" wins over "Continue": both can be on screen, and
        # Continue would walk into the setup wizard instead of the main screen.
        step = skip_setup(nodes) or next(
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
        if PACKAGE.startswith(IRLWHATEVER_V2_PACKAGE) and irlwhatever_action(nodes, IRLWHATEVER_RELAY):
            link = irlwhatever_link(TRANSPORT, HOST, PORT, KEY, os.environ.get("PROFILE_LATENCY_MS"))
            nodes = irlwhatever_v2_setup(nodes, link)
            go_live(nodes)
            return

    # A main screen without fields: open the settings entry by its resource id
    # or label (IRL Pro exposes app.irlpro.android:id/srtla).
    for _ in range(3):
        if any(is_field(n) for n in nodes):
            break
        target = next(
            (
                n
                for n in nodes
                if n["clickable"] and SETTINGS_WORDS.search(n["id"] + " " + n["text"] + " " + n["desc"])
            ),
            None,
        )
        if target is None:
            break
        print(f"opening {target['id'] or target['text'] or target['desc']!r}", flush=True)
        tap(target)
        time.sleep(1)
        nodes = dump("opened")

    # IRL Pro's settings are a preference list; it has its own path.
    if find_text(nodes, r"(?i)^connections$") is not None and not any(is_field(n) for n in nodes):
        irl_pro(nodes)
        return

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
    # server speaks for; "SRT Live Server" is the plain SRT relay it replaces.
    software = next((n for n in nodes if n["text"].strip().lower() == SOFTWARE), None)
    if software is not None:
        print(f"relay software: tapping {software['text']!r}", flush=True)
        tap(software)
        time.sleep(1)
        nodes = dump("after choosing the relay software")

    protocol = next((n for n in nodes if n["text"].strip().upper() == PROTOCOL), None)
    if protocol is not None:
        tap(protocol)
        time.sleep(1)
        nodes = dump(f"after selecting {PROTOCOL}")

    for value, label in ((HOST, "server"),):
        _, nodes = fill_next(nodes, value, label)

    # The port field is last and may already show a default, so it is set
    # explicitly instead of filled only when empty.
    port_field = next((n for n in reversed(nodes) if is_field(n)), None)
    if port_field is not None:
        fill(port_field, PORT, clear=True)
        nodes = dump("after filling the port")

    # The connection form is only reached when a server field existed. Without
    # it, Back would close the app instead of a form.
    reached_form = any(is_field(n) for n in nodes)
    if not reached_form:
        print("the connection form was not reached; leaving the app open", flush=True)
        return

    time.sleep(1)
    nodes = dump("keyboard closed")

    _, nodes = fill_next(nodes, KEY, "stream key")

    # Leaving the form asks whether to keep the connection, sometimes only
    # after another back arrow, so the dialog is handled in the loop.
    adb("shell", "input", "keyevent", "KEYCODE_BACK")
    time.sleep(1)
    nodes = dump("leaving the form")

    go_live(nodes)

if __name__ == "__main__":
    if PACKAGE == "self-test":
        self_test()
    else:
        main()
