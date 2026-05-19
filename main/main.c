/*
 * main.c -- OmniHID entry point and wiring.
 *
 * Creates adapters and injects them into core modules. Core modules
 * (bridge, target_switcher) contain zero ESP-IDF includes.
 *
 * Init sequence:
 *   1. Erase + init NVS (dev mode: always start clean to clear stale bonds)
 *   2. Create BLE HID adapter (handles all BLE init internally)
 *   3. Init HID bridge with BLE adapter's output port
 *
 * After init, the NimBLE host task runs independently. The bridge is called
 * by input adapters (USB Host, added in Phase 4) when HID reports arrive.
 */
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"
#include "esp_log.h"
#include "nvs_flash.h"

#include "adapters/ble_hid_adapter.h"
#include "core/hid_bridge.h"

#define TAG "omnihid"

void app_main(void)
{
    /* Step 1: Erase NVS on boot during development to clear stale BLE bonds.
     * Remove nvs_flash_erase() before production to preserve pairing history. */
    ESP_LOGW(TAG, "erasing NVS (dev mode)");
    ESP_ERROR_CHECK(nvs_flash_erase());
    ESP_ERROR_CHECK(nvs_flash_init());

    /* Step 2: Create BLE HID adapter.
     * Encapsulates BT controller init, NimBLE host, GAP, HIDD service.
     * Returns a filled hid_output_port_t; advertising starts automatically.
     * Declared static so the port struct survives after app_main returns --
     * the bridge stores a pointer to it and uses it from other task contexts. */
    static hid_output_port_t ble_port;
    ble_port = ble_hid_adapter_create();

    /* Step 3: Init bridge with BLE adapter's output port.
     * Bridge stores a pointer to ble_port and calls through it on each
     * keyboard/mouse event. */
    hid_bridge_init(&ble_port);

    ESP_LOGI(TAG, "OmniHID ready -- advertising as \"OmniHID\"");

    /* app_main may return; the NimBLE host task keeps the system running.
     * USB Host adapter (Phase 4) will be added here alongside the BLE adapter. */
}
