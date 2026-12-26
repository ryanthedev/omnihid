/*
 * test_hid_host_ctrl.c -- control transfers of the vendored HID driver.
 *
 * The driver file is included directly, on a fake USB Host Library. A test
 * scripts how the device ends each control transfer and checks what the
 * driver makes of it. Pins our changes to components/usb_host_hid.
 */

#include "unity.h"

/* What the driver gets through ESP-IDF's own headers. */
#include <assert.h>
#include <inttypes.h>
#include <stdlib.h>
#include <string.h>
#define unlikely(x)        (x)
#define MALLOC_CAP_DEFAULT 0
void *heap_caps_calloc(size_t n, size_t size, uint32_t caps);

#include "hid_host.c"

/* ---- Fakes -------------------------------------------------------------- */

typedef struct {
    bool answers;                   /* false: the transfer stays pending */
    usb_transfer_status_t status;
    int actual;                     /* bytes, setup packet included */
    uint8_t data[4];                /* data stage */
} reply_t;

typedef struct {
    int count;                      /* binary semaphore or free mutex: 1 */
    TickType_t waited;              /* longest wait that ran out */
} sem_t_;

static reply_t s_reply;
static bool s_inflight;
static usb_transfer_t *s_submitted;
static int s_submits;
static TickType_t s_lock_wait;      /* timeout of the last lock take */

static sem_t_ s_done, s_busy;
static uint8_t s_buffer[HID_MIN_REPORT_DESC_LEN];
static usb_transfer_t s_xfer;
static hid_driver_t s_driver;
static hid_device_t s_device;
static hid_iface_t s_iface;
static uint8_t s_desc[4];
static const usb_device_desc_t s_dev_desc = { .bMaxPacketSize0 = 8 };

int xSemaphoreTake(SemaphoreHandle_t sem, TickType_t ticks)
{
    sem_t_ *s = sem;
    if (s == &s_busy) {
        s_lock_wait = ticks;
    }
    if (s->count > 0) {
        s->count = 0;
        return pdTRUE;
    }
    if (ticks > s->waited) {
        s->waited = ticks;
    }
    return pdFALSE;
}

int xSemaphoreGive(SemaphoreHandle_t sem)
{
    ((sem_t_ *)sem)->count = 1;
    return pdTRUE;
}

/* The device ends the pending transfer with s_reply. */
static void complete(void)
{
    s_submitted->status = s_reply.status;
    s_submitted->actual_num_bytes = s_reply.actual;
    memcpy(s_submitted->data_buffer + USB_SETUP_PACKET_SIZE, s_reply.data,
           sizeof(s_reply.data));
    s_inflight = false;
    s_submitted->callback(s_submitted);
}

esp_err_t usb_host_transfer_submit_control(usb_host_client_handle_t client,
                                           usb_transfer_t *transfer)
{
    (void)client;
    if (s_inflight) {
        return ESP_ERR_NOT_FINISHED;
    }
    s_submits++;
    s_inflight = true;
    s_submitted = transfer;
    if (s_reply.answers) {
        complete();
    }
    return ESP_OK;
}

esp_err_t usb_host_get_device_descriptor(usb_device_handle_t dev, const usb_device_desc_t **desc)
{
    (void)dev;
    *desc = &s_dev_desc;
    return ESP_OK;
}

/* The rest of the driver links against these but no test gets there. */
#define U __attribute__((unused))
#define UNUSED_FAKE(ret_type, name, params) \
    ret_type name params { TEST_FAIL_MESSAGE("unexpected " #name); return 0; }
UNUSED_FAKE(SemaphoreHandle_t, xSemaphoreCreateBinary, (void))
UNUSED_FAKE(SemaphoreHandle_t, xSemaphoreCreateMutex, (void))
UNUSED_FAKE(SemaphoreHandle_t, xSemaphoreCreateMutexStatic, (StaticSemaphore_t *b U))
UNUSED_FAKE(void *, heap_caps_calloc, (size_t n U, size_t s U, uint32_t c U))
void vSemaphoreDelete(SemaphoreHandle_t s U) { }
void vTaskDelete(TaskHandle_t t U) { }
UNUSED_FAKE(BaseType_t, xTaskCreatePinnedToCore, (void (*f)(void *) U, const char *n U, unsigned s U, void *a U, unsigned p U, TaskHandle_t *o U, int c U))
UNUSED_FAKE(esp_err_t, usb_host_client_register, (const usb_host_client_config_t *c U, usb_host_client_handle_t *h U))
UNUSED_FAKE(esp_err_t, usb_host_client_deregister, (usb_host_client_handle_t c U))
UNUSED_FAKE(esp_err_t, usb_host_client_handle_events, (usb_host_client_handle_t c U, TickType_t t U))
UNUSED_FAKE(esp_err_t, usb_host_client_unblock, (usb_host_client_handle_t c U))
UNUSED_FAKE(esp_err_t, usb_host_device_open, (usb_host_client_handle_t c U, uint8_t a U, usb_device_handle_t *d U))
UNUSED_FAKE(esp_err_t, usb_host_device_close, (usb_host_client_handle_t c U, usb_device_handle_t d U))
UNUSED_FAKE(esp_err_t, usb_host_device_info, (usb_device_handle_t d U, usb_device_info_t *i U))
UNUSED_FAKE(esp_err_t, usb_host_get_active_config_descriptor, (usb_device_handle_t d U, const usb_config_desc_t **c U))
UNUSED_FAKE(esp_err_t, usb_host_interface_claim, (usb_host_client_handle_t c U, usb_device_handle_t d U, uint8_t i U, uint8_t a U))
UNUSED_FAKE(esp_err_t, usb_host_interface_release, (usb_host_client_handle_t c U, usb_device_handle_t d U, uint8_t i U))
UNUSED_FAKE(esp_err_t, usb_host_endpoint_halt, (usb_device_handle_t d U, uint8_t e U))
UNUSED_FAKE(esp_err_t, usb_host_endpoint_flush, (usb_device_handle_t d U, uint8_t e U))
UNUSED_FAKE(esp_err_t, usb_host_endpoint_clear, (usb_device_handle_t d U, uint8_t e U))
UNUSED_FAKE(esp_err_t, usb_host_transfer_alloc, (size_t s U, int i U, usb_transfer_t **t U))
UNUSED_FAKE(esp_err_t, usb_host_transfer_free, (usb_transfer_t *t U))
UNUSED_FAKE(esp_err_t, usb_host_transfer_submit, (usb_transfer_t *t U))
UNUSED_FAKE(const usb_standard_desc_t *, usb_parse_next_descriptor_of_type, (const usb_standard_desc_t *d U, uint16_t t U, uint8_t y U, int *o U))
UNUSED_FAKE(const usb_ep_desc_t *, usb_parse_endpoint_descriptor_by_index, (const usb_intf_desc_t *d U, int i U, uint16_t t U, int *o U))

/* ---- Fixture ------------------------------------------------------------- */

static void reply(usb_transfer_status_t status, int actual, uint8_t first)
{
    s_reply = (reply_t){ .answers = true, .status = status, .actual = actual,
                         .data = { first, 0x22, 0x33, 0x44 } };
}

static void no_reply(void)
{
    s_reply = (reply_t){ .answers = false };
}

void setUp(void)
{
    s_done = (sem_t_){ 0 };
    s_busy = (sem_t_){ .count = 1 };
    s_inflight = false;
    s_submits = 0;
    s_xfer = (usb_transfer_t){ .data_buffer = s_buffer, .data_buffer_size = sizeof(s_buffer) };
    s_device = (hid_device_t){ .device_busy = &s_busy, .ctrl_xfer_done = &s_done,
                               .ctrl_xfer = &s_xfer };
    s_iface = (hid_iface_t){ .parent = &s_device, .state = HID_INTERFACE_STATE_ACTIVE };
    memset(s_desc, 0xee, sizeof(s_desc));
    s_hid_driver = &s_driver;
    STAILQ_INIT(&s_driver.hid_devices_tailq);
    STAILQ_INIT(&s_driver.hid_ifaces_tailq);
    STAILQ_INSERT_TAIL(&s_driver.hid_ifaces_tailq, &s_iface, tailq_entry);
}

void tearDown(void)
{
    TEST_ASSERT_EQUAL_MESSAGE(1, s_busy.count, "device lock not released");
}

#define UNTOUCHED ((hid_report_protocol_t)77)
static hid_report_protocol_t s_proto;

static esp_err_t get_protocol(void)
{
    s_proto = UNTOUCHED;
    return hid_class_request_get_protocol_timeout(&s_iface, &s_proto, 1000);
}

static esp_err_t get_descriptor(void)
{
    const hid_class_request_t req = { .bRequest = USB_B_REQUEST_GET_DESCRIPTOR,
                                      .wLength = sizeof(s_desc), .data = s_desc };
    return usb_class_request_get_descriptor(&s_device, &req);
}

/* ---- Tests ---------------------------------------------------------------- */

void test_answer_is_returned(void)
{
    reply(USB_TRANSFER_STATUS_COMPLETED, 9, HID_REPORT_PROTOCOL_REPORT);
    TEST_ASSERT_EQUAL(ESP_OK, get_protocol());
    TEST_ASSERT_EQUAL(HID_REPORT_PROTOCOL_REPORT, s_proto);
}

void test_stall_is_invalid_response(void)
{
    reply(USB_TRANSFER_STATUS_STALL, 0, 0);
    TEST_ASSERT_EQUAL(ESP_ERR_INVALID_RESPONSE, get_protocol());
    TEST_ASSERT_EQUAL(UNTOUCHED, s_proto);
}

/* The adapter reads INVALID_RESPONSE and INVALID_SIZE as "not supported". */
void test_other_failures_do_not_read_as_unsupported(void)
{
    static const usb_transfer_status_t failed[] = {
        USB_TRANSFER_STATUS_ERROR, USB_TRANSFER_STATUS_TIMED_OUT,
        USB_TRANSFER_STATUS_CANCELED, USB_TRANSFER_STATUS_OVERFLOW,
        USB_TRANSFER_STATUS_SKIPPED, USB_TRANSFER_STATUS_NO_DEVICE,
    };
    for (size_t i = 0; i < sizeof(failed) / sizeof(failed[0]); i++) {
        reply(failed[i], 0, 0);
        TEST_ASSERT_EQUAL(ESP_FAIL, get_protocol());
        TEST_ASSERT_EQUAL(UNTOUCHED, s_proto);
    }
}

void test_empty_reply_is_not_ok(void)
{
    reply(USB_TRANSFER_STATUS_COMPLETED, 8, 0);
    TEST_ASSERT_EQUAL(ESP_ERR_INVALID_SIZE, get_protocol());
    TEST_ASSERT_EQUAL(UNTOUCHED, s_proto);
}

void test_reply_shorter_than_the_setup_packet_copies_nothing(void)
{
    for (int actual = 0; actual < USB_SETUP_PACKET_SIZE; actual++) {
        uint8_t report[4] = { 0xee, 0xee, 0xee, 0xee };
        size_t length = sizeof(report);
        reply(USB_TRANSFER_STATUS_COMPLETED, actual, 0x11);
        TEST_ASSERT_EQUAL(ESP_ERR_INVALID_SIZE,
                          hid_class_request_get_report(&s_iface, 1, 0, report, &length));
        TEST_ASSERT_EACH_EQUAL_HEX8(0xee, report, sizeof(report));
        TEST_ASSERT_EQUAL(sizeof(report), length);

        TEST_ASSERT_EQUAL(ESP_ERR_INVALID_SIZE, get_descriptor());
        TEST_ASSERT_EACH_EQUAL_HEX8(0xee, s_desc, sizeof(s_desc));
    }
}

void test_short_report_gives_its_length(void)
{
    uint8_t report[4] = { 0xee, 0xee, 0xee, 0xee };
    size_t length = sizeof(report);
    reply(USB_TRANSFER_STATUS_COMPLETED, 10, 0x11);
    TEST_ASSERT_EQUAL(ESP_OK, hid_class_request_get_report(&s_iface, 1, 0, report, &length));
    TEST_ASSERT_EQUAL(2, length);
    TEST_ASSERT_EQUAL_HEX8(0x11, report[0]);
    TEST_ASSERT_EQUAL_HEX8(0x22, report[1]);
    TEST_ASSERT_EQUAL_HEX8(0xee, report[2]);
}

void test_descriptor_errors(void)
{
    reply(USB_TRANSFER_STATUS_STALL, 0, 0);
    TEST_ASSERT_EQUAL(ESP_ERR_INVALID_RESPONSE, get_descriptor());
    reply(USB_TRANSFER_STATUS_ERROR, 0, 0);
    TEST_ASSERT_EQUAL(ESP_FAIL, get_descriptor());
    TEST_ASSERT_EACH_EQUAL_HEX8(0xee, s_desc, sizeof(s_desc));

    reply(USB_TRANSFER_STATUS_COMPLETED, 12, 0x11);
    TEST_ASSERT_EQUAL(ESP_OK, get_descriptor());
    TEST_ASSERT_EQUAL_HEX8(0x11, s_desc[0]);
    TEST_ASSERT_EQUAL_HEX8(0x44, s_desc[3]);
}

void test_set_request_reports_a_stall(void)
{
    reply(USB_TRANSFER_STATUS_STALL, 0, 0);
    TEST_ASSERT_EQUAL(ESP_ERR_INVALID_RESPONSE, hid_class_request_set_idle(&s_iface, 0, 0));
    reply(USB_TRANSFER_STATUS_COMPLETED, 8, 0);
    TEST_ASSERT_EQUAL(ESP_OK, hid_class_request_set_idle(&s_iface, 0, 0));
}

void test_timeout_is_the_callers_or_5000(void)
{
    no_reply();
    TEST_ASSERT_EQUAL(ESP_ERR_TIMEOUT, get_protocol());
    TEST_ASSERT_EQUAL_UINT32(1000, s_done.waited);
    TEST_ASSERT_EQUAL_UINT32(1000, s_lock_wait);

    setUp();
    TEST_ASSERT_EQUAL(ESP_ERR_TIMEOUT, hid_class_request_get_protocol(&s_iface, &s_proto));
    TEST_ASSERT_EQUAL_UINT32(5000, s_done.waited);
    TEST_ASSERT_EQUAL_UINT32(5000, s_lock_wait);
}

void test_request_while_one_is_pending_is_not_finished(void)
{
    no_reply();
    TEST_ASSERT_EQUAL(ESP_ERR_TIMEOUT, get_protocol());
    TEST_ASSERT_EQUAL(ESP_ERR_NOT_FINISHED, get_protocol());
    TEST_ASSERT_EQUAL(1, s_submits);
}

/* The late completion must not end the next request before its own answer. */
void test_late_completion_is_not_taken_for_the_next_answer(void)
{
    no_reply();
    TEST_ASSERT_EQUAL(ESP_ERR_TIMEOUT, get_protocol());
    reply(USB_TRANSFER_STATUS_COMPLETED, 9, HID_REPORT_PROTOCOL_REPORT);
    complete();

    no_reply();
    TEST_ASSERT_EQUAL(ESP_ERR_TIMEOUT, get_protocol());
    TEST_ASSERT_EQUAL(2, s_submits);
    TEST_ASSERT_EQUAL(UNTOUCHED, s_proto);
}

int main(void)
{
    UNITY_BEGIN();
    RUN_TEST(test_answer_is_returned);
    RUN_TEST(test_stall_is_invalid_response);
    RUN_TEST(test_other_failures_do_not_read_as_unsupported);
    RUN_TEST(test_empty_reply_is_not_ok);
    RUN_TEST(test_reply_shorter_than_the_setup_packet_copies_nothing);
    RUN_TEST(test_short_report_gives_its_length);
    RUN_TEST(test_descriptor_errors);
    RUN_TEST(test_set_request_reports_a_stall);
    RUN_TEST(test_timeout_is_the_callers_or_5000);
    RUN_TEST(test_request_while_one_is_pending_is_not_finished);
    RUN_TEST(test_late_completion_is_not_taken_for_the_next_answer);
    return UNITY_END();
}
