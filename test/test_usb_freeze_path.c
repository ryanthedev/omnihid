/*
 * test_usb_freeze_path.c -- exercises the production usb_hid_adapter.c paths
 * for USB_BASELINE (healthy + BOOT button), USB_FREEZE with hub probe
 * (snapshot-before-probe ordering, hub timeout -> power-off -> pump -> power-on
 * retry), ESP_ERR_NOT_FINISHED -> USB_PROBE_PENDING, and resumed input after
 * re-enumeration.
 */

#include "unity.h"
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

static int64_t s_time_us;
static esp_err_t s_get_proto_err;
static hid_report_protocol_t s_get_proto_val;
static int s_get_proto_delay_ms;
static bool s_hub_inflight;
static usb_hub_probe_result_t s_hub_probe_res;
static int s_power_on_fail_count;
static int s_kb_reports_forwarded;
static hid_host_dev_params_t s_mock_params;
static uint8_t s_mock_kb_report[8];

int64_t esp_timer_get_time(void) { return s_time_us; }
void vTaskDelay(TickType_t ticks) { s_time_us += (int64_t)ticks * 1000; }
void esp_restart(void) { record_action(ACT_REBOOT); }
void esp_log_level_set(const char *tag, esp_log_level_t level) { (void)tag; (void)level; }
TaskHandle_t xTaskGetCurrentTaskHandle(void) { return NULL; }
void xTaskNotifyGive(TaskHandle_t task) { (void)task; }
uint32_t ulTaskNotifyTake(int clear, TickType_t timeout) { (void)clear; (void)timeout; return 1; }
void vTaskDelete(TaskHandle_t task) { (void)task; }
BaseType_t xTaskCreatePinnedToCore(void (*fn)(void *), const char *name,
                                   unsigned stack, void *arg, unsigned priority,
                                   TaskHandle_t *out, int core)
{
    (void)fn; (void)name; (void)stack; (void)arg; (void)priority; (void)out; (void)core;
    return pdPASS;
}
QueueHandle_t xQueueCreate(unsigned length, size_t item_size) { (void)length; (void)item_size; return (QueueHandle_t)1; }
BaseType_t xQueueSend(QueueHandle_t q, const void *item, TickType_t t) { (void)q; (void)item; (void)t; return pdTRUE; }
BaseType_t xQueueReceive(QueueHandle_t q, void *item, TickType_t t) { (void)q; (void)item; (void)t; return pdFALSE; }
unsigned uxQueueMessagesWaiting(QueueHandle_t q) { (void)q; return 0; }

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

void vial_rgb_adapter_attach(uint8_t addr, uint8_t iface) { (void)addr; (void)iface; }
void ble_hid_adapter_log_diag(void) {}
void hid_bridge_on_keyboard(const hid_keyboard_report_t *report)
{
    (void)report;
    s_kb_reports_forwarded++;
}
void hid_bridge_on_mouse(const hid_mouse_report_t *report) { (void)report; }

esp_err_t usb_host_install(const usb_host_config_t *cfg) { (void)cfg; return ESP_OK; }
esp_err_t usb_host_uninstall(void) { return ESP_OK; }
esp_err_t usb_host_lib_handle_events(TickType_t t, uint32_t *f) { (void)t; (void)f; return ESP_OK; }
esp_err_t usb_host_device_free_all(void) { return ESP_OK; }
esp_err_t usb_host_device_addr_list_fill(int l, uint8_t *a, int *n) { (void)l; (void)a; *n = 0; return ESP_OK; }
esp_err_t usb_host_lib_info(usb_host_lib_info_t *info) { info->num_devices = 2; return ESP_OK; }
esp_err_t usb_host_lib_set_root_port_power(bool enable)
{
    if (!enable) {
        record_action(ACT_PORT_POWER_OFF);
        return ESP_OK;
    }
    record_action(ACT_PORT_POWER_ON);
    if (s_power_on_fail_count > 0) {
        s_power_on_fail_count--;
        return ESP_ERR_INVALID_STATE;
    }
    return ESP_OK;
}

esp_err_t hid_host_install(const hid_host_driver_config_t *cfg) { (void)cfg; return ESP_OK; }
esp_err_t hid_host_device_open(hid_host_device_handle_t h, const hid_host_device_config_t *c) { (void)h; (void)c; return ESP_OK; }
esp_err_t hid_host_device_close(hid_host_device_handle_t h) { (void)h; return ESP_OK; }
esp_err_t hid_host_device_start(hid_host_device_handle_t h) { (void)h; return ESP_OK; }
esp_err_t hid_host_device_stop(hid_host_device_handle_t h) { (void)h; return ESP_OK; }
esp_err_t hid_host_device_get_params(hid_host_device_handle_t h, hid_host_dev_params_t *p)
{
    (void)h;
    *p = s_mock_params;
    return ESP_OK;
}
esp_err_t hid_host_get_device_info(hid_host_device_handle_t h, hid_host_dev_info_t *i)
{
    (void)h; memset(i, 0, sizeof(*i)); return ESP_OK;
}
uint8_t *hid_host_get_report_descriptor(hid_host_device_handle_t h, size_t *len)
{
    (void)h; *len = 0; return NULL;
}
esp_err_t hid_host_device_get_raw_input_report_data(hid_host_device_handle_t h, uint8_t *data,
                                                    size_t max_len, size_t *out_len)
{
    (void)h;
    size_t n = max_len < sizeof(s_mock_kb_report) ? max_len : sizeof(s_mock_kb_report);
    memcpy(data, s_mock_kb_report, n);
    *out_len = n;
    return ESP_OK;
}
esp_err_t hid_class_request_set_protocol(hid_host_device_handle_t h, hid_report_protocol_t p) { (void)h; (void)p; return ESP_OK; }
esp_err_t hid_class_request_set_idle(hid_host_device_handle_t h, uint8_t d, uint8_t r) { (void)h; (void)d; (void)r; return ESP_OK; }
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
    s_time_us += (int64_t)s_get_proto_delay_ms * 1000;
    *p = s_get_proto_val;
    return s_get_proto_err;
}

static int s_dummy_kb;

void setUp(void)
{
    s_action_count = 0;
    s_time_us = 10000LL * 1000LL; /* 10s uptime */
    s_get_proto_err = ESP_OK;
    s_get_proto_val = HID_REPORT_PROTOCOL_BOOT;
    s_get_proto_delay_ms = 5;
    s_hub_inflight = false;
    s_hub_probe_res = USB_HUB_PROBE_OK;
    s_power_on_fail_count = 0;
    s_kb_reports_forwarded = 0;
    memset(s_mock_kb_report, 0, sizeof(s_mock_kb_report));

    s_mock_params = (hid_host_dev_params_t){
        .addr = 2,
        .iface_num = 0,
        .sub_class = HID_SUBCLASS_BOOT_INTERFACE,
        .proto = HID_PROTOCOL_KEYBOARD,
    };

    memset(s_ifaces, 0, sizeof(s_ifaces));
    s_kb_handle = (hid_host_device_handle_t)&s_dummy_kb;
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

    s_mock_kb_report[2] = 0x04; /* 'a' key */
    hid_host_interface_callback(s_kb_handle, HID_HOST_INTERFACE_EVENT_INPUT_REPORT, NULL);
    TEST_ASSERT_EQUAL(1, s_kb_reports_forwarded);
}

int main(void)
{
    UNITY_BEGIN();
    RUN_TEST(test_baseline_captures_snapshot_without_hub_probe);
    RUN_TEST(test_boot_button_diag_recover_does_not_run_hub_probe);
    RUN_TEST(test_freeze_orders_snapshot_before_hub_probe_and_recovers_on_hub_timeout);
    return UNITY_END();
}
