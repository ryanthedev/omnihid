# OmniMic v2

`omnimic` sends the Mac Studio's microphone to whichever Mac OmniHID is controlling. The
router runs on the Studio as a LaunchAgent. It starts `omnimic sink` on each remote over SSH,
sends encrypted audio over UDP, and the sink plays it into a virtual microphone, which apps
there use as their input: `OmniMic` if its [driver](#omnimicdriver) is installed and live, and
otherwise `BlackHole 2ch`. With the driver on the Studio, apps there get the same audio.

Router and remotes run the same binary, and must run the same build. A sink of a build with
another protocol is refused, and the log says to run `omnimic deploy`.

## Requirements

- **Studio:** Rust (edition 2024), a *Developer ID Application* certificate with its private
  key in the keychain, and `tools/serial_log.py` maintaining `latest.log`.
- **Each remote:** OmniMic.driver or `BlackHole 2ch`, and SSH that works without a prompt from
  the Studio. Check with `ssh -oBatchMode=yes ska true`.

## Cutover from v1

Run these on the Studio, from `tools/omnimic-rs`:

1. Build: `cargo build --release`
2. Copy it to the remotes: `target/release/omnimic deploy`
3. Install it and replace v1: `target/release/omnimic install`
4. Answer the microphone prompt on the Studio's screen.
5. Check everything: `omnimic diag`
6. Prove the routing: `omnimic stop && omnimic selftest; omnimic start`

If anything is wrong, `omnimic rollback-v1` returns to v1.

## Commands

| Command | What it does |
| --- | --- |
| `omnimic status [--pretty] [--watch]` | The router's state, as JSON or text. `--watch` goes on after every change. See [Control socket](#control-socket) |
| `omnimic mute`, `unmute`, `toggle-mute` | Silence every remote, or stop doing so |
| `omnimic pin <slot or name>`, `follow` | Pin the route, or follow OmniHID again. `lock` and `unlock` are the same. See [Pinned microphone](#pinned-microphone) |
| `omnimic logs` | Print the router's log |
| `omnimic devices` | Audio devices, by the names that `input_device` accepts |
| `omnimic driver <build\|status\|install\|uninstall>` | The virtual microphone. See [OmniMic.driver](#omnimicdriver) |
| `omnimic process <in.wav> [out.wav]` | Run a recording through the DSP chain. See [Process](#process) |
| `omnimic replay <in.wav> --link <delays.csv> <out.wav>` | Hear and measure a recording over a bad link. See [Replay](#replay) |
| `omnimic denoiser <off\|rnnoise\|dfn3>` | Choose the live noise suppression. See [Denoiser](#denoiser) |
| `omnimic config migrate` | Rewrite the config with every v2 key |
| `omnimic deploy [--allow-adhoc]` | Replace the binary on every remote |
| `omnimic install [--allow-adhoc]`, `uninstall` | Install and start the router, or remove it |
| `omnimic start`, `stop` | Load or unload the LaunchAgent |
| `omnimic rollback-v1` | Return to v1 |
| `omnimic selftest` | Play a tone on each remote in turn and measure all of them |
| `omnimic diag` (or `doctor`) | Check every link of the chain |
| `omnimic bench [--offline \| --duration N]` | Measure DSP cost, or the connections |

`omnimic run` and `omnimic sink` are started by launchd and by the router.

## Pinned microphone

`omnimic pin ska` sends the microphone to `ska` until `omnimic follow`, wherever the keyboard
and mouse are. While the route is pinned, a slot switch, a restart of the board and a missing
serial log do not interrupt the audio. Without a pin the route follows OmniHID, and is silent
while the board switches or restarts.

The keyboard can do the same. The firmware prints a line in the serial log for each chord:

| Chord | Line | Same as |
| --- | --- | --- |
| `LAlt+Shift+1` to `4` | `OMNIMIC cmd=pin slot=N` (`N` is `0` to `3`) | `omnimic pin N` |
| `LAlt+Shift+0` | `OMNIMIC cmd=follow` | `omnimic follow` |
| `LAlt+Shift+M` | `OMNIMIC cmd=mute-toggle` | `omnimic toggle-mute` |

A slot that is not in the config is refused, and the route stays. Pinning the slot without a
remote selects the Studio's own microphone. The router's log has every change, and whether the
keyboard or a command made it.

- **A pin ends when the router restarts.** This is deliberate, so that a forgotten pin does not
  last. Mute is kept, see `privacy.reboot_mute_policy`.
- **Old chords are not repeated.** The router ignores those that are already in the log when it
  opens it. That includes one pressed in the instant in which a new log file starts: press it
  again.
- Mute silences a pinned route too, and moving the pin silences the old Mac before the new one
  is heard.

## Control socket

Other programs on the Studio can read and change the route at `~/.config/omnimic/control.sock`,
a Unix stream socket that only the router's user may open. Send one command as a line. The
router answers with one line of JSON and closes the connection. If something is wrong, the
answer is `{"error": "..."}`.

| Command | What it does |
| --- | --- |
| `status` | The state |
| `watch` | The state now and after each change. The connection stays open |
| `pin <slot or name>` or `lock ...` | Pin the route |
| `follow` or `unlock` | Follow the keyboard |
| `mute`, `unmute`, `toggle-mute` | Silence everything, or stop doing so |
| `diag` | The state with every recent round trip |

A command may also be JSON: `{"cmd": "pin", "target": "ska"}`. Those that change something
answer with the new state. Try it:

```sh
printf 'pin ska\n' | nc -U ~/.config/omnimic/control.sock
```

In the state, `route` says where the microphone goes:

| Key | Meaning |
| --- | --- |
| `mode` | `pinned` or `follow` |
| `target` | `{"slot": 0, "name": "ska"}`, or `null` when silent. The pinned slot is in `locked`, also while muted |
| `keyboard_slot` | The slot that OmniHID controls, or `null` while it switches, restarts or is not known |
| `muted` | Whether everything is muted |
| `away` | `true` when pinned to another slot than the keyboard's. `false` while that is not known |
| `changed_by` | What last changed the mode, pinned slot, target or mute: `keyboard` (a chord, a slot switch or the serial log), `control` (a command) or `start` |
| `changed_at` | When, in UTC: `2026-12-24T20:15:00.123Z` |

`slots` lists the configured slots as `{"id": 0, "name": "ska", "connected": true}`. `connected`
is `null` for a slot without a remote, which is the Studio's own.

`watch` sends the whole state as one line at once, again when `route`, `slots` or
`capture.state` changes, and at least every 5 s. Read until the connection closes, which
means that the router stopped. Changes in quick succession may arrive as one line, which has
the latest state. A watcher that does not read is disconnected after some seconds. There can be
16 watchers, and the next one gets an error.

## Deploy

`deploy` builds a release when it runs from this workspace, and otherwise ships itself. On
each remote it uploads to a temporary file next to `remote_bin`. It replaces the old binary
only if the new one arrived complete, reports the Studio's `--version`, and can use `OmniMic`
or `BlackHole 2ch`. Otherwise the old binary stays. One failing remote does not hold up the
others, but the command then exits with 1.

A wrong sample rate of `BlackHole 2ch` is only a warning, because the sink corrects it. A wrong
sample format or a CoreAudio error is a failure, here and in `diag`.

It never touches v1's sink, which `rollback-v1` needs: `~/.local/bin/omnimic-sink`, and
`remote_sink` if the config has it. Each remote refuses if `remote_bin` is the same file under
another name, such as a link.

A running router keeps using the old sinks. Restart it with `omnimic stop && omnimic start`.

`--version` ends in a hash of the sources, so two different builds never look alike.

## OmniMic.driver

A CoreAudio plug-in that adds a microphone named `OmniMic`. Unlike BlackHole it has no output,
so no app can play into it by mistake. Sinks prefer it when it is live.

| Command | What it does |
| --- | --- |
| `omnimic driver install` | Build, sign and install it on this Mac |
| `omnimic driver install --remote <alias or all>` | The same on remotes. The alias is the slot's `ssh` value |
| `omnimic driver status [--json] [--remote ...]` | Whether it is installed and live, its version and its clients |
| `omnimic driver uninstall [--remote ...]` | Remove it |
| `omnimic driver build [--out DIR] [--producer-uid UID]` | Only build and sign it |

Installing and uninstalling need `sudo` on the Mac in question, which asks for the password in
a terminal. They restart `coreaudiod`, so **all audio on that Mac is interrupted**. Afterwards
the command checks that the driver is live, or gone. If a new driver does not come up, the
previous one is restored. Nothing happens if the same driver is already live, unless you add
`--force`.

The driver accepts audio from one user only, whose id is built in: the user who installs it,
or on a remote the SSH user. `install --bundle PATH` installs a driver that was built earlier,
if it has the right id. For `--allow-adhoc`, see [Signing](#signing).

Sinks choose their device when they start, so restart the router after a change on a remote:
`omnimic stop && omnimic start`. Then select `OmniMic` as the microphone in your apps.
On the Studio, `privacy.local_mode` decides when its own `OmniMic` carries audio.

## Signing

macOS remembers microphone access by the binary's signature. With a Developer ID it survives
rebuilds. An ad-hoc signature is tied to one exact build (its `cdhash`), so every build loses
access.

`install` and `deploy` therefore refuse to run without a Developer ID. Check for one with
`security find-identity -v -p codesigning`. `--allow-adhoc` accepts an ad-hoc signature, with
a warning. `diag` keeps failing until the installed binary has a real one.

Over SSH the keychain is locked. Run `security unlock-keychain` first.

## Install

`install` works only on a Mac Studio. It signs a copy of the release and backs up v1 before it
stops anything. Then it waits up to 5 s for the old router to unload and to release
`router.lock`, and up to 5 s for the new one to answer. If the old router does not stop,
nothing is replaced.

`install`, `uninstall`, `start`, `stop` and `rollback-v1` run one at a time. A second one says
that it is waiting, and continues when the first is done.

The first complete backup of v1 is kept, even if another v1 is installed later. To back up a
different v1, move `v1-backup` away before you run `install`. `install` warns if
`rollback-v1` could not use the backup.

| Path | Content |
| --- | --- |
| `~/.local/libexec/omnimic/omnimic` | The signed binary |
| `~/.local/bin/omnimic` | Symlink to it |
| `~/Library/LaunchAgents/com.omnihid.omnimic.plist` | The LaunchAgent |
| `~/.config/omnimic/config.json` | The config, written with defaults if missing |
| `~/.config/omnimic/omnimic.log` | The router's log |
| `~/.config/omnimic/launchd-panic.log` | Whatever it printed when it crashed |
| `~/.config/omnimic/v1-backup/` | v1's plist and symlink |
| `~/.config/omnimic/operation.lock` | Held while a command changes the installation. Do not remove it |

`uninstall` keeps the config and the backup.

## Return to v1

`omnimic rollback-v1` stops v2, restores v1's plist and symlink from the backup, and starts
v1. It uses only local files, so it needs no network.

Before stopping v2 it checks that the backup is v1's, that its Python can load `omnimic.py`,
and that `tools/omnimic/build/omnimic-capture --list-devices` runs. Otherwise it refuses, so keep
`tools/omnimic` and its `build` where they are. It succeeds only when v1 itself answers on the
control socket. If v1 does not, see `~/.config/omnimic/router.log`.

`~/.local/bin/omnimic` is v1 afterwards. To return to v2, run
`target/release/omnimic install` from here.

## Denoiser

`omnimic denoiser dfn3` writes the choice to the config. A running router applies it after
`omnimic stop && omnimic start`. Options that are not given keep their value:

| Option | Meaning |
| --- | --- |
| `--attenuation-limit-db <0..60 or unlimited>` | How far DFN3 may lower noise |
| `--mix <0..1>` | Share of the filtered signal |
| `--overload-policy <delayed-dry or silence>` | What to send while DFN3 is late or starts anew |

DFN3 runs on its own thread and has 10 ms for each frame. When it misses that, `delayed-dry`
sends the unfiltered voice of the same moment, so noise may be heard briefly. `silence` sends
nothing, which is a hole in the audio. `delayed-dry` is the default. Either way the sound changes
over 2 ms and not at once, so a late frame does not click. This adds no latency.

After three late frames in a row a new DFN3 model takes over. It has no voice to give for its
first 40 ms, and only weakened voice for 20 ms more, because it looks ahead and back in time.
`delayed-dry` sends the unfiltered voice until then. `silence` sends nothing for the 40 ms, and
then what the model gives. A new model also starts with every route, so with `delayed-dry` the
first 20 ms of voice are unfiltered, which keeps the first syllable whole. Audio from before the
route change is never sent. With `--mix 0` there is nothing to wait for.

A config that already names `"overload_policy": "silence"` keeps it. Earlier versions of
`omnimic denoiser` and `omnimic config migrate` wrote that value. To change it, run
`omnimic denoiser dfn3 --overload-policy delayed-dry`.

## Process

`omnimic process in.wav out.wav` runs a recording through the same DSP chain as live audio,
without any device or router. The input is 48 kHz, mono or stereo, as 16-bit, 24-bit or float.
The output is mono float.

The settings come from the config. `--denoiser`, `--attenuation-limit-db`, `--mix`, `--gain-db`,
`--hpf-hz` and `--ceiling-dbfs` override them for this run. `--json` prints the levels and
processing times as JSON.

`omnimic process in.wav --ab-dir DIR` compares the denoisers: it writes `off.wav`,
`rnnoise.wav`, `dfn3.wav` and `report.json` to `DIR`, aligned in time.

## Replay

`omnimic replay in.wav --link delays.csv out.wav` writes what an app on a remote would hear if the
link delayed the audio like that. The recording goes through the same receiver and playback as
live audio, on a simulated clock, without any device or router. Equal inputs give equal files.
The input is as for `process`, but the DSP chain is not applied. The output begins when the
recording does, so it is later by the latency.

The CSV has one row for each 10 ms packet: its delay in ms, or `lost` if it never arrives. It
repeats if the recording is longer. Lines with `#` and the title `delay_ms` are skipped.
Measured links are in `crates/omnimic/tests/data`.

`--json` prints the measurements as JSON:

| Key | Meaning |
| --- | --- |
| `never_played_ms` | Input that is not heard |
| `caught_up_ms` | Input that was merged with its neighbours, to play faster. It counts as heard |
| `inserted_ms`, `inserted_count` | Silence or concealment between the first and last input heard, and in how many places |
| `above_target_s` | Time heard with more than 100 ms above the target latency, which is the buffer's target and the link's shortest delay |
| `longest_above_target_s` | The longest part of that without a break |
| `longest_latency_ms`, `mean_latency_ms` | From recording a sample to hearing it. `null` if nothing is heard |
| `largest_join_step` | The largest step between two samples where audio stops, returns or skips. Full scale is 1 |
| `largest_join_excess` | By how much a step there exceeds the largest one of the input nearby |
| `largest_join_click` | The same, but compared with the input as drift correction may read it, between its samples. 0 is no click |

## Latency and bad links

The sink buffers audio to bridge delays. It starts with 30 ms on LAN and 50 ms on the overlay,
and a link without delays stays there. Audio that comes later than that is not thrown away. It is
played late, and then a little faster, until the latency is back at the target:

- Speech is at most 1.25 times as fast. The sink leaves out whole periods of the voice, so the
  pitch stays. Pauses are shortened more. After a stall of 1.5 s this takes less than 8 s.
- It holds up to 2 s. Beyond that it drops the oldest audio, but pauses first.
- When audio is missing, the voice goes on for at most 100 ms while it fades out, and then there
  is silence. Shortly before the buffer runs dry, it plays a little slower.

The target follows the link. If more than 4 % of the packets are later than the target, it rises to
what the others need, up to 400 ms. A single stall is heard once and does not raise the target. If
a stall of up to 150 ms returns within 16 s, the target rises, and the next one is bridged. Longer
stalls do not raise it. The target falls again when the link has been better for 16 to 20 s.

A route change, a mute, a reconnect and a sleep discard everything that waits, at once.

When the Studio takes the route from a Mac that it cannot reach, so that nothing confirms the
silence there, the next Mac plays 500 ms after the last packet was sent. It was 300 ms before. To
keep to that, a sink that gets no audio for 450 ms is silent. It holds what it has for 2 s and goes
on only when audio arrives that was sent less than 450 ms ago, because older audio may be from
before the route moved. While it waits for that, more than 2 s can pile up, and the oldest is
dropped.

The Studio's own microphone has no link, but a queue between the processing and the driver. It
holds 19.5 ms on average, the least that lasts in simulations: a microphone that delivers 512
samples at a time makes some 10 ms blocks 10 ms later than others, and the rest covers up to 4 ms
of scheduling delay and a microphone clock that is 50 ppm slow.
After a route change the queue starts with at least 26 ms, partly silence, and then returns to
its average within minutes. It never holds audio from before a route change or mute either.

`omnimic status` shows the latency of each remote's buffer now as `latency_ms`, next to its
`target_ms`. `depth_ms` is the part of it that has arrived.

Both ends mark their UDP packets as voice in two ways. macOS's service type sets the priority on
the way out of the sending Mac. DSCP EF is part of the packet, and an access point chooses its
queue by it. While the Studio uploaded over the same Wi-Fi, the median delay was 99 ms without EF
and 29 ms with it. If macOS refuses EF, the log says so once and audio goes on without it.

The threads that process, send, receive and play audio have a real-time policy, so that other
programs on a busy Mac delay them less. If macOS refuses it, the log says so once and audio goes
on without it. Model loading, discovery, logging and SSH never run with it.

## Dropouts

When audio dropped out, the log has a line for each affected remote, at most one every 10 s. The
Studio's own microphone has its own line. Each has the start of the interval, the load average,
the counters, and where they point to:

| Origin | Evidence |
| --- | --- |
| `sender` | On the Studio: the denoiser or the microphone missed frames, or packets left late |
| `link` | Packets were lost, or arrived late although they left on time |
| `sink` | On the remote: the sink itself was held up |
| `unclear` | No counter explains the gap |

Three numbers say what the listener heard. They are counted apart:

| Counter | Meaning |
| --- | --- |
| `concealed_ms` | Nothing was there to play: the end of the voice was continued, or it was silent |
| `discarded_ms` | Audio arrived but was not played, because it was too late or there was too much |
| `caught_up_ms` | By how much playing faster has lowered the latency. Nothing is lost, so this alone is no dropout |

More than one can apply. This is evidence and no proof: compare several lines, and the load at
those times, before you change anything. Route changes, stopped remotes and reconnects are not
reported.

`omnimic status` has the totals since the router started. With `--pretty`, `dropouts` shows only
what was lost. What was played faster, the longest delays, and frames that nobody heard because
the remote was away, are listed apart, since they are normal on a healthy remote. `omnimic diag`
sums up the last hour by origin and says what to check next.

## Selftest

The router must be stopped, and cannot start during the test: `omnimic stop`.

It first checks the DSP chain without any device. Then it sends a 440 Hz tone to each remote
in turn, and measures every remote each time. If OmniMic.driver is installed on the Studio, its
microphone is tested like a remote's:

- **Tier 1** is what the sink writes to the virtual microphone. It needs no permission. The RMS
  must be 0.14 to 0.21 on the active remote, and below 0.001 on the others.
- **Tier 2** records that microphone on the remote, as a meeting app does. It has the same
  limits, but macOS returns silence unless SSH sessions there have microphone access.

| Exit code | Meaning | What to do |
| --- | --- | --- |
| `0` | Both tiers passed on every remote | Nothing |
| `2` | `PLAYOUT_OK_LOOPBACK_TCC_ZEROED`: tier 1 passed everywhere, but macOS withheld a tier 2 recording | See below |
| `1` | Wrong route, leak, wrong level, or something could not be measured | Read the `FAIL` lines, then `omnimic diag` |

For exit code 2, on the remote that it names, open System Settings > Privacy & Security >
Microphone and turn on `sshd-keygen-wrapper`. If it is not listed, run the selftest again and
answer the prompt on that Mac's own screen. This grants microphone access to all SSH sessions
on that Mac. Normal use does not need it, so you may leave it off and accept exit code 2.

## Diagnosis

`omnimic diag` prints `ok`, `WARN` or `FAIL` for each check, with the next step for the last
two. It exits with 1 if any check failed. It covers the config, the embedded `Info.plist`, the
signature, microphone access, the serial log, the control socket, and for each remote the
version, `OmniMic` or `BlackHole 2ch`, round trips over LAN and overlay, and recent
[dropouts](#dropouts). The router must run for the microphone, round-trip and dropout checks.

`omnimic bench` watches the running router for 10 s, or `--duration N` seconds. It prints
percentiles of round trip, jitter and loss for each remote, and exits with 1 if one never
answered.

`omnimic bench --offline` needs no router. It prints the time to process a 10 ms frame and the
number of heap calls while doing so, then the same for the slowest render callback of a sink when
two seconds of audio are waiting. It exits with 1 unless there are no heap calls. `--denoiser`
chooses another denoiser than the config's. Use a release build.

## Config

`~/.config/omnimic/config.json` is read when the router starts. Every key is optional, and
unknown keys are errors.

| Key | Default | Meaning |
| --- | --- | --- |
| `slots` | `ska`, `mac`, `vana` at `0`, `1`, `2` | OmniHID slot (`0` to `3`) to `{"name", "ssh"}`. `"ssh": null` is a slot without a remote |
| `log_path` | `/Users/r/repos/omnihid/logs/latest.log` | The serial log's symlink |
| `input_device` | `null` | Microphone name, or `null` for the system's default |
| `remote_bin` | `~/.local/bin/omnimic` | The binary on the remotes |
| `remote_sink` | none | v1's sink. v2 only keeps it for v1 |
| `dsp.gain_db` | `0` | -12 to 18 |
| `dsp.hpf_hz` | `0` | High-pass filter: `0` is off, or 20 to 300 |
| `dsp.limiter_ceiling_dbfs` | `-1` | -6 to -0.1 |
| `dsp.denoiser` | `off` | `off`, `rnnoise` or `dfn3` |
| `dsp.attenuation_limit_db` | `15` | DFN3 only: 0 to 60, or `null` for no limit |
| `dsp.mix` | `1` | Share of the filtered signal: 0 to 1 |
| `dsp.overload_policy` | `delayed_dry` | While DFN3 is late or a new model starts: `delayed_dry` sends unfiltered voice, `silence` sends nothing |
| `network.prefer_lan` | `true` | `false` uses only the overlay, when there is one |
| `network.overlay_ips` | `{}` | Slot name to its overlay IPv4 address, such as Tailscale's. Include the Studio's own slot, or the overlay is never used |
| `privacy.reboot_mute_policy` | `reset` | Mute after a reboot: `reset`, `preserve` or `always_muted` |
| `privacy.local_mode` | `follow` | When the Studio's own `OmniMic` carries audio: `follow` while OmniHID controls the Studio, `always` unless muted, or `off` |
| `logging.level` | `info` | Checked but not used yet: everything is logged |
| `logging.max_bytes` | `5242880` | Size at which the log rotates |
| `logging.max_files` | `3` | Log files to keep, including the current one |
| `logging.dedup_window_secs` | `30` | Repeated lines within this time are counted, not written |

## Tests

`cargo test` needs no remote, keychain or launchd. `crates/omnimic/tests/ops_tests.rs` runs the
operator commands against fakes.
