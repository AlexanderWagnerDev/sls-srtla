#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
# SPDX-FileCopyrightText: 2026 Alexander Wagner
"""Disambiguate ``Optional.map`` in the VRMKit checkout Moblin resolves.

Newer Swift toolchains also see SwiftUI's ``Gesture.map`` on an ``Optional``,
so ``mesh.skinIndex.map { try skeleton(...) }`` stops compiling. Rewrite it as
a plain ``if let``. Moblin and VRMKit are pinned, so the exact line is stable;
when it is gone the script fails instead of patching blind.
"""

import sys

OLD_VARIANTS = [
    "let skeleton = try mesh.skinIndex.map { try skeleton(withSkinIndex: $0) }",
    "let skeleton = try mesh.skinIndex.map { try self.skeleton(withSkinIndex: $0) }",
]
NEW = """let skeleton: MeshResource.Skeleton?
        if let skinIndex = mesh.skinIndex {
            skeleton = try self.skeleton(withSkinIndex: skinIndex)
        } else {
            skeleton = nil
        }"""


def main(path: str) -> int:
    with open(path, encoding="utf-8") as f:
        text = f.read()
    for old in OLD_VARIANTS:
        if old in text:
            with open(path, "w", encoding="utf-8") as f:
                f.write(text.replace(old, NEW, 1))
            print(f"{path}: Optional.map disambiguated")
            return 0
    print(f"{path}: the expected line is gone; update the patch", file=sys.stderr)
    return 1


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1]))
