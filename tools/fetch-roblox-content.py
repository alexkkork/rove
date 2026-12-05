#!/usr/bin/env python3
"""Download the Roblox files Rove reads from its content folder.

Rove's repository holds none of Roblox's scripts. The ones a client world uses
(rust-client/src/roblox_content_manifest.json lists them: path, size, SHA-256)
are read at run time from the content folder, ROBLOX_CONTENT_DIR. This script
fetches each listed file from the public MaximumADHD/Roblox-Client-Tracker
repository at the commit the manifest pins, checks its size, SHA-256 and git
blob hash, and writes it where Rove looks for it:

    CONTENT_DIR/<set folder>/<path>     e.g. core-scripts/0.745.0.7451137/Modules/Common/CommonUtil.lua

usage: fetch-roblox-content.py [--optional] [--set NAME]... [--check] [CONTENT_DIR]

  CONTENT_DIR   defaults to $ROBLOX_CONTENT_DIR
  --set NAME    only this set (may be given more than once); default: every
                set that is not marked optional
  --optional    also the sets marked optional in the manifest
  --check       download nothing: report whether the files on disk match

A file that is already there and matches is left alone. Nothing is written
unless it matches. Exit status 0 when every chosen file is in place.
"""
import argparse
import hashlib
import json
import os
import sys
import tempfile
import urllib.request

MANIFEST = os.path.join(
    os.path.dirname(os.path.dirname(os.path.abspath(__file__))),
    "rust-client", "src", "roblox_content_manifest.json",
)
MAX_BYTES = 1024 * 1024


def plain(path):
    parts = path.split("/")
    return bool(path) and "\\" not in path and ":" not in path and all(p not in ("", ".", "..") for p in parts)


def matches(data, row):
    if len(data) != row["bytes"] or hashlib.sha256(data).hexdigest() != row["sha256"]:
        return False
    blob = hashlib.sha1(b"blob %d\0" % len(data) + data).hexdigest()
    return blob == row.get("git_blob_sha1", blob)


def on_disk(path, row):
    try:
        if os.path.getsize(path) != row["bytes"]:
            return False
        with open(path, "rb") as handle:
            return matches(handle.read(), row)
    except OSError:
        return False


def download(url, limit):
    request = urllib.request.Request(url, headers={"User-Agent": "fetch-roblox-content"})
    with urllib.request.urlopen(request, timeout=60) as response:
        return response.read(limit + 1)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("content_dir", nargs="?", default=os.environ.get("ROBLOX_CONTENT_DIR"))
    parser.add_argument("--set", action="append", dest="sets")
    parser.add_argument("--optional", action="store_true")
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    if not args.content_dir:
        parser.error("give the content folder, or set ROBLOX_CONTENT_DIR")

    with open(MANIFEST, encoding="utf-8") as handle:
        manifest = json.load(handle)
    sets = manifest["sets"]
    for name in args.sets or []:
        if name not in sets:
            parser.error("no set %r in the manifest (it has: %s)" % (name, ", ".join(sorted(sets))))
    chosen = args.sets or [name for name in sorted(sets) if args.optional or not sets[name].get("optional")]

    failed = 0
    for name in chosen:
        entry = sets[name]
        present = fetched = 0
        for row in entry["files"]:
            if not (plain(entry["folder"]) and plain(row["path"]) and 0 < row["bytes"] <= MAX_BYTES):
                sys.exit("the manifest entry %s %s is not usable" % (name, row["path"]))
            target = os.path.join(args.content_dir, *entry["folder"].split("/"), *row["path"].split("/"))
            if on_disk(target, row):
                present += 1
                continue
            if args.check:
                print("%s: %s is missing or not the pinned file" % (name, target))
                failed += 1
                continue
            url = "https://raw.githubusercontent.com/%s/%s/%s/%s" % (
                manifest["repository"], entry["commit"], entry["repository_root"], row["path"])
            try:
                data = download(url, row["bytes"])
            except OSError as error:
                print("%s: could not download %s: %s" % (name, url, error))
                failed += 1
                continue
            if not matches(data, row):
                print("%s: %s is not the pinned file; not written" % (name, url))
                failed += 1
                continue
            os.makedirs(os.path.dirname(target), exist_ok=True)
            handle, partial = tempfile.mkstemp(dir=os.path.dirname(target), prefix=".fetch-")
            with os.fdopen(handle, "wb") as out:
                out.write(data)
            os.chmod(partial, 0o644)
            os.replace(partial, target)
            fetched += 1
        folder = os.path.join(args.content_dir, *entry["folder"].split("/"))
        print("%s: %d of %d files in %s (%d downloaded)" % (name, present + fetched, len(entry["files"]), folder, fetched))
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
