#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
# SPDX-FileCopyrightText: 2026 Alexander Wagner
"""Apply the source patches the pinned Moblin needs on the runner's Swift.

Every patch is a literal replacement: the Moblin commit is pinned, so the text
is stable. A patch that no longer matches fails the job instead of being
skipped silently.

Usage: patch-moblin-source.py [--skip-missing] <Moblin checkout>

--skip-missing is for Moblin's moving main branch: a patch whose text is gone
(upstream fixed or rewrote that code) is reported and skipped. The build that
follows decides whether anything is still broken.
"""

import os
import sys

SCENE_EDITOR = "Moblin/View/ControlBar/QuickButton/SceneEditor/SceneEditorView.swift"
WEBSOCKET = "Moblin/Various/Network/WebSocketClient.swift"

PATCHES = [
    # The type checker cannot handle the chained expression in reasonable time.
    (
        SCENE_EDITOR,
        """        return outlines
            .enumerated()
            .map { index, outline in
                (outline, hitRect(outline), labelRows[outline.id]?.row ?? outlines.count - index)
            }
            .filter { $0.1.contains(location) }""",
        """        let labeled: [(WidgetOutline, CGRect, Int)] = outlines
            .enumerated()
            .map { index, outline in
                (outline, hitRect(outline), labelRows[outline.id]?.row ?? outlines.count - index)
            }
        return labeled
            .filter { $0.1.contains(location) }""",
    ),
    # Implicit self inside escaping closures is an error in Swift 6 mode.
    (
        WEBSOCKET,
        "handleStateUpdate(connection, state)",
        "self.handleStateUpdate(connection, state)",
    ),
    (
        WEBSOCKET,
        "handleViabilityUpdate(connection, isViable)",
        "self.handleViabilityUpdate(connection, isViable)",
    ),
    (
        WEBSOCKET,
        "handleMessage(connection, data, context, error)",
        "self.handleMessage(connection, data, context, error)",
    ),
    (
        WEBSOCKET,
        "handleSendError(connection, error)",
        "self.handleSendError(connection, error)",
    ),
    (
        WEBSOCKET,
        "                pongReceived = true",
        "                self.pongReceived = true",
    ),
    # Test build only: the simulator has no camera, so with the default "Back"
    # scene Moblin connects but sends no media. Camera "None" is a buffered
    # source; Moblin's frame timer then encodes black frames, so real video
    # flows. Only the image source changes, not the streaming code under test.
    (
        "Moblin/Various/Settings/Settings.swift",
        """    #else
    var scene = SettingsScene(name: String(localized: "Back"))
    scene.videoSource.cameraPosition = defaultBackCameraPosition""",
        """    #else
    #if targetEnvironment(simulator)
    let simulatorScene = SettingsScene(name: String(localized: "Back"))
    simulatorScene.videoSource.cameraPosition = .none
    database.scenes.append(simulatorScene)
    return
    #endif
    var scene = SettingsScene(name: String(localized: "Back"))
    scene.videoSource.cameraPosition = defaultBackCameraPosition""",
    ),
    # Swift 6 sees Double and CGFloat in one min/max expression.
    (
        "Moblin/VideoEffects/ShapeEffect.swift",
        "max(min(max(borderWidth.rounded(), 1), ((min(size.height, size.width) - 1) / 2).rounded(.down)), 0)",
        "max(min(max(CGFloat(borderWidth).rounded(), 1), ((min(size.height, size.width) - 1) / 2).rounded(.down)), 0)",
    ),
]


def main(root: str, skip_missing: bool = False) -> int:
    for rel, old, new in PATCHES:
        path = os.path.join(root, rel)
        text = ""
        if os.path.exists(path):
            with open(path, encoding="utf-8") as f:
                text = f.read()
        if skip_missing and new in text:
            print(f"{path}: already fixed upstream, skipped")
            continue
        if old not in text:
            if skip_missing:
                print(f"{path}: patch no longer applies, skipped")
                continue
            print(f"{path}: the expected text is gone; update the patch", file=sys.stderr)
            return 1
        with open(path, "w", encoding="utf-8") as f:
            f.write(text.replace(old, new, 1))
        print(f"{path}: patched")
    return 0


if __name__ == "__main__":
    args = sys.argv[1:]
    skip = "--skip-missing" in args
    args = [a for a in args if a != "--skip-missing"]
    if len(args) != 1:
        print(__doc__, file=sys.stderr)
        raise SystemExit(2)
    raise SystemExit(main(args[0], skip))
