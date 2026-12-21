/*
 * ble_hid_adapter.h -- BLE HID output adapter (implements hid_output_port_t).
 *
 * Single-connection BLE HID peripheral using the KoStard switching pattern.
 * Each target slot has a unique MAC address and device name ("OmniHID 1"-"OmniHID 4").
 * Only one BLE connection is active at a time. Target switching restarts
 * BLE with the new identity while USB Host continues running.
 *
 * Pre-requisites (caller must do before ble_hid_adapter_create):
 *   1. nvs_flash_init()
 *   2. nvs_bond_manager_restore_bonds(slot)  -- load slot's bonds into nimble_bond
 *   3. nvs_bond_manager_set_slot_mac(slot)    -- set per-slot MAC address
 *
 * Usage:
 *   uint8_t slot = nvs_bond_manager_get_active_slot();
 *   nvs_bond_manager_restore_bonds(slot);
 *   nvs_bond_manager_set_slot_mac(slot);
 *   hid_output_port_t port = ble_hid_adapter_create(slot);
 *   hid_bridge_init(&port, slot);
 */
#ifndef BLE_HID_ADAPTER_H
#define BLE_HID_ADAPTER_H

#include "ports/hid_output_port.h"
#include <stdint.h>

/* Register before creating the adapter. Runs on the BLE host task. */
typedef void (*ble_ready_cb_t)(uint8_t slot, void *ctx);
void ble_hid_adapter_set_ready_cb(ble_ready_cb_t cb, void *ctx);

/*
 * Initialize the BLE HID adapter for a specific slot and return a filled
 * output port struct.
 *
 * active_slot: which target slot (0-3) is active. Determines device name
 *              ("OmniHID 1" through "OmniHID 4"). MAC and bonds must already
 *              be configured via nvs_bond_manager before this call.
 *
 * The returned port's on_target_switch callback queues the latest slot
 * and returns immediately. A worker saves bonds and restarts BLE.
 */
hid_output_port_t ble_hid_adapter_create(uint8_t active_slot);

/*
 * Forget every pairing of the active target and reboot into it clean.
 *
 * Stops advertising, drops the link, erases the slot's bond backup and the
 * live NimBLE store, then reboots. The next computer to connect pairs from
 * scratch. Other targets are untouched. Does not return.
 */
void ble_hid_adapter_forget_current_target(void);

void ble_hid_adapter_log_diag(void);

#endif /* BLE_HID_ADAPTER_H */
