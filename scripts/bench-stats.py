#!/usr/bin/env python3
"""Measure what statistics requests cost, and what they do to running streams.

Starts a real server binary, publishes and plays real SRT and SRTLA streams with
the `media_load` example, sends HTTP load with the `stats_load` example, and
samples the server process from /proc. Linux only, standard library only.

    cargo build --release --bin sls-srtla --example stats_load --example media_load
    python3 scripts/bench-stats.py > results.jsonl               # every scenario
    python3 scripts/bench-stats.py --only idle-1000,srtla-1      # some of them
    python3 scripts/bench-stats.py --soak 1h > soak.jsonl        # one long run

Every result is one line of JSON on stdout, with a summary on stderr. With
`--compare`, each scenario also runs with an older build that was copied to
target/baseline/sls-srtla, so both take turns on the same machine with the same
generator. Generator and server share the CPUs, so the maximum rates are lower
bounds for the server.
"""
import argparse
import json
import os
import re
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BUILDS = {"baseline": f"{ROOT}/target/baseline/sls-srtla",
          "current": f"{ROOT}/target/release/sls-srtla"}
TOOLS = f"{ROOT}/target/release/examples"
TICKS = os.sysconf("SC_CLK_TCK")

# The load levels: (connections, requests per second); 0 sends back to back.
LEVELS = {
    "10": (1, 10), "100": (10, 100), "1000": (100, 1000), "5000": (500, 5000),
    "10000": (1000, 10000), "50000": (5000, 50000), "max": (64, 0),
}
# How long a soak runs, in seconds.
SOAKS = {"1m": 60, "5m": 300, "30m": 1800, "1h": 3600, "6h": 21600, "24h": 86400}


def scenario(streams=(), players=1, load="1000", path="one", loss=0, reorder=0,
             churn=0, configured=50):
    return {"streams": list(streams), "players": players, "load": load, "path": path,
            "loss": loss, "reorder": reorder, "churn": churn, "configured": configured}


def srt(n, kbps=4000):
    return [("srt", kbps)] * n


def srtla(n, kbps=4000):
    return [("srtla", kbps)] * n


MIXED = srt(5) + srtla(5)
SCENARIOS = {f"idle-{name}": scenario(load=name) for name in LEVELS}
SCENARIOS |= {
    "idle-max-500-configured": scenario(load="max", configured=500),
    "srt-1": scenario(srt(1)),
    "srtla-1": scenario(srtla(1)),
    "publishers-20": scenario(srt(20)),
    "players-15": scenario(srt(1), players=15),
    "streams-60": scenario(srt(30, 1000) + srtla(30, 1000)),
    "bitrates": scenario([("srt", 500), ("srt", 6000), ("srt", 20000),
                          ("srtla", 500), ("srtla", 6000), ("srtla", 20000)]),
    "loss-2-reorder-2": scenario(MIXED, loss=2, reorder=2),
    "loss-10": scenario(MIXED, loss=10),
    "churn-4": scenario(MIXED + srt(2, 1000) + srtla(2, 1000), churn=4),
    # The same media without HTTP, and with as much as the server takes.
    "mixed-none": scenario(MIXED, load=None),
    "mixed-1000": scenario(MIXED),
    "mixed-5000": scenario(MIXED, load="5000"),
    "mixed-max": scenario(MIXED, load="max"),
    "mixed-max-all-streams": scenario(MIXED, load="max", path="all"),
    "mixed-1000-both-paths": scenario(MIXED, path="both"),
    "churn-4-none": scenario(MIXED + srt(2, 1000) + srtla(2, 1000), churn=4, load=None),
    "churn-4-max": scenario(MIXED + srt(2, 1000) + srtla(2, 1000), churn=4, load="max"),
}


def free_ports(*kinds):
    held, ports = [], []
    for kind in kinds:
        s = socket.socket(type=kind)
        s.bind(("127.0.0.1", 0))
        held.append(s)
        ports.append(s.getsockname()[1])
    for s in held:
        s.close()
    return ports


class Server:
    """One server process with its own database and `configured` streams."""

    def __init__(self, build, configured):
        self.dir = tempfile.TemporaryDirectory()
        self.api, self.ingest, self.egress, self.srtla = free_ports(
            socket.SOCK_STREAM, *[socket.SOCK_DGRAM] * 3)
        config = os.path.join(self.dir.name, "config.toml")
        with open(config, "w", encoding="utf-8") as f:
            f.write(f"""
[ingest]
listen = "127.0.0.1:{self.ingest}"
[egress]
listen = "127.0.0.1:{self.egress}"
latency_ms = 200
[srtla]
enabled = true
listen = "127.0.0.1:{self.srtla}"
[api]
listen = "127.0.0.1:{self.api}"
rate_limit = 0
rate_limit_stats = 0
[database]
path = "{self.dir.name}/streams.db"
create_if_missing = true
import_sls = false
[server]
shutdown_grace = "0s"
[limits]
bitrate_window = "1s"
""")
        self.log = os.path.join(self.dir.name, "server.log")
        with open(self.log, "w", encoding="utf-8") as log:
            self.process = subprocess.Popen([BUILDS[build], "--config", config],
                                            stdout=log, stderr=subprocess.STDOUT)
        self.wait_ready()
        with open(self.log, encoding="utf-8") as f:
            self.token = re.search(r"ak_[A-Z2-7]+", f.read()).group()
        for i in range(configured):
            self.request("/api/v1/streams", {
                "publisher_key": f"live_bench{i}", "stats_key": f"sts_bench{i:04}",
                "player_keys": [f"play_bench{i}"]})

    def wait_ready(self):
        for _ in range(200):
            try:
                self.request("/healthz")
                return
            except OSError:
                if self.process.poll() is not None:
                    break
                time.sleep(0.05)
        with open(self.log, encoding="utf-8") as f:
            sys.exit("the server did not start:\n" + f.read())

    def request(self, path, body=None):
        request = urllib.request.Request(f"http://127.0.0.1:{self.api}{path}")
        if path.startswith("/api/"):
            request.add_header("authorization", f"Bearer {self.token}")
        if body is not None:
            request.data = json.dumps(body).encode()
            request.add_header("content-type", "application/json")
        with urllib.request.urlopen(request, timeout=30) as response:
            return response.read()

    def threads(self):
        """CPU seconds by thread name."""
        cpu = {}
        base = f"/proc/{self.process.pid}/task"
        for tid in os.listdir(base):
            try:
                with open(f"{base}/{tid}/stat", encoding="utf-8") as f:
                    text = f.read()
            except OSError:
                continue
            name = text[text.index("(") + 1:text.rindex(")")]
            fields = text[text.rindex(")") + 2:].split()
            seconds = (int(fields[11]) + int(fields[12])) / TICKS
            cpu.setdefault(group(name), [0, 0.0])
            cpu[group(name)][0] += 1
            cpu[group(name)][1] += seconds
        return cpu

    def memory(self):
        with open(f"/proc/{self.process.pid}/status", encoding="utf-8") as f:
            text = f.read()
        return {key: int(re.search(rf"{key}:\s+(\d+)", text).group(1))
                for key in ("VmRSS", "VmHWM", "Threads")}

    def sockets(self):
        count = 0
        for fd in os.listdir(f"/proc/{self.process.pid}/fd"):
            try:
                count += os.readlink(f"/proc/{self.process.pid}/fd/{fd}").startswith("socket")
            except OSError:
                pass
        return count

    def database_bytes(self):
        return sum(os.path.getsize(os.path.join(self.dir.name, f))
                   for f in os.listdir(self.dir.name) if f.startswith("streams.db"))

    def stop(self):
        self.process.send_signal(signal.SIGTERM)
        try:
            self.process.wait(30)
        except subprocess.TimeoutExpired:
            self.process.kill()
            self.process.wait()
        self.dir.cleanup()


def group(name):
    if name.startswith("SRT:"):
        return "libsrt"
    if name.startswith("tokio"):
        return "http"
    return re.sub(r"-\d+$", "", name)


def cpu_between(before, after, seconds):
    """Percent of one core per thread group."""
    result = {}
    for name, (count, total) in after.items():
        used = total - before.get(name, [0, 0.0])[1]
        result[name] = {"threads": count, "cpu_pct": round(used / seconds * 100, 1)}
    return result


def paths(case):
    count = len(case["streams"]) or case["configured"]
    one = [f"/stats?key=sts_bench{i:04}" for i in range(count)]
    every = ["/api/v1/stats"]
    return {"one": one, "all": every, "both": one + every}[case["path"]]


class Media:
    def __init__(self, server, case, seconds):
        self.process = None
        if not case["streams"]:
            return
        specs = [f"{kind}:live_bench{i}:play_bench{i}:{kbps}"
                 for i, (kind, kbps) in enumerate(case["streams"])]
        host = "127.0.0.1"
        self.process = subprocess.Popen(
            [f"{TOOLS}/media_load", f"{host}:{server.ingest}", f"{host}:{server.egress}",
             f"{host}:{server.srtla}", str(seconds), str(case["players"]),
             str(case["loss"]), str(case["reorder"]), str(case["churn"]), *specs],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        if self.process.stdout.readline().strip() != "ready":
            sys.exit("media_load: " + self.process.stderr.read())

    def result(self):
        if self.process is None:
            return None
        # Closes its stdin, which ends the streams.
        out, err = self.process.communicate(timeout=120)
        if self.process.returncode:
            sys.exit("media_load: " + err)
        return json.loads(out)


def http_load(server, case, seconds):
    if case["load"] is None:
        time.sleep(seconds)
        return None
    connections, rate = LEVELS[case["load"]]
    out = subprocess.run(
        [f"{TOOLS}/stats_load", f"127.0.0.1:{server.api}", str(connections), str(rate),
         str(seconds), *paths(case)],
        env={**os.environ, "STATS_LOAD_TOKEN": server.token},
        capture_output=True, text=True, check=True, timeout=seconds + 60)
    return json.loads(out.stdout)


def measure(build, name, seconds):
    case = SCENARIOS[name]
    server = Server(build, max(case["configured"], len(case["streams"])))
    try:
        # Media runs before and after the HTTP load, however long that takes.
        media = Media(server, case, seconds + 90)
        time.sleep(2)
        peak = {"sockets": 0}
        done = threading.Event()

        def watch():
            while not done.wait(0.25):
                peak["sockets"] = max(peak["sockets"], server.sockets())

        before_memory = server.memory()
        before, started = server.threads(), time.monotonic()
        watcher = threading.Thread(target=watch)
        watcher.start()
        http = http_load(server, case, seconds)
        elapsed = time.monotonic() - started
        after = server.threads()
        done.set()
        watcher.join()
        loaded = server.memory()
        time.sleep(2)
        media = media.result()
        time.sleep(1)
        cpu = cpu_between(before, after, elapsed)
        result = {
            "scenario": name, "build": build, "http": http, "media": media, "cpu": cpu,
            "cpu_total_pct": round(sum(c["cpu_pct"] for c in cpu.values()), 1),
            "rss_before_kb": before_memory["VmRSS"], "rss_loaded_kb": loaded["VmRSS"],
            "rss_peak_kb": loaded["VmHWM"], "rss_after_kb": server.memory()["VmRSS"],
            "threads": loaded["Threads"], "sockets_peak": peak["sockets"],
            "sockets_after": server.sockets(), "database_bytes": server.database_bytes(),
        }
        if http and http["ok"]:
            spent = (after["http"][1] - before["http"][1]) * 1e6
            result["http_cpu_us_per_request"] = round(spent / http["ok"], 1)
        return result
    finally:
        server.stop()


def soak(seconds, load):
    """Media and constant HTTP load, sampled all the way and once at rest after."""
    case = {**SCENARIOS["mixed-1000"], "load": load}
    server = Server("current", case["configured"])
    samples = []
    try:
        media = Media(server, case, seconds)
        time.sleep(2)
        connections, rate = LEVELS[load]
        step = 60 if seconds >= 300 else 10
        started = time.monotonic()
        while (elapsed := time.monotonic() - started) + step <= seconds - 5:
            before = server.threads()
            http = http_load(server, case, step)
            cpu = cpu_between(before, server.threads(), time.monotonic() - started - elapsed)
            samples.append({
                "at_s": round(time.monotonic() - started), **server.memory(),
                "sockets": server.sockets(), "database_bytes": server.database_bytes(),
                "cpu_total_pct": round(sum(c["cpu_pct"] for c in cpu.values()), 1), "http": http})
            print(json.dumps(samples[-1]), file=sys.stderr, flush=True)
        media = media.result()
        time.sleep(10)
        before = server.threads()
        time.sleep(10)
        rest = cpu_between(before, server.threads(), 10)
        return {"scenario": "soak", "seconds": seconds, "connections": connections,
                "offered_rps": rate, "samples": samples, "media": media,
                "after": {**server.memory(), "sockets": server.sockets(), "cpu": rest}}
    finally:
        server.stop()


def line(r):
    http, media = r["http"] or {}, r["media"] or {}

    def f(value, digits=1):
        return "-" if value is None else f"{value:.{digits}f}"

    return (f"{r['scenario']:<26}{r['build']:<9}{f(http.get('ok_rps'), 0):>8} rps  "
            f"p50 {f(http.get('p50_ms'), 2):>8}  p99 {f(http.get('p99_ms'), 2):>8}  "
            f"max {f(http.get('max_ms')):>7} ms  err {http.get('transport_errors', '-'):>4}  "
            f"{f(r.get('http_cpu_us_per_request')):>6} us/req  cpu {r['cpu_total_pct']:>5}%  "
            f"rss {r['rss_peak_kb'] // 1024:>4} MB  | lost {media.get('missing', '-')} "
            f"lat p99.9 {f(media.get('latency_p999_ms'))} max {f(media.get('latency_max_ms'))}")


def chosen(parser, only):
    names = only.split(",") if only else list(SCENARIOS)
    unknown = [n for n in names if n not in SCENARIOS]
    if unknown:
        parser.error(f"unknown: {unknown}; choose from {list(SCENARIOS)}")
    return names


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n", maxsplit=1)[0])
    parser.add_argument("--compare", action="store_true",
                        help="also run target/baseline/sls-srtla, taking turns")
    parser.add_argument("--quick", action="store_true",
                        help="3 instead of 8 seconds of HTTP load per scenario")
    parser.add_argument("--repeat", type=int, default=1)
    parser.add_argument("--only", help="comma separated scenario names")
    parser.add_argument("--soak", choices=SOAKS, help="one long run instead")
    parser.add_argument("--soak-load", choices=LEVELS, default="1000")
    args = parser.parse_args()
    if args.soak:
        print(json.dumps(soak(SOAKS[args.soak], args.soak_load)))
        return
    names = chosen(parser, args.only)
    for _ in range(args.repeat):
        for name in names:
            for build in BUILDS if args.compare else ["current"]:
                result = measure(build, name, 3 if args.quick else 8)
                print(json.dumps(result), flush=True)
                print(line(result), file=sys.stderr, flush=True)


if __name__ == "__main__":
    main()
