#!/usr/bin/env python3
"""OmniHID microphone router. Run omnimic --help for commands."""
from __future__ import annotations

import argparse
import asyncio
import copy
import fcntl
import json
import os
import plistlib
import re
import shlex
import signal
import subprocess
import sys
import time
from contextlib import contextmanager
from pathlib import Path
from typing import BinaryIO, Iterator, Optional, TypedDict

ROOT = Path(__file__).resolve().parent
HOME = Path.home()
DIR = HOME / ".config/omnimic"
CONFIG = DIR / "config.json"
SOCKET = DIR / "control.sock"
LINK = HOME / ".local/bin/omnimic"
LABEL = "com.omnihid.omnimic"
PLIST = HOME / f"Library/LaunchAgents/{LABEL}.plist"
DOMAIN = f"gui/{os.getuid()}"
SILENCE = bytes(960)  # 10 ms
DEVICE = "BlackHole 2ch"
SSH = ["ssh", "-T", "-oBatchMode=yes", "-oCompression=no", "-oConnectTimeout=6",
       "-oServerAliveInterval=5", "-oServerAliveCountMax=2", "-oControlPath=none"]


class Slot(TypedDict):
    name: str
    ssh: Optional[str]


class Config(TypedDict):
    slots: dict[str, Slot]
    log_path: str
    remote_sink: str
    input_device: Optional[str]


DEFAULT: Config = {
    "slots": {"0": {"name": "ska", "ssh": "ska"},
              "1": {"name": "mac", "ssh": None},
              "2": {"name": "vana", "ssh": "vana"}},
    "log_path": "/Users/r/repos/omnihid/logs/latest.log",
    "remote_sink": "~/.local/bin/omnimic-sink",
    "input_device": None,
}


def config() -> Config:
    DIR.mkdir(mode=0o700, parents=True, exist_ok=True)
    DIR.chmod(0o700)
    if not CONFIG.exists():
        with CONFIG.open("x") as file:
            json.dump(DEFAULT, file, indent=2)
    cfg = copy.deepcopy(DEFAULT)
    data = json.loads(CONFIG.read_text())
    if not isinstance(data, dict) or not isinstance(data.get("slots", {}), dict):
        raise ValueError("expected a config object with a slots mapping")
    cfg.update(data)
    names = set()
    for key, slot in cfg["slots"].items():
        if (not isinstance(slot, dict) or not isinstance(slot.get("name"), str)
                or "ssh" not in slot or (slot["ssh"] is not None and not isinstance(slot["ssh"], str))):
            raise ValueError(f"slot {key} requires a string name and string or null ssh")
        if not re.fullmatch("[0-3]", key) or not slot["name"] or slot["name"] in names:
            raise ValueError("invalid or duplicate slot")
        names.add(slot["name"])
        if slot["ssh"] is not None and not re.fullmatch(r"[\w@.][\w@.-]*", slot["ssh"]):
            raise ValueError("invalid SSH host")
    return cfg


EVENT = re.compile(r"(?:booting into slot |OmniHID ready .*?slot |switching slot \d+ -> "
                   r"|advertising as .*?\(slot |BLE connected=.*?\bslot="
                   r"|BLE HID adapter initialized .*?slot )(\d+)\b")


def parse_slot(line: str) -> Optional[int]:
    match = EVENT.search(line)
    return int(match[1]) if match else None


class Tail:
    def __init__(self, path: Path):
        self.path = path
        self.identity: Optional[tuple[int, int]] = None
        self.offset = 0
        self.file: Optional[BinaryIO] = None

    def close(self) -> None:
        if self.file:
            self.file.close()
            self.file = None

    def drain(self) -> Optional[int]:
        if self.file is None:
            return None
        if os.fstat(self.file.fileno()).st_size < self.offset:
            self.offset = 0
        self.file.seek(self.offset)
        last = None
        for line in self.file:
            if not line.endswith(b"\n"):
                break
            self.offset += len(line)
            slot = parse_slot(line.decode(errors="replace"))
            if slot is not None:
                last = slot
        return last

    def poll(self) -> Optional[int]:
        try:
            stat = self.path.stat()
            if self.file and self.identity == (stat.st_dev, stat.st_ino):
                return self.drain()
            new = self.path.open("rb")
        except FileNotFoundError:
            return self.drain()
        old_slot = self.drain()
        self.close()
        self.file = new
        stat = os.fstat(new.fileno())
        self.identity = stat.st_dev, stat.st_ino
        self.offset = 0
        new_slot = self.drain()
        return old_slot if new_slot is None else new_slot


class State:
    def __init__(self, cfg: Config):
        self.cfg = cfg
        self.slot: Optional[int] = None
        self.locked: Optional[int] = None
        self.muted = False
        self.connected: set[int] = set()
        self.capturing = False

    @property
    def active(self) -> Optional[int]:
        return self.slot if self.locked is None else self.locked

    def route(self, slot: int, pcm: bytes) -> bytes:
        if not self.muted and slot == self.active and self.cfg["slots"][str(slot)]["ssh"]:
            return pcm
        return bytes(len(pcm))

    def command(self, cmd: str) -> dict[str, object]:
        if cmd.startswith("lock "):
            target = cmd[5:]
            for key, item in self.cfg["slots"].items():
                if target in (key, item["name"]):
                    self.locked = int(key)
                    break
            else:
                return {"error": "unknown slot"}
        elif cmd == "unlock":
            self.locked = None
        elif cmd in ("mute", "unmute", "toggle-mute"):
            self.muted = not self.muted if cmd == "toggle-mute" else cmd == "mute"
        elif cmd != "status":
            return {"error": "unknown command"}
        return dict(slot=self.slot, locked=self.locked, active=self.active, muted=self.muted,
                    connected=sorted(self.connected), capturing=self.capturing)


async def serve(path: Path, state: State) -> asyncio.AbstractServer:
    async def client(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        try:
            line = await asyncio.wait_for(reader.readline(), 3)
            reply = state.command(line.decode(errors="replace").strip())
            writer.write((json.dumps(reply) + "\n").encode())
            await writer.drain()
        except (ConnectionError, asyncio.TimeoutError, ValueError) as exc:
            print("control:", exc, file=sys.stderr)
        finally:
            writer.close()
    server = await asyncio.start_unix_server(client, path=str(path))
    path.chmod(0o600)
    return server


async def request(path: Path, cmd: str) -> dict[str, object]:
    reader, writer = await asyncio.open_unix_connection(str(path))
    try:
        writer.write((cmd + "\n").encode())
        await writer.drain()
        return json.loads(await asyncio.wait_for(reader.readline(), 5))
    finally:
        writer.close()


def remotes(cfg: Config) -> Iterator[tuple[int, str]]:
    for key, item in cfg["slots"].items():
        if item["ssh"]:
            yield int(key), item["ssh"]


def sink(cfg: Config) -> str:
    path = cfg["remote_sink"]
    return '"$HOME"/' + shlex.quote(path[2:]) if path.startswith("~/") else shlex.quote(path)


async def cleanup(proc: asyncio.subprocess.Process) -> None:
    if proc.returncode is None:
        try:
            proc.kill()
        except ProcessLookupError:
            pass  # exited between returncode check and kill
    await proc.wait()


async def remote(state: State, slot: int, host: str, frames: asyncio.Queue[bytes]) -> None:
    while True:
        proc = None
        try:
            proc = await asyncio.create_subprocess_exec(
                *SSH, host, "echo ready && exec " + sink(state.cfg),
                stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE)
            assert proc.stdin and proc.stdout
            if await asyncio.wait_for(proc.stdout.readline(), 12) != b"ready\n":
                raise ConnectionError("SSH handshake failed")
            state.connected.add(slot)
            while True:
                frame = await frames.get()
                proc.stdin.write(state.route(slot, frame))
                await asyncio.wait_for(proc.stdin.drain(), 1)
        except (OSError, asyncio.TimeoutError) as exc:
            print(host, repr(exc), file=sys.stderr)
        finally:
            state.connected.discard(slot)
            if proc:
                await cleanup(proc)
        await asyncio.sleep(2)


async def capture(state: State, queues: dict[int, asyncio.Queue[bytes]],
                  *, tone: bool = False) -> None:
    args = [str(ROOT / "build/omnimic-capture")]
    device = state.cfg["input_device"]
    if tone:
        args.extend(["--test-tone", "440"])
    elif device:
        args.extend(["--device", device])
    proc = None
    retry = 0.0
    loop = asyncio.get_running_loop()
    try:
        while True:
            if proc is None and loop.time() >= retry:
                try:
                    proc = await asyncio.create_subprocess_exec(*args, stdout=asyncio.subprocess.PIPE)
                except FileNotFoundError as exc:
                    print("capture unavailable:", exc, file=sys.stderr)
                    retry = loop.time() + 3
            if proc:
                assert proc.stdout
                try:
                    frame = await asyncio.wait_for(proc.stdout.readexactly(len(SILENCE)),
                                                   3 if state.capturing else 35)
                    state.capturing = True
                except (asyncio.IncompleteReadError, asyncio.TimeoutError) as exc:
                    state.capturing = False
                    if isinstance(exc, asyncio.IncompleteReadError) and not device and not tone:
                        try:
                            if await asyncio.wait_for(proc.wait(), 0.5) == 0:
                                proc = None
                                continue
                        except asyncio.TimeoutError:
                            print("capture hung after EOF", file=sys.stderr)
                    print("capture unavailable:", repr(exc), file=sys.stderr)
                    await cleanup(proc)
                    proc = None
                    retry = loop.time() + 3
                    continue
            else:
                await asyncio.sleep(0.01)
                frame = SILENCE
            for slot, queue in queues.items():
                if queue.full():
                    queue.get_nowait()
                queue.put_nowait(state.route(slot, frame))
    finally:
        if proc:
            await cleanup(proc)


async def follow(state: State) -> None:
    tail = Tail(Path(state.cfg["log_path"]).expanduser())
    try:
        while True:
            slot = tail.poll()
            if slot is not None:
                state.slot = slot
            await asyncio.sleep(0.05)
    finally:
        tail.close()


@contextmanager
def exclusive() -> Iterator[None]:
    with (DIR / "router.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        yield


async def run(cfg: Config) -> None:
    state = State(cfg)
    queues: dict[int, asyncio.Queue[bytes]] = {i: asyncio.Queue(3) for i, _ in remotes(cfg)}
    loop = asyncio.get_running_loop()
    stop = asyncio.Event()
    for sig in (signal.SIGTERM, signal.SIGINT):
        loop.add_signal_handler(sig, stop.set)
    with exclusive():
        SOCKET.unlink(missing_ok=True)
        async with await serve(SOCKET, state):
            tasks = [asyncio.create_task(job) for job in
                     [follow(state), capture(state, queues), stop.wait(),
                      *(remote(state, i, h, queues[i]) for i, h in remotes(cfg))]]
            try:
                done, pending = await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
                for task in done:
                    task.result()
            finally:
                for task in tasks:
                    task.cancel()
                await asyncio.gather(*tasks, return_exceptions=True)
                SOCKET.unlink(missing_ok=True)


def build() -> None:
    output = ROOT / "build"
    output.mkdir(exist_ok=True)
    for name in ("omnimic-sink", "omnimic-capture"):
        subprocess.run(["swiftc", "-module-cache-path", output / "cache", "-O",
                        "-Xlinker", "-sectcreate", "-Xlinker", "__TEXT", "-Xlinker", "__info_plist",
                        "-Xlinker", ROOT / "Info.plist", ROOT / "Audio.swift", ROOT / (name + ".swift"), "-o", output / name],
                       check=True)


def deploy(cfg: Config) -> None:
    build()
    for _, host in remotes(cfg):
        command = f"""set -eu
dest={sink(cfg)}
mkdir -p "$(dirname "$dest")"
tmp=$(mktemp "$dest.XXXXXX")
trap 'rm -f "$tmp"' EXIT
cat > "$tmp"
chmod 755 "$tmp"
"$tmp" --list-devices | grep -Fx '{DEVICE}'
mv -f "$tmp" "$dest"
"""
        with (ROOT / "build/omnimic-sink").open("rb") as binary:
            subprocess.run([*SSH, host, command], stdin=binary, check=True, timeout=60)
        print(host, "deployed")


async def measure(cfg: Config, host: str) -> dict[str, float]:
    proc = await asyncio.create_subprocess_exec(
        *SSH, host, sink(cfg) + " --record-rms 1",
        stdin=asyncio.subprocess.DEVNULL, stdout=asyncio.subprocess.PIPE)
    try:
        data, _ = await asyncio.wait_for(proc.communicate(), 48)
        if proc.returncode:
            raise RuntimeError(f"{host} recording failed")
        try:
            return json.loads(data)
        except ValueError as exc:
            raise RuntimeError(f"{host} invalid RMS response: {data!r}") from exc
    finally:
        await cleanup(proc)


async def selftest(cfg: Config) -> None:
    state = State(cfg)
    hosts = dict(remotes(cfg))
    if not hosts:
        raise ValueError("no remotes configured")
    queues: dict[int, asyncio.Queue[bytes]] = {i: asyncio.Queue(3) for i in hosts}
    with exclusive():
        tasks = [asyncio.create_task(remote(state, i, h, queues[i])) for i, h in hosts.items()]
        tasks.append(asyncio.create_task(capture(state, queues, tone=True)))
        try:
            for _ in range(150):
                if state.connected == hosts.keys() and state.capturing:
                    break
                await asyncio.sleep(0.1)
            else:
                raise RuntimeError("tone or SSH pipes unavailable")
            failed = []
            for active in hosts:
                state.slot = active
                await asyncio.sleep(0.6)
                readings = await asyncio.gather(*(measure(cfg, h) for h in hosts.values()),
                                                return_exceptions=True)
                errors = [f"{host}: {result!r}" for host, result in zip(hosts.values(), readings)
                          if isinstance(result, BaseException)]
                if errors:
                    raise RuntimeError(", ".join(errors))
                for (i, host), reading in zip(hosts.items(), readings):
                    assert isinstance(reading, dict)
                    print(json.dumps(dict(active=hosts[active], host=host, **reading)))
                    rms = reading["rms"]
                    good = 0.14 <= rms <= 0.21 if i == active else 0 <= rms < 0.001
                    if not good or reading["samples"] != 48000 or i not in state.connected:
                        failed.append((hosts[active], host))
            if failed:
                raise RuntimeError(f"BlackHole routing failed (active, measured): {failed}")
        finally:
            for task in tasks:
                task.cancel()
            await asyncio.gather(*tasks, return_exceptions=True)


def agent(action: str) -> None:
    info = json.loads(subprocess.check_output(["system_profiler", "SPHardwareDataType", "-json"]))
    if info["SPHardwareDataType"][0]["machine_name"] != "Mac Studio":
        raise RuntimeError("LaunchAgent commands require Mac Studio")
    service = DOMAIN + "/" + LABEL
    loaded = subprocess.run(["launchctl", "print", service], capture_output=True).returncode == 0
    if action == "install":
        script = ROOT / "omnimic.py"
        if (LINK.exists() or LINK.is_symlink()) and not (
                LINK.is_symlink() and LINK.resolve().name == script.name):
            raise RuntimeError(f"refusing to replace {LINK}")
        build()
        LINK.parent.mkdir(parents=True, exist_ok=True)
        LINK.unlink(missing_ok=True)
        LINK.symlink_to(script)
        PLIST.parent.mkdir(parents=True, exist_ok=True)
        PLIST.write_bytes(plistlib.dumps(dict(
            Label=LABEL, ProgramArguments=[sys.executable, str(script), "run"],
            KeepAlive=True, RunAtLoad=True, StandardErrorPath=str(DIR / "router.log"))))
    if loaded and action in ("stop", "uninstall", "install"):
        subprocess.run(["launchctl", "bootout", service], check=True)
        deadline = time.monotonic() + 5
        while subprocess.run(["launchctl", "print", service], capture_output=True).returncode == 0:
            if time.monotonic() >= deadline:
                raise RuntimeError(f"timed out unloading {service}")
            time.sleep(0.1)
    if action == "uninstall":
        PLIST.unlink(missing_ok=True)
        if LINK.is_symlink() and LINK.resolve().name == "omnimic.py":
            LINK.unlink()
    if action == "install" or (action == "start" and not loaded):
        if not PLIST.exists():
            raise RuntimeError("run install first")
        subprocess.run(["launchctl", "bootstrap", DOMAIN, PLIST], check=True)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    actions = ("install", "uninstall", "start", "stop")
    for name in (*actions, "run", "deploy", "selftest", "status", "unlock",
                 "mute", "unmute", "toggle-mute"):
        commands.add_parser(name)
    commands.add_parser("lock").add_argument("target", help="slot number or name")
    args = parser.parse_args()
    cmd = args.command
    cfg = config()
    if cmd in actions:
        agent(cmd)
    elif cmd == "run":
        asyncio.run(run(cfg))
    elif cmd == "deploy":
        deploy(cfg)
    elif cmd == "selftest":
        asyncio.run(selftest(cfg))
    else:
        result = asyncio.run(request(SOCKET, cmd + " " + args.target if cmd == "lock" else cmd))
        print(json.dumps(result))
        if "error" in result:
            sys.exit(1)


if __name__ == "__main__":
    try:
        main()
    except BlockingIOError:
        sys.exit("Router busy. Stop omnimic before selftest or a second run.")
    except (OSError, ValueError, KeyError, RuntimeError, subprocess.SubprocessError) as error:
        sys.exit(f"omnimic: {error}")
