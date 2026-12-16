#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
# SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
"""Check that a release tag matches the tree, and extract its release notes.

The rules are the ones in VERSIONING.md:

  - The tag is vMAJOR.MINOR.PATCH, optionally with -alpha.N, -beta.N or -rc.N.
    No leading zeros, no build metadata.
  - The version in [workspace.package] of Cargo.toml equals the tag without
    the leading "v". Every workspace member inherits it (version.workspace).
  - Cargo.lock lists every workspace member at that version, so a release
    build with --locked does not rewrite the lock file.
  - CHANGELOG.md has a section "## [VERSION] - YYYY-MM-DD" with content.

Usage:
  release-check.py --tag v0.1.0 [--notes release-notes.md] [--root DIR]
  release-check.py --self-test

Writes version=, tag= and prerelease= to $GITHUB_OUTPUT when it is set.
Exit status 0 when every rule holds, 1 when one fails, 2 on a usage error.
"""
import argparse
import os
import re
import sys
import tempfile
import tomllib

TAG_RE = re.compile(
    r"^v(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)"
    r"(?:-(alpha|beta|rc)\.(0|[1-9]\d*))?"
)
DATE_RE = re.compile(r"\d{4}-\d{2}-\d{2}")
CARGO_TOML = "Cargo.toml"


class CheckError(Exception):
    pass


def parse_tag(tag):
    """Return (version, prerelease) for a valid tag, raise CheckError otherwise."""
    m = TAG_RE.fullmatch(tag)
    if not m:
        raise CheckError(
            f"tag '{tag}' is not vMAJOR.MINOR.PATCH[-alpha.N|-beta.N|-rc.N]"
        )
    return tag[1:], m.group(4) is not None


def workspace_version(cargo_toml):
    """The version in [workspace.package] of the root Cargo.toml."""
    doc = tomllib.loads(cargo_toml)
    try:
        return doc["workspace"]["package"]["version"]
    except KeyError:
        raise CheckError("Cargo.toml has no [workspace.package] version") from None


def member_names(root, cargo_toml):
    """Package names of the workspace members; each must inherit the version."""
    doc = tomllib.loads(cargo_toml)
    names = []
    root = os.path.realpath(root)
    for member in doc.get("workspace", {}).get("members", []):
        member_dir = os.path.realpath(os.path.join(root, member))
        try:
            inside = os.path.commonpath([root, member_dir]) == root
        except ValueError:  # different drives on Windows
            inside = False
        if not inside:
            raise CheckError(f"workspace member '{member}' points outside {root}")
        path = os.path.join(member_dir, CARGO_TOML)
        with open(path, "rb") as f:
            pkg = tomllib.load(f).get("package", {})
        version = pkg.get("version")
        if version != {"workspace": True}:
            raise CheckError(
                f"{member}/Cargo.toml must use version.workspace = true, has {version!r}"
            )
        names.append(pkg["name"])
    return names


def check_lock(cargo_lock, names, version):
    """Every workspace member is in Cargo.lock at the release version."""
    doc = tomllib.loads(cargo_lock)
    found = {}
    for pkg in doc.get("package", []):
        # Workspace members have no `source`; a crates.io package of the same
        # name would have one and is not ours.
        if pkg.get("name") in names and "source" not in pkg:
            found[pkg["name"]] = pkg.get("version")
    for name in names:
        if name not in found:
            raise CheckError(f"Cargo.lock has no entry for workspace member '{name}'")
        if found[name] != version:
            raise CheckError(
                f"Cargo.lock has {name} {found[name]}, expected {version}: "
                "run `cargo update --workspace` and commit Cargo.lock"
            )


def changelog_section(changelog, version):
    """The body of '## [version] - YYYY-MM-DD', without the heading."""
    lines = changelog.splitlines()
    heading = f"## [{version}]"
    start = None
    for i, line in enumerate(lines):
        if line == heading or line.startswith(heading + " "):
            rest = line[len(heading):].strip()
            if not rest.startswith("- ") or not DATE_RE.fullmatch(rest[2:].strip()):
                raise CheckError(
                    f"CHANGELOG.md heading '{line}' needs a date: "
                    f"'{heading} - YYYY-MM-DD'"
                )
            start = i + 1
            break
    if start is None:
        raise CheckError(f"CHANGELOG.md has no section '{heading} - YYYY-MM-DD'")
    body = []
    for line in lines[start:]:
        # The next version, or the link references at the bottom, end the section.
        if line.startswith("## ") or re.match(r"^\[[^\]]+\]:\s", line):
            break
        body.append(line)
    text = "\n".join(body).strip()
    if not text:
        raise CheckError(f"CHANGELOG.md section for {version} is empty")
    return text + "\n"


def check(root, tag):
    """Run every rule; return (version, prerelease, notes)."""
    version, prerelease = parse_tag(tag)
    with open(os.path.join(root, CARGO_TOML), encoding="utf-8") as f:
        cargo_toml = f.read()
    cargo_version = workspace_version(cargo_toml)
    if cargo_version != version:
        raise CheckError(
            f"tag {tag} does not match Cargo.toml [workspace.package] version {cargo_version}"
        )
    names = member_names(root, cargo_toml)
    with open(os.path.join(root, "Cargo.lock"), encoding="utf-8") as f:
        check_lock(f.read(), names, version)
    with open(os.path.join(root, "CHANGELOG.md"), encoding="utf-8") as f:
        notes = changelog_section(f.read(), version)
    return version, prerelease, notes


def self_test():
    def expect_error(fn, *args, contains):
        try:
            fn(*args)
        except CheckError as e:
            assert contains in str(e), (contains, str(e))
            return
        raise AssertionError(f"{fn.__name__}{args!r} did not fail")

    # Tag format.
    assert parse_tag("v0.1.0") == ("0.1.0", False)
    assert parse_tag("v1.20.3") == ("1.20.3", False)
    assert parse_tag("v1.0.0-rc.1") == ("1.0.0-rc.1", True)
    assert parse_tag("v2.0.0-alpha.0") == ("2.0.0-alpha.0", True)
    for bad in ["0.1.0", "v0.1", "v01.0.0", "v0.1.0-rc", "v0.1.0-rc1",
                "v0.1.0+build.5", "v0.1.0-pre.1", "v0.1.0\n"]:
        expect_error(parse_tag, bad, contains="is not vMAJOR")

    # Changelog extraction.
    log = (
        "# Changelog\n\n## [Unreleased]\n\n- next thing\n\n"
        "## [0.2.0] - 2027-01-02\n\n### Fixed\n\n- a bug\n\n"
        "## [0.1.0] - 2026-12-01\n\n- first\n\n"
        "[Unreleased]: https://example.invalid/compare/v0.2.0...HEAD\n"
        "[0.2.0]: https://example.invalid/compare/v0.1.0...v0.2.0\n"
    )
    assert changelog_section(log, "0.2.0") == "### Fixed\n\n- a bug\n"
    # The last section stops at the link references.
    assert changelog_section(log, "0.1.0") == "- first\n"
    expect_error(changelog_section, log, "0.3.0", contains="has no section")
    # A prefix of another version must not match ([0.1.0] vs [0.1.0-rc.1]).
    expect_error(changelog_section, log, "0.1", contains="has no section")
    expect_error(changelog_section, "## [0.1.0]\n\n- x\n", "0.1.0", contains="needs a date")
    expect_error(changelog_section, "## [0.1.0] - 2026-12-01\n\n## [0.0.9] - 2026-11-01\n",
                 "0.1.0", contains="is empty")

    # The whole check on a temporary tree.
    with tempfile.TemporaryDirectory() as root:
        os.makedirs(os.path.join(root, "crates", "a"))

        def write(rel, text):
            with open(os.path.join(root, rel), "w", encoding="utf-8") as f:
                f.write(text)

        write(CARGO_TOML, '[workspace]\nmembers = ["crates/a"]\n'
                            '[workspace.package]\nversion = "0.2.0"\n')
        write("crates/a/Cargo.toml", '[package]\nname = "a"\nversion.workspace = true\n')
        write("Cargo.lock", 'version = 4\n[[package]]\nname = "a"\nversion = "0.2.0"\n'
                            '[[package]]\nname = "libc"\nversion = "0.2.1"\n'
                            'source = "registry+https://github.com/rust-lang/crates.io-index"\n')
        write("CHANGELOG.md", log)
        assert check(root, "v0.2.0") == ("0.2.0", False, "### Fixed\n\n- a bug\n")
        expect_error(check, root, "v0.1.0", contains="does not match Cargo.toml")

        write("Cargo.lock", 'version = 4\n[[package]]\nname = "a"\nversion = "0.1.0"\n')
        expect_error(check, root, "v0.2.0", contains="Cargo.lock has a 0.1.0")

        write("crates/a/Cargo.toml", '[package]\nname = "a"\nversion = "0.2.0"\n')
        expect_error(check, root, "v0.2.0", contains="version.workspace = true")

    # A workspace member may not point outside the repository.
    with tempfile.TemporaryDirectory() as parent:
        root = os.path.join(parent, "repo")
        os.makedirs(root)
        os.makedirs(os.path.join(parent, "outside"))
        expect_error(
            member_names, root, '[workspace]\nmembers = ["../outside"]\n',
            contains="points outside",
        )

    print("release-check: self-test passed")


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--tag", help="release tag, e.g. v0.1.0")
    ap.add_argument("--notes", help="write the CHANGELOG section to this file")
    ap.add_argument("--root", default=os.path.dirname(os.path.dirname(os.path.abspath(__file__))),
                    help="repository root (default: this script's repository)")
    ap.add_argument("--self-test", action="store_true")
    args = ap.parse_args()

    if args.self_test:
        self_test()
        return 0
    if not args.tag:
        ap.error("--tag is required")

    try:
        version, prerelease, notes = check(args.root, args.tag)
    except (CheckError, OSError, tomllib.TOMLDecodeError) as e:
        print(f"::error::release-check: {e}")
        return 1

    if args.notes:
        with open(args.notes, "w", encoding="utf-8") as f:
            f.write(notes)
    out = os.environ.get("GITHUB_OUTPUT")
    if out:
        with open(out, "a", encoding="utf-8") as f:
            f.write(f"version={version}\ntag={args.tag}\n")
            f.write(f"prerelease={'true' if prerelease else 'false'}\n")
    print(f"release-check: {args.tag} matches Cargo.toml, Cargo.lock and CHANGELOG.md")
    return 0


if __name__ == "__main__":
    sys.exit(main())
