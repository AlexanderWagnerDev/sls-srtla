#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
# SPDX-FileCopyrightText: 2026 Alexander Wagner
"""Find the newest package of an Android app and copy it into the workspace.

The IRL apps are closed third-party binaries, so they are not in this
repository. They are uploaded under any name the uploader likes: a plain name
(IRL+Pro.xapk, IRL-Pro.xapk, IRLwhatever.apk) or a versioned one
(IRL+Pro_3.5.23_APKPure.xapk). Both .apk and .xapk are accepted.

Choice: a plain name wins; otherwise the highest version among the files that
match the pattern (natural sort, so 3.10 beats 3.9).

Sources, first hit wins:
  --dir   a directory on the runner
  --repo  the latest release of a private repository (gh, GH_TOKEN)
  --url   a direct file link, or a directory URL: its listing (an HTML index)
          is read; without a listing (many hosts answer 403) the plain names
          are tried, then the --known file names, newest first.

Writes file=<path> and kind=<apk|xapk> to $GITHUB_OUTPUT when set.
Run with --self-test to check the selection rules.
"""
import argparse
import fnmatch
import hashlib
import html.parser
import os
import re
import shutil
import subprocess
import sys
import urllib.parse

EXTS = (".apk", ".xapk")
USER_AGENT = "sls-srtla-ci"


def natural_key(name):
    return [int(p) if p.isdigit() else p.lower() for p in re.split(r"(\d+)", name)]


def plain_names(names):
    return [n + e for n in names for e in EXTS]


def choose(files, names, pattern):
    """Pick the package from a list of file names, or None."""
    files = [f for f in files if f.lower().endswith(EXTS)]
    for plain in plain_names(names):
        if plain in files:
            return plain
    matching = [
        f for f in files if any(fnmatch.fnmatchcase(f, pattern + e) for e in EXTS)
    ]
    if not matching:
        return None
    return max(matching, key=natural_key)


class _Hrefs(html.parser.HTMLParser):
    def __init__(self):
        super().__init__()
        self.hrefs = []

    def handle_starttag(self, tag, attrs):
        if tag == "a":
            for key, value in attrs:
                if key == "href" and value:
                    self.hrefs.append(value)


def listing_names(page):
    """File names linked from a directory listing page."""
    parser = _Hrefs()
    try:
        parser.feed(page)
    except Exception:  # a malformed page is just a page without a listing
        return []
    out = []
    for href in parser.hrefs:
        path = urllib.parse.urlsplit(href).path
        name = urllib.parse.unquote(path.rstrip("/").rsplit("/", 1)[-1])
        if name and name not in out:
            out.append(name)
    return out


# HTTP goes through curl, the client the earlier staging step used
# successfully against the app host.
def _curl(args, timeout):
    return subprocess.run(
        ["curl", "-fsSL", "--retry", "3", "-A", USER_AGENT, "--max-time", str(timeout), *args],
        capture_output=True,
        check=False,
    )


def _listing(url):
    """The directory's listing page, or None when the server shows none."""
    result = _curl([url], 60)
    if result.returncode != 0:
        err = result.stderr.decode("utf-8", "replace").strip().splitlines()
        print(f"stage: no listing at the directory URL ({err[-1] if err else result.returncode})", file=sys.stderr)
        return None
    return result.stdout.decode("utf-8", "replace")


def _download(url, dest):
    result = _curl(["-o", dest, url], 600)
    if result.returncode != 0:
        if os.path.exists(dest):
            os.remove(dest)
        raise OSError(f"curl exited {result.returncode} for {url}")


def from_dir(directory, names, pattern):
    if not os.path.isdir(directory):
        return None
    files = [f for f in os.listdir(directory) if os.path.isfile(os.path.join(directory, f))]
    pick = choose(files, names, pattern)
    return os.path.join(directory, pick) if pick else None


def from_repo(repo, directory, names, pattern):
    os.makedirs(directory, exist_ok=True)
    cmd = ["gh", "release", "download", "--repo", repo, "--dir", directory, "--clobber"]
    for e in EXTS:
        cmd += ["--pattern", pattern + e]
    result = subprocess.run(cmd, check=False)
    if result.returncode != 0:
        print(f"stage: gh release download exited {result.returncode}", file=sys.stderr)
    return from_dir(directory, names, pattern)


def fallback_names(names, known):
    """Names to fetch blindly when the host shows no listing."""
    out = []
    for name in plain_names(names) + list(known):
        if name not in out:
            out.append(name)
    return out


def from_url(url, directory, names, pattern, known=()):
    os.makedirs(directory, exist_ok=True)
    tail = urllib.parse.unquote(urllib.parse.urlsplit(url).path.rsplit("/", 1)[-1])
    if tail.lower().endswith(EXTS):
        dest = os.path.join(directory, tail)
        _download(url, dest)
        return dest
    base = url if url.endswith("/") else url + "/"
    page = _listing(base)
    candidates = listing_names(page) if page else []
    pick = choose(candidates, names, pattern)
    tries = [pick] if pick else fallback_names(names, known)
    for name in tries:
        dest = os.path.join(directory, name)
        try:
            _download(base + urllib.parse.quote(name), dest)
            return dest
        except OSError:
            print(f"stage: {name} is not on the host", file=sys.stderr)
    if page is None:
        print(
            "::error::the app host shows no directory listing and none of these "
            f"files is there: {', '.join(tries)}. Add the uploaded file name to "
            "package_known in interop-matrix.yml, or enable the listing.",
        )
    return None


def self_test():
    names = ["IRL+Pro", "IRL-Pro"]
    pat = "IRL*Pro*"
    cases = [
        (["IRL+Pro_3.5.23_APKPure.xapk", "IRL+Pro_3.10.1_APKPure.xapk"], "IRL+Pro_3.10.1_APKPure.xapk"),
        (["IRL+Pro_3.10.1_APKPure.xapk", "IRL-Pro.xapk"], "IRL-Pro.xapk"),
        (["IRL+Pro.apk", "IRL+Pro_9.9.xapk"], "IRL+Pro.apk"),
        (["readme.txt", "IRLwhatever.apk"], None),
        (["IRL Pro 4.0.apk"], "IRL Pro 4.0.apk"),
    ]
    for files, want in cases:
        got = choose(files, names, pat)
        assert got == want, (files, got, want)
    page = '<a href="../">..</a><a href="IRL%2BPro_3.6.0.xapk">x</a><a href="/apps/IRLwhatever.apk">y</a>'
    assert listing_names(page) == ["..", "IRL+Pro_3.6.0.xapk", "IRLwhatever.apk"], listing_names(page)
    assert choose(listing_names(page), ["IRLwhatever"], "IRLwhatever*") == "IRLwhatever.apk"
    # Without a listing: plain names first, then the known names in the given order.
    got = fallback_names(["IRLwhatever"], ["IRLwhatever-v2-2.0.0-alpha.21.apk", "IRLwhatever.apk"])
    assert got == ["IRLwhatever.apk", "IRLwhatever.xapk", "IRLwhatever-v2-2.0.0-alpha.21.apk"], got
    print("stage-android-app: self-test passed")


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--self-test", action="store_true")
    ap.add_argument("--names", default="", help="comma-separated plain names, no extension")
    ap.add_argument("--pattern", default="", help="glob without extension, e.g. IRL*Pro*")
    ap.add_argument(
        "--known",
        default="",
        help="comma-separated full file names to try, newest first, when the host shows no listing",
    )
    ap.add_argument("--dir", default="")
    ap.add_argument("--repo", default="")
    ap.add_argument("--url", default="")
    ap.add_argument("--out", default=".", help="where the package is copied to")
    args = ap.parse_args()
    if args.self_test:
        self_test()
        return 0
    names = [n for n in args.names.split(",") if n]
    if not names or not args.pattern:
        ap.error("--names and --pattern are required")
    known = [n for n in args.known.split(",") if n]
    directory = args.dir or os.path.join(os.path.expanduser("~"), "irl-apps")

    found = from_dir(directory, names, args.pattern)
    if not found and args.repo and os.environ.get("GH_TOKEN"):
        found = from_repo(args.repo, directory, names, args.pattern)
    if not found and args.url:
        try:
            found = from_url(args.url, directory, names, args.pattern, known)
        except OSError as err:
            print(f"stage: download failed: {err}", file=sys.stderr)
    if not found:
        print(
            f"::error::no package for {args.pattern} (.apk/.xapk) found; "
            "set IRL_APP_DIR, IRL_APPS_URL or IRL_APPS_REPO + IRL_APPS_TOKEN."
        )
        return 1

    kind = "xapk" if found.lower().endswith(".xapk") else "apk"
    staged = os.path.join(args.out, "app-under-test." + kind)
    shutil.copyfile(found, staged)
    with open(staged, "rb") as fh:
        digest = hashlib.sha256(fh.read()).hexdigest()[:16]
    print(f"using {os.path.basename(found)} ({kind}, sha256 {digest})")
    out = os.environ.get("GITHUB_OUTPUT")
    if out:
        with open(out, "a", encoding="utf-8") as fh:
            fh.write(f"file={staged}\nkind={kind}\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
