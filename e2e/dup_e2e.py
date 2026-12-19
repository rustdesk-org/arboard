"""How many times does the host send one copy? (rustdesk `--server` + direct-IP controller)

Each case copies on the host clipboard N times, with a different content each time, and counts:
- the clipboard changes Windows reported for that copy (cbmon.py, which never opens the clipboard);
- the multi_clipboards messages this controller received for it;
- whether the writer reported an error.

  python dup_e2e.py            log in to 127.0.0.1:21118 (password in RD_PW) and run every case
  python dup_e2e.py baseline   the same writers with no RustDesk running: changes and writer errors only
"""
import collections
import hashlib
import json
import os
import subprocess
import sys
import time

import zstandard

import exp
import message_pb2 as pb
from clip_e2e import Conn, login

HERE = os.path.dirname(os.path.abspath(__file__))
MON = os.path.join(HERE, "cbmon.jsonl")


def ps(kind, w, h, seed):
    p = subprocess.run(["powershell.exe", "-NoProfile", "-STA", "-ExecutionPolicy", "Bypass", "-File",
                        os.path.join(HERE, "winforms_set.ps1"), "-Kind", kind, "-W", str(w), "-H", str(h),
                        "-Seed", str(seed)], capture_output=True, text=True, timeout=180)
    return (p.stdout + p.stderr).strip().replace("\n", " | ")[-300:]


def direct_text(seed):
    data = f"direct text {seed}".encode("utf-16-le") + b"\0\0"
    return f"placed={exp.place_global(13, data)}"


CASES = [
    ("winforms-image-64x32", 10, lambda i: ps("image", 64, 32, i)),
    ("winforms-image-1920x1080", 5, lambda i: ps("image", 1920, 1080, i)),
    ("winforms-text", 10, lambda i: ps("text", 0, 0, i)),
    ("set-clipboard-text", 5, lambda i: ps("settext", 0, 0, i)),
    ("direct-dib", 5, lambda i: exp.place("dibrgb")),
    ("direct-text", 5, direct_text),
]


def clip_summary(c):
    content = c.content
    if c.compress:
        content = zstandard.ZstdDecompressor().decompress(content, max_output_size=1 << 28)
    name = pb.ClipboardFormat.Name(c.format)
    size = f" {c.width}x{c.height}" if c.width else ""
    return f"{name}{size} {hashlib.sha256(content).hexdigest()[:10]}"


def changes(t0, t1):
    out = []
    with open(MON, encoding="utf-8") as f:
        for line in f:
            e = json.loads(line)
            if "seq" in e and t0 <= e["t"] <= t1:
                out.append(e)
    return out


def main():
    baseline = len(sys.argv) > 1 and sys.argv[1] == "baseline"
    if os.path.exists(MON):
        os.remove(MON)
    mon = subprocess.Popen([sys.executable, os.path.join(HERE, "cbmon.py"), MON])
    time.sleep(2)
    conn = None
    if not baseline:
        conn = Conn(21118)
        status = login(conn)
        if status != "ok":
            print(f"login: {status}")
            return 1
        conn.pump(5)
    report = {}
    for name, n, write in CASES:
        rows = []
        for i in range(1, n + 1):
            if conn:
                conn.pump(3)
                conn.clips.clear()
            else:
                time.sleep(3)
            t0 = time.time()
            log = write(i)
            if conn:
                conn.pump(6)
            else:
                time.sleep(6)
            t1 = time.time()
            ch = changes(t0, t1)
            row = {"writer": log, "changes": len(ch),
                   "change_gaps_ms": [round((b["t"] - a["t"]) * 1000) for a, b in zip(ch, ch[1:])],
                   "change_formats": [e["formats"] for e in ch], "owners": [e["owner"] for e in ch]}
            if conn:
                row["sends"] = len(conn.clips)
                row["received"] = [[clip_summary(c) for c in m] for m in conn.clips]
            rows.append(row)
        summary = {
            "changes_per_copy": dict(collections.Counter(r["changes"] for r in rows)),
            "writer_errors": sum("error" in r["writer"] for r in rows),
        }
        if conn:
            summary["sends_per_copy"] = dict(collections.Counter(r["sends"] for r in rows))
            summary["repeated_sends_identical"] = sum(
                1 for r in rows if r["sends"] > 1 and all(m == r["received"][0] for m in r["received"]))
        gaps = [g for r in rows for g in r["change_gaps_ms"]]
        if gaps:
            summary["change_gap_ms_max"] = max(gaps)
        report[name] = {"summary": summary, "rows": rows}
        print(f"{'baseline' if baseline else 'session'} {name}: " + json.dumps(summary), flush=True)
    mon.kill()
    print(json.dumps(report, indent=1))
    return 0


if __name__ == "__main__":
    sys.exit(main())
