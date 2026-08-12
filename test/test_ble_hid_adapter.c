/*
 * test_ble_hid_adapter.c -- Unity tests for BLE HID adapter send paths.
 *
 * Tests cover: mbuf leak fix on notification failure, send paths when
 * not connected, mbuf alloc failure, notify success, notify failure.
 *
 * Mock strategy: a mocks/ directory provides stub headers for all ESP-IDF
 * and NimBLE dependencies. Functions that need instrumentation (mbuf alloc,
 * notify, free) are declared in the mock headers and defined here with
 * tracking state. The adapter's .c file is #included directly so we can
 * test its static send functions.
 */

/* Guard out the real nvs_bond_manager.h -- we provide inline stubs below */
#define NVS_BOND_MANAGER_H

#include "esp_err.h"
#include "host/ble_hs.h"
#include <stdint.h>
#include <string.h>
#include <stdio.h>

/* Inline stubs for nvs_bond_manager functions used by ble_hid_adapter.c */
static inline esp_err_t nvs_bond_manager_save_bonds(uint8_t slot) { (void)slot; return ESP_OK; }
static inline esp_err_t nvs_bond_manager_set_active_slot(uint8_t slot) { (void)slot; return ESP_OK; }

/* Stub for ble_store_config_init (extern in adapter) */
void ble_store_config_init(void) { }

/* ble_hs_cfg instance (extern referenced by adapter) */
struct ble_hs_cfg_t ble_hs_cfg;

/* ble_store_util_delete_peer stub */
int ble_store_util_delete_peer(void *addr) { (void)addr; return 0; }

/* ---- Mock tracking for instrumented functions ---- */

/* Mock state for ble_hs_mbuf_from_flat */
static struct os_mbuf  mock_mbuf_storage;
static struct os_mbuf *mock_mbuf_from_flat_return = NULL;
static int             mock_mbuf_from_flat_calls  = 0;

struct os_mbuf *ble_hs_mbuf_from_flat(const void *buf, uint16_t len)
{
    (void)buf;
    (void)len;
    mock_mbuf_from_flat_calls++;
    return mock_mbuf_from_flat_return;
}

/* Mock state for ble_gatts_notify_custom */
static int mock_notify_custom_return = 0;
static int mock_notify_custom_calls  = 0;

int ble_gatts_notify_custom(uint16_t conn_handle, uint16_t val_handle,
                            struct os_mbuf *om)
{
    (void)conn_handle;
    (void)val_handle;
    (void)om;
    mock_notify_custom_calls++;
    return mock_notify_custom_return;
}

/* Mock state for os_mbuf_free_chain */
static int             mock_mbuf_free_chain_calls = 0;
static struct os_mbuf *mock_mbuf_free_chain_last  = NULL;

int os_mbuf_free_chain(struct os_mbuf *om)
{
    mock_mbuf_free_chain_calls++;
    mock_mbuf_free_chain_last = om;
    return 0;
}

#include "esp_timer.h"
#include "freertos/semphr.h"

/* Mock clock -- the mouse rate gate is time-driven, so tests drive it here. */
static int64_t mock_now_us = 0;
int64_t esp_timer_get_time(void) { return mock_now_us; }
static void advance_ms(int ms) { mock_now_us += (int64_t)ms * 1000; }

/* The drain timer is exercised by calling mouse_flush_timer_cb() directly. */
esp_err_t esp_timer_create(const esp_timer_create_args_t *args,
                           esp_timer_handle_t *out_handle)
{
    (void)args;
    *out_handle = (esp_timer_handle_t)1;
    return ESP_OK;
}
esp_err_t esp_timer_start_periodic(esp_timer_handle_t timer, uint64_t period_us)
{
    (void)timer; (void)period_us;
    return ESP_OK;
}

/* Mutex mock -- tests are single-threaded; track depth to prove take/give pair. */
static int mock_lock_depth = 0;
static int mock_lock_max_depth = 0;
SemaphoreHandle_t xSemaphoreCreateMutex(void) { return (SemaphoreHandle_t)1; }
int xSemaphoreTake(SemaphoreHandle_t sem, TickType_t ticks)
{
    (void)sem; (void)ticks;
    mock_lock_depth++;
    if (mock_lock_depth > mock_lock_max_depth) mock_lock_max_depth = mock_lock_depth;
    return pdTRUE;
}
int xSemaphoreGive(SemaphoreHandle_t sem) { (void)sem; mock_lock_depth--; return pdTRUE; }

/* ---- Include the source under test (static functions become visible) ---- */
#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Wunused-parameter"
#pragma GCC diagnostic ignored "-Wunused-variable"
#include "adapters/ble_hid_adapter.c"
#pragma GCC diagnostic pop

/* ---- Unity ---- */
#include "unity.h"

/* ---- Unity required hooks ---- */

void setUp(void)
{
    /* Reset mock state */
    mock_mbuf_from_flat_return = NULL;
    mock_mbuf_from_flat_calls  = 0;
    mock_notify_custom_return  = 0;
    mock_notify_custom_calls   = 0;
    mock_mbuf_free_chain_calls = 0;
    mock_mbuf_free_chain_last  = NULL;
    memset(&mock_mbuf_storage, 0, sizeof(mock_mbuf_storage));

    /* Reset module state (statics from ble_hid_adapter.c) */
    s_conn_handle      = BLE_HS_CONN_HANDLE_NONE;
    s_kb_val_handle    = 0;
    s_mouse_val_handle = 0;

    /* Mouse accumulator + rate gate */
    s_pend_x = s_pend_y = s_pend_wheel = 0;
    s_pend_buttons = 0;
    s_sent_buttons = 0;
    s_last_tx_ms   = 0;
    s_conn_itvl_ms = MOUSE_ITVL_MS_DFLT;
    s_mouse_lock   = (SemaphoreHandle_t)1;
    mock_now_us    = 0;
    mock_lock_depth = 0;
    mock_lock_max_depth = 0;
}

void tearDown(void) { }

/* ---- Helper ---- */

static void set_connected(void)
{
    s_conn_handle      = 42;
    s_kb_val_handle    = 10;
    s_mouse_val_handle = 20;
}

/* ==================================================================
 * SEND_KEYBOARD TESTS
 * ================================================================== */

void test_send_keyboard_not_connected_returns_0(void)
{
    hid_keyboard_report_t report;
    memset(&report, 0, sizeof(report));

    int rc = ble_send_keyboard(0, &report, NULL);

    TEST_ASSERT_EQUAL(0, rc);
    TEST_ASSERT_EQUAL(0, mock_mbuf_from_flat_calls);
    TEST_ASSERT_EQUAL(0, mock_notify_custom_calls);
}

void test_send_keyboard_no_val_handle_returns_0(void)
{
    s_conn_handle   = 42;
    s_kb_val_handle = 0;

    hid_keyboard_report_t report;
    memset(&report, 0, sizeof(report));

    int rc = ble_send_keyboard(0, &report, NULL);

    TEST_ASSERT_EQUAL(0, rc);
    TEST_ASSERT_EQUAL(0, mock_mbuf_from_flat_calls);
}

void test_send_keyboard_mbuf_alloc_fails_returns_neg1(void)
{
    set_connected();
    mock_mbuf_from_flat_return = NULL;

    hid_keyboard_report_t report;
    memset(&report, 0, sizeof(report));

    int rc = ble_send_keyboard(0, &report, NULL);

    TEST_ASSERT_EQUAL(-1, rc);
    TEST_ASSERT_EQUAL(1, mock_mbuf_from_flat_calls);
    TEST_ASSERT_EQUAL(0, mock_notify_custom_calls);
    TEST_ASSERT_EQUAL(0, mock_mbuf_free_chain_calls);
}

void test_send_keyboard_notify_success_no_free(void)
{
    set_connected();
    mock_mbuf_from_flat_return = &mock_mbuf_storage;
    mock_notify_custom_return  = 0;

    hid_keyboard_report_t report;
    memset(&report, 0, sizeof(report));

    int rc = ble_send_keyboard(0, &report, NULL);

    TEST_ASSERT_EQUAL(0, rc);
    TEST_ASSERT_EQUAL(1, mock_mbuf_from_flat_calls);
    TEST_ASSERT_EQUAL(1, mock_notify_custom_calls);
    TEST_ASSERT_EQUAL(0, mock_mbuf_free_chain_calls);
}

void test_send_keyboard_notify_fails_frees_mbuf(void)
{
    set_connected();
    mock_mbuf_from_flat_return = &mock_mbuf_storage;
    mock_notify_custom_return  = -1;

    hid_keyboard_report_t report;
    memset(&report, 0, sizeof(report));

    int rc = ble_send_keyboard(0, &report, NULL);

    TEST_ASSERT_EQUAL(-1, rc);
    TEST_ASSERT_EQUAL(1, mock_mbuf_from_flat_calls);
    TEST_ASSERT_EQUAL(1, mock_notify_custom_calls);
    TEST_ASSERT_EQUAL(1, mock_mbuf_free_chain_calls);
    TEST_ASSERT_EQUAL_PTR(&mock_mbuf_storage, mock_mbuf_free_chain_last);
}

void test_send_keyboard_notify_error_code_frees_mbuf(void)
{
    set_connected();
    mock_mbuf_from_flat_return = &mock_mbuf_storage;
    mock_notify_custom_return  = 7;

    hid_keyboard_report_t report;
    memset(&report, 0, sizeof(report));

    int rc = ble_send_keyboard(0, &report, NULL);

    TEST_ASSERT_EQUAL(-1, rc);
    TEST_ASSERT_EQUAL(1, mock_mbuf_free_chain_calls);
    TEST_ASSERT_EQUAL_PTR(&mock_mbuf_storage, mock_mbuf_free_chain_last);
}

/* ==================================================================
 * SEND_MOUSE TESTS
 * ================================================================== */

void test_send_mouse_not_connected_returns_0(void)
{
    hid_mouse_report_t report;
    memset(&report, 0, sizeof(report));

    int rc = ble_send_mouse(0, &report, NULL);

    TEST_ASSERT_EQUAL(0, rc);
    TEST_ASSERT_EQUAL(0, mock_mbuf_from_flat_calls);
    TEST_ASSERT_EQUAL(0, mock_notify_custom_calls);
}

void test_send_mouse_no_val_handle_returns_0(void)
{
    s_conn_handle      = 42;
    s_mouse_val_handle = 0;

    hid_mouse_report_t report;
    memset(&report, 0, sizeof(report));

    int rc = ble_send_mouse(0, &report, NULL);

    TEST_ASSERT_EQUAL(0, rc);
    TEST_ASSERT_EQUAL(0, mock_mbuf_from_flat_calls);
}

/* Helper: feed one movement event to the adapter. */
static int send_move(int16_t x, int16_t y)
{
    hid_mouse_report_t report;
    memset(&report, 0, sizeof(report));
    report.x = x;
    report.y = y;
    return ble_send_mouse(0, &report, NULL);
}

/* The descriptor declares 4 bytes (buttons + 3 signed axes). If this struct
 * ever grows, the peer parses garbage. */
void test_mouse_wire_report_is_4_bytes(void)
{
    TEST_ASSERT_EQUAL(4, sizeof(ble_mouse_wire_t));
}

void test_send_mouse_first_move_transmits(void)
{
    set_connected();
    mock_mbuf_from_flat_return = &mock_mbuf_storage;

    TEST_ASSERT_EQUAL(0, send_move(10, -5));

    TEST_ASSERT_EQUAL(1, mock_notify_custom_calls);
    TEST_ASSERT_EQUAL(0, mock_mbuf_free_chain_calls);
    /* Fully transmitted -- nothing left banked */
    TEST_ASSERT_EQUAL_INT32(0, s_pend_x);
    TEST_ASSERT_EQUAL_INT32(0, s_pend_y);
}

/* The whole point of the change: input arrives faster than the link can send,
 * and the excess must be merged, not dropped. */
void test_send_mouse_within_interval_accumulates_instead_of_sending(void)
{
    set_connected();
    mock_mbuf_from_flat_return = &mock_mbuf_storage;

    send_move(10, 0);                 /* transmits immediately */
    TEST_ASSERT_EQUAL(1, mock_notify_custom_calls);

    advance_ms(4);  send_move(6, 0);  /* still inside the 15ms interval */
    advance_ms(4);  send_move(4, 0);

    TEST_ASSERT_EQUAL(1, mock_notify_custom_calls);   /* no extra packets */
    TEST_ASSERT_EQUAL_INT32(10, s_pend_x);            /* 6+4 banked, not lost */
}

void test_send_mouse_next_interval_sends_combined_delta(void)
{
    set_connected();
    mock_mbuf_from_flat_return = &mock_mbuf_storage;

    send_move(10, 0);
    advance_ms(4);  send_move(6, 0);
    advance_ms(4);  send_move(4, 0);
    advance_ms(8);  send_move(3, 0);   /* now past 15ms since last tx */

    TEST_ASSERT_EQUAL(2, mock_notify_custom_calls);
    TEST_ASSERT_EQUAL_INT32(0, s_pend_x);   /* 6+4+3 = 13 all went out */
}

void test_send_mouse_clamps_to_wire_range_and_keeps_remainder(void)
{
    set_connected();
    mock_mbuf_from_flat_return = &mock_mbuf_storage;

    send_move(300, 0);

    TEST_ASSERT_EQUAL(1, mock_notify_custom_calls);
    /* 127 is all a signed byte can carry; the rest waits for the next slot */
    TEST_ASSERT_EQUAL_INT32(300 - 127, s_pend_x);
}

void test_send_mouse_remainder_drains_on_timer_without_new_input(void)
{
    set_connected();
    mock_mbuf_from_flat_return = &mock_mbuf_storage;

    send_move(300, 0);
    TEST_ASSERT_EQUAL_INT32(173, s_pend_x);

    /* Hand has stopped: no further input reports, so the drain timer is the
     * only thing that can deliver the rest. */
    advance_ms(16);
    mouse_flush_timer_cb(NULL);

    TEST_ASSERT_EQUAL(2, mock_notify_custom_calls);
    TEST_ASSERT_EQUAL_INT32(46, s_pend_x);
}

void test_send_mouse_alloc_failure_defers_motion_instead_of_dropping(void)
{
    set_connected();
    mock_mbuf_from_flat_return = NULL;   /* pool exhausted */

    TEST_ASSERT_EQUAL(0, send_move(20, 30));

    TEST_ASSERT_EQUAL(1, mock_mbuf_from_flat_calls);
    TEST_ASSERT_EQUAL(0, mock_notify_custom_calls);
    TEST_ASSERT_EQUAL(0, mock_mbuf_free_chain_calls);
    /* The movement is still owed to the user, not discarded */
    TEST_ASSERT_EQUAL_INT32(20, s_pend_x);
    TEST_ASSERT_EQUAL_INT32(30, s_pend_y);
}

void test_send_mouse_notify_failure_frees_mbuf_and_keeps_motion(void)
{
    set_connected();
    mock_mbuf_from_flat_return = &mock_mbuf_storage;
    mock_notify_custom_return  = -1;

    send_move(20, 0);

    TEST_ASSERT_EQUAL(1, mock_notify_custom_calls);
    TEST_ASSERT_EQUAL(1, mock_mbuf_free_chain_calls);   /* no leak */
    TEST_ASSERT_EQUAL_PTR(&mock_mbuf_storage, mock_mbuf_free_chain_last);
    TEST_ASSERT_EQUAL_INT32(20, s_pend_x);              /* retried later */
}

void test_send_mouse_button_change_bypasses_rate_gate(void)
{
    set_connected();
    mock_mbuf_from_flat_return = &mock_mbuf_storage;

    send_move(10, 0);                       /* consumes this interval's slot */
    TEST_ASSERT_EQUAL(1, mock_notify_custom_calls);

    hid_mouse_report_t click;
    memset(&click, 0, sizeof(click));
    click.buttons = 0x01;
    advance_ms(2);                          /* well inside the interval */
    ble_send_mouse(0, &click, NULL);

    /* A click must not wait for the next connection interval */
    TEST_ASSERT_EQUAL(2, mock_notify_custom_calls);
    TEST_ASSERT_EQUAL_UINT8(0x01, s_sent_buttons);
}

void test_send_mouse_banked_motion_is_bounded(void)
{
    set_connected();
    mock_mbuf_from_flat_return = NULL;   /* nothing can go out */

    for (int i = 0; i < 200; i++) {
        send_move(127, 127);
    }

    /* A backlog that grows without bound would coast for seconds once the
     * link recovers. */
    TEST_ASSERT_EQUAL_INT32(MOUSE_PEND_MAX, s_pend_x);
    TEST_ASSERT_EQUAL_INT32(MOUSE_PEND_MAX, s_pend_y);
}

void test_send_mouse_not_connected_does_not_bank_motion(void)
{
    s_conn_handle = BLE_HS_CONN_HANDLE_NONE;
    s_mouse_val_handle = 20;

    TEST_ASSERT_EQUAL(0, send_move(50, 50));

    TEST_ASSERT_EQUAL(0, mock_mbuf_from_flat_calls);
    TEST_ASSERT_EQUAL_INT32(0, s_pend_x);
}

void test_send_mouse_lock_is_released(void)
{
    set_connected();
    mock_mbuf_from_flat_return = &mock_mbuf_storage;

    send_move(10, 10);
    mouse_flush_timer_cb(NULL);

    TEST_ASSERT_EQUAL(0, mock_lock_depth);      /* every take has a give */
    TEST_ASSERT_EQUAL(1, mock_lock_max_depth);  /* and never nests */
}

/* ==================================================================
 * OUTPUT PORT WIRING TESTS
 * ================================================================== */

void test_create_returns_valid_port(void)
{
    hid_output_port_t port = ble_hid_adapter_create(0);

    TEST_ASSERT_NOT_NULL(port.send_keyboard);
    TEST_ASSERT_NOT_NULL(port.send_mouse);
    TEST_ASSERT_NOT_NULL(port.on_target_switch);
    TEST_ASSERT_NULL(port.ctx);
}

void test_send_keyboard_ignores_target_parameter(void)
{
    set_connected();
    mock_mbuf_from_flat_return = &mock_mbuf_storage;
    mock_notify_custom_return  = 0;

    hid_keyboard_report_t report;
    memset(&report, 0, sizeof(report));

    int rc1 = ble_send_keyboard(0, &report, NULL);

    /* Reset mocks for second call */
    mock_mbuf_from_flat_calls  = 0;
    mock_notify_custom_calls   = 0;
    mock_mbuf_from_flat_return = &mock_mbuf_storage;

    int rc2 = ble_send_keyboard(3, &report, NULL);

    TEST_ASSERT_EQUAL(0, rc1);
    TEST_ASSERT_EQUAL(0, rc2);
}

/* ==================================================================
 * Test runner
 * ================================================================== */

int main(void)
{
    UNITY_BEGIN();

    /* Keyboard send paths */
    RUN_TEST(test_send_keyboard_not_connected_returns_0);
    RUN_TEST(test_send_keyboard_no_val_handle_returns_0);
    RUN_TEST(test_send_keyboard_mbuf_alloc_fails_returns_neg1);
    RUN_TEST(test_send_keyboard_notify_success_no_free);
    RUN_TEST(test_send_keyboard_notify_fails_frees_mbuf);
    RUN_TEST(test_send_keyboard_notify_error_code_frees_mbuf);

    /* Mouse send paths */
    RUN_TEST(test_send_mouse_not_connected_returns_0);
    RUN_TEST(test_send_mouse_no_val_handle_returns_0);
    RUN_TEST(test_mouse_wire_report_is_4_bytes);
    RUN_TEST(test_send_mouse_first_move_transmits);
    RUN_TEST(test_send_mouse_within_interval_accumulates_instead_of_sending);
    RUN_TEST(test_send_mouse_next_interval_sends_combined_delta);
    RUN_TEST(test_send_mouse_clamps_to_wire_range_and_keeps_remainder);
    RUN_TEST(test_send_mouse_remainder_drains_on_timer_without_new_input);
    RUN_TEST(test_send_mouse_alloc_failure_defers_motion_instead_of_dropping);
    RUN_TEST(test_send_mouse_notify_failure_frees_mbuf_and_keeps_motion);
    RUN_TEST(test_send_mouse_button_change_bypasses_rate_gate);
    RUN_TEST(test_send_mouse_banked_motion_is_bounded);
    RUN_TEST(test_send_mouse_not_connected_does_not_bank_motion);
    RUN_TEST(test_send_mouse_lock_is_released);

    /* Port wiring */
    RUN_TEST(test_create_returns_valid_port);
    RUN_TEST(test_send_keyboard_ignores_target_parameter);

    return UNITY_END();
}
