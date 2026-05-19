/*
 * main.c -- OmniHID entry point and wiring.
 *
 * Boot sequence:
 *   1. Init NVS
 *   2. Read active slot from NVS (persisted across reboots by target switch)
 *   3. Restore BLE bonds for active slot (per-slot NVS backup -> nimble_bond)
 *   4. Set per-slot MAC address (must happen before BT controller init)
 *   5. Create BLE HID adapter (all BLE init, single connection for this slot)
 *   6. Init HID bridge with BLE output port and active slot
 *   7. Init USB Host HID adapter (background tasks for USB input)
 *
 * Target switching (LAlt+1-4) triggers a reboot: the BLE adapter saves bonds,
 * persists the new slot index, and calls esp_restart(). On next boot, this
 * sequence runs with the new slot's identity (MAC, bonds, device name).
 */
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"
#include "esp_log.h"
#include "nvs_flash.h"

#include "adapters/ble_hid_adapter.h"
#include "adapters/nvs_bond_manager.h"
#include "adapters/usb_hid_adapter.h"
#include "core/hid_bridge.h"

#define TAG "omnihid"

void app_main(void)
{
    /* Step 1: Init NVS */
    esp_err_t ret = nvs_flash_init();
    if (ret == ESP_ERR_NVS_NO_FREE_PAGES || ret == ESP_ERR_NVS_NEW_VERSION_FOUND) {
        ESP_LOGW(TAG, "NVS partition corrupt — erasing");
        ESP_ERROR_CHECK(nvs_flash_erase());
        ret = nvs_flash_init();
    }
    ESP_ERROR_CHECK(ret);

    /* Step 2: Read persisted active slot (defaults to 0 on first boot) */
    uint8_t active_slot = nvs_bond_manager_get_active_slot();
    ESP_LOGI(TAG, "booting into slot %u", active_slot);

    /* Step 3: Restore BLE bonds for this slot into NimBLE's live namespace */
    nvs_bond_manager_restore_bonds(active_slot);

    /* Step 4: Set per-slot MAC address (before any BT init) */
    nvs_bond_manager_set_slot_mac(active_slot);

    /* Step 5: Create BLE HID adapter for this slot */
    static hid_output_port_t ble_port;
    ble_port = ble_hid_adapter_create(active_slot);

    /* Step 6: Init bridge with BLE output and active slot */
    hid_bridge_init(&ble_port, active_slot);

    /* Step 7: Init USB Host HID adapter */
    usb_hid_adapter_init();

    ESP_LOGI(TAG, "OmniHID ready — slot %u, BLE advertising + USB Host active",
             active_slot);
}
