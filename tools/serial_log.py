#!/usr/bin/env python3
"""
serial_log -- keep a continuous, timestamped capture of the OmniHID serial log.

The failures worth chasing on this device are rare and end in a reboot, which
wipes the only evidence unless something was already listening. This runs in
the background, survives board resets and USB unplugs, and appends everything
to a file that can be read back after the fact.

Usage:
    tools/serial_log.py start          # detach and capture in the background
    tools/serial_log.py stop           # release the port (do this before flashing)
    tools/serial_log.py status
    tools/serial_log.py mark "clicked Connect on the MacBook"
    tools/serial_log.py run            # capture in the foreground (Ctrl-C quits)
    tools/serial_log.py install        # always on: start at login, restart if it dies
    tools/serial_log.py uninstall

Logs go to logs/serial-YYYYMMDD-HHMMSS.log (named by when each file started),
with logs/latest.log pointing at the current one. A new file starts at 10MB and
the oldest are deleted to keep the set under 100MB. Board resets, port loss and marks are written as === lines so a
capture can be skimmed for where things happened.

The port takes one reader: stop this before running keyview, idf.py monitor,
or a flash, and start it again afterwards.
"""

import argparse
import glob
import os
import plistlib
import re
import signal
import subprocess
import sys
import time

try:
    import serial
except ImportError:
    sys.exit("pyserial not found. Try:\n"
             "  ~/.espressif/python_env/idf5.3_py3.13_env/bin/python "
             "tools/serial_log.py")

REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
LOG_DIR = os.path.join(REPO, "logs")
PID_FILE = os.path.join(LOG_DIR, "serial_log.pid")
LATEST = os.path.join(LOG_DIR, "latest.log")

# Once installed as a launchd agent, the logger starts at login and is restarted
# if it dies, so a Mac reboot no longer ends the capture. start/stop then go
# through launchctl, because a plain kill would just be restarted.
AGENT_LABEL = "com.omnihid.serial-log"
AGENT_PLIST = os.path.expanduser(f"~/Library/LaunchAgents/{AGENT_LABEL}.plist")
AGENT_DOMAIN = f"gui/{os.getuid()}"

ANSI = re.compile(r"\x1b\[[0-9;]*m")

# A line that does not end within this long is written anyway: a panic dump or
# a reset can cut the last line short, and that line is usually the one needed.
PARTIAL_FLUSH_S = 0.5


def find_port():
    for pattern in ("/dev/cu.wchusbserial*", "/dev/cu.usbmodem*"):
        found = sorted(glob.glob(pattern))
        if found:
            return found[0]
    return None


def open_port(port):
    """DTR/RTS must be deasserted BEFORE open(): pyserial's defaults assert
    both, which drops the ESP32-S3 into download mode."""
    s = serial.Serial()
    s.port = port
    s.baudrate = 115200
    s.dtr = False
    s.rts = False
    s.timeout = 0.2
    s.open()
    return s


# Rotation: a new file starts once the current one passes FILE_MAX_BYTES, and
# the oldest are deleted while the set is over TOTAL_MAX_BYTES. 10MB files stay
# quick to open and grep; 100MB in all is weeks of normal logging (the board is
# silent while idle) and still hours of diagnostics-on flooding.
FILE_MAX_BYTES = 10 * 1024 * 1024
TOTAL_MAX_BYTES = 100 * 1024 * 1024


def new_log_path():
    # Named by start time so a file can be picked out by when it covers; the
    # counter only appears if a file fills within the second it was started.
    base = os.path.join(LOG_DIR, time.strftime("serial-%Y%m%d-%H%M%S"))
    path, n = base + ".log", 1
    while os.path.exists(path):
        path, n = f"{base}-{n}.log", n + 1
    return path


def log_files():
    """Oldest first, by modification time."""
    paths = glob.glob(os.path.join(LOG_DIR, "serial-*.log"))
    return sorted(paths, key=os.path.getmtime)


def prune(keep):
    files = log_files()
    total = sum(os.path.getsize(p) for p in files)
    for p in files:
        if total <= TOTAL_MAX_BYTES - FILE_MAX_BYTES:   # room for the new file
            break
        if p == keep:
            continue
        total -= os.path.getsize(p)
        os.remove(p)


def stamp():
    t = time.time()
    return time.strftime("%H:%M:%S", time.localtime(t)) + f".{int(t * 1000) % 1000:03d}"


class Log:
    """Appends to the newest log file, starting a fresh one when it fills.
    Every line is flushed as it is written, because the process that matters
    most is the one that gets killed mid-capture."""

    def __init__(self):
        os.makedirs(LOG_DIR, exist_ok=True)
        self.path = None
        self.f = None

    def _open(self):
        # Carry on in the newest file if it has room, so a restart of the
        # logger does not scatter one session across many small files.
        files = log_files()
        if files and os.path.getsize(files[-1]) < FILE_MAX_BYTES:
            path = files[-1]
        else:
            path = new_log_path()
        self._switch(path)

    def _switch(self, path):
        if self.f:
            self.f.close()
        self.path = path
        self.f = open(path, "a", encoding="utf-8")
        tmp = LATEST + ".tmp"
        if os.path.lexists(tmp):
            os.remove(tmp)
        os.symlink(os.path.basename(path), tmp)
        os.replace(tmp, LATEST)
        prune(keep=path)

    def line(self, text):
        if not self.f:
            self._open()
        self.f.write(f"{stamp()}  {text}\n")
        self.f.flush()
        if self.f.tell() >= FILE_MAX_BYTES:
            prev = os.path.basename(self.path)
            self._switch(new_log_path())
            self.f.write(f"{stamp()}  === continued from {prev} ===\n")
            self.f.flush()

    def event(self, text):
        self.line(f"=== {text} ===")


def run(port_arg):
    log = Log()
    # Written here as well as by start, so status works when launchd ran us.
    with open(PID_FILE, "w") as f:
        f.write(str(os.getpid()))
    log.event(f"serial_log started (pid {os.getpid()})")
    stopping = False

    def on_term(signum, frame):
        nonlocal stopping
        stopping = True
    signal.signal(signal.SIGTERM, on_term)

    waiting_logged = False
    try:
        while not stopping:
            port = port_arg or find_port()
            if not port or not os.path.exists(port):
                if not waiting_logged:
                    log.event("no board found, waiting")
                    waiting_logged = True
                time.sleep(1)
                continue
            try:
                ser = open_port(port)
            except (serial.SerialException, OSError) as e:
                if not waiting_logged:
                    log.event(f"could not open {port}: {e} -- retrying")
                    waiting_logged = True
                time.sleep(1)
                continue

            waiting_logged = False
            log.event(f"port opened {port}")
            buf = b""
            last_rx = time.time()
            try:
                while not stopping:
                    data = ser.read(4096)
                    now = time.time()
                    if data:
                        buf += data
                        last_rx = now
                    while b"\n" in buf:
                        raw, buf = buf.split(b"\n", 1)
                        emit(log, raw)
                    if buf and now - last_rx > PARTIAL_FLUSH_S:
                        emit(log, buf)
                        buf = b""
            except (serial.SerialException, OSError) as e:
                if buf:
                    emit(log, buf)
                log.event(f"port lost: {e}")
            finally:
                try:
                    ser.close()
                except Exception:
                    pass
    except KeyboardInterrupt:
        pass
    log.event("serial_log stopped")


def emit(log, raw):
    text = ANSI.sub("", raw.decode("utf-8", "replace")).rstrip("\r")
    if not text.strip():
        return
    # The ROM banner is the one reliable sign the chip restarted, and rst:
    # says why (POWERON, SW_CPU_RESET for esp_restart, panic, watchdog...).
    if text.startswith("rst:"):
        log.event(f"BOARD RESET  {text}")
    log.line(text)


def read_pid():
    try:
        with open(PID_FILE) as f:
            pid = int(f.read().strip())
        os.kill(pid, 0)
        return pid
    except (OSError, ValueError):
        return None


def agent_installed():
    return os.path.exists(AGENT_PLIST)


def agent_loaded():
    return subprocess.run(["launchctl", "print", f"{AGENT_DOMAIN}/{AGENT_LABEL}"],
                          capture_output=True).returncode == 0


def agent_load():
    if not agent_loaded():
        subprocess.run(["launchctl", "bootstrap", AGENT_DOMAIN, AGENT_PLIST],
                       check=True)


def agent_unload():
    if agent_loaded():
        subprocess.run(["launchctl", "bootout", f"{AGENT_DOMAIN}/{AGENT_LABEL}"],
                       check=True)
    for _ in range(30):
        if read_pid() is None:
            break
        time.sleep(0.1)


def wait_for_pid():
    for _ in range(30):
        pid = read_pid()
        if pid:
            return pid
        time.sleep(0.1)
    return None


def cmd_start(args):
    pid = read_pid()
    if pid:
        print(f"already running (pid {pid}), logging to {LATEST}")
        return
    os.makedirs(LOG_DIR, exist_ok=True)
    if agent_installed():
        agent_load()
        print(f"started via launchd (pid {wait_for_pid()}), logging to {LATEST}")
        return
    cmd = [sys.executable, os.path.abspath(__file__), "run"]
    if args.port:
        cmd += ["--port", args.port]
    proc = subprocess.Popen(cmd, stdin=subprocess.DEVNULL,
                            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                            start_new_session=True)
    with open(PID_FILE, "w") as f:
        f.write(str(proc.pid))
    print(f"started (pid {proc.pid}), logging to {LATEST}")


def cmd_stop(args):
    pid = read_pid()
    if agent_installed() and agent_loaded():
        agent_unload()
        print(f"stopped (pid {pid}) -- port released. "
              "It starts again with `start` or at next login.")
        return
    if not pid:
        print("not running")
        return
    os.kill(pid, signal.SIGTERM)
    for _ in range(30):
        if read_pid() is None:
            break
        time.sleep(0.1)
    try:
        os.remove(PID_FILE)
    except OSError:
        pass
    print(f"stopped (pid {pid}) -- port released")


def cmd_status(args):
    pid = read_pid()
    print(f"running (pid {pid})" if pid else "not running")
    print("launchd agent: " + ("installed (starts at login)" if agent_installed()
                               else "not installed"))
    if os.path.exists(LATEST):
        print(f"log: {os.path.realpath(LATEST)}")


def cmd_install(args):
    # Hand any manually started copy over to launchd, which needs the port.
    if not agent_installed() and read_pid():
        cmd_stop(args)
    program = [sys.executable, os.path.abspath(__file__), "run"]
    if args.port:
        program += ["--port", args.port]
    os.makedirs(LOG_DIR, exist_ok=True)
    os.makedirs(os.path.dirname(AGENT_PLIST), exist_ok=True)
    agent_unload()   # pick up a changed plist on reinstall
    with open(AGENT_PLIST, "wb") as f:
        plistlib.dump({
            "Label": AGENT_LABEL,
            "ProgramArguments": program,
            "RunAtLoad": True,
            "KeepAlive": True,
            "ThrottleInterval": 10,
            "ProcessType": "Background",
            # Only crashes land here; the capture itself goes to serial-*.log.
            "StandardOutPath": os.path.join(LOG_DIR, "launchd.log"),
            "StandardErrorPath": os.path.join(LOG_DIR, "launchd.log"),
        }, f)
    agent_load()
    print(f"installed {AGENT_PLIST}\n"
          f"running (pid {wait_for_pid()}), logging to {LATEST}")


def cmd_uninstall(args):
    if not agent_installed():
        print("not installed")
        return
    agent_unload()
    os.remove(AGENT_PLIST)
    print(f"removed {AGENT_PLIST} -- logger stopped")


def cmd_mark(args):
    Log().event(f"MARK  {' '.join(args.text)}")


def main():
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    for name in ("start", "run", "install"):
        p = sub.add_parser(name)
        p.add_argument("--port", default=None, help="serial device")
    sub.add_parser("uninstall")
    sub.add_parser("stop")
    sub.add_parser("status")
    p = sub.add_parser("mark")
    p.add_argument("text", nargs="+")
    args = ap.parse_args()

    if args.cmd == "run":
        run(args.port)
    else:
        {"start": cmd_start, "stop": cmd_stop, "status": cmd_status,
         "mark": cmd_mark, "install": cmd_install,
         "uninstall": cmd_uninstall}[args.cmd](args)


if __name__ == "__main__":
    main()
