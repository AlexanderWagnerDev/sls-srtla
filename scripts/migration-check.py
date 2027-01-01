#!/usr/bin/env python3
"""Black-box check of every database migration, with the real programs.

The fixtures are not hand-written SQL. The original OpenIRL SRT Live Server and
earlier sls-srtla releases create their own databases through their own APIs, and
the server under test then opens copies of them:

* OpenIRL 1.5.2 -> this server, for every compatibility setting, including a copy
  taken while the old server was still running
* legacy ids that cannot be stored as aliases: refused and rolled back
* OpenIRL -> an earlier release -> this server, aliases added afterwards
* a database created by an earlier release -> this server -> back again

ffmpeg publishes and plays real SRT streams after each step. Every id and key is
synthetic. The script uses only the Python standard library and exits with 1 when a
check fails. OpenIRL runs require stdbuf (GNU coreutils) to capture its startup log.

Usage: migration-check.py --server BIN [--openirl BIN [--openirl-lib DIR]]
                          [--previous BIN]...

The file name of a --previous binary is its label in the output, such as v0.1.4.
Databases and logs stay in the printed temporary directory when a check fails.
"""
import argparse
import concurrent.futures
import json
import os
import re
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import traceback
import urllib.error
import urllib.request

ADMIN = "ak_migration_check_0123456789abcdef"
OLD_PATH = "srt-handy/live_123456"
NATIVE_ALIAS = "srt-handy/live_native"
STREAMS = "/api/v1/streams"
BACKUP = ".bak-"
FINAL_STOP = "final stop"
PASSPHRASE = "synthetic-passphrase"
STREAM_IDS = (
    "SELECT id, publisher, player, description, created_at, updated_at "
    "FROM stream_ids ORDER BY id"
)
# (publisher, player, description) as an OpenIRL operator could have entered them.
SOURCE_ROWS = [
    ("live_token1", "play_a", "main"),
    ("live_token1", "play_b", "second"),
    ("live_token1", "play_c", ""),
    (OLD_PATH, "play_h1", "phone"),
    (OLD_PATH, "play_h2", ""),
    ("publish/stream/live_777", "play_3seg", "three segments"),
    ("Up.Case-1/Mix_2", "PLAY_Mix", "\u00dcml\u00e4ut \"quoted\" 's; --"),
    ("m\u00fcnchen", "play_utf8", "not ASCII"),
    ("live_odd", "play/with/slash", "a player id with slashes"),
] + [
    (f"group{i}/live_{i}" if i % 2 else f"token_{i}", f"player_{i}", f"row {i}")
    for i in range(60)
]
# OpenIRL accepts these publisher ids, but none can become an alias or a token.
UNSUPPORTED = [
    "with space", "a,b", "a#b", "a?b", "a&b", "a//b", "/lead", "trail/", "x/\u00fc",
    "a:b/c", "a/../b", "a/%2f", "", "x/" + "y" * 300, "same/player_and_publisher",
]

args = None
work = None
lock = threading.Lock()
passed = 0
failed = []
started = []


def check(name, ok, info=""):
    """Count one assertion; a failure is printed and does not stop the run."""
    global passed
    with lock:
        if ok:
            passed += 1
        else:
            failed.append(name)
            print(f"FAIL {name}: {str(info)[:600]}", flush=True)


def http(method, url, key=None, body=None):
    headers = {"Content-Type": "application/json"}
    if key:
        headers["Authorization"] = "Bearer " + key
    data = None if body is None else json.dumps(body).encode()
    request = urllib.request.Request(url, method=method, data=data, headers=headers)
    try:
        with urllib.request.urlopen(request, timeout=10) as response:
            status, text = response.status, response.read().decode()
    except urllib.error.HTTPError as error:
        status, text = error.code, error.read().decode()
    except OSError as error:
        return None, str(error)
    try:
        return status, json.loads(text)
    except ValueError:
        return status, text


def query(path, sql):
    connection = sqlite3.connect(path)
    try:
        return connection.execute(sql).fetchall()
    finally:
        connection.close()


def copy_database(source, target):
    """Copy a database with its WAL and key files into a new directory."""
    os.makedirs(target)
    for name in os.listdir(source):
        if name.startswith("streams.") and BACKUP not in name:
            shutil.copy(os.path.join(source, name), target)


def schema(path):
    return query(path, "SELECT type, name, sql FROM sqlite_master ORDER BY name")


def backups(directory):
    return [
        name for name in os.listdir(directory)
        if BACKUP in name and not name.endswith(("-wal", "-shm", "-journal"))
    ]


class Process:
    """One started server; `stop` returns its exit status."""

    def __init__(self, command, log, env=None):
        self.log = log
        with open(log, "a", encoding="utf-8") as output:
            self.child = subprocess.Popen(
                command, stdout=output, stderr=subprocess.STDOUT,
                env={**os.environ, "NO_COLOR": "1", "RUST_LOG": "info", **(env or {})},
            )
        started.append(self.child)

    def text(self):
        with open(self.log, encoding="utf-8", errors="replace") as log:
            return log.read()

    def find(self, pattern):
        """The first group of `pattern` in the log, which may be written late."""
        for _ in range(50):
            found = re.search(pattern, self.text())
            if found:
                return found.group(1)
            time.sleep(0.1)
        raise RuntimeError(f"{pattern!r} is not in {self.log}")

    def wait_ready(self, url):
        for _ in range(150):
            if self.child.poll() is not None:
                return False
            if http("GET", url)[0] == 200:
                return True
            time.sleep(0.1)
        return False

    def stop(self):
        if self.child.poll() is None:
            self.child.terminate()
        try:
            return self.child.wait(20)
        except subprocess.TimeoutExpired:
            self.child.kill()
            self.child.wait()
            return "killed"


class Rig:
    """A directory with one database and three ports of its own."""

    def __init__(self, name, port):
        self.name = name
        self.directory = os.path.join(work, name)
        self.database = os.path.join(self.directory, "streams.db")
        self.ingest, self.egress, self.port = port, port + 1, port + 2
        self.base = f"http://127.0.0.1:{self.port}"

    def check(self, name, ok, info=""):
        check(f"[{self.name}] {name}", ok, info)

    def openirl(self):
        os.makedirs(self.directory, exist_ok=True)
        config = os.path.join(self.directory, "sls.conf")
        with open(config, "w", encoding="utf-8") as output:
            output.write(f"""srt {{
    worker_threads 1;
    worker_connections 100;
    http_port {self.port};
    cors_header *;
    rate_limit_api 1000;
    rate_limit_stats 1000;
    database_path {self.database};
    log_file /dev/null;
    log_level info;
    server {{
        listen_player {self.egress};
        listen_publisher {self.ingest};
        listen_publisher_srtla {self.port + 1};
        latency_min 200;
        latency_max 5000;
        backlog 100;
        idle_streams_timeout 15;
        publisher_exit_delay 10;
        record_hls off;
        record_hls_segment_duration 10;
    }}
}}
""")
        env = {"LD_LIBRARY_PATH": args.openirl_lib} if args.openirl_lib else None
        # OpenIRL's C logger does not flush stdout when redirected to a file.
        # Its one-time admin key must be visible while the server is still running.
        # The secondary log sink is /dev/null to avoid writing every line twice.
        process = Process(["stdbuf", "-oL", "-eL", args.openirl, "-c", config],
                          os.path.join(self.directory, "openirl.log"), env)
        if not process.wait_ready(self.base + "/health"):
            raise RuntimeError("the OpenIRL server did not start: " + process.text()[-800:])
        return process

    def write_config(self, aliases, mode, extra=""):
        config = os.path.join(self.directory, "config.toml")
        with open(config, "w", encoding="utf-8") as output:
            output.write(f"""[ingest]
listen = "127.0.0.1:{self.ingest}"
latency_ms = 200
[egress]
listen = "127.0.0.1:{self.egress}"
latency_ms = 200
[srtla]
enabled = false
[api]
listen = "127.0.0.1:{self.port}"
rate_limit = 0
rate_limit_stats = 0
[server]
worker_threads = 1
shutdown_grace = "1s"
[database]
path = "{self.database}"
create_if_missing = true
{extra}""")
            if aliases is not None:
                output.write(f"""[compatibility]
legacy_publisher_aliases = {str(aliases).lower()}
legacy_stats_mode = "{mode}"
""")
        return config

    def launch(self, binary, aliases=None, mode="disabled", extra=""):
        config = self.write_config(aliases, mode, extra)
        return Process([binary, "--config", config],
                       os.path.join(self.directory, "server.log"))

    def start(self, binary, aliases=None, mode="disabled", extra=""):
        process = self.launch(binary, aliases, mode, extra)
        if not process.wait_ready(self.base + "/readyz"):
            process.stop()
            raise RuntimeError(f"[{self.name}] server did not start: " + process.text()[-800:])
        return process

    def dry_run(self, aliases, mode):
        """`--check`: its exit status and output; it must not change anything."""
        config = self.write_config(aliases, mode)
        before = schema(self.database)
        result = subprocess.run([args.server, "--config", config, "--check"],
                                capture_output=True, text=True, check=False)
        written = [name for name in os.listdir(self.directory)
                   if BACKUP in name or name in ("streams.key", "streams.hashkey")]
        self.check("--check writes nothing", not written and before == schema(self.database),
                   written)
        return result.returncode, result.stdout + result.stderr

    def streams(self, key):
        status, body = http("GET", self.base + STREAMS, key)
        if isinstance(body, dict):
            body = body.get("streams", [])
        return status, body

    def by_name(self, key):
        return {stream["name"]: stream for stream in self.streams(key)[1]}

    def create_key(self, key, name, permissions):
        """Create an API key and return its plaintext, whatever its field is called."""
        status, body = http("POST", self.base + "/api/v1/api-keys", key,
                            {"name": name, "permissions": permissions})
        found = re.search(r'"(ak_[^"]{20,})"', json.dumps(body))
        self.check(f"create {permissions} key", status in (200, 201) and found, (status, body))
        return found.group(1) if found else ""

    def publish(self, publisher, player=None, during=None, passphrase=None):
        """Publish test video; return (accepted, bytes one player received)."""
        def url(port, stream_id):
            # ffmpeg sends the text as it is; it does not decode percent-escapes.
            return f"srt://127.0.0.1:{port}?streamid={stream_id}&latency=200000"

        quiet = ["ffmpeg", "-nostdin", "-hide_banner", "-loglevel", "error"]
        sender = subprocess.Popen(
            quiet + ["-re", "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=30",
                     "-c:v", "libx264", "-preset", "ultrafast", "-tune", "zerolatency",
                     "-g", "15", "-b:v", "1000k", "-threads", "1", "-f", "mpegts",
                     url(self.ingest, publisher)
                     + (f"&passphrase={passphrase}&pbkeylen=16" if passphrase else "")],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        received = 0
        try:
            time.sleep(2)
            accepted = sender.poll() is None
            if accepted and player:
                try:
                    received = len(subprocess.run(
                        quiet + ["-analyzeduration", "1000000", "-i", url(self.egress, player), "-t", "1", "-c", "copy",
                                 "-f", "mpegts", "-"],
                        stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=20,
                        check=False).stdout)
                except subprocess.TimeoutExpired:
                    received = 0
            if accepted and during:
                during()
            return accepted, received
        finally:
            sender.kill()
            sender.wait()

    def expect_media(self, label, publisher, player, allowed=True, during=None,
                     passphrase=None):
        accepted, received = self.publish(
            publisher, player if allowed else None, during, passphrase)
        self.check(f"{label}: publisher {'accepted' if allowed else 'refused'}",
                   accepted == allowed, accepted)
        if allowed and player:
            self.check(f"{label}: player receives video", received > 20000, received)

    def expect_healthy(self, label):
        self.check(f"{label}: integrity",
                   query(self.database, "PRAGMA integrity_check") == [("ok",)]
                   and not query(self.database, "PRAGMA foreign_key_check"))


class Source:
    """The OpenIRL database every import starts from."""

    def __init__(self, port):
        self.rig = rig = Rig("openirl-source", port)
        process = rig.openirl()
        self.keys = {}
        try:
            admin = process.find(r"default admin API key: (\S+)")
            self.keys["default"] = admin
            for publisher, player, description in SOURCE_ROWS:
                status, body = http("POST", rig.base + "/api/stream-ids", admin, {
                    "publisher": publisher, "player": player, "description": description})
                if status != 200:
                    raise RuntimeError(f"OpenIRL refused {publisher}: {status} {body}")
            for permissions in ("read", "write", "admin"):
                status, body = http("POST", rig.base + "/api/keys", admin,
                                    {"name": permissions, "permissions": permissions})
                self.keys[permissions] = body.get("api_key") or body.get("key")
                if not self.keys[permissions]:
                    raise RuntimeError(f"OpenIRL created no {permissions} key: {status} {body}")
            rig.expect_media("reference OpenIRL server", OLD_PATH, None)
            # Without a stop: what an operator copies from a running installation.
            self.live = os.path.join(work, "openirl-live-copy")
            copy_database(rig.directory, self.live)
        finally:
            process.stop()
        self.stopped = rig.directory
        self.rows = query(rig.database, STREAM_IDS)
        self.publishers = {row[1] for row in self.rows}
        self.paths = {name for name in self.publishers if "/" in name}
        self.players = {row[2]: row[1] for row in self.rows}


def import_openirl(source, port, name, origin, aliases, mode):
    """OpenIRL -> this server, first start, media, API keys, restart."""
    rig = Rig(name, port)
    copy_database(origin, rig.directory)
    stores_aliases = bool(aliases) or mode != "disabled"
    status, output = rig.dry_run(aliases, mode)
    rig.check("--check announces the import", status == 0 and
              f"{len(source.publishers)} publishers, {len(source.keys)} api keys" in output, output)
    server = rig.start(args.server, aliases, mode)
    try:
        admin = source.keys["default"]
        streams = rig.by_name(admin)
        rig.check("every publisher imported once", set(streams) == source.publishers
                  and len(rig.streams(admin)[1]) == len(source.publishers), len(streams))
        rig.check("every player kept with its stream", {
            player: stream["name"] for stream in streams.values()
            for player in stream["player_keys"]} == source.players)
        rig.check("token ids unchanged", all(
            streams[item]["publisher_key"] == item for item in source.publishers - source.paths))
        rig.check("path ids reissued", all(
            re.fullmatch(r"live_[^/]+", streams[item]["publisher_key"]) for item in source.paths))
        stored = query(rig.database, "SELECT COUNT(*) FROM publisher_aliases")[0][0]
        rig.check("aliases stored", stored == (len(source.paths) if stores_aliases else 0), stored)
        rig.check("the log counts what was imported",
                  f"streams={len(source.publishers)} api_keys={len(source.keys)} "
                  f"legacy_aliases={stored}" in server.text())
        rig.check("SLS tables untouched", query(rig.database, STREAM_IDS) == source.rows)
        saved = backups(rig.directory)
        rig.check("one identical backup", len(saved) == 1 and query(
            os.path.join(rig.directory, saved[0]), STREAM_IDS) == source.rows, saved)
        rig.expect_healthy("after import")

        rig.check("old read key reads", rig.streams(source.keys["read"])[0] == 200)
        status, _ = http("POST", rig.base + STREAMS, source.keys["read"], {"name": "x"})
        rig.check("old read key cannot write", status == 403, status)
        for permissions in ("write", "admin", "default"):
            status, body = http("POST", rig.base + STREAMS, source.keys[permissions],
                                {"name": "added with " + permissions})
            rig.check(f"old {permissions} key writes", status in (200, 201), (status, body))
        status, _ = http("GET", rig.base + "/api/v1/api-keys", source.keys["write"])
        rig.check("old write key is not admin", status == 403, status)
        rig.check("unknown key refused", rig.streams("nope" * 8)[0] == 401)

        def live_stats():
            legacy = {"legacy_sls_1_5": "play_h1", "legacy_sls_1_0": OLD_PATH}
            status, body = http("GET", f"{rig.base}/stats/{legacy.get(mode, 'play_h1')}")
            if mode == "disabled":
                rig.check("no legacy stats route", status == 404, (status, body))
            else:
                rig.check("legacy stats of the live stream",
                          status == 200 and '"bitrate"' in json.dumps(body), (status, body))

        reissued = streams[OLD_PATH]["publisher_key"]
        for step in ("first start", "after restart"):
            rig.expect_media(f"{step}, token id", "live_token1", "play_b")
            rig.expect_media(f"{step}, old path id", OLD_PATH, "play_h2",
                             bool(aliases))
            rig.expect_media(f"{step}, reissued key", reissued, "play_h1", during=live_stats)
            if step == "first start":
                rig.expect_media("three segments", "publish/stream/live_777", "play_3seg",
                                 bool(aliases))
                rig.expect_media("UTF-8 id", "m\u00fcnchen", "play_utf8")
                rig.expect_media("player id with slashes", "live_odd", "play/with/slash")
                count = len(rig.streams(admin)[1])
                rig.check("clean stop", server.stop() == 0)
                server = rig.start(args.server, aliases, mode)
                rig.check("restart does not import again", len(rig.streams(admin)[1]) == count
                          and backups(rig.directory) == saved)
        rig.check("no credential in the log", not [
            secret for secret in [*source.keys.values(), OLD_PATH, "play_h1"]
            if secret in server.text()])
    finally:
        rig.check(FINAL_STOP, server.stop() == 0)


def roll_back(source, port, imported):
    """The documented way back: the import's backup under the original server."""
    rig = Rig("rollback", port)
    copy_database(source.stopped, os.path.join(work, "rollback-import"))
    importer = Rig("rollback-import", imported)
    rig.check("import before the rollback", importer.start(args.server).stop() == 0)
    os.makedirs(rig.directory)
    shutil.copy(os.path.join(importer.directory, backups(importer.directory)[0]), rig.database)
    server = rig.openirl()
    status, body = http("GET", rig.base + "/api/stream-ids", source.keys["default"])
    rig.check("the original server lists every id",
              status == 200 and len(body["data"]) == len(source.rows), (status, body))
    rig.expect_media("the original server again", OLD_PATH, None)
    server.stop()


def refuse_unsupported(source, port, publishers):
    """An id that cannot be an alias aborts the import and changes nothing."""
    for publisher in publishers:
        number = UNSUPPORTED.index(publisher)
        rig = Rig(f"unsupported-{number}", port)
        copy_database(source.stopped, rig.directory)
        connection = sqlite3.connect(rig.database)
        with connection:
            player = publisher if publisher.startswith("same/") else "play_unsupported"
            row = connection.execute(
                "INSERT INTO stream_ids(publisher, player, description) VALUES (?, ?, '')",
                (publisher, player)).lastrowid
        connection.close()
        before = query(rig.database, STREAM_IDS)
        tables = schema(rig.database)
        status, output = rig.dry_run(True, "legacy_sls_1_5")
        rig.check("--check names the row", status == 78 and f"stream_ids row {row} " in output,
                  (status, output))
        rig.check("--check passes without aliases", rig.dry_run(None, "disabled")[0] == 0)
        server = rig.launch(args.server, True, "legacy_sls_1_5")
        started = server.wait_ready(rig.base + "/readyz")
        status = server.stop()
        log = server.text()
        rig.check(f"{publisher[:20]!r} stops the start", not started and status != 0, status)
        rig.check("the error names the cause", f"stream_ids row {row} " in log,
                  log[-300:])
        rig.check("the error redacts the id", len(publisher) < 8 or publisher not in log)
        rig.check("the refused database is unchanged",
                  query(rig.database, STREAM_IDS) == before and schema(rig.database) == tables
                  and query(rig.database, "PRAGMA user_version") == [(0,)]
                  and not backups(rig.directory))
        # The same file imports completely without the compatibility options.
        server = rig.start(args.server)
        names = {stream["name"] for stream in rig.streams(source.keys["default"])[1]}
        rig.check("imports without aliases", {row[1] for row in before} <= names | {""},
                  sorted({row[1] for row in before} - names))
        rig.check(FINAL_STOP, server.stop() == 0)


def import_then_upgrade(source, port, binary):
    """OpenIRL -> earlier release -> this server, aliases added afterwards."""
    rig = Rig("openirl-via-" + os.path.basename(binary), port)
    copy_database(source.stopped, rig.directory)
    admin = source.keys["default"]
    server = rig.start(binary)
    before = rig.by_name(admin)
    rig.check("earlier release imported everything", set(before) == source.publishers)
    rig.check("earlier release stops", server.stop() == 0)
    server = rig.start(args.server, True, "legacy_sls_1_0")
    try:
        after = rig.by_name(admin)
        rig.check("same streams, keys and players", {
            name: (item["id"], item["publisher_key"], sorted(item["player_keys"]))
            for name, item in before.items()} == {
            name: (item["id"], item["publisher_key"], sorted(item["player_keys"]))
            for name, item in after.items()})
        stream = after[OLD_PATH]
        rig.expect_media("old path id before an alias exists", OLD_PATH, None, False)
        url = f"{rig.base}/api/v1/streams/{stream['id']}/publisher-aliases"
        status, body = http("POST", url, admin, {"alias": OLD_PATH})
        rig.check("alias added afterwards", status in (200, 201), (status, body))
        rig.expect_media("old path id with its alias", OLD_PATH, "play_h1")
        rig.expect_media("reissued key", stream["publisher_key"], "play_h2")
        rig.expect_media("token id", "live_token1", "play_a")
        rig.expect_healthy("after upgrade")
    finally:
        rig.check(FINAL_STOP, server.stop() == 0)


def upgrade_and_return(port, binary):
    """A database an earlier release created -> this server -> back -> again."""
    rig = Rig("native-" + os.path.basename(binary), port)
    os.makedirs(rig.directory)
    key_file = os.path.join(rig.directory, "admin.key")
    with open(key_file, "w", encoding="utf-8") as output:
        output.write(ADMIN)
    extra = f'admin_key_file = "{key_file}"\n'
    server = rig.start(binary, extra=extra)
    streams = [
        {"name": "plain", "publisher_key": "live_native1", "player_keys": ["play_n1", "play_n2"],
         "stats_key": "sts_native_0123456789", "description": "\u00dcml\u00e4ut",
         "max_bitrate_kbps": 9000, "takeover": 2},
        {"name": "no players", "publisher_key": "live_native2", "player_keys": []},
        {"name": "protected", "publisher_key": "live_native3", "player_keys": ["play_n3"],
         "passphrase": PASSPHRASE},
    ]
    for body in streams:
        status, answer = http("POST", rig.base + STREAMS, ADMIN, body)
        rig.check("create " + body["name"], status in (200, 201), (status, answer))
    reader = rig.create_key(ADMIN, "reader", "read")
    before = rig.streams(ADMIN)[1]
    stats_url = rig.base + "/stats?key=sts_native_0123456789"
    rig.expect_media("earlier release", "live_native1", "play_n1")
    rig.check("earlier release stops", server.stop() == 0)

    def unchanged(label):
        now = {item["id"]: item for item in rig.streams(ADMIN)[1]}
        lost = [(old["id"], field) for old in before for field, value in old.items()
                if field not in ("updated_at", "state", "players") and now.get(old["id"], {}).get(field) != value]
        rig.check(f"{label}: streams unchanged", not lost and len(now) == len(before), lost)
        rig.check(f"{label}: read key works", rig.streams(reader)[0] == 200)
        rig.check(f"{label}: stats key works", http("GET", stats_url)[0] == 200)
        rig.expect_media(label, "live_native1", "play_n2")
        # Both: a stored passphrase that no longer decrypts refuses everyone.
        rig.expect_media(f"{label}, no passphrase", "live_native3", None, False)
        rig.expect_media(f"{label}, passphrase", "live_native3", None, passphrase=PASSPHRASE)

    # The configuration of the earlier release stays valid as it is.
    server = rig.start(args.server, extra=extra)
    unchanged("upgraded")
    rig.check("no import, no backup", not backups(rig.directory))
    rig.check("upgraded stop", server.stop() == 0)

    server = rig.start(args.server, True, "legacy_sls_1_5", extra)
    target = next(item for item in before if item["name"] == "plain")
    url = f"{rig.base}/api/v1/streams/{target['id']}/publisher-aliases"
    status, body = http("POST", url, ADMIN, {"alias": NATIVE_ALIAS})
    rig.check("alias added", status in (200, 201), (status, body))
    rig.expect_media("alias on an upgraded database", NATIVE_ALIAS, "play_n1",
                     during=lambda: rig.check(
                         "legacy player stats",
                         '"bitrate"' in json.dumps(http("GET", rig.base + "/stats/play_n1")[1])))
    unchanged("compatibility enabled")
    rig.check("compatibility stop", server.stop() == 0)

    server = rig.start(binary, extra=extra)
    unchanged("back on the earlier release")
    rig.expect_media("alias on the earlier release", NATIVE_ALIAS, None, False)
    rig.check("earlier release stops again", server.stop() == 0)

    server = rig.start(args.server, True, "legacy_sls_1_5", extra)
    unchanged("upgraded again")
    rig.expect_media("alias survived", NATIVE_ALIAS, "play_n1")
    rig.expect_healthy("at the end")
    rig.check(FINAL_STOP, server.stop() == 0)


def plan():
    """Every scenario as (name, function, arguments); each gets ports of its own."""
    # Below the ephemeral port range, so no outgoing socket takes one first.
    ports = iter(range(21000, 30000, 10))
    scenarios = []
    if args.openirl:
        source = Source(next(ports))
        for name, origin, aliases, mode in (
                ("import-defaults", source.stopped, None, "disabled"),
                ("import-aliases", source.stopped, True, "disabled"),
                ("import-stats-1-5", source.stopped, False, "legacy_sls_1_5"),
                ("import-stats-1-0", source.stopped, True, "legacy_sls_1_0"),
                ("import-live-copy", source.live, True, "legacy_sls_1_5")):
            scenarios.append((name, import_openirl,
                              (source, next(ports), name, origin, aliases, mode)))
        scenarios.append(("rollback to OpenIRL", roll_back, (source, next(ports), next(ports))))
        for part in range(3):
            scenarios.append((f"unsupported ids {part + 1}/3", refuse_unsupported,
                              (source, next(ports), UNSUPPORTED[part::3])))
        for binary in args.previous:
            scenarios.append((f"OpenIRL via {os.path.basename(binary)}", import_then_upgrade,
                              (source, next(ports), binary)))
    for binary in args.previous:
        scenarios.append((f"native {os.path.basename(binary)}", upgrade_and_return,
                          (next(ports), binary)))
    return scenarios


def run_all(scenarios):
    begin = time.monotonic()
    with concurrent.futures.ThreadPoolExecutor(args.jobs) as pool:
        futures = {pool.submit(run, *arguments): name for name, run, arguments in scenarios}
        for future in concurrent.futures.as_completed(futures):
            name = futures[future]
            if future.exception():
                traceback.print_exception(future.exception())
                check(f"{name} ran to the end", False, future.exception())
            print(f"done {name} ({time.monotonic() - begin:.0f} s)", flush=True)
    print(f"migration-check: {len(scenarios)} scenarios, {passed} checks passed, "
          f"{len(failed)} failed")
    if failed:
        print("logs and databases: " + work)
        return 1
    shutil.rmtree(work)
    return 0


def main():
    global args, work
    parser = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    parser.add_argument("--server", required=True, help="the sls-srtla binary under test")
    parser.add_argument("--openirl", help="the OpenIRL SRT Live Server 1.5.2 binary")
    parser.add_argument("--openirl-lib", help="directory with the libsrt it was built against")
    parser.add_argument("--previous", action="append", default=[],
                        help="an earlier sls-srtla release binary; repeatable")
    parser.add_argument("--jobs", type=int, default=8, help="scenarios to run at once")
    args = parser.parse_args()
    if not args.openirl and not args.previous:
        parser.error("give --openirl, --previous or both")
    if shutil.which("ffmpeg") is None:
        parser.error("ffmpeg with SRT support is required")
    if args.openirl and shutil.which("stdbuf") is None:
        parser.error("stdbuf (GNU coreutils) is required for OpenIRL startup logs")
    work = tempfile.mkdtemp(prefix="migration-check-")

    try:
        return run_all(plan())
    finally:
        # Only a scenario that ended in an exception leaves a server behind.
        for child in started:
            if child.poll() is None:
                child.kill()
                child.wait()


if __name__ == "__main__":
    sys.exit(main())
