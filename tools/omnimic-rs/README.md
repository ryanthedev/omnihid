# OmniMic v2

`omnimic` sends the Mac Studio's microphone to whichever Mac OmniHID is controlling. The
router runs on the Studio as a LaunchAgent. It starts `omnimic sink` on each remote over SSH,
sends encrypted audio over UDP, and the sink plays it into `BlackHole 2ch`, which apps there
use as their microphone.

Router and remotes run the same binary, and must run the same build.

## Requirements

- **Studio:** Rust (edition 2024), a *Developer ID Application* certificate with its private
  key in the keychain, and `tools/serial_log.py` maintaining `latest.log`.
- **Each remote:** `BlackHole 2ch`, and SSH that works without a prompt from the Studio.
  Check with `ssh -oBatchMode=yes ska true`.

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
| `omnimic status [--pretty] [--watch]` | The router's state, as JSON or text |
| `omnimic mute`, `unmute`, `toggle-mute` | Silence every remote, or stop doing so |
| `omnimic lock <slot or name>`, `unlock` | Pin the route, or follow OmniHID again |
| `omnimic logs` | Print the router's log |
| `omnimic devices` | Audio devices, by the names that `input_device` accepts |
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

## Deploy

`deploy` builds a release when it runs from this workspace, and otherwise ships itself. On
each remote it uploads to a temporary file next to `remote_bin`. It replaces the old binary
only if the new one arrived complete, reports the Studio's `--version`, and can use
`BlackHole 2ch`. Otherwise the old binary stays. One failing remote does not hold up the
others, but the command then exits with 1.

A wrong sample rate of `BlackHole 2ch` is only a warning, because the sink corrects it. A wrong
sample format or a CoreAudio error is a failure, here and in `diag`.

It never touches v1's sink, which `rollback-v1` needs: `~/.local/bin/omnimic-sink`, and
`remote_sink` if the config has it. Each remote refuses if `remote_bin` is the same file under
another name, such as a link.

A running router keeps using the old sinks. Restart it with `omnimic stop && omnimic start`.

`--version` ends in a hash of the sources, so two different builds never look alike.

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
| `--overload-policy <delayed-dry or silence>` | What to send while DFN3 is late |

DFN3 runs on its own thread and has 10 ms for each frame. When it misses that, `delayed-dry`
sends the unfiltered voice of the same moment, so noise may be heard briefly. `silence` sends
nothing, which is a hole in the audio. `delayed-dry` is the default.

A config that already names `"overload_policy": "silence"` keeps it. Earlier versions of
`omnimic denoiser` and `omnimic config migrate` wrote that value. To change it, run
`omnimic denoiser dfn3 --overload-policy delayed-dry`.

DFN3's thread has a real-time policy while it processes audio, so that other programs do not
delay it. If macOS refuses the policy, the log says so once, and audio goes on without it.

## Selftest

The router must be stopped, and cannot start during the test: `omnimic stop`.

It first checks the DSP chain without any device. Then it sends a 440 Hz tone to each remote
in turn, and measures every remote each time:

- **Tier 1** is what the sink writes to BlackHole. It needs no permission. The RMS must be
  0.14 to 0.21 on the active remote, and below 0.001 on the others.
- **Tier 2** records BlackHole on the remote, as a meeting app does. It has the same limits,
  but macOS returns silence unless SSH sessions there have microphone access.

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
version, `BlackHole 2ch`, and round trips over LAN and overlay. The router must run for the
microphone and round-trip checks.

`omnimic bench` watches the running router for 10 s, or `--duration N` seconds. It prints
percentiles of round trip, jitter and loss for each remote, and exits with 1 if one never
answered.

`omnimic bench --offline` needs no router. It prints the time to process a 10 ms frame and the
number of heap calls while doing so, and exits with 1 unless that is 0. Use a release build.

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
| `dsp.overload_policy` | `delayed_dry` | While DFN3 is late: `delayed_dry` sends unfiltered voice, `silence` sends nothing |
| `network.prefer_lan` | `true` | `false` uses only the overlay, when there is one |
| `network.overlay_ips` | `{}` | Slot name to its overlay IPv4 address, such as Tailscale's. Include the Studio's own slot, or the overlay is never used |
| `privacy.reboot_mute_policy` | `reset` | Mute after a reboot: `reset`, `preserve` or `always_muted` |
| `logging.level` | `info` | Checked but not used yet: everything is logged |
| `logging.max_bytes` | `5242880` | Size at which the log rotates |
| `logging.max_files` | `3` | Log files to keep, including the current one |
| `logging.dedup_window_secs` | `30` | Repeated lines within this time are counted, not written |

## Tests

`cargo test` needs no remote, keychain or launchd. `crates/omnimic/tests/ops_tests.rs` runs the
operator commands against fakes.
