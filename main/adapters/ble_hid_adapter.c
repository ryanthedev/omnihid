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
#include "esp_timer.h"
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"
#include "freertos/semphr.h"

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
#include "core/diag.h"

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
 * Mouse output: rate-matching the USB mouse to the BLE link.
 *
 * The mouse reports at ~118Hz (one every ~8.5ms) but a BLE connection only
 * transmits once per connection interval -- typically 15ms, so roughly 66
 * opportunities a second. Notifying per input report queued packets faster
 * than the radio drained them, the msys pool ran dry, and ble_hs_mbuf_from_flat
 * started returning NULL: a hardware capture logged 2697 'mbuf alloc failed'
 * in 120 seconds, each one a discarded piece of the user's hand movement.
 * Motion arriving with holes punched in it is what the cursor jumping was.
 *
 * So movement is ACCUMULATED here and flushed at most once per connection
 * interval, combining however many input reports landed in between. Nothing is
 * dropped; it is merged. Two consequences follow:
 *
 *   - The wire format is 8-bit (see s_hid_report_map), so a flush can only
 *     carry +-127 per axis. Whatever exceeds that stays in the accumulator and
 *     goes out on the next interval, which is why fast flicks land over a few
 *     transmissions rather than being truncated.
 *   - Button changes must not wait for the rate gate -- a click delayed by an
 *     interval is a click that feels broken -- so they flush immediately.
 *
 * A periodic timer drains whatever is left when the hand stops, because the
 * mouse goes silent then and no further input report would arrive to push it.
 * ------------------------------------------------------------------------- */
#define MOUSE_WIRE_MAX      127   /* descriptor logical max (0x25 0x7F) */
#define MOUSE_PEND_MAX      (MOUSE_WIRE_MAX * 4)  /* cap on banked motion */

/*
 * The wheel is paced, not summed. Coalescing is right for the pointer -- two
 * 5-pixel moves and one 10-pixel move put the cursor in the same place -- but
 * a scroll tick is a discrete notch, and hosts apply scroll acceleration to
 * the magnitude of a single event non-linearly. Measured on hardware
 * (2026-08-22): detents arrive every 4-8ms while the link only has a slot
 * every 15ms, so 2-3 ticks were merging into one packet routinely, landing as
 * wheel=-2 and wheel=-3. That is what makes scrolling feel lumpy, and what
 * lets a brief radio stall arrive as a jump.
 *
 * So at most one notch leaves per packet and the rest stays banked. This is
 * lossless -- the remainder goes out on the next interval -- and there is room
 * for it: ~41 ticks/sec generated against ~66 packets/sec at a 15ms interval.
 */
#define MOUSE_WHEEL_WIRE_MAX  1

/*
 * Cap on banked scroll. Deliberately small, and unlike the pointer it DROPS
 * rather than carries once full: scroll delivered seconds late is not the same
 * scroll, it is a jump. Sized to ride out a brief stall (~100ms at the
 * measured tick rate) and nothing longer.
 */
#define MOUSE_WHEEL_PEND_MAX  6
#define MOUSE_FLUSH_MS      8     /* drain timer period */
#define MOUSE_ITVL_MS_DFLT  15    /* assumed interval until the link reports one */

/* 4-byte BLE mouse report -- must match the descriptor byte-for-byte. */
typedef struct {
    uint8_t buttons;
    int8_t  x;
    int8_t  y;
    int8_t  wheel;
} __attribute__((packed)) ble_mouse_wire_t;

static int32_t  s_pend_x       = 0;   /* motion accepted but not yet transmitted */
static int32_t  s_pend_y       = 0;
static int32_t  s_pend_wheel   = 0;
static uint8_t  s_pend_buttons = 0;
static uint8_t  s_sent_buttons = 0;   /* button state the peer last saw */
static uint32_t s_last_tx_ms   = 0;
static uint16_t s_conn_itvl_ms = MOUSE_ITVL_MS_DFLT;
static esp_timer_handle_t s_mouse_flush_timer = NULL;

/* The accumulator is touched from two tasks -- the USB HID callback feeding it
 * and the drain timer emptying it -- so every access is serialised. */
static SemaphoreHandle_t s_mouse_lock = NULL;

static inline int32_t clamp_i32(int32_t v, int32_t lim)
{
    if (v >  lim) return  lim;
    if (v < -lim) return -lim;
    return v;
}

static void mouse_pending_reset(void)
{
    s_pend_x = s_pend_y = s_pend_wheel = 0;
}

/* Transmit one combined report if the link is ready for another one.
 * force: bypass the rate gate (button change -- must not be delayed).
 * Caller must hold s_mouse_lock. */
static void mouse_flush_locked(bool force)
{
    if (s_conn_handle == BLE_HS_CONN_HANDLE_NONE || s_mouse_val_handle == 0) {
        return;
    }

    bool buttons_changed = (s_pend_buttons != s_sent_buttons);
    if (s_pend_x == 0 && s_pend_y == 0 && s_pend_wheel == 0 && !buttons_changed) {
        return;
    }

    uint32_t now = (uint32_t)(esp_timer_get_time() / 1000);
    bool never_sent = (s_last_tx_ms == 0);
    if (!force && !buttons_changed && !never_sent &&
        (now - s_last_tx_ms) < s_conn_itvl_ms) {
        return;   /* radio has no slot yet -- keep accumulating */
    }

    ble_mouse_wire_t wire = {
        .buttons = s_pend_buttons,
        .x       = (int8_t)clamp_i32(s_pend_x, MOUSE_WIRE_MAX),
        .y       = (int8_t)clamp_i32(s_pend_y, MOUSE_WIRE_MAX),
        .wheel   = (int8_t)clamp_i32(s_pend_wheel, MOUSE_WHEEL_WIRE_MAX),
    };

    /* Never-instrumented path (flagged as the prime suspect in the 2026-07-23
     * notes and still unmeasured). A scroll tick is a discrete event, but
     * coalescing SUMS them, so a radio stall makes several ticks leave as one
     * packet carrying a magnitude. Hosts apply scroll acceleration to that
     * magnitude non-linearly, so a merged wheel is not "the same scroll,
     * later" -- it can land as a page jump. Log every merge, with how long the
     * link went without a slot, before deciding whether to stop doing it. */
    /* Tripwire: with pacing in place this must never fire. If it does, the
     * clamp above was bypassed and lumpy scrolling is back. */
    if ((wire.wheel > MOUSE_WHEEL_WIRE_MAX || wire.wheel < -MOUSE_WHEEL_WIRE_MAX)
        && diag_enabled()) {
        ESP_LOGW(TAG, "scroll: merged wheel=%d (pend=%ld, %lums since tx, "
                      "itvl=%ums)",
                 (int)wire.wheel, (long)s_pend_wheel,
                 (unsigned long)(now - s_last_tx_ms),
                 (unsigned)s_conn_itvl_ms);
    }

    struct os_mbuf *om = ble_hs_mbuf_from_flat(&wire, sizeof(wire));
    if (om == NULL) {
        /* Pool still dry -- hold the motion and try again next tick rather
         * than discarding it. */
        ESP_LOGW(TAG, "send_mouse: mbuf alloc failed, deferring");
        return;
    }

    int rc = ble_gatts_notify_custom(s_conn_handle, s_mouse_val_handle, om);
    if (rc != 0) {
        os_mbuf_free_chain(om);
        ESP_LOGW(TAG, "send_mouse notify failed: rc=%d, deferring", rc);
        return;
    }

    /* Committed: subtract exactly what went out, keep the remainder. */
    s_pend_x     -= wire.x;
    s_pend_y     -= wire.y;
    s_pend_wheel -= wire.wheel;
    s_sent_buttons = wire.buttons;
    /* 0 means "never sent", so nudge it -- otherwise a transmission in the
     * first millisecond after boot would leave the rate gate wide open. */
    s_last_tx_ms   = (now == 0) ? 1 : now;
}

/* Timer callback: drain the tail of a movement once input reports stop. */
static void mouse_flush_timer_cb(void *arg)
{
    (void)arg;
    if (s_mouse_lock == NULL || xSemaphoreTake(s_mouse_lock, 0) != pdTRUE) {
        return;   /* producer holds it -- it will flush anyway */
    }
    mouse_flush_locked(false);
    xSemaphoreGive(s_mouse_lock);
}

/* -------------------------------------------------------------------------
 * ble_send_mouse -- accept a movement event from the bridge.
 *
 * Never transmits more than one packet itself; it merges into the accumulator
 * and lets mouse_flush() decide whether the link is ready.
 * ------------------------------------------------------------------------- */
static int ble_send_mouse(uint8_t target, const hid_mouse_report_t *report,
                          void *ctx)
{
    (void)target;
    (void)ctx;

    if (s_conn_handle == BLE_HS_CONN_HANDLE_NONE || s_mouse_val_handle == 0) {
        return 0;
    }

    if (s_mouse_lock == NULL) {
        return 0;
    }
    xSemaphoreTake(s_mouse_lock, portMAX_DELAY);

    /* A zero report with zero buttons is the bridge releasing the old target
     * on a switch -- it must land as an actual packet, not merge into nothing. */
    bool is_release = (report->x == 0 && report->y == 0 && report->wheel == 0 &&
                       report->buttons == 0 && s_sent_buttons != 0);

    s_pend_x       = clamp_i32(s_pend_x + report->x, MOUSE_PEND_MAX);
    s_pend_y       = clamp_i32(s_pend_y + report->y, MOUSE_PEND_MAX);
    s_pend_wheel   = clamp_i32(s_pend_wheel + report->wheel, MOUSE_WHEEL_PEND_MAX);
    s_pend_buttons = report->buttons;

    mouse_flush_locked(is_release);

    xSemaphoreGive(s_mouse_lock);
    return 0;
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

        /* The peer picks the connection interval, and it is the rate the mouse
         * output must match. desc.conn_itvl is in 1.25ms units. */
        s_conn_itvl_ms = (uint16_t)((desc.conn_itvl * 125) / 100);
        if (s_conn_itvl_ms == 0) {
            s_conn_itvl_ms = MOUSE_ITVL_MS_DFLT;
        }
        mouse_pending_reset();
        s_sent_buttons = 0;
        ESP_LOGI(TAG, "conn interval %ums -> mouse flush rate", s_conn_itvl_ms);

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

    case BLE_GAP_EVENT_CONN_UPDATE:
        /* The peer can renegotiate mid-session; the flush rate follows it. */
        if (ble_gap_conn_find(event->conn_update.conn_handle, &desc) == 0) {
            uint16_t itvl_ms = (uint16_t)((desc.conn_itvl * 125) / 100);
            if (itvl_ms > 0) {
                s_conn_itvl_ms = itvl_ms;
            }
            ESP_LOGI(TAG, "GAP CONN_UPDATE: interval now %ums", s_conn_itvl_ms);
        }
        break;

    case BLE_GAP_EVENT_ENC_CHANGE:
        ESP_LOGI(TAG, "GAP ENC_CHANGE: conn=%u status=%d",
                 event->enc_change.conn_handle, event->enc_change.status);
        if (event->enc_change.status != 0) {
            ESP_LOGE(TAG, "encryption failed — disconnecting");
            ble_gap_terminate(event->enc_change.conn_handle,
                              BLE_ERR_REM_USER_CONN_TERM);
            break;
        }
        /* Encryption is up, so NimBLE has this peer's keys in its own
         * 'nimble_bond' namespace. That namespace is scratch: every boot
         * erases it and repopulates it from 'ble_bond_<slot>'. Copying out
         * only on an orderly LAlt+n switch was not enough -- a pairing formed
         * here did not survive a power cycle, a crash or a reflash, and the
         * failure is silent and permanent: the peer keeps the key it agreed
         * to while the board reverts to an older one, so it advertises, the
         * peer sees it, and neither can complete a connection ever again.
         * Persist on every successful encryption instead.
         *
         * This costs a handful of NVS writes per connection rather than per
         * pairing. That is deliberate: NimBLE gives no clean "this was a new
         * bond" signal here, and a redundant copy is cheap next to losing a
         * pairing. It runs on the NimBLE host task, which ble_store_config
         * already uses for its own NVS writes. */
        nvs_bond_manager_save_bonds(s_active_slot);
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
            /* Banked motion belongs to a link that no longer exists. */
            mouse_pending_reset();
            s_sent_buttons = 0;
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

    /* Step 11: Start the mouse drain timer. Input reports stop arriving the
     * moment the hand stops, so without a tick the last accumulated movement
     * would sit unsent until the next time the mouse moves. */
    s_mouse_lock = xSemaphoreCreateMutex();
    ESP_ERROR_CHECK(s_mouse_lock != NULL ? ESP_OK : ESP_ERR_NO_MEM);

    const esp_timer_create_args_t flush_args = {
        .callback = mouse_flush_timer_cb,
        .name     = "mouse_flush",
    };
    ESP_ERROR_CHECK(esp_timer_create(&flush_args, &s_mouse_flush_timer));
    ESP_ERROR_CHECK(esp_timer_start_periodic(s_mouse_flush_timer,
                                             MOUSE_FLUSH_MS * 1000));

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
