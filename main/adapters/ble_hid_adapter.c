/*
 * ble_hid_adapter.c -- BLE HID output adapter.
 *
 * Wraps esp_hidd into hid_output_port_t so the bridge can send keyboard/mouse
 * reports over BLE without knowing anything about the BLE stack.
 *
 * Init sequence:
 *   1. Release Classic BT memory (BLE only)
 *   2. Init and enable BT controller in BLE mode
 *   3. Init NimBLE host (esp_nimble_init)
 *   4. Set GAP advertisement fields (device name, UUID 0x1812, flags)
 *   5. Set security params (Just Works SC: NO_IO, no MITM, SC=1, bonding=1)
 *   6. Init HIDD device (keyboard+mouse composite report map)
 *   7. Init NimBLE bond storage
 *   8. Start NimBLE host task (esp_nimble_enable)
 *
 * The HIDD START event fires after the host task is running and triggers
 * advertising via esp_hid_ble_gap_adv_start().
 *
 * send_keyboard / send_mouse:
 *   Called from hid_bridge_on_keyboard / hid_bridge_on_mouse. These may be
 *   called from any task context; esp_hidd_dev_input_set is thread-safe.
 *   If not connected, the report is silently dropped (host will reconnect).
 */
#include "adapters/ble_hid_adapter.h"

#include <string.h>
#include "esp_log.h"
#include "esp_err.h"
#include "esp_bt.h"
#include "esp_hidd.h"
#include "esp_hid_common.h"
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"

#include "host/ble_hs.h"
#include "nimble/nimble_port.h"
#include "nimble/nimble_port_freertos.h"
#include "host/ble_gap.h"
#include "host/ble_sm.h"
#include "host/ble_hs_adv.h"
#include "services/gap/ble_svc_gap.h"
/* ble_store_config_init is not in a public header -- forward-declare per esp_hid_device example */
extern void ble_store_config_init(void);

#define TAG "ble_hid_adapter"

/* HID report descriptor: keyboard (Report ID 1) + mouse (Report ID 2).
 * Matches the report map in DESIGN.md exactly. */
static const uint8_t s_hid_report_map[] = {
    /* Keyboard (Report ID 1) */
    0x05, 0x01,  /* Usage Page (Generic Desktop) */
    0x09, 0x06,  /* Usage (Keyboard) */
    0xA1, 0x01,  /* Collection (Application) */
    0x85, 0x01,  /*   Report ID (1) */
    /* Modifier keys: 8 bits */
    0x05, 0x07,  /*   Usage Page (Key Codes) */
    0x19, 0xE0,  /*   Usage Minimum (224 = Left Ctrl) */
    0x29, 0xE7,  /*   Usage Maximum (231 = Right GUI) */
    0x15, 0x00,  /*   Logical Minimum (0) */
    0x25, 0x01,  /*   Logical Maximum (1) */
    0x75, 0x01,  /*   Report Size (1 bit) */
    0x95, 0x08,  /*   Report Count (8) */
    0x81, 0x02,  /*   Input (Data, Variable, Absolute) */
    /* Reserved byte */
    0x95, 0x01,  /*   Report Count (1) */
    0x75, 0x08,  /*   Report Size (8 bits) */
    0x81, 0x01,  /*   Input (Constant) */
    /* LED output: 5 bits (Caps/Num/Scroll/Compose/Kana) + 3 padding */
    0x95, 0x05,  /*   Report Count (5) */
    0x75, 0x01,  /*   Report Size (1 bit) */
    0x05, 0x08,  /*   Usage Page (LEDs) */
    0x19, 0x01,  /*   Usage Minimum (Num Lock) */
    0x29, 0x05,  /*   Usage Maximum (Kana) */
    0x91, 0x02,  /*   Output (Data, Variable, Absolute) */
    0x95, 0x01,  /*   Report Count (1) */
    0x75, 0x03,  /*   Report Size (3 bits) */
    0x91, 0x01,  /*   Output (Constant) -- padding */
    /* Key array: 6 bytes */
    0x95, 0x06,  /*   Report Count (6) */
    0x75, 0x08,  /*   Report Size (8 bits) */
    0x15, 0x00,  /*   Logical Minimum (0) */
    0x25, 0x65,  /*   Logical Maximum (101) */
    0x05, 0x07,  /*   Usage Page (Key Codes) */
    0x19, 0x00,  /*   Usage Minimum (0) */
    0x29, 0x65,  /*   Usage Maximum (101) */
    0x81, 0x00,  /*   Input (Data, Array) */
    0xC0,        /* End Collection */

    /* Mouse (Report ID 2) */
    0x05, 0x01,  /* Usage Page (Generic Desktop) */
    0x09, 0x02,  /* Usage (Mouse) */
    0xA1, 0x01,  /* Collection (Application) */
    0x85, 0x02,  /*   Report ID (2) */
    0x09, 0x01,  /*   Usage (Pointer) */
    0xA1, 0x00,  /*   Collection (Physical) */
    /* Buttons: 3 bits + 5 padding */
    0x05, 0x09,  /*     Usage Page (Buttons) */
    0x19, 0x01,  /*     Usage Minimum (Button 1) */
    0x29, 0x03,  /*     Usage Maximum (Button 3) */
    0x15, 0x00,  /*     Logical Minimum (0) */
    0x25, 0x01,  /*     Logical Maximum (1) */
    0x95, 0x03,  /*     Report Count (3) */
    0x75, 0x01,  /*     Report Size (1 bit) */
    0x81, 0x02,  /*     Input (Data, Variable, Absolute) */
    0x95, 0x01,  /*     Report Count (1) */
    0x75, 0x05,  /*     Report Size (5 bits) */
    0x81, 0x01,  /*     Input (Constant) -- padding */
    /* X, Y, Wheel: 3 bytes relative */
    0x05, 0x01,  /*     Usage Page (Generic Desktop) */
    0x09, 0x30,  /*     Usage (X) */
    0x09, 0x31,  /*     Usage (Y) */
    0x09, 0x38,  /*     Usage (Wheel) */
    0x15, 0x81,  /*     Logical Minimum (-127) */
    0x25, 0x7F,  /*     Logical Maximum (127) */
    0x75, 0x08,  /*     Report Size (8 bits) */
    0x95, 0x03,  /*     Report Count (3) */
    0x81, 0x06,  /*     Input (Data, Variable, Relative) */
    0xC0,        /*   End Collection (Physical) */
    0xC0,        /* End Collection (Application) */
};

/* Module state -- set during ble_hid_adapter_create() */
static esp_hidd_dev_t *s_hid_dev = NULL;
static volatile bool s_connected = false;

/* GAP advertisement fields (set once in ble_hid_adapter_create, used in adv_start) */
static struct ble_hs_adv_fields s_adv_fields;

/* -------------------------------------------------------------------------
 * Internal: start BLE advertising.
 * Called from the HIDD START event after the host stack is running.
 * ------------------------------------------------------------------------- */
static void start_advertising(void)
{
    struct ble_gap_adv_params adv_params;
    int rc;

    /* Apply the advertisement fields configured in ble_hid_adapter_create */
    rc = ble_gap_adv_set_fields(&s_adv_fields);
    if (rc != 0) {
        ESP_LOGE(TAG, "ble_gap_adv_set_fields failed: %d", rc);
        return;
    }

    /* Undirected connectable advertising, general discoverable.
     * Interval 30-50ms: recommended for HID peripherals. */
    memset(&adv_params, 0, sizeof(adv_params));
    adv_params.conn_mode = BLE_GAP_CONN_MODE_UND;
    adv_params.disc_mode = BLE_GAP_DISC_MODE_GEN;
    adv_params.itvl_min  = BLE_GAP_ADV_ITVL_MS(30);
    adv_params.itvl_max  = BLE_GAP_ADV_ITVL_MS(50);

    /* Advertise indefinitely (duration_ms=BLE_HS_FOREVER) */
    rc = ble_gap_adv_start(BLE_OWN_ADDR_PUBLIC, NULL, BLE_HS_FOREVER,
                            &adv_params, NULL, NULL);
    if (rc != 0) {
        ESP_LOGE(TAG, "ble_gap_adv_start failed: %d", rc);
        return;
    }

    ESP_LOGI(TAG, "advertising started");
}

/* -------------------------------------------------------------------------
 * HIDD event callback -- handles BLE HID device lifecycle events.
 * Called on the NimBLE host task context via the ESP event loop.
 * ------------------------------------------------------------------------- */
static void hidd_event_callback(void *handler_args, esp_event_base_t base,
                                 int32_t id, void *event_data)
{
    esp_hidd_event_t event = (esp_hidd_event_t)id;
    esp_hidd_event_data_t *param = (esp_hidd_event_data_t *)event_data;

    switch (event) {
    case ESP_HIDD_START_EVENT:
        /* HIDD service registered; NimBLE host is running. Start advertising. */
        ESP_LOGI(TAG, "HIDD started, starting advertising");
        start_advertising();
        break;

    case ESP_HIDD_CONNECT_EVENT:
        /* A host connected. Track connection state to gate sends. */
        ESP_LOGI(TAG, "BLE connected");
        s_connected = true;
        break;

    case ESP_HIDD_DISCONNECT_EVENT:
        /* Host disconnected. Restart advertising so another host can connect. */
        ESP_LOGI(TAG, "BLE disconnected (reason=%d), restarting advertising",
                 param->disconnect.reason);
        s_connected = false;
        start_advertising();
        break;

    case ESP_HIDD_PROTOCOL_MODE_EVENT:
        ESP_LOGI(TAG, "protocol mode[%u]: %s",
                 param->protocol_mode.map_index,
                 param->protocol_mode.protocol_mode ? "REPORT" : "BOOT");
        break;

    case ESP_HIDD_OUTPUT_EVENT:
        /* LED indicator report from host (Caps Lock etc.) -- log for now. */
        ESP_LOGD(TAG, "output report id=%u len=%u", param->output.report_id,
                 param->output.length);
        break;

    case ESP_HIDD_STOP_EVENT:
        ESP_LOGI(TAG, "HIDD stopped");
        break;

    default:
        break;
    }
}

/* -------------------------------------------------------------------------
 * NimBLE host task -- runs nimble_port_run() until nimble_port_stop().
 * esp_nimble_enable() creates this task on the FreeRTOS scheduler.
 * ------------------------------------------------------------------------- */
static void nimble_host_task(void *param)
{
    ESP_LOGI(TAG, "NimBLE host task started");
    nimble_port_run();
    nimble_port_freertos_deinit();
}

/* -------------------------------------------------------------------------
 * Output port: send keyboard report to the connected BLE host.
 * target is ignored in Phase 3 (single connection only).
 * data is cast from const -- esp_hidd_dev_input_set reads but does not write it.
 * ------------------------------------------------------------------------- */
static int ble_send_keyboard(uint8_t target, const hid_keyboard_report_t *report,
                              void *ctx)
{
    (void)target;
    (void)ctx;

    /* Drop silently if not connected -- host will reconnect and reports resume */
    if (!s_connected || s_hid_dev == NULL) {
        return 0;
    }

    /* Log at INFO to show the BLE end of the pipeline in serial monitor.
     * Paired with the USB adapter's "USB received" log, this confirms the
     * full path: USB report received → bridge → BLE send. */
    ESP_LOGI(TAG, "BLE send: target=%u mod=0x%02x keys=[%02x %02x %02x %02x %02x %02x]",
             target,
             report->modifiers,
             report->keys[0], report->keys[1], report->keys[2],
             report->keys[3], report->keys[4], report->keys[5]);

    esp_err_t err = esp_hidd_dev_input_set(s_hid_dev, 0, 1,
                                            (uint8_t *)report,
                                            sizeof(hid_keyboard_report_t));
    if (err != ESP_OK) {
        ESP_LOGE(TAG, "send_keyboard failed: %s", esp_err_to_name(err));
    }
    return (err == ESP_OK) ? 0 : -1;
}

/* -------------------------------------------------------------------------
 * Output port: send mouse report to the connected BLE host.
 * target is ignored in Phase 3 (single connection only).
 * ------------------------------------------------------------------------- */
static int ble_send_mouse(uint8_t target, const hid_mouse_report_t *report,
                           void *ctx)
{
    (void)target;
    (void)ctx;

    /* Drop silently if not connected */
    if (!s_connected || s_hid_dev == NULL) {
        return 0;
    }

    esp_err_t err = esp_hidd_dev_input_set(s_hid_dev, 0, 2,
                                            (uint8_t *)report,
                                            sizeof(hid_mouse_report_t));
    if (err != ESP_OK) {
        ESP_LOGE(TAG, "send_mouse failed: %s", esp_err_to_name(err));
    }
    return (err == ESP_OK) ? 0 : -1;
}

/* -------------------------------------------------------------------------
 * ble_hid_adapter_create -- initialize BLE HID and return a filled output port.
 *
 * Steps:
 *   1. Free Classic BT memory (BLE-only build)
 *   2. Init + enable BT controller in BLE mode
 *   3. Init NimBLE host
 *   4. Configure advertisement fields (name, UUID, flags)
 *   5. Set security parameters (Just Works SC)
 *   6. Init HIDD service with keyboard+mouse report map
 *   7. Init NimBLE bond storage
 *   8. Start NimBLE host task
 *   9. Return filled hid_output_port_t
 *
 * All fatal errors use ESP_ERROR_CHECK -- BLE init failure is unrecoverable.
 * ------------------------------------------------------------------------- */
hid_output_port_t ble_hid_adapter_create(void)
{
    /* Step 1: Release Classic BT memory -- this is a BLE-only device */
    ESP_ERROR_CHECK(esp_bt_controller_mem_release(ESP_BT_MODE_CLASSIC_BT));

    /* Step 2: Init and enable BT controller in BLE mode */
    esp_bt_controller_config_t bt_cfg = BT_CONTROLLER_INIT_CONFIG_DEFAULT();
    ESP_ERROR_CHECK(esp_bt_controller_init(&bt_cfg));
    ESP_ERROR_CHECK(esp_bt_controller_enable(ESP_BT_MODE_BLE));

    /* Step 3: Init NimBLE host (does not start host task yet) */
    ESP_ERROR_CHECK(esp_nimble_init());

    /* Step 4: Configure advertisement fields.
     * Fields struct is module-level so start_advertising() can reuse it on
     * reconnect without reinitializing (avoids reallocating uuid16 each time). */
    static ble_uuid16_t s_hid_uuid16 = BLE_UUID16_INIT(0x1812);
    memset(&s_adv_fields, 0, sizeof(s_adv_fields));
    /* General discoverable + BLE-only (no BR/EDR) */
    s_adv_fields.flags = BLE_HS_ADV_F_DISC_GEN | BLE_HS_ADV_F_BREDR_UNSUP;
    /* Device name "OmniHID" */
    s_adv_fields.name            = (uint8_t *)"OmniHID";
    s_adv_fields.name_len        = 7; /* strlen("OmniHID") */
    s_adv_fields.name_is_complete = 1;
    /* TX power (auto-filled by stack) */
    s_adv_fields.tx_pwr_lvl_is_present = 1;
    s_adv_fields.tx_pwr_lvl            = BLE_HS_ADV_TX_PWR_LVL_AUTO;
    /* HID service UUID 0x1812 */
    s_adv_fields.uuids16             = &s_hid_uuid16;
    s_adv_fields.num_uuids16         = 1;
    s_adv_fields.uuids16_is_complete = 1;
    /* Appearance: keyboard (0x03C1) — required for macOS to show device in BT settings */
    s_adv_fields.appearance            = 0x03C1;
    s_adv_fields.appearance_is_present = 1;
    /* GAP service: set device name + appearance for GATT reads */
    ble_svc_gap_device_name_set("OmniHID");
    ble_svc_gap_device_appearance_set(0x03C1);

    /* Step 5: Security parameters -- Just Works Secure Connections.
     * sm_io_cap=NO_IO: no display or input capability.
     * sm_mitm=0: no MITM protection (Just Works, no passkey).
     * sm_sc=1: Secure Connections required (LE SC, not Legacy pairing).
     * sm_bonding=1: store LTK+IRK in NVS after pairing. */
    ble_hs_cfg.sm_io_cap          = BLE_SM_IO_CAP_NO_IO;
    ble_hs_cfg.sm_bonding         = 1;
    ble_hs_cfg.sm_mitm            = 0;
    ble_hs_cfg.sm_sc              = 1;
    ble_hs_cfg.sm_our_key_dist    = BLE_SM_PAIR_KEY_DIST_ENC | BLE_SM_PAIR_KEY_DIST_ID;
    ble_hs_cfg.sm_their_key_dist  = BLE_SM_PAIR_KEY_DIST_ENC | BLE_SM_PAIR_KEY_DIST_ID;

    /* Step 6: HIDD configuration and init.
     * report_maps array: one entry covering both keyboard and mouse descriptors.
     * vendor_id/product_id: USB-IF assigned "Testing" values (safe for dev). */
    static esp_hid_raw_report_map_t s_report_maps[] = {
        {
            .data = s_hid_report_map,
            .len  = sizeof(s_hid_report_map),
        },
    };

    static esp_hid_device_config_t s_hid_config = {
        .vendor_id          = 0x16C0,   /* Van Ooijen Technische Informatica (dev) */
        .product_id         = 0x05DF,   /* HID device (dev) */
        .version            = 0x0100,
        .device_name        = "OmniHID",
        .manufacturer_name  = "OmniHID",
        .serial_number      = "00000001",
        .report_maps        = s_report_maps,
        .report_maps_len    = 1,
    };

    /* Register HIDD GATT service; callback fires START when host task runs */
    ESP_ERROR_CHECK(esp_hidd_dev_init(&s_hid_config, ESP_HID_TRANSPORT_BLE,
                                      hidd_event_callback, &s_hid_dev));

    /* Step 7: Init NimBLE bond storage (reads/writes bonding info from NVS) */
    ble_store_config_init();
    ble_hs_cfg.store_status_cb = ble_store_util_status_rr;

    /* Step 8: Start NimBLE host task.
     * This calls nimble_port_freertos_init() internally, then schedules
     * nimble_host_task on the FreeRTOS scheduler. The host will fire
     * ESP_HIDD_START_EVENT once running, which triggers start_advertising(). */
    ESP_ERROR_CHECK(esp_nimble_enable(nimble_host_task));

    ESP_LOGI(TAG, "BLE HID adapter initialized");

    /* Step 9: Build and return the output port struct.
     * ctx is NULL -- Phase 3 uses module-level state (s_hid_dev, s_connected).
     * Phase 6 will wire ctx to a multi-slot context struct. */
    hid_output_port_t port = {
        .send_keyboard = ble_send_keyboard,
        .send_mouse    = ble_send_mouse,
        .ctx           = NULL,
    };
    return port;
}
