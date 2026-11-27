#!/usr/bin/env python3
"""Fills a test archive with recordings for the performance tests.

  perf-fill.py DB N    adds N finished recordings (schnipsel, memos and
                       gespräche, one transcript each, no audio files) to the
                       nurvoice.db a test daemon created; created_at runs back
                       one hour per recording from now

The texts are made of a fixed word list, so every run builds the same archive.
"""
import json
import random
import sqlite3
import sys
import time

WORDS = (
    "the client drops the websocket connection and does not reconnect cleanly after the "
    "deploy so we roll back first then look at the migration and the feature flag on monday "
    "morning before the release goes out to everyone"
).split()


def main():
    db, n = sys.argv[1], int(sys.argv[2])
    rnd = random.Random(662)
    con = sqlite3.connect(db, timeout=10)
    now = int(time.time())
    kinds = ["snippet"] * 6 + ["memo"] * 3 + ["meeting"]
    with con:
        for i in range(n):
            kind = kinds[i % len(kinds)]
            words = {"snippet": 18, "memo": 160, "meeting": 900}[kind]
            text = " ".join(rnd.choice(WORDS) for _ in range(words))
            created = now - 3600 * (i + 1)
            cur = con.execute(
                "INSERT INTO recordings (kind, project_id, created_at, duration_ms, status) VALUES (?, 1, ?, ?, 'done')",
                (kind, created, words * 400),
            )
            rid = cur.lastrowid
            con.execute(
                "INSERT INTO transcripts (recording_id, created_at, model, params, raw_text, text, segments, elapsed_ms)"
                " VALUES (?, ?, 'ggml-large-v3-turbo-q8_0', ?, ?, ?, '[]', 300)",
                (rid, created, json.dumps({"beam_size": 5}), text, text),
            )
    con.close()


if __name__ == "__main__":
    main()
