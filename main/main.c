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
 * Target switching (LAlt+1-4) keeps USB Host running. A worker saves bonds,
 * persists the new slot and restarts BLE with its MAC, bonds and name.
 *
 * Microphone chords (LAlt+Shift+1-4, 0, M) only print a line for the OmniMic
 * router on the Mac; they leave the keyboard target alone.
 */
#include <stdio.h>

#include "freertos/FreeRTOS.h"
#include "freertos/task.h"
#include "driver/gpio.h"
#include "esp_system.h"
#include "esp_timer.h"
#include "esp_log.h"
#include "core/boot_button.h"
#include "nvs_flash.h"

#include "adapters/ble_hid_adapter.h"
#include "adapters/nvs_bond_manager.h"
#include "adapters/usb_hid_adapter.h"
#include "adapters/vial_rgb_adapter.h"
#include "core/hid_bridge.h"
#include "core/mic_chords.h"
#include "core/mouse_settings.h"
#include "core/settings_mode.h"
#include "core/scroll_filter.h"
#include "core/diag.h"

#define TAG "omnihid"

/* The level counts thirds of a multiplier, which is not a useful thing to read
 * in a log. Split it into whole and tenths so it prints as "5.0x" -- a third
 * lands on .0/.3/.6, so one decimal is all the precision there is. */
#define SENS_WHOLE(level)   ((unsigned)((level) / MOUSE_SENS_SCALE))
#define SENS_TENTHS(level)  ((unsigned)(((level) % MOUSE_SENS_SCALE) * 10 \
                                        / MOUSE_SENS_SCALE))

/* Persist a sensitivity change made in settings mode. Called only when the
 * level actually changed, so this does not write flash on every keystroke. */
static void on_sens_changed(uint8_t level, void *ctx)
{
    (void)ctx;
    esp_err_t err = nvs_bond_manager_set_mouse_sens(level);
    if (err != ESP_OK) {
        ESP_LOGW(TAG, "could not persist sensitivity: %s", esp_err_to_name(err));
    }
    ESP_LOGI(TAG, "mouse sensitivity %u.%ux", SENS_WHOLE(level), SENS_TENTHS(level));
}

/* Persist a scroll-speed change. Same contract as the pointer dial: only
 * called when the level actually changed, so this does not write flash on
 * every keystroke. */
static void on_scroll_changed(uint8_t level, void *ctx)
{
    (void)ctx;
    esp_err_t err = nvs_bond_manager_set_scroll_level(level);
    if (err != ESP_OK) {
        ESP_LOGW(TAG, "could not persist scroll speed: %s", esp_err_to_name(err));
    }
    ESP_LOGI(TAG, "scroll speed %u/%u (%u.%02ux)", level, SCROLL_SCALE,
             level / SCROLL_SCALE,
             (unsigned)((level % SCROLL_SCALE) * 100 / SCROLL_SCALE));
}

static void on_settings_mode_changed(bool active, void *ctx)
{
    (void)ctx;
    uint8_t level = mouse_settings_get_level();
    ESP_LOGI(TAG, "settings mode %s (%u.%ux)",
             active ? "ENTERED — [-]/[=] pointer, [ ]/[ [ ] scroll, [0]/[9] reset, [L] log, [K] keys, [Bksp]x2 forget target, [Esc] exit" : "exited",
             SENS_WHOLE(level), SENS_TENTHS(level));
}

/* Announce the diagnostic switch on the same wire it controls, so a capture
 * always states which mode produced it -- a quiet log and a disabled log look
 * identical otherwise. */
/* Key identify (settings mode, K). Emits one line per keystroke change.
 *
 * The modifier names are spelled out because the whole point is telling LEFT
 * from RIGHT -- "is Option my LAlt?" is exactly the question, and a raw 0x04
 * does not answer it for anyone. The raw values are kept on the line too so
 * tools/keyview.py can decode the keycodes without the firmware carrying a
 * 100-entry usage table. */
static void on_key_report(const hid_keyboard_report_t *report, void *ctx)
{
    (void)ctx;

    static const char *const mod_names[8] = {
        "LCtrl", "LShift", "LAlt", "LGui",
        "RCtrl", "RShift", "RAlt", "RGui",
    };

    char mods[64];
    size_t n = 0;
    mods[0] = '\0';
    for (int b = 0; b < 8; b++) {
        if (report->modifiers & (1 << b)) {
            int w = snprintf(mods + n, sizeof(mods) - n, "%s%s",
                             n ? "+" : "", mod_names[b]);
            if (w < 0 || (size_t)w >= sizeof(mods) - n) {
                break;
            }
            n += (size_t)w;
        }
    }
    if (n == 0) {
        snprintf(mods, sizeof(mods), "-");
    }

    ESP_LOGI(TAG, "KEYID mods=0x%02x [%s] keys=%02x,%02x,%02x,%02x,%02x,%02x",
             report->modifiers, mods,
             report->keys[0], report->keys[1], report->keys[2],
             report->keys[3], report->keys[4], report->keys[5]);
}

/* Forget this target (settings mode, Backspace twice). The arming press is
 * announced because the log is the only place "armed" can show. */
static void on_forget(bool confirmed, void *ctx)
{
    (void)ctx;
    if (!confirmed) {
        ESP_LOGW(TAG, "forget target %u? Backspace again to confirm, any other key cancels",
                 nvs_bond_manager_get_active_slot() + 1);
        return;
    }
    ble_hid_adapter_forget_current_target();
}

/* Announce a microphone chord to the OmniMic router, which tails this log. The
 * line is a stable interface (see mic_chords.h): always INFO, never gated on
 * diag_enabled(). */
static void on_mic_command(const char *payload, void *ctx)
{
    (void)ctx;
    ESP_LOGI(TAG, "%s", payload);
}

static void on_diag_changed(bool enabled, void *ctx)
{
    (void)ctx;
    ESP_LOGW(TAG, "=== DIAGNOSTICS %s ===", enabled ? "ON" : "OFF");
}

static void boot_button_task(void *arg)
{
    boot_button_t button = {0};
    for (;;) {
        bool down = gpio_get_level(GPIO_NUM_0) == 0;
        uint32_t now = (uint32_t)(esp_timer_get_time() / 1000);
        switch (boot_button_poll(&button, down, now)) {
        case BOOT_RECOVER:
            usb_hid_adapter_trigger_diag_recover();
            break;
        case BOOT_RESTART:
            ESP_LOGW(TAG, "BOOT long press -- restarting");
            esp_restart();
            break;
        default:  /* BOOT_NONE */
            break;
        }
        vTaskDelay(pdMS_TO_TICKS(50));
    }
}

static void on_keyboard_ready(uint8_t slot, void *ctx)
{
    (void)ctx;
    vial_rgb_adapter_flash_slot(slot);
}

void app_main(void)
{
    /* NimBLE logs two INFO lines per notify -- at mouse report rate that is a
     * steady UART write on the report path, and it buries anything else in the
     * log. Warnings and errors still come through. */
    esp_log_level_set("NimBLE", ESP_LOG_WARN);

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

    /* One-shot reset of targets 1 and 2 (slots 0, 1), 2026-10-12. Both held
     * keys for a MacBook that had already forgotten the device, so every
     * connect died silently. Runs after the restore so that clearing the
     * booted slot also empties nimble_bond before NimBLE loads it. Latched:
     * a later pairing must survive every boot after this one. */
    if (nvs_bond_manager_take_once("clr_t12_v1")) {
        nvs_bond_manager_clear_bonds(0);
        nvs_bond_manager_clear_bonds(1);
    }

    /* Step 4: Set per-slot MAC address (before any BT init) */
    esp_err_t mac_err = nvs_bond_manager_set_slot_mac(active_slot);
    if (mac_err != ESP_OK) {
        ESP_LOGE(TAG, "setting slot %u MAC failed: %s", active_slot, esp_err_to_name(mac_err));
    }

    /* Step 5: Create BLE HID adapter for this slot */
    static hid_output_port_t ble_port;
    ble_hid_adapter_set_ready_cb(on_keyboard_ready, NULL);
    ble_port = ble_hid_adapter_create(active_slot);

    /* Step 6: Init bridge with BLE output and active slot */
    hid_bridge_init(&ble_port, active_slot);

    /* Step 6a: Restore mouse sensitivity and arm settings mode (LAlt+S) */
    mouse_settings_init(nvs_bond_manager_get_mouse_sens(), on_sens_changed, NULL);
    scroll_filter_init(nvs_bond_manager_get_scroll_level(),
                       on_scroll_changed, NULL);
    settings_mode_init(on_settings_mode_changed, NULL);
    diag_init(on_diag_changed, NULL);
    settings_mode_set_key_cb(on_key_report, NULL);
    settings_mode_set_forget_cb(on_forget, NULL);
    mic_chords_init(on_mic_command, NULL);
    ESP_LOGI(TAG, "mouse sensitivity %u.%ux (LAlt+S to adjust)",
             SENS_WHOLE(mouse_settings_get_level()),
             SENS_TENTHS(mouse_settings_get_level()));

    /* Step 7: Init USB Host HID adapter */
    usb_hid_adapter_init();
    vial_rgb_adapter_init();

    const gpio_config_t boot = {
        .pin_bit_mask = 1ULL << GPIO_NUM_0,
        .mode = GPIO_MODE_INPUT,
        .pull_up_en = GPIO_PULLUP_ENABLE,
    };
    ESP_ERROR_CHECK(gpio_config(&boot));
    BaseType_t created = xTaskCreatePinnedToCore(boot_button_task, "boot_button",
                                                3072, NULL, 2, NULL, 1);
    ESP_ERROR_CHECK(created == pdPASS ? ESP_OK : ESP_ERR_NO_MEM);

    ESP_LOGI(TAG, "OmniHID ready — slot %u, BLE advertising + USB Host active",
             active_slot);
}
