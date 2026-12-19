"""Direct-IP RustDesk controller for the CF_DIB shift e2e (rustdesk-org/arboard).

Logs in to the local `rustdesk.exe --server`, puts an image on the host clipboard, waits until the
host has read it and sent it to this controller, and then checks:

- the ImageRgba the controller received;
- the CF_DIB that later local readers get from the host clipboard: raw CF_DIB, Pillow
  (ImageGrab.grabclipboard) and Chrome (navigator.clipboard.read).

Each is compared with the original image. The password comes from the environment.
"""
import hashlib
import json
import os
import secrets
import socket
import sys
import time

import numpy as np
import zstandard

import exp
import message_pb2 as pb


def frame(data):
    n = len(data)
    if n <= 0x3F:
        head = (n << 2).to_bytes(1, "little")
    elif n <= 0x3FFF:
        head = ((n << 2) | 1).to_bytes(2, "little")
    elif n <= 0x3FFFFF:
        head = ((n << 2) | 2).to_bytes(3, "little")
    else:
        head = ((n << 2) | 3).to_bytes(4, "little")
    return head + data


class Conn:
    def __init__(self, port):
        self.sock = socket.create_connection(("127.0.0.1", port), timeout=10)
        self.buf = b""
        self.clips = []

    def _need(self, n, deadline):
        while len(self.buf) < n:
            left = deadline - time.time()
            if left <= 0:
                raise TimeoutError
            self.sock.settimeout(left)
            chunk = self.sock.recv(1 << 20)
            if not chunk:
                raise EOFError("peer closed the connection")
            self.buf += chunk

    def recv(self, timeout):
        deadline = time.time() + timeout
        self._need(1, deadline)
        head_len = (self.buf[0] & 3) + 1
        self._need(head_len, deadline)
        n = int.from_bytes(self.buf[:head_len], "little") >> 2
        self._need(head_len + n, deadline)
        data = self.buf[head_len:head_len + n]
        self.buf = self.buf[head_len + n:]
        msg = pb.Message()
        msg.ParseFromString(data)
        kind = msg.WhichOneof("union")
        if kind == "test_delay" and not msg.test_delay.from_client:
            self.send(msg)
        elif kind == "multi_clipboards":
            self.clips.append(list(msg.multi_clipboards.clipboards))
        return msg

    def send(self, msg):
        self.sock.sendall(frame(msg.SerializeToString()))

    def pump(self, seconds, until=None):
        deadline = time.time() + seconds
        while time.time() < deadline:
            if until and until():
                return True
            try:
                self.recv(min(0.5, max(0.05, deadline - time.time())))
            except TimeoutError:
                pass
        return bool(until and until())


def login(conn):
    while True:
        msg = conn.recv(20)
        if msg.WhichOneof("union") == "hash":
            break
    pw = os.environ["RD_PW"].encode()
    first = hashlib.sha256(pw + msg.hash.salt.encode()).digest()
    decoding = pb.SupportedDecoding(ability_vp8=1, prefer=pb.SupportedDecoding.VP8)
    conn.send(pb.Message(login_request=pb.LoginRequest(
        username="127.0.0.1", password=hashlib.sha256(first + msg.hash.challenge.encode()).digest(),
        my_id="e2eprobe", my_name="e2eprobe", session_id=secrets.randbits(63) + 1,
        version="1.5.5", my_platform="Windows",
        option=pb.OptionMessage(supported_decoding=decoding, disable_audio=pb.OptionMessage.Yes))))
    deadline = time.time() + 30
    while True:
        msg = conn.recv(max(1, deadline - time.time()))
        if msg.WhichOneof("union") == "login_response":
            lr = msg.login_response
            return "error: " + lr.error if lr.WhichOneof("union") == "error" else "ok"


def received_image(c):
    content = zstandard.ZstdDecompressor().decompress(c.content, max_output_size=1 << 28) if c.compress else c.content
    if len(content) != c.width * c.height * 4:
        return None
    return np.frombuffer(content, np.uint8).reshape(c.height, c.width, 4)[:, :, :3].copy()


def main():
    readers = os.environ.get("READERS", "rawdib,pillow,chrome").split(",")
    conn = Conn(21118)
    status = login(conn)
    if status != "ok":
        print(f"login: {status}")
        return 1
    conn.pump(5)
    out = {}
    for src in ("bitmap", "prtsc", "v5spec", "dibrgb"):
        # Let late sends of the previous case arrive before this one starts.
        conn.pump(4)
        conn.clips.clear()
        res = {"place": exp.place(src), "formats_after_place": exp.formats()}
        got = conn.pump(10, until=lambda: any(c.format == pb.ImageRgba for m in conn.clips for c in m))
        conn.pump(1)
        res["formats_received"] = [[pb.ClipboardFormat.Name(c.format) for c in m] for m in conn.clips]
        # Reading CF_BITMAP is free only when it is the original format.
        ref = exp.ref_bitmap() if src in ("bitmap", "prtsc") else exp.color_pattern(exp.W, exp.H, exp.SEED)
        if ref is not None:
            res["size"] = f"{ref.shape[1]}x{ref.shape[0]}"
        rgba = [c for m in conn.clips for c in m if c.format == pb.ImageRgba]
        res["controller"] = exp.compare(received_image(rgba[0]), ref) if got and rgba else "no ImageRgba received"
        for r in readers:
            img, log = exp.run_reader(r)
            res[r] = exp.compare(img, ref)
            res[f"{r}_log"] = log
        res["formats_at_end"] = exp.formats()
        out[src] = res
        print(f"{src}: " + " | ".join(f"{k}={res[k]}" for k in ["controller"] + readers), flush=True)
    print(json.dumps(out, indent=1))
    return 0


if __name__ == "__main__":
    sys.exit(main())
