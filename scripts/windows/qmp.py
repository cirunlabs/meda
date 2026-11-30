#!/usr/bin/env python3
"""Tiny QMP client for the Windows image build (Python stdlib only).

The QMP socket is a unix socket in the work dir, so nothing listens on
the network.

Usage:
  qmp.py SOCKET press-enter SECONDS   press Enter once a second, to get
                                      past "Press any key to boot from CD"
  qmp.py SOCKET screendump FILE       save the screen as a PPM image
  qmp.py - topng IN.ppm OUT.png       convert a screendump to PNG
"""
import json
import socket
import struct
import sys
import time
import zlib


def ppm_to_png(src, dst):
    """Convert a binary PPM (P6, 8-bit), as QEMU's screendump writes, to PNG."""
    data = open(src, "rb").read()
    fields, pos = [], 0
    while len(fields) < 4:
        while data[pos:pos + 1].isspace():
            pos += 1
        if data[pos:pos + 1] == b"#":
            pos = data.index(b"\n", pos) + 1
            continue
        end = pos
        while not data[end:end + 1].isspace():
            end += 1
        fields.append(data[pos:end])
        pos = end
    if fields[0] != b"P6" or int(fields[3]) != 255:
        sys.exit("not an 8-bit P6 PPM")
    width, height = int(fields[1]), int(fields[2])
    pixels = data[pos + 1:]
    stride = width * 3
    raw = b"".join(b"\0" + pixels[y * stride:(y + 1) * stride] for y in range(height))

    def chunk(kind, body):
        return struct.pack(">I", len(body)) + kind + body + struct.pack(">I", zlib.crc32(kind + body))

    png = b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0))
    png += chunk(b"IDAT", zlib.compress(raw, 6)) + chunk(b"IEND", b"")
    open(dst, "wb").write(png)


def connect(path):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.connect(path)
    f = s.makefile("rw")
    json.loads(f.readline())  # greeting
    command(f, "qmp_capabilities")
    return s, f


def command(f, name, arguments=None):
    msg = {"execute": name}
    if arguments:
        msg["arguments"] = arguments
    f.write(json.dumps(msg) + "\n")
    f.flush()
    while True:
        reply = json.loads(f.readline())
        if "return" in reply or "error" in reply:
            return reply


def main():
    path, action, arg = sys.argv[1], sys.argv[2], sys.argv[3]
    if action == "topng":
        ppm_to_png(arg, sys.argv[4])
        return
    s, f = connect(path)
    try:
        if action == "press-enter":
            for _ in range(int(arg)):
                command(f, "send-key", {"keys": [{"type": "qcode", "data": "ret"}]})
                time.sleep(1)
        elif action == "screendump":
            reply = command(f, "screendump", {"filename": arg})
            if "error" in reply:
                sys.exit(f"screendump failed: {reply['error']}")
        else:
            sys.exit(f"unknown action {action}")
    finally:
        s.close()


if __name__ == "__main__":
    main()
