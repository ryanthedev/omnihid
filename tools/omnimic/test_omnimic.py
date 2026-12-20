import asyncio
import os
import signal
import json
import sys
from unittest.mock import patch
import math
import struct
import subprocess
import tempfile
import unittest
from pathlib import Path

import omnimic as m


class RouterTests(unittest.TestCase):
    def test_log(self):
        for line, slot in [
            ("I main: booting into slot 1", 1),
            ("OmniHID ready — slot 0, BLE advertising", 0),
            ("switching slot 1 -> 2 — saving bonds", 2),
            ("advertising as 'OmniHID 4' (slot 3)", 3),
            ("BLE connected=1 conn_handle=2 slot=0", 0),
            ("saving bonds for slot 1", None),
        ]:
            self.assertEqual(m.parse_slot(line), slot)

    def test_rotation(self):
        with tempfile.TemporaryDirectory() as tmp:
            link = Path(tmp) / "latest.log"
            tail = m.Tail(link)
            self.addCleanup(tail.close)
            self.assertIsNone(tail.poll())
            for i in (1, 2):
                path = Path(tmp) / str(i)
                path.write_text(f"booting into slot {i}\nswitching slot {i} -> ")
                link.unlink(missing_ok=True)
                link.symlink_to(path)
                self.assertEqual(tail.poll(), i)
                with path.open("a") as f:
                    f.write("0\n")
                self.assertEqual(tail.poll(), 0)
                self.assertIsNone(tail.poll())

    def test_rotation_drains_old_file(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "latest.log"
            path.write_text("booting into slot 1\n")
            tail = m.Tail(path)
            self.addCleanup(tail.close)
            self.assertEqual(tail.poll(), 1)
            with path.open("a") as old:
                path.unlink()
                old.write("switching slot 1 -> 0\nbooting into slot 2")
            path.write_text("starting\n")
            self.assertEqual(tail.poll(), 0)

    def test_config(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            root.chmod(0o755)
            with patch.multiple(m, DIR=root, CONFIG=root / "config.json"):
                for slot in ([], {}, {"name": [], "ssh": None}, {"name": "a", "ssh": 1}):
                    m.CONFIG.write_text(json.dumps({"slots": {"1": slot}}))
                    with self.assertRaises(ValueError):
                        m.config()
                self.assertEqual(root.stat().st_mode & 0o777, 0o700)

    def test_install_waits_for_bootout(self):
        info = b'{"SPHardwareDataType":[{"machine_name":"Mac Studio"}]}'
        with tempfile.TemporaryDirectory() as tmp, patch.object(m, "build"), \
                patch.multiple(m, LINK=Path(tmp)/"link", PLIST=Path(tmp)/"agent.plist"), \
                patch.object(subprocess, "check_output", return_value=info), \
                patch.object(subprocess, "run") as run:
            run.side_effect = [subprocess.CompletedProcess([], code) for code in (0, 0, 0, 1, 0)]
            m.agent("install")
            self.assertEqual([call.args[0][1] for call in run.call_args_list],
                             ["print", "bootout", "print", "print", "bootstrap"])
            run.side_effect = None
            run.return_value = subprocess.CompletedProcess([], 0)
            with patch.object(m.time, "monotonic", side_effect=[0, 5]):
                with self.assertRaisesRegex(RuntimeError, "timed out unloading"):
                    m.agent("install")
            self.assertEqual(run.call_args.args[0][1], "print")

    def test_default_capture_reopens_immediately(self):
        async def exercise():
            queue = asyncio.Queue(3)
            state = m.State(m.DEFAULT)
            state.slot = 0
            task = asyncio.create_task(m.capture(state, {0: queue}))
            try:
                self.assertEqual(await asyncio.wait_for(queue.get(), 2), b"x"*960)
            finally:
                task.cancel()
                await asyncio.gather(task, return_exceptions=True)
        with tempfile.TemporaryDirectory() as tmp, patch.object(m, "ROOT", Path(tmp)):
            script = Path(tmp) / "build/omnimic-capture"
            script.parent.mkdir()
            script.write_text("""#!/bin/sh
if mkdir "$0.first" 2>/dev/null; then exit 0; fi
printf '%0960d' 0 | tr 0 x
exec sleep 10
""")
            script.chmod(0o700)
            asyncio.run(exercise())

    def test_missing_capture(self):
        async def exercise():
            queue = asyncio.Queue(3)
            state = m.State(m.DEFAULT)
            state.slot = 0
            task = asyncio.create_task(m.capture(state, {0: queue}))
            try:
                self.assertEqual(await asyncio.wait_for(queue.get(), 1), m.SILENCE)
            finally:
                task.cancel()
                await asyncio.gather(task, return_exceptions=True)
        with tempfile.TemporaryDirectory() as tmp, patch.object(m, "ROOT", Path(tmp)):
            asyncio.run(exercise())

    def test_gate(self):
        state = m.State(m.DEFAULT)
        def check(active):
            for slot in (0, 2):
                self.assertEqual(state.route(slot, b'ab'), b'ab' if slot == active else bytes(2))
        check(None)
        state.slot = 0
        check(0)
        state.command("lock vana")
        state.slot = 1
        check(2)
        state.command("mute")
        check(None)
        state.command("toggle-mute")
        check(2)
        state.command("unlock")
        check(None)
        state.slot = 3
        check(None)

    def test_reconnect(self):
        async def exercise(tmp):
            state = m.State(m.DEFAULT)
            state.slot = 0
            queue = asyncio.Queue(3)
            path = tmp / "received"
            script = tmp / "ssh.py"
            script.write_text("""
import sys, os
from pathlib import Path
path = Path(sys.argv[1])
path.with_suffix(".pid").write_text(str(os.getpid()))
print("ready", flush=True)
with path.open("ab") as f:
    f.write(sys.stdin.buffer.read(960))
    f.flush()
    sys.stdin.buffer.read()
""")
            async def received(size):
                while not path.exists() or path.stat().st_size < size:
                    await asyncio.sleep(0.02)

            with patch.object(m, "SSH", [sys.executable, str(script), str(path)]):
                task = asyncio.create_task(m.remote(state, 0, "ska", queue))
                try:
                    await queue.put(b"a"*960)
                    await asyncio.wait_for(received(960), 3)
                    pid = int(path.with_suffix(".pid").read_text())
                    os.kill(pid, signal.SIGKILL)
                    state.command("mute")
                    for _ in range(300):
                        if path.stat().st_size >= 1920:
                            break
                        if not queue.full():
                            await queue.put(b"b"*960)
                        await asyncio.sleep(0.02)
                    self.assertNotEqual(pid, int(path.with_suffix(".pid").read_text()))
                    self.assertEqual(path.read_bytes(), b"a"*960 + m.SILENCE)
                finally:
                    task.cancel()
                    await asyncio.gather(task, return_exceptions=True)
        with tempfile.TemporaryDirectory() as tmp:
            asyncio.run(exercise(Path(tmp)))

    def test_socket(self):
        async def exercise(path):
            state = m.State(m.DEFAULT)
            async with await m.serve(path, state):
                for cmd in ("lock 2", "mute", "unmute", "status", "unlock"):
                    result = await m.request(path, cmd)
                    self.assertEqual(result["muted"], cmd == "mute")
                    self.assertEqual(result["locked"], None if cmd == "unlock" else 2)
                self.assertIn("error", await m.request(path, "lock invalid"))
        with tempfile.TemporaryDirectory() as tmp:
            asyncio.run(exercise(Path(tmp) / "control.sock"))


class AudioTests(unittest.TestCase):
    def test_devices(self):
        for tool in ("sink", "capture"):
            subprocess.run(["build/omnimic-" + tool, "--list-devices"], check=True)
            p = subprocess.run(["build/omnimic-" + tool, "--device", "missing-123456"],
                               capture_output=True, timeout=5)
            self.assertNotEqual(p.returncode, 0)
            self.assertTrue(p.stderr)
            self.assertEqual(p.stdout, b"")

    def test_tone(self):
        with subprocess.Popen(["build/omnimic-capture", "--test-tone", "440"],
                              stdout=subprocess.PIPE) as p:
            try:
                samples = struct.unpack("<48000h", p.stdout.read(96000))
            finally:
                p.terminate()
        rms = math.sqrt(sum(x*x for x in samples)/len(samples))/32768
        self.assertAlmostEqual(rms, 0.25/math.sqrt(2), places=3)
        self.assertAlmostEqual(sum(a <= 0 < b for a,b in zip(samples, samples[1:])), 440, delta=1)


if __name__ == "__main__":
    unittest.main()
