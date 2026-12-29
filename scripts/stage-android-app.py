#!/usr/bin/env python3
"""Find the newest package of an Android app and copy it into the workspace.

The IRL apps are closed third-party binaries, so they are not in this
repository. They are uploaded under any name the uploader likes: a plain name
(IRL+Pro.xapk, IRL-Pro.xapk, IRLwhatever.apk) or a versioned one
(IRL+Pro_3.5.23_APKPure.xapk, IRL4YOU+Cam-+IRL+Streaming+App_1.1.53_APKPure.apk). Both .apk and .xapk are accepted.

Choice: a plain name wins; otherwise the highest version among the files that
match the pattern (natural sort, so 3.10 beats 3.9).

Sources, first hit wins:
  --dir   a directory on the runner
  --repo  the latest release of a private repository (gh, GH_TOKEN)
  --url   a direct file link, or a directory URL: its listing (an HTML index)
          is read; without a listing the plain names are tried one by one.

Writes file=<path> and kind=<apk|xapk> to $GITHUB_OUTPUT when set.
Run with --self-test to check the selection rules.
"""
import argparse
import contextlib
import fnmatch
import hashlib
import html.parser
import io
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.parse

EXTS = (".apk", ".xapk")
USER_AGENT = "sls-srtla-ci"
# Pauses before the second and later rounds against the app host. Every Android
# cell asks it at the same moment, and it has refused a single one of them.
RETRY_WAITS = (10, 30, 60)
IRL4YOU_APK = "IRL4YOU.apk"
# Seconds for all attempts together, well below the job's own limit.
TOTAL_S = 1200


def natural_key(name):
    return [int(p) if p.isdigit() else p.lower() for p in re.split(r"(\d+)", name)]


_VERSION = re.compile(r"\d+\.\d[\d.]*")


def version_key(name):
    """Sort key from the version onward, ignoring alias digits before it.

    `IRL4YOU` has a digit in the app name, so stripping only leading non-digits
    would treat `4YOU-Cam...` as the version. Start at the first dotted version
    (`1.1.53`) instead, and keep the tail so prerelease numbers break ties.
    """
    match = _VERSION.search(name)
    if match:
        return natural_key(name[match.start():])
    # A single-number version (`IRL-Pro_9`): skip leading non-digits so 9
    # sorts numerically against 10 rather than comparing name text.
    first_digit = next((i for i, char in enumerate(name) if char.isdigit()), -1)
    return natural_key(name[first_digit:] if first_digit >= 0 else name)


def plain_names(names):
    return [n + e for n in names for e in EXTS]


def local_name(name):
    """The file name of a listing entry or URL tail. The listing is remote
    input: a name like `..%2F..%2Fevil.apk` must stay a file name, never a path,
    and a control character is dropped because it could inject CI log lines."""
    name = name.replace("\\", "/").rsplit("/", 1)[-1]
    if any(ord(ch) < 0x20 or ord(ch) == 0x7F for ch in name):
        return ""
    return name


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
    # Compare the versions, not the spelling of the app name: IRL-Pro_3.5
    # and IRL+Pro_3.10 differ at "-"/"+" before any digit.
    return max(matching, key=lambda f: (version_key(f), natural_key(f)))


class _Hrefs(html.parser.HTMLParser):
    def __init__(self):
        super().__init__()
        self.hrefs = []

    def handle_starttag(self, tag, attrs):
        if tag == "a":
            for key, value in attrs:
                if key == "href" and value:
                    self.hrefs.append(value)


def listing_entries(page):
    """File names in a directory listing (an HTML index, a JSON index such as
    nginx autoindex_format json or Caddy browse, or an S3 ListBucket answer),
    each with where to download it from, relative to the listing's URL.

    The name (the last path segment) selects the package and names the local
    file; the locator keeps the full href or S3 key, so a key under a prefix
    is downloaded from that prefix."""
    hrefs = []
    text = page.lstrip()
    if text.startswith(("[", "{")):
        try:
            data = json.loads(text)
        except ValueError:
            data = None
        items = data if isinstance(data, list) else (data or {}).get("items", [])
        for item in items if isinstance(items, list) else []:
            if isinstance(item, dict):
                if item.get("url"):
                    hrefs.append(str(item["url"]))
                elif item.get("name"):
                    hrefs.append(urllib.parse.quote(str(item["name"]), safe="/+"))
    elif "<ListBucketResult" in page:
        keys = re.findall(r"<Key>([^<]+)</Key>", page)
        hrefs = [urllib.parse.quote(html.unescape(k), safe="/+") for k in keys]
    else:
        parser = _Hrefs()
        try:
            parser.feed(page)
        except Exception:  # a malformed page is just a page without a listing
            return {}
        hrefs = parser.hrefs
    out = {}
    for href in hrefs:
        path = urllib.parse.urlsplit(href).path
        name = local_name(urllib.parse.unquote(path.rstrip("/").rsplit("/", 1)[-1]))
        if name and name not in out:
            out[name] = href
    return out


def listing_names(page):
    """The file names of a directory listing, see listing_entries."""
    return list(listing_entries(page))


# HTTP goes through curl, the client the earlier staging step used
# successfully against the app host.
def _curl(args, timeout, deadline=None):
    # No --retry here: from_url repeats the request, and curl would append a
    # repeated listing to the partial one it has already written.
    if deadline is not None:
        timeout = max(1, min(timeout, int(deadline - time.monotonic())))
    # The URL is configuration, not a command: only http(s) reaches curl, so a
    # value starting with "-" cannot become an option.
    if urllib.parse.urlsplit(args[-1]).scheme not in ("http", "https"):
        raise OSError(f"not an http(s) URL: {args[-1]}")
    return subprocess.run(
        ["curl", "-fsSL", "--proto", "=http,https", "--proto-redir", "=http,https",
         "--connect-timeout", "20", "-A", USER_AGENT, "--max-time", str(timeout), *args],
        capture_output=True,
        check=False,
    )


def _listing(url, deadline=None):
    """The directory's listing page, or None when the server shows none."""
    result = _curl([url], 60, deadline)
    if result.returncode != 0:
        # Say what the host answered, so a missing listing can be told apart
        # from a wrong URL or a blocked runner.
        probe = subprocess.run(
            ["curl", "-sS", "-o", "/dev/null", "-D", "-", "-A", USER_AGENT, "--max-time", "30", url],
            capture_output=True,
            check=False,
        )
        head = probe.stdout.decode("utf-8", "replace").splitlines()
        status = head[0].strip() if head else "no answer"
        server = next((h.split(":", 1)[1].strip() for h in head if h.lower().startswith("server:")), "?")
        # Only the exit code: curl's message can contain the private host name.
        print(
            f"stage: no listing at the directory URL (curl exit {result.returncode}; "
            f"a second request got {status}, server {server})",
            file=sys.stderr,
        )
        return None
    return result.stdout.decode("utf-8", "replace")


class _NotFound(OSError):
    """The server definitively answered that the file does not exist."""


def _download(url, dest, deadline=None):
    result = _curl(["-o", dest, "-w", "%{http_code}", url], 600, deadline)
    if result.returncode != 0:
        status = result.stdout.decode("ascii", "replace").strip()
        if os.path.exists(dest):
            os.remove(dest)
        if status in ("404", "410"):
            raise _NotFound(f"{os.path.basename(dest)}: HTTP {status}")
        raise OSError(f"curl exited {result.returncode} for {os.path.basename(dest)}")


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


def from_url(url, directory, names, pattern, waits=RETRY_WAITS, total=TOTAL_S):
    """_from_url, repeated while the host does not answer properly. A listing
    that names no matching package is an answer and is not asked for again."""
    deadline = time.monotonic() + total
    for attempt, wait in enumerate((*waits, None), start=1):
        try:
            return _from_url(url, directory, names, pattern, deadline)
        except OSError:
            if wait is None or time.monotonic() + wait >= deadline:
                raise
            print(f"stage: attempt {attempt} failed; next one in {wait} s", file=sys.stderr)
            time.sleep(wait)


def _from_url(url, directory, names, pattern, deadline=None):
    """The downloaded package, or None when the URL does not offer one. Raises
    OSError when a request failed, which may be temporary."""
    if urllib.parse.urlsplit(url).scheme not in ("http", "https"):
        print(f"stage: {url} is not an http(s) URL", file=sys.stderr)
        return None
    os.makedirs(directory, exist_ok=True)
    tail = local_name(urllib.parse.unquote(urllib.parse.urlsplit(url).path.rsplit("/", 1)[-1]))
    if tail.lower().endswith(EXTS):
        # Both Android clients share the URL: a direct link is used only for
        # the client whose package it names.
        if choose([tail], names, pattern) is None:
            print(f"stage: the URL names {tail}, not a package for {pattern}", file=sys.stderr)
            return None
        dest = os.path.join(directory, tail)
        _download(url, dest, deadline)
        return dest
    base = url if url.endswith("/") else url + "/"
    page = _listing(base, deadline)
    entries = listing_entries(page) if page else {}
    pick = choose(list(entries), names, pattern)
    if not pick:
        print(
            "stage: the listing names no matching package; trying the plain names "
            + ", ".join(plain_names(names)),
            file=sys.stderr,
        )
    if pick:
        tries = [(pick, urllib.parse.urljoin(base, entries[pick]))]
    else:
        tries = [(n, base + urllib.parse.quote(n, safe="/+")) for n in plain_names(names)]
    transient = None
    for name, source in tries:
        dest = os.path.join(directory, name)
        try:
            _download(source, dest, deadline)
            return dest
        except _NotFound:
            pass
        except OSError as e:
            transient = e
    if page is None:
        raise OSError(
            "IRL_APPS_URL shows no directory listing, so versioned file "
            "names cannot be found there. If this is not an outage, upload the "
            f"package under a plain name ({', '.join(plain_names(names))}) or "
            "enable the listing."
        )
    if pick:
        raise OSError(f"{pick} is listed but could not be downloaded")
    # A plain-name fallback failed for a transient reason (not HTTP 404): let
    # from_url retry the request instead of reporting "no package".
    if transient is not None:
        raise transient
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
        # The version decides, not the alias spelling before it.
        (["IRL-Pro_3.5.23_APKPure.xapk", "IRL+Pro_3.10.1_APKPure.xapk"], "IRL+Pro_3.10.1_APKPure.xapk"),
    ]
    for files, want in cases:
        got = choose(files, names, pat)
        assert got == want, (files, got, want)
    # IRL4YOU Cam shares the directory: its APKPure name must not count as an
    # IRL Pro package ("APKPure" is not "Pro"), and IRL Pro not as IRL4YOU.
    whatever = ["IRLwhatever"], "IRLwhatever*"
    irl4you = "IRL4YOU+Cam-+IRL+Streaming+App_1.1.53_APKPure.apk"
    assert choose([irl4you], names, pat) is None
    i4_names, i4_pat = ["IRL4YOU-Cam", "IRL4YOU+Cam", "IRL4YOU"], "IRL4YOU*"
    assert choose([irl4you, "IRL+Pro_3.10.1_APKPure.xapk", "IRLwhatever.apk"], i4_names, i4_pat) == irl4you
    # The alias's own digit (`IRL4YOU`) must not outrank the real version.
    assert choose([irl4you, "IRL4YOU+Cam_1.1.9_APKPure.apk"], i4_names, i4_pat) == irl4you
    assert choose(["IRL4YOU-Cam_1.1.9.apk", "IRL4YOU+Cam_1.1.53.apk"], i4_names, i4_pat) == "IRL4YOU+Cam_1.1.53.apk"
    # Single-number versions sort numerically against dotted ones.
    assert choose(["IRL-Pro_9.apk", "IRL-Pro_10.0.apk"], names, pat) == "IRL-Pro_10.0.apk"
    assert choose(["IRL4YOU+Cam-+IRL+Streaming+App_1.1.9_APKPure.apk", irl4you], i4_names, i4_pat) == irl4you
    assert choose([irl4you, IRL4YOU_APK], i4_names, i4_pat) == IRL4YOU_APK
    assert choose([irl4you], *whatever) is None
    page = '<a href="../">..</a><a href="IRL%2BPro_3.6.0.xapk">x</a><a href="/apps/IRLwhatever.apk">y</a>'
    assert listing_names(page) == ["..", "IRL+Pro_3.6.0.xapk", "IRLwhatever.apk"], listing_names(page)
    assert choose(listing_names(page), *whatever) == "IRLwhatever.apk"
    s3 = "<ListBucketResult><Contents><Key>apps/IRLwhatever-v2-2.0.0-alpha.21.apk</Key></Contents></ListBucketResult>"
    assert listing_names(s3) == ["IRLwhatever-v2-2.0.0-alpha.21.apk"], listing_names(s3)
    # A key under a prefix is downloaded from that prefix, not the bucket root.
    root = "https://bucket.example/"
    got = urllib.parse.urljoin(root, listing_entries(s3)["IRLwhatever-v2-2.0.0-alpha.21.apk"])
    assert got == root + "apps/IRLwhatever-v2-2.0.0-alpha.21.apk", got
    got = urllib.parse.urljoin(root + "apps/", listing_entries(page)["IRL+Pro_3.6.0.xapk"])
    assert got == root + "apps/IRL%2BPro_3.6.0.xapk", got
    js = '[{"name":"IRLwhatever-v2-2.0.0-alpha.19.apk","type":"file"},{"name":"IRLwhatever-v2-2.0.0-alpha.21.apk","type":"file"}]'
    assert choose(listing_names(js), *whatever) == "IRLwhatever-v2-2.0.0-alpha.21.apk"
    # A remote name stays a file name: an encoded separator must not escape
    # the download directory. Only http(s) reaches curl.
    assert listing_names('<a href="..%2F..%2Fevil.apk">x</a>') == ["evil.apk"]
    assert local_name("..\\..\\evil.apk") == "evil.apk"
    # A percent-decoded newline in a remote name must not reach CI output.
    assert listing_names('<a href="IRLwhatever.apk%0A::error::forged">x</a>') == []
    assert local_name("IRLwhatever.apk\n::error::forged") == ""
    try:
        _curl(["file:///etc/passwd"], 1)
    except OSError:
        pass
    else:
        raise AssertionError("a non-http(s) URL reached curl")
    self_test_retries()
    print("stage-android-app: self-test passed")


def self_test_retries():
    """A host that fails once does not fail the cell; a real answer is final."""
    url, names, pat = "https://apps.example/dir/", ["IRL4YOU"], "IRL4YOU*"
    package = "IRL4YOU_1.2.apk"
    page = f'<a href="{package}">x</a>'
    real = globals()["_listing"], globals()["_download"]
    calls = []

    def run(pages, broken_downloads=0, total=60, plain_package=None):
        """Serve `pages` in turn (None: no listing); fail the first downloads."""
        calls.clear()
        state = {"broken": broken_downloads}

        def listing(_url, _deadline):
            calls.append("list")
            return pages[min(calls.count("list"), len(pages)) - 1]

        def download(source, dest, _deadline):
            calls.append("get")
            if state["broken"] > 0:
                state["broken"] -= 1
                raise OSError("refused")
            if source.endswith(package) or (plain_package and source.endswith(plain_package)):
                return dest
            raise _NotFound("missing")

        globals()["_listing"], globals()["_download"] = listing, download
        try:
            with tempfile.TemporaryDirectory() as tmp, contextlib.redirect_stderr(io.StringIO()):
                found = from_url(url, tmp, names, pat, waits=(0, 0), total=total)
            return os.path.basename(found) if found else None
        except OSError:
            return "error"
        finally:
            globals()["_listing"], globals()["_download"] = real

    assert run([None, page]) == package, calls
    assert calls.count("list") == 2, calls
    assert run([page], broken_downloads=1) == package, calls
    assert run([None]) == "error" and calls.count("list") == 3, calls
    assert run([None, page], total=0) == "error" and calls.count("list") == 1, calls
    assert run(['<a href="other.apk">x</a>']) is None and calls.count("list") == 1, calls
    # A transient failure while probing the plain fallback retries instead of
    # turning into "no package".
    assert (
        run(['<a href="other.apk">x</a>'], broken_downloads=1, plain_package=IRL4YOU_APK)
        == IRL4YOU_APK
        and calls.count("list") == 2
    ), calls


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--self-test", action="store_true")
    ap.add_argument("--names", default="", help="comma-separated plain names, no extension")
    ap.add_argument("--pattern", default="", help="glob without extension, e.g. IRL*Pro*")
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
    directory = args.dir or os.path.join(os.path.expanduser("~"), "irl-apps")

    found = from_dir(directory, names, args.pattern)
    if not found and args.repo and os.environ.get("GH_TOKEN"):
        found = from_repo(args.repo, directory, names, args.pattern)
    if not found and args.url:
        try:
            found = from_url(args.url, directory, names, args.pattern)
        except OSError as err:
            print(f"::error::download failed: {err}")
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
