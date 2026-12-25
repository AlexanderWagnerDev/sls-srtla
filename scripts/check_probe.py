#!/usr/bin/env python3
"""Assert the protocol rules against probe.py's transcript.

`probe.py` records what a receiver answered; this turns the recording into a
pass/fail gate. Every assertion cites the rule it checks, so a failure says what
broke, not just that bytes differed.

Usage: check_probe.py <probe.json>
"""
import json
import sys

REG2 = 0x9201
REG3 = 0x9202
REG_ERR = 0x9210
REG_NGP = 0x9211
ACK = 0x9100


def load(path):
    with open(path) as f:
        rows = json.load(f)
    sent = {}
    answers = {}
    for row in rows:
        data = bytes.fromhex(row["hex"])
        if row["direction"] == "S>R":
            sent.setdefault(row["case"], []).append(data)
        elif data:
            # A timeout is recorded as an empty answer; treat it as "no answer".
            answers.setdefault(row["case"], []).append(data)
    return rows, sent, answers


def type_of(data):
    return int.from_bytes(data[:2], "big") if len(data) >= 2 else None


def ack_sequences(data):
    """Reject truncated and non-word-aligned ACK frames."""
    if type_of(data) != ACK or len(data) < 8 or (len(data) - 4) % 4:
        return []
    return [
        int.from_bytes(data[4 + 4 * i:8 + 4 * i], "big")
        for i in range((len(data) - 4) // 4)
    ]


def test_ack_sequences_rejects_malformed_frames():
    assert ack_sequences(b"") == []
    assert ack_sequences(ACK.to_bytes(2, "big") + bytes(5)) == []
    assert ack_sequences(ACK.to_bytes(2, "big") + bytes(6)) == [0]


def main():
    if len(sys.argv) == 2 and sys.argv[1] == "--self-test":
        test_ack_sequences_rejects_malformed_frames()
        print("check_probe: self-test passed")
        return 0
    rows, sent, answers = load(sys.argv[1])
    failures = []

    def check(rule, case, ok, detail=""):
        if ok:
            print(f"ok   {rule:12} {case}")
        else:
            print(f"FAIL {rule:12} {case}: {detail}")
            failures.append(rule)

    def first(case):
        a = answers.get(case)
        return a[0] if a else b""

    # REG-05: unknown group from an unknown address -> REG_NGP.
    check("REG-05", "reg2 with an unknown id", type_of(first("reg2-unknown")) == REG_NGP,
          first("reg2-unknown")[:2].hex())

    # REG-16: the REG2 answer echoes the sender's 128-byte half.
    reg1_sent = sent["reg1"][0]
    reg2_answer = first("reg1")
    check("REG-16", "REG1 -> REG2",
          type_of(reg2_answer) == REG2 and len(reg2_answer) == 258
          and reg2_answer[2:130] == reg1_sent[2:130],
          f"len={len(reg2_answer)} type={type_of(reg2_answer)}")

    # REG-13: the receiver half is fresh and not the sender's.
    check("REG-13", "receiver id is its own",
          len(reg2_answer) == 258 and reg2_answer[130:258] != reg1_sent[2:130],
          "the receiver half equals the sender half")

    # SEC-07: the REG2 answer is not longer than the REG1 request.
    check("SEC-07", "the answer is not longer",
          len(reg2_answer) <= len(reg1_sent), f"{len(reg2_answer)} > {len(reg1_sent)}")

    # REG-07: a matching REG2 gets REG3. REG-08: a second link, same ids, too.
    check("REG-07", "REG2 -> REG3", type_of(first("reg2-join-a")) == REG3,
          first("reg2-join-a")[:2].hex())
    check("REG-08", "a second REG2 gets REG3", type_of(first("reg2-join-b")) == REG3,
          first("reg2-join-b")[:2].hex())

    # REG-09: REG1 from a registered address -> REG_ERR.
    check("REG-09", "REG1 from a registered address -> REG_ERR",
          type_of(first("reg1-dup")) == REG_ERR, first("reg1-dup")[:2].hex())

    # FMT-01: a short REG1 creates nothing and gets no answer.
    check("FMT-01", "short REG1 -> silence", not answers.get("reg1-short"))

    # KA-02/KA-03: every keepalive form is echoed byte for byte.
    for case in [c for c in sent if c.startswith("ka-")]:
        check("KA-02", case, first(case) == sent[case][0],
              f"echo={first(case).hex()}")

    # ACK-02/05: ten packets -> one 44-byte ACK with ten sequence numbers.
    ack = first("ack-after-10")
    expected = [0x1000 + i for i in range(10)]
    got = ack_sequences(ack)
    check("ACK-02", "ten packets -> one ACK",
          type_of(ack) == ACK and len(ack) == 44, f"len={len(ack)}")
    check("ACK-05", "one sequence number per packet, in order", got == expected, str(got))
    check("FMT-05", "reserved is zero", ack[2:4] == b"\x00\x00", ack[2:4].hex())

    # ACK-02: a partial batch is not sent early.
    check("ACK-02", "five packets -> no ACK", not answers.get("ack-after-5"))
    resumable = first("ack-after-15")
    expected_resumable = [0x1014 + i for i in range(10)]
    check("ACK-05", "a partial batch resumes and flushes with five more",
          type_of(resumable) == ACK and len(resumable) == 44
          and ack_sequences(resumable) == expected_resumable,
          str(ack_sequences(resumable)))

    # ACK-07: the second batch on link b is acknowledged on that link, with
    # its sequence numbers in arrival order.
    fanout = first("ack-fanout-b")
    expected_fanout = [0x100A + i for i in range(10)]
    got_fanout = ack_sequences(fanout)
    check("ACK-07", "second link ACK carries its ten sequence numbers",
          type_of(fanout) == ACK and len(fanout) == 44 and got_fanout == expected_fanout,
          str(got_fanout))
    check("ACK (OBS)", "ACK goes only to the acknowledged link",
          not answers.get("ack-fanout-a"), first("ack-fanout-a").hex())

    # ACK-05: sequence numbers are 31-bit and wrap; the ACK masks the top bit.
    wrap = first("ack-wrap")
    expected_wrap = [(0x7FFFFFF8 + i) & 0x7FFFFFFF for i in range(10)]
    check("ACK-05", "wrapped sequence numbers stay in order with the top bit masked",
          type_of(wrap) == ACK and len(wrap) == 44 and ack_sequences(wrap) == expected_wrap,
          str(ack_sequences(wrap)))

    # ACK-01/05, D-6: repeats are packets too and each enters the ACK batch.
    repeats = first("ack-repeats")
    check("ACK-01", "repeated sequence numbers all enter the ACK",
          type_of(repeats) == ACK and len(repeats) == 44
          and ack_sequences(repeats) == [0x2000] * 10,
          str(ack_sequences(repeats)))

    # FMT-02: a REG2 of the wrong length gets no REG3.
    check("FMT-02", "short REG2 -> silence", not answers.get("reg2-short"))

    # REG-05: an unknown receiver id from a registered address gets REG_NGP.
    check("REG-05", "REG2 with an unknown receiver id -> REG_NGP",
          type_of(first("reg2-wrong-id")) == REG_NGP, first("reg2-wrong-id")[:2].hex())

    # Group id is both halves: a REG2 with the wrong sender half does not join.
    check("GROUP-ID", "wrong sender half -> no REG3",
          type_of(first("reg2-wrong-sender")) != REG3, first("reg2-wrong-sender")[:2].hex())

    # DATA-02: SRT control and maximum-size data are forwarded, never answered
    # as if they were SRTLA protocol messages.
    for case in ("srt-control", "big-data"):
        check("DATA-02", f"{case} gets no SRTLA answer", not answers.get(case), first(case).hex())

    print()
    if failures:
        print(f"conformance: {len(failures)} rule(s) failed: {sorted(set(failures))}")
        return 1
    print("conformance: every asserted rule holds")
    return 0


if __name__ == "__main__":
    sys.exit(main())
