/*
 * test_usb_hub_probe.c -- host tests for the dedicated USB_FREEZE hub EP0
 * GET_STATUS diagnostic probe: success, absence, submission failure, timeout,
 * post-power-off completion, deferred cleanup, and NEW_DEV draining.
 */

#include "unity.h"
#include <stdbool.h>
#include <stdint.h>
#include <string.h>

#include "adapters/usb_hub_probe.c"

/* ---- Fakes -------------------------------------------------------------- */

struct mock_usb_client { int id; };
struct mock_usb_device { uint8_t addr; uint8_t dev_class; };

static struct mock_usb_client s_fake_client;
static struct mock_usb_device s_fake_devs[4];
static usb_device_desc_t s_fake_descs[4];
static int s_num_devs;

static uint8_t s_xfer_buf[USB_HUB_PROBE_XFER_BUF_SIZE];
static usb_transfer_t s_mock_xfer;
static bool s_mock_inflight;
static usb_host_client_event_cb_t s_registered_cb;

static TickType_t s_now;
static int s_open_calls;
static int s_close_calls;
static int s_free_calls;
static int s_submit_calls;
static int s_handle_events_calls;
static int s_pending_new_dev_events;

typedef enum {
    NO_FAULT, ALLOC_ERROR, REGISTER_ERROR, LIST_ERROR, OPEN_ERROR, OPEN_NULL,
    DESC_ERROR, DESC_NULL, CLOSE_ERROR, PUMP_ERROR
} probe_fault_t;
static probe_fault_t fault;
static esp_err_t s_submit_err;
static bool s_auto_complete;
static usb_transfer_status_t s_reply_status;
static int s_reply_actual;
static uint8_t s_reply_bytes[2];
static int s_complete_on_pump_call; /* >0: complete on Nth handle_events call */

TickType_t xTaskGetTickCount(void) { return s_now; }
void vTaskDelay(TickType_t ticks) { s_now += ticks; }

esp_err_t usb_host_transfer_alloc(size_t size, int isoc, usb_transfer_t **transfer)
{
    (void)size; (void)isoc;
    if (fault == ALLOC_ERROR) return ESP_ERR_NO_MEM;
    s_mock_xfer = (usb_transfer_t){
        .data_buffer = s_xfer_buf,
        .data_buffer_size = sizeof(s_xfer_buf),
    };
    *transfer = &s_mock_xfer;
    return ESP_OK;
}

esp_err_t usb_host_transfer_free(usb_transfer_t *transfer)
{
    (void)transfer;
    TEST_ASSERT_FALSE_MESSAGE(s_mock_inflight, "freed hub probe transfer while URB in flight");
    s_free_calls++;
    return ESP_OK;
}

esp_err_t usb_host_client_register(const usb_host_client_config_t *cfg,
                                   usb_host_client_handle_t *client)
{
    if (fault == REGISTER_ERROR) return ESP_FAIL;
    s_registered_cb = cfg->async.client_event_callback;
    *client = &s_fake_client;
    return ESP_OK;
}

esp_err_t usb_host_device_addr_list_fill(int list_len, uint8_t *dev_addr_list, int *num_dev_ret)
{
    if (fault == LIST_ERROR) return ESP_FAIL;
    int n = s_num_devs < list_len ? s_num_devs : list_len;
    for (int i = 0; i < n; i++) {
        dev_addr_list[i] = s_fake_devs[i].addr;
    }
    *num_dev_ret = n;
    return ESP_OK;
}

esp_err_t usb_host_device_open(usb_host_client_handle_t client, uint8_t addr,
                               usb_device_handle_t *dev)
{
    (void)client;
    for (int i = 0; i < s_num_devs; i++) {
        if (s_fake_devs[i].addr == addr) {
            if (fault == OPEN_ERROR) return ESP_FAIL;
            if (fault == OPEN_NULL) return ESP_OK;
            s_open_calls++;
            *dev = &s_fake_devs[i];
            return ESP_OK;
        }
    }
    return ESP_ERR_NOT_FOUND;
}

esp_err_t usb_host_device_close(usb_host_client_handle_t client, usb_device_handle_t dev)
{
    (void)client;
    if (dev != NULL && dev->dev_class == USB_CLASS_HUB) {
        TEST_ASSERT_FALSE_MESSAGE(s_mock_inflight, "closed hub device while URB in flight");
    }
    s_close_calls++;
    return fault == CLOSE_ERROR ? ESP_FAIL : ESP_OK;
}

esp_err_t usb_host_get_device_descriptor(usb_device_handle_t dev, const usb_device_desc_t **desc)
{
    for (int i = 0; i < s_num_devs; i++) {
        if (&s_fake_devs[i] == dev) {
            if (fault == DESC_ERROR) return ESP_FAIL;
            if (fault == DESC_NULL) return ESP_OK;
            *desc = &s_fake_descs[i];
            return ESP_OK;
        }
    }
    return ESP_ERR_NOT_FOUND;
}

static void finish_hub_urb(usb_transfer_status_t status, int actual, uint8_t b0, uint8_t b1)
{
    TEST_ASSERT_TRUE(s_mock_inflight);
    s_mock_inflight = false;
    s_mock_xfer.status = status;
    s_mock_xfer.actual_num_bytes = actual;
    s_xfer_buf[USB_SETUP_PACKET_SIZE] = b0;
    s_xfer_buf[USB_SETUP_PACKET_SIZE + 1] = b1;
    s_mock_xfer.callback(&s_mock_xfer);
}

esp_err_t usb_host_transfer_submit_control(usb_host_client_handle_t client,
                                           usb_transfer_t *transfer)
{
    (void)client;
    (void)transfer;
    TEST_ASSERT_FALSE_MESSAGE(s_mock_inflight, "resubmitted hub transfer while in flight");
    s_submit_calls++;
    if (s_submit_err != ESP_OK) {
        esp_err_t err = s_submit_err;
        s_submit_err = ESP_OK;
        return err;
    }
    s_mock_inflight = true;
    if (s_auto_complete) {
        finish_hub_urb(s_reply_status, s_reply_actual, s_reply_bytes[0], s_reply_bytes[1]);
    }
    return ESP_OK;
}

esp_err_t usb_host_client_handle_events(usb_host_client_handle_t client, TickType_t ticks)
{
    (void)client;
    s_handle_events_calls++;
    if (fault == PUMP_ERROR) return ESP_FAIL;

    if (s_pending_new_dev_events > 0) {
        s_pending_new_dev_events--;
        if (s_registered_cb) {
            usb_host_client_event_msg_t msg = {
                .event = USB_HOST_CLIENT_EVENT_NEW_DEV,
                .new_dev.address = 2,
            };
            s_registered_cb(&msg, NULL);
        }
        return ESP_OK;
    }

    if (s_complete_on_pump_call > 0) {
        s_complete_on_pump_call--;
        if (s_complete_on_pump_call == 0 && s_mock_inflight) {
            s_now += 20;
            finish_hub_urb(s_reply_status, s_reply_actual, s_reply_bytes[0], s_reply_bytes[1]);
            return ESP_OK;
        }
    }

    s_now += ticks;
    return ESP_ERR_TIMEOUT;
}

void setUp(void)
{
    fault = NO_FAULT;
    s_client = NULL;
    s_xfer = NULL;
    s_dev = NULL;
    s_inflight = false;

    s_now = 0;
    s_num_devs = 0;
    s_open_calls = 0;
    s_close_calls = 0;
    s_free_calls = 0;
    s_submit_calls = 0;
    s_handle_events_calls = 0;
    s_pending_new_dev_events = 0;
    s_submit_err = ESP_OK;
    s_auto_complete = true;
    s_reply_status = USB_TRANSFER_STATUS_COMPLETED;
    s_reply_actual = USB_SETUP_PACKET_SIZE + 2;
    s_reply_bytes[0] = 0x01;
    s_reply_bytes[1] = 0x00;
    s_complete_on_pump_call = 0;
    s_mock_inflight = false;
    s_registered_cb = NULL;
    memset(s_xfer_buf, 0, sizeof(s_xfer_buf));

    usb_hub_probe_init();
}

void tearDown(void) {}

static void add_dev(uint8_t addr, uint8_t dev_class)
{
    int idx = s_num_devs++;
    s_fake_devs[idx] = (struct mock_usb_device){ .addr = addr, .dev_class = dev_class };
    s_fake_descs[idx] = (usb_device_desc_t){ .bDeviceClass = dev_class, .bMaxPacketSize0 = 8 };
}

/* ---- Tests -------------------------------------------------------------- */

void test_hub_probe_success_sends_standard_get_status_and_closes(void)
{
    add_dev(2, USB_CLASS_HID);
    add_dev(1, USB_CLASS_HUB);

    TEST_ASSERT_EQUAL(USB_HUB_PROBE_OK, usb_hub_probe_run());
    TEST_ASSERT_EQUAL(1, s_submit_calls);
    TEST_ASSERT_EQUAL(2, s_open_calls);
    TEST_ASSERT_EQUAL(2, s_close_calls);
    TEST_ASSERT_FALSE(usb_hub_probe_is_inflight());
    TEST_ASSERT_NULL(s_dev);

    const usb_setup_packet_t *setup = (const usb_setup_packet_t *)s_xfer_buf;
    TEST_ASSERT_EQUAL_HEX8(0x80, setup->bmRequestType);
    TEST_ASSERT_EQUAL_HEX8(0x00, setup->bRequest);
    TEST_ASSERT_EQUAL_UINT16(0, setup->wValue);
    TEST_ASSERT_EQUAL_UINT16(0, setup->wIndex);
    TEST_ASSERT_EQUAL_UINT16(2, setup->wLength);
    TEST_ASSERT_EQUAL_UINT32(200, s_mock_xfer.timeout_ms);
}

void test_hub_probe_absence_returns_unavail_and_closes_non_hubs(void)
{
    add_dev(2, USB_CLASS_HID);
    TEST_ASSERT_EQUAL(USB_HUB_PROBE_UNAVAIL, usb_hub_probe_run());
    TEST_ASSERT_EQUAL(0, s_submit_calls);
    TEST_ASSERT_EQUAL(1, s_open_calls);
    TEST_ASSERT_EQUAL(1, s_close_calls);
}

void test_hub_probe_submit_failure_rolls_back_and_closes(void)
{
    add_dev(1, USB_CLASS_HUB);
    s_submit_err = ESP_ERR_INVALID_STATE;

    TEST_ASSERT_EQUAL(USB_HUB_PROBE_ERROR, usb_hub_probe_run());
    TEST_ASSERT_EQUAL(1, s_submit_calls);
    TEST_ASSERT_EQUAL(1, s_close_calls);
    TEST_ASSERT_FALSE(usb_hub_probe_is_inflight());
    TEST_ASSERT_NULL(s_dev);
}

void test_hub_probe_timeout_defers_close_until_after_power_off_completion(void)
{
    add_dev(1, USB_CLASS_HUB);
    s_auto_complete = false;

    TEST_ASSERT_EQUAL(USB_HUB_PROBE_TIMEOUT, usb_hub_probe_run());
    TEST_ASSERT_TRUE(usb_hub_probe_is_inflight());
    TEST_ASSERT_EQUAL(0, s_close_calls);
    TEST_ASSERT_EQUAL(0, s_free_calls);
    TEST_ASSERT_NOT_NULL(s_dev);

    /* Simulate root-port power-off canceling the URB on the 1st pump (no DEV_GONE). */
    s_reply_status = USB_TRANSFER_STATUS_NO_DEVICE;
    s_reply_actual = 0;
    s_complete_on_pump_call = 1;

    usb_hub_probe_after_power_off();
    TEST_ASSERT_FALSE(usb_hub_probe_is_inflight());
    TEST_ASSERT_EQUAL(1, s_close_calls);
    TEST_ASSERT_NULL(s_dev);
}

void test_hub_probe_timeout_still_pending_after_power_off_does_not_close_or_block(void)
{
    add_dev(1, USB_CLASS_HUB);
    s_auto_complete = false;

    TEST_ASSERT_EQUAL(USB_HUB_PROBE_TIMEOUT, usb_hub_probe_run());
    TEST_ASSERT_TRUE(usb_hub_probe_is_inflight());
    TEST_ASSERT_EQUAL(0, s_close_calls);

    TickType_t before = s_now;
    usb_hub_probe_after_power_off();
    /* Bounded wait, still no premature close or free, so power-on proceeds. */
    TEST_ASSERT_LESS_OR_EQUAL_UINT32(USB_HUB_PROBE_POST_OFF_WAIT_MS, s_now - before);
    TEST_ASSERT_TRUE(usb_hub_probe_is_inflight());
    TEST_ASSERT_EQUAL(0, s_close_calls);
    TEST_ASSERT_EQUAL(0, s_free_calls);

    /* Later, URB finally returns and poll() performs deferred close cleanly. */
    finish_hub_urb(USB_TRANSFER_STATUS_CANCELED, 0, 0, 0);
    usb_hub_probe_poll();
    TEST_ASSERT_FALSE(usb_hub_probe_is_inflight());
    TEST_ASSERT_EQUAL(1, s_close_calls);
    TEST_ASSERT_NULL(s_dev);
}

void test_hub_probe_poll_drains_new_dev_events(void)
{
    s_pending_new_dev_events = 5;
    usb_hub_probe_poll();
    TEST_ASSERT_EQUAL(0, s_pending_new_dev_events);
}

static void test_partial_init_and_unavailable_client(void)
{
    usb_hub_probe_init();
    s_xfer = NULL;
    TEST_ASSERT_EQUAL(USB_HUB_PROBE_UNAVAIL, usb_hub_probe_run());
    s_client = NULL;
    s_dev = &s_fake_devs[0];
    usb_hub_probe_after_power_off();
    TEST_ASSERT_EQUAL(0, s_close_calls);
    s_dev = NULL;
    usb_hub_probe_poll();
    TEST_ASSERT_EQUAL(0, s_handle_events_calls);
    fault = ALLOC_ERROR;
    usb_hub_probe_init();
    TEST_ASSERT_EQUAL(USB_HUB_PROBE_UNAVAIL, usb_hub_probe_run());
    TEST_ASSERT_EQUAL(0, s_free_calls);
    fault = REGISTER_ERROR;
    usb_hub_probe_init();
    TEST_ASSERT_NULL(s_xfer);
    TEST_ASSERT_NULL(s_client);
    TEST_ASSERT_EQUAL(1, s_free_calls);
}

static void test_discovery_faults_close_only_open_handles(void)
{
    TEST_ASSERT_EQUAL(USB_HUB_PROBE_UNAVAIL, usb_hub_probe_run());
    add_dev(1, USB_CLASS_HUB);
    const probe_fault_t faults[] = { LIST_ERROR, OPEN_ERROR, OPEN_NULL, DESC_ERROR, DESC_NULL };
    for (unsigned i = 0; i < sizeof(faults) / sizeof(faults[0]); i++) {
        fault = faults[i];
        TEST_ASSERT_EQUAL(USB_HUB_PROBE_UNAVAIL, usb_hub_probe_run());
        TEST_ASSERT_EQUAL(s_open_calls, s_close_calls);
    }
    TEST_ASSERT_EQUAL(2, s_close_calls);
    TEST_ASSERT_EQUAL(0, s_submit_calls);
}

static void test_probe_rejects_bad_replies_and_logs_close_failure(void)
{
    add_dev(1, USB_CLASS_HUB);
    s_reply_status = USB_TRANSFER_STATUS_NO_DEVICE;
    TEST_ASSERT_EQUAL(USB_HUB_PROBE_ERROR, usb_hub_probe_run());
    s_reply_status = USB_TRANSFER_STATUS_COMPLETED;
    s_reply_actual--;
    fault = CLOSE_ERROR;
    int warnings = mock_logw_calls;
    TEST_ASSERT_EQUAL(USB_HUB_PROBE_ERROR, usb_hub_probe_run());
    TEST_ASSERT_EQUAL(warnings + 2, mock_logw_calls);
    TEST_ASSERT_EQUAL(2, s_close_calls);
    TEST_ASSERT_NULL(s_dev);
}

static void test_bounded_poll_and_failed_pump_preserve_pending_transfer(void)
{
    s_pending_new_dev_events = USB_HUB_PROBE_POLL_MAX_ITERS + 1;
    usb_hub_probe_poll();
    TEST_ASSERT_EQUAL(1, s_pending_new_dev_events);
    add_dev(1, USB_CLASS_HUB);
    s_auto_complete = false;
    fault = PUMP_ERROR;
    TEST_ASSERT_EQUAL(USB_HUB_PROBE_TIMEOUT, usb_hub_probe_run());
    TEST_ASSERT_EQUAL(USB_HUB_PROBE_TIMEOUT, usb_hub_probe_run());
    TEST_ASSERT_EQUAL(1, s_submit_calls);
    usb_hub_probe_after_power_off();
    TEST_ASSERT_TRUE(s_inflight);
    TEST_ASSERT_EQUAL(0, s_close_calls);
    finish_hub_urb(USB_TRANSFER_STATUS_NO_DEVICE, 0, 0, 0);
    usb_hub_probe_after_power_off();
    TEST_ASSERT_EQUAL(1, s_close_calls);
}

static void test_delayed_success_during_blocking_pump(void)
{
    add_dev(1, USB_CLASS_HUB);
    s_auto_complete = false;
    s_complete_on_pump_call = 2;
    TEST_ASSERT_EQUAL(USB_HUB_PROBE_OK, usb_hub_probe_run());
    TEST_ASSERT_EQUAL(1, s_close_calls);
    TEST_ASSERT_FALSE(s_inflight);
}

int main(void)
{
    UNITY_BEGIN();
    RUN_TEST(test_partial_init_and_unavailable_client);
    RUN_TEST(test_discovery_faults_close_only_open_handles);
    RUN_TEST(test_probe_rejects_bad_replies_and_logs_close_failure);
    RUN_TEST(test_bounded_poll_and_failed_pump_preserve_pending_transfer);
    RUN_TEST(test_delayed_success_during_blocking_pump);
    RUN_TEST(test_hub_probe_success_sends_standard_get_status_and_closes);
    RUN_TEST(test_hub_probe_absence_returns_unavail_and_closes_non_hubs);
    RUN_TEST(test_hub_probe_submit_failure_rolls_back_and_closes);
    RUN_TEST(test_hub_probe_timeout_defers_close_until_after_power_off_completion);
    RUN_TEST(test_hub_probe_timeout_still_pending_after_power_off_does_not_close_or_block);
    RUN_TEST(test_hub_probe_poll_drains_new_dev_events);
    return UNITY_END();
}
