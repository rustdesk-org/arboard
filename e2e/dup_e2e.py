"""How many times does the host send one copy? (rustdesk `--server` + direct-IP controller)

Each case copies on the host clipboard N times, with a different content each time, and counts:
- the clipboard changes Windows reported for that copy (cbmon.py, which never opens the clipboard);
- the multi_clipboards messages this controller received for it;
- whether the writer reported an error.

  python dup_e2e.py            log in to 127.0.0.1:21118 (password in RD_PW) and run every case
  python dup_e2e.py service    the same, against an installed host (--service as SYSTEM)
  python dup_e2e.py baseline   the same writers with no RustDesk running: changes and writer errors only
  python dup_e2e.py controller <cbmon of the host session>
                               a RustDesk controller in this session is connected to a host in another
                               session (own clipboard): its sends are the host's writes there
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


def direct_text_then_restore(seed):
    # A text expander or macro: put text on the clipboard, paste it, put the old content back.
    a = direct_text(f"{seed} macro")
    time.sleep(0.1)
    return f"{a} {direct_text(f'{seed} restored')}"


def ole_then_direct_other_process(seed, hold=0.5):
    # The OLE copy in one process, then 50 ms later a direct write from this one that keeps the
    # clipboard open for `hold` after SetClipboardData.
    p = subprocess.Popen(["powershell.exe", "-NoProfile", "-STA", "-ExecutionPolicy", "Bypass", "-File",
                          os.path.join(HERE, "winforms_hold.ps1"), "-Seed", str(seed)],
                         stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    first = p.stdout.readline().strip()
    time.sleep(0.05)
    exp.open_cb()
    exp.EmptyClipboard()
    data = f"direct held text {seed}".encode("utf-16-le") + b"\0\0"
    hg = exp.GlobalAlloc(0x0042, len(data))
    ptr = exp.GlobalLock(hg)
    exp.ctypes.memmove(ptr, data, len(data))
    exp.GlobalUnlock(hg)
    ok = bool(exp.SetClipboardData(13, hg))
    time.sleep(hold)
    exp.CloseClipboard()
    rest = p.communicate(timeout=60)[0].strip()
    return f"{first}; direct placed={ok} {rest}"[-300:]


def ole_then_direct(seed):
    p = subprocess.run(["powershell.exe", "-NoProfile", "-STA", "-ExecutionPolicy", "Bypass", "-File",
                        os.path.join(HERE, "ole_then_direct.ps1"), "-Seed", str(seed)],
                       capture_output=True, text=True, timeout=180)
    return (p.stdout + p.stderr).strip().replace("\n", " | ")[-300:]


# Text whose sends are counted on their own: the content the clipboard ends with.
FINAL_TEXT = {
    "ole-then-direct-held": lambda i: f"direct held text {i}",
    "ole-then-direct-held-same-thread": lambda i: f"direct held text {i}",
}


CASES = [
    ("winforms-image-64x32", 10, lambda i: ps("image", 64, 32, i)),
    ("winforms-image-1920x1080", 5, lambda i: ps("image", 1920, 1080, i)),
    ("winforms-image-3840x2160", 3, lambda i: ps("image", 3840, 2160, i)),
    ("winforms-image-7680x4320", 2, lambda i: ps("image", 7680, 4320, i)),
    ("winforms-text", 10, lambda i: ps("text", 0, 0, i)),
    ("set-clipboard-text", 5, lambda i: ps("settext", 0, 0, i)),
    ("winforms-files-and-text", 5, lambda i: ps("filestext", 0, 0, i)),
    ("direct-dib", 5, lambda i: exp.place("dibrgb")),
    ("direct-text", 5, direct_text),
    ("direct-text-then-restore", 5, direct_text_then_restore),
    ("ole-then-direct-held", 5, ole_then_direct_other_process),
    ("ole-then-direct-held-same-thread", 5, ole_then_direct),
]


def row_received(conn):
    return [[clip_summary(c) for c in m] for m in conn.clips]


def clip_summary(c):
    content = c.content
    if c.compress:
        content = zstandard.ZstdDecompressor().decompress(content, max_output_size=1 << 28)
    name = pb.ClipboardFormat.Name(c.format)
    size = f" {c.width}x{c.height}" if c.width else ""
    return f"{name}{size} {hashlib.sha256(content).hexdigest()[:10]}"


MARK = "dyn.com.rustdesk.owner"


def changes(t0, t1, path=MON):
    out = []
    with open(path, encoding="utf-8") as f:
        for line in f:
            e = json.loads(line)
            if "seq" in e and t0 <= e["t"] <= t1:
                out.append(e)
    return out


def main():
    mode = sys.argv[1] if len(sys.argv) > 1 else "session"
    baseline = mode == "baseline"
    host_mon = sys.argv[2] if mode.startswith("controller") else None
    if os.path.exists(MON):
        os.remove(MON)
    mon = subprocess.Popen([sys.executable, os.path.join(HERE, "cbmon.py"), MON])
    time.sleep(2)
    conn = None
    if mode in ("session", "service"):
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
            if name in FINAL_TEXT:
                data, _ = exp.raw(13)
                text = (data or b"").decode("utf-16-le", "ignore").split("\0")[0]
                row["clipboard_ends_with_it"] = text == FINAL_TEXT[name](i)
            if conn:
                row["sends"] = len(conn.clips)
                if name in FINAL_TEXT:
                    want = "Text " + hashlib.sha256(FINAL_TEXT[name](i).encode()).hexdigest()[:10]
                    row["final_text_sends"] = sum(want in m for m in row_received(conn))
                row["received"] = [[clip_summary(c) for c in m] for m in conn.clips]
            if host_mon:
                # RustDesk marks what it writes with its owner format; each such write in the host
                # session is the host applying one controller send.
                hw = changes(t0, t1, host_mon)
                row["sends"] = sum(MARK in e["formats"] for e in hw)
                row["host_session_changes"] = [(e["owner"], e["formats"]) for e in hw]
                row["writes_here_by_rustdesk"] = sum(MARK in e["formats"] for e in ch)
                row["rdp_writes"] = sum(e["owner"] in ("mstsc.exe", "rdpclip.exe") for e in ch + hw)
            rows.append(row)
        summary = {
            "changes_per_copy": dict(collections.Counter(r["changes"] for r in rows)),
            "writer_errors": sum("error" in r["writer"] for r in rows),
        }
        if conn:
            summary["sends_per_copy"] = dict(collections.Counter(r["sends"] for r in rows))
            if name in FINAL_TEXT:
                summary["final_text_sends_per_copy"] = dict(collections.Counter(r["final_text_sends"] for r in rows))
            summary["distinct_sends_per_copy"] = dict(collections.Counter(
                len({json.dumps(m) for m in r["received"]}) for r in rows))
            summary["repeated_sends_identical"] = sum(
                1 for r in rows if r["sends"] > 1 and all(m == r["received"][0] for m in r["received"]))
        if host_mon:
            summary["controller_sends_per_copy"] = dict(collections.Counter(r["sends"] for r in rows))
            summary["other_writers_in_host_session"] = sorted({o for r in rows for o, f in r["host_session_changes"]
                                                               if MARK not in f}, key=str)
            summary["rdp_writes"] = sum(r["rdp_writes"] for r in rows)
        gaps = [g for r in rows for g in r["change_gaps_ms"]]
        if gaps:
            summary["change_gap_ms_max"] = max(gaps)
        report[name] = {"summary": summary, "rows": rows}
        print(f"{mode} {name}: " + json.dumps(summary), flush=True)
    mon.kill()
    print(json.dumps(report, indent=1))
    return 0


if __name__ == "__main__":
    sys.exit(main())
