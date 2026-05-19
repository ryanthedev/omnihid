/*
 * nvs_bond_manager.h -- Per-slot NVS bond backup and identity management.
 *
 * Implements the KoStard single-connection-switching pattern:
 * each BLE target slot has its own NVS bond backup namespace and MAC address.
 * On boot, the active slot's bonds are restored into NimBLE's live namespace.
 * On target switch, the current bonds are saved and the device reboots with
 * the new slot's identity.
 *
 * NVS layout:
 *   "omnihid" namespace:
 *     "active_slot" (u8)  -- which slot (0-3) is currently active
 *   "nimble_bond" namespace:
 *     NimBLE's live bond data (peer keys, our keys, CCCD, IRK, etc.)
 *   "ble_bond_0" .. "ble_bond_3" namespaces:
 *     Per-slot bond backups (full copy of nimble_bond at time of switch)
 *
 * MAC address:
 *   Each slot gets a unique BLE address by modifying the low nibble of the
 *   base MAC's last byte. This makes each slot appear as a different BLE
 *   peripheral to hosts, preserving independent pairing state.
 */
#ifndef NVS_BOND_MANAGER_H
#define NVS_BOND_MANAGER_H

#include <stdint.h>
#include "esp_err.h"

/*
 * Read the active slot index from NVS. Returns 0 if not yet persisted.
 */
uint8_t nvs_bond_manager_get_active_slot(void);

/*
 * Persist the active slot index to NVS.
 */
esp_err_t nvs_bond_manager_set_active_slot(uint8_t slot);

/*
 * Restore bonds for a slot: copies "ble_bond_<slot>" -> "nimble_bond".
 * If the backup namespace doesn't exist (first boot for this slot),
 * nimble_bond is cleared so NimBLE starts with a clean slate.
 * Must be called BEFORE nimble_port_init / esp_nimble_init.
 */
esp_err_t nvs_bond_manager_restore_bonds(uint8_t slot);

/*
 * Save current bonds: copies "nimble_bond" -> "ble_bond_<slot>".
 * Safe to call even if nimble_bond is empty (new/unpaired slot).
 */
esp_err_t nvs_bond_manager_save_bonds(uint8_t slot);

/*
 * Set the BLE base MAC address for a slot.
 * Modifies the low nibble of the last byte of the factory MAC.
 * Must be called BEFORE esp_bt_controller_init().
 */
esp_err_t nvs_bond_manager_set_slot_mac(uint8_t slot);

#endif /* NVS_BOND_MANAGER_H */
