# OmniMic

The Mac Studio follows OmniHID's serial log and sends 48 kHz signed 16-bit
little-endian mono over two SSH connections. Each remote sink duplicates mono
to stereo on BlackHole 2ch. Select BlackHole 2ch as the microphone in remote
apps. Local apps keep their normal microphone. Mute only affects forwarding.

1. On the Studio, configure noninteractive SSH aliases `ska` and `vana`.
   Both Macs need BlackHole 2ch and must support the Studio's compiled binary.
   Use Python 3.9+ and the Xcode command line tools on the Studio.
2. Run `./test.sh` and `build/omnimic-capture --list-devices` here.
3. Run `./omnimic.py deploy` to build and copy the sink over SSH.
4. Run `./omnimic.py selftest` with the router stopped. This sends a 440 Hz
   tone to each remote in turn. Close calls first. Allow microphone access on
   both remotes for the SSH recording sessions. Each active RMS should be
   near 0.177 and the other below 0.001. A timeout or denial leaves recording
   unverified. Normal remote playback does not record.
5. From a permanent checkout on the Studio, run `./omnimic.py install`.
   This links `~/.local/bin/omnimic`, installs and starts the user LaunchAgent.
   Grant the Studio microphone access. Use `omnimic status` and check
   `~/.config/omnimic/router.log` for errors.

The first command writes defaults to `~/.config/omnimic/config.json`.
Set `input_device` to an exact device name or leave it null for the default.
Restart after edits with `omnimic stop` and `omnimic start`. Use
`omnimic uninstall` to remove the local agent and link. No remote daemon
or listening port is installed. For foreground use, run `./omnimic.py run`.

Commands also work as newline-delimited text over the private Unix socket
`~/.config/omnimic/control.sock`. Each connection returns one JSON response.

- `status` reports the observed slot, lock, selected slot, mute state, SSH
  sessions and capture activity. A connection alone does not prove playback.
- `lock ska`, `lock 1` (local), or `lock vana` overrides the log until `unlock`.
- `mute`, `unmute`, and `toggle-mute` control both remote streams.

Lock and mute are in memory and reset on restart. Routing starts silent until
a slot is known. The last observed slot persists during log rotation or if the
logger stops. Unknown slots and missing microphones send silence. The router
retries failed capture and SSH sessions independently.

With the default input, a macOS input change triggers immediate capture
restart. Failed starts retry every three seconds. Each sink keeps up to six
10 ms frames of incoming audio, drops the oldest on overflow, and plays
silence on underrun. The 60 ms limit covers the sink buffer only. SSH and
CoreAudio can add latency.

The recording probe allows the requested duration plus three seconds,
including microphone authorization. If the first probe times out, check
System Settings → Privacy & Security → Microphone on the remote and retry.
