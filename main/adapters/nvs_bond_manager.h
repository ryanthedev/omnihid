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

#include <stdbool.h>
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
 *
 * A failed restore is retried once. If it fails again the slot's backup is
 * protected for the rest of this boot: save_bonds refuses it, so an incomplete
 * live store can never overwrite the good copy. clear_bonds lifts that.
 */
esp_err_t nvs_bond_manager_restore_bonds(uint8_t slot);

/*
 * Save current bonds: copies "nimble_bond" -> "ble_bond_<slot>".
 * Safe to call even if nimble_bond is empty (new/unpaired slot).
 * Returns ESP_ERR_INVALID_STATE, without writing, for a slot whose restore
 * failed this boot (see restore_bonds).
 */
esp_err_t nvs_bond_manager_save_bonds(uint8_t slot);

/*
 * Forget one target's pairing: erases both "ble_bond_<slot>" and the live
 * "nimble_bond" store, leaving the other slots untouched.
 *
 * Needed because a bond is agreed between two parties and can only be undone
 * by both. If the host forgets the device but the board keeps the key, the
 * board asks to encrypt with a key the host no longer has; the host cannot
 * answer and drops the link, forever. Clearing this side makes the board pair
 * fresh instead of trying to resume.
 *
 * Must be called AFTER nvs_bond_manager_restore_bonds() for the same slot,
 * which would otherwise repopulate nimble_bond from the copy being erased.
 */
esp_err_t nvs_bond_manager_clear_bonds(uint8_t slot);

/*
 * One-shot latch. Returns true the first time it is called for a given key and
 * records that fact in NVS; every call after that returns false, including
 * across reboots and reflashes.
 *
 * Exists so a recovery action can be shipped in firmware without it running on
 * every boot. That distinction is not cosmetic: a bond-clearing step that
 * repeats will erase the very pairing it was added to make possible, because
 * the user pairs while the firmware carrying it is still installed. Latching
 * makes "run once" a property of the device rather than of how quickly someone
 * reflashes afterwards.
 *
 * Key must be <= 15 characters (NVS limit). Version the key when reusing.
 */
bool nvs_bond_manager_take_once(const char *key);

/*
 * Set the BLE base MAC address for a slot.
 * Modifies the low nibble of the last byte of the factory MAC.
 * Must be called BEFORE esp_bt_controller_init().
 */
esp_err_t nvs_bond_manager_set_slot_mac(uint8_t slot);

/*
 * Mouse sensitivity level, adjusted in settings mode (LAlt+S).
 * get returns 0 when nothing has been stored yet -- mouse_settings_init treats
 * any out-of-range value, including 0, as "use the default".
 */
uint8_t   nvs_bond_manager_get_mouse_sens(void);
esp_err_t nvs_bond_manager_set_mouse_sens(uint8_t level);

/* Scroll scaling level. 0 means unset; scroll_filter maps it to its default. */
uint8_t   nvs_bond_manager_get_scroll_level(void);
esp_err_t nvs_bond_manager_set_scroll_level(uint8_t level);

#endif /* NVS_BOND_MANAGER_H */
