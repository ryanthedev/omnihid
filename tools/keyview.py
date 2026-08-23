#!/usr/bin/env python3
"""
keyview -- show what OmniHID actually receives when you press a key.

The device has no display, so "which physical key is LAlt?" is otherwise
unanswerable: you press something and either the chord fires or nothing
visible happens, and nothing-happened looks exactly like a dead link.

Usage:
    tools/keyview.py              # live view
    tools/keyview.py --port /dev/cu.wchusbserial5C381872461
    tools/keyview.py --raw        # also echo the underlying KEYID lines

On the keyboard:  LAlt + S  ->  K        (Esc leaves key identify)

Nothing you press while identifying reaches the computer -- settings mode
already swallows the keyboard, which is exactly why the sub-mode lives there.
"""

import argparse
import glob
import re
import sys
import time

try:
    import serial
except ImportError:
    sys.exit("pyserial not found. Try:\n"
             "  ~/.espressif/python_env/idf5.3_py3.13_env/bin/python "
             "tools/keyview.py")

# HID keyboard usage IDs (Usage Page 0x07). Only the ones a human can press.
USAGES = {
    0x00: None,
    0x28: "Enter", 0x29: "Esc", 0x2A: "Backspace", 0x2B: "Tab",
    0x2C: "Space", 0x2D: "-", 0x2E: "=", 0x2F: "[", 0x30: "]",
    0x31: "\\", 0x32: "#", 0x33: ";", 0x34: "'", 0x35: "`",
    0x36: ",", 0x37: ".", 0x38: "/", 0x39: "CapsLock",
    0x49: "Insert", 0x4A: "Home", 0x4B: "PgUp", 0x4C: "Delete",
    0x4D: "End", 0x4E: "PgDn", 0x4F: "Right", 0x50: "Left",
    0x51: "Down", 0x52: "Up", 0x53: "NumLock",
    0x65: "Menu", 0x66: "Power",
}
for i in range(26):
    USAGES[0x04 + i] = chr(ord('a') + i)
for i, d in enumerate("1234567890"):
    USAGES[0x1E + i] = d
for i in range(12):
    USAGES[0x3A + i] = f"F{i + 1}"

MOD_BITS = [
    (0x01, "LCtrl"), (0x02, "LShift"), (0x04, "LAlt"), (0x08, "LGui"),
    (0x10, "RCtrl"), (0x20, "RShift"), (0x40, "RAlt"), (0x80, "RGui"),
]

# The chord names the firmware actually acts on, so the view can confirm a
# press was not merely received but *usable*.
CHORDS = {
    (0x04, "s"): "settings mode toggle",
    (0x04, "1"): "switch to target 1",
    (0x04, "2"): "switch to target 2",
    (0x04, "3"): "switch to target 3",
    (0x04, "4"): "switch to target 4",
}

KEYID = re.compile(
    r"KEYID mods=0x([0-9a-fA-F]{2}) \[([^\]]*)\] keys=([0-9a-fA-F,]+)")

BOLD, DIM, GREEN, YELLOW, CYAN, RESET = (
    "\033[1m", "\033[2m", "\033[32m", "\033[33m", "\033[36m", "\033[0m")


def find_port():
    for pattern in ("/dev/cu.wchusbserial*", "/dev/cu.usbmodem*"):
        found = sorted(glob.glob(pattern))
        if found:
            return found[0]
    return None


def open_port(port):
    """DTR/RTS must be deasserted BEFORE open(): pyserial's defaults assert
    both, which drops the ESP32-S3 into download mode and looks like a dead
    board putting out nothing at all."""
    s = serial.Serial()
    s.port = port
    s.baudrate = 115200
    s.dtr = False
    s.rts = False
    s.timeout = 0.2
    s.open()
    return s


def describe(mods, mod_names, keys):
    held = [name for bit, name in MOD_BITS if mods & bit]
    named = [USAGES.get(k, f"0x{k:02x}") for k in keys if k]

    if not held and not named:
        return f"{DIM}(all released){RESET}", None

    parts = [f"{CYAN}{h}{RESET}" for h in held]
    parts += [f"{BOLD}{n}{RESET}" for n in named]
    line = " + ".join(parts)

    chord = None
    if len(held) == 1 and len(named) == 1:
        chord = CHORDS.get((mods, named[0]))
    return line, chord


def main():
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--port", default=None, help="serial device")
    ap.add_argument("--raw", action="store_true", help="echo raw KEYID lines")
    args = ap.parse_args()

    port = args.port or find_port()
    if not port:
        sys.exit("No board found. Looked for /dev/cu.wchusbserial* and "
                 "/dev/cu.usbmodem*.\nPass --port explicitly if it is "
                 "named something else.")

    try:
        ser = open_port(port)
    except serial.SerialException as e:
        sys.exit(f"Could not open {port}: {e}\n"
                 "If a capture is already running, stop it first -- the port "
                 "takes one reader.")

    print(f"{BOLD}keyview{RESET}  {DIM}{port}{RESET}")
    print(f"On the keyboard: {CYAN}LAlt{RESET}+{BOLD}S{RESET} then "
          f"{BOLD}K{RESET} to start.  {BOLD}Esc{RESET} leaves it.")
    print(f"{DIM}Waiting for keystrokes... (Ctrl-C to quit){RESET}\n")

    armed = False
    buf = b""
    try:
        while True:
            buf += ser.read(4096)
            while b"\n" in buf:
                raw, buf = buf.split(b"\n", 1)
                line = raw.decode("utf-8", "replace").rstrip("\r")

                if "settings mode ENTERED" in line:
                    print(f"{GREEN}settings mode entered{RESET} "
                          f"{DIM}-- press K for key identify{RESET}")
                    continue
                if "settings mode exited" in line:
                    armed = False
                    print(f"{DIM}settings mode exited{RESET}\n")
                    continue

                m = KEYID.search(line)
                if not m:
                    continue
                if not armed:
                    armed = True
                    print(f"{GREEN}key identify active{RESET}\n")

                if args.raw:
                    print(f"{DIM}{line.strip()}{RESET}")

                mods = int(m.group(1), 16)
                keys = [int(x, 16) for x in m.group(3).split(",")]
                text, chord = describe(mods, m.group(2), keys)

                stamp = time.strftime("%H:%M:%S")
                suffix = f"   {YELLOW}<- {chord}{RESET}" if chord else ""
                print(f"{DIM}{stamp}{RESET}  {text}{suffix}")
    except KeyboardInterrupt:
        print(f"\n{DIM}bye{RESET}")
    finally:
        ser.close()


if __name__ == "__main__":
    main()
