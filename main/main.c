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
 *   4. Init USB Host HID adapter (starts background tasks for USB events)
 *
 * After init, three FreeRTOS tasks run independently:
 *   - NimBLE host task (BLE output)
 *   - USB lib task + HID background task + USB event task (USB input)
 * The bridge is called by the USB adapter when keyboard reports arrive.
 */
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"
#include "esp_log.h"
#include "nvs_flash.h"

#include "adapters/ble_hid_adapter.h"
#include "adapters/usb_hid_adapter.h"
#include "core/hid_bridge.h"

#define TAG "omnihid"

void app_main(void)
{
    esp_err_t ret = nvs_flash_init();
    if (ret == ESP_ERR_NVS_NO_FREE_PAGES || ret == ESP_ERR_NVS_NEW_VERSION_FOUND) {
        ESP_LOGW(TAG, "NVS partition corrupt — erasing");
        ESP_ERROR_CHECK(nvs_flash_erase());
        ret = nvs_flash_init();
    }
    ESP_ERROR_CHECK(ret);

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

    /* Step 4: Init USB Host HID adapter.
     * Starts three background tasks: usb_lib_task (USB bus events),
     * HID background task (HID class events, created internally by
     * hid_host_install), and usb_event_task (device open/start).
     * Keyboard reports from the Cyboard arrive in the HID background task
     * and are forwarded to the bridge via hid_bridge_on_keyboard(). */
    usb_hid_adapter_init();

    ESP_LOGI(TAG, "OmniHID ready -- BLE advertising + USB Host active");

    /* app_main may return; all work happens in background tasks:
     *   NimBLE host task, usb_lib_task, HID background task, usb_event_task */
}
