#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
# SPDX-FileCopyrightText: 2026 Alexander Wagner
"""Apply the source patches the pinned Moblin needs on the runner's Swift.

Every patch is a literal replacement: the Moblin commit is pinned, so the text
is stable. A patch that no longer matches fails the job instead of being
skipped silently.

Usage: patch-moblin-source.py <Moblin checkout>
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
    # Swift 6 sees Double and CGFloat in one min/max expression.
    (
        "Moblin/VideoEffects/ShapeEffect.swift",
        "max(min(max(borderWidth.rounded(), 1), ((min(size.height, size.width) - 1) / 2).rounded(.down)), 0)",
        "max(min(max(CGFloat(borderWidth).rounded(), 1), ((min(size.height, size.width) - 1) / 2).rounded(.down)), 0)",
    ),
]


def main(root: str) -> int:
    for rel, old, new in PATCHES:
        path = os.path.join(root, rel)
        with open(path, encoding="utf-8") as f:
            text = f.read()
        if old not in text:
            print(f"{path}: the expected text is gone; update the patch", file=sys.stderr)
            return 1
        with open(path, "w", encoding="utf-8") as f:
            f.write(text.replace(old, new, 1))
        print(f"{path}: patched")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1]))
