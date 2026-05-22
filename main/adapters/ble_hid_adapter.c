/*
 * ble_hid_adapter.c -- BLE HID output adapter, single-connection switching.
 *
 * Implements the KoStard pattern: one BLE connection at a time, with per-slot
 * MAC addresses and NVS bond backups. Target switching triggers a full chip
 * reboot to change BLE identity (MAC must be set before NimBLE init).
 *
 * On target switch (LAlt+1-4):
 *   1. Bridge sends zero-reports to release held keys
 *   2. This adapter disconnects the active peer
 *   3. Saves current bonds to per-slot NVS backup
 *   4. Persists new slot index
 *   5. Reboots (esp_restart)
 *
 * On boot (main.c handles steps 1-3 before calling create):
 *   1. Reads active slot from NVS
 *   2. Restores bonds from per-slot backup into nimble_bond
 *   3. Sets per-slot MAC address
 *   4. ble_hid_adapter_create() inits BLE with per-slot device name
 *
 * Sending uses ble_gatts_notify_custom() targeted at the single connection.
 * The target parameter in send functions is ignored — there is only one peer.
 */
#include "adapters/ble_hid_adapter.h"
#include "adapters/nvs_bond_manager.h"

#include <string.h>
#include "esp_log.h"
#include "esp_err.h"
#include "esp_bt.h"
#include "esp_hidd.h"
#include "esp_hid_common.h"
#include "esp_system.h"
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"

#include "host/ble_hs.h"
#include "host/ble_gatt.h"
#include "host/ble_gap.h"
#include "host/ble_sm.h"
#include "host/ble_hs_adv.h"
#include "nimble/nimble_port.h"
#include "nimble/nimble_port_freertos.h"
#include "services/gap/ble_svc_gap.h"

#include "core/hid_event.h"
#include "core/target_switcher.h"

extern void ble_store_config_init(void);

#define TAG "ble_hid_adapter"

/* HID report descriptor: keyboard (Report ID 1) + mouse (Report ID 2). */
static const uint8_t s_hid_report_map[] = {
    /* Keyboard (Report ID 1) */
    0x05, 0x01, 0x09, 0x06, 0xA1, 0x01, 0x85, 0x01,
    0x05, 0x07, 0x19, 0xE0, 0x29, 0xE7, 0x15, 0x00,
    0x25, 0x01, 0x75, 0x01, 0x95, 0x08, 0x81, 0x02,
    0x95, 0x01, 0x75, 0x08, 0x81, 0x01,
    0x95, 0x05, 0x75, 0x01, 0x05, 0x08, 0x19, 0x01,
    0x29, 0x05, 0x91, 0x02, 0x95, 0x01, 0x75, 0x03,
    0x91, 0x01,
    0x95, 0x06, 0x75, 0x08, 0x15, 0x00, 0x25, 0x65,
    0x05, 0x07, 0x19, 0x00, 0x29, 0x65, 0x81, 0x00,
    0xC0,
    /* Mouse (Report ID 2) */
    0x05, 0x01, 0x09, 0x02, 0xA1, 0x01, 0x85, 0x02,
    0x09, 0x01, 0xA1, 0x00,
    0x05, 0x09, 0x19, 0x01, 0x29, 0x03, 0x15, 0x00,
    0x25, 0x01, 0x95, 0x03, 0x75, 0x01, 0x81, 0x02,
    0x95, 0x01, 0x75, 0x05, 0x81, 0x01,
    0x05, 0x01, 0x09, 0x30, 0x09, 0x31, 0x09, 0x38,
    0x15, 0x81, 0x25, 0x7F, 0x75, 0x08, 0x95, 0x03,
    0x81, 0x06,
    0xC0, 0xC0,
};

/* ---- Module state ---- */

static esp_hidd_dev_t *s_hid_dev = NULL;

/* Single connection handle — only one BLE peer at a time */
static uint16_t s_conn_handle = BLE_HS_CONN_HANDLE_NONE;

/* Active slot index — set during create, used for on_target_switch */
static uint8_t s_active_slot = 0;

/* Characteristic value handles for targeted notifications */
static uint16_t s_kb_val_handle          = 0;
static uint16_t s_mouse_val_handle       = 0;
static uint16_t s_pending_rpt_val_handle = 0;

/* Chained GATTS register callback (HIDD's original) */
static ble_gatt_register_fn *s_hidd_register_cb = NULL;

/* GAP advertisement fields */
static struct ble_hs_adv_fields s_adv_fields;

/* GAP event listener */
static struct ble_gap_event_listener s_gap_listener;

/* Per-slot device name buffer */
static char s_device_name[16];

/* -------------------------------------------------------------------------
 * start_advertising
 * ------------------------------------------------------------------------- */
static void start_advertising(void)
{
    int rc;

    rc = ble_gap_adv_set_fields(&s_adv_fields);
    if (rc != 0) {
        ESP_LOGE(TAG, "ble_gap_adv_set_fields failed: %d", rc);
        return;
    }

    struct ble_gap_adv_params adv_params;
    memset(&adv_params, 0, sizeof(adv_params));
    adv_params.conn_mode = BLE_GAP_CONN_MODE_UND;
    adv_params.disc_mode = BLE_GAP_DISC_MODE_GEN;
    adv_params.itvl_min  = BLE_GAP_ADV_ITVL_MS(30);
    adv_params.itvl_max  = BLE_GAP_ADV_ITVL_MS(50);

    rc = ble_gap_adv_start(BLE_OWN_ADDR_PUBLIC, NULL, BLE_HS_FOREVER,
                           &adv_params, NULL, NULL);
    if (rc != 0 && rc != BLE_HS_EALREADY) {
        ESP_LOGE(TAG, "ble_gap_adv_start failed: %d", rc);
        return;
    }

    ESP_LOGI(TAG, "advertising as '%s' (slot %u)", s_device_name, s_active_slot);
}

/* -------------------------------------------------------------------------
 * our_gatts_register_cb -- capture keyboard and mouse report val_handles.
 * ------------------------------------------------------------------------- */
static void our_gatts_register_cb(struct ble_gatt_register_ctxt *ctxt, void *arg)
{
    if (s_hidd_register_cb != NULL) {
        s_hidd_register_cb(ctxt, arg);
    }

    uint16_t uuid16;

    switch (ctxt->op) {
    case BLE_GATT_REGISTER_OP_CHR:
        uuid16 = ble_uuid_u16(ctxt->chr.chr_def->uuid);
        if (uuid16 == 0x2A4D) {
            s_pending_rpt_val_handle = ctxt->chr.val_handle;
        } else {
            s_pending_rpt_val_handle = 0;
        }
        break;

    case BLE_GATT_REGISTER_OP_DSC:
        uuid16 = ble_uuid_u16(ctxt->dsc.dsc_def->uuid);
        if (uuid16 == 0x2908 && s_pending_rpt_val_handle != 0) {
            struct os_mbuf *om;
            int rc = ble_att_svr_read_local(ctxt->dsc.handle, &om);
            if (rc == 0 && om != NULL) {
                uint16_t report_info = 0;
                ble_hs_mbuf_to_flat(om, &report_info, sizeof(report_info), NULL);
                os_mbuf_free_chain(om);

                uint8_t report_id   = (uint8_t)(report_info & 0xFF);
                uint8_t report_type = (uint8_t)((report_info >> 8) & 0xFF);

                if (report_type == 0x01) {
                    if (report_id == 1 && s_kb_val_handle == 0) {
                        s_kb_val_handle = s_pending_rpt_val_handle;
                        ESP_LOGI(TAG, "keyboard report val_handle=%u",
                                 s_kb_val_handle);
                    } else if (report_id == 2 && s_mouse_val_handle == 0) {
                        s_mouse_val_handle = s_pending_rpt_val_handle;
                        ESP_LOGI(TAG, "mouse report val_handle=%u",
                                 s_mouse_val_handle);
                    }
                }
                s_pending_rpt_val_handle = 0;
            }
        }
        break;

    default:
        break;
    }
}

/* -------------------------------------------------------------------------
 * HIDD event callback
 * ------------------------------------------------------------------------- */
static void hidd_event_callback(void *handler_args, esp_event_base_t base,
                                int32_t id, void *event_data)
{
    esp_hidd_event_t event = (esp_hidd_event_t)id;
    esp_hidd_event_data_t *param = (esp_hidd_event_data_t *)event_data;

    switch (event) {
    case ESP_HIDD_START_EVENT:
        ESP_LOGI(TAG, "HIDD started (kb=%u mouse=%u), advertising",
                 s_kb_val_handle, s_mouse_val_handle);
        start_advertising();
        break;

    case ESP_HIDD_CONNECT_EVENT:
        ESP_LOGI(TAG, "HIDD CONNECT");
        break;

    case ESP_HIDD_DISCONNECT_EVENT:
        ESP_LOGI(TAG, "HIDD DISCONNECT reason=%d", param->disconnect.reason);
        break;

    case ESP_HIDD_PROTOCOL_MODE_EVENT:
        ESP_LOGI(TAG, "protocol mode[%u]: %s",
                 param->protocol_mode.map_index,
                 param->protocol_mode.protocol_mode ? "REPORT" : "BOOT");
        break;

    case ESP_HIDD_OUTPUT_EVENT:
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
 * our_gap_event -- single-connection GAP event handling.
 * ------------------------------------------------------------------------- */
static int our_gap_event(struct ble_gap_event *event, void *arg)
{
    struct ble_gap_conn_desc desc;
    int rc;

    switch (event->type) {
    case BLE_GAP_EVENT_CONNECT:
        if (event->connect.status != 0) {
            ESP_LOGW(TAG, "connection failed, status=%d", event->connect.status);
            start_advertising();
            break;
        }

        rc = ble_gap_conn_find(event->connect.conn_handle, &desc);
        if (rc != 0) {
            ESP_LOGE(TAG, "GAP CONNECT: conn_find failed rc=%d", rc);
            break;
        }

        if (s_conn_handle != BLE_HS_CONN_HANDLE_NONE) {
            /* Already have a connection — reject newcomer */
            ESP_LOGW(TAG, "already connected, rejecting conn=%u",
                     event->connect.conn_handle);
            ble_gap_terminate(event->connect.conn_handle, BLE_ERR_CONN_LIMIT);
            break;
        }

        s_conn_handle = event->connect.conn_handle;

        ESP_LOGI(TAG, "GAP CONNECT: conn=%u peer=%02x:%02x:%02x:%02x:%02x:%02x",
                 s_conn_handle,
                 desc.peer_id_addr.val[5], desc.peer_id_addr.val[4],
                 desc.peer_id_addr.val[3], desc.peer_id_addr.val[2],
                 desc.peer_id_addr.val[1], desc.peer_id_addr.val[0]);

        rc = ble_gap_security_initiate(s_conn_handle);
        if (rc != 0) {
            ESP_LOGW(TAG, "security_initiate failed rc=%d", rc);
        }
        break;

    case BLE_GAP_EVENT_ENC_CHANGE:
        ESP_LOGI(TAG, "GAP ENC_CHANGE: conn=%u status=%d",
                 event->enc_change.conn_handle, event->enc_change.status);
        if (event->enc_change.status != 0) {
            ESP_LOGE(TAG, "encryption failed — disconnecting");
            ble_gap_terminate(event->enc_change.conn_handle,
                              BLE_ERR_REM_USER_CONN_TERM);
        }
        break;

    case BLE_GAP_EVENT_REPEAT_PAIRING:
        rc = ble_gap_conn_find(event->repeat_pairing.conn_handle, &desc);
        if (rc == 0) {
            ble_store_util_delete_peer(&desc.peer_id_addr);
        }
        return BLE_GAP_REPEAT_PAIRING_RETRY;

    case BLE_GAP_EVENT_DISCONNECT:
        ESP_LOGI(TAG, "GAP DISCONNECT: conn=%u reason=%d",
                 event->disconnect.conn.conn_handle,
                 event->disconnect.reason);
        if (event->disconnect.conn.conn_handle == s_conn_handle) {
            s_conn_handle = BLE_HS_CONN_HANDLE_NONE;
        }
        start_advertising();
        break;

    default:
        break;
    }

    return 0;
}

/* -------------------------------------------------------------------------
 * NimBLE host task
 * ------------------------------------------------------------------------- */
static void nimble_host_task(void *param)
{
    ESP_LOGI(TAG, "NimBLE host task started");
    nimble_port_run();
    nimble_port_freertos_deinit();
}

/* -------------------------------------------------------------------------
 * ble_send_keyboard -- send keyboard report to the single connected peer.
 * The target parameter is ignored (single-connection model).
 * ------------------------------------------------------------------------- */
static int ble_send_keyboard(uint8_t target, const hid_keyboard_report_t *report,
                             void *ctx)
{
    (void)target;
    (void)ctx;

    if (s_conn_handle == BLE_HS_CONN_HANDLE_NONE || s_kb_val_handle == 0) {
        return 0;
    }

    struct os_mbuf *om = ble_hs_mbuf_from_flat((const void *)report,
                                                sizeof(hid_keyboard_report_t));
    if (om == NULL) {
        ESP_LOGE(TAG, "send_keyboard: mbuf alloc failed");
        return -1;
    }

    int rc = ble_gatts_notify_custom(s_conn_handle, s_kb_val_handle, om);
    if (rc != 0) {
        os_mbuf_free_chain(om);
        ESP_LOGE(TAG, "send_keyboard notify failed: rc=%d", rc);
        return -1;
    }
    return 0;
}

/* -------------------------------------------------------------------------
 * ble_send_mouse -- send mouse report to the single connected peer.
 * ------------------------------------------------------------------------- */
static int ble_send_mouse(uint8_t target, const hid_mouse_report_t *report,
                          void *ctx)
{
    (void)target;
    (void)ctx;

    if (s_conn_handle == BLE_HS_CONN_HANDLE_NONE || s_mouse_val_handle == 0) {
        return 0;
    }

    struct os_mbuf *om = ble_hs_mbuf_from_flat((const void *)report,
                                                sizeof(hid_mouse_report_t));
    if (om == NULL) {
        ESP_LOGE(TAG, "send_mouse: mbuf alloc failed");
        return -1;
    }

    int rc = ble_gatts_notify_custom(s_conn_handle, s_mouse_val_handle, om);
    if (rc != 0) {
        os_mbuf_free_chain(om);
        ESP_LOGE(TAG, "send_mouse notify failed: rc=%d", rc);
        return -1;
    }
    return 0;
}

/* -------------------------------------------------------------------------
 * ble_on_target_switch -- save bonds and reboot into new slot identity.
 *
 * Called by the bridge after zero-reports have been sent.
 * This function does not return — it reboots the chip.
 * ------------------------------------------------------------------------- */
static void ble_on_target_switch(uint8_t old_target, uint8_t new_target, void *ctx)
{
    (void)ctx;
    ESP_LOGI(TAG, "switching slot %u -> %u — saving bonds and rebooting",
             old_target, new_target);

    if (s_conn_handle != BLE_HS_CONN_HANDLE_NONE) {
        ble_gap_terminate(s_conn_handle, BLE_ERR_REM_USER_CONN_TERM);
        vTaskDelay(pdMS_TO_TICKS(100));
    }

    nvs_bond_manager_save_bonds(old_target);
    nvs_bond_manager_set_active_slot(new_target);

    vTaskDelay(pdMS_TO_TICKS(50));
    esp_restart();
}

/* -------------------------------------------------------------------------
 * ble_hid_adapter_create -- initialize BLE HID for a single-connection slot.
 *
 * Caller must have already called nvs_bond_manager_restore_bonds() and
 * nvs_bond_manager_set_slot_mac() before this function.
 * ------------------------------------------------------------------------- */
hid_output_port_t ble_hid_adapter_create(uint8_t active_slot)
{
    s_conn_handle = BLE_HS_CONN_HANDLE_NONE;
    s_active_slot = active_slot;

    /* Per-slot device name: "OmniHID 1" through "OmniHID 4" */
    snprintf(s_device_name, sizeof(s_device_name), "OmniHID %u", active_slot + 1);

    /* Step 1: Release Classic BT memory */
    ESP_ERROR_CHECK(esp_bt_controller_mem_release(ESP_BT_MODE_CLASSIC_BT));

    /* Step 2: Init and enable BT controller in BLE mode */
    esp_bt_controller_config_t bt_cfg = BT_CONTROLLER_INIT_CONFIG_DEFAULT();
    ESP_ERROR_CHECK(esp_bt_controller_init(&bt_cfg));
    ESP_ERROR_CHECK(esp_bt_controller_enable(ESP_BT_MODE_BLE));

    /* Step 3: Init NimBLE host */
    ESP_ERROR_CHECK(esp_nimble_init());

    /* Step 4: Configure advertisement fields with per-slot name */
    static ble_uuid16_t s_hid_uuid16 = BLE_UUID16_INIT(0x1812);
    memset(&s_adv_fields, 0, sizeof(s_adv_fields));
    s_adv_fields.flags                 = BLE_HS_ADV_F_DISC_GEN | BLE_HS_ADV_F_BREDR_UNSUP;
    s_adv_fields.name                  = (uint8_t *)s_device_name;
    s_adv_fields.name_len              = strlen(s_device_name);
    s_adv_fields.name_is_complete      = 1;
    s_adv_fields.tx_pwr_lvl_is_present = 1;
    s_adv_fields.tx_pwr_lvl            = BLE_HS_ADV_TX_PWR_LVL_AUTO;
    s_adv_fields.uuids16               = &s_hid_uuid16;
    s_adv_fields.num_uuids16           = 1;
    s_adv_fields.uuids16_is_complete   = 1;
    s_adv_fields.appearance            = 0x03C1;
    s_adv_fields.appearance_is_present = 1;
    ble_svc_gap_device_name_set(s_device_name);
    ble_svc_gap_device_appearance_set(0x03C1);

    /* Step 5: Security parameters -- Just Works Secure Connections */
    ble_hs_cfg.sm_io_cap         = BLE_SM_IO_CAP_NO_IO;
    ble_hs_cfg.sm_bonding        = 1;
    ble_hs_cfg.sm_mitm           = 0;
    ble_hs_cfg.sm_sc             = 1;
    ble_hs_cfg.sm_our_key_dist   = BLE_SM_PAIR_KEY_DIST_ENC | BLE_SM_PAIR_KEY_DIST_ID;
    ble_hs_cfg.sm_their_key_dist = BLE_SM_PAIR_KEY_DIST_ENC | BLE_SM_PAIR_KEY_DIST_ID;

    /* Step 6: HIDD configuration and init */
    static esp_hid_raw_report_map_t s_report_maps[] = {
        {
            .data = s_hid_report_map,
            .len  = sizeof(s_hid_report_map),
        },
    };

    static esp_hid_device_config_t s_hid_config = {
        .vendor_id         = 0x16C0,
        .product_id        = 0x05DF,
        .version           = 0x0100,
        .device_name       = "",
        .manufacturer_name = "OmniHID",
        .serial_number     = "00000001",
        .report_maps       = s_report_maps,
        .report_maps_len   = 1,
    };
    s_hid_config.device_name = s_device_name;

    ESP_ERROR_CHECK(esp_hidd_dev_init(&s_hid_config, ESP_HID_TRANSPORT_BLE,
                                     hidd_event_callback, &s_hid_dev));

    /* Step 7: Init NimBLE bond storage */
    ble_store_config_init();

    /* Step 8: Chain our GATTS register callback behind HIDD's */
    s_hidd_register_cb = ble_hs_cfg.gatts_register_cb;
    ble_hs_cfg.gatts_register_cb = our_gatts_register_cb;

    /* Step 9: Register GAP event listener */
    ble_gap_event_listener_register(&s_gap_listener, our_gap_event, NULL);

    /* Step 10: Start NimBLE host task */
    ESP_ERROR_CHECK(esp_nimble_enable(nimble_host_task));

    ESP_LOGI(TAG, "BLE HID adapter initialized (single-connection, slot %u)",
             s_active_slot);

    hid_output_port_t port = {
        .send_keyboard    = ble_send_keyboard,
        .send_mouse       = ble_send_mouse,
        .on_target_switch = ble_on_target_switch,
        .ctx              = NULL,
    };
    return port;
}
