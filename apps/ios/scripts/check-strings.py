#!/usr/bin/env python3
"""Reports texts of the iOS string catalogs that lack a German translation,
and German translations whose placeholders do not match the English key.

English is the source language (the key, or the en value where one is
set); German is the translation. Keys marked shouldTranslate=false are
skipped. Exit status 1 when something is missing.

    apps/ios/scripts/check-strings.py
"""
import glob
import json
import os
import re
import sys

ios = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..")
SPEC = re.compile(r"%(?:(\d+)\$)?[-+ #0]*\d*(?:\.\d+)?(?:hh|h|ll|l|q|z|t|j|L)?[@dDiuUxXoOfFeEgGcCsSpaA]")


def placeholders(s):
    out = []
    for i, m in enumerate(SPEC.finditer(s.replace("%%", ""))):
        pos = int(m.group(1)) if m.group(1) else i + 1
        out.append((pos, re.sub(r"^%\d+\$", "%", m.group(0))))
    return sorted(out)


def values(loc):
    if "stringUnit" in loc:
        return [loc["stringUnit"].get("value", "")]
    if "stringSet" in loc:
        return loc["stringSet"].get("values", [])
    if "variations" in loc:
        return [v for var in loc["variations"].values() for x in var.values() for v in values(x)]
    return []


bad = 0
for path in sorted(glob.glob(os.path.join(ios, "**", "*.xcstrings"), recursive=True)):
    if "/.build/" in path or "DerivedData" in path:
        continue
    doc = json.load(open(path, encoding="utf-8"))
    rel = os.path.relpath(path, ios)
    if doc.get("sourceLanguage") != "en":
        print(f"{rel}: source language is {doc.get('sourceLanguage')}, not en")
        bad += 1
    shortcuts = os.path.basename(path) == "AppShortcuts.xcstrings"
    for key, entry in doc["strings"].items():
        if entry.get("shouldTranslate") is False:
            continue
        locs = entry.get("localizations", {})
        de = values(locs.get("de", {}))
        if not de or not all(v.strip() for v in de):
            print(f"{rel}: no German for {key!r}")
            bad += 1
            continue
        if shortcuts:
            if any("${applicationName}" not in v for v in de):
                print(f"{rel}: German phrase without ${{applicationName}} for {key!r}")
                bad += 1
            continue
        en = values(locs["en"]) if "en" in locs else [key]
        want = placeholders(en[0])
        for v in de:
            if placeholders(v) != want:
                print(f"{rel}: placeholders differ for {key!r}: {v!r}")
                bad += 1

if bad:
    print(f"{bad} problem(s)")
    sys.exit(1)
print("string catalogs: ok")
