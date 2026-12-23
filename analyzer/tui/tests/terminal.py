#!/usr/bin/env python3
"""Exercise a built yams-probe TUI in private PTYs on macOS and Linux."""

import argparse
import fcntl
import os
import pty
import select
import signal
import struct
import subprocess
import termios
import time
from pathlib import Path

ENTER, LEAVE = b"\x1b[?1049h", b"\x1b[?1049l"
PASTE_ON, PASTE_OFF = b"\x1b[?2004h", b"\x1b[?2004l"
HIDE, SHOW = b"\x1b[?25l", b"\x1b[?25h"
TIMEOUT = 5


def claim_terminal():
    # Popen has already created a new session and connected stdin to the slave.
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)


def read_until(master, child, marker, timeout=TIMEOUT):
    data = bytearray()
    deadline = time.monotonic() + timeout
    while marker not in data:
        if time.monotonic() >= deadline:
            raise TimeoutError(f"waiting for {marker!r}, last output {data[-160:]!r}")
        if select.select([master], [], [], 0.05)[0]:
            chunk = os.read(master, 32768)
            if not chunk:
                raise RuntimeError(f"unexpected EOF waiting for {marker!r}")
            data.extend(chunk)
            if len(data) > 1024 * 1024:
                raise RuntimeError(f"excessive output waiting for {marker!r}")
        elif child.poll() is not None:
            raise RuntimeError(f"early exit {child.returncode}, last output {data[-160:]!r}")
    return data


def attributes(slave):
    attrs = termios.tcgetattr(slave)
    # Darwin may set PENDIN until the first canonical read after leaving raw mode.
    attrs[3] &= ~getattr(termios, "PENDIN", 0)
    return attrs


def run(binary, case):
    master, slave = pty.openpty()
    child = None
    try:
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 110, 0, 0))
        original = attributes(slave)
        child = subprocess.Popen(
            [binary, "tui", "--demo"],
            stdin=slave,
            stdout=slave,
            stderr=slave,
            env=dict(os.environ, TERM="xterm-256color"),
            start_new_session=True,
            preexec_fn=claim_terminal if case == "hangup" else None,
        )
        opening = read_until(master, child, HIDE, timeout=15)
        if ENTER not in opening or PASTE_ON not in opening:
            raise RuntimeError("alternate screen or bracketed paste was not enabled")
        if attributes(slave)[3] & (termios.ECHO | termios.ICANON | termios.ISIG):
            raise RuntimeError("terminal did not enter raw mode")

        # A pasted q must not quit. Open the editor and commit a record,
        # leaving the cursor hidden so a hangup tests cursor cleanup too.
        os.write(master, b"\x1b[200~q\x1b[201~g")
        read_until(master, child, SHOW)
        os.write(master, b"#1\r")
        read_until(master, child, HIDE)
        if case == "quit":
            os.write(master, b"q")
        elif case == "replay":
            # Switching views and accepting the preview must print one plain
            # command after terminal restoration, outside the alternate screen.
            os.write(master, b"2y\r")
        elif case == "ctrl-c":
            os.write(master, b"\x03")
        elif case == "partial-paste":
            os.write(master, b"\x1b[200~incomplete")
            # Wait for the reader to consume the prefix without a terminator.
            deadline = time.monotonic() + TIMEOUT
            while True:
                time.sleep(0.02)
                if not select.select([slave], [], [], 0)[0]:
                    break
                if time.monotonic() >= deadline:
                    raise TimeoutError("partial paste was never read")
            child.send_signal(signal.SIGTERM)
        elif case == "signal":
            child.send_signal(signal.SIGINT)
        else:
            # An unattached PTY can lose its master without delivering SIGHUP.
            os.close(master)
            master = None

        if master is not None:
            closing = read_until(master, child, SHOW)
            if PASTE_OFF not in closing or LEAVE not in closing:
                raise RuntimeError("bracketed paste or alternate screen was not restored")
            if case == "replay":
                line = closing.split(SHOW, 1)[1]
                if b"\n" not in line:
                    line.extend(read_until(master, child, b"\n"))
                if line.rstrip(b"\r\n") != b"yams-probe query timing --demo --record 1 --format json":
                    raise RuntimeError(f"unexpected output after restoring cursor: {line[:160]!r}")
        code = child.wait(timeout=TIMEOUT)
        expected = 0 if case in ("quit", "replay") else 130
        if code != expected:
            raise RuntimeError(f"exit {code}, expected {expected}")
        if master is not None and attributes(slave) != original:
            raise RuntimeError("terminal attributes changed after exit")
    finally:
        if master is not None:
            os.close(master)
        os.close(slave)
        if child is not None and child.poll() is None:
            child.kill()
            child.wait(timeout=TIMEOUT)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="path to yams-probe built with tui")
    binary = parser.parse_args().binary.resolve(strict=True)
    for case in ("quit", "replay", "ctrl-c", "signal", "partial-paste", "hangup", "detached-hangup"):
        print(f"TUI smoke test: {case}", flush=True)
        run(binary, case)


if __name__ == "__main__":
    main()
