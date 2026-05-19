/*
 * ble_hid_adapter.c -- BLE HID output adapter, multi-connection.
 *
 * Wraps esp_hidd + NimBLE GAP into hid_output_port_t with support for up to
 * OMNIHID_MAX_TARGETS (4) simultaneous BLE peripheral connections.
 *
 * Connection management:
 *   - s_conn_handles[slot]: BLE connection handle for each target slot,
 *     or BLE_HS_CONN_HANDLE_NONE when slot is unoccupied.
 *   - s_peer_addrs[slot]: BT address of the device in each slot, used to
 *     reassign the same slot on reconnect.
 *   - Advertising continues after each CONNECT until all slots filled.
 *   - On DISCONNECT, the slot is freed and advertising restarts.
 *
 * Sending (targeted, not broadcast):
 *   esp_hidd_dev_input_set() uses ble_att_svr_write_local() which broadcasts
 *   to ALL subscribed connections.  For multi-target, we use
 *   ble_gatts_notify_custom(conn_handle, val_handle, om) instead, sending
 *   only to the specific target connection.
 *
 *   The keyboard (Report ID 1) and mouse (Report ID 2) characteristic
 *   val_handles are captured via a chained GATTS register callback installed
 *   after esp_hidd_dev_init().  The HIDD callback is read from ble_hs_cfg
 *   and chained so both HIDD and our adapter receive registration events.
 *
 * Connection parameters:
 *   Active target: 7.5ms interval, 0 latency, 5s timeout.
 *   Inactive targets: 100ms interval, 4 latency, 10s timeout.
 *   Updated via ble_gap_update_params() when target switches.
 *
 * Init sequence:
 *   1. Release Classic BT memory (BLE only)
 *   2. Init and enable BT controller in BLE mode
 *   3. Init NimBLE host (esp_nimble_init)
 *   4. Set GAP advertisement fields (device name, UUID 0x1812, flags)
 *   5. Set security params (Just Works SC: NO_IO, no MITM, SC=1, bonding=1)
 *   6. Init HIDD device (keyboard+mouse composite report map)
 *      -- after this, ble_hs_cfg.gatts_register_cb = nimble_gatt_svr_register_cb
 *   7. Init NimBLE bond storage
 *   8. Install chained GATTS register callback (reads HIDD's callback, chains ours)
 *   9. Register supplementary GAP event listener (for conn_handle tracking)
 *  10. Start NimBLE host task -- GATT registration fires here, our callback captures handles
 */
#include "adapters/ble_hid_adapter.h"

#include <string.h>
#include "esp_log.h"
#include "esp_err.h"
#include "nvs_flash.h"
#include "nvs.h"
#include "esp_bt.h"
#include "esp_hidd.h"
#include "esp_hid_common.h"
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

/* Maximum number of simultaneous BLE target connections */
#define BLE_MAX_SLOTS OMNIHID_MAX_TARGETS

/*
 * BLE interval units are 1.25ms.
 * Active target: 7.5ms interval (6 units).
 * Inactive targets: 100ms interval (80 units).
 */
#define BLE_CONN_ITVL_ACTIVE_MIN   6    /* 7.5ms */
#define BLE_CONN_ITVL_ACTIVE_MAX   12   /* 15ms */
#define BLE_CONN_ITVL_INACTIVE_MIN 80   /* 100ms */
#define BLE_CONN_ITVL_INACTIVE_MAX 100  /* 125ms */
#define BLE_CONN_LATENCY_ACTIVE    0
#define BLE_CONN_LATENCY_INACTIVE  4
/* Supervision timeout units are 10ms. 5s=500, 10s=1000 */
#define BLE_CONN_TIMEOUT_ACTIVE    500
#define BLE_CONN_TIMEOUT_INACTIVE  1000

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

/* ---- Module state ---- */

/* HIDD device handle -- set during ble_hid_adapter_create() */
static esp_hidd_dev_t *s_hid_dev = NULL;

/*
 * Per-slot connection tracking.
 * s_conn_handles[slot] = BLE conn_handle for target slot, or NONE if empty.
 * s_peer_addrs[slot]   = BT identity address of the device in that slot,
 *                        used to re-assign the same slot on reconnect.
 */
static uint16_t s_conn_handles[BLE_MAX_SLOTS];
static ble_addr_t s_peer_addrs[BLE_MAX_SLOTS];
static bool s_slot_active[BLE_MAX_SLOTS];

/*
 * Characteristic value handles for targeted notifications.
 * Populated in our chained GATTS register callback when characteristic
 * attributes are registered (during NimBLE host startup).
 * s_kb_val_handle:    keyboard input report characteristic (Report ID 1)
 * s_mouse_val_handle: mouse input report characteristic (Report ID 2)
 *
 * The HID report map has two Input Report characteristics (UUID 0x2A4D):
 * keyboard with Report ID 1, and mouse with Report ID 2.  The report
 * reference descriptor (UUID 0x2908) that follows each characteristic
 * encodes [report_id, report_type].  We use this to distinguish them.
 *
 * Registration order (from nimble_hidd.c create_hid_db):
 *   CHR 0x2A4D (keyboard input) → val_handle saved as candidate
 *   DSC 0x2908 → report_info = [report_type<<8 | report_id]; if report_id==1,
 *                this is the keyboard report; record the pending candidate handle
 *   CHR 0x2A4D (mouse input) → new candidate
 *   DSC 0x2908 → if report_id==2, record as mouse handle
 */
static uint16_t s_kb_val_handle          = 0;
static uint16_t s_mouse_val_handle       = 0;
static uint16_t s_pending_rpt_val_handle = 0; /* last Report char val_handle seen */

/*
 * Chained GATTS register callback.
 * After esp_hidd_dev_init sets ble_hs_cfg.gatts_register_cb to HIDD's internal
 * callback, we read it, then install our own.  Our wrapper calls HIDD's callback
 * first so HIDD gets its attribute handles, then we process the same events to
 * capture the keyboard and mouse report val_handles.
 */
static ble_gatt_register_fn *s_hidd_register_cb = NULL;

/* GAP advertisement fields (set once in ble_hid_adapter_create, used in adv_start) */
static struct ble_hs_adv_fields s_adv_fields;

/* GAP event listener registered alongside nimble_hidd's listener */
static struct ble_gap_event_listener s_gap_listener;

/* -------------------------------------------------------------------------
 * count_connected -- count occupied slots.
 * ------------------------------------------------------------------------- */
static int count_connected(void)
{
    int n = 0;
    for (int i = 0; i < BLE_MAX_SLOTS; i++) {
        if (s_conn_handles[i] != BLE_HS_CONN_HANDLE_NONE) {
            n++;
        }
    }
    return n;
}

/* -------------------------------------------------------------------------
 * find_slot_by_addr -- returns slot index for a known peer address, or -1.
 * ------------------------------------------------------------------------- */
static int find_slot_by_addr(const ble_addr_t *addr)
{
    for (int i = 0; i < BLE_MAX_SLOTS; i++) {
        /* Check all slots including ones that have disconnected (peer addr retained) */
        if (memcmp(s_peer_addrs[i].val, addr->val, 6) == 0 &&
            s_peer_addrs[i].type == addr->type) {
            return i;
        }
    }
    return -1;
}

/* -------------------------------------------------------------------------
 * find_empty_slot -- returns first slot with no connection and no reserved
 * peer address, or -1 if all slots are in use.
 * ------------------------------------------------------------------------- */
static int find_empty_slot(void)
{
    static const uint8_t zero_addr[6] = {0};
    for (int i = 0; i < BLE_MAX_SLOTS; i++) {
        if (memcmp(s_peer_addrs[i].val, zero_addr, 6) == 0) {
            return i;
        }
    }
    return -1;
}

/* -------------------------------------------------------------------------
 * find_slot_by_conn -- returns slot index for a given conn_handle, or -1.
 * ------------------------------------------------------------------------- */
static int find_slot_by_conn(uint16_t conn_handle)
{
    for (int i = 0; i < BLE_MAX_SLOTS; i++) {
        if (s_conn_handles[i] == conn_handle) {
            return i;
        }
    }
    return -1;
}

#define NVS_NAMESPACE "omnihid"
#define NVS_KEY_SLOTS "slot_map"

static int store_status_cb(struct ble_store_status_event *event, void *arg)
{
    (void)arg;
    if (event->event_code == BLE_STORE_EVENT_OVERFLOW) {
        /* Delete bonds for the oldest DISCONNECTED peer only.
         * Never unpair a connected peer — that kills the connection. */
        int num_peers;
        ble_addr_t peers[MYNEWT_VAL(BLE_STORE_MAX_BONDS)];
        ble_store_util_bonded_peers(peers, &num_peers,
                                    MYNEWT_VAL(BLE_STORE_MAX_BONDS));
        for (int i = 0; i < num_peers; i++) {
            if (find_slot_by_addr(&peers[i]) < 0 ||
                s_conn_handles[find_slot_by_addr(&peers[i])] == BLE_HS_CONN_HANDLE_NONE) {
                ble_store_util_delete_peer(&peers[i]);
                return 0;
            }
        }
        return BLE_HS_ESTORE_CAP;
    }
    return 0;
}

static void save_slot_map(void)
{
    nvs_handle_t h;
    if (nvs_open(NVS_NAMESPACE, NVS_READWRITE, &h) == ESP_OK) {
        nvs_set_blob(h, NVS_KEY_SLOTS, s_peer_addrs, sizeof(s_peer_addrs));
        nvs_commit(h);
        nvs_close(h);
    }
}

static void load_slot_map(void)
{
    nvs_handle_t h;
    if (nvs_open(NVS_NAMESPACE, NVS_READONLY, &h) == ESP_OK) {
        size_t len = sizeof(s_peer_addrs);
        if (nvs_get_blob(h, NVS_KEY_SLOTS, s_peer_addrs, &len) != ESP_OK) {
            memset(s_peer_addrs, 0, sizeof(s_peer_addrs));
        }
        nvs_close(h);
    }
}

/* -------------------------------------------------------------------------
 * start_advertising -- begin undirected connectable advertising.
 * Called from HIDD START event and after each DISCONNECT when slots remain.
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
    if (rc != 0 && rc != BLE_HS_EALREADY) {
        ESP_LOGE(TAG, "ble_gap_adv_start failed: %d", rc);
        return;
    }

    ESP_LOGI(TAG, "advertising started (slots %d/%d filled)",
             count_connected(), BLE_MAX_SLOTS);
}

/* -------------------------------------------------------------------------
 * our_gatts_register_cb -- chained GATTS attribute register callback.
 *
 * Called by NimBLE for every GATT service/characteristic/descriptor that is
 * registered.  We chain to HIDD's original callback first (so HIDD gets its
 * handles), then inspect events to capture keyboard and mouse val_handles.
 *
 * Detection logic:
 *   CHR event with UUID 0x2A4D (HID Report) → save val_handle as candidate.
 *   CHR event with any other UUID → clear candidate (new characteristic started).
 *   DSC event with UUID 0x2908 (Report Reference) → read report_info:
 *     low byte = report_id, high byte = report_type.
 *     Input (type=0x01) + id=1 → keyboard; id=2 → mouse.
 *     After match, clear candidate.
 *   DSC event with UUID 0x2902 (CCCD) or other → preserve candidate.
 *     Rationale: NimBLE auto-inserts the CCCD descriptor before the
 *     application-defined descriptors (Report Reference comes after CCCD).
 *     We must not clear the candidate when we see the CCCD.
 * ------------------------------------------------------------------------- */
static void our_gatts_register_cb(struct ble_gatt_register_ctxt *ctxt, void *arg)
{
    /* Always chain to HIDD's callback first so it gets its attribute handles */
    if (s_hidd_register_cb != NULL) {
        s_hidd_register_cb(ctxt, arg);
    }

    uint16_t uuid16;

    switch (ctxt->op) {
    case BLE_GATT_REGISTER_OP_CHR:
        uuid16 = ble_uuid_u16(ctxt->chr.chr_def->uuid);
        if (uuid16 == 0x2A4D) {
            /* HID Report characteristic -- save val_handle as candidate */
            s_pending_rpt_val_handle = ctxt->chr.val_handle;
        } else {
            /* A non-report characteristic started -- clear candidate */
            s_pending_rpt_val_handle = 0;
        }
        break;

    case BLE_GATT_REGISTER_OP_DSC:
        uuid16 = ble_uuid_u16(ctxt->dsc.dsc_def->uuid);
        if (uuid16 == 0x2908 && s_pending_rpt_val_handle != 0) {
            /* Report Reference descriptor: [report_id (low), report_type (high)]
             * Format from ble_svc_hid.c line 462:
             *   rpt_ref_val = (0xFF & report_id) | ((0xFF & report_type) << 8) */
            struct os_mbuf *om;
            int rc = ble_att_svr_read_local(ctxt->dsc.handle, &om);
            if (rc == 0 && om != NULL) {
                uint16_t report_info = 0;
                ble_hs_mbuf_to_flat(om, &report_info, sizeof(report_info), NULL);
                os_mbuf_free_chain(om);

                uint8_t report_id   = (uint8_t)(report_info & 0xFF);
                uint8_t report_type = (uint8_t)((report_info >> 8) & 0xFF);

                /* report_type 0x01 = ESP_HID_REPORT_TYPE_INPUT */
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
                /* Clear candidate: this report characteristic is resolved */
                s_pending_rpt_val_handle = 0;
            }
        }
        /* For CCCD (0x2902) and other descriptors: do NOT clear candidate.
         * The CCCD is auto-inserted before the Report Reference, so we must
         * leave the candidate in place for the 0x2908 event that follows. */
        break;

    default:
        break;
    }
}

/* -------------------------------------------------------------------------
 * apply_conn_params -- apply active or inactive connection parameters to a
 * single slot's connection handle.
 * ------------------------------------------------------------------------- */
static void apply_conn_params(uint16_t conn_handle, bool active)
{
    struct ble_gap_upd_params params;
    int rc;

    memset(&params, 0, sizeof(params));
    if (active) {
        params.itvl_min            = BLE_CONN_ITVL_ACTIVE_MIN;
        params.itvl_max            = BLE_CONN_ITVL_ACTIVE_MAX;
        params.latency             = BLE_CONN_LATENCY_ACTIVE;
        params.supervision_timeout = BLE_CONN_TIMEOUT_ACTIVE;
    } else {
        params.itvl_min            = BLE_CONN_ITVL_INACTIVE_MIN;
        params.itvl_max            = BLE_CONN_ITVL_INACTIVE_MAX;
        params.latency             = BLE_CONN_LATENCY_INACTIVE;
        params.supervision_timeout = BLE_CONN_TIMEOUT_INACTIVE;
    }
    params.min_ce_len = 0;
    params.max_ce_len = 0;

    rc = ble_gap_update_params(conn_handle, &params);
    if (rc != 0) {
        /* Not fatal -- host may reject if parameters unchanged or negotiation in flight */
        ESP_LOGW(TAG, "ble_gap_update_params conn=%u active=%d rc=%d",
                 conn_handle, (int)active, rc);
    }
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
        ESP_LOGI(TAG, "HIDD started (kb_handle=%u mouse_handle=%u), "
                 "starting advertising",
                 s_kb_val_handle, s_mouse_val_handle);
        start_advertising();
        break;

    case ESP_HIDD_CONNECT_EVENT:
        /* Connection tracking is handled in our GAP listener (s_gap_listener),
         * which fires before this HIDD event. */
        ESP_LOGI(TAG, "HIDD CONNECT (slots: %d/%d)", count_connected(), BLE_MAX_SLOTS);
        break;

    case ESP_HIDD_DISCONNECT_EVENT:
        /* Slot cleanup and advertising restart are handled in the GAP listener. */
        ESP_LOGI(TAG, "HIDD DISCONNECT reason=%d (slots: %d/%d)",
                 param->disconnect.reason, count_connected(), BLE_MAX_SLOTS);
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
 * our_gap_event -- supplementary GAP event listener for connection tracking.
 *
 * NimBLE supports multiple listeners via ble_gap_event_listener_register().
 * nimble_hidd already registers one; this second listener captures conn_handles
 * that are not exposed through the HIDD event data.
 * ------------------------------------------------------------------------- */
static int our_gap_event(struct ble_gap_event *event, void *arg)
{
    struct ble_gap_conn_desc desc;
    int rc;
    int slot;

    switch (event->type) {
    case BLE_GAP_EVENT_CONNECT:
        if (event->connect.status != 0) {
            /* Connection attempt failed -- restart advertising if slots remain */
            ESP_LOGW(TAG, "connection attempt failed, status=%d",
                     event->connect.status);
            if (count_connected() < BLE_MAX_SLOTS) {
                start_advertising();
            }
            break;
        }

        rc = ble_gap_conn_find(event->connect.conn_handle, &desc);
        if (rc != 0) {
            ESP_LOGE(TAG, "GAP CONNECT: ble_gap_conn_find failed rc=%d", rc);
            break;
        }

        /* Check if we already know this peer address (reconnecting device) */
        slot = find_slot_by_addr(&desc.peer_id_addr);
        if (slot < 0) {
            /* New device: assign to next free slot */
            slot = find_empty_slot();
        }

        if (slot < 0) {
            /* No free slots -- guard against advertising race. Disconnect newcomer. */
            ESP_LOGW(TAG, "GAP CONNECT: no free slots, disconnecting conn=%u",
                     event->connect.conn_handle);
            ble_gap_terminate(event->connect.conn_handle, BLE_ERR_CONN_LIMIT);
            break;
        }

        s_conn_handles[slot] = event->connect.conn_handle;
        memcpy(&s_peer_addrs[slot], &desc.peer_id_addr, sizeof(ble_addr_t));
        save_slot_map();

        ESP_LOGI(TAG, "GAP CONNECT: conn=%u -> slot %d "
                 "(addr %02x:%02x:%02x:%02x:%02x:%02x type=%d)",
                 event->connect.conn_handle, slot,
                 desc.peer_id_addr.val[5], desc.peer_id_addr.val[4],
                 desc.peer_id_addr.val[3], desc.peer_id_addr.val[2],
                 desc.peer_id_addr.val[1], desc.peer_id_addr.val[0],
                 desc.peer_id_addr.type);

        /* Active target gets low-latency; others get power-saving params
         * to reduce radio contention */
        bool is_active = (slot == target_switcher_get_active());
        s_slot_active[slot] = is_active;
        apply_conn_params(event->connect.conn_handle, is_active);

        /* Initiate security so macOS can read the encrypted HID service */
        rc = ble_gap_security_initiate(event->connect.conn_handle);
        if (rc != 0) {
            ESP_LOGW(TAG, "security_initiate failed rc=%d", rc);
        }

        /* Continue advertising if more slots remain */
        if (count_connected() < BLE_MAX_SLOTS) {
            start_advertising();
        } else {
            ESP_LOGI(TAG, "all %d slots filled, advertising stopped", BLE_MAX_SLOTS);
        }
        break;

    case BLE_GAP_EVENT_ENC_CHANGE:
        ESP_LOGI(TAG, "GAP ENC_CHANGE: conn=%u status=%d",
                 event->enc_change.conn_handle, event->enc_change.status);
        if (event->enc_change.status != 0) {
            ESP_LOGE(TAG, "encryption failed -- disconnecting");
            ble_gap_terminate(event->enc_change.conn_handle,
                              BLE_ERR_REM_USER_CONN_TERM);
        }
        if (count_connected() < BLE_MAX_SLOTS) {
            start_advertising();
        }
        break;

    case BLE_GAP_EVENT_REPEAT_PAIRING:
        /* Delete old bond and allow re-pairing */
        rc = ble_gap_conn_find(event->repeat_pairing.conn_handle, &desc);
        if (rc == 0) {
            ble_store_util_delete_peer(&desc.peer_id_addr);
        }
        return BLE_GAP_REPEAT_PAIRING_RETRY;

    case BLE_GAP_EVENT_DISCONNECT:
        slot = find_slot_by_conn(event->disconnect.conn.conn_handle);
        if (slot >= 0) {
            ESP_LOGI(TAG, "GAP DISCONNECT: conn=%u slot=%d reason=%d",
                     event->disconnect.conn.conn_handle, slot,
                     event->disconnect.reason);
            s_conn_handles[slot] = BLE_HS_CONN_HANDLE_NONE;
            /* Retain peer address so the device reconnects to the same slot */
        }

        /* Restart advertising so the freed slot can be refilled */
        if (count_connected() < BLE_MAX_SLOTS) {
            start_advertising();
        }
        break;

    default:
        break;
    }

    return 0;
}

/* -------------------------------------------------------------------------
 * NimBLE host task -- runs nimble_port_run() until nimble_port_stop().
 * ------------------------------------------------------------------------- */
static void nimble_host_task(void *param)
{
    ESP_LOGI(TAG, "NimBLE host task started");
    nimble_port_run();
    nimble_port_freertos_deinit();
}

/* -------------------------------------------------------------------------
 * ble_send_keyboard -- send a keyboard report to the given target slot.
 *
 * Uses ble_gatts_notify_custom() to send to ONE specific connection,
 * not all subscribers (which ble_att_svr_write_local() would do).
 * ------------------------------------------------------------------------- */
static int ble_send_keyboard(uint8_t target, const hid_keyboard_report_t *report,
                             void *ctx)
{
    (void)ctx;

    if (target >= BLE_MAX_SLOTS) {
        return 0;
    }

    uint16_t conn_handle = s_conn_handles[target];
    if (conn_handle == BLE_HS_CONN_HANDLE_NONE || s_kb_val_handle == 0) {
        /* Target not connected or handle not resolved -- drop silently */
        return 0;
    }

    struct os_mbuf *om = ble_hs_mbuf_from_flat((const void *)report,
                                                sizeof(hid_keyboard_report_t));
    if (om == NULL) {
        ESP_LOGE(TAG, "send_keyboard: mbuf alloc failed");
        return -1;
    }

    /* om is consumed (freed) by the NimBLE stack after the call */
    int rc = ble_gatts_notify_custom(conn_handle, s_kb_val_handle, om);
    if (rc != 0) {
        ESP_LOGE(TAG, "send_keyboard notify failed: conn=%u rc=%d", conn_handle, rc);
        return -1;
    }
    return 0;
}

/* -------------------------------------------------------------------------
 * ble_send_mouse -- send a mouse report to the given target slot.
 * ------------------------------------------------------------------------- */
static int ble_send_mouse(uint8_t target, const hid_mouse_report_t *report,
                          void *ctx)
{
    (void)ctx;

    if (target >= BLE_MAX_SLOTS) {
        return 0;
    }

    uint16_t conn_handle = s_conn_handles[target];
    if (conn_handle == BLE_HS_CONN_HANDLE_NONE || s_mouse_val_handle == 0) {
        return 0;
    }

    struct os_mbuf *om = ble_hs_mbuf_from_flat((const void *)report,
                                                sizeof(hid_mouse_report_t));
    if (om == NULL) {
        ESP_LOGE(TAG, "send_mouse: mbuf alloc failed");
        return -1;
    }

    int rc = ble_gatts_notify_custom(conn_handle, s_mouse_val_handle, om);
    if (rc != 0) {
        ESP_LOGE(TAG, "send_mouse notify failed: conn=%u rc=%d", conn_handle, rc);
        return -1;
    }
    return 0;
}

/* -------------------------------------------------------------------------
 * ble_on_target_switch -- update connection parameters on target change.
 *
 * Called by the bridge after zero-reports have been sent to old_target.
 * Promotes new_target to low-latency parameters; demotes old_target to
 * power-saving parameters.  Logs the switch for DW-6.5.
 * ------------------------------------------------------------------------- */
static void ble_on_target_switch(uint8_t old_target, uint8_t new_target, void *ctx)
{
    (void)ctx;
    ESP_LOGI(TAG, "target switch: %u -> %u", old_target, new_target);

    if (old_target < BLE_MAX_SLOTS && s_slot_active[old_target] &&
        s_conn_handles[old_target] != BLE_HS_CONN_HANDLE_NONE) {
        s_slot_active[old_target] = false;
        apply_conn_params(s_conn_handles[old_target], false);
    }

    if (new_target < BLE_MAX_SLOTS && !s_slot_active[new_target] &&
        s_conn_handles[new_target] != BLE_HS_CONN_HANDLE_NONE) {
        s_slot_active[new_target] = true;
        apply_conn_params(s_conn_handles[new_target], true);
    }
}

/* -------------------------------------------------------------------------
 * ble_hid_adapter_create -- initialize BLE HID and return a filled output port.
 * ------------------------------------------------------------------------- */
hid_output_port_t ble_hid_adapter_create(void)
{
    for (int i = 0; i < BLE_MAX_SLOTS; i++) {
        s_conn_handles[i] = BLE_HS_CONN_HANDLE_NONE;
    }
    load_slot_map();

    /* Step 1: Release Classic BT memory -- this is a BLE-only device */
    ESP_ERROR_CHECK(esp_bt_controller_mem_release(ESP_BT_MODE_CLASSIC_BT));

    /* Step 2: Init and enable BT controller in BLE mode */
    esp_bt_controller_config_t bt_cfg = BT_CONTROLLER_INIT_CONFIG_DEFAULT();
    ESP_ERROR_CHECK(esp_bt_controller_init(&bt_cfg));
    ESP_ERROR_CHECK(esp_bt_controller_enable(ESP_BT_MODE_BLE));

    /* Step 3: Init NimBLE host */
    ESP_ERROR_CHECK(esp_nimble_init());

    /* Step 4: Configure advertisement fields */
    static ble_uuid16_t s_hid_uuid16 = BLE_UUID16_INIT(0x1812);
    memset(&s_adv_fields, 0, sizeof(s_adv_fields));
    s_adv_fields.flags                 = BLE_HS_ADV_F_DISC_GEN | BLE_HS_ADV_F_BREDR_UNSUP;
    s_adv_fields.name                  = (uint8_t *)"OmniHID";
    s_adv_fields.name_len              = 7;
    s_adv_fields.name_is_complete      = 1;
    s_adv_fields.tx_pwr_lvl_is_present = 1;
    s_adv_fields.tx_pwr_lvl            = BLE_HS_ADV_TX_PWR_LVL_AUTO;
    s_adv_fields.uuids16               = &s_hid_uuid16;
    s_adv_fields.num_uuids16           = 1;
    s_adv_fields.uuids16_is_complete   = 1;
    s_adv_fields.appearance            = 0x03C1;
    s_adv_fields.appearance_is_present = 1;
    ble_svc_gap_device_name_set("OmniHID");
    ble_svc_gap_device_appearance_set(0x03C1);

    /* Step 5: Security parameters -- Just Works Secure Connections */
    ble_hs_cfg.sm_io_cap         = BLE_SM_IO_CAP_NO_IO;
    ble_hs_cfg.sm_bonding        = 1;
    ble_hs_cfg.sm_mitm           = 0;
    ble_hs_cfg.sm_sc             = 1;
    ble_hs_cfg.sm_our_key_dist   = BLE_SM_PAIR_KEY_DIST_ENC | BLE_SM_PAIR_KEY_DIST_ID;
    ble_hs_cfg.sm_their_key_dist = BLE_SM_PAIR_KEY_DIST_ENC | BLE_SM_PAIR_KEY_DIST_ID;

    /* Step 6: HIDD configuration and init.
     * After this call, ble_hs_cfg.gatts_register_cb = nimble_gatt_svr_register_cb.
     * We capture and chain it in step 8. */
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
        .device_name       = "OmniHID",
        .manufacturer_name = "OmniHID",
        .serial_number     = "00000001",
        .report_maps       = s_report_maps,
        .report_maps_len   = 1,
    };

    ESP_ERROR_CHECK(esp_hidd_dev_init(&s_hid_config, ESP_HID_TRANSPORT_BLE,
                                     hidd_event_callback, &s_hid_dev));

    /* Step 7: Init NimBLE bond storage */
    ble_store_config_init();
    ble_hs_cfg.store_status_cb = store_status_cb;

    /* Step 8: Chain our GATTS register callback behind HIDD's.
     * esp_hidd_dev_init set ble_hs_cfg.gatts_register_cb to HIDD's internal
     * callback.  We read it, then install our wrapper which calls HIDD's first,
     * then ours.  GATT registration fires when the NimBLE host task runs
     * (after esp_nimble_enable), so both callbacks see all attribute events. */
    s_hidd_register_cb = ble_hs_cfg.gatts_register_cb;
    ble_hs_cfg.gatts_register_cb = our_gatts_register_cb;

    /* Step 9: Register supplementary GAP event listener.
     * NimBLE supports multiple listeners in a linked list -- ours runs
     * alongside nimble_hidd's listener. */
    ble_gap_event_listener_register(&s_gap_listener, our_gap_event, NULL);

    /* Step 10: Start NimBLE host task.
     * GATT registration and HIDD_START fire when the host task runs. */
    ESP_ERROR_CHECK(esp_nimble_enable(nimble_host_task));

    ESP_LOGI(TAG, "BLE HID adapter initialized (multi-connection, %d slots)",
             BLE_MAX_SLOTS);

    hid_output_port_t port = {
        .send_keyboard    = ble_send_keyboard,
        .send_mouse       = ble_send_mouse,
        .on_target_switch = ble_on_target_switch,
        .ctx              = NULL,
    };
    return port;
}
