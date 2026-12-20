import asyncio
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
import sys
from pathlib import Path
path = Path(sys.argv[1])
print("ready", flush=True)
with path.open("ab") as f:
    f.write(sys.stdin.buffer.read(960))
""")
            async def received(size):
                while not path.exists() or path.stat().st_size < size:
                    await asyncio.sleep(0.02)

            with patch.object(m, "SSH", [sys.executable, str(script), str(path)]):
                task = asyncio.create_task(m.remote(state, 0, "ska", queue))
                try:
                    await queue.put(b"a"*960)
                    await asyncio.wait_for(received(960), 3)
                    state.command("mute")
                    for _ in range(300):
                        if path.stat().st_size >= 1920:
                            break
                        if not queue.full():
                            await queue.put(b"b"*960)
                        await asyncio.sleep(0.02)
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
