#!/usr/bin/env python3
"""Patch the VRMKit checkout Moblin resolves so it builds with a newer Swift.

Three upstream problems, all in VRMKit at the revision Moblin pins:

1. ``Optional.map`` is ambiguous with SwiftUI's ``Gesture.map`` in
   ``GLTFSceneBuilder.swift``.
2. ``GLTFEntityLoader.defaultShaders`` is main-actor isolated, but it is used as
   a default argument in nonisolated contexts. The test build uses no shaders.
3. The compound SIMD expression in ``GLTFAssetReader.restBounds`` exceeds the
   Swift type checker's time budget. Rewrite it as an explicit loop with
   intermediate values.

Moblin and VRMKit are pinned, so the exact lines are stable. The script fails
when the ``Optional.map`` line is gone instead of patching blind.

The checkout argument must be a relative path inside the current working
directory; absolute paths and ``..`` segments are rejected before any file is
read or written.
"""

from pathlib import Path
import sys

SCENE = "Sources/VRMRealityKit/Loading/GLTFSceneBuilder.swift"
SKELETON_OLD = [
    "let skeleton = try mesh.skinIndex.map { try skeleton(withSkinIndex: $0) }",
    "let skeleton = try mesh.skinIndex.map { try self.skeleton(withSkinIndex: $0) }",
]
SKELETON_NEW = """let skeleton: MeshResource.Skeleton?
        if let skinIndex = mesh.skinIndex {
            skeleton = try self.skeleton(withSkinIndex: skinIndex)
        } else {
            skeleton = nil
        }"""

SHADERS_OLD = "[any GLTFMaterialShader] = GLTFEntityLoader.defaultShaders"
SHADERS_NEW = "[any GLTFMaterialShader] = []"

READER = "Sources/VRMKitRuntime/GLTFAssetReader.swift"

REST_BOUNDS_OLD = """        return GLTFBounds(enclosing: positions.indices.lazy.map { index in
            let weights = influences.weights[index]
            // The deformation leaves a vertex no joint drives where it was authored.
            guard weights.sum() > 0 else { return positions[index] }
            let joints = influences.joints[index]
            let position = SIMD4(positions[index], 1)
            let rested = jointMatrices[Int(joints.x)] * position * weights.x
                + jointMatrices[Int(joints.y)] * position * weights.y
                + jointMatrices[Int(joints.z)] * position * weights.z
                + jointMatrices[Int(joints.w)] * position * weights.w
            return SIMD3(rested.x, rested.y, rested.z)
        })"""

REST_BOUNDS_NEW = """        var bounds: [SIMD3<Float>] = []
        bounds.reserveCapacity(positions.count)
        for index in positions.indices {
            let weights = influences.weights[index]
            // The deformation leaves a vertex no joint drives where it was authored.
            guard weights.sum() > 0 else {
                bounds.append(positions[index])
                continue
            }
            let joints = influences.joints[index]
            let position: SIMD4<Float> = SIMD4(positions[index], 1)
            let wx = weights.x
            let wy = weights.y
            let wz = weights.z
            let ww = weights.w
            var rested = jointMatrices[Int(joints.x)] * position * wx
            rested += jointMatrices[Int(joints.y)] * position * wy
            rested += jointMatrices[Int(joints.z)] * position * wz
            rested += jointMatrices[Int(joints.w)] * position * ww
            bounds.append(SIMD3<Float>(rested.x, rested.y, rested.z))
        }
        return GLTFBounds(enclosing: bounds)"""


def safe_root(argument: str) -> Path:
    """Resolve a relative checkout path and keep it inside the working tree."""
    relative = Path(argument)
    if relative.is_absolute() or ".." in relative.parts:
        raise ValueError("the checkout path must be relative and must not contain '..'")
    base = Path.cwd().resolve()
    root = (base / relative).resolve()
    if not root.is_relative_to(base):
        raise ValueError(f"the checkout path must stay inside {base}")
    if not root.is_dir():
        raise ValueError(f"{argument}: not a directory")
    return root


def target_path(root: Path, relative: str) -> Path:
    """Return a file path under root, refusing a resolved escape."""
    path = (root / relative).resolve()
    if not path.is_relative_to(root):
        raise ValueError(f"{relative}: escapes the checkout root")
    return path


def replace(path: Path, pairs) -> int:
    """Apply every matching pair; return the number of pairs that matched."""
    text = path.read_text(encoding="utf-8")
    original = text
    hits = 0
    for old, new in pairs:
        if old in text:
            text = text.replace(old, new)
            hits += 1
    if text != original:
        path.write_text(text, encoding="utf-8")
    return hits


def patch_scene(root: Path, skip_missing: bool) -> bool:
    scene = target_path(root, SCENE)
    if not scene.exists():
        if not skip_missing:
            print(f"{scene}: not found", file=sys.stderr)
            return False
        print(f"{scene}: not found, Optional.map patch skipped")
    elif replace(scene, [(old, SKELETON_NEW) for old in SKELETON_OLD]):
        print(f"{scene}: Optional.map disambiguated")
    elif skip_missing:
        print(f"{scene}: Optional.map patch no longer applies, skipped")
    else:
        print(f"{scene}: the expected line is gone; update the patch", file=sys.stderr)
        return False
    return True


def patch_shaders(root: Path) -> int:
    hits = 0
    swift_root = target_path(root, "Sources/VRMRealityKit")
    for path in swift_root.rglob("*.swift"):
        resolved = path.resolve()
        if resolved.is_relative_to(root):
            hits += replace(resolved, [(SHADERS_OLD, SHADERS_NEW)])
    return hits


def patch_reader(root: Path, skip_missing: bool) -> bool:
    reader = target_path(root, READER)
    if not reader.exists():
        if not skip_missing:
            print(f"{reader}: not found", file=sys.stderr)
            return False
        print(f"{reader}: not found, rest bounds patch skipped")
        return True
    text = reader.read_text(encoding="utf-8")
    if REST_BOUNDS_NEW in text:
        print(f"{reader}: rest bounds already simplified, skipped")
    elif REST_BOUNDS_OLD in text:
        replace(reader, [(REST_BOUNDS_OLD, REST_BOUNDS_NEW)])
        print(f"{reader}: rest bounds expression simplified for the type checker")
    elif skip_missing:
        print(f"{reader}: rest bounds patch no longer applies, skipped")
    else:
        print(
            f"{reader}: the expected rest bounds expression is gone; update the patch",
            file=sys.stderr,
        )
        return False
    return True


def main(argument: str, skip_missing: bool = False) -> int:
    try:
        root = safe_root(argument)
        if not patch_scene(root, skip_missing):
            return 1
        shaders = patch_shaders(root)
        print(f"{shaders} file(s): default shaders replaced for the test build")
        if not patch_reader(root, skip_missing):
            return 1
    except (OSError, ValueError) as error:
        print(error, file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    args = sys.argv[1:]
    skip = "--skip-missing" in args
    args = [a for a in args if a != "--skip-missing"]
    if len(args) != 1:
        print(__doc__, file=sys.stderr)
        raise SystemExit(2)
    raise SystemExit(main(args[0], skip))
