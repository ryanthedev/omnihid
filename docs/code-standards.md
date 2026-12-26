<!-- base-commit: none (not a git repo yet) -->
<!-- generated: 2026-05-18 -->

# Code Standards

## Forbidden Patterns

**Never use ESP-IDF components directly from application logic.** All hardware interaction goes through port interfaces (hexagonal architecture). Application core must be testable without ESP-IDF.

```c
// BAD — application logic calls ESP-IDF directly, untestable on host
void on_keyboard_report(uint8_t *data) {
    esp_hidd_dev_input_set(s_hid_dev, 0, 1, data, 8);
}

// GOOD — application logic calls a port; adapter implements it with ESP-IDF
// Port (pure interface):
typedef esp_err_t (*hid_output_fn)(uint8_t target, const uint8_t *report, size_t len);

// Application core (testable):
void on_keyboard_report(const hid_keyboard_report_t *report, hid_output_fn send) {
    send(active_target, (const uint8_t *)report, 8);
}
```

**Never block app_main indefinitely before starting all subsystems.** Init BLE, USB Host, and peripherals in sequence, then enter the event loop.

**Never use `ESP_ERROR_CHECK` in production paths that can recover.** Reserve it for init-time only. Runtime errors should be logged and handled.

```c
// BAD — crashes on transient USB error
ESP_ERROR_CHECK(hid_host_device_start(handle));

// GOOD — log and continue
esp_err_t err = hid_host_device_start(handle);
if (err != ESP_OK) {
    ESP_LOGE(TAG, "HID start failed: %s", esp_err_to_name(err));
    return;
}
```

## Code Examples

### Module with Port Interface

```c
// DO — from the hexagonal architecture pattern
// Port definition (in header):
typedef struct {
    esp_err_t (*send_keyboard)(uint8_t target, const hid_keyboard_report_t *report);
    esp_err_t (*send_mouse)(uint8_t target, const hid_mouse_report_t *report);
} hid_output_port_t;

// Core logic receives ports at init, never includes esp_hidd.h
void hid_bridge_init(const hid_output_port_t *output);

// DON'T — core logic depends on ESP-IDF types and global state
#include "esp_hidd.h"
static esp_hidd_dev_t *s_hid_dev;  // global state, untestable
```

## Error Handling

ESP-IDF uses `esp_err_t` return codes. Follow this strategy:

```c
// Init-time: fail fast with ESP_ERROR_CHECK — boot should not continue on init failure
ESP_ERROR_CHECK(nvs_flash_init());
ESP_ERROR_CHECK(esp_bt_controller_init(&bt_cfg));

// Runtime: log and degrade gracefully
esp_err_t err = ble_gap_adv_start(...);
if (err != ESP_OK) {
    ESP_LOGE(TAG, "adv_start failed: %d", err);
    // retry or degrade, don't crash
}
```

## Imports & Dependency Direction

Hexagonal architecture layers — inner layers never include outer layers:

```
core/           → No ESP-IDF includes. Pure C. Testable on host.
  hid_event.h     (shared types)
  hid_bridge.h    (application logic)
  target_switcher.h

ports/          → Port interfaces (function pointer structs). No implementations.
  hid_output_port.h
  hid_input_port.h

adapters/       → ESP-IDF implementations of ports. Only layer that includes esp_*.h
  ble_hid_adapter.c   (implements hid_output_port)
  usb_hid_adapter.c   (implements hid_input_port)

main.c          → Wiring only. Creates adapters, injects into core.
```

## Testing Patterns

ESP-IDF supports host-based unit tests via `linux` target. Core logic (no hardware deps) is tested on host:

```bash
idf.py --preview set-target linux
idf.py build
./build/omnihid_test.elf
```

Test files live in `test/` at project root. Use Unity (bundled with ESP-IDF):

```c
// test/test_target_switcher.c
#include "unity.h"
#include "core/target_switcher.h"

TEST_CASE("RAlt+F1 switches to target 0", "[switcher]")
{
    hid_keyboard_report_t report = { .modifiers = 0x40, .keys = {0x3A} };
    target_switcher_init(NULL);
    TEST_ASSERT_TRUE(target_switcher_check_and_consume(&report));
    TEST_ASSERT_EQUAL(0, target_switcher_get_active());
}
```

## Naming Conventions

- Files: `snake_case.c/.h` — matches ESP-IDF convention
- Types: `snake_case_t` suffix — `hid_keyboard_report_t`, `hid_output_port_t`
- Functions: `module_verb_noun` — `target_switcher_get_active()`, `hid_bridge_init()`
- Constants/macros: `UPPER_SNAKE` — `OMNIHID_MAX_TARGETS`, `TAG`
- Static globals: `s_` prefix — `s_hid_dev`, `s_ble_connected`
- Log tag: one per file, `#define TAG "module_name"`

## File Organization

```
omnihid/
├── main/
│   ├── main.c                 # Wiring: creates adapters, injects into core
│   ├── core/                  # Pure logic, no ESP-IDF deps
│   │   ├── hid_event.h        # Shared HID report types
│   │   ├── hid_bridge.c/h     # Routes input→output, combo interception
│   │   └── target_switcher.c/h
│   ├── ports/                 # Function-pointer interfaces
│   │   ├── hid_output_port.h  # BLE HID output contract
│   │   └── hid_input_port.h   # USB/BLE HID input contract
│   └── adapters/              # ESP-IDF implementations
│       ├── ble_hid_adapter.c/h
│       ├── usb_hid_adapter.c/h
│       ├── led_indicator.c/h
│       └── button.c/h
├── test/                      # Host-based unit tests (Unity)
│   ├── test_target_switcher.c
│   ├── test_hid_bridge.c
│   └── CMakeLists.txt
├── DESIGN.md
└── sdkconfig.defaults
```

## Technology Decisions

- **ESP-IDF v5.3.2** with CMake. Not Arduino, not PlatformIO. Use `idf.py` exclusively.
- **NimBLE** for BLE (not Bluedroid). Configured via `CONFIG_BT_NIMBLE_ENABLED=y`. Supports simultaneous Central + Peripheral roles.
- **esp_hid component** for HOGP service. Uses `esp_hidd_dev_*` API for BLE HID device output.
- **USB Host HID class driver** (`usb_host_hid`, vendored in `components/`) for reading USB keyboard/mouse.
- **Boot protocol** for USB HID input (simpler, universally supported). Report protocol for BLE output.
- **Hub support requires ESP-IDF 5.4+** — current 5.3.2 cannot enumerate USB hubs. Upgrade planned.
- **Console via UART0** at 115200 baud through CH343P bridge. Must use `stty -hupcl` before reading with `cat` to prevent DTR-triggered resets.

## Exemplar Files

**`DESIGN.md`** — the full system specification:
- HID report formats (keyboard boot protocol, mouse boot protocol)
- BLE GATT service tree with UUIDs
- Module interfaces with C function signatures
- Target switching detection logic
- Connection parameter management

This is the source of truth for all implementation decisions.
