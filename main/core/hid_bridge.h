/*
 * hid_bridge.h -- Routes HID input events to the active output target.
 *
 * The bridge is the central routing module. Adapters call hid_bridge_on_keyboard()
 * and hid_bridge_on_mouse() directly from their receive callbacks. The bridge
 * offers each keyboard report to settings mode, which consumes it while active,
 * then to the mic chords (LAlt+Shift+1-4/0/M), which remove their own keys from
 * it, then to the target switcher: switch combos (LAlt+1-4) are consumed and
 * trigger a zero-report release to the old target. What is left is forwarded to
 * the currently active target. Mouse events always pass through without
 * interception.
 *
 * No ESP-IDF includes -- compiles with plain gcc for host-based testing.
 *
 * Usage:
 *   hid_bridge_init(&ble_output_port);
 *   // ... from adapter callback:
 *   hid_bridge_on_keyboard(&report);
 *   hid_bridge_on_mouse(&report);
 */
#ifndef HID_BRIDGE_H
#define HID_BRIDGE_H

#include "core/hid_event.h"
#include "ports/hid_output_port.h"

/*
 * Initialize the bridge.
 *
 * output: pointer to a filled hid_output_port_t struct owned by the adapter.
 *         The bridge stores this pointer and uses it for all sends.
 *         May be NULL (bridge will silently drop events -- useful for testing).
 * initial_target: active target slot restored from NVS (0-3).
 *
 * Also initializes the target switcher starting at initial_target.
 */
void hid_bridge_init(const hid_output_port_t *output, uint8_t initial_target);

/*
 * Process a keyboard report received from the input adapter.
 *
 * While settings mode is active the report is consumed by it.
 * Keys of a mic chord (see mic_chords.h) are removed from the report first.
 * If the report is a LAlt+1-4 combo (without Shift):
 *   - The combo is consumed (not forwarded)
 *   - A zero keyboard report and zero mouse report are sent to the old target
 *   - The active target is updated
 * Otherwise:
 *   - The rest of the report is forwarded to the active target via the output port
 */
void hid_bridge_on_keyboard(const hid_keyboard_report_t *report);

/*
 * Process a mouse report received from the input adapter.
 *
 * Always forwarded to the active target via the output port. No combo
 * interception -- mouse events are never switch triggers.
 */
void hid_bridge_on_mouse(const hid_mouse_report_t *report);

#endif /* HID_BRIDGE_H */
