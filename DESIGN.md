# OmniHID Design Document

## Overview

OmniHID is a Bluetooth HID multiplexer built on the ESP32-S3. It receives keyboard and mouse input from either USB (wired) or Bluetooth, and forwards it as BLE HID to one of up to 4 target computers. A key combo (Right Alt + F1-F4) switches the active target instantly.

All 4 target computers remain connected simultaneously — switching changes which connection receives HID report notifications, with no reconnect delay.

## Hardware

### MCU: ESP32-S3

| Feature | Detail |
|---------|--------|
| Chip | ESP32-S3 (Xtensa LX7 dual-core, 240MHz) |
| BLE | Bluetooth 5.0 LE (NimBLE stack) |
| USB | USB OTG 1.1 (Full Speed, host + device) |
| Flash | 4MB+ (for firmware + NVS bonding storage) |
| RAM | 512KB SRAM |
| GPIO | Available for button, LED, optional OLED |

### Recommended Board: ESP32-S3-DevKitC-1

- Dual USB-C ports: one for USB-Serial/JTAG (programming), one for USB OTG (HID host)
- Onboard addressable RGB LED (WS2812 on GPIO48)
- Cost: ~$8

### Bill of Materials

| Item | Purpose | Notes |
|------|---------|-------|
| ESP32-S3-DevKitC-1 | Main board | Dual USB-C variant |
| USB-A female breakout | Connect wired KB/mouse | Or USB-A OTG adapter |
| USB hub (optional) | Connect both KB and mouse via USB | Tiny 4-port hub |
| Tactile button | Physical controls | Connected to GPIO, with 10k pull-up |
| (Optional) SSD1306 OLED 128x32 | Status display | I2C, shows active target + connection status |

### Wiring

```
ESP32-S3-DevKitC-1
├── USB OTG Port ──► USB-A female breakout ──► Wired KB/Mouse (or hub)
├── GPIO 0 ──► Tactile button ──► GND (internal pull-up)
├── GPIO 48 ──► Onboard WS2812 RGB LED (built-in)
└── (Optional) I2C
    ├── GPIO 1 (SDA) ──► SSD1306 OLED
    └── GPIO 2 (SCL) ──► SSD1306 OLED
```

## Protocol Details

### USB HID Host (Input)

The ESP32-S3 USB OTG port runs in Host mode using ESP-IDF's USB Host Library + HID class driver.

**Boot Protocol** is used for initial implementation (simpler, universally supported):

#### Keyboard Boot Report (8 bytes)

```
Byte 0: Modifier bitmap
  bit 0: Left Ctrl      bit 4: Right Ctrl
  bit 1: Left Shift     bit 5: Right Shift
  bit 2: Left Alt       bit 6: Right Alt    ← used for target switching
  bit 3: Left GUI       bit 7: Right GUI
Byte 1: Reserved (0x00)
Bytes 2-7: HID usage codes for up to 6 simultaneous keys
  0x00 = no key
  0x3A = F1, 0x3B = F2, 0x3C = F3, 0x3D = F4  ← target selection
  (Full table: USB HID Usage Tables, Section 10)
```

#### Mouse Boot Report (4 bytes)

```
Byte 0: Button bitmap
  bit 0: Left    bit 1: Right    bit 2: Middle
Byte 1: X displacement (int8_t, relative)
Byte 2: Y displacement (int8_t, relative)
Byte 3: Wheel displacement (int8_t, relative)
```

Cyboard interface 2 uses report ID `0x02`, followed by buttons, signed X,
signed Y, wheel and pan. Read signed pan at byte 5 only for this ID with at
least six bytes. Shorter reports and other IDs contribute zero pan.

#### USB Host Flow

1. `usb_host_install()` — initialize USB Host Library
2. Register HID class driver callback
3. On device connect:
   - Open HID interface
   - `hid_host_device_set_protocol(HID_PROTOCOL_BOOT)` — request boot protocol
   - `hid_host_device_start()` — begin reading interrupt IN endpoint
4. On HID report received:
   - Identify report type (keyboard vs mouse) by interface protocol
   - Parse into `hid_event_t` and pass to bridge

### BLE HID Device (Output to Computers)

The ESP32-S3 acts as a BLE peripheral implementing the HID over GATT Profile (HOGP).

#### Required GATT Services

```
├── Generic Access Service (0x1800)
│   ├── Device Name (0x2A00): "OmniHID"
│   └── Appearance (0x2A01): 0x03C1 (Keyboard) or 0x03C2 (Mouse)
│
├── Device Information Service (0x180A)
│   ├── Manufacturer Name (0x2A29): "OmniHID"
│   ├── Model Number (0x2A24): "v1"
│   ├── PnP ID (0x2A50): vendor/product/version
│   └── Serial Number (0x2A25)
│
├── Battery Service (0x180F)
│   └── Battery Level (0x2A19): 100 (USB powered)
│       └── CCCD (0x2902): notifications
│
└── HID Service (0x1812)
    ├── HID Information (0x2A4A): version=0x0111, country=0x00, flags=0x02
    ├── Report Map (0x2A4B): HID Report Descriptor (see below)
    ├── Protocol Mode (0x2A4E): Report Protocol (0x01)
    ├── HID Control Point (0x2A4C): write-only suspend/resume
    │
    ├── Keyboard Input Report (0x2A4D)
    │   ├── CCCD (0x2902): notifications
    │   └── Report Reference (0x2908): ID=1, Type=Input
    │
    ├── Keyboard Output Report (0x2A4D)
    │   └── Report Reference (0x2908): ID=1, Type=Output
    │       (LED indicators: Caps Lock, Num Lock, etc.)
    │
    └── Mouse Input Report (0x2A4D)
        ├── CCCD (0x2902): notifications
        └── Report Reference (0x2908): ID=2, Type=Input
```

#### HID Report Descriptor (Report Map)

Composite device: Keyboard (Report ID 1) + Mouse (Report ID 2).

```c
static const uint8_t hid_report_map[] = {
    // ===== Keyboard (Report ID 1) =====
    0x05, 0x01,       // Usage Page (Generic Desktop)
    0x09, 0x06,       // Usage (Keyboard)
    0xA1, 0x01,       // Collection (Application)
    0x85, 0x01,       //   Report ID (1)
    // Modifier keys (1 byte)
    0x05, 0x07,       //   Usage Page (Key Codes)
    0x19, 0xE0,       //   Usage Minimum (224 = Left Ctrl)
    0x29, 0xE7,       //   Usage Maximum (231 = Right GUI)
    0x15, 0x00,       //   Logical Minimum (0)
    0x25, 0x01,       //   Logical Maximum (1)
    0x75, 0x01,       //   Report Size (1 bit)
    0x95, 0x08,       //   Report Count (8)
    0x81, 0x02,       //   Input (Data, Variable, Absolute)
    // Reserved byte
    0x95, 0x01,       //   Report Count (1)
    0x75, 0x08,       //   Report Size (8 bits)
    0x81, 0x01,       //   Input (Constant)
    // LED output (1 byte) — Caps/Num/Scroll Lock
    0x95, 0x05,       //   Report Count (5)
    0x75, 0x01,       //   Report Size (1 bit)
    0x05, 0x08,       //   Usage Page (LEDs)
    0x19, 0x01,       //   Usage Minimum (Num Lock)
    0x29, 0x05,       //   Usage Maximum (Kana)
    0x91, 0x02,       //   Output (Data, Variable, Absolute)
    0x95, 0x01,       //   Report Count (1)
    0x75, 0x03,       //   Report Size (3 bits)
    0x91, 0x01,       //   Output (Constant) — padding
    // Key array (6 bytes)
    0x95, 0x06,       //   Report Count (6)
    0x75, 0x08,       //   Report Size (8 bits)
    0x15, 0x00,       //   Logical Minimum (0)
    0x25, 0x65,       //   Logical Maximum (101)
    0x05, 0x07,       //   Usage Page (Key Codes)
    0x19, 0x00,       //   Usage Minimum (0)
    0x29, 0x65,       //   Usage Maximum (101)
    0x81, 0x00,       //   Input (Data, Array)
    0xC0,             // End Collection

    // ===== Mouse (Report ID 2) =====
    0x05, 0x01,       // Usage Page (Generic Desktop)
    0x09, 0x02,       // Usage (Mouse)
    0xA1, 0x01,       // Collection (Application)
    0x85, 0x02,       //   Report ID (2)
    0x09, 0x01,       //   Usage (Pointer)
    0xA1, 0x00,       //   Collection (Physical)
    // Buttons (3 bits + 5 padding)
    0x05, 0x09,       //     Usage Page (Buttons)
    0x19, 0x01,       //     Usage Minimum (Button 1)
    0x29, 0x03,       //     Usage Maximum (Button 3)
    0x15, 0x00,       //     Logical Minimum (0)
    0x25, 0x01,       //     Logical Maximum (1)
    0x95, 0x03,       //     Report Count (3)
    0x75, 0x01,       //     Report Size (1 bit)
    0x81, 0x02,       //     Input (Data, Variable, Absolute)
    0x95, 0x01,       //     Report Count (1)
    0x75, 0x05,       //     Report Size (5 bits)
    0x81, 0x01,       //     Input (Constant) — padding
    // X, Y, Wheel (3 bytes, relative)
    0x05, 0x01,       //     Usage Page (Generic Desktop)
    0x09, 0x30,       //     Usage (X)
    0x09, 0x31,       //     Usage (Y)
    0x09, 0x38,       //     Usage (Wheel)
    0x15, 0x81,       //     Logical Minimum (-127)
    0x25, 0x7F,       //     Logical Maximum (127)
    0x75, 0x08,       //     Report Size (8 bits)
    0x95, 0x03,       //     Report Count (3)
    0x81, 0x06,       //     Input (Data, Variable, Relative)
    // AC Pan inherits the signed range and 8-bit size above
    0x05, 0x0C,       //     Usage Page (Consumer)
    0x0A, 0x38, 0x02, //     Usage (AC Pan)
    0x95, 0x01,       //     Report Count (1)
    0x81, 0x06,       //     Input (Data, Variable, Relative)
    0xC0,             //   End Collection (Physical)
    0xC0,             // End Collection (Application)
};
```

**Report sizes** (excluding Report ID byte, which BLE handles separately):
- Keyboard Input: 8 bytes (1 modifier + 1 reserved + 6 keys)
- Keyboard Output: 1 byte (LED indicators)
- Mouse Input: 5 bytes (buttons, X, Y, wheel, pan)

Both relative scroll axes use the same persisted speed level. Each has
independent carry, idle and reversal handling. Wheel and pan share the BLE
rate gate with X/Y. A successful notification consumes up to 12 scroll units
per axis, with up to 36 banked on each. Allocation and notify failures retain
the deltas for retry after one interval. A target change clears fractional
and pending scroll on both axes.

### BLE HID Client (BT Input)

For receiving input from a Bluetooth keyboard/mouse, the ESP32-S3 acts as a BLE Central.

#### Discovery Flow

1. `ble_gap_disc()` — scan for BLE peripherals
2. Filter by advertised service UUID = 0x1812 (HID Service)
3. Connect to discovered HID device
4. Discover services (HID Service, Battery Service)
5. Discover characteristics (Report Map, Report characteristics)
6. Parse Report Map to understand report layout
7. Subscribe to Report characteristics (enable notifications via CCCD)
8. On notification received: parse HID report, emit to bridge

#### Dual-Role BLE

NimBLE supports simultaneous Central + Peripheral roles:
- Central connections: 1-2 (BT keyboard, BT mouse)
- Peripheral connections: 4 (target computers)
- Total: up to 6 concurrent connections

Configuration in `sdkconfig`:
```
CONFIG_BT_NIMBLE_MAX_CONNECTIONS=6
CONFIG_BT_NIMBLE_ROLE_CENTRAL=y
CONFIG_BT_NIMBLE_ROLE_PERIPHERAL=y
CONFIG_BT_NIMBLE_MAX_BONDS=6
```

## Target Switching

### Key Combo Design

**Combo**: Right Alt + F1 through F4

| Combo | Action |
|-------|--------|
| Right Alt + F1 | Switch to Target 1 |
| Right Alt + F2 | Switch to Target 2 |
| Right Alt + F3 | Switch to Target 3 |
| Right Alt + F4 | Switch to Target 4 |

Right Alt (modifier bit 6, mask 0x40) was chosen because:
- Rarely used in normal typing or application shortcuts
- Not easily confused with Alt+F4 (which uses Left Alt by default)
- Available on all standard keyboards
- Single modifier = fast to press

### Detection Logic

```
on_keyboard_report(report):
    // Check for Right Alt held
    if (report.modifiers & 0x40) == 0:
        forward_report(report)
        return

    // Right Alt is held — check for F1-F4
    for i in 0..6:
        key = report.keys[i]
        if key >= 0x3A and key <= 0x3D:  // F1=0x3A, F4=0x3D
            target = key - 0x3A           // 0-indexed
            execute_switch(target)
            return  // consume the report, don't forward

    // Right Alt held but no F1-F4 — forward normally
    // (allows Right Alt to work for other combos)
    forward_report(report)
```

### Switch Execution

When switching from target A to target B:

1. **Release all keys on target A**: Send an empty keyboard report (all zeros) to prevent stuck keys
2. **Release all mouse buttons on target A**: Send buttons=0, movement=0
3. **Update active target index** to B
4. **Update LED indicator** to target B's color
5. **Request connection parameter update**:
   - Target A: increase interval to 100ms (low power)
   - Target B: decrease interval to 7.5ms (low latency)
6. **Log the switch** for debugging

## Multi-Connection Management

### Advertising Strategy

```
State Machine:
  IDLE ──► ADVERTISING ──► CONNECTED (slot N)
                │                    │
                │                    ▼
                │              (if slots < 4)
                │              continue advertising
                │                    │
                │                    ▼
                └──────────── ALL_CONNECTED
                              (stop advertising)
```

- Advertise as "OmniHID" with Appearance=Keyboard
- Include HID Service UUID in advertisement
- Use bonding — after first pairing, reconnect automatically
- When a previously bonded computer connects, assign it to its stored slot
- When all 4 slots are filled, stop advertising

### Bonding and Slot Assignment

Stored in NVS (Non-Volatile Storage):

```
Key: "omnihid_bond_0" → { bt_addr, addr_type, ltk, irk, ... }
Key: "omnihid_bond_1" → { ... }
Key: "omnihid_bond_2" → { ... }
Key: "omnihid_bond_3" → { ... }
Key: "omnihid_active"  → current active target index
```

Slot assignment:
- First bond goes to slot 0, second to slot 1, etc.
- Physical button long-press (3s) clears the current slot's bond and enters pairing mode for that slot
- On reconnect, the device's BT address maps back to its assigned slot

### Keep-Alive

Inactive targets may disconnect if the OS doesn't receive HID activity. Mitigations:

1. **Periodic empty reports**: Send a no-op keyboard report (all zeros) to each inactive target every 30 seconds
2. **Connection supervision timeout**: Negotiate a long supervision timeout (5-10 seconds) with all targets
3. **L2CAP ping**: If the OS is aggressive about disconnecting idle HID devices, send L2CAP echo requests

### Connection Parameters

| State | Interval | Latency | Supervision Timeout |
|-------|----------|---------|---------------------|
| Active target | 7.5ms | 0 | 5s |
| Inactive target | 100ms | 4 | 10s |
| Pairing | 15ms | 0 | 5s |

Use `ble_gap_update_params()` to switch parameters on target change.

## LED Indicator

Using the onboard WS2812 RGB LED:

| State | LED Behavior |
|-------|-------------|
| Target 1 active | Solid Red |
| Target 2 active | Solid Green |
| Target 3 active | Solid Blue |
| Target 4 active | Solid Yellow |
| Pairing mode | Fast blink (target color) |
| No input device | Slow white pulse |
| Error | Fast red blink |

Driven via ESP-IDF's RMT peripheral (standard for WS2812 on ESP32-S3).

## Physical Button

Connected to GPIO 0 with internal pull-up (active low).

| Action | Behavior |
|--------|----------|
| Short press (<500ms) | Cycle to next connected target |
| Long press (3s) | Clear current slot bond, enter pairing mode |
| Double press (<300ms gap) | Flash LED pattern showing all connection statuses |

Debounced in software (50ms debounce window).

## Module Architecture

```
main/
├── main.c                  Entry point, init sequence
├── hid_event.h             Common HID event types and report structs
├── usb_hid_host.c/h        USB Host HID class driver wrapper
├── ble_hid_client.c/h      BLE Central — connects to BT input devices
├── ble_hid_device.c/h      BLE Peripheral — HOGP service to target computers
├── hid_bridge.c/h          Routes events from input to output, key combo interception
├── target_switcher.c/h     Target switching logic, slot management, NVS persistence
├── led_indicator.c/h       WS2812 RGB LED control
├── button.c/h              Physical button handler with debounce
└── config.h                Pin assignments, timing constants, max targets
```

### Data Flow

```
USB KB/Mouse ──► usb_hid_host ──┐
                                ├──► hid_bridge ──► ble_hid_device ──► Target N
BT KB/Mouse ──► ble_hid_client ─┘        │
                                    target_switcher
                                    (intercepts combos)
```

### Module Interfaces

```c
// === hid_event.h ===

#define OMNIHID_MAX_TARGETS 4

typedef enum {
    HID_EVENT_KEYBOARD,
    HID_EVENT_MOUSE,
} hid_event_type_t;

typedef struct {
    uint8_t modifiers;
    uint8_t reserved;
    uint8_t keys[6];
} hid_keyboard_report_t;

typedef struct {
    uint8_t buttons;
    int16_t x;
    int16_t y;
    int16_t wheel;
    int16_t pan;  // positive right
} hid_mouse_report_t;

typedef struct {
    hid_event_type_t type;
    union {
        hid_keyboard_report_t keyboard;
        hid_mouse_report_t mouse;
    };
} hid_event_t;

typedef void (*hid_event_cb_t)(const hid_event_t *event);


// === usb_hid_host.h ===

esp_err_t usb_hid_host_init(hid_event_cb_t callback);
void usb_hid_host_deinit(void);


// === ble_hid_client.h ===

esp_err_t ble_hid_client_init(hid_event_cb_t callback);
esp_err_t ble_hid_client_scan_start(void);
esp_err_t ble_hid_client_scan_stop(void);
bool ble_hid_client_is_connected(void);


// === ble_hid_device.h ===

esp_err_t ble_hid_device_init(void);
esp_err_t ble_hid_device_send_keyboard(uint8_t target, const hid_keyboard_report_t *report);
esp_err_t ble_hid_device_send_mouse(uint8_t target, const hid_mouse_report_t *report);
esp_err_t ble_hid_device_start_advertising(void);
esp_err_t ble_hid_device_stop_advertising(void);
uint8_t ble_hid_device_connected_count(void);
bool ble_hid_device_is_connected(uint8_t target);
esp_err_t ble_hid_device_disconnect(uint8_t target);
esp_err_t ble_hid_device_clear_bond(uint8_t target);


// === hid_bridge.h ===

esp_err_t hid_bridge_init(void);
uint8_t hid_bridge_get_active_target(void);
esp_err_t hid_bridge_set_active_target(uint8_t target);


// === target_switcher.h ===

typedef struct {
    uint8_t modifier_mask;   // e.g., 0x40 for Right Alt
    uint8_t base_key;        // e.g., 0x3A for F1 (targets = base_key + target_index)
} switch_combo_config_t;

esp_err_t target_switcher_init(const switch_combo_config_t *config);
bool target_switcher_check_and_consume(const hid_keyboard_report_t *report);
uint8_t target_switcher_get_active(void);


// === led_indicator.h ===

esp_err_t led_indicator_init(void);
void led_indicator_set_target(uint8_t target);
void led_indicator_set_pairing(uint8_t target);
void led_indicator_set_error(void);
void led_indicator_set_no_input(void);
void led_indicator_show_status(void);  // flash all connection statuses


// === button.h ===

typedef enum {
    BUTTON_EVENT_SHORT_PRESS,
    BUTTON_EVENT_LONG_PRESS,
    BUTTON_EVENT_DOUBLE_PRESS,
} button_event_t;

typedef void (*button_event_cb_t)(button_event_t event);

esp_err_t button_init(gpio_num_t pin, button_event_cb_t callback);
```

## Initialization Sequence

```c
void app_main(void) {
    // 1. Hardware peripherals
    led_indicator_init();
    led_indicator_set_no_input();
    button_init(GPIO_NUM_0, on_button_event);

    // 2. Target switcher (loads active target from NVS)
    switch_combo_config_t combo = {
        .modifier_mask = 0x40,  // Right Alt
        .base_key = 0x3A,       // F1
    };
    target_switcher_init(&combo);

    // 3. BLE output (starts advertising)
    ble_hid_device_init();
    ble_hid_device_start_advertising();

    // 4. Bridge (connects input to output)
    hid_bridge_init();

    // 5. Input sources
    usb_hid_host_init(hid_bridge_on_event);
    ble_hid_client_init(hid_bridge_on_event);
}
```

## Build System

ESP-IDF project using CMake. Target ESP-IDF version: **v5.2+** (mature USB Host HID support).

### sdkconfig.defaults

```
# Bluetooth
CONFIG_BT_ENABLED=y
CONFIG_BT_NIMBLE_ENABLED=y
CONFIG_BT_NIMBLE_MAX_CONNECTIONS=6
CONFIG_BT_NIMBLE_ROLE_CENTRAL=y
CONFIG_BT_NIMBLE_ROLE_PERIPHERAL=y
CONFIG_BT_NIMBLE_MAX_BONDS=6
CONFIG_BT_NIMBLE_SM_LEGACY=n
CONFIG_BT_NIMBLE_SM_SC=y

# USB
CONFIG_USB_OTG_SUPPORTED=y
CONFIG_USB_HOST_CONTROL_TRANSFER_MAX_SIZE=1024

# Power Management (optional)
CONFIG_PM_ENABLE=y

# NVS
CONFIG_NVS_ENCRYPTION=n

# Logging
CONFIG_LOG_DEFAULT_LEVEL_INFO=y
```

## Development Phases

### Phase 1: USB Keyboard → Single BLE Target
- ESP-IDF project scaffold
- USB HID Host: read keyboard boot reports
- BLE HID Device: single HOGP connection, keyboard only
- Forward keyboard reports from USB to BLE
- Verify with one computer

### Phase 2: Add Mouse Support
- USB HID Host: detect and read mouse boot reports
- BLE HID Device: composite keyboard+mouse report map
- Forward both keyboard and mouse

### Phase 3: Multi-Target + Switching
- BLE HID Device: support 4 simultaneous connections
- Target switcher: key combo detection and consumption
- Slot management with NVS persistence
- Connection parameter switching
- LED indicator for active target

### Phase 4: BT Input
- BLE Central: scan, connect, discover HOGP
- Parse BT keyboard/mouse reports
- Route through same bridge as USB input

### Phase 5: Polish
- Physical button handling
- Keep-alive for inactive connections
- OLED display (optional)
- OTA firmware update support
- Power optimization

## Known Challenges and Mitigations

| Challenge | Risk | Mitigation |
|-----------|------|------------|
| macOS BLE HID quirks | Medium | macOS is strict about HOGP compliance; test early and often |
| Windows BLE HID pairing | Medium | Windows may require specific pairing flow; use LE Secure Connections |
| USB Hub support | Low | ESP-IDF USB Host supports hubs in v5.2+; may need CONFIG tweaks |
| BLE bandwidth with 6 connections | Low | Only 1 active target gets high-frequency reports; others are idle |
| Input latency | Medium | Target: <10ms end-to-end; measure with oscilloscope or key-to-screen |
| Stuck keys on switch | High | Always send release-all report before switching targets |

## Testing Strategy

- **Unit**: Mock HID events, test switcher logic, test bridge routing
- **Integration**: USB keyboard → ESP32-S3 → BLE → computer, verify keystrokes arrive
- **Multi-target**: Pair 4 computers, verify switching works, verify no cross-talk
- **Latency**: Measure time from USB interrupt to BLE notification sent
- **Reliability**: Long-running test (hours), verify no disconnects or stuck keys
- **OS Matrix**: Test with macOS, Windows 10/11, Linux (BlueZ), ChromeOS
