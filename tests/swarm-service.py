#!/usr/bin/env python3
"""A stand-in for nurvoiced that knows a whole swarm, for tests/ui-swarm.sh.

  swarm-service.py SOCKET CASE LANG LOG

Speaks what the app uses of both languages on the daemon's socket: the IPC
lines and the owner's HTTP calls under /local/v1. Devices and rules have the
shape of crates/nurvoice-proto/tests/data/swarm/*.json; the cases "contract"
and "today" send those very files, only with their times moved to now.
Every change the app asks for is a line in LOG (method, path, body, status).

CASE is one or more words joined by "+":
  swarm      eight devices, guests, one own pairing outside the list
  contract   devices.json            today   devices-without-rules.json
  alone      this device only        off     alone, the node switched off
  broken     a sync that failed      apart   no other device answers
  refuse     every change is answered with 503
  removed    the open device is gone when it is to be removed (404)
  old        a daemon from before the HTTP calls
  names      the names people give their devices, and rules that wait
  long       names that fit in no line
  longest    the longest name a device can have (MAX_NAME)
  restarted  the service has not synced since its start
  called     the others call this device, it calls nobody
  partner    alone, with a partner only the configuration knows
  slow       a change is answered after 2 s
  gone@4     the device Echo is gone 4 s after the start
  new@4      another one comes in front of the others then
  dies@4     the service ends then
  paired@4   the ticket for "Rot" is redeemed then
"""
import copy
import json
import os
import pathlib
import socket
import sys
import threading
import time

DATA = pathlib.Path(__file__).resolve().parent.parent / "crates/nurvoice-proto/tests/data/swarm"
SOCKET, CASE, LANG, LOG = sys.argv[1], set(sys.argv[2].split("+")), sys.argv[3], sys.argv[4]
NOW = int(time.time())
MIN, HOUR, DAY = 60, 3600, 86400
LOCK = threading.Lock()
STREAMS = []
REVISION = [1]


def t(de, en):
    return de if LANG == "de" else en


def example(name):
    return json.loads((DATA / name).read_text())


def moved(d):
    """The example's newest time becomes a minute ago; the distances stay."""
    times = [v for x in d["devices"] for v in [x["last_seen_ms"]] if v] + [d["sync"]["last_ok_ms"] or 0]
    by = (NOW - MIN) * 1000 - max(times)
    for x in d["devices"]:
        if x["last_seen_ms"]:
            x["last_seen_ms"] += by
    if d["sync"]["last_ok_ms"]:
        d["sync"]["last_ok_ms"] += by
    return d


def device(n, name, kind, tasks, seen=None, share=True, receive=True, pending=None):
    server = kind == "server"
    status = lambda missing: None if server else {"effective": not missing, "pending_devices": missing or []}
    return {
        "id": f"0b6c1f2e-5a51-4c7e-9a70-1d2f3a4b5c{n:02x}", "name": name, "local": n == 1, "kind": kind,
        "profile": "gpu" if server else "mobile" if kind in ("iphone", "ipad") else "desktop",
        "tasks": tasks, "reachable": True if seen is None else None,
        "last_seen_ms": None if n == 1 else (NOW if seen is None else seen) * 1000,
        "share_new": None if server else share, "receive": None if server else receive,
        "share_new_status": status(None), "receive_status": status(pending),
        "editable": n == 1 or (not server and (share or receive)),
    }


def morning(days=0):
    """08:15 on a day before today, so the pictures look the same all day."""
    lt = time.localtime(NOW - days * DAY)
    at = int(time.mktime((lt.tm_year, lt.tm_mon, lt.tm_mday, 8, 15, 0, 0, 0, -1)))
    return min(at, NOW - 10 * MIN)


def swarm():
    d = [
        device(1, "Atelier", "pc", ["compute", "collection"]),
        device(2, "Kiesel", "iphone", ["record", "collection"]),
        device(3, "Folio", "ipad", ["record", "collection"], seen=morning()),
        device(4, "Falter", "laptop", ["compute", "collection"], share=False, receive=False),
        device(5, "Echo", "server", ["compute"]),
        device(6, "Lotse", "server", ["router", "cache"]),
        device(7, "Mohn", "iphone", ["record", "collection"], seen=morning(500), receive=False),
        device(8, "Depot", "server", ["compute", "router", "collection"]),
    ]
    d[6]["receive_status"] = {"effective": False, "pending_devices": [d[2]["id"]]}
    return {"devices": d, "sync": {"running": False, "last_ok_ms": morning() * 1000, "failures": []}}


if "contract" in CASE:
    STATE = moved(example("devices.json"))
elif "today" in CASE:
    STATE = example("devices-without-rules.json")
    STATE["sync"]["running"] = False
else:
    STATE = swarm()
if CASE & {"alone", "off", "partner"}:
    STATE["devices"] = STATE["devices"][:1]
    STATE["sync"]["last_ok_ms"] = None
if "broken" in CASE:
    f = STATE["devices"][3]
    STATE["sync"]["failures"] = [{"device": f["id"], "name": f["name"], "reason": "failed", "message": "HTTP 502", "at_ms": NOW * 1000}]
if "apart" in CASE:
    for f in STATE["devices"][1:]:
        f["reachable"] = False
        f["last_seen_ms"] = f["last_seen_ms"] or morning() * 1000
    STATE["sync"]["failures"] = [
        {"device": f["id"], "name": f["name"], "reason": "unreachable", "message": "timed out", "at_ms": NOW * 1000}
        for f in STATE["devices"][1:3]
    ]

if CASE & {"names", "long"}:
    if "names" in CASE:
        names = {0: t("Wohnzimmer-PC", "Living room PC"), 1: t("iPhone von Annemarie", "Annemarie’s iPhone"),
                 2: t("iPad von Annemarie", "Annemarie’s iPad"), 3: t("Laptop Arbeitszimmer", "Study laptop")}
    else:
        names = {0: "Atelier im Dachgeschoss mit dem großen Bildschirm am Fenster",
                 1: "Telefon von Annemarie-Charlotte aus der Kostümwerkstatt im Erdgeschoss",
                 2: "Folio aus dem großen Probenraum im Nebengebäude",
                 3: "Falterlaptopausderrequisitenkammerimuntergeschosslinks0123456789",
                 4: "echo-rechenserver-im-keller-hinter-der-werkstatt-neben-dem-heizungsraum"}
    for i, n in names.items():
        STATE["devices"][i]["name"] = n
    waiting = lambda *who: {"effective": False, "pending_devices": [STATE["devices"][i]["id"] for i in who]}
    STATE["devices"][0].update(receive=False, receive_status=waiting(1, 2, 3))
    STATE["devices"][3].update(receive_status=waiting(1, 2, 6))
if "longest" in CASE:
    STATE["devices"][1]["name"] = "Telefon von Annemarie-Charlotte aus der Kostümwerkstatt im Erdgeschoss links neben der Bühne vorne"
if "restarted" in CASE:
    STATE["sync"]["last_ok_ms"] = None
if CASE & {"called", "partner"}:
    STATE["sync"]["last_ok_ms"] = (NOW - HOUR) * 1000 if "partner" in CASE else None

ME = STATE["devices"][0]["id"]
CLIENTS = [] if CASE & {"alone", "off", "partner", "contract", "today"} else [
    {"name": "Kiesel", "own": True, "created_at": NOW - 90 * DAY, "last_seen": NOW - MIN, "device": STATE["devices"][1]["id"]},
    {"name": t("Altes Telefon", "Old phone"), "own": True, "created_at": NOW - 400 * DAY, "last_seen": morning(30)},
    {"name": "Papierboot", "own": False, "created_at": NOW - 9 * DAY, "last_seen": morning()},
]


def recording(n, at, kind, secs, title, text, shared, origin=None):
    mine = origin is None
    return {
        "id": n, "kind": kind, "project_id": 1, "created_at": at, "duration_ms": secs * 1000, "status": "done",
        "preview": text, "text": None, "shown_transcript": n, "title": title, "summary": None, "ai_status": "off",
        "ai_error": None, "meeting": None, "tags": [], "note": None,
        "share": {
            "recording": str(n), "shared": shared, "override_shared": None, "editable": mine, "made_here": mine,
            "origin": ME if mine else origin["id"], "origin_name": None if mine else origin["name"],
        },
    }


def recordings():
    by = {d["name"]: d for d in STATE["devices"]}
    noon = morning() + 0
    other = by.get("Folio") or STATE["devices"][2 if CASE & {"names", "long"} else -1]
    phone = by.get("Kiesel") or by.get("Mohn") or other
    return [
        recording(46, noon - 5 * MIN, "memo", 136, t("Lichtprobe", "Lighting test"), t(
            "Die kleine Bühne steht jetzt am Fenster. Das Licht fällt von der Seite auf den Vorhang, so kommt die Struktur vom Stoff viel besser raus.",
            "The small stage is by the window now. Light falls on the curtain from the side, which brings out the texture of the fabric."), False),
        recording(45, noon - 50 * MIN, "meeting", 872, t("Wochenplanung", "Weekly plans"), t(
            "Am Mittwoch kommt der Stoff für die Vorhänge.", "The fabric for the curtains arrives on Wednesday."), True),
        recording(44, noon - 95 * MIN, "memo", 48, t("Aufbau", "Setup"), t(
            "Für die Stellwände brauchen wir vier Klemmen.", "We need four clamps for the partitions."), True, other),
        recording(43, noon - DAY + 9 * HOUR, "memo", 85, t("Neue Tonspur", "New audio track"), t(
            "Erst die Stadtgeräusche, dann das Klavier.", "Street sounds first, then the piano."), False),
        recording(42, noon - DAY + 7 * HOUR, "meeting", 1927, t("Generalprobe", "Dress rehearsal"), t(
            "Der Einlass beginnt eine halbe Stunde früher.", "The doors open half an hour earlier."), True, phone),
        recording(41, noon - DAY + 4 * HOUR, "memo", 38, t("Notiz fürs Plakat", "Poster idea"), t(
            "Vielleicht reicht schon ein einzelner blauer Kreis.", "One blue circle might be enough."), True),
    ]


ROWS = recordings()


def status():
    node = "off" not in CASE
    failed = {f["device"]: f for f in STATE["sync"]["failures"]}
    calls = [] if "called" in CASE else STATE["devices"][1:3]
    net = {
        "lan": {"bonjour": True, "addrs": ["192.0.2.20:47321"]},
        "relay": {"configured": True, "connected": "https://relay.example.org/", "last_error": None},
        "bridge": None, "push": None, "syncing": STATE["sync"]["running"], "devices_revision": REVISION[0],
        "peers": [
            {"name": d["name"], "device": d["id"], "last_ok": NOW - HOUR, "last_try": NOW,
             "last_error": failed[d["id"]]["message"] if d["id"] in failed else None,
             "unreachable": d["id"] in failed and failed[d["id"]]["reason"] == "unreachable"}
            for d in calls
        ],
    }
    if "partner" in CASE:
        net["peers"] = [{"name": "https://192.0.2.31:7473/", "device": None, "last_ok": NOW - HOUR, "last_try": NOW,
                         "last_error": None, "unreachable": False}]
    return {
        "short_recording": False, "long_recording": False, "mic_test": False, "queued_job_running": None,
        "gpu_idle_secs": None, "last_gpu_util": None, "last_vram_free_mb": None,
        "hotkeys": {"state": "keyboards", "count": 1}, "keyboards": 1, "net": net if node else None,
    }


def push(kind, data):
    line = (json.dumps({"v": 1, "event": {"type": kind, "data": data}}) + "\n").encode()
    for s in STREAMS[:]:
        try:
            s.sendall(line)
        except OSError:
            STREAMS.remove(s)


def changed():
    REVISION[0] += 1
    push("Status", status())


def note(method, path, body, code):
    if method != "GET":
        with open(LOG, "a") as f:
            f.write(json.dumps({"method": method, "path": path, "body": body, "status": code}) + "\n")


class Refused(Exception):
    pass


def refuse(code, kind, message):
    raise Refused(code, {"error": {"code": kind, "message": message, "type": "invalid_request_error"}})


def http(method, path, body):
    parts = path.removeprefix("/local/v1/").split("/")
    changes = method in ("PATCH", "PUT", "DELETE")
    if changes and "refuse" in CASE:
        refuse(503, "busy", t("noch nicht verfügbar", "not available yet"))
    if parts[0] == "devices":
        if len(parts) == 1 or parts[1] == "refresh":
            return STATE
        d = next((d for d in STATE["devices"] if d["id"] == parts[1]), None)
        if changes and "removed" in CASE and d:
            STATE["devices"].remove(d)
            d = None
        if d is None:
            refuse(404, "not_found", "no such device")
        if method == "DELETE":
            if d["local"]:
                refuse(400, "bad_request", "cannot remove this device locally")
            STATE["devices"].remove(d)
            CLIENTS[:] = [c for c in CLIENTS if c.get("device") != d["id"]]
            changed()
            return {"listed": True, "told": 0}
        if d["kind"] == "server" or any(v and not d["local"] and not d[k] for k, v in body.items()):
            refuse(403, "forbidden", "only the device itself can loosen a rule")
        away = [x["id"] for x in STATE["devices"] if not x["reachable"] and x is not d]
        for k, v in body.items():
            d[k] = v
            d[k + "_status"] = {"effective": not away, "pending_devices": away}
        d["editable"] = d["local"] or d["share_new"] or d["receive"]
        changed()
        return {k: d[k] for k in ("share_new", "receive", "share_new_status", "receive_status")}
    if parts[0] == "recordings":
        r = next((r for r in ROWS if str(r["id"]) == parts[1]), None)
        if r is None:
            refuse(404, "not_found", "no such recording")
        if method == "PUT":
            if not r["share"]["editable"]:
                refuse(403, "forbidden", "only the device that made a recording decides about it")
            r["share"].update(shared=body["shared"], override_shared=body["shared"])
            push("Recording", r)
        return r["share"]
    refuse(404, "not_found", "unknown path")


def ipc(req):
    method, p = req["method"], req.get("params") or {}
    ok = lambda kind, data=None: {"ok": {"type": kind} if data is None else {"type": kind, "data": data}}
    if method == "Ping":
        return ok("Pong", {"protocol": 1, "daemon": "test", "pid": os.getpid()})
    if method == "Status":
        return ok("Status", status())
    if method == "List":
        q = (p.get("query") or "").lower()
        rows = [] if p.get("before") else [r for r in ROWS if q in (r["title"] + r["preview"]).lower()]
        return ok("Recordings", rows)
    if method == "Transcripts":
        r = next(r for r in ROWS if r["id"] == p["id"])
        return ok("Transcripts", [{"id": r["id"], "created_at": r["created_at"], "model": "ggml-large-v3-turbo-q8_0.bin",
                                   "params": {"beam_size": 5}, "text": r["preview"], "segments": [], "elapsed_ms": 900}])
    if method == "PairedClients" and "off" not in CASE:
        return ok("PairedClients", CLIENTS)
    if method == "Pair":
        note(method, p["name"], {"own": p["own"]}, 200)
        code = "NV1" + "EXAMPLE" * 20
        return ok("Pairing", {"uri": "NURVOICE://PAIR/" + code, "code": code, "node": "Atelier", "client": p["name"],
                              "expires_at": int(time.time()) + 600, "valid_for_secs": 600})
    if method == "Unpair":
        note(method, p["name"], None, 200)
        CLIENTS[:] = [c for c in CLIENTS if c["name"] != p["name"]]
        return ok("Done")
    if method == "SyncNow":
        if "called" in CASE:
            note(method, "", None, 500)
            return {"err": {"kind": "Failed", "message": t("kein anderes gerät zum abgleichen eingerichtet.", "no other device is set up to sync with.")}}
        note(method, "", None, 200)
        STATE["sync"].update(failures=[], last_ok_ms=int(time.time() * 1000))
        changed()
        return ok("Done")
    return {"err": {"kind": "Failed", "message": f"{method}: not in this test service"}}


def serve(s):
    f = s.makefile("rb")
    while line := f.readline().decode():
        words = line.split()
        if len(words) == 3 and words[2].startswith("HTTP/"):
            if "old" in CASE:
                s.sendall(b'{"v":1,"err":{"kind":"InvalidArgs","message":"not JSON"}}\n')
                return
            length = 0
            while (h := f.readline().decode().strip()):
                k, _, v = h.partition(":")
                length = int(v) if k.lower() == "content-length" else length
            body = json.loads(f.read(length)) if length else None
            if "slow" in CASE and words[0] != "GET":
                time.sleep(2)
            with LOCK:
                try:
                    code, answer = 200, copy.deepcopy(http(words[0], words[1], body))
                except Refused as e:
                    code, answer = e.args
                note(words[0], words[1], body, code)
            s.sendall(f"HTTP/1.0 {code} X\r\nContent-Type: application/json\r\n\r\n{json.dumps(answer)}".encode())
            return
        req = json.loads(line)
        with LOCK:
            if req["method"] == "Subscribe":
                s.sendall(b'{"v":1,"ok":{"type":"Done"}}\n')
                STREAMS.append(s)
                push("Status", status())
                continue
            answer = {"v": 1, **ipc(req)}
        s.sendall((json.dumps(answer) + "\n").encode())


def client(s):
    try:
        serve(s)
    except OSError:
        pass
    if s not in STREAMS:
        s.close()


def later(word):
    """A case with a time, "gone@4": done that many seconds after the start."""
    what, seconds = word.split("@")

    def act():
        with LOCK:
            if what == "dies":
                os._exit(0)
            if what == "paired":
                CLIENTS.append({"name": "Rot", "own": True, "created_at": int(time.time()), "last_seen": None})
            elif what == "gone":
                STATE["devices"][:] = [d for d in STATE["devices"] if d["name"] != "Echo"]
            else:
                STATE["devices"].insert(1, device(9, "Neuling", "pc", ["compute"]))
            changed()

    threading.Timer(float(seconds), act).start()


for case in CASE:
    if "@" in case:
        later(case)
pathlib.Path(SOCKET).unlink(missing_ok=True)
server = socket.socket(socket.AF_UNIX)
server.bind(SOCKET)
server.listen(16)
print("ready", flush=True)
while True:
    conn, _ = server.accept()
    threading.Thread(target=client, args=(conn,), daemon=True).start()
