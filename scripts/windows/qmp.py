#!/usr/bin/env python3
"""Tiny QMP client for the Windows image build (Python stdlib only).

The QMP socket is a unix socket in the work dir, so nothing listens on
the network.

Usage:
  qmp.py SOCKET press-enter SECONDS   press Enter once a second, to get
                                      past "Press any key to boot from CD"
  qmp.py SOCKET screendump FILE       save the screen as a PPM image
"""
import json
import socket
import sys
import time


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
