# OmniHID — BLE HID Multiplexer Requirements

**Summary**: ESP32-S3 device that takes USB input from a Cyboard Imprint (keyboard + trackball) and forwards it as BLE HID to one of 5 target computers, switchable via rotary encoder or key combo.

**Date**: 2026-05-16
**Status**: Confirmed

**Open items**:
- Switch key combo: Right Alt + F1-F5 chosen, but need to verify Right Alt is mapped on the Cyboard Imprint layout (or map it in Vial)
- Enclosure design (later)

---

## Problem

User has a custom split ergonomic keyboard (Cyboard Imprint, wired USB) with built-in trackball, and works across multiple dev machines. Wants a single input device that can switch between computers instantly without unplugging cables, re-pairing, or using software KVM solutions.

## Solution

A dedicated hardware device (ESP32-S3) that:
1. Acts as USB Host — receives HID from the Cyboard
2. Acts as BLE Peripheral — presents as a keyboard+mouse to target computers
3. Maintains simultaneous BLE connections to all targets
4. Routes HID reports only to the active target
5. Switches active target via physical rotary encoder or keyboard combo

## Input Device

| | |
|---|---|
| Keyboard | Cyboard Imprint (split ergonomic, custom-fitted) |
| Firmware | Vial (QMK fork) — real-time keymap editor |
| MCU | RP2040 |
| Trackball | PMW3360 (built into keyboard) |
| Connection | USB-C (wired only, no Bluetooth) |
| HID type | USB composite device (keyboard + mouse) |

## Targets

- **Count**: 5 computers (simultaneous BLE connections)
- **OS**: Varies — must support macOS, Windows, Linux
- **Use case**: Dev work (coding, terminals) — latency target <20ms end-to-end
- **BLE reserve**: 1 additional slot for future BT input device (total 6 connections)

## Switching

### Primary: Rotary Encoder
- Rotate to cycle through connected targets
- OLED + NeoPixel strip confirm which target is active
- Push-button (hold 3s) enters pairing mode for a new slot

### Secondary: Key Combo
- Right Alt + F1 through F5 for direct target selection
- Intercepted at the bridge layer, consumed (not forwarded to target)
- Right Alt must be mapped on the Cyboard Imprint via Vial

## Physical Interface

| Component | Spec | Purpose |
|-----------|------|---------|
| Rotary encoder (EC11/KY-040) | CLK, DT, SW pins | Target cycling + pairing mode |
| SSD1306 OLED 128x64 | I2C | Active target name, all connection statuses |
| WS2812B NeoPixel strip (5 LEDs) | Single GPIO data line | One LED per target, active one lit |

## Hardware

| Component | Purpose | Notes |
|-----------|---------|-------|
| ESP32-S3-DevKitC-1 (dual USB-C) | Main MCU | One port for power, one for USB OTG host |
| USB-C OTG adapter (C→A female) | USB host interface | Connects to Cyboard via USB-A to C cable |
| USB-A to USB-C cable | OTG adapter to Cyboard | |
| Rotary encoder (EC11/KY-040) | Physical target switch | GPIO4 (CLK), GPIO5 (DT), GPIO6 (SW) |
| Encoder knob | | |
| SSD1306 OLED 128x64 | Status display | GPIO1 (SDA), GPIO2 (SCL) |
| WS2812B NeoPixel stick (5+ LEDs) | Per-target indicator | GPIO7 (DIN) |
| USB-C wall adapter + cable | Power | Any 5V adapter |

**Estimated cost**: ~$35

## Power

- ESP32-S3 powered by USB wall adapter via its USB-Serial/JTAG port
- ESP32-S3 supplies 5V to Cyboard via USB OTG host port (up to 500mA)
- Always-on (wall powered)

## BLE Configuration

- Total connections: 6 (`CONFIG_BT_NIMBLE_MAX_CONNECTIONS=6`)
- Peripheral connections: 5 (target computers)
- Central connections: 1 (reserved for future BT input)
- Bonding: LE Secure Connections, stored in NVS
- Keep-alive: Periodic empty reports to inactive targets (prevent OS disconnect)
- Connection parameters: 7.5ms interval on active, 100ms on inactive

## Interaction Model

| Action | Method |
|--------|--------|
| Switch target | Rotate encoder knob (or Right Alt + F1-F5) |
| See active target | OLED display + NeoPixel LED |
| Pair new computer | Hold encoder button 3s |
| See all connections | OLED shows all 5 slots |
| Clear a bond/slot | TBD (maybe double-press + rotate to select + hold) |

## Constraints

- Must work with macOS, Windows, Linux (BLE HID/HOGP compliant)
- Switching must release all keys/buttons on old target (no stuck keys)
- Sub-20ms latency for active target
- Wall-powered (not battery, not bus-powered from a target)
- Single USB input only (no USB hub needed — Cyboard is one composite device)

## Development Phases

1. USB KB → single BLE target (proof of concept)
2. Add mouse/trackball support (composite HID)
3. Multi-target (5 connections) + rotary encoder switching
4. OLED display + NeoPixel indicators
5. Key combo switching, pairing management, keep-alive
6. (Future) BT input device support

## Risks

| Risk | Impact | Mitigation |
|------|--------|------------|
| macOS strict HOGP compliance | Won't pair/work | Test on macOS first, follow spec exactly |
| Stuck keys on switch | Bad UX | Always send release-all before switching |
| OS disconnects idle BLE HID | Loses pairing | Keep-alive empty reports every 30s |
| Rotary encoder bounce | Double-switches | Software debounce + confirm on OLED |
| Cyboard draws too much power | Brownout | Measure draw; if >500mA, need powered hub |
