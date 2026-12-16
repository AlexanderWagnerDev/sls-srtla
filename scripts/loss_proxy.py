#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
# SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
"""A UDP proxy that drops, duplicates and reorders, for resilience tests.

`tc netem` needs root; this needs none and is reproducible. It is not netem: it
has no delay distribution, only a loss rate, a duplication rate and a bounded
reordering hold.

The sender->receiver direction is shaped; the return path is relayed unchanged,
so the model is "lossy uplinks", which is what a bonded encoder sees.

Usage: loss_proxy.py <listen_port> <target_host> <target_port> <seed> [loss%] [dup%] [reorder%]
"""
import heapq
import random
import select
import socket
import sys
import time

listen_port = int(sys.argv[1])
target_host = sys.argv[2]
target_port = int(sys.argv[3])
seed = int(sys.argv[4])
loss = float(sys.argv[5]) if len(sys.argv) > 5 else 0.0
dup = float(sys.argv[6]) if len(sys.argv) > 6 else 0.0
reorder = float(sys.argv[7]) if len(sys.argv) > 7 else 0.0
rng = random.Random(seed)

public = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
public.bind(("127.0.0.1", listen_port))
clients = {}  # client addr -> upstream socket
owner = {}  # upstream socket -> client addr
held = []  # (release_at, seq, upstream, data)
seq = 0


def upstream_for(addr):
    up = clients.get(addr)
    if up is None:
        up = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        up.bind(("127.0.0.1", 0))
        up.connect((target_host, target_port))
        clients[addr] = up
        owner[up] = addr
    return up


try:
    while True:
        readers = [public, *clients.values()]
        now = time.time()
        timeout = 0.005
        if held:
            timeout = max(0.0, min(timeout, held[0][0] - now))
        ready, _, _ = select.select(readers, [], [], timeout)

        for sock in ready:
            if sock is public:
                data, addr = public.recvfrom(65535)
                up = upstream_for(addr)
                if rng.random() * 100 < loss:
                    continue
                copies = 2 if rng.random() * 100 < dup else 1
                for _ in range(copies):
                    if rng.random() * 100 < reorder:
                        seq += 1
                        heapq.heappush(held, (time.time() + 0.02, seq, up, data))
                    else:
                        up.send(data)
            else:
                try:
                    back = sock.recv(65535)
                except OSError:
                    continue
                public.sendto(back, owner[sock])

        now = time.time()
        while held and held[0][0] <= now:
            _, _, up, data = heapq.heappop(held)
            up.send(data)
finally:
    public.close()
