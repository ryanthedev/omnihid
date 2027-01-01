/*
 * test_usb_freeze_path.c -- exercises the production usb_hid_adapter.c paths
 * for USB_BASELINE (healthy + BOOT button), USB_FREEZE with hub probe
 * (snapshot-before-probe ordering, hub timeout -> power-off -> pump -> power-on
 * retry), ESP_ERR_NOT_FINISHED -> USB_PROBE_PENDING, and resumed input after
 * re-enumeration.
 */

#include "unity.h"
#include <setjmp.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>

#include "adapters/usb_hid_adapter.c"

/* ---- Event trace recorder ----------------------------------------------- */

typedef enum {
    ACT_SNAP_CAPTURE = 1,
    ACT_SNAP_PRINT_BASELINE,
    ACT_SNAP_PRINT_FREEZE,
    ACT_HUB_PROBE_RUN,
    ACT_PORT_POWER_OFF,
    ACT_HUB_AFTER_POWER_OFF,
    ACT_PORT_POWER_ON,
    ACT_REBOOT,
} action_t;

static action_t s_actions[32];
static int s_action_count;

static void record_action(action_t a)
{
    if (s_action_count < 32) {
        s_actions[s_action_count++] = a;
    }
}

/* ---- Fakes -------------------------------------------------------------- */

struct hid_interface { int index; };
static struct hid_interface s_dummy_kb, devices[USB_LOST_CLOSE_MAX + USB_RESTART_SLOTS + 1];
static esp_err_t params_rc, open_rc, start_rc, stop_rc, close_rc, info_rc, setup_rc;
static esp_err_t install_rc, hid_install_rc, off_rc;
static int starts, closes, attaches, tasks, notifications, deletes, pumps, frees, uninstalls;
static int sends, receives, queue_full, waiting, polls, scans, enumerate_at, debug_calls;
static bool notify_ready, unplug_at_start, lost_during_probe, input_during_probe, watchdog;
static usb_event_t queued;
static uint8_t *descriptor;
static size_t descriptor_len;
static jmp_buf end_task;
static int64_t s_time_us;
static esp_err_t s_get_proto_err;
static hid_report_protocol_t s_get_proto_val;
static int s_get_proto_delay_ms;
static bool s_hub_inflight;
static usb_hub_probe_result_t s_hub_probe_res;
static int s_power_on_fail_count;
static int s_kb_reports_forwarded;
static hid_host_dev_params_t s_mock_params;
static uint8_t s_mock_report[8];
static size_t s_report_len;
static esp_err_t s_report_err;
static int s_mouse_count;
static hid_mouse_report_t s_mouse;

int64_t esp_timer_get_time(void) { return s_time_us; }
void vTaskDelay(TickType_t ticks)
{
    s_time_us += (int64_t)ticks * 1000;
    if (watchdog && ticks == USB_HEALTH_POLL_MS) {
        if (++polls > 5) longjmp(end_task, 1);
        s_hid_seen = polls > 1;
        if (polls == 2) s_last_usb_report_ms = now_ms();
        queue_full = polls == 3;
    }
}
void esp_restart(void) { record_action(ACT_REBOOT); }
void esp_log_level_set(const char *tag, esp_log_level_t level) { (void)tag; if (level == ESP_LOG_DEBUG) debug_calls++; }
TaskHandle_t xTaskGetCurrentTaskHandle(void) { return NULL; }
void xTaskNotifyGive(TaskHandle_t task) { (void)task; notifications++; }
uint32_t ulTaskNotifyTake(int clear, TickType_t timeout) { (void)clear; (void)timeout; return notify_ready; }
void vTaskDelete(TaskHandle_t task) { (void)task; deletes++; }
BaseType_t xTaskCreatePinnedToCore(void (*fn)(void *), const char *name,
                                   unsigned stack, void *arg, unsigned priority,
                                   TaskHandle_t *out, int core)
{
    tasks++;
    (void)fn; (void)name; (void)stack; (void)arg; (void)priority; (void)out; (void)core;
    return pdPASS;
}
QueueHandle_t xQueueCreate(unsigned length, size_t item_size) { (void)length; (void)item_size; return (QueueHandle_t)1; }
BaseType_t xQueueSend(QueueHandle_t q, const void *item, TickType_t t)
{
    (void)q; (void)t;
    sends++;
    if (queue_full) return pdFALSE;
    memcpy(&queued, item, sizeof(queued));
    return pdTRUE;
}
BaseType_t xQueueReceive(QueueHandle_t q, void *item, TickType_t t)
{
    (void)q; (void)t;
    if (++receives > 2) longjmp(end_task, 1);
    if (receives == 2) return pdFALSE;
    memcpy(item, &queued, sizeof(queued));
    return pdTRUE;
}
unsigned uxQueueMessagesWaiting(QueueHandle_t q) { (void)q; return waiting; }

void usb_snapshot_capture(void) { record_action(ACT_SNAP_CAPTURE); }
void usb_snapshot_print(const char *prefix)
{
    if (strcmp(prefix, "USB_FREEZE") == 0) {
        record_action(ACT_SNAP_PRINT_FREEZE);
    } else {
        record_action(ACT_SNAP_PRINT_BASELINE);
    }
}

void usb_hub_probe_init(void) {}
void usb_hub_probe_poll(void) {}
bool usb_hub_probe_is_inflight(void) { return s_hub_inflight; }
usb_hub_probe_result_t usb_hub_probe_run(void)
{
    record_action(ACT_HUB_PROBE_RUN);
    if (s_hub_probe_res == USB_HUB_PROBE_TIMEOUT) {
        s_hub_inflight = true;
    }
    return s_hub_probe_res;
}
void usb_hub_probe_after_power_off(void)
{
    record_action(ACT_HUB_AFTER_POWER_OFF);
    s_hub_inflight = false;
}

void vial_rgb_adapter_attach(uint8_t addr, uint8_t iface) { (void)addr; (void)iface; attaches++; }
void ble_hid_adapter_log_diag(void) {}
void hid_bridge_on_keyboard(const hid_keyboard_report_t *report)
{
    (void)report;
    s_kb_reports_forwarded++;
}
void hid_bridge_on_mouse(const hid_mouse_report_t *report)
{
    s_mouse = *report;
    s_mouse_count++;
}

esp_err_t usb_host_install(const usb_host_config_t *cfg) { (void)cfg; return install_rc; }
esp_err_t usb_host_uninstall(void) { uninstalls++; return ESP_OK; }
esp_err_t usb_host_lib_handle_events(TickType_t t, uint32_t *f) { (void)t;
    *f = ++pumps == 1 ? 0 : USB_HOST_LIB_EVENT_FLAGS_NO_CLIENTS;
    return ESP_OK; }
esp_err_t usb_host_device_free_all(void) { frees++; return ESP_OK; }
esp_err_t usb_host_device_addr_list_fill(int l, uint8_t *a, int *n) { (void)l; (void)a;
    TEST_ASSERT_TRUE(++scans < 100);
    if (scans == enumerate_at) s_hid_seen = true;
    *n = 1;
    return scans == 1 ? ESP_FAIL : ESP_OK; }
esp_err_t usb_host_lib_info(usb_host_lib_info_t *info) { info->num_devices = 2; return info_rc; }
esp_err_t usb_host_lib_set_root_port_power(bool enable)
{
    if (!enable) {
        record_action(ACT_PORT_POWER_OFF);
        return off_rc;
    }
    record_action(ACT_PORT_POWER_ON);
    if (s_power_on_fail_count > 0) {
        s_power_on_fail_count--;
        return ESP_ERR_INVALID_STATE;
    }
    return ESP_OK;
}

esp_err_t hid_host_install(const hid_host_driver_config_t *cfg) { (void)cfg; return hid_install_rc; }
esp_err_t hid_host_device_open(hid_host_device_handle_t h, const hid_host_device_config_t *c) { (void)h; (void)c; return open_rc; }
esp_err_t hid_host_device_close(hid_host_device_handle_t h)
{
    (void)h;
    closes++;
    return close_rc;
}
esp_err_t hid_host_device_start(hid_host_device_handle_t h)
{
    (void)h;
    starts++;
    if (unplug_at_start) usb_iface_find(h)->gone = true;
    return start_rc;
}
esp_err_t hid_host_device_stop(hid_host_device_handle_t h)
{
    (void)h;
    return stop_rc;
}
esp_err_t hid_host_device_get_params(hid_host_device_handle_t h, hid_host_dev_params_t *p)
{
    (void)h;
    *p = s_mock_params;
    return params_rc;
}
esp_err_t hid_host_get_device_info(hid_host_device_handle_t h, hid_host_dev_info_t *i)
{
    (void)h; memset(i, 0, sizeof(*i)); i->VID = 2; i->PID = 3; return info_rc;
}
uint8_t *hid_host_get_report_descriptor(hid_host_device_handle_t h, size_t *len)
{
    (void)h; *len = descriptor_len; return descriptor;
}
esp_err_t hid_host_device_get_raw_input_report_data(hid_host_device_handle_t h, uint8_t *data,
                                                    size_t max_len, size_t *out_len)
{
    (void)h;
    if (s_report_err != ESP_OK) return s_report_err;
    size_t n = max_len < s_report_len ? max_len : s_report_len;
    memcpy(data, s_mock_report, n);
    *out_len = n;
    return ESP_OK;
}
esp_err_t hid_class_request_set_protocol(hid_host_device_handle_t h, hid_report_protocol_t p) { (void)h; (void)p; return setup_rc; }
esp_err_t hid_class_request_set_idle(hid_host_device_handle_t h, uint8_t d, uint8_t r) { (void)h; (void)d; (void)r; return setup_rc; }
esp_err_t hid_class_request_get_protocol(hid_host_device_handle_t h, hid_report_protocol_t *p)
{
    (void)h;
    *p = s_get_proto_val;
    return s_get_proto_err;
}
esp_err_t hid_class_request_get_protocol_timeout(hid_host_device_handle_t h,
                                                 hid_report_protocol_t *p,
                                                 uint32_t timeout_ms)
{
    (void)h; (void)timeout_ms;
    if (lost_during_probe) s_kb_lost = true;
    if (input_during_probe) s_last_usb_report_ms = now_ms();
    s_time_us += (int64_t)s_get_proto_delay_ms * 1000;
    *p = s_get_proto_val;
    return s_get_proto_err;
}



void setUp(void)
{
    params_rc = open_rc = start_rc = stop_rc = close_rc = info_rc = setup_rc = ESP_OK;
    install_rc = hid_install_rc = off_rc = ESP_OK;
    starts = closes = attaches = tasks = notifications = deletes = pumps = frees = uninstalls = 0;
    sends = receives = queue_full = waiting = polls = scans = enumerate_at = debug_calls = 0;
    notify_ready = true;
    unplug_at_start = lost_during_probe = input_during_probe = watchdog = false;
    descriptor = NULL;
    descriptor_len = 0;
    s_event_queue = xQueueCreate(USB_EVENT_QUEUE_LEN, sizeof(usb_event_t));
    s_self_close_handle = NULL;
    s_lost_close_count = 0;
    s_probe_pending = s_hid_seen = s_lifecycle_overflow = false;
    mock_loge_calls = mock_logw_calls = 0;
    s_action_count = 0;
    s_time_us = 10000LL * 1000LL; /* 10s uptime */
    s_get_proto_err = ESP_OK;
    s_get_proto_val = HID_REPORT_PROTOCOL_BOOT;
    s_get_proto_delay_ms = 5;
    s_hub_inflight = false;
    s_hub_probe_res = USB_HUB_PROBE_OK;
    s_power_on_fail_count = 0;
    s_kb_reports_forwarded = s_mouse_count = 0;
    s_report_len = sizeof(s_mock_report);
    s_report_err = ESP_OK;
    s_prev_mouse_buttons = 0;
    s_accel = (mouse_accel_state_t){0};
    s_last_ms = s_mhist_pos = s_mhist_fill = s_log_cd = 0;
    s_prev_fx = s_prev_fy = s_consec_sup = 0;
    mouse_settings_init(MOUSE_SENS_DEFAULT, NULL, NULL);
    scroll_filter_init(SCROLL_LEVEL_DEFAULT, NULL, NULL);
    diag_init(NULL, NULL);
    memset(s_mock_report, 0, sizeof(s_mock_report));

    s_mock_params = (hid_host_dev_params_t){
        .addr = 2,
        .iface_num = 0,
        .sub_class = HID_SUBCLASS_BOOT_INTERFACE,
        .proto = HID_PROTOCOL_KEYBOARD,
    };

    memset(s_ifaces, 0, sizeof(s_ifaces));
    s_kb_handle = &s_dummy_kb;
    s_kb_lost = false;
    s_probe_supported = true;
    s_baseline_due = true;
    s_last_usb_report_ms = 0;
    s_probe_stats = (usb_probe_stats_t){ 0 };
    usb_health_init(&s_health);
    usb_restart_init(&s_restart);
    usb_iface_add(s_kb_handle, 0, 1);
}

void tearDown(void) {}

/* ---- Tests -------------------------------------------------------------- */

void test_baseline_captures_snapshot_without_hub_probe(void)
{
    usb_on_health_probe();
    TEST_ASSERT_EQUAL(2, s_action_count);
    TEST_ASSERT_EQUAL(ACT_SNAP_CAPTURE, s_actions[0]);
    TEST_ASSERT_EQUAL(ACT_SNAP_PRINT_BASELINE, s_actions[1]);
    TEST_ASSERT_FALSE(s_baseline_due);
}

void test_boot_button_diag_recover_does_not_run_hub_probe(void)
{
    usb_on_diag_recover();
    TEST_ASSERT_EQUAL(4, s_action_count);
    TEST_ASSERT_EQUAL(ACT_SNAP_CAPTURE, s_actions[0]);
    TEST_ASSERT_EQUAL(ACT_SNAP_PRINT_BASELINE, s_actions[1]);
    TEST_ASSERT_EQUAL(ACT_PORT_POWER_OFF, s_actions[2]);
    TEST_ASSERT_EQUAL(ACT_PORT_POWER_ON, s_actions[3]);
}

void test_freeze_orders_snapshot_before_hub_probe_and_recovers_on_hub_timeout(void)
{
    s_baseline_due = false;
    s_hub_probe_res = USB_HUB_PROBE_TIMEOUT;
    s_power_on_fail_count = 1; /* verify retry policy still runs */

    /* First probe times out (1000 ms), second probe returns NOT_FINISHED (USB_PROBE_PENDING)
     * after >= 2 s total -> triggers USB_HEALTH_CYCLE. */
    s_get_proto_err = ESP_ERR_TIMEOUT;
    s_get_proto_delay_ms = 1000;
    usb_on_health_probe();
    TEST_ASSERT_EQUAL(0, s_action_count);

    s_time_us += 1500LL * 1000LL;
    s_get_proto_err = ESP_ERR_NOT_FINISHED;
    s_get_proto_delay_ms = 0;
    usb_on_health_probe();

    /* Exact ordering:
     * 1. USB_FREEZE snapshot capture
     * 2. USB_FREEZE snapshot print
     * 3. hub EP0 probe
     * 4. root port power off
     * 5. hub probe post-power-off pump/close
     * 6. root port power on (first try fails)
     * 7. root port power on (retry succeeds) */
    TEST_ASSERT_EQUAL(7, s_action_count);
    TEST_ASSERT_EQUAL(ACT_SNAP_CAPTURE, s_actions[0]);
    TEST_ASSERT_EQUAL(ACT_SNAP_PRINT_FREEZE, s_actions[1]);
    TEST_ASSERT_EQUAL(ACT_HUB_PROBE_RUN, s_actions[2]);
    TEST_ASSERT_EQUAL(ACT_PORT_POWER_OFF, s_actions[3]);
    TEST_ASSERT_EQUAL(ACT_HUB_AFTER_POWER_OFF, s_actions[4]);
    TEST_ASSERT_EQUAL(ACT_PORT_POWER_ON, s_actions[5]);
    TEST_ASSERT_EQUAL(ACT_PORT_POWER_ON, s_actions[6]);
    TEST_ASSERT_FALSE(s_hub_inflight);

    /* Re-enumeration + resumed keyboard input restores healthy state. */
    s_get_proto_err = ESP_OK;
    s_get_proto_delay_ms = 2;
    usb_on_connected(s_kb_handle, 2);
    TEST_ASSERT_EQUAL(0, s_health.fails);
    TEST_ASSERT_EQUAL(0, s_health.cycles);

    s_mock_report[2] = 0x04; /* 'a' key */
    hid_host_interface_callback(s_kb_handle, HID_HOST_INTERFACE_EVENT_INPUT_REPORT, NULL);
    TEST_ASSERT_EQUAL(1, s_kb_reports_forwarded);
}

static void mouse_input(const uint8_t *bytes, size_t len)
{
    TEST_ASSERT_TRUE(len <= sizeof(s_mock_report));
    memcpy(s_mock_report, bytes, len);
    s_report_len = len;
    s_mock_params.iface_num = 2;
    s_mock_params.sub_class = HID_SUBCLASS_NO_SUBCLASS;
    s_mock_params.proto = HID_PROTOCOL_NONE;
    hid_host_interface_callback(s_kb_handle, HID_HOST_INTERFACE_EVENT_INPUT_REPORT, NULL);
}

static void test_mouse_offsets_and_truncated_reads(void)
{
    const uint8_t raw[] = { 2, 1, 255, 255 };
    const uint8_t prefixed[] = { 2, 4, 255, 1, 1 };
    diag_set(true);
    for (size_t n = 0; n < sizeof(raw); n++) mouse_input(raw, n);
    s_report_err = ESP_FAIL;
    mouse_input(raw, sizeof(raw));
    TEST_ASSERT_EQUAL(0, s_mouse_count);
    s_report_err = ESP_OK;
    mouse_input(raw, sizeof(raw));
    TEST_ASSERT_EQUAL(1, s_mouse_count);
    TEST_ASSERT_EQUAL(2, s_mouse.buttons);
    TEST_ASSERT_EQUAL(2, s_mouse.x);
    TEST_ASSERT_EQUAL(-2, s_mouse.y);
    TEST_ASSERT_EQUAL(-1, s_mouse.wheel);
    mouse_input(prefixed, sizeof(prefixed));
    TEST_ASSERT_EQUAL(2, s_mouse_count);
    TEST_ASSERT_EQUAL(4, s_mouse.buttons);
    TEST_ASSERT_EQUAL(-2, s_mouse.x);
    TEST_ASSERT_EQUAL(2, s_mouse.y);
    TEST_ASSERT_EQUAL(1, s_mouse.wheel);
}

static void test_mouse_spikes_keep_buttons_and_release(void)
{
    const uint8_t spike[] = { 2, 1, 0, 128, 1, 0 };
    const uint8_t idle[] = { 0, 0, 0, 0 };
    diag_set(true);
    for (int n = 0; n <= MOUSE_HIST_LEN; n++) mouse_input(idle, sizeof(idle));
    TEST_ASSERT_EQUAL(0, s_mouse_count);
    s_time_us += (MOUSE_HIST_WINDOW_MS + 1) * 1000;
    for (int i = 0; i < MOUSE_GLITCH_MAX; i++) {
        mouse_input(spike, sizeof(spike));
        TEST_ASSERT_EQUAL(i + 1, s_mouse_count);
        TEST_ASSERT_EQUAL(1, s_mouse.buttons);
        TEST_ASSERT_EQUAL(0, s_mouse.x);
        TEST_ASSERT_EQUAL(0, s_mouse.y);
        TEST_ASSERT_EQUAL(0, s_mouse.wheel);
    }
    mouse_input(spike, sizeof(spike));
    TEST_ASSERT_TRUE(s_mouse.y < 0);
    TEST_ASSERT_EQUAL(1, s_mouse.wheel);
    mouse_input(idle, sizeof(idle));
    TEST_ASSERT_EQUAL(0, s_mouse.buttons);
    TEST_ASSERT_EQUAL(MOUSE_GLITCH_MAX + 2, s_mouse_count);
}

static void test_mouse_rejects_large_wheel_with_or_without_diagnostics(void)
{
    const uint8_t bad[] = { 0, 0, 0, 127, 0, 0 };
    uint32_t before = scroll_filter_rejected();
    mouse_input(bad, sizeof(bad));
    diag_set(true);
    mouse_input(bad, 4);
    TEST_ASSERT_EQUAL(before + 2, scroll_filter_rejected());
    TEST_ASSERT_EQUAL(0, s_mouse_count);
}

static void test_library_task_and_driver_startup_failures(void)
{
    install_rc = ESP_FAIL;
    usb_lib_task(NULL);
    TEST_ASSERT_EQUAL(1, notifications);
    TEST_ASSERT_EQUAL(1, deletes);
    TEST_ASSERT_EQUAL(0, pumps);
    install_rc = ESP_OK;
    usb_lib_task(NULL);
    TEST_ASSERT_EQUAL(2, pumps);
    TEST_ASSERT_EQUAL(1, frees);
    TEST_ASSERT_EQUAL(1, uninstalls);
    notify_ready = false;
    usb_hid_adapter_init();
    TEST_ASSERT_EQUAL(1, tasks);
    notify_ready = true;
    hid_install_rc = ESP_FAIL;
    usb_hid_adapter_init();
    TEST_ASSERT_EQUAL(2, tasks);
    hid_install_rc = ESP_OK;
    usb_hid_adapter_init();
    TEST_ASSERT_EQUAL(5, tasks);
    TEST_ASSERT_EQUAL(12, debug_calls);
}

static void test_watchdog_boot_and_runtime_probe_scheduling(void)
{
    const int detection[] = { 1, 9, 0 };
    for (unsigned i = 0; i < 3; i++) {
        setUp();
        enumerate_at = detection[i];
        watchdog = true;
        if (setjmp(end_task) == 0) usb_watchdog_task(NULL);
        TEST_ASSERT_EQUAL(2, sends);
        TEST_ASSERT_EQUAL(USB_EVT_HEALTH_PROBE, queued.kind);
        TEST_ASSERT_TRUE(s_probe_pending);
        TEST_ASSERT_EQUAL(i == 2 ? USB_RECOVERY_MAX_ATTEMPTS * 2 : i * 2, s_action_count);
    }
}

static void test_event_loop_dispatches_connect_and_handles_idle_poll(void)
{
    hid_host_device_callback(&devices[0], 99, NULL);
    TEST_ASSERT_EQUAL(0, sends);
    hid_host_device_callback(&devices[0], HID_HOST_DRIVER_EVENT_CONNECTED, NULL);
    TEST_ASSERT_EQUAL(USB_EVT_CONNECTED, queued.kind);
    TEST_ASSERT_EQUAL_UINT64((2ULL << 32) | (3u << 16), queued.id);
    if (setjmp(end_task) == 0) usb_event_task(NULL);
    TEST_ASSERT_EQUAL(1, starts);
    TEST_ASSERT_EQUAL_PTR(&devices[0], s_kb_handle);
    TEST_ASSERT_EQUAL(3, receives);
}

static void test_interface_faults_and_unhandled_events(void)
{
    s_mock_params.iface_num = 3;
    params_rc = ESP_FAIL;
    TEST_ASSERT_EQUAL(3, usb_iface_id(s_kb_handle));
    hid_host_interface_callback(s_kb_handle, HID_HOST_INTERFACE_EVENT_DISCONNECTED, NULL);
    usb_on_connected(s_kb_handle, 1);
    TEST_ASSERT_EQUAL(0, sends);
    params_rc = ESP_OK;
    info_rc = ESP_FAIL;
    TEST_ASSERT_EQUAL(3, usb_iface_id(s_kb_handle));
    open_rc = ESP_FAIL;
    usb_on_connected(s_kb_handle, 1);
    TEST_ASSERT_EQUAL(0, starts);
    open_rc = ESP_OK;
    start_rc = ESP_FAIL;
    usb_on_connected(s_kb_handle, 1);
    TEST_ASSERT_NULL(usb_iface_find(s_kb_handle));
    TEST_ASSERT_EQUAL(1, closes);
    s_report_len = 3;
    hid_host_interface_callback(s_kb_handle, HID_HOST_INTERFACE_EVENT_INPUT_REPORT, NULL);
    TEST_ASSERT_EQUAL(0, s_kb_reports_forwarded);
    hid_host_interface_callback(s_kb_handle, 99, NULL);
    TEST_ASSERT_NOT_NULL(strstr(mock_last_log, "unhandled interface"));
}

static void test_non_boot_descriptor_classification_and_vial_handoff(void)
{
    uint8_t raw[] = { 0x06, 0x60, 0xff };
    uint8_t collection[] = { 5, 1, 9, 2, 0xa1, 1, 0xc0 };
    s_mock_params.proto = HID_PROTOCOL_NONE;
    s_mock_params.sub_class = HID_SUBCLASS_NO_SUBCLASS;
    usb_on_connected(&devices[0], 2);
    descriptor = raw;
    descriptor_len = sizeof(raw);
    close_rc = ESP_FAIL;
    usb_on_connected(&devices[1], 3);
    TEST_ASSERT_EQUAL(0, attaches);
    close_rc = ESP_OK;
    usb_on_connected(&devices[1], 3);
    TEST_ASSERT_EQUAL(1, attaches);
    raw[1] = 1;
    usb_on_connected(&devices[2], 4);
    TEST_ASSERT_EQUAL(1, attaches);
    TEST_ASSERT_EQUAL(3, closes);
    descriptor = collection;
    descriptor_len = sizeof(collection);
    usb_on_connected(&devices[3], 5);
    collection[3] = 6;
    usb_on_connected(&devices[4], 6);
    TEST_ASSERT_EQUAL(3, starts);
    TEST_ASSERT_NOT_NULL(usb_iface_find(&devices[4]));
}

static void test_boot_errors_and_slot_exhaustion(void)
{
    setup_rc = ESP_FAIL;
    const esp_err_t replies[] = { ESP_ERR_INVALID_SIZE, ESP_ERR_INVALID_RESPONSE, ESP_FAIL };
    for (unsigned i = 0; i < 3; i++) {
        s_get_proto_err = replies[i];
        usb_on_connected(s_kb_handle, 1);
        TEST_ASSERT_EQUAL(i == 2, s_probe_supported);
    }
    s_mock_params.proto = HID_PROTOCOL_MOUSE;
    for (int i = 0; i < USB_RESTART_SLOTS; i++) usb_on_connected(&devices[i], i + 2);
    TEST_ASSERT_EQUAL(1, closes);
    TEST_ASSERT_EQUAL(USB_RESTART_SLOTS + 2, starts);
}

static void test_disconnect_cancels_restart_and_releases_buttons(void)
{
    hid_host_interface_callback(s_kb_handle, HID_HOST_INTERFACE_EVENT_DISCONNECTED, NULL);
    TEST_ASSERT_TRUE(s_kb_lost);
    TEST_ASSERT_EQUAL(1, s_kb_reports_forwarded);
    usb_handle_event(&queued);
    TEST_ASSERT_NULL(s_kb_handle);
    s_mock_params.proto = HID_PROTOCOL_MOUSE;
    s_prev_mouse_buttons = 1;
    hid_host_interface_callback(&devices[0], HID_HOST_INTERFACE_EVENT_DISCONNECTED, NULL);
    TEST_ASSERT_EQUAL(1, s_mouse_count);
    TEST_ASSERT_EQUAL(0, s_mouse.buttons);
    close_rc = ESP_FAIL;
    usb_handle_event(&queued);
    s_mock_params.sub_class = HID_SUBCLASS_NO_SUBCLASS;
    hid_host_interface_callback(&devices[1], HID_HOST_INTERFACE_EVENT_DISCONNECTED, NULL);
    TEST_ASSERT_EQUAL(1, s_mouse_count);
    s_self_close_handle = &devices[2];
    hid_host_interface_callback(&devices[2], HID_HOST_INTERFACE_EVENT_DISCONNECTED, NULL);
    TEST_ASSERT_TRUE(queued.self_close);
    TEST_ASSERT_EQUAL(2, closes);
}

static void test_overflow_waits_for_queue_then_closes_and_cycles(void)
{
    usb_event_t evt = { .kind = USB_EVT_TRANSFER_ERROR };
    s_event_queue = NULL;
    usb_event_post(&evt);
    usb_hid_adapter_trigger_diag_recover();
    TEST_ASSERT_EQUAL(0, sends);
    s_event_queue = xQueueCreate(1, sizeof(evt));
    queue_full = 1;
    usb_event_post(&evt);
    usb_hid_adapter_trigger_diag_recover();
    evt.kind = USB_EVT_DISCONNECTED;
    for (unsigned i = 0; i <= USB_LOST_CLOSE_MAX; i++) {
        evt.handle = i ? &devices[i] : s_kb_handle;
        usb_event_post(&evt);
    }
    TEST_ASSERT_EQUAL(USB_LOST_CLOSE_MAX, s_lost_close_count);
    waiting = 1;
    usb_check_lifecycle_overflow();
    TEST_ASSERT_EQUAL(0, closes);
    waiting = 0;
    close_rc = ESP_FAIL;
    usb_check_lifecycle_overflow();
    TEST_ASSERT_EQUAL(USB_LOST_CLOSE_MAX, closes);
    TEST_ASSERT_NULL(s_kb_handle);
    TEST_ASSERT_FALSE(s_lifecycle_overflow);
    TEST_ASSERT_EQUAL(2, s_action_count);
}

static void test_manual_recovery_with_missing_keyboard_and_power_errors(void)
{
    s_ifaces[0].reports = 2;
    info_rc = off_rc = ESP_FAIL;
    s_kb_lost = true;
    usb_hid_adapter_trigger_diag_recover();
    TEST_ASSERT_EQUAL(USB_EVT_DIAG_RECOVER, queued.kind);
    usb_handle_event(&queued);
    TEST_ASSERT_EQUAL(4, s_action_count);
    s_kb_handle = NULL;
    off_rc = ESP_OK;
    s_power_on_fail_count = 100;
    usb_on_diag_recover();
    TEST_ASSERT_TRUE(s_power_on_fail_count > 0 && s_power_on_fail_count < 99);
    TEST_ASSERT_NOT_NULL(strstr(mock_last_log, "power cycle"));
}

static void test_restart_deadline_and_unplug_races(void)
{
    const esp_err_t results[] = { ESP_OK, ESP_ERR_INVALID_STATE, ESP_ERR_NOT_FOUND, ESP_FAIL };
    for (unsigned i = 0; i < 4; i++) {
        setUp();
        stop_rc = results[i];
        hid_host_interface_callback(s_kb_handle, HID_HOST_INTERFACE_EVENT_TRANSFER_ERROR, NULL);
        TEST_ASSERT_EQUAL(USB_EVT_TRANSFER_ERROR, queued.kind);
        usb_handle_event(&queued);
        TEST_ASSERT_TRUE(s_restart.slots[0].pending);
        s_time_us += 20000;
        usb_restart_due_iface();
        TEST_ASSERT_EQUAL(i == 0, starts);
        TEST_ASSERT_EQUAL(i == 3, s_restart.slots[0].pending);
    }
    stop_rc = ESP_OK;
    start_rc = ESP_FAIL;
    s_time_us += 50000;
    usb_restart_due_iface();
    TEST_ASSERT_EQUAL(3, s_restart.slots[0].errors);
    unplug_at_start = true;
    s_time_us += 100000;
    usb_restart_due_iface();
    TEST_ASSERT_FALSE(s_restart.slots[0].pending);
    usb_handle_event(&queued);
    TEST_ASSERT_FALSE(s_restart.slots[0].pending);
    queued.handle = &devices[0];
    usb_handle_event(&queued);
    TEST_ASSERT_EQUAL(3, s_restart.slots[0].errors);
    s_restart.slots[0].pending = true;
    usb_restart_due_iface();
    TEST_ASSERT_EQUAL(2, starts);
}

static void test_transfer_storm_budget_and_stopped_health_probe(void)
{
    TEST_ASSERT_TRUE(usb_iface_add(&devices[0], 1, 2));
    for (int i = 0; i < 2; i++) {
        for (int cycle = 0; cycle <= USB_HEALTH_MAX_CYCLES; cycle++) {
            for (int n = 0; n <= USB_RESTART_MAX; n++)
                usb_transfer_failed(&s_ifaces[i], now_ms());
            if (cycle < USB_HEALTH_MAX_CYCLES) {
                TEST_ASSERT_TRUE(usb_iface_add(s_ifaces[i].handle, i, i + 1));
            }
        }
        TEST_ASSERT_TRUE(s_restart.slots[i].stopped);
        usb_transfer_failed(&s_ifaces[i], now_ms());
    }
    int before = s_action_count;
    usb_on_health_probe();
    TEST_ASSERT_EQUAL(before, s_action_count);
}

static void test_health_probe_races_and_missing_keyboard(void)
{
    TEST_ASSERT_EQUAL(USB_PROBE_ANSWERED, usb_probe_outcome(ESP_ERR_INVALID_RESPONSE));
    TEST_ASSERT_EQUAL(USB_PROBE_ANSWERED, usb_probe_outcome(ESP_ERR_INVALID_SIZE));
    TEST_ASSERT_EQUAL(USB_PROBE_FAILED, usb_probe_outcome(ESP_FAIL));
    s_last_usb_report_ms = now_ms();
    usb_event_t evt = { .kind = USB_EVT_HEALTH_PROBE };
    s_probe_pending = true;
    usb_handle_event(&evt);
    TEST_ASSERT_FALSE(s_probe_pending);
    s_last_usb_report_ms = 0;
    s_probe_supported = false;
    usb_on_health_probe();
    TEST_ASSERT_EQUAL(0, s_action_count);
    s_probe_supported = true;
    input_during_probe = true;
    TEST_ASSERT_EQUAL(USB_HEALTH_NONE, usb_probe_keyboard());
    TEST_ASSERT_TRUE(s_baseline_due);
    s_get_proto_err = ESP_FAIL;
    TEST_ASSERT_EQUAL(USB_HEALTH_NONE, usb_probe_keyboard());
    input_during_probe = false;
    lost_during_probe = true;
    TEST_ASSERT_EQUAL(USB_HEALTH_NONE, usb_probe_keyboard());
    s_time_us += 5000000;
    usb_on_health_probe();
    TEST_ASSERT_EQUAL(0, s_action_count);  /* unplug alone is harmless */
    cycle_after_fault();
    s_kb_handle = NULL;
    for (int i = 0; i < 8 && s_action_count < 24; i++) {
        s_time_us += 5000000;
        usb_on_health_probe();
        if (s_action_count && s_actions[s_action_count - 1] == ACT_REBOOT) break;
    }
    TEST_ASSERT_TRUE(s_action_count > 4);
    TEST_ASSERT_EQUAL(ACT_REBOOT, s_actions[s_action_count - 1]);
}

static void test_mouse_axis_only_and_alternate_id_offsets(void)
{
    const uint8_t x[] = { 1, 0, 1, 0, 0 };
    const uint8_t y[] = { 3, 0, 0, 1, 0 };
    const uint8_t wheel[] = { 0, 0, 0, 1 };
    mouse_input(x, 2);
    TEST_ASSERT_EQUAL(0, s_mouse_count);
    mouse_input(x, sizeof(x));
    TEST_ASSERT_EQUAL(1, s_mouse_count);
    TEST_ASSERT_EQUAL(2, s_mouse.x);
    mouse_input(y, sizeof(y));
    TEST_ASSERT_EQUAL(2, s_mouse_count);
    TEST_ASSERT_EQUAL(2, s_mouse.y);
    mouse_input(wheel, sizeof(wheel));
    TEST_ASSERT_EQUAL(3, s_mouse_count);
    TEST_ASSERT_EQUAL(1, s_mouse.wheel);
    diag_set(true);
    s_mock_params.proto = HID_PROTOCOL_MOUSE;
    s_mock_params.sub_class = HID_SUBCLASS_BOOT_INTERFACE;
    s_mock_params.iface_num = 9;
    s_mock_report[3] = 127;
    s_report_len = 6;
    s_mock_report[4] = 10;
    s_mock_report[5] = 11;
    hid_host_interface_callback(s_kb_handle, HID_HOST_INTERFACE_EVENT_INPUT_REPORT, NULL);
    TEST_ASSERT_NOT_NULL(strstr(mock_last_log, "iface=9"));
    TEST_ASSERT_NOT_NULL(strstr(mock_last_log, "7f 0a 0b"));
    TEST_ASSERT_EQUAL(3, s_mouse_count);
}

static void test_glitch_cooldown_and_disabled_logging(void)
{
    const uint8_t spike[] = { 0, 127, 0, 0 };
    const uint8_t idle[] = { 0, 0, 0, 0 };
    mouse_input(spike, sizeof(spike));
    mouse_input(idle, sizeof(idle));
    TEST_ASSERT_EQUAL(0, mock_logw_calls);
    diag_set(true);
    mouse_input(spike, sizeof(spike));
    mouse_input(idle, sizeof(idle));
    int warnings = mock_logw_calls;
    TEST_ASSERT_TRUE(warnings > 0);
    mouse_input(spike, sizeof(spike));
    TEST_ASSERT_EQUAL(warnings, mock_logw_calls);
    TEST_ASSERT_EQUAL(0, s_mouse_count);
}

static void test_repeated_probes_and_unknown_queue_event(void)
{
    usb_on_health_probe();
    usb_on_health_probe();
    TEST_ASSERT_EQUAL(2, s_action_count);
    usb_event_t invalid = { .kind = 99 };
    usb_handle_event(&invalid);
    TEST_ASSERT_EQUAL(2, s_action_count);
    s_get_proto_err = ESP_FAIL;
    usb_on_diag_recover();
    TEST_ASSERT_EQUAL(6, s_action_count);
    queue_full = true;
    usb_event_t lost = { .kind = USB_EVT_DISCONNECTED, .handle = s_kb_handle };
    usb_event_post(&lost);
    usb_check_lifecycle_overflow();
    TEST_ASSERT_EQUAL(1, closes);
    TEST_ASSERT_EQUAL(0, s_lost_close_count);
}

static void test_cyboard_scroll_vectors(void)
{
    const int8_t axes[][2] = { {0, 1}, {0, -1}, {1, 1}, {1, 0} };
    for (int i = 0; i < 4; i++) {
        const uint8_t data[] = {2, 0, 0, 0, (uint8_t)axes[i][0], (uint8_t)axes[i][1]};
        mouse_input(data, sizeof(data));
        TEST_ASSERT_EQUAL(i + 1, s_mouse_count);
        TEST_ASSERT_EQUAL(axes[i][0], s_mouse.wheel);
        TEST_ASSERT_EQUAL(axes[i][1], s_mouse.pan);
        TEST_ASSERT_EQUAL(0, s_mouse.x);
        TEST_ASSERT_EQUAL(0, s_mouse.y);
        TEST_ASSERT_EQUAL(0, s_mouse.buttons);
    }
}

static void test_short_reports_cannot_reuse_pan(void)
{
    const uint8_t pan[] = { 2, 0, 0, 0, 0, 1 };
    const uint8_t raw[] = { 1, 1, 255, 1 };
    const uint8_t prefixed[] = { 2, 4, 255, 1, 255 };
    const uint8_t no_id[] = { 0, 0, 0, 1, 0, 255 };
    mouse_input(pan, 6);
    TEST_ASSERT_EQUAL(1, s_mouse.pan);
    mouse_input(raw, 4);
    TEST_ASSERT_EQUAL(0, s_mouse.pan);
    TEST_ASSERT_EQUAL(1, s_mouse.buttons);
    TEST_ASSERT_EQUAL(2, s_mouse.x);
    TEST_ASSERT_EQUAL(-2, s_mouse.y);
    TEST_ASSERT_EQUAL(1, s_mouse.wheel);
    mouse_input(pan, 6);
    TEST_ASSERT_EQUAL(1, s_mouse.pan);
    mouse_input(prefixed, 5);
    TEST_ASSERT_EQUAL(0, s_mouse.pan);
    TEST_ASSERT_EQUAL(4, s_mouse.buttons);
    TEST_ASSERT_EQUAL(-2, s_mouse.x);
    TEST_ASSERT_EQUAL(2, s_mouse.y);
    TEST_ASSERT_EQUAL(-1, s_mouse.wheel);
    mouse_input(no_id, 6);
    TEST_ASSERT_EQUAL(0, s_mouse.pan);
    TEST_ASSERT_EQUAL(1, s_mouse.wheel);
    for (int n = 0; n < 4; n++) mouse_input(pan, n);
    s_report_err = ESP_FAIL;
    mouse_input(pan, 6);
    TEST_ASSERT_EQUAL(5, s_mouse_count);
}

static void test_pan_rejection_and_spike_suppression(void)
{
    const uint8_t bad[] = { 2, 0, 0, 0, 1, 127 };
    const uint8_t spike[] = { 2, 1, 127, 0, 1, 1 };
    mouse_input(bad, 6);
    TEST_ASSERT_EQUAL(1, s_mouse.wheel);
    TEST_ASSERT_EQUAL(0, s_mouse.pan);
    diag_set(true);
    mouse_input(bad, 6);
    TEST_ASSERT_NOT_NULL(strstr(mock_last_log, "rejected pan=127"));
    mouse_input(spike, 6);
    TEST_ASSERT_EQUAL(3, s_mouse_count);
    TEST_ASSERT_EQUAL(1, s_mouse.buttons);
    TEST_ASSERT_EQUAL(0, s_mouse.x);
    TEST_ASSERT_EQUAL(0, s_mouse.y);
    TEST_ASSERT_EQUAL(0, s_mouse.wheel);
    TEST_ASSERT_EQUAL(0, s_mouse.pan);
}

int main(void)
{
    UNITY_BEGIN();
    RUN_TEST(test_cyboard_scroll_vectors);
    RUN_TEST(test_short_reports_cannot_reuse_pan);
    RUN_TEST(test_pan_rejection_and_spike_suppression);
    RUN_TEST(test_mouse_axis_only_and_alternate_id_offsets);
    RUN_TEST(test_glitch_cooldown_and_disabled_logging);
    RUN_TEST(test_repeated_probes_and_unknown_queue_event);
    RUN_TEST(test_library_task_and_driver_startup_failures);
    RUN_TEST(test_watchdog_boot_and_runtime_probe_scheduling);
    RUN_TEST(test_event_loop_dispatches_connect_and_handles_idle_poll);
    RUN_TEST(test_interface_faults_and_unhandled_events);
    RUN_TEST(test_non_boot_descriptor_classification_and_vial_handoff);
    RUN_TEST(test_boot_errors_and_slot_exhaustion);
    RUN_TEST(test_disconnect_cancels_restart_and_releases_buttons);
    RUN_TEST(test_overflow_waits_for_queue_then_closes_and_cycles);
    RUN_TEST(test_manual_recovery_with_missing_keyboard_and_power_errors);
    RUN_TEST(test_restart_deadline_and_unplug_races);
    RUN_TEST(test_transfer_storm_budget_and_stopped_health_probe);
    RUN_TEST(test_health_probe_races_and_missing_keyboard);
    RUN_TEST(test_mouse_offsets_and_truncated_reads);
    RUN_TEST(test_mouse_spikes_keep_buttons_and_release);
    RUN_TEST(test_mouse_rejects_large_wheel_with_or_without_diagnostics);
    RUN_TEST(test_baseline_captures_snapshot_without_hub_probe);
    RUN_TEST(test_boot_button_diag_recover_does_not_run_hub_probe);
    RUN_TEST(test_freeze_orders_snapshot_before_hub_probe_and_recovers_on_hub_timeout);
    return UNITY_END();
}
