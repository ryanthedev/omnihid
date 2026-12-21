/*
 * ble_hid_adapter.c -- BLE HID output adapter, single-connection switching.
 *
 * Implements the KoStard pattern: one BLE connection at a time, with per-slot
 * MAC addresses and NVS bond backups. The switch worker restarts only BLE.
 * USB Host stays up and can queue a newer slot throughout the switch.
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
#include <stdatomic.h>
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
#include "services/dis/ble_svc_dis.h"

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

/* Single connection handle — only one BLE peer at a time. Written on the
 * NimBLE host task (GAP events), read from the USB HID task and the mouse
 * drain timer, so every read must go to memory. */
static _Atomic uint16_t s_conn_handle = BLE_HS_CONN_HANDLE_NONE;

/* USB publishes the latest request. Only the worker changes the active
 * identity after boot. Notifications are wakeups, never a queue of slots. */
static _Atomic uint8_t s_active_slot;
static _Atomic uint8_t s_pending_slot;
static atomic_bool s_switching;
static atomic_bool s_rebooting;
static atomic_bool s_starting;
static TaskHandle_t s_switch_task;
static SemaphoreHandle_t s_host_exited_sem;
static SemaphoreHandle_t s_disc_sem;
static SemaphoreHandle_t s_ready_sem;
static SemaphoreHandle_t s_lifecycle_lock;
static SemaphoreHandle_t s_gap_lock;
static SemaphoreHandle_t s_adv_lock;

static ble_ready_cb_t s_ready_cb;
static void *s_ready_ctx;

void ble_hid_adapter_set_ready_cb(ble_ready_cb_t cb, void *ctx)
{
    s_ready_cb = cb;
    s_ready_ctx = ctx;
}

static bool quiescing(void)
{
    return s_switching || s_rebooting;
}

/* Propagate the first failing IDF or NimBLE call to the restart boundary. */
#define BLE_CHECK(call) do {                           \
    int step_rc = (call);                              \
    if (step_rc != 0) {                                \
        ESP_LOGE(TAG, #call " failed rc=%d", step_rc); \
        return false;                                  \
    }                                                  \
} while (0)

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

static int conn_gap_event(struct ble_gap_event *event, void *arg);

/* Per-slot device name buffer */
static char s_device_name[16];

/* -------------------------------------------------------------------------
 * start_advertising
 * ------------------------------------------------------------------------- */
static bool start_advertising_locked(void)
{
    int rc = ble_gap_adv_set_fields(&s_adv_fields);
    if (rc != 0) {
        ESP_LOGE(TAG, "ble_gap_adv_set_fields failed: %d", rc);
        return false;
    }

    struct ble_gap_adv_params adv_params;
    memset(&adv_params, 0, sizeof(adv_params));
    adv_params.conn_mode = BLE_GAP_CONN_MODE_UND;
    adv_params.disc_mode = BLE_GAP_DISC_MODE_GEN;
    adv_params.itvl_min  = BLE_GAP_ADV_ITVL_MS(20);
    adv_params.itvl_max  = BLE_GAP_ADV_ITVL_MS(20);

    rc = ble_gap_adv_start(BLE_OWN_ADDR_PUBLIC, NULL, BLE_HS_FOREVER,
                           &adv_params, conn_gap_event, NULL);
    if (rc != 0 && rc != BLE_HS_EALREADY) {
        ESP_LOGE(TAG, "ble_gap_adv_start failed: %d", rc);
        return false;
    }

    ESP_LOGI(TAG, "advertising as '%s' (slot %u)", s_device_name, s_active_slot);
    return true;
}

static void start_advertising(void)
{
    xSemaphoreTake(s_adv_lock, portMAX_DELAY);
    if (!quiescing()) start_advertising_locked();
    xSemaphoreGive(s_adv_lock);
}

/* GAP listeners can already hold s_gap_lock. ADV_COMPLETE and HIDD START
 * run independently, so drain their advertising calls separately. */
static void drain_gap_callbacks(void)
{
    xSemaphoreTake(s_gap_lock, portMAX_DELAY);
    xSemaphoreGive(s_gap_lock);
    xSemaphoreTake(s_adv_lock, portMAX_DELAY);
    xSemaphoreGive(s_adv_lock);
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
        /* Initial sync wakes the owner. Later syncs (host reset) must
         * resume advertising too. */
        if (s_starting) {
            xSemaphoreGive(s_ready_sem);
        } else {
            start_advertising();
        }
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
/*
 * Most scroll one packet may carry. NOT 1: the input is a trackball, not a
 * detented wheel, so it produces more scroll units per second than the link
 * has packets (~165 units/sec of ball rotation against ~66 packets/sec at a
 * 15ms interval). Capping at one unit throttled scrolling to a quarter of the
 * ball's motion and it went weak enough to feel broken.
 *
 * It is capped all the same, and far below the descriptor's 127, because the
 * bug that started this was an UNBOUNDED merge: hosts apply scroll
 * acceleration to a single event's magnitude non-linearly, so a large value
 * does not arrive as "a lot of scroll", it arrives as a page jump. This bound
 * is high enough to carry a fast ball and low enough that no single packet can
 * throw the page to its end.
 */
#define MOUSE_WHEEL_WIRE_MAX  12

/*
 * Cap on banked scroll. Deliberately small, and unlike the pointer it DROPS
 * rather than carries once full: scroll delivered seconds late is not the same
 * scroll, it is a jump. Sized to ride out a brief stall (~100ms at the
 * measured tick rate) and nothing longer.
 */
#define MOUSE_WHEEL_PEND_MAX  (MOUSE_WHEEL_WIRE_MAX * 3)
#define MOUSE_FLUSH_MS      8     /* drain timer period */
#define MOUSE_ITVL_MS_DFLT  15    /* assumed interval until the link reports one */
#define MOUSE_FAIL_LOG_MS   1000  /* at most one TX-failure warning per this long */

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

/* Set when the last attempt failed (msys pool dry, or notify refused). While
 * set, NOTHING bypasses the rate gate -- not a button change, not the first
 * packet -- because a pending button change would otherwise retry on every
 * input report and every drain tick, ~165 times a second, each one logging and
 * each one holding s_mouse_lock. Cleared by the next successful send. */
static bool     s_tx_backoff        = false;
static uint32_t s_tx_fail_log_ms    = 0;   /* when the last warning went out; 0 = never */
static uint32_t s_tx_fail_suppressed = 0;  /* failures not logged since then */
static esp_timer_handle_t s_mouse_flush_timer = NULL;

/* The accumulator is touched from two tasks -- the USB HID callback feeding it
 * and the drain timer emptying it -- so every access is serialised. */
static SemaphoreHandle_t s_mouse_lock = NULL;

void ble_hid_adapter_log_diag(void)
{
    if (xSemaphoreTake(s_mouse_lock, pdMS_TO_TICKS(100)) != pdTRUE) {
        ESP_LOGE(TAG, "BLE snapshot unavailable: mouse lock timed out (slot=%u)", s_active_slot);
        return;
    }
    const uint16_t handle = s_conn_handle;
    const uint16_t interval = s_conn_itvl_ms;
    const bool backoff = s_tx_backoff;
    xSemaphoreGive(s_mouse_lock);
    ESP_LOGI(TAG, "BLE connected=%d conn_handle=%u conn_itvl_ms=%u tx_backoff=%d slot=%u",
             handle != BLE_HS_CONN_HANDLE_NONE, handle, interval, backoff, s_active_slot);
}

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

/* A send attempt failed: wait one connection interval before the next one, and
 * say so at most once per MOUSE_FAIL_LOG_MS. The banked motion is kept. */
static void mouse_tx_failed(uint32_t now, const char *what, int rc)
{
    s_last_tx_ms = (now == 0) ? 1 : now;
    s_tx_backoff = true;

    if (s_tx_fail_log_ms != 0 && (now - s_tx_fail_log_ms) < MOUSE_FAIL_LOG_MS) {
        s_tx_fail_suppressed++;
        return;
    }
    ESP_LOGW(TAG, "send_mouse: %s (rc=%d), backing off %ums; %lu more "
                  "failures since the last warning",
             what, rc, (unsigned)s_conn_itvl_ms,
             (unsigned long)s_tx_fail_suppressed);
    s_tx_fail_log_ms     = (now == 0) ? 1 : now;
    s_tx_fail_suppressed = 0;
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
    if (s_tx_backoff && (now - s_last_tx_ms) < s_conn_itvl_ms) {
        return;   /* last attempt failed -- give the pool an interval to drain */
    }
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
        /* Pool still dry -- hold the motion and try again an interval later
         * rather than discarding it. */
        mouse_tx_failed(now, "mbuf alloc failed", 0);
        return;
    }

    /* ble_gatts_notify_custom() consumes om on EVERY outcome (ble_gatt.h:
     * "consumes the supplied mbuf regardless of the outcome"). Freeing it
     * again on failure was a double free: it put the block back on the msys
     * free list twice, the list became a self-loop, and the next allocation
     * spun the NimBLE host task until the Task WDT fired on CPU 0. */
    int rc = ble_gatts_notify_custom(s_conn_handle, s_mouse_val_handle, om);
    if (rc != 0) {
        mouse_tx_failed(now, "notify failed", rc);
        return;
    }
    s_tx_backoff = false;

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
    if (quiescing() || s_pending_slot != s_active_slot ||
        s_mouse_lock == NULL || xSemaphoreTake(s_mouse_lock, 0) != pdTRUE) {
        return;   /* producer holds it -- it will flush anyway */
    }
    if (!quiescing()) mouse_flush_locked(false);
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

    if (quiescing() || s_pending_slot != s_active_slot || s_mouse_lock == NULL) return 0;
    xSemaphoreTake(s_mouse_lock, portMAX_DELAY);
    if (quiescing() || s_conn_handle == BLE_HS_CONN_HANDLE_NONE || s_mouse_val_handle == 0) {
        xSemaphoreGive(s_mouse_lock);
        return 0;
    }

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
 * publish_pnp_id -- give the Device Information service a well-formed PnP ID.
 *
 * HOGP hosts identify a keyboard by its PnP ID (vendor source, VID, PID,
 * version). NimBLE leaves the characteristic out of the GATT table unless
 * BLE_SVC_DIS_PNP_ID_READ_PERM is set (see the top-level CMakeLists.txt), and
 * even then serves the value with strlen() -- so a 7-byte binary field is
 * truncated at its first zero byte, or read past its end if it has none.
 * esp_hid's own copy has both problems (version 0x0100, no terminator).
 *
 * So the value is built here, with a terminator, and must contain no zero
 * byte: anything that would put one in it is refused rather than published
 * truncated.
 * ------------------------------------------------------------------------- */
static char s_pnp_id[8];

static bool publish_pnp_id(uint16_t vid, uint16_t pid, uint16_t version)
{
    const uint8_t v[7] = {
        0x02,                             /* vendor ID source: USB-IF */
        vid & 0xFF, vid >> 8,
        pid & 0xFF, pid >> 8,
        version & 0xFF, version >> 8,
    };
    for (int i = 0; i < 7; i++) {
        if (v[i] == 0) {
            ESP_LOGE(TAG, "PnP ID byte %d is zero -- would be served truncated, not publishing", i);
            return false;
        }
        s_pnp_id[i] = (char)v[i];
    }
    s_pnp_id[7] = 0;
    BLE_CHECK(ble_svc_dis_pnp_id_set(s_pnp_id));
    return true;
}

/* -------------------------------------------------------------------------
 * conn_gap_event -- the per-connection callback, for events listeners never see.
 *
 * our_gap_event is a GAP *listener*, and NimBLE delivers some events only to
 * the callback passed to ble_gap_adv_start. REPEAT_PAIRING is one: with no
 * callback registered, NimBLE took the default answer (not RETRY) and silently
 * dropped the pairing request of any peer that had forgotten us while we kept
 * its keys. The peer waited 30s for a reply and gave up -- measured on a
 * MacBook, which then could never pair with this target again.
 *
 * Everything else returns 0, which is exactly what NimBLE does with no
 * callback (accept conn-update requests as the peer proposed them), and is
 * handled by the listener.
 * ------------------------------------------------------------------------- */
static int conn_gap_event(struct ble_gap_event *event, void *arg)
{
    struct ble_gap_conn_desc desc;
    int rc;
    (void)arg;
    if (quiescing()) {
        return event->type == BLE_GAP_EVENT_REPEAT_PAIRING ? BLE_GAP_REPEAT_PAIRING_IGNORE : 0;
    }

    switch (event->type) {
    case BLE_GAP_EVENT_REPEAT_PAIRING:
        /* The peer wants to pair again while we still hold its old keys --
         * it forgot us, we did not. Each step is logged because a stall here
         * is otherwise invisible: the peer waits 30s and gives up. */
        ESP_LOGW(TAG, "GAP REPEAT_PAIRING: conn=%u cur(key=%u auth=%u sc=%u) "
                 "new(key=%u auth=%u sc=%u bond=%u)",
                 event->repeat_pairing.conn_handle,
                 event->repeat_pairing.cur_key_size,
                 event->repeat_pairing.cur_authenticated,
                 event->repeat_pairing.cur_sc,
                 event->repeat_pairing.new_key_size,
                 event->repeat_pairing.new_authenticated,
                 event->repeat_pairing.new_sc,
                 event->repeat_pairing.new_bonding);
        /* RETRY only once the old bond is really gone: NimBLE re-reads the
         * store and asks again, so a RETRY with the bond still present loops
         * the host task forever. IGNORE costs one failed pairing instead. */
        rc = ble_gap_conn_find(event->repeat_pairing.conn_handle, &desc);
        if (rc == 0) {
            rc = ble_store_util_delete_peer(&desc.peer_id_addr);
        }
        if (rc != 0) {
            ESP_LOGE(TAG, "GAP REPEAT_PAIRING: could not delete old bond rc=%d, ignoring", rc);
            return BLE_GAP_REPEAT_PAIRING_IGNORE;
        }
        ESP_LOGW(TAG, "GAP REPEAT_PAIRING: old bond deleted, retrying");
        return BLE_GAP_REPEAT_PAIRING_RETRY;

    case BLE_GAP_EVENT_ADV_COMPLETE:
        /* Advertising ended without a connection (controller error, reset,
         * a timeout). Left alone the board goes dark until a reboot. Handled
         * here, not in the listener: NimBLE calls listeners BEFORE it resets
         * its advertising state (ble_gap_adv_finished ->
         * ble_gap_slave_extract_cb), so a restart from the listener would be
         * wiped out by that reset. This callback runs after it. */
        ESP_LOGW(TAG, "GAP ADV_COMPLETE: reason=%d", event->adv_complete.reason);
        if (!quiescing() && s_conn_handle == BLE_HS_CONN_HANDLE_NONE) {
            start_advertising();
        }
        return 0;

    case BLE_GAP_EVENT_PASSKEY_ACTION:
        /* NO_IO should never get here; if it does, pairing is waiting on an
         * answer this board has no way to give. */
        ESP_LOGW(TAG, "GAP PASSKEY_ACTION: conn=%u action=%d (unhandled)",
                 event->passkey.conn_handle, event->passkey.params.action);
        return 0;

    default:
        return 0;
    }
}

/* -------------------------------------------------------------------------
 * our_gap_event -- single-connection GAP event handling.
 * ------------------------------------------------------------------------- */
static int handle_gap_event(struct ble_gap_event *event)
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
            /* The link is already gone. Advertising stopped when it formed,
             * and no DISCONNECT will follow for a connection we never
             * adopted, so nothing else would ever restart it. */
            ESP_LOGE(TAG, "GAP CONNECT: conn_find failed rc=%d, re-advertising", rc);
            if (!quiescing() && s_conn_handle == BLE_HS_CONN_HANDLE_NONE) {
                start_advertising();
            }
            break;
        }

        if (s_conn_handle != BLE_HS_CONN_HANDLE_NONE) {
            /* Already have a connection — reject newcomer */
            ESP_LOGW(TAG, "already connected, rejecting conn=%u",
                     event->connect.conn_handle);
            ble_gap_terminate(event->connect.conn_handle, BLE_ERR_CONN_LIMIT);
            break;
        }

        /* The peer picks the connection interval, and it is the rate the mouse
         * output must match. desc.conn_itvl is in 1.25ms units.
         *
         * The accumulator belongs to the USB task and the drain timer as much
         * as to this one, so it changes only under s_mouse_lock -- and the
         * handle with it, so no sender sees the new link with the old link's
         * banked motion. Only the assignments: nothing that can block on
         * NimBLE runs under the lock. */
        uint16_t itvl_ms = (uint16_t)((desc.conn_itvl * 125) / 100);
        xSemaphoreTake(s_mouse_lock, portMAX_DELAY);
        s_conn_handle  = event->connect.conn_handle;
        s_conn_itvl_ms = (itvl_ms != 0) ? itvl_ms : MOUSE_ITVL_MS_DFLT;
        mouse_pending_reset();
        s_sent_buttons = 0;
        s_tx_backoff   = false;
        xSemaphoreGive(s_mouse_lock);
        ESP_LOGI(TAG, "conn interval %ums -> mouse flush rate", s_conn_itvl_ms);

        ESP_LOGI(TAG, "GAP CONNECT: conn=%u peer=%02x:%02x:%02x:%02x:%02x:%02x",
                 s_conn_handle,
                 desc.peer_id_addr.val[5], desc.peer_id_addr.val[4],
                 desc.peer_id_addr.val[3], desc.peer_id_addr.val[2],
                 desc.peer_id_addr.val[1], desc.peer_id_addr.val[0]);

        /* A bonded peer can restore encryption before NimBLE delivers CONNECT.
         * Another security request then leaves a 30-second SM timer running. */
        if (desc.sec_state.encrypted) {
            ESP_LOGI(TAG, "GAP CONNECT: conn=%u already encrypted, skipping security request",
                     s_conn_handle);
            break;
        }

        /* Logged on success too: a pairing that stalls after this leaves no
         * other trace of whether the board asked for security at all. */
        rc = ble_gap_security_initiate(s_conn_handle);
        ESP_LOGI(TAG, "GAP security_initiate rc=%d", rc);
        break;

    case BLE_GAP_EVENT_CONN_UPDATE:
        /* The peer can renegotiate mid-session; the flush rate follows it. */
        if (ble_gap_conn_find(event->conn_update.conn_handle, &desc) == 0) {
            uint16_t itvl_ms = (uint16_t)((desc.conn_itvl * 125) / 100);
            if (itvl_ms > 0) {
                xSemaphoreTake(s_mouse_lock, portMAX_DELAY);
                s_conn_itvl_ms = itvl_ms;
                xSemaphoreGive(s_mouse_lock);
            }
            ESP_LOGI(TAG, "GAP CONN_UPDATE: interval now %ums", s_conn_itvl_ms);
        }
        break;

    case BLE_GAP_EVENT_ENC_CHANGE:
        ESP_LOGI(TAG, "GAP ENC_CHANGE: conn=%u status=%d",
                 event->enc_change.conn_handle, event->enc_change.status);
        if (event->enc_change.status != 0) {
            if (event->enc_change.status == BLE_HS_ETIMEOUT &&
                ble_gap_conn_find(event->enc_change.conn_handle, &desc) == 0 &&
                desc.sec_state.encrypted) {
                ESP_LOGW(TAG, "GAP ENC_CHANGE: ignoring SM timeout on encrypted conn=%u",
                         event->enc_change.conn_handle);
                break;
            }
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
        if (quiescing()) {
            break;   /* the switch or wipe owns the bond store now */
        }
        nvs_bond_manager_save_bonds(s_active_slot);
        break;

    case BLE_GAP_EVENT_DISCONNECT:
        ESP_LOGI(TAG, "GAP DISCONNECT: conn=%u reason=%d",
                 event->disconnect.conn.conn_handle,
                 event->disconnect.reason);
        if (event->disconnect.conn.conn_handle == s_conn_handle) {
            /* Banked motion belongs to a link that no longer exists. */
            xSemaphoreTake(s_mouse_lock, portMAX_DELAY);
            s_conn_handle = BLE_HS_CONN_HANDLE_NONE;
            mouse_pending_reset();
            s_sent_buttons = 0;
            s_tx_backoff   = false;
            xSemaphoreGive(s_mouse_lock);
            if (s_switching) xSemaphoreGive(s_disc_sem);
        }
        if (!quiescing()) {
            start_advertising();
        }
        break;

    case BLE_GAP_EVENT_SUBSCRIBE:
        /* The handle is the evidence a host's HID driver attached: it
         * subscribes to the keyboard and mouse report handles, while the
         * Service Changed subscription every host makes says nothing. */
        ESP_LOGI(TAG, "GAP SUBSCRIBE: attr=%u notify %u->%u indicate %u->%u reason=%u%s",
                 event->subscribe.attr_handle,
                 event->subscribe.prev_notify, event->subscribe.cur_notify,
                 event->subscribe.prev_indicate, event->subscribe.cur_indicate,
                 event->subscribe.reason,
                 event->subscribe.attr_handle == s_kb_val_handle    ? " (keyboard)" :
                 event->subscribe.attr_handle == s_mouse_val_handle ? " (mouse)" : "");
        if (s_ready_cb && !quiescing() && event->subscribe.attr_handle == s_kb_val_handle &&
            event->subscribe.cur_notify == 1 && !event->subscribe.prev_notify) {
            s_ready_cb(s_active_slot, s_ready_ctx);
        }
        break;

    default:
        /* Pairing that stalls is silent otherwise: a peer that connects and
         * never encrypts leaves nothing but GAP CONNECT in the log. */
        ESP_LOGI(TAG, "GAP event %d", event->type);
        break;
    }

    return 0;
}

/* Drain an encryption save or advertising restart already underway before
 * stopping the radio. Never hold this mutex while waiting for disconnect. */
static int our_gap_event(struct ble_gap_event *event, void *arg)
{
    (void)arg;
    /* Notifications can call back synchronously from inside a send with
     * s_mouse_lock held. They have no state to update. */
    if (event->type == BLE_GAP_EVENT_NOTIFY_TX) return 0;
    xSemaphoreTake(s_gap_lock, portMAX_DELAY);
    int rc = 0;
    if (!quiescing() || event->type == BLE_GAP_EVENT_DISCONNECT) {
        rc = handle_gap_event(event);
    }
    xSemaphoreGive(s_gap_lock);
    return rc;
}

/* -------------------------------------------------------------------------
 * NimBLE host task
 * ------------------------------------------------------------------------- */
static void nimble_host_task(void *param)
{
    ESP_LOGI(TAG, "NimBLE host task started");
    nimble_port_run();
    xSemaphoreGive(s_host_exited_sem);
    vTaskSuspend(NULL);
}

/* -------------------------------------------------------------------------
 * ble_send_keyboard -- send keyboard report to the single connected peer.
 * The target parameter is ignored (single-connection model).
 * ------------------------------------------------------------------------- */
/* Keystrokes typed with no computer connected go nowhere. That used to be
 * silent, which made "the keyboard is dead" indistinguishable from "BLE is not
 * connected" in the serial log. One warning per KB_DROP_LOG_MS says which. */
#define KB_DROP_LOG_MS 5000
static bool     s_kb_drop_logged     = false; /* a warning has gone out */
static uint32_t s_kb_drop_log_ms     = 0;     /* when the last warning went out */
static uint32_t s_kb_drop_suppressed = 0;     /* drops not logged since then */

static void kb_drop_warn(void)
{
    uint32_t now = (uint32_t)(esp_timer_get_time() / 1000);
    if (s_kb_drop_logged && (now - s_kb_drop_log_ms) < KB_DROP_LOG_MS) {
        s_kb_drop_suppressed++;
        return;
    }
    ESP_LOGW(TAG, "send_keyboard: no BLE connection, dropping report "
                  "(%lu more dropped since last warning)",
             (unsigned long)s_kb_drop_suppressed);
    s_kb_drop_logged     = true;
    s_kb_drop_log_ms     = now;
    s_kb_drop_suppressed = 0;
}

static int send_keyboard_locked(const hid_keyboard_report_t *report)
{
    if (s_conn_handle == BLE_HS_CONN_HANDLE_NONE) {
        kb_drop_warn();
        return 0;
    }
    if (s_kb_val_handle == 0) {
        return 0;
    }

    struct os_mbuf *om = ble_hs_mbuf_from_flat((const void *)report,
                                                sizeof(hid_keyboard_report_t));
    if (om == NULL) {
        ESP_LOGE(TAG, "send_keyboard: mbuf alloc failed");
        return -1;
    }

    /* Consumes om whatever it returns -- never free it here (see
     * mouse_flush_locked). */
    int rc = ble_gatts_notify_custom(s_conn_handle, s_kb_val_handle, om);
    if (rc != 0) {
        ESP_LOGE(TAG, "send_keyboard notify failed: rc=%d", rc);
        return -1;
    }
    return 0;
}


static int ble_send_keyboard(uint8_t target, const hid_keyboard_report_t *report,
                             void *ctx)
{
    (void)target;
    (void)ctx;
    if (quiescing() || s_pending_slot != s_active_slot) return 0;
    xSemaphoreTake(s_mouse_lock, portMAX_DELAY);
    int rc = quiescing() ? 0 : send_keyboard_locked(report);
    xSemaphoreGive(s_mouse_lock);
    return rc;
}

static void ble_on_target_switch(uint8_t old_target, uint8_t new_target, void *ctx)
{
    (void)old_target;
    (void)ctx;
    s_pending_slot = new_target;
    xTaskNotifyGive(s_switch_task);
}

static bool ble_stack_stop(void)
{
    xSemaphoreTake(s_mouse_lock, portMAX_DELAY);
    s_conn_handle = BLE_HS_CONN_HANDLE_NONE;
    mouse_pending_reset();
    s_pend_buttons = s_sent_buttons = 0;
    s_last_tx_ms = 0;
    s_tx_backoff = false;
    s_kb_val_handle = s_mouse_val_handle = s_pending_rpt_val_handle = 0;
    s_hidd_register_cb = NULL;
    xSemaphoreGive(s_mouse_lock);

    BLE_CHECK(ble_gap_event_listener_unregister(&s_gap_listener));
    BLE_CHECK(esp_hidd_dev_deinit(s_hid_dev));
    s_hid_dev = NULL;

    BLE_CHECK(nimble_port_stop());
    if (xSemaphoreTake(s_host_exited_sem, pdMS_TO_TICKS(1000)) != pdTRUE) {
        ESP_LOGE(TAG, "NimBLE host exit timed out rc=0");
        return false;
    }
    nimble_port_freertos_deinit();
    BLE_CHECK(esp_nimble_deinit());
    BLE_CHECK(esp_bt_controller_disable());
    BLE_CHECK(esp_bt_controller_deinit());
    return true;
}

/* -------------------------------------------------------------------------
 * ble_hid_adapter_forget_current_target -- wipe this slot's pairings, reboot.
 *
 * Advertising stops first so no peer can connect into the window between the
 * wipe and the reboot. Erasing NVS is enough: NimBLE's in-RAM copy dies with
 * the reboot, and nothing rewrites the store without a live connection.
 * ------------------------------------------------------------------------- */
void ble_hid_adapter_forget_current_target(void)
{
    xSemaphoreTake(s_lifecycle_lock, portMAX_DELAY);
    ESP_LOGW(TAG, "forgetting all pairings for target %u — rebooting",
             s_active_slot + 1);
    s_rebooting = true;
    drain_gap_callbacks();

    ble_gap_adv_stop();
    if (s_conn_handle != BLE_HS_CONN_HANDLE_NONE) {
        ble_gap_terminate(s_conn_handle, BLE_ERR_REM_USER_CONN_TERM);
        vTaskDelay(pdMS_TO_TICKS(100));
    }

    nvs_bond_manager_clear_bonds(s_active_slot);

    vTaskDelay(pdMS_TO_TICKS(50));
    esp_restart();
}

static bool ble_stack_start(uint8_t active_slot)
{
    s_conn_handle = BLE_HS_CONN_HANDLE_NONE;
    s_active_slot = active_slot;

    /* Per-slot device name: "OmniHID 1" through "OmniHID 4" */
    snprintf(s_device_name, sizeof(s_device_name), "OmniHID %u", active_slot + 1);

    /* Init and enable BT controller in BLE mode */
    esp_bt_controller_config_t bt_cfg = BT_CONTROLLER_INIT_CONFIG_DEFAULT();
    BLE_CHECK(esp_bt_controller_init(&bt_cfg));
    BLE_CHECK(esp_bt_controller_enable(ESP_BT_MODE_BLE));

    /* Init NimBLE host */
    BLE_CHECK(esp_nimble_init());

    /* Configure advertisement fields with per-slot name */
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
    BLE_CHECK(ble_svc_gap_device_name_set(s_device_name));
    BLE_CHECK(ble_svc_gap_device_appearance_set(0x03C1));

    /* Security parameters -- Just Works Secure Connections */
    ble_hs_cfg.sm_io_cap         = BLE_SM_IO_CAP_NO_IO;
    ble_hs_cfg.sm_bonding        = 1;
    ble_hs_cfg.sm_mitm           = 0;
    ble_hs_cfg.sm_sc             = 1;
    ble_hs_cfg.sm_our_key_dist   = BLE_SM_PAIR_KEY_DIST_ENC | BLE_SM_PAIR_KEY_DIST_ID;
    ble_hs_cfg.sm_their_key_dist = BLE_SM_PAIR_KEY_DIST_ENC | BLE_SM_PAIR_KEY_DIST_ID;

    /* HIDD configuration and init */
    static esp_hid_raw_report_map_t s_report_maps[] = {
        {
            .data = s_hid_report_map,
            .len  = sizeof(s_hid_report_map),
        },
    };

    static esp_hid_device_config_t s_hid_config = {
        .vendor_id         = 0x16C0,
        .product_id        = 0x05DF,
        .version           = 0x0101,   /* no zero byte: see publish_pnp_id */
        .device_name       = "",
        .manufacturer_name = "OmniHID",
        .serial_number     = "00000001",
        .report_maps       = s_report_maps,
        .report_maps_len   = 1,
    };
    s_hid_config.device_name = s_device_name;

    BLE_CHECK(esp_hidd_dev_init(&s_hid_config, ESP_HID_TRANSPORT_BLE,
                                     hidd_event_callback, &s_hid_dev));

    /* After esp_hidd_dev_init, which points DIS at its own malformed copy. */
    if (!publish_pnp_id(s_hid_config.vendor_id, s_hid_config.product_id,
                        s_hid_config.version)) return false;

    /* Init NimBLE bond storage */
    ble_store_config_init();

    /* Chain our GATTS register callback behind HIDD's */
    s_hidd_register_cb = ble_hs_cfg.gatts_register_cb;
    ble_hs_cfg.gatts_register_cb = our_gatts_register_cb;

    /* Register GAP event listener */
    BLE_CHECK(ble_gap_event_listener_register(&s_gap_listener, our_gap_event, NULL));

    s_starting = true;
    BLE_CHECK(esp_nimble_enable(nimble_host_task));
    if (xSemaphoreTake(s_ready_sem, pdMS_TO_TICKS(2000)) != pdTRUE) {
        ESP_LOGE(TAG, "HIDD start timed out rc=0");
        return false;
    }
    xSemaphoreTake(s_adv_lock, portMAX_DELAY);
    bool switching = s_switching;
    s_starting = false;
    s_switching = false;
    bool advertised = start_advertising_locked();
    xSemaphoreGive(s_adv_lock);
    if (switching && !advertised) return false;
    BLE_CHECK(esp_timer_start_periodic(s_mouse_flush_timer, MOUSE_FLUSH_MS * 1000));
    return true;
}

static bool switch_slot(uint8_t slot)
{
    int64_t start = esp_timer_get_time();
    ESP_LOGI(TAG, "switching slot %u -> %u — saving bonds and restarting BLE",
             s_active_slot, slot);
    s_switching = true;
    esp_err_t err = esp_timer_stop(s_mouse_flush_timer);
    if (err != ESP_OK && err != ESP_ERR_INVALID_STATE) {
        ESP_LOGE(TAG, "esp_timer_stop failed rc=%d", err);
        return false;
    }

    /* Wait out in-flight GAP and TX work. New senders recheck the flag
     * inside the mutex, so none can enter NimBLE during teardown. */
    drain_gap_callbacks();
    xSemaphoreTake(s_mouse_lock, portMAX_DELAY);
    xSemaphoreTake(s_disc_sem, 0);
    uint16_t conn = s_conn_handle;
    xSemaphoreGive(s_mouse_lock);

    int rc = ble_gap_adv_stop();
    if (rc != 0 && rc != BLE_HS_EALREADY) {
        ESP_LOGE(TAG, "ble_gap_adv_stop failed rc=%d", rc);
        return false;
    }
    if (conn != BLE_HS_CONN_HANDLE_NONE) {
        rc = ble_gap_terminate(conn, BLE_ERR_REM_USER_CONN_TERM);
        if (rc != 0 && rc != BLE_HS_ENOTCONN && rc != BLE_HS_EALREADY) {
            ESP_LOGE(TAG, "ble_gap_terminate failed rc=%d", rc);
            return false;
        }
        if (rc != BLE_HS_ENOTCONN &&
            xSemaphoreTake(s_disc_sem, pdMS_TO_TICKS(150)) != pdTRUE) {
            ESP_LOGW(TAG, "disconnect timed out, proceeding to host stop");
        }
    }

    err = nvs_bond_manager_save_bonds(s_active_slot);
    if (err == ESP_ERR_INVALID_STATE) {
        ESP_LOGW(TAG, "slot %u protected, keeping existing bond backup", s_active_slot);
    } else if (err != ESP_OK) {
        ESP_LOGW(TAG, "saving bonds for slot %u failed rc=%d — retrying once", s_active_slot, err);
        vTaskDelay(pdMS_TO_TICKS(50));
        err = nvs_bond_manager_save_bonds(s_active_slot);
        if (err != ESP_OK) {
            ESP_LOGE(TAG, "bond save retry failed for slot %u rc=%d, continuing switch",
                     s_active_slot, err);
        }
    }
    BLE_CHECK(nvs_bond_manager_set_active_slot(slot));
    if (!ble_stack_stop()) return false;
    BLE_CHECK(nvs_bond_manager_restore_bonds(slot));
    BLE_CHECK(nvs_bond_manager_set_slot_mac(slot));
    if (!ble_stack_start(slot)) return false;

    ESP_LOGI(TAG, "slot %u switch complete in %lld ms, free heap=%lu",
             slot, (long long)((esp_timer_get_time() - start) / 1000),
             (unsigned long)esp_get_free_heap_size());
    return true;
}

static void process_pending_switches(void)
{
    xSemaphoreTake(s_lifecycle_lock, portMAX_DELAY);
    uint8_t slot;
    while ((slot = s_pending_slot) != s_active_slot) {
        if (!switch_slot(slot)) {
            esp_restart();
            break;
        }
    }
    xSemaphoreGive(s_lifecycle_lock);
}

static void ble_switch_task(void *arg)
{
    (void)arg;
    for (;;) {
        ulTaskNotifyTake(pdTRUE, portMAX_DELAY);
        process_pending_switches();
    }
}

hid_output_port_t ble_hid_adapter_create(uint8_t active_slot)
{
    ESP_ERROR_CHECK(esp_bt_controller_mem_release(ESP_BT_MODE_CLASSIC_BT));
    s_pending_slot = active_slot;
    s_mouse_lock = xSemaphoreCreateMutex();
    s_gap_lock = xSemaphoreCreateMutex();
    s_lifecycle_lock = xSemaphoreCreateMutex();
    s_adv_lock = xSemaphoreCreateMutex();
    s_disc_sem = xSemaphoreCreateBinary();
    s_host_exited_sem = xSemaphoreCreateBinary();
    s_ready_sem = xSemaphoreCreateBinary();
    ESP_ERROR_CHECK(s_mouse_lock && s_gap_lock && s_lifecycle_lock && s_adv_lock &&
                    s_disc_sem && s_host_exited_sem && s_ready_sem ? ESP_OK : ESP_ERR_NO_MEM);

    const esp_timer_create_args_t flush_args = {
        .callback = mouse_flush_timer_cb,
        .name     = "mouse_flush",
    };
    ESP_ERROR_CHECK(esp_timer_create(&flush_args, &s_mouse_flush_timer));
    /* Run below the host on its core so the host reaches vTaskSuspend
     * after signalling exit before this task can delete it. */
    BaseType_t created = xTaskCreatePinnedToCore(ble_switch_task, "ble_switch", 8192,
                                                 NULL, 5, &s_switch_task,
                                                 CONFIG_BT_NIMBLE_PINNED_TO_CORE);
    ESP_ERROR_CHECK(created == pdPASS ? ESP_OK : ESP_ERR_NO_MEM);
    if (!ble_stack_start(active_slot)) esp_restart();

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
