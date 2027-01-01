/*
 * test_vial_rgb_adapter.c -- non-blocking timeout recovery, late completion,
 * disconnect cleanup, and non-echoing SET behavior for vial_rgb_adapter.c.
 */

#include "unity.h"
#include <setjmp.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>

#include "adapters/vial_rgb_adapter.c"

/* ---- Fakes -------------------------------------------------------------- */

typedef enum {
    OK, CREATE_FAIL, ALLOC_OUT_FAIL, ALLOC_IN_FAIL, REGISTER_FAIL,
    OPEN_FAIL, CONFIG_FAIL, NO_INTERFACE, NO_ENDPOINT, ONLY_IN, ONLY_OUT,
    CLAIM_FAIL, RELEASE_FAIL, CLOSE_FAIL, SUBMIT_IN_FAIL, SUBMIT_OUT_FAIL,
    INVALID_MODE, DETACH, DETACH_COMPLETE, NEW_SLOT, STOP_TASK
} scenario_t;
static scenario_t scenario;
static int allocations, deleted;
static jmp_buf task_exit;
static usb_transfer_status_t status;
static int length;
static TickType_t s_now;
static int s_halt_calls;
static int s_flush_calls;
static int s_clear_calls;
static int s_release_calls;
static int s_close_calls;
static int s_free_calls;
static int s_open_calls;
static int s_claim_calls;
static int s_out_submits;
static int s_in_submits;

static uint8_t s_out_buf[VIAL_RGB_PACKET_SIZE];
static uint8_t s_in_buf[VIAL_RGB_PACKET_SIZE];
static usb_transfer_t s_mock_out_xfer;
static usb_transfer_t s_mock_in_xfer;
static bool s_mock_out_inflight;
static bool s_mock_in_inflight;
static uint8_t s_saved_out_pkt[VIAL_RGB_PACKET_SIZE];

static bool s_auto_complete_out;
static bool s_auto_complete_in_get_mode;
static bool s_auto_complete_in_set_echo;
static bool s_last_out_was_get_mode;
static int s_set_mode_count;
static uint8_t s_last_set_mode_pkt[VIAL_RGB_PACKET_SIZE];

struct mock_usb_client { int id; };
struct mock_usb_device { int id; };

static struct mock_usb_client s_fake_client_obj;
static struct mock_usb_device s_fake_dev_1;
static struct mock_usb_device s_fake_dev_2;
static int s_next_dev_idx;

static const usb_config_desc_t s_cfg_desc = { .wTotalLength = 32, .bNumInterfaces = 2 };
static usb_intf_desc_t s_intf_desc = {
    .bInterfaceNumber = 1,
    .bNumEndpoints = 2,
    .bInterfaceClass = USB_CLASS_HID,
};
static usb_ep_desc_t s_ep_out = {
    .bEndpointAddress = 0x02,
    .bmAttributes = USB_BM_ATTRIBUTES_XFER_INT,
    .wMaxPacketSize = VIAL_RGB_PACKET_SIZE,
};
static const usb_ep_desc_t s_ep_in = {
    .bEndpointAddress = 0x82,
    .bmAttributes = USB_BM_ATTRIBUTES_XFER_INT,
    .wMaxPacketSize = VIAL_RGB_PACKET_SIZE,
};

TickType_t xTaskGetTickCount(void) { return s_now; }
void vTaskDelay(TickType_t ticks) { s_now += ticks; }
void vTaskDelete(TaskHandle_t task) { (void)task; deleted++; }
BaseType_t xTaskCreatePinnedToCore(void (*fn)(void *), const char *name,
                                   unsigned stack, void *arg, unsigned priority,
                                   TaskHandle_t *out, int core)
{
    (void)fn; (void)name; (void)stack; (void)arg; (void)priority; (void)out; (void)core;
    return scenario == CREATE_FAIL ? pdFALSE : pdPASS;
}

esp_err_t usb_host_client_register(const usb_host_client_config_t *cfg,
                                   usb_host_client_handle_t *client)
{
    (void)cfg;
    if (scenario == REGISTER_FAIL) return ESP_FAIL;
    *client = &s_fake_client_obj;
    return ESP_OK;
}
esp_err_t usb_host_client_deregister(usb_host_client_handle_t client) { (void)client; return ESP_OK; }
esp_err_t usb_host_client_unblock(usb_host_client_handle_t client) { (void)client; return ESP_OK; }

static void complete_out(usb_transfer_status_t status, int bytes);
static void complete_in(usb_transfer_status_t status, int bytes, const uint8_t *payload);
static void send_dev_gone(usb_device_handle_t dev);

esp_err_t usb_host_client_handle_events(usb_host_client_handle_t client, TickType_t ticks)
{
    (void)client;
    if (scenario == STOP_TASK) longjmp(task_exit, 1);
    if (scenario == DETACH || scenario == DETACH_COMPLETE) {
        send_dev_gone(s_dev);
        if (scenario == DETACH_COMPLETE) {
            if (s_mock_out_inflight) complete_out(USB_TRANSFER_STATUS_NO_DEVICE, 0);
            if (s_mock_in_inflight) complete_in(USB_TRANSFER_STATUS_NO_DEVICE, 0, NULL);
        }
        return ESP_OK;
    }
    if (scenario == NEW_SLOT) {
        scenario = OK;
        vial_rgb_adapter_flash_slot(2);
        return ESP_OK;
    }
    if (ticks != portMAX_DELAY) {
        s_now += ticks;
    }
    return ESP_ERR_TIMEOUT;
}

esp_err_t usb_host_device_open(usb_host_client_handle_t client, uint8_t addr,
                               usb_device_handle_t *dev)
{
    (void)client; (void)addr;
    s_open_calls++;
    if (scenario == OPEN_FAIL) return ESP_FAIL;
    *dev = (s_next_dev_idx++ == 0) ? &s_fake_dev_1 : &s_fake_dev_2;
    return ESP_OK;
}

esp_err_t usb_host_device_close(usb_host_client_handle_t client, usb_device_handle_t dev)
{
    (void)client; (void)dev;
    TEST_ASSERT_FALSE_MESSAGE(s_mock_out_inflight, "closed device while OUT transfer in flight");
    TEST_ASSERT_FALSE_MESSAGE(s_mock_in_inflight, "closed device while IN transfer in flight");
    s_close_calls++;
    return scenario == CLOSE_FAIL ? ESP_FAIL : ESP_OK;
}

esp_err_t usb_host_get_active_config_descriptor(usb_device_handle_t dev,
                                                const usb_config_desc_t **desc)
{
    (void)dev;
    if (scenario == CONFIG_FAIL) return ESP_FAIL;
    *desc = &s_cfg_desc;
    return ESP_OK;
}

const usb_intf_desc_t *usb_parse_interface_descriptor(const usb_config_desc_t *cfg,
                                                      uint8_t iface, uint8_t alt, int *offset)
{
    (void)cfg; (void)iface; (void)alt; (void)offset;
    return scenario == NO_INTERFACE ? NULL : &s_intf_desc;
}

const usb_ep_desc_t *usb_parse_endpoint_descriptor_by_index(const usb_intf_desc_t *iface,
                                                            int index, uint16_t total, int *offset)
{
    (void)iface; (void)total; (void)offset;
    if (scenario == NO_ENDPOINT) return NULL;
    if (scenario == ONLY_IN) return &s_ep_in;
    if (scenario == ONLY_OUT) return &s_ep_out;
    return (index == 0) ? &s_ep_out : &s_ep_in;
}

esp_err_t usb_host_interface_claim(usb_host_client_handle_t client, usb_device_handle_t dev,
                                   uint8_t iface, uint8_t alt)
{
    (void)client; (void)dev; (void)iface; (void)alt;
    s_claim_calls++;
    return scenario == CLAIM_FAIL ? ESP_FAIL : ESP_OK;
}

esp_err_t usb_host_interface_release(usb_host_client_handle_t client, usb_device_handle_t dev,
                                     uint8_t iface)
{
    (void)client; (void)dev; (void)iface;
    TEST_ASSERT_FALSE_MESSAGE(s_mock_out_inflight, "released interface while OUT transfer in flight");
    TEST_ASSERT_FALSE_MESSAGE(s_mock_in_inflight, "released interface while IN transfer in flight");
    s_release_calls++;
    return scenario == RELEASE_FAIL ? ESP_FAIL : ESP_OK;
}

esp_err_t usb_host_endpoint_halt(usb_device_handle_t dev, uint8_t ep)
{
    (void)dev; (void)ep;
    s_halt_calls++;
    return ESP_OK;
}

esp_err_t usb_host_endpoint_flush(usb_device_handle_t dev, uint8_t ep)
{
    (void)dev; (void)ep;
    s_flush_calls++;
    return ESP_OK;
}

esp_err_t usb_host_endpoint_clear(usb_device_handle_t dev, uint8_t ep)
{
    (void)dev; (void)ep;
    s_clear_calls++;
    return ESP_OK;
}

esp_err_t usb_host_transfer_alloc(size_t size, int isoc, usb_transfer_t **transfer)
{
    (void)size; (void)isoc;
    allocations++;
    if ((allocations == 1 && scenario == ALLOC_OUT_FAIL) ||
        (allocations == 2 && scenario == ALLOC_IN_FAIL)) return ESP_ERR_NO_MEM;
    *transfer = allocations == 1 ? &s_mock_out_xfer : &s_mock_in_xfer;
    return ESP_OK;
}

esp_err_t usb_host_transfer_free(usb_transfer_t *transfer)
{
    (void)transfer;
    TEST_ASSERT_FALSE_MESSAGE(s_mock_out_inflight || s_mock_in_inflight,
                              "freed transfer while in flight");
    s_free_calls++;
    return ESP_OK;
}

static void complete_out(usb_transfer_status_t status, int bytes)
{
    TEST_ASSERT_TRUE(s_mock_out_inflight);
    s_mock_out_inflight = false;
    s_mock_out_xfer.status = status;
    s_mock_out_xfer.actual_num_bytes = bytes;
    s_mock_out_xfer.callback(&s_mock_out_xfer);
}

static void complete_in(usb_transfer_status_t status, int bytes, const uint8_t *payload)
{
    TEST_ASSERT_TRUE(s_mock_in_inflight);
    s_mock_in_inflight = false;
    s_mock_in_xfer.status = status;
    s_mock_in_xfer.actual_num_bytes = bytes;
    if (payload) {
        memcpy(s_in_buf, payload, VIAL_RGB_PACKET_SIZE);
    }
    s_mock_in_xfer.callback(&s_mock_in_xfer);
}

static void make_get_mode_reply(uint8_t out[VIAL_RGB_PACKET_SIZE])
{
    memset(out, 0, VIAL_RGB_PACKET_SIZE);
    out[0] = VIA_ID_LIGHTING_GET_VALUE;
    out[1] = VIALRGB_CMD_GET_MODE;
    out[2] = 5;    /* mode = 5 */
    out[4] = 128;  /* speed */
    out[5] = 42;   /* hue */
    out[6] = 200;  /* sat */
    out[7] = 180;  /* val */
}

esp_err_t usb_host_transfer_submit(usb_transfer_t *transfer)
{
    if (transfer == &s_mock_out_xfer) {
        TEST_ASSERT_FALSE_MESSAGE(s_mock_out_inflight, "resubmitted OUT while in flight");
        if (scenario == SUBMIT_OUT_FAIL) {
            scenario = OK;
            return ESP_FAIL;
        }
        s_out_submits++;
        s_mock_out_inflight = true;
        memcpy(s_saved_out_pkt, transfer->data_buffer, VIAL_RGB_PACKET_SIZE);
        s_last_out_was_get_mode = (transfer->data_buffer[0] == VIA_ID_LIGHTING_GET_VALUE);
        if (transfer->data_buffer[0] == VIA_ID_LIGHTING_SET_VALUE) {
            s_set_mode_count++;
            memcpy(s_last_set_mode_pkt, transfer->data_buffer, VIAL_RGB_PACKET_SIZE);
        }
        if (s_auto_complete_out) {
            complete_out(status, length);
        }
        return ESP_OK;
    }
    if (transfer == &s_mock_in_xfer) {
        TEST_ASSERT_FALSE_MESSAGE(s_mock_in_inflight, "resubmitted IN while in flight");
        if (scenario == SUBMIT_IN_FAIL) return ESP_FAIL;
        s_in_submits++;
        s_mock_in_inflight = true;
        if (s_last_out_was_get_mode && s_auto_complete_in_get_mode) {
            uint8_t reply[VIAL_RGB_PACKET_SIZE];
            make_get_mode_reply(reply);
            if (scenario == INVALID_MODE) reply[0] = 0;
            complete_in(status, length, reply);
        } else if (!s_last_out_was_get_mode && s_auto_complete_in_set_echo) {
            complete_in(status, length, s_saved_out_pkt);
        }
        return ESP_OK;
    }
    TEST_FAIL_MESSAGE("unexpected transfer pointer");
    return ESP_ERR_INVALID_ARG;
}

static void send_dev_gone(usb_device_handle_t dev)
{
    const usb_host_client_event_msg_t msg = {
        .event = USB_HOST_CLIENT_EVENT_DEV_GONE,
        .dev_gone.dev_hdl = dev,
    };
    client_event(&msg, NULL);
}

void setUp(void)
{
    scenario = OK;
    status = USB_TRANSFER_STATUS_COMPLETED;
    length = VIAL_RGB_PACKET_SIZE;
    allocations = deleted = 0;
    s_intf_desc.bNumEndpoints = 2;
    s_intf_desc.bInterfaceClass = USB_CLASS_HID;
    s_ep_out.bmAttributes = USB_BM_ATTRIBUTES_XFER_INT;
    s_ep_out.wMaxPacketSize = VIAL_RGB_PACKET_SIZE;
    s_now = 0;
    s_halt_calls = 0;
    s_flush_calls = 0;
    s_clear_calls = 0;
    s_release_calls = 0;
    s_close_calls = 0;
    s_free_calls = 0;
    s_open_calls = 0;
    s_claim_calls = 0;
    s_out_submits = 0;
    s_in_submits = 0;
    s_set_mode_count = 0;
    s_next_dev_idx = 0;
    s_mock_out_inflight = false;
    s_mock_in_inflight = false;
    s_auto_complete_out = true;
    s_auto_complete_in_get_mode = true;
    s_auto_complete_in_set_echo = true;
    s_last_out_was_get_mode = false;
    memset(s_out_buf, 0, sizeof(s_out_buf));
    memset(s_in_buf, 0, sizeof(s_in_buf));
    memset(s_saved_out_pkt, 0, sizeof(s_saved_out_pkt));
    memset(s_last_set_mode_pkt, 0, sizeof(s_last_set_mode_pkt));

    s_mock_out_xfer = (usb_transfer_t){ .data_buffer = s_out_buf, .data_buffer_size = sizeof(s_out_buf) };
    s_mock_in_xfer = (usb_transfer_t){ .data_buffer = s_in_buf, .data_buffer_size = sizeof(s_in_buf) };

    s_client = &s_fake_client_obj;
    s_attach = 0;
    s_slot = -1;
    s_attached = false;
    s_dev = NULL;
    s_out_transfer = &s_mock_out_xfer;
    s_in_transfer = &s_mock_in_xfer;
    s_iface = s_out = s_in = 0;
    s_out_busy = false;
    s_in_busy = false;
    s_claimed = false;
    s_saved = false;
    s_out_timed_out = false;
    s_in_needs_clear = false;
    s_restore_attempts = 0;
    memset(&s_baseline, 0, sizeof(s_baseline));
}

void tearDown(void) {}

/* ---- Tests -------------------------------------------------------------- */

void test_timeout_never_calls_halt_and_late_completion_restores_baseline(void)
{
    vial_rgb_adapter_attach(2, 1);
    vial_rgb_step(&s_fake_client_obj);
    TEST_ASSERT_TRUE(s_attached);
    TEST_ASSERT_EQUAL(1, s_claim_calls);

    /* Let GET_MODE succeed, then wedge OUT on the first SET_MODE. */
    vial_rgb_build_get_mode(s_out_transfer->data_buffer);
    TEST_ASSERT_TRUE(send_out(250));
    TEST_ASSERT_TRUE(recv_in(250, true));
    TEST_ASSERT_TRUE(vial_rgb_parse_get_mode(s_in_transfer->data_buffer, &s_baseline));
    s_saved = true;

    s_auto_complete_out = false;
    vial_rgb_adapter_flash_slot(1);
    vial_rgb_step(&s_fake_client_obj);

    /* Timed out: no halt/flush, OUT transfer still in flight and untouched. */
    TEST_ASSERT_EQUAL(0, s_halt_calls);
    TEST_ASSERT_EQUAL(0, s_flush_calls);
    TEST_ASSERT_TRUE(s_out_busy);
    TEST_ASSERT_TRUE(s_mock_out_inflight);
    TEST_ASSERT_TRUE(s_out_timed_out);

    /* While busy, another step must only pump and never mutate or resubmit. */
    int submits_before = s_out_submits;
    vial_rgb_step(&s_fake_client_obj);
    TEST_ASSERT_EQUAL(submits_before, s_out_submits);
    TEST_ASSERT_EQUAL_MEMORY(s_saved_out_pkt, s_out_buf, VIAL_RGB_PACKET_SIZE);

    /* Late OUT completion arrives: next step clears timed-out flag and restores baseline. */
    s_auto_complete_out = true;
    complete_out(USB_TRANSFER_STATUS_COMPLETED, VIAL_RGB_PACKET_SIZE);
    vial_rgb_step(&s_fake_client_obj);

    TEST_ASSERT_FALSE(s_out_busy);
    TEST_ASSERT_FALSE(s_out_timed_out);
    TEST_ASSERT_FALSE(s_saved);
    TEST_ASSERT_EQUAL_UINT8(5, s_last_set_mode_pkt[2]); /* baseline mode=5 restored */
    TEST_ASSERT_EQUAL(0, s_halt_calls);
}

void test_disconnect_with_inflight_transfer_waits_for_completion_then_reenumerates(void)
{
    vial_rgb_adapter_attach(2, 1);
    vial_rgb_step(&s_fake_client_obj);
    TEST_ASSERT_NOT_NULL(s_dev);

    /* Wedge OUT transfer. */
    s_auto_complete_out = false;
    vial_rgb_adapter_flash_slot(0);
    vial_rgb_step(&s_fake_client_obj);
    TEST_ASSERT_TRUE(s_out_busy);
    TEST_ASSERT_EQUAL(0, s_halt_calls);

    /* DEV_GONE arrives while OUT is still in flight. */
    send_dev_gone(s_dev);
    TEST_ASSERT_FALSE(s_attached);

    /* Stepping while still in flight must NOT release or close. */
    vial_rgb_step(&s_fake_client_obj);
    TEST_ASSERT_EQUAL(0, s_release_calls);
    TEST_ASSERT_EQUAL(0, s_close_calls);
    TEST_ASSERT_EQUAL(0, s_free_calls);
    TEST_ASSERT_NOT_NULL(s_dev);

    /* Port cycle cancels the URB; late completion arrives. */
    complete_out(USB_TRANSFER_STATUS_NO_DEVICE, 0);

    /* First step clears s_out_timed_out, next releases & closes cleanly. */
    vial_rgb_step(&s_fake_client_obj);
    vial_rgb_step(&s_fake_client_obj);
    TEST_ASSERT_EQUAL(1, s_release_calls);
    TEST_ASSERT_EQUAL(1, s_close_calls);
    TEST_ASSERT_NULL(s_dev);

    /* Re-enumeration attaches the new device cleanly. */
    vial_rgb_adapter_attach(3, 1);
    vial_rgb_step(&s_fake_client_obj);
    TEST_ASSERT_NOT_NULL(s_dev);
    TEST_ASSERT_TRUE(s_attached);
    TEST_ASSERT_EQUAL(2, s_open_calls);
    TEST_ASSERT_EQUAL(2, s_claim_calls);
}

void test_keyboard_without_set_echo_flashes_and_restores_without_halt(void)
{
    s_auto_complete_in_set_echo = false;

    vial_rgb_adapter_attach(2, 1);
    vial_rgb_step(&s_fake_client_obj);
    TEST_ASSERT_TRUE(s_attached);

    vial_rgb_adapter_flash_slot(2);
    vial_rgb_step(&s_fake_client_obj);

    /* 3 flash phases (color, off, color) + 1 baseline restore = 4 SET_MODE writes. */
    TEST_ASSERT_EQUAL(0, s_halt_calls);
    TEST_ASSERT_EQUAL(4, s_set_mode_count);
    TEST_ASSERT_FALSE(s_saved);
    TEST_ASSERT_EQUAL_UINT8(5, s_last_set_mode_pkt[2]); /* baseline mode=5 */
    /* IN transfer stays safely armed without being resubmitted or halted. */
    TEST_ASSERT_TRUE(s_in_busy);

    /* Disconnect while IN drain is armed must wait for IN completion before closing. */
    send_dev_gone(s_dev);
    vial_rgb_step(&s_fake_client_obj);
    TEST_ASSERT_EQUAL(0, s_release_calls);
    TEST_ASSERT_EQUAL(0, s_close_calls);

    complete_in(USB_TRANSFER_STATUS_NO_DEVICE, 0, NULL);
    vial_rgb_step(&s_fake_client_obj);
    TEST_ASSERT_EQUAL(1, s_release_calls);
    TEST_ASSERT_EQUAL(1, s_close_calls);
    TEST_ASSERT_NULL(s_dev);
}

static void test_task_resource_failures(void)
{
    scenario = CREATE_FAIL;
    int logs = mock_logw_calls;
    vial_rgb_adapter_init();
    TEST_ASSERT_EQUAL(logs + 1, mock_logw_calls);
    s_client = NULL;
    vial_rgb_adapter_attach(2, 1);
    vial_rgb_adapter_flash_slot(1);
    TEST_ASSERT_EQUAL(-1, s_slot);
    const scenario_t faults[] = { ALLOC_OUT_FAIL, ALLOC_IN_FAIL, REGISTER_FAIL };
    for (int i = 0; i < 3; i++) {
        scenario = faults[i];
        allocations = s_free_calls = 0;
        vial_rgb_task(NULL);
        TEST_ASSERT_EQUAL(i, s_free_calls);
        TEST_ASSERT_EQUAL(i + 1, deleted);
        TEST_ASSERT_NULL(s_client);
    }
    scenario = STOP_TASK;
    allocations = 0;
    vial_rgb_adapter_init();
    if (setjmp(task_exit) == 0) vial_rgb_task(NULL);
    TEST_ASSERT_TRUE(s_attached);
    TEST_ASSERT_EQUAL_PTR(&s_fake_client_obj, s_client);
}

static void test_invalid_endpoints_and_failed_claim_do_not_attach(void)
{
    const scenario_t faults[] = { OPEN_FAIL, CONFIG_FAIL, NO_INTERFACE, NO_ENDPOINT,
                                  ONLY_IN, ONLY_OUT, CLAIM_FAIL };
    for (unsigned i = 0; i < sizeof(faults) / sizeof(faults[0]); i++) {
        scenario = faults[i];
        attach(2, 1);
        TEST_ASSERT_FALSE(s_attached);
        vial_rgb_step(s_client);
        TEST_ASSERT_NULL(s_dev);
    }
    scenario = OK;
    s_intf_desc.bNumEndpoints = 1;
    TEST_ASSERT_FALSE(find_endpoints());
    s_intf_desc.bNumEndpoints = 2;
    s_intf_desc.bInterfaceClass = 0;
    TEST_ASSERT_FALSE(find_endpoints());
    s_intf_desc.bInterfaceClass = USB_CLASS_HID;
    s_ep_out.bmAttributes = 0;
    TEST_ASSERT_FALSE(find_endpoints());
    s_ep_out.bmAttributes = USB_BM_ATTRIBUTES_XFER_INT;
    s_ep_out.wMaxPacketSize--;
    TEST_ASSERT_FALSE(find_endpoints());
}

static void test_disconnect_retries_release_then_close(void)
{
    attach(2, 1);
    usb_host_client_event_msg_t msg = { .event = USB_HOST_CLIENT_EVENT_NEW_DEV };
    client_event(&msg, NULL);
    send_dev_gone(&s_fake_dev_2);
    TEST_ASSERT_TRUE(s_attached);
    send_dev_gone(s_dev);
    scenario = RELEASE_FAIL;
    vial_rgb_step(s_client);
    TEST_ASSERT_TRUE(s_claimed);
    TEST_ASSERT_EQUAL(0, s_close_calls);
    scenario = CLOSE_FAIL;
    vial_rgb_step(s_client);
    TEST_ASSERT_FALSE(s_claimed);
    TEST_ASSERT_NOT_NULL(s_dev);
    scenario = OK;
    s_slot = 1;
    vial_rgb_step(s_client);
    TEST_ASSERT_NULL(s_dev);
    TEST_ASSERT_EQUAL(2, s_close_calls);
    TEST_ASSERT_EQUAL(2, s_release_calls);
    TEST_ASSERT_EQUAL(0, s_out_submits);
}

static void test_transfer_errors_do_not_accept_partial_packets(void)
{
    TEST_ASSERT_FALSE(send_out(1));
    TEST_ASSERT_FALSE(set_mode(&s_baseline, NULL));
    TEST_ASSERT_FALSE(recv_in(1, true));
    attach(2, 1);
    scenario = SUBMIT_OUT_FAIL;
    TEST_ASSERT_FALSE(flash(1));
    TEST_ASSERT_FALSE(s_out_busy);
    scenario = SUBMIT_IN_FAIL;
    TEST_ASSERT_FALSE(flash(1));
    TEST_ASSERT_FALSE(s_in_busy);
    scenario = INVALID_MODE;
    TEST_ASSERT_FALSE(flash(1));
    TEST_ASSERT_FALSE(s_saved);
    scenario = OK;
    length--;
    TEST_ASSERT_FALSE(send_out(10));
    TEST_ASSERT_FALSE(recv_in(10, true));
    TEST_ASSERT_EQUAL(0, s_clear_calls);
    status = USB_TRANSFER_STATUS_STALL;
    TEST_ASSERT_FALSE(send_out(10));
    TEST_ASSERT_FALSE(recv_in(10, true));
    TEST_ASSERT_EQUAL(2, s_clear_calls);
    status = USB_TRANSFER_STATUS_CANCELED;
    TEST_ASSERT_FALSE(recv_in(10, true));
    TEST_ASSERT_EQUAL(2, s_clear_calls);
}

static void test_late_errors_clear_once_and_bound_restore_attempts(void)
{
    attach(2, 1);
    s_auto_complete_in_set_echo = false;
    TEST_ASSERT_FALSE(recv_in(1, true));
    TEST_ASSERT_TRUE(arm_in());
    TEST_ASSERT_EQUAL(1, s_in_submits);
    complete_in(USB_TRANSFER_STATUS_STALL, 0, NULL);
    TEST_ASSERT_TRUE(arm_in());
    TEST_ASSERT_EQUAL(1, s_clear_calls);
    complete_in(USB_TRANSFER_STATUS_STALL, 0, NULL);
    vial_rgb_step(s_client);
    TEST_ASSERT_EQUAL(2, s_clear_calls);
    s_auto_complete_out = false;
    TEST_ASSERT_FALSE(send_out(1));
    TEST_ASSERT_FALSE(send_out(1));
    TEST_ASSERT_FALSE(flash(1));
    TEST_ASSERT_FALSE(set_mode(&s_baseline, NULL));
    TEST_ASSERT_FALSE(restore_baseline());
    complete_out(USB_TRANSFER_STATUS_STALL, 0);
    vial_rgb_step(s_client);
    TEST_ASSERT_EQUAL(3, s_clear_calls);
    s_saved = true;
    status = USB_TRANSFER_STATUS_STALL;
    s_auto_complete_out = true;
    TEST_ASSERT_FALSE(restore_baseline());
    TEST_ASSERT_EQUAL(2, s_restore_attempts);
    scenario = OK;
    s_auto_complete_out = false;
    TEST_ASSERT_FALSE(send_out(1));
    complete_out(USB_TRANSFER_STATUS_COMPLETED, VIAL_RGB_PACKET_SIZE);
    vial_rgb_step(s_client);
    TEST_ASSERT_EQUAL(4, s_out_submits);
    TEST_ASSERT_TRUE(s_saved);
}

static void test_pending_disconnect_and_completion_races(void)
{
    for (int i = 0; i < 2; i++) {
        scenario = i ? DETACH_COMPLETE : DETACH;
        attach(2, 1);
        s_auto_complete_out = false;
        TEST_ASSERT_FALSE(send_out(10));
        if (s_mock_out_inflight) complete_out(USB_TRANSFER_STATUS_NO_DEVICE, 0);
        vial_rgb_step(s_client);
        vial_rgb_step(s_client);
        TEST_ASSERT_NULL(s_dev);
        attach(2, 1);
        s_auto_complete_in_set_echo = false;
        TEST_ASSERT_FALSE(recv_in(10, true));
        if (s_mock_in_inflight) complete_in(USB_TRANSFER_STATUS_STALL, 0, NULL);
        vial_rgb_step(s_client);
        TEST_ASSERT_NULL(s_dev);
    }
    TEST_ASSERT_EQUAL(0, s_clear_calls);
}

static void test_slot_preemption_and_unplug_during_flash(void)
{
    attach(2, 1);
    scenario = NEW_SLOT;
    TEST_ASSERT_TRUE(flash(1));
    TEST_ASSERT_EQUAL(5, s_set_mode_count);
    scenario = DETACH;
    TEST_ASSERT_FALSE(flash(1));
    TEST_ASSERT_FALSE(s_attached);
    TEST_ASSERT_FALSE(s_saved);
}

static void test_unplug_during_echo_stops_phase(void)
{
    attach(2, 1);
    scenario = DETACH_COMPLETE;
    s_auto_complete_in_set_echo = false;
    TEST_ASSERT_FALSE(flash(1));
    TEST_ASSERT_FALSE(s_attached);
    TEST_ASSERT_EQUAL(1, s_set_mode_count);
}

static void test_failed_phase_restores_but_does_not_report_success(void)
{
    attach(2, 1);
    s_saved = true;
    scenario = SUBMIT_OUT_FAIL;
    TEST_ASSERT_FALSE(flash(1));
    TEST_ASSERT_FALSE(s_saved);
    TEST_ASSERT_EQUAL(1, s_restore_attempts);
}

int main(void)
{
    UNITY_BEGIN();
    RUN_TEST(test_failed_phase_restores_but_does_not_report_success);
    RUN_TEST(test_task_resource_failures);
    RUN_TEST(test_invalid_endpoints_and_failed_claim_do_not_attach);
    RUN_TEST(test_disconnect_retries_release_then_close);
    RUN_TEST(test_transfer_errors_do_not_accept_partial_packets);
    RUN_TEST(test_late_errors_clear_once_and_bound_restore_attempts);
    RUN_TEST(test_pending_disconnect_and_completion_races);
    RUN_TEST(test_slot_preemption_and_unplug_during_flash);
    RUN_TEST(test_unplug_during_echo_stops_phase);
    RUN_TEST(test_timeout_never_calls_halt_and_late_completion_restores_baseline);
    RUN_TEST(test_disconnect_with_inflight_transfer_waits_for_completion_then_reenumerates);
    RUN_TEST(test_keyboard_without_set_echo_flashes_and_restores_without_halt);
    return UNITY_END();
}
