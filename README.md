# OmniHID

Bluetooth HID multiplexer: one keyboard and mouse shared across up to four
computers. See `PRODUCT.md` for product context and `DESIGN.md` for the
architecture and protocol details.

## Keyboard shortcuts

These chords are handled by the device and never reach the computer.

| Chord | Action |
|---|---|
| `LAlt` + `1` … `4` | Switch to target 1-4 (restarts BLE while USB Host stays connected) |
| `LAlt` + `Shift` + `1` … `4` | Pin the OmniMic microphone to slot 0-3; the keyboard target stays where it is |
| `LAlt` + `Shift` + `0` | Microphone follows the keyboard target again |
| `LAlt` + `Shift` + `M` | Toggle microphone mute |
| `LAlt` + `S` | Enter / leave settings mode |

### Microphone chords

Either `Shift` works. OmniHID does not touch the microphone itself: it announces
the request on the serial log, and the OmniMic router on the Mac, which tails
that log, acts on it. Each press prints exactly one line, at INFO level whether
or not diagnostic logging is on. These payloads are a stable interface:

| Chord | Log payload |
|---|---|
| `LAlt+Shift+1` … `4` | `OMNIMIC cmd=pin slot=N` (`N` = 0-3) |
| `LAlt+Shift+0` | `OMNIMIC cmd=follow` |
| `LAlt+Shift+M` | `OMNIMIC cmd=mute-toggle` |

As with every log line, the ESP-IDF prefix comes first:
`I (12345) omnihid: OMNIMIC cmd=follow`.

Holding a chord does not repeat it. The digit or `M` stays hidden from the
computer until it is released, even if the modifiers go up first; other keys and
the modifiers are forwarded as usual. In settings mode these chords do nothing.

### Settings mode

`LAlt+S` enters a modal layer for adjusting the device itself. **While it is
active the keyboard does not type to the computer** — every keystroke is
captured, so a stray key during adjustment cannot land in whatever is open.

| Key | Action |
|---|---|
| `-` | Mouse sensitivity down one step |
| `=` | Mouse sensitivity up one step |
| `0` | Reset sensitivity to default (5x) |
| `[` and `]` | Decrease or increase speed for both scroll axes |
| `9` | Reset both scroll axes to 1× |
| `L` | Toggle verbose diagnostic logging |
| `K` | Key identify — report each keystroke to the serial log |
| `Backspace` `Backspace` | Forget this target's pairings and reboot (see below) |
| `Esc` | Leave settings mode (or leave key identify, if in it) |

Sensitivity is a single multiplier from 1x to 12x, saved to NVS the moment it
changes and restored on boot. 1x is raw hardware movement with no acceleration;
the setting is the maximum multiplier applied to fast movement, and the
slow-movement multiplier is derived from it.

**One step is a third of a multiplier**, so it takes three presses to move from
5x to 6x and 33 to cross the whole range. Whole-multiplier steps were too coarse
to settle on — at the low end one step doubled the sensitivity. Internally the
level is stored as thirds (`MOUSE_SENS_MIN` 3 … `MOUSE_SENS_MAX` 36, default
15); the fractional multiplier is applied with a carried remainder so slow
movement is not lost to rounding.

There is no on-device feedback for the current setting — when tethered over USB
it is printed to the serial log as e.g. `mouse sensitivity 5.3x`, otherwise you
go by feel. Changing the step size versioned the NVS key, so the first boot
after this change starts from the 5x default regardless of what was stored.

### Forgetting a target (re-pairing a computer)

A target can end up in a state where the computer sees "OmniHID n", clicks
Connect, and nothing happens: the link comes up but never encrypts, and there
is nothing to "Forget" on the computer because it never finished connecting.
The way out is to wipe the board's half of the pairing.

1. `LAlt+n` to the target you want to reset.
2. `LAlt+S`, then `Backspace` twice. The first press only arms it (any other
   key cancels); the second wipes that target's pairings and reboots the board
   into the same target, clean.
3. On the computer, Connect to "OmniHID n" — it pairs as a brand-new device.

Only the booted target is touched; the other three keep their pairings.

### Key identify (`tools/keyview.py`)

There is no display on this device, so "which physical key is LAlt?" is
otherwise unanswerable — you press something and either the chord fires or
nothing visible happens, and nothing-happened is indistinguishable from a dead
link. `K` inside settings mode reports each keystroke out the serial log
instead, and `tools/keyview.py` renders it:

```
tools/keyview.py                 # finds the board itself
tools/keyview.py --raw           # also echo the underlying KEYID lines
```

```
14:22:31  LAlt
14:22:31  LAlt + s   <- settings mode toggle
14:22:32  (all released)
```

Modifiers are named in full (`LAlt` vs `RAlt`) because telling left from right
is the entire question a raw `0x04` fails to answer. Releases are shown as well
as presses, and a bare modifier with no keycode still reports — otherwise the
one key you most want to identify is the one key invisible to the tool.

It lives inside settings mode on purpose: that layer already swallows the
keyboard, so nothing pressed while identifying can reach the computer. This is
a keyboard tester, **not** a log of what you type — outside the sub-mode no
keystroke is ever reported, and leaving settings mode disarms it.

The port takes one reader, so stop any running capture before starting keyview.

### Diagnostic logging

`L` inside settings mode turns the verbose diagnostics on and off at runtime.
They are **off on boot and deliberately not persisted** — a diagnostic mode that
survives a reboot is one that gets left on by accident.

They are off by default because they are too noisy to live with: the glitch dump
alone is ~100 lines per burst, and at 115200 baud a chatty mouse path is capable
of perturbing the timing it is trying to measure. Compiling them out behind a
`#define` was worse — the interesting events are rare and unpredictable, so
every experiment cost a rebuild and a reflash and the moment had usually passed.

| Line | Means |
|---|---|
| `MOUSE GLITCH suppressed` + 2s ring | Optical-sensor burst caught by the jerk filter |
| `scroll: rejected wheel=…` or `scroll: rejected pan=…` | The named USB axis exceeded ±8. Its delta was discarded. |
| `scroll: merged wheel=…` or `scroll: merged pan=…` | The named BLE axis exceeded ±12 in one packet. This should never appear. |
| `raw iface=N len=… […]` | Rate-limited dump of a report entering the mouse parser |

The state is announced on the same wire it controls (`=== DIAGNOSTICS ON ===`)
so a capture always says which mode produced it.

**The raw dump prints reports from the non-keyboard interfaces.** This device
exposes three of them, and if one turns out to carry keystrokes — NKRO keyboards
are often exposed exactly that way — they would reach the serial log while
diagnostics are on. That is a large part of why this is off by default and
thrown by hand rather than left running.

### Scrolling

Cyboard sends vertical wheel and horizontal pan together. OmniHID forwards
them as native HID Wheel and Consumer AC Pan. Positive pan moves right.
Moving both axes produces one diagonal scroll report.

In settings mode, `[` and `]` adjust both axes in steps of 1/12×. Press `9`
to return to 1×. The shared level is saved across reboots. Each axis keeps
its own fractional motion. Reversing or pausing for more than 200 ms clears
that axis’s remainder. A pointer spike suppresses movement and both scroll
deltas while preserving button state.

Each BLE packet can carry **up to 12 units per axis**. A diagonal packet
can carry 12 on both axes. Each axis banks up to 36 units and drops excess.
The timer drains the remainder as connection intervals become available.
Switching targets clears both scroll balances.

A previously paired computer may still expect four mouse bytes. Check
pointer, buttons and scrolling before changing pairings. See the
[compatibility assessment and hardware checklist](docs/scroll-compatibility.md).

## BOOT button recovery

While OmniHID is running, press and release **BOOT** (GPIO 0) in under 1.5 seconds
to log USB and BLE state, the USB controller's registers and a live keyboard
GET_PROTOCOL probe over serial.
OmniHID then cycles the USB root port so devices re-enumerate. If the keyboard
stays missing, the watchdog can escalate to a reboot. Hold BOOT for 1.5 seconds
or longer to restart the board directly.

## When the keyboard fails or freezes

**Failed transfers.** When a read from the keyboard or trackball fails, OmniHID
restarts that interface after 20, 50, 100, 250, 500 and 500 ms. If it fails a
seventh time without delivering any input, OmniHID cycles the USB root port.
After two such cycles in a row it logs `left stopped until it is connected
again` and leaves the interface alone; replug the keyboard. It does not reboot
for this.

**Freezes.** Sometimes input stops with no error at all. When there was no input
for 1 second, OmniHID asks the keyboard a question (GET_PROTOCOL) once a second.
If the keyboard gives neither an answer nor input for at least 2 seconds, OmniHID
cycles the USB root port. A keyboard that does not come back is judged missing
only 3 seconds after the port has power again. If two cycles do not help, OmniHID
reboots. If the port does not power on again, OmniHID retries for 3 seconds and
logs the result.

Before OmniHID cycles
the port or reboots for that, it logs what the USB controller looked like, on
lines that contain `USB_FREEZE`. Lines with `USB_BASELINE` show the same thing
on a healthy, idle bus, once after each keyboard connect. A keyboard that does
not support GET_PROTOCOL gets no such baseline. The BOOT button dump also uses
`USB_BASELINE`, whatever state the bus is in, so do not take that one as
healthy if you pressed BOOT because of a freeze.

```sh
grep -E "USB_(FREEZE|BASELINE)" logs/latest.log
```

Each set has the uptime, the health probes that succeeded since the last input
and the slowest of them since the connect, the time since the last input per
interface, and two register snapshots (`snap=1`, `snap=2`) at least 20 ms apart.
`t_us` is the exact time of each. Compare the two snapshots with each other,
then with the last baseline:

| Look at | What it shows |
|---------|---------------|
| `HFNUM`, low 16 bits | Frame number. It should advance by about 1 per ms between the snapshots; if it stands still, the controller sends no frames |
| `HPRT` | Bit 0: device connected. Bit 2: port enabled. Bit 7: suspended. Bit 12: port power on |
| `HCFG` bit 26, `HFLBADDR` | Periodic schedule on, and the address of its frame list. Without them no interrupt endpoint is polled |
| `HCCHAR` | Whose channel it is: bits 0-10 max packet size, 11-14 endpoint, 15 IN, 18-19 type (3 = interrupt), 22-28 USB address. Bit 31: enabled, bit 30: being disabled |
| `HCDMA`, bits 3-8, and `HCDMAB` | Current place in the channel's descriptor list and current DMA buffer address |
| `GNPTXSTS`, `HPTXSTS`, `GRSTCTL`, `GAHBCFG`, `HAINTMSK`, `HFIR` | Non-periodic/periodic TX FIFO queue status, reset/AHB state, channel interrupt mask, and frame interval |
| `flist` | Summary of the periodic scheduling frame list (`HFLBADDR`), including scheduled channel mask and per-channel slot counts |
| `trace` | Per-channel `CHENA` activation frame phase (`hf_b`/`hf_a`, `hfir`, `xcross` frame-boundary crossings, `seq`), HCD descriptor list pointer/bounds, and last `HCINT` sampled before W1C (`last_hcint`, `iseq`) |
| `qtd` | Raw QTD status and buffer words for `CHENA=1` channels whose HCD descriptor list passes internal-RAM, alignment, and index validation |
| `HCINT` and `HCINTMSK`, `HAINT`, `GINTSTS` and `GINTMSK` | An event that is set and unmasked in both snapshots was raised and remained pending across the gap |
| `USB_FREEZE hub_probe=` | On `USB_FREEZE` only (after snapshot capture and before port cycle), standard EP0 `GET_STATUS` to the external hub (`ok status=XX YY`, `timeout`, `unavail`, or `err=...`) to distinguish a wedged host controller from a downstream device hang |

USB addresses and channel numbers can change with each connect, so match
channels by endpoint and type, not by number.

Only interrupt endpoints use the frame guard before `CHENA`. At 48 MHz the
safe window starts 960 clocks (20 µs) after SOF and ends 1920 clocks (40 µs)
before EOF, inclusive. Outside that window the wrapper polls `HFNUM` for up
to 96 µs or 4096 reads, whichever comes first. An `HFIR` interval below 4800
clocks skips polling and counts as a timeout. Activation always proceeds,
even on timeout.

Each `USB_BASELINE` and `USB_FREEZE` channel trace reports activations that
waited (`gw`, including timed-out waits), timeouts (`gt`, including invalid
intervals), and the longest observed wait in microseconds (`gmax`). The
`hf_b` and `hf_a` samples bracket the HAL call after the guard, so `xcross`
excludes rollovers during polling.

These lines cannot prove by themselves whether the keyboard answers every poll
with NAK ("nothing to report") or never receives an IN token at all. An enabled
channel looks much the same in both cases. Likewise, paired `HCINT=0` snapshots
cannot exclude lost or intervening interrupts (the ISR clears `HCINT` via W1C
between samples; `trace` `last_hcint`/`iseq` only shows interrupts that reached
`usb_dwc_hal_chan_decode_intr()`). Telling wire-level NAKs from missing tokens
still takes a USB analyzer on the wire.

## Building and flashing

Use ESP-IDF v5.5.7 for the ESP32-S3.

**This machine's Homebrew Python installs are broken** (`pyexpat` fails to load
because it links against a `libexpat` older than the symbols it needs, which
breaks `ensurepip`, `venv` creation, and `platform.mac_ver()`). ESP-IDF's own
installer cannot build its virtualenv as a result. The working environment uses
a uv-managed standalone CPython instead, so `idf.py` needs `IDF_PYTHON_ENV_PATH`
pointed at it:

```sh
export PATH=/usr/bin:$PATH
export IDF_PYTHON_ENV_PATH=~/.espressif/python_env/idf5.5_py3.13_env
source ~/esp/esp-idf/export.sh
idf.py build
idf.py -p /dev/cu.wchusbserial5C381872461 flash
```

If that environment is ever lost, rebuild it without touching Homebrew:

```sh
uv venv --clear --python 3.13 ~/.espressif/python_env/idf5.5_py3.13_env
uv pip install --python ~/.espressif/python_env/idf5.5_py3.13_env/bin/python \
  -r ~/esp/esp-idf/tools/requirements/requirements.core.txt \
  -c ~/.espressif/espidf.constraints.v5.5.txt
```

## Tests

Host-side tests build with plain gcc — no ESP-IDF, no hardware:

```sh
cd test && cmake -S . -B build && cmake --build build
for t in build/test_*; do "$t"; done
```

For host and changed-line branch coverage, run `python3 test/host_coverage.py --base d018ccb` from the repo
root with CMake, Clang, llvm-profdata and llvm-cov installed. It builds and
runs the suite in a fresh directory under `FLOOR_SCRATCH` or the system temp
directory and prints the report path. See the [baseline and coverage
limits](docs/host-coverage.md).

## Reading the serial log

`idf.py monitor` works, but note that opening the port with default serial
settings asserts DTR/RTS and resets the board into download mode. To watch the
log without disturbing a running board, deassert both **before** opening the
port, and never run `esptool` against the port at the same time.

### Continuous capture (`tools/serial_log.py`)

Most failures worth chasing end in a reboot, which wipes the evidence unless
something was already listening. `serial_log.py` runs in the background, stays
attached through board resets and USB unplugs, and appends every line with a
millisecond timestamp to `logs/serial-YYYYMMDD-HHMMSS.log` (`logs/latest.log`
points at the current file). A new file starts every 10MB, and the oldest are
deleted to keep the set under 100MB — weeks of normal use, since the board is
silent while idle.

```sh
PY=~/.espressif/python_env/idf5.5_py3.13_env/bin/python
$PY tools/serial_log.py start
$PY tools/serial_log.py mark "clicked Connect on the MacBook"
$PY tools/serial_log.py stop      # before flashing, keyview, or idf.py monitor
```

`start` only lasts until the Mac restarts. To keep it running all the time,
install it as a launchd agent: it then starts at login and is restarted if it
dies. `start` and `stop` keep working the same way (a stop lasts until the next
`start` or login).

```sh
$PY tools/serial_log.py install
$PY tools/serial_log.py uninstall
```

Resets (`=== BOARD RESET rst:… ===`, with the ROM's reason), port loss, and
marks are written as `===` lines, so a capture can be skimmed for where things
happened. It holds the port, so stop it before anything else needs the port.
