# Host branch coverage baseline

Run `python3 test/host_coverage.py` from the repository root. Use Python 3.9+
and a matching set of LLVM tools on PATH or available via xcrun. The command
uses CMake with Unix Makefiles and instruments each host test with
`-fprofile-instr-generate -fcoverage-mapping`. It runs each executable in a
fresh build directory, merges one profile per binary with `llvm-profdata merge
-sparse`, and passes all binaries together to llvm-cov. Neither the normal
host build nor the device build supplies any profiles.

* `summary.json` contains llvm-cov export's per-file totals. These include
  branches in macro expansions. Use LLVM's counts because counting pairs of
  outcomes by hand can double count expansions and include folded outcomes.
* `branches.txt` contains llvm-cov show output with branch counts and macro
  expansions. Locate zero counts under each source filename. For macros,
  inspect the expansion at the invocation and its definition.
* The command inventories all C files and headers independently of LLVM.
  Check unmapped headers for code before interpreting results. An unmapped
  source or executable header is uncovered with an unknown denominator.
  A successful command means the tests and measurement ran successfully.
  It does not certify the coverage gate.

## Results before new tests

Firmware revision `d018ccb94c22bf8d690a56504fc3804f92de4fd0`, Apple Clang
21.0.0 (clang-2100.5.3.3), Apple LLVM 21.0.0 (llvm-profdata and llvm-cov),
CMake 4.5.2, Python 3.13.18, arm64 macOS. All 401 tests in 16 executables
passed with zero ignored. The measured subset matches the spec exactly.
**Whole firmware coverage is incomplete.** Two translation units have no
host build. Only `boot_button.h` contains executable header code in this tree.

| File under main/ | Covered / total | Missed |
| --- | ---: | ---: |
| adapters/ble_hid_adapter.c | 328 / 512 | 184 |
| adapters/nvs_bond_manager.c | 138 / 305 | 167 |
| adapters/usb_dwc_trace.c | 29 / 37 | 8 |
| adapters/usb_hid_adapter.c | 108 / 512 | 404 |
| adapters/usb_hub_probe.c | 60 / 98 | 38 |
| adapters/usb_snapshot.c | uncovered | unknown |
| adapters/vial_rgb_adapter.c | 133 / 234 | 101 |
| **Mapped adapters** | **796 / 1698** | **902** |
| core/boot_button.h | 12 / 12 | 0 |
| core/diag.c | 3 / 4 | 1 |
| core/hid_bridge.c | 12 / 12 | 0 |
| core/hid_desc_filter.c | 77 / 78 | 1 |
| core/mic_chords.c | 41 / 42 | 1 |
| core/mouse_settings.c | 25 / 28 | 3 |
| core/scroll_filter.c | 25 / 28 | 3 |
| core/settings_mode.c | 61 / 70 | 9 |
| core/target_switcher.c | 14 / 14 | 0 |
| core/usb_dwc_diag.c | 57 / 72 | 15 |
| core/usb_recovery.c | 139 / 148 | 9 |
| core/vial_rgb.c | 4 / 4 | 0 |
| **Core** | **470 / 512** | **42** |
| main.c | uncovered | unknown |
| **Mapped first-party subset** | **1266 / 2210** | **944** |

The locally modified vendor driver `components/usb_host_hid/hid_host.c`
measured 110 / 644 branches with 534 missed, outside the table above.

## Inactive preprocessor paths

Apart from header guards, the first-party host build skips the trace body
at `main/adapters/usb_hid_adapter.c:549` (MOUSE_TRACE is zero) and the
one-address increment at `main/adapters/nvs_bond_manager.c:545` (the test
and sdkconfig select four universal MAC addresses). The separate vendor
build skips common client handling at `hid_host.c:24`, remote wake at
lines 99 and 1832 and suspend/resume at lines 599 and 789. The mock USB
headers do not enable those options.

## Obstacles to tests alone

* `main/core/scroll_filter.c:103-104` checks for a remainder outside
  −11 through 11 immediately after taking the remainder modulo 12 at line 99.
  Both true outcomes are unreachable. LLVM recorded 235 false outcomes each.
* `main/adapters/usb_hid_adapter.c:524` has an unreachable fallback.
  Line 476 requires at least four bytes. Lines 517–520 only select offset
  one with at least five bytes. In both cases index `off + 3` is in bounds.
* `main/core/settings_mode.c:70` checks for a zero argument in a private
  helper. The callers pass nonzero S or Esc codes or short-circuit on zero
  before calling it (lines 125–126, 143–144 and 155).

These gaps remain in the denominator.

## Full firmware measurement

Run `python3 test/host_coverage.py --base d018ccb` to include the diff from
the pre-series revision. The command prints the temporary directory. Keep
`summary.json`, `branches.txt` and `changed.txt` with the log. The last file
attributes each true or false outcome to the line where its condition starts,
or the invocation line for an expansion. It uses the new side of Git's
zero-context diff including working tree edits. Deleted lines have no current
instructions. Folded sides are absent from LLVM's denominator. Duplicate
inline instances are merged by source location. Macro definitions are counted
through their expansions. The script rejects a breakdown that disagrees with
LLVM's export for any mapped firmware file. Check the inventory separately
for missing files and inspect changed macro definitions at their call sites.

At Slice B revision `4d8274e`, Apple LLVM 21.0.0 reported 2,080/2,080 across
18 executables and 469 passing tests. The breakdown against `d018ccb` was
17/17 changed outcomes. Core measured 506/506. The host builds now include
main.c (43/43) and usb_snapshot.c (22/22). The remaining adapter totals were
BLE 440/440, NVS 296/296, DWC trace 37/37, USB HID 435/435, hub probe 86/86,
Vial RGB 215/215. Vendor coverage was 107/615, separate.

Counts differ from the baseline because the reviewed removals in `72edd69`
and `af8eb36` eliminate impossible outcomes, and LLVM includes host macro
expansions. The old logging fake wrapped every printf in an unreachable
`if (0)`. The replacement actually formats messages, exercises conditions
inside arguments and keeps warning and error counters. The NVS, BLE,
snapshot and startup tests use a checked libc formatter with real vsnprintf
and a destination bound check. Apple's snprintf macro inserted a constant
conditional inside unevaluated __builtin_object_size at each call. The
formatter can also inject a negative result or a would-have-written length
to check the callers' error paths. These tests check control flow, not the
contents of partially formatted device strings. The BLE warning is tested
with out-of-contract values passed to the real diagnostic helper. No packet
can reach that condition through the normal clamp.

The historical gaps above refer to the baseline only. The inactive firmware
options remain MOUSE_TRACE and the alternative MAC offset. The vendor build
uses the same options as before.
