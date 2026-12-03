#!/usr/bin/env python3
"""Write the Tauri updater feed (latest.json) for one macOS release.

The app reads it from
https://github.com/MrF1ow/Arbor/releases/latest/download/latest.json
(see plugins.updater in desktop/src-tauri/tauri.conf.json).
"""
import argparse
import json
from datetime import datetime, timezone
from pathlib import Path


def main() -> None:
    p = argparse.ArgumentParser()
    p.add_argument("--version", required=True, help="e.g. 0.7.0 (no leading v)")
    p.add_argument("--url", required=True, help="download URL of the .app.tar.gz")
    p.add_argument("--sig-file", required=True, type=Path)
    p.add_argument("--notes-file", type=Path)
    p.add_argument("--out", required=True, type=Path)
    a = p.parse_args()

    notes = a.notes_file.read_text().strip() if a.notes_file and a.notes_file.exists() else ""
    feed = {
        "version": a.version.removeprefix("v"),
        "notes": notes,
        "pub_date": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "platforms": {
            "darwin-aarch64": {
                "signature": a.sig_file.read_text().strip(),
                "url": a.url,
            }
        },
    }
    a.out.write_text(json.dumps(feed, indent=2) + "\n")


if __name__ == "__main__":
    main()
