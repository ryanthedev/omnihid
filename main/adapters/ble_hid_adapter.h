/*
 * ble_hid_adapter.h -- BLE HID output adapter (implements hid_output_port_t).
 *
 * Creates a BLE HID peripheral that appears to computers as a keyboard+mouse.
 * Supports up to OMNIHID_MAX_TARGETS (4) simultaneous BLE peripheral connections.
 * Encapsulates all BLE init: controller, NimBLE host, GAP, HIDD service.
 *
 * Usage:
 *   hid_output_port_t port = ble_hid_adapter_create();
 *   hid_bridge_init(&port);
 *   // NimBLE host task runs independently; app_main may return after this.
 *
 * Multi-connection behavior:
 *   - Advertises continuously until all 4 slots are filled.
 *   - Each connecting device is assigned a slot (0-3).
 *   - send_keyboard(target, report) sends only to that slot's connection.
 *   - on_target_switch updates connection parameters: active=7.5ms,
 *     inactive=100ms.
 *   - Advertising restarts automatically after any disconnect.
 *
 * Constraints:
 *   - Just Works SC pairing: NO_IO capability, no MITM, Secure Connections.
 *   - Advertises as "OmniHID" with UUID 0x1812 and appearance 0x03C1.
 *   - NVS must be initialized by the caller before calling ble_hid_adapter_create().
 */
#ifndef BLE_HID_ADAPTER_H
#define BLE_HID_ADAPTER_H

#include "ports/hid_output_port.h"

/*
 * Initialize the BLE HID adapter and return a filled output port struct.
 *
 * Internally initializes: BT controller, NimBLE host, GAP advertising fields,
 * security parameters, HIDD GATT service, NimBLE bond storage, supplementary
 * GAP event listener (for connection handle tracking), and the NimBLE host task.
 * Advertising starts automatically after the HIDD START event fires.
 *
 * The returned port includes on_target_switch, which the bridge calls on
 * RAlt+Fx combos to update BLE connection parameters for all slots.
 *
 * Fatal errors abort via ESP_ERROR_CHECK -- BLE init failure is unrecoverable
 * for this device. Returns a fully populated hid_output_port_t on success.
 */
hid_output_port_t ble_hid_adapter_create(void);

#endif /* BLE_HID_ADAPTER_H */
