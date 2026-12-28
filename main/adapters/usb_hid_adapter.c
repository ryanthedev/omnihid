/*
 * usb_hid_adapter.c -- USB Host HID input adapter.
 *
 * Architecture:
 *   Three FreeRTOS tasks cooperate to deliver keyboard reports to the bridge:
 *
 *   1. usb_lib_task (core 0, priority 2):
 *      Calls usb_host_install() then loops on usb_host_lib_handle_events().
 *      Handles USB bus-level events (device attach, detach, power).
 *
 *   2. HID background task (created by hid_host_install, core 0, priority 5):
 *      Handles HID class events. Fires hid_host_device_callback() on connect,
 *      and hid_host_interface_callback() on each input report or disconnect.
 *
 *   3. usb_event_task (core 0, priority 4):
 *      The single owner of the USB device lifecycle. Everything that opens,
 *      starts, stops, closes or probes an interface runs here, in queue
 *      order, so two tasks never race over one handle:
 *        - CONNECTED: open, filter by report descriptor, set_protocol, start.
 *        - DISCONNECTED: the second hid_host_device_close() that frees it.
 *        - TRANSFER_ERROR: store a deadline for a stop + start; the queue wait
 *          ends at the nearest deadline (core/usb_recovery.h, usb_restart_*).
 *        - HEALTH_PROBE: ask the idle keyboard GET_PROTOCOL (see below).
 *      Blocking USB control transfers are safe here; they are not safe in
 *      the driver's callbacks.
 *
 *   4. usb_watchdog (core 0, priority 1):
 *      At boot: if a hub is on the bus but no HID device has come up after a
 *      few seconds, power-cycles the root port (core/usb_recovery.h has the
 *      policy and the field failure behind it). Keeps the USB hub driver's
 *      debug logging on until a HID device arrives, so a boot that goes
 *      wrong records why. After boot: every USB_HEALTH_POLL_MS, if the
 *      report stream has been idle for USB_HEALTH_IDLE_MS, posts a health
 *      probe to usb_event_task (runtime freeze recovery, core/usb_recovery.h).
 *
 * Report path:
 *   USB keyboard → HID background task callback → hid_bridge_on_keyboard()
 *   (bridge is called directly; no additional queue on the report hot path)
 *
 * Disconnect path:
 *   HID background task callback (DISCONNECTED) releases held keys/buttons
 *   immediately, then posts to usb_event_task, which closes the handle.
 *
 * Queue overflow:
 *   A lifecycle event dropped on a full queue sets s_lifecycle_overflow. Once
 *   the backlog drains, usb_event_task makes the second close of any
 *   interface whose DISCONNECTED was dropped, then power-cycles the root port
 *   so every attached device re-enumerates.
 *
 * Host channels:
 *   The ESP32-S3's DWC2 controller has 8 host channels and each started
 *   interface holds one. Non-boot ("NONE") interfaces are only started when
 *   their report descriptor is a mouse or keyboard (core/hid_desc_filter.h);
 *   vendor raw HID, consumer control and the like are closed again at once.
 */
#include "adapters/usb_hid_adapter.h"
#include "adapters/usb_snapshot.h"
#include "adapters/usb_hub_probe.h"
#include "adapters/vial_rgb_adapter.h"
#include "core/vial_rgb.h"
#include <inttypes.h>

#include <string.h>
#include <stdbool.h>
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"
#include "freertos/queue.h"
#include "esp_log.h"
#include "esp_err.h"
#include "esp_timer.h"
#include "esp_system.h"
#include "usb/usb_host.h"
#include "usb/hid_host.h"
#include "usb/hid_usage_keyboard.h"

/* Parse the USB usage enum before the project's HID_KEY_* macros. */
#include "adapters/ble_hid_adapter.h"
#include "core/hid_bridge.h"
#include "core/hid_event.h"
#include "core/mouse_settings.h"
#include "core/scroll_filter.h"
#include "core/diag.h"
#include "core/usb_recovery.h"
#include "core/hid_desc_filter.h"

#define TAG "usb_hid_adapter"

/* Set once any HID interface connects. Read by the watchdog task. */
static volatile bool s_hid_seen = false;

/* The USB Host's hub and enumeration code logs why a device did or did not
 * come up only at debug level. Those tags are raised for the boot window and
 * dropped back once a HID device is up, so a normal day's log stays quiet. */
static const char *const s_usb_debug_tags[] = { "HUB", "EXT_HUB", "EXT_PORT", "ENUM" };

static void usb_debug_logging(bool on)
{
    for (size_t i = 0; i < sizeof(s_usb_debug_tags) / sizeof(s_usb_debug_tags[0]); i++) {
        esp_log_level_set(s_usb_debug_tags[i], on ? ESP_LOG_DEBUG : ESP_LOG_INFO);
    }
}

/* Protocol name strings for logging (indexed by hid_protocol_t) */
static const char *s_proto_names[] = { "NONE", "KEYBOARD", "MOUSE" };

/* -------------------------------------------------------------------------
 * Event queue: everything that changes an interface's lifecycle → usb_event_task.
 *
 * Input reports stay off this queue (the bridge is called straight from the
 * HID background task). Connects, disconnects, transfer errors and health
 * probes all go through it, so they are handled one at a time on one task.
 * ------------------------------------------------------------------------- */
typedef enum {
    USB_EVT_CONNECTED,       /* driver: a new HID interface appeared */
    USB_EVT_DISCONNECTED,    /* interface: first close done, second one due */
    USB_EVT_TRANSFER_ERROR,  /* interface: IN transfer failed, not resubmitted */
    USB_EVT_DIAG_RECOVER,    /* BOOT button: snapshot before cycling */
    USB_EVT_HEALTH_PROBE,    /* watchdog: report stream idle, check the keyboard */
} usb_evt_kind_t;

typedef struct {
    usb_evt_kind_t           kind;
    hid_host_device_handle_t handle;     /* NULL for HEALTH_PROBE */
    hid_host_dev_params_t    params;     /* valid for interface events */
    uint32_t                 at_ms;      /* TRANSFER_ERROR: when it happened */
    uint64_t                 id;         /* CONNECTED: see usb_iface_id() */
    bool                     self_close; /* DISCONNECTED caused by our own close */
} usb_event_t;

/* Sized for a full composite device disconnecting at once (each interface
 * posts one DISCONNECTED) plus its reconnect, a burst of transfer errors and
 * a health probe, with room to spare. */
#define USB_EVENT_QUEUE_LEN 32

static QueueHandle_t s_event_queue = NULL;

/* A lifecycle event (CONNECTED / DISCONNECTED / TRANSFER_ERROR) was dropped
 * on a full queue. Each of those leaves an interface in a state nothing will
 * fix by itself -- never started, never closed, or silent -- so
 * usb_event_task power-cycles the root port once the backlog is drained,
 * which re-enumerates everything from scratch. */
static volatile bool s_lifecycle_overflow = false;

/* Interfaces whose DISCONNECTED was among the dropped events. The driver
 * parks such an interface in WAIT_USER_DELETION until our second
 * hid_host_device_close(); after an unplug its device is already gone, so a
 * port cycle never touches it again (hid_host.c, hid_host_device_close_impl).
 * The overflow handler makes those closes itself. Sized like the queue: one
 * full queue's worth of drops. Guarded by s_lost_close_mux (written by the
 * HID driver task and usb_event_task, drained by usb_event_task). */
#define USB_LOST_CLOSE_MAX USB_EVENT_QUEUE_LEN
static hid_host_device_handle_t s_lost_close[USB_LOST_CLOSE_MAX];
static size_t s_lost_close_count = 0;
static portMUX_TYPE s_lost_close_mux = portMUX_INITIALIZER_UNLOCKED;

/* Non-blocking: the senders include the HID driver's own task and, for a
 * close we start ourselves, usb_event_task -- the queue's only reader. */
static void usb_event_post(const usb_event_t *evt)
{
    if (s_event_queue == NULL) {
        ESP_LOGE(TAG, "USB event %d before queue initialized", (int)evt->kind);
        return;
    }
    if (xQueueSend(s_event_queue, evt, 0) != pdTRUE) {
        if (evt->kind == USB_EVT_DISCONNECTED) {
            bool kept = false;
            taskENTER_CRITICAL(&s_lost_close_mux);
            if (s_lost_close_count < USB_LOST_CLOSE_MAX) {
                s_lost_close[s_lost_close_count++] = evt->handle;
                kept = true;
            }
            taskEXIT_CRITICAL(&s_lost_close_mux);
            if (!kept) {
                ESP_LOGE(TAG, "lost-close list full: iface %u cannot be freed "
                              "until reboot", (unsigned)evt->params.iface_num);
            }
        }
        s_lifecycle_overflow = true;
        ESP_LOGE(TAG, "USB event queue full, dropping lifecycle event %d (iface=%u) "
                      "-- the USB port will be power-cycled to recover",
                 (int)evt->kind, (unsigned)evt->params.iface_num);
    }
}

static uint32_t now_ms(void)
{
    return (uint32_t)(esp_timer_get_time() / 1000);
}

/* -------------------------------------------------------------------------
 * Lifecycle and health state.
 * ------------------------------------------------------------------------- */
/* The started boot-keyboard interface, the one health probes ask. Written
 * only by usb_event_task; the HID callback only compares against it. */
static hid_host_device_handle_t s_kb_handle = NULL;

/* Set by the HID callback when s_kb_handle's device is unplugged. The driver
 * frees the device right after that callback, before usb_event_task gets to
 * the DISCONNECTED event, so a probe in between must not touch the handle. */
static volatile bool s_kb_lost = false;

/* Interface usb_event_task is closing on purpose (skipped by the descriptor
 * filter, or failed to start). hid_host_device_close() fires the
 * DISCONNECTED callback synchronously on usb_event_task; this tells the
 * callback it is not an unplug. */
static hid_host_device_handle_t volatile s_self_close_handle = NULL;

/* Time of the latest USB input report on any interface. Written by the HID
 * callback, read by the watchdog and usb_event_task. */
static volatile uint32_t s_last_usb_report_ms = 0;

/* GET_PROTOCOL works on the current keyboard (tested once per connect). */
static bool s_probe_supported = false;

/* A HEALTH_PROBE is queued or being handled: do not queue another. It stays
 * set until the probe has been judged; one queued while GET_PROTOCOL blocks
 * would run right after it and see the same request still pending. */
static volatile bool s_probe_pending = false;

/* Runtime health policy state; owned by usb_event_task. */
static usb_health_t s_health;

/* Restart policy for failed IN transfers; owned by usb_event_task. */
static usb_restart_t s_restart;

/* What the HID callback tells usb_event_task about each started interface.
 * Same slot numbers as s_restart. usb_event_task sets a slot up before the
 * interface starts and clears it on disconnect; the callback writes the rest. */
typedef struct {
    hid_host_device_handle_t volatile handle;   /* NULL: free */
    volatile uint32_t reports;         /* input reports since the connect */
    volatile uint32_t last_report_ms;  /* valid if reports > 0 */
    volatile bool     gone;            /* DISCONNECTED fired: handle is dead,
                                        * its event is still in the queue */
    uint8_t           iface_num;
} usb_iface_t;

static usb_iface_t s_ifaces[USB_RESTART_SLOTS];

/* Evidence for a freeze; both owned by usb_event_task. */
static usb_probe_stats_t s_probe_stats;
static bool s_baseline_due = false;    /* no healthy snapshot since connect */

static usb_iface_t *usb_iface_find(hid_host_device_handle_t handle)
{
    for (int i = 0; i < USB_RESTART_SLOTS; i++) {
        if (s_ifaces[i].handle == handle) {
            return &s_ifaces[i];
        }
    }
    return NULL;
}

#define USB_HEALTH_POLL_MS 1000

/* -------------------------------------------------------------------------
 * Mouse sensor-glitch filter (jerk-based spike suppression).
 *
 * This mouse's optical sensor intermittently loses tracking and sprays a
 * ~300ms burst of garbage movement -- Y pinned near saturation (+/-127) while
 * X thrashes sign -- which makes the cursor fly across the screen ("the laser
 * goes crazy"). Hardware capture of one burst:
 *     x=7  y=-6    <- smooth slow drift (real hand motion)
 *     x=8  y=+60   <- onset: Y teleports, sign reversed
 *     x=22 y=+125  <- saturated
 *     ...~20 incoherent reports over ~300ms, then back to x=5 y=-2
 *
 * Key insight: real motion RAMPS (small frame-to-frame change in delta), a
 * glitch TELEPORTS. So we gate on *jerk* -- the change from the last GOOD
 * (forwarded) delta -- not on raw magnitude, which a legitimate fast flick
 * also produces. A report is a glitch spike when it is both a large jerk from
 * the last good delta AND large in absolute terms. During a burst the jerk
 * reference stays frozen at the last good delta, so every garbage report in
 * the burst is caught; the first normal report (small jerk) ends it cleanly.
 *
 * On a spike the caller zeroes X/Y (freezing the cursor) but still forwards
 * buttons and wheel, so clicks/scroll keep working through a glitch. A safety
 * cap prevents freezing movement for longer than MOUSE_GLITCH_MAX reports in
 * case a genuinely sustained fast motion ever trips the filter.
 *
 * A rolling ~2s history ring is kept purely to log the lead-up when a burst is
 * first suppressed, so we can confirm the filter is catching real glitches.
 * ------------------------------------------------------------------------- */
/* Diagnostic trace of large mouse reports, off by default -- it adds a UART
 * write to the report path. Set to 1 when investigating cursor behaviour; it
 * is what identified the BLE report drops behind the "jumping" cursor. */
#define MOUSE_TRACE           0
#define MOUSE_TRACE_MIN       12  /* only trace reports at least this large */

#define MOUSE_HIST_LEN        128
#define MOUSE_HIST_WINDOW_MS  2000  /* "last 2 seconds" of context for the dump */
#define MOUSE_GLITCH_JERK     40    /* per-axis change from last good delta ... */
#define MOUSE_GLITCH_MAG      40    /* ...AND report this large => spike */
#define MOUSE_GLITCH_MAX      50    /* safety: never freeze longer than this */
#define MOUSE_GLITCH_IDLE_MS  200   /* a motion pause resets the jerk reference */
#define MOUSE_GLITCH_LOG_CD   100   /* reports between burst dumps (rate limit) */

typedef struct {
    int8_t   x, y, w;
    uint32_t t_ms;
} mouse_sample_t;

static mouse_sample_t s_mhist[MOUSE_HIST_LEN];
static int      s_mhist_pos  = 0;   /* next write slot */
static int      s_mhist_fill = 0;   /* valid samples so far (<= LEN) */
static int      s_prev_fx    = 0;   /* last FORWARDED raw delta -- the jerk ... */
static int      s_prev_fy    = 0;   /* ...reference; frozen while suppressing */
static int      s_consec_sup = 0;   /* consecutive suppressed reports in a burst */
static uint32_t s_last_ms    = 0;   /* timestamp of previous report */
static int      s_log_cd     = 0;   /* dump rate-limit counter */

static inline int iabs_i(int v) { return v < 0 ? -v : v; }

/* Returns true if this report's X/Y is a sensor-glitch spike and its movement
 * should be dropped (zeroed) before forwarding. Buttons/wheel are unaffected. */
static bool mouse_glitch_filter(int8_t x, int8_t y, int8_t w)
{
    uint32_t now = (uint32_t)(esp_timer_get_time() / 1000);

    /* A pause in motion means the next move starts from rest -- drop the stale
     * jerk reference so a normal move after idle isn't mistaken for a spike. */
    if (s_last_ms != 0 && (now - s_last_ms) > MOUSE_GLITCH_IDLE_MS) {
        s_prev_fx = 0;
        s_prev_fy = 0;
        s_consec_sup = 0;
    }
    s_last_ms = now;

    int mag = iabs_i(x);
    { int my = iabs_i(y); if (my > mag) mag = my; }
    int jerk = iabs_i((int)x - s_prev_fx);
    { int jy = iabs_i((int)y - s_prev_fy); if (jy > jerk) jerk = jy; }

    /* Push into the rolling history ring (used only for the diagnostic dump). */
    s_mhist[s_mhist_pos].x    = x;
    s_mhist[s_mhist_pos].y    = y;
    s_mhist[s_mhist_pos].w    = w;
    s_mhist[s_mhist_pos].t_ms = now;
    s_mhist_pos = (s_mhist_pos + 1) % MOUSE_HIST_LEN;
    if (s_mhist_fill < MOUSE_HIST_LEN) s_mhist_fill++;
    if (s_log_cd > 0) s_log_cd--;

    bool spike = (jerk >= MOUSE_GLITCH_JERK) && (mag >= MOUSE_GLITCH_MAG)
                 && (s_consec_sup < MOUSE_GLITCH_MAX);

    if (spike) {
        /* Dump the last ~2s on the first spike of a burst (rate-limited) so we
         * can confirm the filter is catching genuine glitches, not real motion. */
        if (s_consec_sup == 0 && s_log_cd == 0 && diag_enabled()) {
            ESP_LOGW(TAG, "=== MOUSE GLITCH suppressed: mag=%d jerk=%d -- last %dms ===",
                     mag, jerk, MOUSE_HIST_WINDOW_MS);
            for (int k = 0; k < s_mhist_fill; k++) {
                int idx = (s_mhist_pos - s_mhist_fill + k + MOUSE_HIST_LEN * 2) % MOUSE_HIST_LEN;
                mouse_sample_t *s = &s_mhist[idx];
                if (now - s->t_ms <= MOUSE_HIST_WINDOW_MS) {
                    ESP_LOGW(TAG, "  t-%4ums x=%4d y=%4d w=%2d",
                             (unsigned)(now - s->t_ms), s->x, s->y, s->w);
                }
            }
            s_log_cd = MOUSE_GLITCH_LOG_CD;
        }
        s_consec_sup++;
        return true;   /* caller zeroes X/Y */
    }

    /* Normal report: it becomes the new jerk reference. */
    if (s_consec_sup > 0 && diag_enabled()) {
        ESP_LOGW(TAG, "MOUSE GLITCH ended after %d suppressed report(s)", s_consec_sup);
    }
    s_consec_sup = 0;
    s_prev_fx = x;
    s_prev_fy = y;
    return false;
}

/* -------------------------------------------------------------------------
 * Mouse acceleration (pointer sensitivity).
 *
 * Slow moves stay near 1:1 for precision; fast moves amplify, so a flick
 * crosses the screen without giving up fine control. The curve is driven by
 * a single speed scalar (dominant axis + half the other -- a cheap integer
 * stand-in for vector magnitude) so diagonal motion accelerates like straight
 * motion does. The curve, the speed scalar and the fractional arithmetic all
 * live in core/mouse_settings, because the user retunes the curve at runtime
 * through settings mode and none of it needs ESP-IDF; this adapter only owns
 * the per-stream carry state and hands over each raw delta.
 *
 * Output is full-resolution: hid_mouse_report_t carries 16-bit axes, so
 * nothing is clamped or banked here. Fitting the motion into the 8-bit BLE
 * wire format -- and carrying whatever does not fit -- belongs to the output
 * adapter, which is the layer that knows how often the link can actually
 * transmit. Scaling and transmitting were tangled together before, and that
 * cost real motion: the USB side clamped to 127 per report at ~118Hz while
 * BLE could only send ~66 of those per second.
 * ------------------------------------------------------------------------- */
/* Sub-unit motion carried between reports. Only ever touched from the HID
 * interface callback, which is a single task -- no lock needed. */
static mouse_accel_state_t s_accel;

/* Buttons in the last mouse report forwarded. File scope, not function-local,
 * because the disconnect has to see it: a trackball unplugged mid-drag leaves
 * the BLE host holding that button down until something releases it. Same
 * single-task access as s_accel. */
static uint8_t s_prev_mouse_buttons = 0;

/* -------------------------------------------------------------------------
 * hid_host_interface_callback -- fires from HID background task on each
 * interface event (input report, disconnect, transfer error).
 *
 * INPUT_REPORT:
 *   Fetch raw boot report, convert to hid_keyboard_report_t, call bridge.
 *   Logs modifier byte and first key code at DEBUG level for hardware verify.
 *
 * DISCONNECTED:
 *   Release held keys/buttons now, then queue the close for usb_event_task.
 *   The next connect event re-opens and starts the device.
 *
 * TRANSFER_ERROR:
 *   Tell usb_event_task, which restarts the interface after a delay; the
 *   driver will not resubmit.
 * ------------------------------------------------------------------------- */
static void hid_host_interface_callback(hid_host_device_handle_t handle,
                                        const hid_host_interface_event_t event,
                                        void *arg)
{
    hid_host_dev_params_t params;
    esp_err_t err;

    err = hid_host_device_get_params(handle, &params);
    if (err != ESP_OK) {
        ESP_LOGE(TAG, "get_params failed in interface callback: %s",
                 esp_err_to_name(err));
        return;
    }

    switch (event) {
    case HID_HOST_INTERFACE_EVENT_INPUT_REPORT: {
        uint8_t data[64] = { 0 };
        size_t  data_len = 0;

        uint32_t report_ms = now_ms();
        s_last_usb_report_ms = report_ms;
        usb_iface_t *iface = usb_iface_find(handle);
        if (iface != NULL) {
            iface->last_report_ms = report_ms;
            iface->reports = iface->reports + 1u;
        }

        err = hid_host_device_get_raw_input_report_data(handle, data,
                                                        sizeof(data),
                                                        &data_len);
        if (err != ESP_OK) {
            ESP_LOGE(TAG, "get_raw_input_report_data failed: %s",
                     esp_err_to_name(err));
            break;
        }

        if (params.sub_class == HID_SUBCLASS_BOOT_INTERFACE &&
            params.proto == HID_PROTOCOL_KEYBOARD) {
            if (data_len < sizeof(hid_keyboard_input_report_boot_t)) {
                ESP_LOGW(TAG, "short keyboard report: %u bytes (expected %u)",
                         (unsigned)data_len,
                         (unsigned)sizeof(hid_keyboard_input_report_boot_t));
                break;
            }

            const hid_keyboard_input_report_boot_t *kb =
                (const hid_keyboard_input_report_boot_t *)data;

            hid_keyboard_report_t report;
            report.modifiers = kb->modifier.val;
            report.reserved  = 0;
            memcpy(report.keys, kb->key, sizeof(report.keys));

            hid_bridge_on_keyboard(&report);
        } else if (data_len >= 4) {
            /* Raw dump of whatever lands in the mouse branch. This device
             * exposes four interfaces -- one boot keyboard and three the
             * firmware only knows as "NONE" -- and this branch is a catch-all,
             * so any of the three can be parsed as mouse motion. Seeing the
             * bytes is how we find out which interface a key or a bad wheel
             * actually came from.
             *
             * Rate-limited per interface: the trackball reports at ~165Hz and
             * an unthrottled dump would both swamp 115200 baud and perturb the
             * timing it exists to measure. One line per interface per
             * DUMP_MIN_MS is enough to identify a key press without drowning
             * in motion.
             *
             * Worth stating plainly: if one of the NONE interfaces turns out
             * to carry keystrokes (an NKRO keyboard is often exposed exactly
             * this way), this prints them to the serial log while diagnostics
             * are on. That is why it is off by default and thrown by hand. */
            if (diag_enabled()) {
                #define DUMP_MIN_MS 500
                static uint32_t s_last_dump[8];
                uint32_t nowd = (uint32_t)(esp_timer_get_time() / 1000);
                unsigned ifn = params.iface_num < 8 ? params.iface_num : 7;
                if (nowd - s_last_dump[ifn] >= DUMP_MIN_MS) {
                    s_last_dump[ifn] = nowd;
                    ESP_LOGI(TAG, "raw iface=%u len=%u [%02x %02x %02x %02x %02x %02x]",
                             (unsigned)params.iface_num, (unsigned)data_len,
                             data[0], data[1], data[2], data[3],
                             data_len > 4 ? data[4] : 0,
                             data_len > 5 ? data[5] : 0);
                }
            }

            /* Cyboard sends 6-byte reports with a report ID prefix:
             *   byte 0: report ID (0x02 = mouse)
             *   byte 1: buttons
             *   byte 2: X (signed)
             *   byte 3: Y (signed)
             *   byte 4: vertical wheel (signed)
             *   byte 5: horizontal pan (signed)
             * For devices without a report ID, byte 0 is buttons directly. */
            int off = 0;
            if (data_len >= 5 && (data[0] == 0x01 || data[0] == 0x02 || data[0] == 0x03)) {
                off = 1;
            }

            int8_t raw_x     = (int8_t)data[off + 1];
            int8_t raw_y     = (int8_t)data[off + 2];
            int8_t raw_wheel = (data_len > (size_t)(off + 3)) ? (int8_t)data[off + 3] : 0;

            /* Sensor-glitch filter: on a spike burst, zero the movement so the
             * cursor freezes instead of flying. Buttons still forward -- a held
             * button is state, and dropping it would strand the click.
             *
             * The wheel is dropped with the movement. It is a delta, not state,
             * and this report has already been judged incoherent: there is no
             * basis for trusting one byte of it and not the others. Forwarding
             * it was deliberate once, on the assumption that scroll stayed
             * clean through a burst -- but scroll is cumulative, so a wrong
             * tick here is permanent in a way a wrong pixel is not. */
            bool was_spike = mouse_glitch_filter(raw_x, raw_y, raw_wheel);
            if (was_spike) {
                raw_x     = 0;
                raw_y     = 0;
                raw_wheel = 0;
            }

            /* Sensitivity: scale the raw deltas. Full resolution -- the output
             * adapter clamps to its wire format. */
            int16_t accel_x, accel_y;
            mouse_settings_accelerate(raw_x, raw_y, &s_accel,
                                      &accel_x, &accel_y);

#if MOUSE_TRACE
            /* TEMPORARY diagnostic -- characterise the teleport glitches the
             * jerk filter is not catching. Reports arrive at ~118Hz, which a
             * full trace would push past what 115200 baud can carry, so only
             * candidate spikes are logged; ordinary motion (raw <= ~7) is
             * silent. Remove once the filter is tuned (MOUSE_TRACE at top). */
            {
                int in_x = (int)(int8_t)data[off + 1];
                int in_y = (int)(int8_t)data[off + 2];
                if (iabs_i(in_x) >= MOUSE_TRACE_MIN || iabs_i(in_y) >= MOUSE_TRACE_MIN) {
                    ESP_LOGW(TAG, "MT %lu %d,%d s%d o%d,%d",
                             (unsigned long)(esp_timer_get_time() / 1000),
                             in_x, in_y, was_spike ? 1 : 0,
                             (int)accel_x, (int)accel_y);
                }
            }
#else
            (void)was_spike;
#endif

            /* Divide raw detents down to emitted ticks. The carry this keeps
             * is bounded, so a corrupt report can no longer bank seconds of
             * scrolling to pay out later (see core/scroll_filter.h). */
            int16_t emit_wheel = scroll_filter_step(
                raw_wheel, (uint32_t)(esp_timer_get_time() / 1000));

            /* The measurement this path never had. A rejection here is a
             * corrupt wheel byte that arrived WITHOUT tripping the X/Y spike
             * filter -- the case the glitch dump cannot see. If the runaway
             * scrolling stops and this line never prints, the bad bytes were
             * riding in on glitch bursts instead, and the dump above will show
             * them in its w= column. Either way it stops being a guess. */
            {
                static uint32_t s_last_rej = 0;
                uint32_t rej = scroll_filter_rejected();
                if (rej != s_last_rej && diag_enabled()) {
                    /* iface and the raw bytes matter: this device exposes
                     * three non-keyboard interfaces and the mouse branch is a
                     * catch-all, so a bad wheel may not be the trackball at
                     * all -- it may be another interface's report being read
                     * as a mouse. The raw dump says which. */
                    ESP_LOGW(TAG, "scroll: rejected wheel=%d iface=%u off=%d "
                                  "len=%u raw=[%02x %02x %02x %02x %02x %02x] "
                                  "total=%lu",
                             (int)raw_wheel, (unsigned)params.iface_num, off,
                             (unsigned)data_len,
                             data[0], data[1], data[2], data[3],
                             data_len > 4 ? data[4] : 0,
                             data_len > 5 ? data[5] : 0,
                             (unsigned long)rej);
                }
                s_last_rej = rej;
            }

            hid_mouse_report_t mouse;
            mouse.buttons = data[off];
            mouse.x       = accel_x;
            mouse.y       = accel_y;
            mouse.wheel   = emit_wheel;

            if (mouse.buttons || mouse.x || mouse.y || mouse.wheel ||
                s_prev_mouse_buttons != mouse.buttons) {
                hid_bridge_on_mouse(&mouse);
            }
            s_prev_mouse_buttons = mouse.buttons;
        } else if (data_len > 0 && diag_enabled()) {
            ESP_LOGI(TAG, "USB iface %u: len=%u data=[%02x %02x %02x]",
                     params.iface_num, (unsigned)data_len,
                     data[0], data_len > 1 ? data[1] : 0,
                     data_len > 2 ? data[2] : 0);
        }
        break;
    }

    case HID_HOST_INTERFACE_EVENT_DISCONNECTED: {
        usb_iface_t *iface = usb_iface_find(handle);
        if (iface != NULL) {
            iface->gone = true;   /* no restart may touch the handle now */
        }

        usb_event_t evt = {
            .kind       = USB_EVT_DISCONNECTED,
            .handle     = handle,
            .params     = params,
            .self_close = (handle == s_self_close_handle),
        };

        if (evt.self_close) {
            /* Our own close of an interface that never delivered a report:
             * nothing is held, and the mouse state below belongs to a live
             * interface. Just hand the second close to usb_event_task. */
            usb_event_post(&evt);
            break;
        }

        ESP_LOGI(TAG, "USB HID device disconnected (protocol=%s, iface=%u)",
                 s_proto_names[params.proto], (unsigned)params.iface_num);

        if (handle == s_kb_handle) {
            s_kb_lost = true;   /* the driver frees the device after this */
        }

        /* Whatever scroll carry is banked belongs to the device being
         * unplugged; the next one may not even count detents the same way. */
        scroll_filter_reset();

        /* Release now, not when usb_event_task gets to the close: the BLE
         * host must let go of any key held when the keyboard was unplugged. */
        if (params.proto == HID_PROTOCOL_KEYBOARD) {
            hid_keyboard_report_t zero = { 0 };
            hid_bridge_on_keyboard(&zero);
        }

        /* The mouse branch's interfaces: everything INPUT_REPORT does not
         * parse as the boot keyboard (same test). Their sub-unit carry
         * belongs to the device going away, and a button held at unplug would
         * stay held on the BLE host. Guarded so unplugging a keyboard on the
         * hub never releases a mouse button that is still down. */
        if (!(params.sub_class == HID_SUBCLASS_BOOT_INTERFACE &&
              params.proto == HID_PROTOCOL_KEYBOARD)) {
            s_accel = (mouse_accel_state_t){ 0 };
            if (s_prev_mouse_buttons != 0) {
                hid_mouse_report_t zero = { 0 };
                hid_bridge_on_mouse(&zero);
                s_prev_mouse_buttons = 0;
            }
        }

        /* The driver waits for a second hid_host_device_close() before it
         * forgets the interface; usb_event_task makes it. */
        usb_event_post(&evt);
        break;
    }

    case HID_HOST_INTERFACE_EVENT_TRANSFER_ERROR: {
        /* hid_host.c does NOT resubmit the IN transfer after an error, so
         * without a restart this interface is silent for good -- the frozen
         * keyboard seen in the field. usb_event_task stops and restarts it. */
        ESP_LOGW(TAG, "USB HID transfer error (protocol=%s, iface=%u)",
                 s_proto_names[params.proto], (unsigned)params.iface_num);
        const usb_event_t evt = {
            .kind   = USB_EVT_TRANSFER_ERROR,
            .handle = handle,
            .params = params,
            .at_ms  = now_ms(),
        };
        usb_event_post(&evt);
        break;
    }

    default:
        ESP_LOGW(TAG, "unhandled interface event %d", (int)event);
        break;
    }
}

/* The same interface of the same device after it enumerates again. The USB
 * address changes each time, so this is vendor, product and interface number.
 * Two identical devices share it. Reads cached descriptors, asks the device
 * nothing.
 *
 * Only for hid_host_device_callback(): hid_host_get_device_info() reads the
 * parent device without checking that it still exists, and the driver frees
 * that on this same task. On usb_event_task an unplug could get in between. */
static uint64_t usb_iface_id(hid_host_device_handle_t handle)
{
    static hid_host_dev_info_t info;   /* about 400 bytes: not on the stack */
    hid_host_dev_params_t params = { 0 };
    esp_err_t err = hid_host_device_get_params(handle, &params);
    if (err == ESP_OK) {
        err = hid_host_get_device_info(handle, &info);
    }
    if (err != ESP_OK) {
        ESP_LOGW(TAG, "iface %u: no device info (%s)", (unsigned)params.iface_num,
                 esp_err_to_name(err));
        return params.iface_num;
    }
    return ((uint64_t)info.VID << 32) | ((uint64_t)info.PID << 16) | params.iface_num;
}

/* -------------------------------------------------------------------------
 * hid_host_device_callback -- fires from HID background task when a new
 * HID device is detected. Puts the event on s_event_queue for processing
 * by usb_event_task (which can safely call blocking USB control transfers).
 * ------------------------------------------------------------------------- */
static void hid_host_device_callback(hid_host_device_handle_t handle,
                                     const hid_host_driver_event_t event,
                                     void *arg)
{
    (void)arg;

    if (event != HID_HOST_DRIVER_EVENT_CONNECTED) {
        /* Currently the only defined driver event is CONNECTED. */
        ESP_LOGW(TAG, "unhandled driver event %d", (int)event);
        return;
    }

    const usb_event_t evt = {
        .kind   = USB_EVT_CONNECTED,
        .handle = handle,
        .id     = usb_iface_id(handle),
    };
    usb_event_post(&evt);
}

/* -------------------------------------------------------------------------
 * usb_lib_task -- installs the USB Host library and handles USB bus events.
 *
 * Pinned to core 0 to keep USB DWC interrupt on the same core as USB Host.
 * Notifies the creating task once usb_host_install() succeeds so that
 * usb_hid_adapter_init() can safely call hid_host_install() immediately after.
 * ------------------------------------------------------------------------- */
static void usb_lib_task(void *arg)
{
    const usb_host_config_t host_config = {
        .skip_phy_setup = false,        /* Configure USB PHY for OTG on GPIO19/20 */
        .intr_flags     = ESP_INTR_FLAG_LEVEL1,
    };

    esp_err_t err = usb_host_install(&host_config);
    if (err != ESP_OK) {
        ESP_LOGE(TAG, "usb_host_install failed: %s", esp_err_to_name(err));
        /* Notify caller so it doesn't block forever, then self-delete */
        xTaskNotifyGive((TaskHandle_t)arg);
        vTaskDelete(NULL);
        return;
    }

    ESP_LOGI(TAG, "USB Host installed");
    /* Notify usb_hid_adapter_init() that USB Host is ready */
    xTaskNotifyGive((TaskHandle_t)arg);

    /* Handle USB library events indefinitely.
     * USB_HOST_LIB_EVENT_FLAGS_NO_CLIENTS fires if all HID clients
     * deregister (e.g., hid_host_uninstall). We don't uninstall in normal
     * operation, so this loop runs for the lifetime of the firmware. */
    while (true) {
        uint32_t event_flags;
        usb_host_lib_handle_events(portMAX_DELAY, &event_flags);

        if (event_flags & USB_HOST_LIB_EVENT_FLAGS_NO_CLIENTS) {
            ESP_LOGI(TAG, "USB Host: no clients, freeing all devices");
            usb_host_device_free_all();
            break;
        }
    }

    ESP_LOGI(TAG, "USB Host shutting down");
    vTaskDelay(pdMS_TO_TICKS(10)); /* Allow clients to clean up */
    usb_host_uninstall();
    vTaskDelete(NULL);
}

/* -------------------------------------------------------------------------
 * Root-port power cycle: the software version of a replug.
 *
 * It cannot cut the keyboard's power -- VBUS is wired to 5V -- but it drops
 * every device on the port and makes the hub and keyboard enumerate again.
 * ------------------------------------------------------------------------- */
static void cycle_root_port_with_hook(void (*after_power_off)(void))
{
    esp_err_t off = usb_host_lib_set_root_port_power(false);
    if (after_power_off != NULL) {
        after_power_off();
    }
    vTaskDelay(pdMS_TO_TICKS(500));

    /* A port left off means a dark keyboard, so do not stop at one try. */
    uint32_t first_try_ms = now_ms();
    unsigned tries = 1;
    esp_err_t on = usb_host_lib_set_root_port_power(true);
    while (on != ESP_OK && usb_power_on_should_retry(first_try_ms, now_ms())) {
        if (tries == 1) {
            ESP_LOGW(TAG, "USB port power on failed: %s -- retrying",
                     esp_err_to_name(on));
        }
        vTaskDelay(pdMS_TO_TICKS(USB_POWER_ON_RETRY_MS));
        on = usb_host_lib_set_root_port_power(true);
        tries++;
    }

    if (off != ESP_OK || on != ESP_OK) {
        ESP_LOGE(TAG, "USB port power cycle: off=%s on=%s (%u tries)",
                 esp_err_to_name(off), esp_err_to_name(on), tries);
    } else if (tries > 1) {
        ESP_LOGW(TAG, "USB port powered on after %u tries", tries);
    }
}

static void cycle_root_port(void)
{
    cycle_root_port_with_hook(NULL);
}

/* Every cycle after boot, on usb_event_task (the owner of s_health): the
 * keyboard gets time to enumerate before it is judged missing. */
static void cycle_port_at_runtime(void)
{
    cycle_root_port();
    usb_health_port_powered(&s_health, now_ms());
}

/* A pre-cycle report unseen by the watchdog must not clear this cycle. */
static void cycle_after_fault(void)
{
    s_health.last_report_ms = s_last_usb_report_ms;
    usb_health_record_cycle(&s_health);
    cycle_port_at_runtime();
}

/* -------------------------------------------------------------------------
 * Evidence for a frozen keyboard. Only reads: no USB requests, no register
 * writes. Everything is in RAM before the first line is printed, because the
 * lines take a good part of a second on the UART. README has how to read it.
 * ------------------------------------------------------------------------- */
static void usb_log_evidence(const char *prefix)
{
    uint32_t reports[USB_RESTART_SLOTS];
    uint32_t age_ms[USB_RESTART_SLOTS];
    int64_t  uptime_ms = esp_timer_get_time() / 1000;
    uint32_t probes_ok = usb_probe_stats_ok_count(&s_probe_stats, s_last_usb_report_ms);

    for (int i = 0; i < USB_RESTART_SLOTS; i++) {
        reports[i] = s_ifaces[i].reports;
        uint32_t last_ms = s_ifaces[i].last_report_ms;   /* before the clock */
        age_ms[i] = now_ms() - last_ms;
    }
    usb_snapshot_capture();

    ESP_LOGW(TAG, "%s uptime_ms=%" PRId64 " probes_ok_since_report=%" PRIu32
                  " slowest_ok_probe_ms=%" PRIu32,
             prefix, uptime_ms, probes_ok, s_probe_stats.slowest_ms);
    for (int i = 0; i < USB_RESTART_SLOTS; i++) {
        if (s_ifaces[i].handle == NULL) {
            continue;
        }
        if (reports[i] == 0) {
            ESP_LOGW(TAG, "%s iface=%u reports=0", prefix,
                     (unsigned)s_ifaces[i].iface_num);
        } else {
            ESP_LOGW(TAG, "%s iface=%u reports=%" PRIu32 " ms_since_report=%" PRIu32,
                     prefix, (unsigned)s_ifaces[i].iface_num, reports[i], age_ms[i]);
        }
    }
    usb_snapshot_print(prefix);
}

void usb_hid_adapter_trigger_diag_recover(void)
{
    const usb_event_t evt = { .kind = USB_EVT_DIAG_RECOVER };
    if (!s_event_queue || xQueueSend(s_event_queue, &evt, pdMS_TO_TICKS(100)) != pdTRUE) {
        ESP_LOGE(TAG, "Cannot queue manual USB recovery");
    }
}

static void usb_on_diag_recover(void)
{
    ESP_LOGW(TAG, "=== MANUAL DIAGNOSTIC DUMP (BOOT button) ===");
    usb_log_evidence("USB_BASELINE");   /* before GET_PROTOCOL disturbs the bus */
    uint32_t last = s_last_usb_report_ms;
    uint64_t uptime = esp_timer_get_time() / 1000;
    ESP_LOGI(TAG, "uptime_ms=%" PRIu64 " ms_since_last_usb_report=%" PRIu32,
             uptime, (uint32_t)uptime - last);
    usb_host_lib_info_t info;
    esp_err_t err = usb_host_lib_info(&info);
    if (err == ESP_OK) {
        ESP_LOGI(TAG, "USB devices on bus=%d", info.num_devices);
    } else {
        ESP_LOGE(TAG, "USB bus query failed: %s", esp_err_to_name(err));
    }
    ESP_LOGI(TAG, "kb handle=%p lost=%d probe_supported=%d health fails=%u cycles=%u",
             (void *)s_kb_handle, s_kb_lost, s_probe_supported, s_health.fails, s_health.cycles);
    ble_hid_adapter_log_diag();
    if (s_kb_handle && !s_kb_lost) {
        hid_report_protocol_t proto;
        err = hid_class_request_get_protocol(s_kb_handle, &proto);
        ESP_LOGI(TAG, "GET_PROTOCOL=%s protocol=%d", esp_err_to_name(err),
                 err == ESP_OK ? (int)proto : -1);
    } else {
        ESP_LOGW(TAG, "GET_PROTOCOL unavailable: keyboard missing");
    }
    ESP_LOGW(TAG, "=== END DIAGNOSTIC DUMP | cycling USB root port ===");
    cycle_after_fault();
}

/* Close an interface usb_event_task opened, outside an unplug. The driver
 * calls our DISCONNECTED callback from inside this close (on this task), and
 * that callback queues the second close. */
static bool usb_self_close(hid_host_device_handle_t handle)
{
    s_self_close_handle = handle;
    esp_err_t err = hid_host_device_close(handle);
    s_self_close_handle = NULL;
    if (err != ESP_OK) {
        ESP_LOGW(TAG, "hid_host_device_close failed: %s", esp_err_to_name(err));
    }
    return err == ESP_OK;
}

/* -------------------------------------------------------------------------
 * Slots of started interfaces, shared by s_restart and s_ifaces.
 * ------------------------------------------------------------------------- */

/* Before the start, so the first report or error already finds the slot. */
static bool usb_iface_add(hid_host_device_handle_t handle, uint8_t iface_num,
                          uint64_t id)
{
    int slot = usb_restart_connect(&s_restart, handle, id);
    if (slot < 0) {
        return false;
    }
    usb_iface_t *iface = &s_ifaces[slot];
    iface->reports = 0;
    iface->last_report_ms = 0;
    iface->gone = false;
    iface->iface_num = iface_num;
    iface->handle = handle;   /* last: the HID callback looks for this */
    return true;
}

static void usb_iface_remove(hid_host_device_handle_t handle)
{
    usb_iface_t *iface = usb_iface_find(handle);
    if (iface != NULL) {
        iface->handle = NULL;
    }
    usb_restart_disconnect(&s_restart, handle);
}

/* -------------------------------------------------------------------------
 * USB_EVT_CONNECTED: open, filter, configure and start one interface.
 * ------------------------------------------------------------------------- */
static void usb_on_connected(hid_host_device_handle_t handle, uint64_t id)
{
    hid_host_dev_params_t params;
    esp_err_t err = hid_host_device_get_params(handle, &params);
    if (err != ESP_OK) {
        ESP_LOGE(TAG, "get_params failed in event task: %s",
                 esp_err_to_name(err));
        return;
    }

    ESP_LOGI(TAG, "USB HID device connected (protocol=%s, addr=%u, iface=%u)",
             s_proto_names[params.proto], params.addr, params.iface_num);
    s_hid_seen = true;

    /* Open the interface and register the input/disconnect callback */
    const hid_host_device_config_t dev_config = {
        .callback     = hid_host_interface_callback,
        .callback_arg = NULL,
    };

    err = hid_host_device_open(handle, &dev_config);
    if (err != ESP_OK) {
        ESP_LOGE(TAG, "hid_host_device_open failed: %s",
                 esp_err_to_name(err));
        return;
    }

    /* Only 8 host channels: a NONE interface is started only if its report
     * descriptor says mouse or keyboard. Boot keyboard and mouse interfaces
     * are always started. The descriptor buffer belongs to the driver and is
     * freed by the close, so everything is read out of it before that. */
    if (params.proto == HID_PROTOCOL_NONE) {
        size_t desc_len = 0;
        const uint8_t *desc = hid_host_get_report_descriptor(handle, &desc_len);
        if (desc == NULL) {
            ESP_LOGW(TAG, "iface %u: report descriptor unavailable -- starting it anyway",
                     (unsigned)params.iface_num);
        } else {
            uint16_t usage_page = 0;
            hid_desc_type_t type = hid_desc_classify(desc, desc_len, &usage_page);
            if (type == HID_DESC_OTHER) {
                ESP_LOGI(TAG, "iface %u: skipped (usage_page=0x%04x, not mouse/keyboard) "
                              "-- closing to free its host channel",
                         (unsigned)params.iface_num, (unsigned)usage_page);
                if (usb_self_close(handle) && usage_page == VIAL_RGB_USAGE_PAGE) {
                    vial_rgb_adapter_attach(params.addr, params.iface_num);
                }
                return;
            }
            ESP_LOGI(TAG, "iface %u: report descriptor is %s (usage_page=0x%04x)",
                     (unsigned)params.iface_num,
                     type == HID_DESC_MOUSE ? "mouse" : "keyboard",
                     (unsigned)usage_page);
        }
    }

    /* For boot-subclass devices, force boot protocol so report format is
     * the fixed 8-byte structure we parse. Devices default to report
     * protocol on power-up; without this they may send variable-length
     * report-protocol data we can't parse without a report descriptor. */
    if (params.sub_class == HID_SUBCLASS_BOOT_INTERFACE) {
        err = hid_class_request_set_protocol(handle, HID_REPORT_PROTOCOL_BOOT);
        if (err != ESP_OK) {
            ESP_LOGW(TAG, "set_protocol(BOOT) failed: %s (continuing)",
                     esp_err_to_name(err));
            /* Non-fatal: device may already be in boot protocol.
             * Continue and attempt to start -- reports will reveal
             * whether the protocol is correct. */
        }

        /* Suppress repeated reports when no key is held.
         * Idle rate 0 = only send reports on state change (HID spec 7.2.4).
         * This reduces bridge load; report_id=0 applies to all inputs. */
        if (params.proto == HID_PROTOCOL_KEYBOARD) {
            err = hid_class_request_set_idle(handle, 0, 0);
            if (err != ESP_OK) {
                ESP_LOGW(TAG, "set_idle failed: %s (non-fatal)",
                         esp_err_to_name(err));
            }
        }
    }

    if (!usb_iface_add(handle, params.iface_num, id)) {
        /* More interfaces than host channels: the open should have failed. */
        ESP_LOGE(TAG, "iface %u: no free slot -- not started", (unsigned)params.iface_num);
        usb_self_close(handle);
        return;
    }

    /* Begin receiving input reports. The interface callback will fire
     * for each report from this point on. */
    err = hid_host_device_start(handle);
    if (err != ESP_OK) {
        ESP_LOGE(TAG, "hid_host_device_start failed: %s",
                 esp_err_to_name(err));
        usb_iface_remove(handle);
        /* Close on start failure to avoid a leaked open handle */
        usb_self_close(handle);
        return;
    }

    ESP_LOGI(TAG, "USB HID device started (protocol=%s, iface=%u)",
             s_proto_names[params.proto], (unsigned)params.iface_num);

    if (params.sub_class == HID_SUBCLASS_BOOT_INTERFACE &&
        params.proto == HID_PROTOCOL_KEYBOARD) {
        s_kb_handle = handle;
        s_kb_lost = false;
        s_probe_stats = (usb_probe_stats_t){ 0 };
        s_baseline_due = true;

        /* The health probe is GET_PROTOCOL. Try it once now: a keyboard that
         * STALLs it (the driver reports ESP_ERR_INVALID_RESPONSE, or
         * ESP_ERR_INVALID_SIZE for the empty reply) would read as frozen on
         * every probe and get its port cycled for nothing. A timeout here is
         * not "unsupported" -- it is exactly what the probe watches for. */
        hid_report_protocol_t proto;
        err = hid_class_request_get_protocol(handle, &proto);
        if (err == ESP_OK) {
            s_probe_supported = true;
            /* A live keyboard after (re)connect: clear failures and cycles
             * left over from before, so a later deliberate unplug reads as
             * an unplug and never as "did not come back" -> reboot. */
            usb_health_on_probe(&s_health, true);
        } else if (err == ESP_ERR_INVALID_RESPONSE || err == ESP_ERR_INVALID_SIZE) {
            s_probe_supported = false;
            /* Nothing can be judged on this keyboard; start clean so an
             * unplug later is not counted against a past cycle. */
            usb_health_init(&s_health);
            ESP_LOGW(TAG, "keyboard rejects GET_PROTOCOL (%s) -- USB health "
                          "probing disabled for it", esp_err_to_name(err));
        } else {
            s_probe_supported = true;
            ESP_LOGW(TAG, "GET_PROTOCOL on connect failed: %s "
                          "(health probing stays on)", esp_err_to_name(err));
        }
    }
}

/* -------------------------------------------------------------------------
 * USB_EVT_DISCONNECTED: the second close, which frees the interface.
 * ------------------------------------------------------------------------- */
static void usb_on_disconnected(const usb_event_t *evt)
{
    usb_iface_remove(evt->handle);   /* also cancels a pending restart */
    if (evt->handle == s_kb_handle) {
        s_kb_handle = NULL;
        s_kb_lost = false;
    }
    esp_err_t err = hid_host_device_close(evt->handle);
    if (err != ESP_OK) {
        ESP_LOGW(TAG, "hid_host_device_close (iface=%u) failed: %s",
                 (unsigned)evt->params.iface_num, esp_err_to_name(err));
    }
}

/* -------------------------------------------------------------------------
 * Transfer errors: the driver left the IN transfer dead. The policy
 * (core/usb_recovery.h) says when to restart it and when to stop trying.
 * ------------------------------------------------------------------------- */
static void usb_transfer_failed(const usb_iface_t *iface, uint32_t at_ms)
{
    switch (usb_restart_on_error(&s_restart, iface->handle, at_ms)) {
    case USB_RESTART_IGNORE:
    case USB_RESTART_LATER:     /* usb_event_task wakes up for the deadline */
        break;
    case USB_RESTART_CYCLE:
        ESP_LOGW(TAG, "iface %u: still failing after %u restarts -- power-cycling "
                      "the USB port", (unsigned)iface->iface_num, USB_RESTART_MAX);
        cycle_after_fault();
        break;
    case USB_RESTART_GIVE_UP:
        ESP_LOGE(TAG, "iface %u: still failing after %u USB port power cycles -- "
                      "left stopped until it is connected again",
                 (unsigned)iface->iface_num, USB_HEALTH_MAX_CYCLES);
        if (iface->handle == s_kb_handle) {
            /* Those cycles must not count towards a reboot later on. */
            usb_health_init(&s_health);
        }
        break;
    }
}

static void usb_on_transfer_error(const usb_event_t *evt)
{
    const usb_iface_t *iface = usb_iface_find(evt->handle);
    if (iface == NULL || iface->gone) {
        /* Closed, or its DISCONNECTED is in the queue behind this. */
        ESP_LOGI(TAG, "iface %u is gone -- not restarting",
                 (unsigned)evt->params.iface_num);
        return;
    }
    usb_transfer_failed(iface, evt->at_ms);
}

/* Restart the one interface whose deadline has passed longest ago, if any.
 * One per call, so queued events get their turn in between. */
static void usb_restart_due_iface(void)
{
    int slot = usb_restart_take_due(&s_restart, now_ms());
    if (slot < 0 || s_ifaces[slot].gone) {
        return;
    }
    const usb_iface_t *iface = &s_ifaces[slot];

    esp_err_t stop = hid_host_device_stop(iface->handle);
    if (stop == ESP_ERR_INVALID_STATE || stop == ESP_ERR_NOT_FOUND) {
        /* Not started any more: it is being closed, its DISCONNECTED is on
         * the way. Nothing to restart. */
        ESP_LOGI(TAG, "iface %u no longer active (%s) -- not restarting",
                 (unsigned)iface->iface_num, esp_err_to_name(stop));
        return;
    }
    esp_err_t start = (stop == ESP_OK) ? hid_host_device_start(iface->handle) : stop;
    if (start == ESP_OK) {
        ESP_LOGI(TAG, "iface %u restarted (%u of %u)", (unsigned)iface->iface_num,
                 (unsigned)s_restart.slots[slot].errors, USB_RESTART_MAX);
        return;
    }
    if (iface->gone) {
        return;   /* unplugged between the stop and the start */
    }
    /* Counts as the next error in a row, so it waits longer and is bounded
     * the same way. An unplug still on its way cancels it. */
    ESP_LOGW(TAG, "iface %u restart failed (stop=%s start=%s)",
             (unsigned)iface->iface_num, esp_err_to_name(stop),
             stop == ESP_OK ? esp_err_to_name(start) : "skipped");
    usb_transfer_failed(iface, now_ms());
}

/* Pass on the reports the HID callback has counted. Runs before each event
 * is handled: a report that came before an error must clear the count first. */
static void usb_sync_reports(void)
{
    for (int i = 0; i < USB_RESTART_SLOTS; i++) {
        if (s_ifaces[i].handle != NULL) {
            usb_restart_on_reports(&s_restart, i, s_ifaces[i].reports);
        }
    }
}

/* -------------------------------------------------------------------------
 * USB_EVT_HEALTH_PROBE: is the idle keyboard alive or frozen?
 * ------------------------------------------------------------------------- */
static usb_probe_outcome_t usb_probe_outcome(esp_err_t err)
{
    switch (err) {
    case ESP_OK:
    case ESP_ERR_INVALID_RESPONSE:   /* STALL */
    case ESP_ERR_INVALID_SIZE:       /* empty reply */
        return USB_PROBE_ANSWERED;
    case ESP_ERR_TIMEOUT:
        return USB_PROBE_TIMEOUT;
    case ESP_ERR_NOT_FINISHED:
        return USB_PROBE_PENDING;
    default:
        return USB_PROBE_FAILED;
    }
}

/* Ask the keyboard and judge the result. */
static usb_health_action_t usb_probe_keyboard(void)
{
    hid_report_protocol_t proto;
    uint32_t asked_ms = now_ms();
    esp_err_t err = hid_class_request_get_protocol_timeout(s_kb_handle, &proto,
                                                           USB_HEALTH_PROBE_TIMEOUT_MS);
    uint32_t ended_ms = now_ms();
    if (s_kb_lost) {
        return USB_HEALTH_NONE;  /* unplugged while GET_PROTOCOL blocked */
    }
    /* The probe blocks (up to its timeout). Re-read the report time now: input
     * that arrived meanwhile proves the keyboard alive, and the policy then
     * resets instead of counting a failure. */
    uint32_t last_report_ms = s_last_usb_report_ms;
    bool input_arrived = last_report_ms != s_health.last_report_ms;

    if (err == ESP_OK) {
        usb_probe_stats_ok(&s_probe_stats, ended_ms - asked_ms, last_report_ms);
        if (s_baseline_due && !input_arrived) {
            s_baseline_due = false;
            usb_log_evidence("USB_BASELINE");
        }
    }

    usb_health_action_t action = usb_health_judge_probe(
        &s_health, usb_probe_outcome(err), asked_ms, ended_ms, last_report_ms);

    if (err != ESP_OK && input_arrived) {
        ESP_LOGI(TAG, "USB health probe failed (%s) but input arrived "
                      "during it -- keyboard is alive", esp_err_to_name(err));
    } else if (err != ESP_OK && action == USB_HEALTH_NONE) {
        ESP_LOGW(TAG, "USB health probe: %s (failures=%u, cycles=%u)",
                 esp_err_to_name(err), (unsigned)s_health.fails,
                 (unsigned)s_health.cycles);
    }
    return action;
}

static void usb_on_health_probe(void)
{
    if (!usb_health_should_probe(&s_health, now_ms(), s_last_usb_report_ms)) {
        return;   /* reports flowed since the probe was queued */
    }

    if (usb_restart_is_stopped(&s_restart, s_kb_handle)) {
        return;   /* given up after transfer errors: wait for a new connect */
    }

    usb_health_action_t action;
    if (s_kb_handle == NULL || s_kb_lost) {
        action = usb_health_judge_missing(&s_health, now_ms());
    } else if (!s_probe_supported) {
        return;
    } else {
        action = usb_probe_keyboard();
    }

    if (action != USB_HEALTH_NONE) {
        usb_log_evidence("USB_FREEZE");   /* the cycle destroys it */
        (void)usb_hub_probe_run();        /* after register capture, before recovery */
    }

    switch (action) {
    case USB_HEALTH_NONE:
        break;
    case USB_HEALTH_CYCLE:
        ESP_LOGW(TAG, "USB keyboard unresponsive -- power-cycling the USB port "
                      "(cycle %u of %u)",
                 (unsigned)s_health.cycles, (unsigned)USB_HEALTH_MAX_CYCLES);
        if (usb_hub_probe_is_inflight()) {
            cycle_root_port_with_hook(usb_hub_probe_after_power_off);
            usb_health_port_powered(&s_health, now_ms());
        } else {
            cycle_port_at_runtime();
        }
        break;
    case USB_HEALTH_REBOOT:
        ESP_LOGE(TAG, "USB keyboard still unresponsive after %u port power cycles "
                      "-- rebooting", (unsigned)USB_HEALTH_MAX_CYCLES);
        vTaskDelay(pdMS_TO_TICKS(100));   /* let the log line drain */
        esp_restart();
        break;
    }
}

/* -------------------------------------------------------------------------
 * Lifecycle overflow: a CONNECTED, DISCONNECTED or TRANSFER_ERROR was lost.
 *
 * Handled only once the queue is empty, so every event that did make it in
 * (in particular the second closes of interfaces already unplugged) is
 * processed against live handles first. The port cycle then drops every
 * device and makes it enumerate again, replacing whatever the lost event
 * would have done.
 * ------------------------------------------------------------------------- */
static void usb_check_lifecycle_overflow(void)
{
    if (!s_lifecycle_overflow || uxQueueMessagesWaiting(s_event_queue) != 0) {
        return;
    }
    s_lifecycle_overflow = false;
    ESP_LOGE(TAG, "USB lifecycle event(s) were dropped on a full queue -- "
                  "power-cycling the USB port to re-enumerate all devices");

    /* First the second closes the dropped DISCONNECTEDs owed: nothing else
     * will ever free those interfaces. Each one is in WAIT_USER_DELETION, so
     * this close only removes it from the driver's list. */
    while (true) {
        hid_host_device_handle_t handle = NULL;
        taskENTER_CRITICAL(&s_lost_close_mux);
        if (s_lost_close_count > 0) {
            handle = s_lost_close[--s_lost_close_count];
        }
        taskEXIT_CRITICAL(&s_lost_close_mux);
        if (handle == NULL) {
            break;
        }
        if (handle == s_kb_handle) {
            s_kb_handle = NULL;
            s_kb_lost = false;
        }
        usb_iface_remove(handle);
        esp_err_t err = hid_host_device_close(handle);
        if (err != ESP_OK) {
            ESP_LOGW(TAG, "close of dropped-DISCONNECTED iface failed: %s",
                     esp_err_to_name(err));
        }
    }

    /* Then the cycle: replaces any dropped CONNECTED (never started) or
     * TRANSFER_ERROR (silent IN pipe) by dropping and re-enumerating every
     * device still attached. */
    cycle_port_at_runtime();
}

/* -------------------------------------------------------------------------
 * usb_event_task -- the single owner of interface lifecycle (see top).
 * ------------------------------------------------------------------------- */
static void usb_handle_event(const usb_event_t *evt)
{
    switch (evt->kind) {
    case USB_EVT_CONNECTED:
        usb_on_connected(evt->handle, evt->id);
        break;
    case USB_EVT_DISCONNECTED:
        usb_on_disconnected(evt);
        break;
    case USB_EVT_TRANSFER_ERROR:
        usb_on_transfer_error(evt);
        break;
    case USB_EVT_DIAG_RECOVER:
        usb_on_diag_recover();
        break;
    case USB_EVT_HEALTH_PROBE:
        usb_on_health_probe();
        s_probe_pending = false;   /* only now: it has been judged */
        break;
    }
}

static void usb_event_task(void *arg)
{
    (void)arg;
    usb_event_t evt;

    usb_health_init(&s_health);
    usb_restart_init(&s_restart);

    while (true) {
        /* Bounded wait, so a lifecycle overflow is acted on even if the
         * backlog drained before the flag was seen. It ends early when a
         * restart is due; rounded up to whole ticks, or the last few ms
         * before a deadline would be a busy loop. */
        uint32_t wait_ms = usb_restart_wait_ms(&s_restart, now_ms(), USB_HEALTH_POLL_MS);
        TickType_t ticks = (wait_ms + portTICK_PERIOD_MS - 1) / portTICK_PERIOD_MS;
        bool received = xQueueReceive(s_event_queue, &evt, ticks) == pdTRUE;

        usb_sync_reports();
        usb_hub_probe_poll();
        if (received) {
            usb_handle_event(&evt);
        }
        usb_restart_due_iface();
        usb_check_lifecycle_overflow();
    }
}

/* -------------------------------------------------------------------------
 * usb_watchdog_task -- recover a keyboard that never comes up, or freezes.
 *
 * Boot: a target switch reboots without cutting VBUS, and now and then the
 * hub re-enumerates while the keyboard behind it stays dark. The root port
 * is power-cycled a few times; if that does not help it gives up and says
 * to replug.
 *
 * Runtime: the task keeps running. Every USB_HEALTH_POLL_MS, once a HID
 * device has been seen and the report stream has been quiet for
 * USB_HEALTH_IDLE_MS, it queues a health probe for usb_event_task, which
 * owns the keyboard handle and does the actual check.
 * ------------------------------------------------------------------------- */
static void usb_watchdog_task(void *arg)
{
    (void)arg;
    usb_recovery_t rec;
    usb_recovery_init(&rec, now_ms());

    bool booting = true;
    while (booting) {
        vTaskDelay(pdMS_TO_TICKS(500));

        uint8_t addrs[8];
        int n = 0;
        if (usb_host_device_addr_list_fill(sizeof(addrs), addrs, &n) != ESP_OK) {
            n = 0;
        }

        switch (usb_recovery_poll(&rec, now_ms(), s_hid_seen, n)) {
        case USB_RECOVERY_WAIT:
            break;
        case USB_RECOVERY_CYCLE:
            ESP_LOGW(TAG, "%d USB device(s) on the bus but no keyboard after %u ms "
                     "-- power-cycling the USB port (attempt %u of %u)",
                     n, USB_RECOVERY_WAIT_MS, rec.attempts, USB_RECOVERY_MAX_ATTEMPTS);
            cycle_root_port();
            break;
        case USB_RECOVERY_GIVE_UP:
            ESP_LOGE(TAG, "keyboard still missing after %u USB port power cycles "
                     "-- unplug and replug the keyboard", USB_RECOVERY_MAX_ATTEMPTS);
            booting = false;
            break;
        case USB_RECOVERY_DONE:
            if (rec.attempts > 0) {
                ESP_LOGW(TAG, "keyboard recovered after %u USB port power cycle(s)",
                         rec.attempts);
            }
            booting = false;
            break;
        }
    }

    usb_debug_logging(false);

    while (true) {
        vTaskDelay(pdMS_TO_TICKS(USB_HEALTH_POLL_MS));

        if (!s_hid_seen || s_probe_pending ||
            !usb_health_is_idle(now_ms(), s_last_usb_report_ms)) {
            continue;
        }
        s_probe_pending = true;
        const usb_event_t evt = { .kind = USB_EVT_HEALTH_PROBE };
        if (xQueueSend(s_event_queue, &evt, 0) != pdTRUE) {
            /* Busy with lifecycle events; the next poll tries again. */
            s_probe_pending = false;
        }
    }
}

/* -------------------------------------------------------------------------
 * usb_hid_adapter_init -- public entry point.
 *
 * Creates the event queue and three background tasks, then returns.
 * app_main can proceed (or return) after calling this; the tasks run
 * independently for the lifetime of the firmware.
 * ------------------------------------------------------------------------- */
void usb_hid_adapter_init(void)
{
    usb_debug_logging(true);

    /* Create the event queue before starting tasks that post to it */
    s_event_queue = xQueueCreate(USB_EVENT_QUEUE_LEN, sizeof(usb_event_t));
    configASSERT(s_event_queue != NULL);

    /* Start the USB library task and wait for it to finish installing the
     * USB Host library before we call hid_host_install(). */
    BaseType_t created = xTaskCreatePinnedToCore(
        usb_lib_task,
        "usb_lib",
        4096,
        xTaskGetCurrentTaskHandle(), /* arg = handle to notify on ready */
        2,
        NULL,
        0 /* Core 0 -- USB DWC interrupt must match task core */
    );
    configASSERT(created == pdTRUE);

    /* Block until usb_lib_task signals that usb_host_install() returned.
     * Timeout of 2 seconds; if USB Host doesn't start in 2s something is
     * fundamentally wrong with the hardware or config. */
    uint32_t notified = ulTaskNotifyTake(pdTRUE, pdMS_TO_TICKS(2000));
    if (!notified) {
        ESP_LOGE(TAG, "USB Host install timed out -- USB adapter will not function");
        return;
    }

    /* Install the HID class driver with a background task so report events
     * and the device callback fire from a dedicated FreeRTOS task context
     * rather than from the USB library interrupt. */
    const hid_host_driver_config_t hid_config = {
        .create_background_task = true,
        .task_priority          = 5,
        .stack_size             = 4096,
        .core_id                = 0,
        .callback               = hid_host_device_callback,
        .callback_arg           = NULL,
    };

    esp_err_t err = hid_host_install(&hid_config);
    if (err != ESP_OK) {
        ESP_LOGE(TAG, "hid_host_install failed: %s -- USB adapter disabled",
                 esp_err_to_name(err));
        return;
    }

    /* Dedicated diagnostic client for external-hub EP0 GET_STATUS on USB_FREEZE. */
    usb_hub_probe_init();

    /* Start the event processing task that handles device open/start */
    created = xTaskCreatePinnedToCore(
        usb_event_task,
        "usb_events",
        4096,
        NULL,
        4,
        NULL,
        0
    );
    configASSERT(created == pdTRUE);

    created = xTaskCreatePinnedToCore(usb_watchdog_task, "usb_watchdog",
                                      3072, NULL, 1, NULL, 0);
    configASSERT(created == pdTRUE);

    ESP_LOGI(TAG, "USB HID adapter ready -- waiting for device");
}
