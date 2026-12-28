#!/usr/bin/env python3
"""Black-box probe of an SRTLA receiver.

Speaks the protocol from the wire only and prints what comes back. Every line is
an observation of a running program, never of its source:

    OBS <case> <direction> len=<n> hex=<...>

Usage: probe.py <receiver host> <receiver port>
"""
import json
import os
import socket
import sys
import time

HOST = sys.argv[1] if len(sys.argv) > 1 else "127.0.0.1"
PORT = int(sys.argv[2]) if len(sys.argv) > 2 else 5000

REG1 = 0x9200
REG2 = 0x9201
REG3 = 0x9202
REG_ERR = 0x9210
REG_NGP = 0x9211
ACK = 0x9100
KEEPALIVE = 0x9000

observations = []


def obs(case, direction, data):
    line = f"OBS {case} {direction} len={len(data)} hex={data.hex()}"
    print(line, flush=True)
    observations.append(
        {"case": case, "direction": direction, "len": len(data), "hex": data.hex()}
    )


def link(ip="127.0.0.1"):
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.bind((ip, 0))
    s.settimeout(1.5)
    return s


def recv(s, case, wait=1.5):
    s.settimeout(wait)
    try:
        data, _ = s.recvfrom(4096)
        obs(case, "R>S", data)
        return data
    except socket.timeout:
        obs(case, "R>S", b"")
        return None


def reg1(s, sender_id, case="reg1"):
    pkt = REG1.to_bytes(2, "big") + sender_id + bytes(128)
    obs(case, "S>R", pkt)
    s.sendto(pkt, (HOST, PORT))
    return recv(s, case)


def reg2(s, sender_id, receiver_id, case="reg2"):
    pkt = REG2.to_bytes(2, "big") + sender_id + receiver_id
    obs(case, "S>R", pkt)
    s.sendto(pkt, (HOST, PORT))
    return recv(s, case)


def srt_data(seqno, ts, payload_len=1316):
    # An SRT data packet: bit 0 clear, 31-bit sequence number, then flags,
    # timestamp, destination socket id and the payload.
    p = bytearray(payload_len)
    p[0:4] = (seqno & 0x7FFFFFFF).to_bytes(4, "big")
    p[4:8] = (0xC0000000).to_bytes(4, "big")  # encryption/retransmit/ordered + msgno
    p[8:12] = (ts & 0xFFFFFFFF).to_bytes(4, "big")
    p[12:16] = (1).to_bytes(4, "big")
    p[16:] = bytes((i & 0xFF) for i in range(payload_len - 16))
    return bytes(p)


def main():
    sender_id = os.urandom(128)
    a = link()
    b = link()

    # 1. A REG2 for an unknown group: what does the receiver answer?
    reg2(a, sender_id, os.urandom(128), case="reg2-unknown")

    # 2. REG1 -> REG2. The receiver's id is in the answer.
    answer = reg1(a, sender_id)
    receiver_id = answer[130:258] if answer and len(answer) == 258 else os.urandom(128)

    # 3. The sender confirms with REG2 -> REG3.
    reg2(a, sender_id, receiver_id, case="reg2-join-a")

    # 4. A second link joins with the same ids.
    reg2(b, sender_id, receiver_id, case="reg2-join-b")

    # 5. A REG1 from an already registered address.
    reg1(a, sender_id, case="reg1-dup")

    # 6. A short REG1: wrong length.
    short = REG1.to_bytes(2, "big") + bytes(20)
    obs("reg1-short", "S>R", short)
    a.sendto(short, (HOST, PORT))
    recv(a, "reg1-short")

    # 7. Keepalive forms: bare, timestamp, extended.
    for name, ka in [
        ("ka-bare", KEEPALIVE.to_bytes(2, "big")),
        ("ka-ts", KEEPALIVE.to_bytes(2, "big") + (123456789).to_bytes(8, "big")),
        ("ka-odd", KEEPALIVE.to_bytes(2, "big") + bytes(range(1, 15))),
        (
            "ka-ext",
            KEEPALIVE.to_bytes(2, "big")
            + (123456789).to_bytes(8, "big")
            + (0xC01F).to_bytes(2, "big")
            + (1).to_bytes(2, "big")
            + bytes(range(24)),
        ),
    ]:
        obs(name, "S>R", ka)
        a.sendto(ka, (HOST, PORT))
        recv(a, name)

    # 8. Ten data packets -> one ACK. The sequence numbers are distinctive so the
    #    ACK contents can be matched to the input.
    base = 0x00001000
    for i in range(10):
        p = srt_data(base + i, 1000 + i)
        obs("data", "S>R", p[:16])
        a.sendto(p, (HOST, PORT))
    recv(a, "ack-after-10")
    # A second batch of 10 arrives on the other link; the ACK goes back on
    # that link only.
    for i in range(10):
        b.sendto(srt_data(base + 10 + i, 2000 + i), (HOST, PORT))
    recv(a, "ack-fanout-a")
    recv(b, "ack-fanout-b")

    # 9. A partial batch: 5 packets must not produce an ACK yet.
    for i in range(5):
        a.sendto(srt_data(base + 20 + i, 3000 + i), (HOST, PORT))
    recv(a, "ack-after-5", wait=1.0)
    # Finish that batch, so the next cases each start with an empty ACK batch.
    for i in range(5):
        a.sendto(srt_data(base + 25 + i, 3500 + i), (HOST, PORT))
    recv(a, "ack-after-15")

    # 10. A REG2 with a wrong receiver id.
    reg2(a, sender_id, os.urandom(128), case="reg2-wrong-id")

    # 11. Sequence numbers above 2^31: SRT wraps there. The ACK must still carry
    #     one entry per packet, so the encoding of the top bit is observable.
    for i in range(10):
        a.sendto(srt_data(0x7FFFFFF8 + i, 4000 + i), (HOST, PORT))
    recv(a, "ack-wrap")

    # 12. Repeats: the same sequence number ten times must produce ten entries.
    for _ in range(10):
        a.sendto(srt_data(0x00002000, 5000), (HOST, PORT))
    recv(a, "ack-repeats")

    # 13. An SRT datagram shorter than the 16-byte SRT header: dropped or passed?
    a.sendto(b"\x00\x00\x20\x01\xc0\x00\x00\x00\x00\x00", (HOST, PORT))
    recv(a, "short-srt-data", wait=0.5)

    # 14. An SRT control packet from the sender (top bit set, e.g. a 16-byte
    #     handshake extension). It must be forwarded like any SRT datagram.
    ctl = bytearray(16)
    ctl[0:2] = (0x8000).to_bytes(2, "big")
    ctl[2:4] = (0x0000).to_bytes(2, "big")
    a.sendto(bytes(ctl), (HOST, PORT))
    recv(a, "srt-control", wait=0.5)

    # 15. The maximum SRT payload over IPv4: 1472 bytes in one datagram.
    a.sendto(srt_data(0x3000, 6000, payload_len=1472), (HOST, PORT))
    recv(a, "big-data", wait=0.5)

    # 16. A REG2 of the wrong length: no REG3.
    bad = REG2.to_bytes(2, "big") + sender_id + receiver_id[:50]
    obs("reg2-short", "S>R", bad)
    a.sendto(bad, (HOST, PORT))
    recv(a, "reg2-short", wait=0.5)

    # 17. The group id is both halves: a REG2 with the right receiver ID but a
    #     wrong sender ID must not join. BELABOX answers REG_NGP.
    wrong_sender = os.urandom(128)
    forged = REG2.to_bytes(2, "big") + wrong_sender + receiver_id
    obs("reg2-wrong-sender", "S>R", forged)
    a.sendto(forged, (HOST, PORT))
    recv(a, "reg2-wrong-sender", wait=0.5)

    a.close()
    b.close()
    with open(os.environ.get("PROBE_OUT", "probe.json"), "w") as f:
        json.dump(observations, f, indent=1)


if __name__ == "__main__":
    main()
