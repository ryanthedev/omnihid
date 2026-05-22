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

void test_send_mouse_mbuf_alloc_fails_returns_neg1(void)
{
    set_connected();
    mock_mbuf_from_flat_return = NULL;

    hid_mouse_report_t report;
    memset(&report, 0, sizeof(report));

    int rc = ble_send_mouse(0, &report, NULL);

    TEST_ASSERT_EQUAL(-1, rc);
    TEST_ASSERT_EQUAL(1, mock_mbuf_from_flat_calls);
    TEST_ASSERT_EQUAL(0, mock_notify_custom_calls);
    TEST_ASSERT_EQUAL(0, mock_mbuf_free_chain_calls);
}

void test_send_mouse_notify_success_no_free(void)
{
    set_connected();
    mock_mbuf_from_flat_return = &mock_mbuf_storage;
    mock_notify_custom_return  = 0;

    hid_mouse_report_t report;
    memset(&report, 0, sizeof(report));

    int rc = ble_send_mouse(0, &report, NULL);

    TEST_ASSERT_EQUAL(0, rc);
    TEST_ASSERT_EQUAL(1, mock_mbuf_from_flat_calls);
    TEST_ASSERT_EQUAL(1, mock_notify_custom_calls);
    TEST_ASSERT_EQUAL(0, mock_mbuf_free_chain_calls);
}

void test_send_mouse_notify_fails_frees_mbuf(void)
{
    set_connected();
    mock_mbuf_from_flat_return = &mock_mbuf_storage;
    mock_notify_custom_return  = -1;

    hid_mouse_report_t report;
    memset(&report, 0, sizeof(report));

    int rc = ble_send_mouse(0, &report, NULL);

    TEST_ASSERT_EQUAL(-1, rc);
    TEST_ASSERT_EQUAL(1, mock_mbuf_from_flat_calls);
    TEST_ASSERT_EQUAL(1, mock_notify_custom_calls);
    TEST_ASSERT_EQUAL(1, mock_mbuf_free_chain_calls);
    TEST_ASSERT_EQUAL_PTR(&mock_mbuf_storage, mock_mbuf_free_chain_last);
}

void test_send_mouse_notify_error_code_frees_mbuf(void)
{
    set_connected();
    mock_mbuf_from_flat_return = &mock_mbuf_storage;
    mock_notify_custom_return  = 42;

    hid_mouse_report_t report;
    memset(&report, 0, sizeof(report));

    int rc = ble_send_mouse(0, &report, NULL);

    TEST_ASSERT_EQUAL(-1, rc);
    TEST_ASSERT_EQUAL(1, mock_mbuf_free_chain_calls);
    TEST_ASSERT_EQUAL_PTR(&mock_mbuf_storage, mock_mbuf_free_chain_last);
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
    RUN_TEST(test_send_mouse_mbuf_alloc_fails_returns_neg1);
    RUN_TEST(test_send_mouse_notify_success_no_free);
    RUN_TEST(test_send_mouse_notify_fails_frees_mbuf);
    RUN_TEST(test_send_mouse_notify_error_code_frees_mbuf);

    /* Port wiring */
    RUN_TEST(test_create_returns_valid_port);
    RUN_TEST(test_send_keyboard_ignores_target_parameter);

    return UNITY_END();
}
