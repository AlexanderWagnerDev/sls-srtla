#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
# SPDX-FileCopyrightText: 2026 Alexander Wagner
"""Break up the expression Swift cannot type-check in reasonable time.

``SceneEditorView.outlines(at:)`` chains map/filter/sorted/map over an
enumerated collection. The pinned Moblin plus the runner's Swift hits the
type-check timeout there. Naming the intermediate array fixes it without
changing behaviour.
"""

import sys

OLD = """        return outlines
            .enumerated()
            .map { index, outline in
                (outline, hitRect(outline), labelRows[outline.id]?.row ?? outlines.count - index)
            }
            .filter { $0.1.contains(location) }"""
NEW = """        let labeled: [(WidgetOutline, CGRect, Int)] = outlines
            .enumerated()
            .map { index, outline in
                (outline, hitRect(outline), labelRows[outline.id]?.row ?? outlines.count - index)
            }
        return labeled
            .filter { $0.1.contains(location) }"""


def main(path: str) -> int:
    with open(path, encoding="utf-8") as f:
        text = f.read()
    if OLD not in text:
        print(f"{path}: the expected expression is gone; update the patch", file=sys.stderr)
        return 1
    with open(path, "w", encoding="utf-8") as f:
        f.write(text.replace(OLD, NEW, 1))
    print(f"{path}: the expression is split")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1]))
