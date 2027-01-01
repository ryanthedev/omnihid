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

#include <stdbool.h>
#include "esp_err.h"
#include <setjmp.h>
static jmp_buf fatal_exit;
static esp_err_t fatal_error;
#undef ESP_ERROR_CHECK
#define ESP_ERROR_CHECK(expr) check_init(expr)
static void check_init(esp_err_t err)
{
    if (err != ESP_OK) {
        fatal_error = err;
        longjmp(fatal_exit, 1);
    }
}

static int resource, fail_resource;
static int timer_start_rc, timer_stop_rc, unregister_rc, deinit_rc, bt_deinit_rc;
static int bt_enable_rc, init_rc, persist_rc, restore_rc;
static bool skip_ready, skip_disconnect, lock_timeout;
static void (*after_take)(void);
#include "host/ble_hs.h"
#include <stdint.h>
#include <stdbool.h>
#include <string.h>
#include <stdio.h>

static char sequence[512];
static int restarts, notifications, starts_at_disconnect;
static bool protected_slot, fail_mac, fail_hid_stop, fail_bt_off, fail_bt_init;
static bool fail_stop, fail_enable, host_timeout, switch_again, disc_signalled;
static uint8_t saved, persisted, restored, mac_slot;
static void record(const char *step)
{
    strncat(sequence, step, sizeof(sequence) - strlen(sequence) - 1);
}

/* Inline stubs for nvs_bond_manager functions used by ble_hid_adapter.c */
static int     save_bonds_calls  = 0;
static int     save_bonds_fails  = 0;   /* this many calls fail before one succeeds */
static int     adv_stops_at_save = -1;  /* mock_adv_stop_calls when save first ran */
static int     mock_adv_stop_calls;     /* defined in mocks/host/ble_gap.h, included later */
static int     clear_bonds_calls = 0;
static uint8_t clear_bonds_slot  = 0xFF;
static inline esp_err_t nvs_bond_manager_save_bonds(uint8_t slot)
{
    saved = slot;
    record("save ");
    if (adv_stops_at_save < 0) adv_stops_at_save = mock_adv_stop_calls;
    save_bonds_calls++;
    if (protected_slot) return ESP_ERR_INVALID_STATE;
    if (save_bonds_fails > 0) { save_bonds_fails--; return ESP_FAIL; }
    return ESP_OK;
}
static inline esp_err_t nvs_bond_manager_clear_bonds(uint8_t slot) { clear_bonds_calls++; clear_bonds_slot = slot; return ESP_OK; }
static inline esp_err_t nvs_bond_manager_set_active_slot(uint8_t slot)
{
    persisted = slot;
    record("persist ");
    return persist_rc;
}
esp_err_t nvs_bond_manager_restore_bonds(uint8_t slot)
{
    restored = slot;
    record("restore ");
    return restore_rc;
}
esp_err_t nvs_bond_manager_set_slot_mac(uint8_t slot)
{
    mac_slot = slot;
    record("mac ");
    return fail_mac ? ESP_FAIL : ESP_OK;
}

/* Stub for ble_store_config_init (extern in adapter) */
void ble_store_config_init(void) { }

/* ble_hs_cfg instance (extern referenced by adapter) */
struct ble_hs_cfg_t ble_hs_cfg;

/* ble_store_util_delete_peer stub */
static int mock_delete_peer_calls = 0;
static int mock_delete_peer_rc    = 0;
int ble_store_util_delete_peer(void *addr) { (void)addr; mock_delete_peer_calls++; return mock_delete_peer_rc; }

/* ---- Mock tracking for instrumented functions ---- */

/* Mock state for ble_hs_mbuf_from_flat */
static struct os_mbuf  mock_mbuf_storage;
static struct os_mbuf *mock_mbuf_from_flat_return = NULL;
static int             mock_mbuf_from_flat_calls  = 0;

/* The bytes the peer would actually receive. Needed to assert on the wheel,
 * whose whole fix is about what one packet is allowed to carry. */
static uint8_t  mock_last_flat[8];
static uint16_t mock_last_flat_len = 0;

struct os_mbuf *ble_hs_mbuf_from_flat(const void *buf, uint16_t len)
{
    mock_last_flat_len = len;
    memcpy(mock_last_flat, buf,
           len <= sizeof(mock_last_flat) ? len : sizeof(mock_last_flat));
    mock_mbuf_from_flat_calls++;
    return mock_mbuf_from_flat_return;
}

/* Byte 3 of the 5-byte report (buttons, x, y, wheel, pan). */
static int8_t sent_wheel(void) { return (int8_t)mock_last_flat[3]; }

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
    if (++resource == fail_resource) return ESP_ERR_NO_MEM;
    *out_handle = (esp_timer_handle_t)1;
    return ESP_OK;
}
esp_err_t esp_timer_start_periodic(esp_timer_handle_t timer, uint64_t period_us)
{
    record("timer-start");
    (void)timer; (void)period_us;
    return timer_start_rc;
}

/* Mutex mock -- tests are single-threaded; track depth to prove take/give pair. */
static mock_mutex_t mutexes[4];
static int mutex_count;
#define mock_lock_depth mutexes[0].depth
#define mock_lock_max_depth mutexes[0].max_depth
SemaphoreHandle_t xSemaphoreCreateMutex(void) { return ++resource == fail_resource ? NULL : &mutexes[mutex_count++]; }
static bool signals[3];
static int binary_count;
static void during_wait(void);
SemaphoreHandle_t xSemaphoreCreateBinary(void) { return ++resource == fail_resource ? NULL : &signals[binary_count++]; }
int xSemaphoreTake(SemaphoreHandle_t sem, TickType_t ticks)
{
    for (int i = 0; i < binary_count; ++i) {
        if (sem == &signals[i]) {
            if (ticks == 150 && !skip_disconnect) during_wait();
            bool signalled = signals[i];
            if (ticks == 150) disc_signalled = signalled;
            signals[i] = false;
            return signalled;
        }
    }
    if (lock_timeout) return pdFALSE;
    if (after_take) after_take();
    return mock_mutex_take(sem);
}
int xSemaphoreGive(SemaphoreHandle_t sem) {
    for (int i = 0; i < binary_count; ++i) {
        if (sem == &signals[i]) {
            signals[i] = true;
            return pdTRUE;
        }
    }
    return mock_mutex_give(sem);
}

/* ---- Include the source under test (static functions become visible) ---- */
#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Wunused-parameter"
#pragma GCC diagnostic ignored "-Wunused-variable"
#include "checked_format.h"
#include "adapters/ble_hid_adapter.c"
#undef snprintf
#pragma GCC diagnostic pop

static void (*host_fn)(void *);
static void (*worker_fn)(void *);
void esp_restart(void) { restarts++; }
void vTaskDelay(TickType_t ticks) { (void)ticks; record("delay "); }
uint32_t esp_get_free_heap_size(void) { return 123456; }
BaseType_t xTaskCreatePinnedToCore(void (*fn)(void *), const char *name,
                                   unsigned stack, void *arg, unsigned priority,
                                   TaskHandle_t *out, int core)
{
    (void)core; (void)name; (void)stack; (void)arg; (void)priority;
    if (++resource == fail_resource) return pdFALSE;
    worker_fn = fn;
    *out = &worker_fn;
    return pdPASS;
}
void xTaskNotifyGive(TaskHandle_t task) { if (task == &worker_fn) notifications++; }
uint32_t ulTaskNotifyTake(int clear, TickType_t timeout)
{
    (void)clear; (void)timeout;
    int count = notifications;
    notifications = 0;
    return count;
}
void vTaskSuspend(TaskHandle_t task) { (void)task; record("suspend "); }
esp_err_t esp_timer_stop(esp_timer_handle_t timer)
{
    (void)timer;
    record("timer-stop ");
    return timer_stop_rc;
}
int ble_gap_event_listener_unregister(struct ble_gap_event_listener *l)
{
    (void)l;
    record("unregister ");
    return unregister_rc;
}
esp_err_t esp_hidd_dev_deinit(esp_hidd_dev_t *dev)
{
    (void)dev;
    record("hid-stop ");
    return fail_hid_stop ? ESP_FAIL : ESP_OK;
}
int nimble_port_stop(void)
{
    record("stop ");
    if (fail_stop) return ESP_FAIL;
    if (!host_timeout) host_fn(NULL);
    return 0;
}
void nimble_port_freertos_deinit(void) { record("delete "); }
esp_err_t esp_nimble_deinit(void) { record("deinit "); return deinit_rc; }
esp_err_t esp_bt_controller_disable(void) { record("bt-off "); return fail_bt_off ? ESP_FAIL : ESP_OK; }
esp_err_t esp_bt_controller_deinit(void) { record("bt-deinit "); return bt_deinit_rc; }
esp_err_t esp_bt_controller_init(esp_bt_controller_config_t *cfg)
{
    (void)cfg;
    record("bt-init ");
    return fail_bt_init ? ESP_FAIL : ESP_OK;
}
esp_err_t esp_bt_controller_enable(int mode)
{
    (void)mode;
    record("bt-on ");
    return bt_enable_rc;
}
esp_err_t esp_nimble_init(void) { record("init "); return init_rc; }

/* Records whether the mouse lock existed when the host task was started --
 * GAP events take it from the first moment NimBLE runs. */
static int mock_lock_at_enable = -1;
esp_err_t esp_nimble_enable(void (*fn)(void *))
{
    record("enable ");
    if (fail_enable) return ESP_FAIL;
    host_fn = fn;
    if (!skip_ready) hidd_event_callback(NULL, NULL, ESP_HIDD_START_EVENT, NULL);
    mock_lock_at_enable = (s_mouse_lock != NULL);
    return ESP_OK;
}

/* ---- Unity ---- */
#include "unity.h"

/* ---- Unity required hooks ---- */

void setUp(void)
{
    resource = fail_resource = fatal_error = 0;
    timer_start_rc = timer_stop_rc = unregister_rc = deinit_rc = bt_deinit_rc = 0;
    bt_enable_rc = init_rc = persist_rc = restore_rc = 0;
    skip_ready = skip_disconnect = lock_timeout = false;
    after_take = mock_after_log = NULL;
    mock_adv_stop_rc = mock_terminate_rc = mock_register_rc = mock_hid_rc = 0;
    mock_pnp_rc = mock_name_rc = mock_appearance_rc = mock_read_rc = 0;
    mock_reference = NULL;
    s_hidd_register_cb = NULL;
    s_pending_rpt_val_handle = 0;
    binary_count = notifications = restarts = 0;
    memset(signals, 0, sizeof(signals));
    fail_stop = fail_enable = host_timeout = switch_again = disc_signalled = false;
    s_starting = false;
    ble_hs_cfg.gatts_register_cb = NULL;
    saved = persisted = restored = mac_slot = 255;
    sequence[0] = 0;
    s_switching = false;
    s_pending_slot = 0;
    /* Reset mock state */
    mock_mbuf_from_flat_return = NULL;
    mock_mbuf_from_flat_calls  = 0;
    mock_notify_custom_return  = 0;
    mock_notify_custom_calls   = 0;
    mock_mbuf_free_chain_calls = 0;
    mock_mbuf_free_chain_last  = NULL;
    memset(&mock_mbuf_storage, 0, sizeof(mock_mbuf_storage));

    mock_delete_peer_calls = 0;
    mock_delete_peer_rc    = 0;
    mock_adv_cb            = 0;

    /* Reset module state (statics from ble_hid_adapter.c) */
    s_conn_handle      = BLE_HS_CONN_HANDLE_NONE;
    s_kb_val_handle    = 0;
    s_mouse_val_handle = 0;

    /* Mouse accumulator + rate gate */
    s_pend_x = s_pend_y = s_pend_wheel = s_pend_pan = 0;
    s_pend_buttons = 0;
    s_sent_buttons = 0;
    s_last_tx_ms   = 0;
    s_conn_itvl_ms = MOUSE_ITVL_MS_DFLT;
    s_tx_backoff   = false;
    s_tx_fail_log_ms     = 0;
    s_tx_fail_suppressed = 0;
    s_kb_drop_logged     = false;
    s_kb_drop_log_ms     = 0;
    s_kb_drop_suppressed = 0;
    mock_logw_calls      = 0;
    mock_conn_encrypted = 0;
    mock_security_initiate_calls = 0;
    mock_terminate_calls = 0;
    mock_conn_find_rc    = 0;
    mock_conn_itvl       = 0;
    mock_lock_at_enable  = -1;
    memset(mutexes, 0, sizeof(mutexes));
    mock_fields_rc = mock_adv_rc = mock_loge_calls = 0;
    starts_at_disconnect = -1;
    protected_slot = fail_mac = fail_hid_stop = fail_bt_off = fail_bt_init = false;
    s_gap_lock = &mutexes[1];
    s_lifecycle_lock = &mutexes[2];
    s_adv_lock = &mutexes[3];
    mock_adv_lock_depth = &mutexes[3].depth;
    mock_unlocked_adv_calls = 0;
    mutex_count = 0;
    s_mouse_lock = &mutexes[0];
    mock_now_us    = 0;
    mock_lock_depth = 0;
    mock_lock_max_depth = 0;

    /* Forget-this-target */
    s_rebooting         = false;
    s_active_slot        = 0;
    save_bonds_calls     = 0;
    save_bonds_fails     = 0;
    adv_stops_at_save    = -1;
    clear_bonds_calls    = 0;
    clear_bonds_slot     = 0xFF;
    mock_adv_start_calls = 0;
    mock_adv_stop_calls  = 0;
}

void tearDown(void)
{
    TEST_ASSERT_EQUAL_INT(0, mock_unlocked_adv_calls);
    for (unsigned i = 0; i < sizeof(mutexes) / sizeof(mutexes[0]); i++) {
        TEST_ASSERT_TRUE(mutexes[i].max_depth <= 1);
        TEST_ASSERT_EQUAL_INT(0, mutexes[i].unmatched_gives);
        /* Forget deliberately holds lifecycle ownership through esp_restart. */
        bool held = s_rebooting && restarts && s_lifecycle_lock == &mutexes[i];
        TEST_ASSERT_EQUAL_INT(held, mutexes[i].depth);
    }
}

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

void test_send_keyboard_dropped_while_disconnected_warns_rate_limited(void)
{
    hid_keyboard_report_t report;
    memset(&report, 0, sizeof(report));
    mock_logw_calls = 0;

    /* The very first drop warns, even with the clock at 0. */
    TEST_ASSERT_EQUAL(0, ble_send_keyboard(0, &report, NULL));
    TEST_ASSERT_EQUAL(1, mock_logw_calls);

    /* A burst of typing inside the window stays quiet. */
    for (int i = 0; i < 100; i++) {
        advance_ms(49);                                  /* 4900ms total */
        TEST_ASSERT_EQUAL(0, ble_send_keyboard(0, &report, NULL));
    }
    TEST_ASSERT_EQUAL(1, mock_logw_calls);
    TEST_ASSERT_EQUAL(100, s_kb_drop_suppressed);
    TEST_ASSERT_EQUAL(0, mock_mbuf_from_flat_calls);
    TEST_ASSERT_EQUAL(0, mock_notify_custom_calls);

    advance_ms(99);                                      /* 4999ms */
    ble_send_keyboard(0, &report, NULL);
    TEST_ASSERT_EQUAL(1, mock_logw_calls);

    advance_ms(1);                                       /* 5000ms */
    ble_send_keyboard(0, &report, NULL);
    TEST_ASSERT_EQUAL(2, mock_logw_calls);
    TEST_ASSERT_EQUAL(0, s_kb_drop_suppressed);
}

void test_send_keyboard_no_val_handle_does_not_warn(void)
{
    s_conn_handle   = 42;
    s_kb_val_handle = 0;
    hid_keyboard_report_t report;
    memset(&report, 0, sizeof(report));
    mock_logw_calls = 0;

    TEST_ASSERT_EQUAL(0, ble_send_keyboard(0, &report, NULL));
    TEST_ASSERT_EQUAL(0, mock_logw_calls);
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

/* ble_gatts_notify_custom() consumes the mbuf whatever it returns
 * (ble_gatt.h; ble_gattc.c frees it on every path). Freeing it again put the
 * block on the msys free list twice -- a self-loop that hung CPU 0 until the
 * Task WDT fired. */
void test_send_keyboard_notify_fails_does_not_free_mbuf(void)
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
    TEST_ASSERT_EQUAL(0, mock_mbuf_free_chain_calls);   /* NimBLE already did */
}

void test_send_keyboard_notify_error_code_does_not_free_mbuf(void)
{
    set_connected();
    mock_mbuf_from_flat_return = &mock_mbuf_storage;
    mock_notify_custom_return  = 7;

    hid_keyboard_report_t report;
    memset(&report, 0, sizeof(report));

    int rc = ble_send_keyboard(0, &report, NULL);

    TEST_ASSERT_EQUAL(-1, rc);
    TEST_ASSERT_EQUAL(0, mock_mbuf_free_chain_calls);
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

/* Helper: feed one scroll notch to the adapter. */
static int send_wheel(int8_t w)
{
    hid_mouse_report_t report;
    memset(&report, 0, sizeof(report));
    report.wheel = w;
    return ble_send_mouse(0, &report, NULL);
}

/* The descriptor declares 5 bytes (buttons + 4 signed axes). If this struct
 * ever grows, the peer parses garbage. */
void test_mouse_wire_report_is_5_bytes(void)
{
    TEST_ASSERT_EQUAL(5, sizeof(ble_mouse_wire_t));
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

void test_send_mouse_notify_failure_does_not_free_mbuf_and_keeps_motion(void)
{
    set_connected();
    mock_mbuf_from_flat_return = &mock_mbuf_storage;
    mock_notify_custom_return  = -1;

    send_move(20, 0);

    TEST_ASSERT_EQUAL(1, mock_notify_custom_calls);
    TEST_ASSERT_EQUAL(0, mock_mbuf_free_chain_calls);   /* consumed by NimBLE */
    TEST_ASSERT_EQUAL_INT32(20, s_pend_x);              /* retried later */
}

/* ==================================================================
 * TX FAILURE BACKOFF -- a dry pool must not be hammered at input rate
 * ================================================================== */

/* The storm: with the pool dry, every input report (~118Hz) and every drain
 * tick (125Hz) retried at once, logging each time, holding s_mouse_lock. */
void test_mouse_alloc_failure_backs_off_one_interval(void)
{
    set_connected();
    advance_ms(100);                       /* a real clock, not boot ms 0 */
    mock_mbuf_from_flat_return = NULL;

    send_move(5, 0);
    TEST_ASSERT_EQUAL(1, mock_mbuf_from_flat_calls);

    for (int i = 0; i < 3; i++) {          /* 12ms of input and drain ticks */
        advance_ms(4);
        send_move(5, 0);
        mouse_flush_timer_cb(NULL);
    }
    TEST_ASSERT_EQUAL(1, mock_mbuf_from_flat_calls);   /* no retry yet */
    TEST_ASSERT_EQUAL_INT32(20, s_pend_x);             /* nothing dropped */

    mock_mbuf_from_flat_return = &mock_mbuf_storage;
    advance_ms(4);                          /* 16ms since the failure */
    mouse_flush_timer_cb(NULL);
    TEST_ASSERT_EQUAL(2, mock_mbuf_from_flat_calls);
    TEST_ASSERT_EQUAL(1, mock_notify_custom_calls);
    TEST_ASSERT_EQUAL_INT32(0, s_pend_x);
}

void test_mouse_notify_failure_backs_off_one_interval(void)
{
    set_connected();
    advance_ms(100);
    mock_mbuf_from_flat_return = &mock_mbuf_storage;
    mock_notify_custom_return  = 6;         /* BLE_HS_ENOMEM */

    send_move(5, 0);
    TEST_ASSERT_EQUAL(1, mock_notify_custom_calls);
    advance_ms(8);  mouse_flush_timer_cb(NULL);
    advance_ms(4);  send_move(1, 0);
    TEST_ASSERT_EQUAL(1, mock_notify_custom_calls);

    mock_notify_custom_return = 0;
    advance_ms(4);  mouse_flush_timer_cb(NULL);
    TEST_ASSERT_EQUAL(2, mock_notify_custom_calls);
    TEST_ASSERT_EQUAL_INT32(0, s_pend_x);
}

/* A pending button change bypasses the gate by design -- which, after a
 * failure, made it retry on every single tick. The backoff must hold it too. */
void test_mouse_failure_backoff_also_holds_a_pending_click(void)
{
    set_connected();
    advance_ms(100);
    mock_mbuf_from_flat_return = NULL;

    hid_mouse_report_t click;
    memset(&click, 0, sizeof(click));
    click.buttons = 0x01;
    ble_send_mouse(0, &click, NULL);
    TEST_ASSERT_EQUAL(1, mock_mbuf_from_flat_calls);

    advance_ms(2);  ble_send_mouse(0, &click, NULL);
    advance_ms(2);  mouse_flush_timer_cb(NULL);
    advance_ms(8);  mouse_flush_timer_cb(NULL);
    TEST_ASSERT_EQUAL(1, mock_mbuf_from_flat_calls);

    mock_mbuf_from_flat_return = &mock_mbuf_storage;
    advance_ms(4);  mouse_flush_timer_cb(NULL);
    TEST_ASSERT_EQUAL(1, mock_notify_custom_calls);
    TEST_ASSERT_EQUAL_UINT8(0x01, s_sent_buttons);     /* the click landed */
}

/* Once a packet goes out, clicks are immediate again. */
void test_mouse_success_clears_the_backoff(void)
{
    set_connected();
    advance_ms(100);
    mock_mbuf_from_flat_return = NULL;
    send_move(5, 0);

    mock_mbuf_from_flat_return = &mock_mbuf_storage;
    advance_ms(16);  mouse_flush_timer_cb(NULL);
    TEST_ASSERT_EQUAL(1, mock_notify_custom_calls);

    hid_mouse_report_t click;
    memset(&click, 0, sizeof(click));
    click.buttons = 0x01;
    advance_ms(2);
    ble_send_mouse(0, &click, NULL);
    TEST_ASSERT_EQUAL(2, mock_notify_custom_calls);
}

void test_mouse_failure_warning_is_rate_limited(void)
{
    set_connected();
    advance_ms(100);
    mock_mbuf_from_flat_return = NULL;
    mock_logw_calls = 0;

    send_move(1, 0);
    TEST_ASSERT_EQUAL(1, mock_logw_calls);              /* the first one says so */

    int attempts_before = mock_mbuf_from_flat_calls;
    for (int i = 0; i < 60; i++) {                       /* 960ms of failures */
        advance_ms(16);
        mouse_flush_timer_cb(NULL);
    }
    TEST_ASSERT_TRUE(mock_mbuf_from_flat_calls - attempts_before >= 50);  /* still retrying */
    TEST_ASSERT_EQUAL(1, mock_logw_calls);              /* but quietly */

    advance_ms(48);                                      /* 1008ms since the warning */
    mouse_flush_timer_cb(NULL);
    TEST_ASSERT_EQUAL(2, mock_logw_calls);
    TEST_ASSERT_TRUE(s_tx_fail_suppressed == 0);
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

void test_create_makes_the_mouse_lock_before_starting_the_host(void)
{
    s_mouse_lock = NULL;
    ble_hid_adapter_create(0);
    TEST_ASSERT_EQUAL_INT(1, mock_lock_at_enable);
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

/* ==================================================================
 * WHEEL PACING
 *
 * Measured on hardware 2026-08-22: detents arrive every 4-8ms while the link
 * has a slot every 15ms, so summing them put wheel=-2 and wheel=-3 on the
 * wire. A scroll notch is discrete and hosts accelerate on magnitude, so
 * merged notches read as a jump and feel lumpy. One notch per packet.
 * ================================================================== */

void test_wheel_sends_scroll_immediately(void)
{
    set_connected();
    mock_mbuf_from_flat_return = &mock_mbuf_storage;

    send_wheel(-1);
    TEST_ASSERT_EQUAL_INT8(-1, sent_wheel());
}

void test_wheel_within_interval_combines_up_to_the_cap(void)
{
    /* The input is a trackball: it produces more scroll units per second than
     * the link has packets, so combining within an interval is REQUIRED --
     * capping at one unit throttled scrolling to a quarter of the ball's
     * motion. What must not happen is an unbounded merge. */
    set_connected();
    mock_mbuf_from_flat_return = &mock_mbuf_storage;

    send_wheel(-1);                       /* goes out */
    advance_ms(4);  send_wheel(-1);       /* inside the 15ms slot: banks */
    advance_ms(4);  send_wheel(-1);
    advance_ms(8);  send_wheel(-1);       /* 16ms since tx: flushes */

    TEST_ASSERT_EQUAL(2, mock_notify_custom_calls);
    TEST_ASSERT_EQUAL_INT8(-3, sent_wheel());   /* combined, not throttled */
    TEST_ASSERT_EQUAL_INT32(0, s_pend_wheel);   /* nothing left behind */
}

void test_wheel_never_exceeds_the_per_packet_cap(void)
{
    /* The bound that stops a page jump: hosts accelerate on a single event's
     * magnitude non-linearly, so an unbounded value does not arrive as "a lot
     * of scroll", it throws the page to its end. */
    set_connected();
    mock_mbuf_from_flat_return = &mock_mbuf_storage;

    for (int i = 0; i < 200; i++) {
        send_wheel(-8);                   /* far faster than a ball can turn */
        if (i % 3 == 0) advance_ms(16);
        TEST_ASSERT_TRUE(sent_wheel() >= -MOUSE_WHEEL_WIRE_MAX);
        TEST_ASSERT_TRUE(sent_wheel() <=  MOUSE_WHEEL_WIRE_MAX);
    }
}

void test_wheel_remainder_beyond_the_cap_is_kept_not_dropped(void)
{
    set_connected();
    mock_mbuf_from_flat_return = &mock_mbuf_storage;

    send_wheel(-1);                       /* opens the rate gate */
    for (int i = 0; i < 5; i++) {
        advance_ms(2);
        send_wheel(-8);                   /* banks well past one packet's worth */
    }
    advance_ms(16);
    mouse_flush_timer_cb(NULL);
    TEST_ASSERT_EQUAL_INT8(-MOUSE_WHEEL_WIRE_MAX, sent_wheel());
    TEST_ASSERT_TRUE(s_pend_wheel < 0);   /* the rest is still owed */
}

void test_wheel_bank_is_bounded_so_a_stall_cannot_become_a_jump(void)
{
    set_connected();
    mock_mbuf_from_flat_return = &mock_mbuf_storage;

    send_wheel(-1);                 /* opens the rate gate */
    for (int i = 0; i < 100; i++) {
        send_wheel(-1);             /* no clock advance: link never gets a slot */
    }
    TEST_ASSERT_TRUE(s_pend_wheel >= -MOUSE_WHEEL_PEND_MAX);
}

void test_pointer_still_coalesces(void)
{
    /* Pacing is a wheel rule only -- merging X/Y is correct and must survive,
     * it is what fixed the dropped-motion problem in the first place. */
    set_connected();
    mock_mbuf_from_flat_return = &mock_mbuf_storage;

    send_move(10, 0);
    advance_ms(4);  send_move(6, 0);
    advance_ms(4);  send_move(4, 0);
    advance_ms(8);  send_move(3, 0);

    TEST_ASSERT_EQUAL(2, mock_notify_custom_calls);
    TEST_ASSERT_EQUAL_INT32(0, s_pend_x);   /* 6+4+3 merged into one packet */
}

/* ==================================================================
 * FORGET THIS TARGET
 * ================================================================== */

static void gap_event(int type)
{
    struct ble_gap_event ev;
    memset(&ev, 0, sizeof(ev));
    ev.type = type;
    /* The payloads share a union, so fill only the one this type reads --
     * a disconnect's conn_handle lands on top of enc_change.status. */
    if (type == BLE_GAP_EVENT_DISCONNECT) {
        ev.disconnect.conn.conn_handle = s_conn_handle;
    } else if (type == BLE_GAP_EVENT_ENC_CHANGE) {
        ev.enc_change.status      = 0;
        ev.enc_change.conn_handle = s_conn_handle;
    }
    our_gap_event(&ev, NULL);
}

void test_forget_wipes_only_the_booted_slot(void)
{
    s_active_slot = 2;
    set_connected();
    ble_hid_adapter_forget_current_target();
    TEST_ASSERT_EQUAL_INT(1, restarts);
    TEST_ASSERT_EQUAL_INT(1, clear_bonds_calls);
    TEST_ASSERT_EQUAL_UINT8(2, clear_bonds_slot);
    TEST_ASSERT_EQUAL_INT(1, mock_adv_stop_calls);
}

void test_disconnect_caused_by_forget_does_not_readvertise(void)
{
    /* Re-advertising here would let a peer reconnect and re-save its keys
     * in the window before the reboot. */
    set_connected();
    ble_hid_adapter_forget_current_target();
    gap_event(BLE_GAP_EVENT_DISCONNECT);
    TEST_ASSERT_EQUAL_INT(0, mock_adv_start_calls);
}

void test_ordinary_disconnect_still_readvertises(void)
{
    set_connected();
    gap_event(BLE_GAP_EVENT_DISCONNECT);
    TEST_ASSERT_EQUAL_INT(1, mock_adv_start_calls);
}

void test_encryption_during_forget_does_not_save_old_keys(void)
{
    set_connected();
    s_rebooting = true;
    gap_event(BLE_GAP_EVENT_ENC_CHANGE);   /* status 0: success */
    TEST_ASSERT_EQUAL_INT(0, save_bonds_calls);

    s_rebooting = false;
    gap_event(BLE_GAP_EVENT_ENC_CHANGE);
    TEST_ASSERT_EQUAL_INT(1, save_bonds_calls);
}

/* ==================================================================
 * TARGET SWITCH -- the radio goes quiet before the bond save
 * ================================================================== */

static void during_wait(void)
{
    record("disconnect ");
    if (switch_again) {
        ble_on_target_switch(1, 2, NULL);
        ble_on_target_switch(2, 3, NULL);
    }
    gap_event(BLE_GAP_EVENT_ENC_CHANGE);
    gap_event(BLE_GAP_EVENT_DISCONNECT);
    starts_at_disconnect = mock_adv_start_calls;
}

static void boot_for_switch(void)
{
    ble_hid_adapter_create(0);
    sequence[0] = 0;
    mock_adv_start_calls = 0;
}

void test_usb_callback_only_queues_latest_slot(void)
{
    boot_for_switch();
    set_connected();
    ble_on_target_switch(0, 1, NULL);
    ble_on_target_switch(1, 3, NULL);
    TEST_ASSERT_EQUAL_INT(0, save_bonds_calls);
    TEST_ASSERT_EQUAL_INT(0, mock_adv_stop_calls);
    TEST_ASSERT_EQUAL_INT(0, mock_terminate_calls);
    TEST_ASSERT_EQUAL_INT(2, notifications);
    TEST_ASSERT_TRUE(worker_fn == ble_switch_task);
    TEST_ASSERT_EQUAL_STRING("", sequence);
    process_pending_switches();
    TEST_ASSERT_EQUAL_STRING("timer-stop disconnect save persist unregister hid-stop "
                             "stop suspend delete deinit bt-off bt-deinit restore mac "
                             "bt-init bt-on init enable timer-start", sequence);
    TEST_ASSERT_EQUAL_INT(0, restarts);
    TEST_ASSERT_TRUE(disc_signalled);
    TEST_ASSERT_EQUAL_INT(1, mock_terminate_calls);
    TEST_ASSERT_EQUAL_INT(0, saved);
    TEST_ASSERT_EQUAL_INT(3, persisted);
    TEST_ASSERT_EQUAL_INT(3, restored);
    TEST_ASSERT_EQUAL_INT(3, mac_slot);
    TEST_ASSERT_EQUAL_INT(3, s_active_slot);
    TEST_ASSERT_EQUAL_INT(1, mock_adv_start_calls);
    TEST_ASSERT_EQUAL_STRING("OmniHID 4", s_device_name);
    TEST_ASSERT_EQUAL_INT(20, mock_params.itvl_min);
    TEST_ASSERT_EQUAL_INT(20, mock_params.itvl_max);
    TEST_ASSERT_EQUAL_INT(0, s_kb_val_handle);
    TEST_ASSERT_EQUAL_INT(0, s_mouse_val_handle);
    TEST_ASSERT_FALSE(s_switching);
}

static void run_switch(void)
{
    ble_on_target_switch(0, 1, NULL);
    process_pending_switches();
}

void test_requests_during_disconnect_switch_again_to_latest(void)
{
    boot_for_switch();
    set_connected();
    switch_again = true;
    run_switch();
    TEST_ASSERT_EQUAL_INT(0, restarts);
    TEST_ASSERT_EQUAL_INT(2, save_bonds_calls);
    TEST_ASSERT_EQUAL_INT(1, saved);
    TEST_ASSERT_EQUAL_INT(3, s_active_slot);
    TEST_ASSERT_EQUAL_INT(3, restored);
    TEST_ASSERT_EQUAL_INT(3, persisted);
    TEST_ASSERT_EQUAL_INT(3, mac_slot);
    TEST_ASSERT_EQUAL_INT(2, mock_adv_start_calls);
    TEST_ASSERT_EQUAL_INT(3, binary_count);
    TEST_ASSERT_EQUAL_INT(4, mutex_count);
}

void test_host_stop_failure_reboots(void)
{
    boot_for_switch();
    fail_stop = true;
    run_switch();
    TEST_ASSERT_EQUAL_INT(1, restarts);
    TEST_ASSERT_NULL(strstr(sequence, "delete"));
}

void test_host_timeout_reboots(void)
{
    boot_for_switch();
    host_timeout = true;
    run_switch();
    TEST_ASSERT_EQUAL_INT(1, restarts);
    TEST_ASSERT_NULL(strstr(sequence, "delete"));
}

void test_enable_failure_reboots(void)
{
    boot_for_switch();
    fail_enable = true;
    run_switch();
    TEST_ASSERT_EQUAL_INT(1, restarts);
    TEST_ASSERT_EQUAL_INT(0, mock_adv_start_calls);
}

void test_switch_quiesces_reports(void)
{
    set_connected();
    s_switching = true;
    s_pend_x = 10;
    ble_send_keyboard(0, &(hid_keyboard_report_t){0}, NULL);
    ble_send_mouse(0, &(hid_mouse_report_t){.x = 10}, NULL);
    mouse_flush_timer_cb(NULL);
    TEST_ASSERT_EQUAL_INT(10, s_pend_x);
    TEST_ASSERT_EQUAL_INT(0, mock_mbuf_from_flat_calls);
}

void test_switch_stops_advertising_before_saving(void)
{
    boot_for_switch();
    /* The bug: the switch's disconnect re-advertised, the computer reconnected
     * inside the save, and slot 0's backup kept 1 of its 8 keys. */
    set_connected();
    run_switch();
    TEST_ASSERT_EQUAL_INT(1, save_bonds_calls);
    TEST_ASSERT_EQUAL_INT(1, adv_stops_at_save);
}

void test_disconnect_caused_by_switch_does_not_readvertise(void)
{
    boot_for_switch();
    set_connected();
    run_switch();
    TEST_ASSERT_TRUE(disc_signalled);
    TEST_ASSERT_EQUAL_INT(0, starts_at_disconnect);
    TEST_ASSERT_EQUAL_INT(1, mock_adv_start_calls);
    TEST_ASSERT_EQUAL_INT(0, restarts);
}

void test_encryption_during_switch_does_not_save_again(void)
{
    boot_for_switch();
    set_connected();
    run_switch();
    TEST_ASSERT_NOT_NULL(strstr(sequence, "disconnect "));
    TEST_ASSERT_EQUAL_INT(1, save_bonds_calls);   /* only the switch's own */
}

void test_switch_retries_a_failed_save_once(void)
{
    boot_for_switch();
    save_bonds_fails = 1;
    run_switch();
    TEST_ASSERT_EQUAL_INT(0, restarts);
    TEST_ASSERT_EQUAL_INT(1, s_active_slot);
    TEST_ASSERT_EQUAL_INT(2, save_bonds_calls);
}

void test_switch_does_not_loop_on_a_save_that_keeps_failing(void)
{
    boot_for_switch();
    save_bonds_fails = 10;
    run_switch();
    TEST_ASSERT_EQUAL_INT(2, save_bonds_calls);
    TEST_ASSERT_TRUE(mock_loge_calls > 0);
    TEST_ASSERT_EQUAL_INT(1, persisted);
    TEST_ASSERT_EQUAL_INT(1, s_active_slot);
    TEST_ASSERT_EQUAL_INT(1, mock_adv_start_calls);
    TEST_ASSERT_EQUAL_INT(0, restarts);
}

void test_switch_away_from_protected_slot(void)
{
    boot_for_switch();
    protected_slot = true;
    run_switch();
    TEST_ASSERT_EQUAL_INT(1, save_bonds_calls);
    TEST_ASSERT_TRUE(mock_logw_calls > 0);
    TEST_ASSERT_EQUAL_INT(1, persisted);
    TEST_ASSERT_EQUAL_INT(1, s_active_slot);
    TEST_ASSERT_EQUAL_INT(1, mock_adv_start_calls);
    TEST_ASSERT_EQUAL_INT(0, restarts);
}

void test_runtime_advertising_errors_keep_usb_alive(void)
{
    boot_for_switch();
    mock_fields_rc = BLE_HS_EBUSY;
    gap_event(BLE_GAP_EVENT_DISCONNECT);
    mock_fields_rc = 0;
    mock_adv_rc = BLE_HS_EBUSY;
    gap_event(BLE_GAP_EVENT_DISCONNECT);
    TEST_ASSERT_EQUAL_INT(2, mock_loge_calls);
    TEST_ASSERT_EQUAL_INT(0, restarts);
}

void test_switch_fail_hid_stop_reboots(void)
{
    boot_for_switch();
    fail_hid_stop = true;
    run_switch();
    TEST_ASSERT_EQUAL_INT(1, restarts);
    TEST_ASSERT_TRUE(mock_loge_calls > 0);
}

void test_switch_fail_bt_off_reboots(void)
{
    boot_for_switch();
    fail_bt_off = true;
    run_switch();
    TEST_ASSERT_EQUAL_INT(1, restarts);
    TEST_ASSERT_TRUE(mock_loge_calls > 0);
}

void test_switch_fail_bt_init_reboots(void)
{
    boot_for_switch();
    fail_bt_init = true;
    run_switch();
    TEST_ASSERT_EQUAL_INT(1, restarts);
    TEST_ASSERT_TRUE(mock_loge_calls > 0);
}

void test_switch_fail_mac_reboots(void)
{
    boot_for_switch();
    fail_mac = true;
    run_switch();
    TEST_ASSERT_EQUAL_INT(1, restarts);
    TEST_ASSERT_TRUE(mock_loge_calls > 0);
}

void test_switch_mock_fields_rc_reboots(void)
{
    boot_for_switch();
    mock_fields_rc = BLE_HS_EBUSY;
    run_switch();
    TEST_ASSERT_EQUAL_INT(1, restarts);
    TEST_ASSERT_TRUE(mock_loge_calls > 0);
}

void test_switch_mock_adv_rc_reboots(void)
{
    boot_for_switch();
    mock_adv_rc = BLE_HS_EBUSY;
    run_switch();
    TEST_ASSERT_EQUAL_INT(1, restarts);
    TEST_ASSERT_TRUE(mock_loge_calls > 0);
}


/* ==================================================================
 * REPEAT PAIRING -- a peer that forgot us while we kept its keys
 * ================================================================== */

/* The regression itself: REPEAT_PAIRING only reaches the callback given to
 * ble_gap_adv_start, never a listener. Advertising with NULL left NimBLE to
 * drop the peer's pairing request silently. */
void test_advertising_registers_the_connection_callback(void)
{
    start_advertising();
    TEST_ASSERT_TRUE(mock_adv_cb == (void *)conn_gap_event);
}

void test_repeat_pairing_deletes_old_bond_and_retries(void)
{
    struct ble_gap_event ev;
    memset(&ev, 0, sizeof(ev));
    ev.type = BLE_GAP_EVENT_REPEAT_PAIRING;
    TEST_ASSERT_EQUAL_INT(BLE_GAP_REPEAT_PAIRING_RETRY, conn_gap_event(&ev, NULL));
    TEST_ASSERT_EQUAL_INT(1, mock_delete_peer_calls);
}

/* RETRY with the bond still stored makes NimBLE ask again forever. */
void test_repeat_pairing_ignores_when_old_bond_survives(void)
{
    struct ble_gap_event ev;
    memset(&ev, 0, sizeof(ev));
    ev.type = BLE_GAP_EVENT_REPEAT_PAIRING;
    mock_delete_peer_rc = -1;
    TEST_ASSERT_EQUAL_INT(BLE_GAP_REPEAT_PAIRING_IGNORE, conn_gap_event(&ev, NULL));
}

/* Everything else must keep NimBLE's no-callback default (0 = accept). */
void test_connection_callback_leaves_other_events_at_defaults(void)
{
    struct ble_gap_event ev;
    memset(&ev, 0, sizeof(ev));
    ev.type = BLE_GAP_EVENT_CONN_UPDATE;
    TEST_ASSERT_EQUAL_INT(0, conn_gap_event(&ev, NULL));
    ev.type = BLE_GAP_EVENT_ENC_CHANGE;
    TEST_ASSERT_EQUAL_INT(0, conn_gap_event(&ev, NULL));
    TEST_ASSERT_EQUAL_INT(0, save_bonds_calls);   /* the listener owns that */
}

/* ==================================================================
 * DEVICE INFORMATION -- PnP ID
 * ================================================================== */

/* NimBLE serves DIS values with strlen(), so the 7 binary bytes must all be
 * non-zero and be followed by a terminator. */
void test_pnp_id_is_seven_bytes_with_terminator(void)
{
    TEST_ASSERT_TRUE(publish_pnp_id(0x16C0, 0x05DF, 0x0101));
    TEST_ASSERT_TRUE(mock_dis_pnp_id == s_pnp_id);
    TEST_ASSERT_EQUAL_size_t(7, strlen(mock_dis_pnp_id));
    const uint8_t want[7] = { 0x02, 0xC0, 0x16, 0xDF, 0x05, 0x01, 0x01 };
    TEST_ASSERT_EQUAL_MEMORY(want, mock_dis_pnp_id, 7);
}

/* esp_hid's default version 0x0100 is exactly the value that got truncated. */
void test_pnp_id_with_a_zero_byte_is_refused(void)
{
    mock_dis_pnp_id = 0;
    TEST_ASSERT_FALSE(publish_pnp_id(0x16C0, 0x05DF, 0x0100));
    TEST_ASSERT_TRUE(mock_dis_pnp_id == 0);
}

/* ==================================================================
 * ADVERTISING RECOVERY -- the board must never go dark
 * ================================================================== */

static int adv_complete(int (*cb)(struct ble_gap_event *, void *))
{
    struct ble_gap_event ev;
    memset(&ev, 0, sizeof(ev));
    ev.type = BLE_GAP_EVENT_ADV_COMPLETE;
    ev.adv_complete.reason = 13;
    return cb(&ev, NULL);
}

void test_adv_complete_while_idle_restarts_advertising(void)
{
    TEST_ASSERT_EQUAL_INT(0, adv_complete(conn_gap_event));
    TEST_ASSERT_EQUAL_INT(1, mock_adv_start_calls);
}

/* NimBLE resets its advertising state after the listeners run, so the
 * restart belongs to the advertising callback only -- never both. */
void test_adv_complete_listener_does_not_also_restart(void)
{
    adv_complete(our_gap_event);
    TEST_ASSERT_EQUAL_INT(0, mock_adv_start_calls);
}

void test_adv_complete_while_rebooting_stays_quiet(void)
{
    s_rebooting = true;
    adv_complete(conn_gap_event);
    TEST_ASSERT_EQUAL_INT(0, mock_adv_start_calls);
}

void test_adv_complete_while_connected_does_not_advertise(void)
{
    set_connected();
    adv_complete(conn_gap_event);
    TEST_ASSERT_EQUAL_INT(0, mock_adv_start_calls);
}

static void connect_event(uint16_t handle)
{
    struct ble_gap_event ev;
    memset(&ev, 0, sizeof(ev));
    ev.type = BLE_GAP_EVENT_CONNECT;
    ev.connect.status = 0;
    ev.connect.conn_handle = handle;
    our_gap_event(&ev, NULL);
}

void test_encrypted_connect_skips_security_request(void)
{
    mock_conn_encrypted = 1;
    connect_event(5);
    TEST_ASSERT_EQUAL_UINT16(5, s_conn_handle);
    TEST_ASSERT_EQUAL_INT(0, mock_security_initiate_calls);
}

void test_unencrypted_connect_requests_security(void)
{
    connect_event(5);
    TEST_ASSERT_EQUAL_INT(1, mock_security_initiate_calls);
}

static void encryption_failure(int status)
{
    struct ble_gap_event ev = {
        .type = BLE_GAP_EVENT_ENC_CHANGE,
        .enc_change = { .conn_handle = s_conn_handle, .status = status },
    };
    our_gap_event(&ev, NULL);
}

void test_security_timeout_preserves_encrypted_link(void)
{
    mock_conn_encrypted = 1;
    connect_event(5);
    encryption_failure(BLE_HS_ETIMEOUT);
    TEST_ASSERT_EQUAL_INT(0, mock_terminate_calls);
    TEST_ASSERT_EQUAL_INT(1, mock_logw_calls);
}

void test_security_timeout_terminates_unencrypted_link(void)
{
    connect_event(5);
    encryption_failure(BLE_HS_ETIMEOUT);
    TEST_ASSERT_EQUAL_INT(1, mock_terminate_calls);
}

void test_security_timeout_terminates_when_lookup_fails(void)
{
    mock_conn_encrypted = 1;
    connect_event(5);
    mock_conn_find_rc = 7;
    encryption_failure(BLE_HS_ETIMEOUT);
    TEST_ASSERT_EQUAL_INT(1, mock_terminate_calls);
}

void test_other_encryption_error_terminates_encrypted_link(void)
{
    mock_conn_encrypted = 1;
    connect_event(5);
    encryption_failure(1);
    TEST_ASSERT_EQUAL_INT(1, mock_terminate_calls);
}

/* A link that dropped before CONNECT was handled: advertising stopped when it
 * formed and no DISCONNECT will come for it, so this is the only chance. */
void test_connect_whose_link_is_gone_restarts_advertising(void)
{
    mock_conn_find_rc = 7;   /* BLE_HS_ENOTCONN */
    connect_event(5);
    TEST_ASSERT_EQUAL_INT(1, mock_adv_start_calls);
    TEST_ASSERT_EQUAL_HEX16(BLE_HS_CONN_HANDLE_NONE, s_conn_handle);
}

void test_connect_whose_link_is_gone_during_reboot_stays_quiet(void)
{
    s_rebooting = true;
    mock_conn_find_rc = 7;
    connect_event(5);
    TEST_ASSERT_EQUAL_INT(0, mock_adv_start_calls);
}

void test_connect_adopts_link_and_interval_under_the_lock(void)
{
    s_pend_x = 40; s_sent_buttons = 1; s_tx_backoff = true;
    mock_conn_itvl = 24;     /* 24 * 1.25ms = 30ms */
    connect_event(5);
    TEST_ASSERT_EQUAL_UINT16(5, s_conn_handle);
    TEST_ASSERT_EQUAL_UINT16(30, s_conn_itvl_ms);
    TEST_ASSERT_EQUAL_INT32(0, s_pend_x);
    TEST_ASSERT_EQUAL_UINT8(0, s_sent_buttons);
    TEST_ASSERT_FALSE(s_tx_backoff);
    TEST_ASSERT_EQUAL_INT(1, mock_lock_max_depth);
    TEST_ASSERT_EQUAL_INT(0, mock_lock_depth);
}

void test_conn_update_and_disconnect_take_the_lock(void)
{
    set_connected();
    struct ble_gap_event ev;
    memset(&ev, 0, sizeof(ev));
    ev.type = BLE_GAP_EVENT_CONN_UPDATE;
    ev.conn_update.conn_handle = s_conn_handle;
    mock_conn_itvl = 12;     /* 15ms */
    our_gap_event(&ev, NULL);
    TEST_ASSERT_EQUAL_UINT16(15, s_conn_itvl_ms);
    TEST_ASSERT_EQUAL_INT(1, mock_lock_max_depth);

    mock_lock_max_depth = 0;
    s_pend_x = 9;
    gap_event(BLE_GAP_EVENT_DISCONNECT);
    TEST_ASSERT_EQUAL_HEX16(BLE_HS_CONN_HANDLE_NONE, s_conn_handle);
    TEST_ASSERT_EQUAL_INT32(0, s_pend_x);
    TEST_ASSERT_EQUAL_INT(1, mock_lock_max_depth);
    TEST_ASSERT_EQUAL_INT(0, mock_lock_depth);
}

static void record_ready(uint8_t slot, void *ctx)
{
    unsigned *calls = ctx;
    TEST_ASSERT_EQUAL_UINT8(2, slot);
    (*calls)++;
}

static void test_ready_subscription(void)
{
    unsigned calls = 0;
    ble_hid_adapter_set_ready_cb(record_ready, &calls);
    s_active_slot = 2;
    s_kb_val_handle = 11;
    s_mouse_val_handle = 12;
    struct ble_gap_event ev = {.type = BLE_GAP_EVENT_SUBSCRIBE};
    ev.subscribe.attr_handle = 12;
    ev.subscribe.cur_notify = 1;
    our_gap_event(&ev, NULL);
    TEST_ASSERT_EQUAL_UINT(0, calls);
    ev.subscribe.attr_handle = 11;
    our_gap_event(&ev, NULL);
    TEST_ASSERT_EQUAL_UINT(1, calls);
    ev.subscribe.prev_notify = 1;
    ev.subscribe.cur_notify = 0;
    our_gap_event(&ev, NULL);
    ev.subscribe.prev_notify = 0;
    ev.subscribe.cur_notify = 1;
    s_switching = true;
    our_gap_event(&ev, NULL);
    TEST_ASSERT_EQUAL_UINT(1, calls);
    ble_hid_adapter_set_ready_cb(NULL, NULL);
}

static void count_registration(struct ble_gatt_register_ctxt *ctxt, void *arg)
{
    (void)ctxt;
    unsigned *calls = arg;
    (*calls)++;
}

static void test_registration_filters_report_references(void)
{
    unsigned calls = 0;
    ble_uuid_t uuid = {0};
    struct ble_gatt_chr_def chr = { .uuid = &uuid };
    struct ble_gatt_dsc_def dsc = { .uuid = &uuid };
    struct ble_gatt_register_ctxt ctx = { .chr = { &chr, 10 }, .dsc = { &dsc, 15 } };
    our_gatts_register_cb(&ctx, NULL);
    s_hidd_register_cb = count_registration;
    ctx.op = BLE_GATT_REGISTER_OP_CHR;
    our_gatts_register_cb(&ctx, &calls);
    ctx.op = BLE_GATT_REGISTER_OP_DSC;
    our_gatts_register_cb(&ctx, &calls);
    uuid.value = 0x2908;
    our_gatts_register_cb(&ctx, &calls);
    TEST_ASSERT_EQUAL(3, calls);
    TEST_ASSERT_EQUAL(0, s_pending_rpt_val_handle);
    const uint8_t refs[][2] = { {1,2}, {3,1}, {1,1}, {2,1}, {1,1}, {2,1} };
    for (unsigned i = 0; i < sizeof(refs) / sizeof(refs[0]); i++) {
        ctx.op = BLE_GATT_REGISTER_OP_CHR;
        ctx.chr.val_handle = 10 + i;
        uuid.value = 0x2a4d;
        our_gatts_register_cb(&ctx, &calls);
        ctx.op = BLE_GATT_REGISTER_OP_DSC;
        uuid.value = 0x2908;
        if (!i) {
            mock_read_rc = ESP_FAIL;
            our_gatts_register_cb(&ctx, &calls);
            mock_read_rc = 0;
            our_gatts_register_cb(&ctx, &calls);
            TEST_ASSERT_EQUAL(0, mock_mbuf_free_chain_calls);
        }
        mock_reference = &mock_mbuf_storage;
        mock_reference->om_len = 2;
        memcpy(mock_reference->data, refs[i], 2);
        our_gatts_register_cb(&ctx, &calls);
        TEST_ASSERT_EQUAL(0, s_pending_rpt_val_handle);
    }
    TEST_ASSERT_EQUAL(6, mock_mbuf_free_chain_calls);
    TEST_ASSERT_EQUAL(12, s_kb_val_handle);
    TEST_ASSERT_EQUAL(13, s_mouse_val_handle);
    s_hidd_register_cb = NULL;
}

static void test_resource_creation_failures_stop_before_ble(void)
{
    for (int n = 1; n <= 9; n++) {
        setUp();
        fail_resource = n;
        if (setjmp(fatal_exit) == 0) {
            ble_hid_adapter_create(0);
            TEST_FAIL_MESSAGE("failed allocation did not stop startup");
        }
        TEST_ASSERT_EQUAL(ESP_ERR_NO_MEM, fatal_error);
        TEST_ASSERT_EQUAL(0, mock_adv_start_calls);
    }
}

static void test_startup_failures_request_restart(void)
{
    int *failures[] = { &bt_enable_rc, &init_rc, &mock_name_rc, &mock_appearance_rc,
                        &mock_hid_rc, &mock_pnp_rc, &mock_register_rc, &timer_start_rc };
    for (unsigned i = 0; i < sizeof(failures) / sizeof(failures[0]); i++) {
        setUp();
        *failures[i] = ESP_FAIL;
        ble_hid_adapter_create(0);
        TEST_ASSERT_EQUAL(1, restarts);
        tearDown();
    }
    setUp();
    skip_ready = true;
    ble_hid_adapter_create(0);
    TEST_ASSERT_EQUAL(1, restarts);
    TEST_ASSERT_EQUAL(0, mock_adv_start_calls);
}

static void test_switch_step_failures_request_restart(void)
{
    int *failures[] = { &timer_stop_rc, &mock_adv_stop_rc, &mock_terminate_rc,
                        &persist_rc, &unregister_rc, &deinit_rc, &bt_deinit_rc, &restore_rc };
    for (unsigned i = 0; i < sizeof(failures) / sizeof(failures[0]); i++) {
        setUp();
        boot_for_switch();
        set_connected();
        *failures[i] = ESP_FAIL;
        run_switch();
        TEST_ASSERT_EQUAL(1, restarts);
        TEST_ASSERT_EQUAL(0, mock_adv_start_calls);
        tearDown();
    }
}

static void test_already_stopped_and_disconnect_timeout_are_tolerated(void)
{
    for (int i = 0; i < 2; i++) {
        setUp();
        boot_for_switch();
        set_connected();
        mock_terminate_rc = i ? BLE_HS_ENOTCONN : BLE_HS_EALREADY;
        timer_stop_rc = ESP_ERR_INVALID_STATE;
        mock_adv_stop_rc = BLE_HS_EALREADY;
        skip_disconnect = true;
        run_switch();
        TEST_ASSERT_EQUAL(0, restarts);
        TEST_ASSERT_EQUAL(1, s_active_slot);
        TEST_ASSERT_EQUAL(1, mock_adv_start_calls);
        tearDown();
    }
}

static void test_hidd_events_and_restart_advertising(void)
{
    esp_hidd_event_data_t param = {0};
    for (int id = ESP_HIDD_CONNECT_EVENT; id <= ESP_HIDD_STOP_EVENT + 1; id++)
        hidd_event_callback(NULL, NULL, id, &param);
    param.protocol_mode.protocol_mode = 1;
    hidd_event_callback(NULL, NULL, ESP_HIDD_PROTOCOL_MODE_EVENT, &param);
    TEST_ASSERT_NOT_NULL(strstr(mock_last_log, "REPORT"));
    mock_adv_rc = BLE_HS_EALREADY;
    hidd_event_callback(NULL, NULL, ESP_HIDD_START_EVENT, &param);
    TEST_ASSERT_EQUAL(1, mock_adv_start_calls);
    s_switching = true;
    hidd_event_callback(NULL, NULL, ESP_HIDD_START_EVENT, &param);
    TEST_ASSERT_EQUAL(1, mock_adv_start_calls);
}

static void test_gap_failures_and_stale_events_preserve_current_link(void)
{
    struct ble_gap_event e = { .type = BLE_GAP_EVENT_CONNECT };
    e.connect.status = 1;
    our_gap_event(&e, NULL);
    TEST_ASSERT_EQUAL(1, mock_adv_start_calls);
    set_connected();
    connect_event(77);
    TEST_ASSERT_EQUAL(1, mock_terminate_calls);
    mock_conn_find_rc = ESP_FAIL;
    connect_event(77);
    gap_event(BLE_GAP_EVENT_CONN_UPDATE);
    mock_conn_find_rc = 0;
    gap_event(BLE_GAP_EVENT_CONN_UPDATE);
    gap_event(BLE_GAP_EVENT_NOTIFY_TX);
    e.type = BLE_GAP_EVENT_DISCONNECT;
    e.disconnect.conn.conn_handle = 77;
    our_gap_event(&e, NULL);
    TEST_ASSERT_EQUAL(42, s_conn_handle);
    TEST_ASSERT_EQUAL(2, mock_adv_start_calls);
    e.type = BLE_GAP_EVENT_PASSKEY_ACTION;
    TEST_ASSERT_EQUAL(0, conn_gap_event(&e, NULL));
    e.type = BLE_GAP_EVENT_REPEAT_PAIRING;
    mock_conn_find_rc = ESP_FAIL;
    TEST_ASSERT_EQUAL(BLE_GAP_REPEAT_PAIRING_IGNORE, conn_gap_event(&e, NULL));
    s_switching = true;
    TEST_ASSERT_EQUAL(BLE_GAP_REPEAT_PAIRING_IGNORE, conn_gap_event(&e, NULL));
    TEST_ASSERT_EQUAL(0, mock_delete_peer_calls);
}

static void begin_switch_during_lock(void)
{
    s_switching = true;
    after_take = NULL;
}

static void test_lock_contention_and_quiescence_drop_input(void)
{
    set_connected();
    ble_hid_adapter_log_diag();
    TEST_ASSERT_NOT_NULL(strstr(mock_last_log, "conn_handle=42"));
    lock_timeout = true;
    ble_hid_adapter_log_diag();
    mouse_flush_timer_cb(NULL);
    TEST_ASSERT_EQUAL(1, mock_loge_calls);
    lock_timeout = false;
    s_mouse_lock = NULL;
    mouse_flush_timer_cb(NULL);
    send_move(1, 0);
    s_mouse_lock = &mutexes[0];
    s_pending_slot = 1;
    mouse_flush_timer_cb(NULL);
    send_move(1, 0);
    hid_keyboard_report_t kb = {0};
    ble_send_keyboard(0, &kb, NULL);
    s_pending_slot = 0;
    after_take = begin_switch_during_lock;
    mouse_flush_timer_cb(NULL);
    s_switching = false;
    after_take = begin_switch_during_lock;
    send_move(1, 0);
    s_switching = false;
    after_take = begin_switch_during_lock;
    ble_send_keyboard(0, &kb, NULL);
    TEST_ASSERT_EQUAL(0, mock_mbuf_from_flat_calls);
    TEST_ASSERT_EQUAL(0, s_pend_x);
}

static void test_timer_without_link_and_zero_button_release(void)
{
    mouse_flush_timer_cb(NULL);
    s_conn_handle = 42;
    mouse_flush_timer_cb(NULL);
    set_connected();
    mock_mbuf_from_flat_return = &mock_mbuf_storage;
    hid_mouse_report_t m = { .buttons = 1 };
    ble_send_mouse(0, &m, NULL);
    TEST_ASSERT_EQUAL(1, mock_last_flat[0]);
    m.buttons = 0;
    ble_send_mouse(0, &m, NULL);
    TEST_ASSERT_EQUAL(2, mock_notify_custom_calls);
    TEST_ASSERT_EQUAL(0, mock_last_flat[0]);
}

static void test_forget_disconnected_skips_termination(void)
{
    ble_hid_adapter_forget_current_target();
    TEST_ASSERT_EQUAL(0, mock_terminate_calls);
    TEST_ASSERT_EQUAL(1, restarts);
}

static void test_y_only_then_idle_is_not_a_release(void)
{
    set_connected();
    mock_mbuf_from_flat_return = &mock_mbuf_storage;
    send_move(0, -4);
    TEST_ASSERT_EQUAL(252, mock_last_flat[2]);
    send_move(0, 0);
    TEST_ASSERT_EQUAL(1, mock_notify_custom_calls);
}

static void switch_during_gap_log(void)
{
    s_switching = true;
    mock_after_log = NULL;
}

static void test_switch_after_gap_entry_blocks_side_effects(void)
{
    struct ble_gap_event event = { .type = BLE_GAP_EVENT_ADV_COMPLETE };
    mock_after_log = switch_during_gap_log;
    conn_gap_event(&event, NULL);
    TEST_ASSERT_EQUAL(0, mock_adv_start_calls);
    s_switching = false;
    mock_conn_find_rc = ESP_FAIL;
    mock_after_log = switch_during_gap_log;
    connect_event(4);
    TEST_ASSERT_EQUAL(0, mock_adv_start_calls);
    s_switching = false;
    mock_after_log = switch_during_gap_log;
    gap_event(BLE_GAP_EVENT_ENC_CHANGE);
    TEST_ASSERT_EQUAL(0, save_bonds_calls);
    s_switching = false;
    unsigned calls = 0;
    s_active_slot = 2;
    set_connected();
    event = (struct ble_gap_event){ .type = BLE_GAP_EVENT_SUBSCRIBE };
    event.subscribe.attr_handle = 99;
    our_gap_event(&event, NULL);
    TEST_ASSERT_NOT_NULL(strstr(mock_last_log, "GAP SUBSCRIBE"));
    ble_hid_adapter_set_ready_cb(record_ready, &calls);
    event.subscribe.attr_handle = s_kb_val_handle;
    event.subscribe.cur_notify = event.subscribe.prev_notify = 1;
    our_gap_event(&event, NULL);
    event.subscribe.prev_notify = 0;
    mock_after_log = switch_during_gap_log;
    our_gap_event(&event, NULL);
    ble_hid_adapter_set_ready_cb(NULL, NULL);
    TEST_ASSERT_EQUAL(0, calls);
}

static void test_wheel_tripwire_only_logs_out_of_bounds_with_diagnostics(void)
{
    diag_init(NULL, NULL);
    check_wire_wheel(13, 30, 40);
    TEST_ASSERT_EQUAL(0, mock_logw_calls);
    diag_set(true);
    check_wire_wheel(12, 30, 40);
    check_wire_wheel(-12, -30, 40);
    TEST_ASSERT_EQUAL(0, mock_logw_calls);
    check_wire_wheel(13, 30, 40);
    TEST_ASSERT_NOT_NULL(strstr(mock_last_log, "wheel=13"));
    check_wire_wheel(-13, -30, 40);
    TEST_ASSERT_NOT_NULL(strstr(mock_last_log, "wheel=-13"));
    TEST_ASSERT_EQUAL(2, mock_logw_calls);
    diag_set(false);
}

static void test_mouse_map_ends_with_relative_consumer_ac_pan(void)
{
    unsigned id = 0, page = 0, usage = 0, size = 0, count = 0, bits = 0;
    unsigned depth = 0, physical = 0, pan_fields = 0;
    int min = 0, max = 0;
    for (size_t pos = 0; pos < sizeof(s_hid_report_map); ) {
        uint8_t item = s_hid_report_map[pos++];
        TEST_ASSERT_NOT_EQUAL(0xfe, item);
        unsigned len = item & 3;
        if (len == 3) len = 4;
        TEST_ASSERT_TRUE(pos + len <= sizeof(s_hid_report_map));
        uint32_t value = 0;
        for (unsigned i = 0; i < len; i++)
            value |= (uint32_t)s_hid_report_map[pos++] << (8 * i);
        switch (item & 0xfc) {
        case 0x04: page = value; break;
        case 0x08: usage = value; break;
        case 0x14: min = (int8_t)value; break;
        case 0x24: max = (int8_t)value; break;
        case 0x74: size = value; break;
        case 0x84: id = value; break;
        case 0x94: count = value; break;
        case 0xa0:
            depth++;
            if (id == 2 && value == 0) physical = depth;
            usage = 0;
            break;
        case 0xc0:
            if (depth == physical) physical = 0;
            TEST_ASSERT_TRUE(depth > 0);
            depth--;
            break;
        case 0x80:
            if (id == 2) {
                TEST_ASSERT_EQUAL(0, pan_fields);
                if (page == 0x0c && usage == 0x238) {
                    TEST_ASSERT_EQUAL(32, bits);
                    TEST_ASSERT_EQUAL(2, depth);
                    TEST_ASSERT_EQUAL(physical, depth);
                    TEST_ASSERT_EQUAL(8, size);
                    TEST_ASSERT_EQUAL(1, count);
                    TEST_ASSERT_EQUAL(-127, min);
                    TEST_ASSERT_EQUAL(127, max);
                    TEST_ASSERT_EQUAL(6, value);
                    pan_fields++;
                }
                bits += size * count;
            }
            usage = 0;
            break;
        }
    }
    TEST_ASSERT_EQUAL(0, depth);
    TEST_ASSERT_EQUAL(40, bits);
    TEST_ASSERT_EQUAL(1, pan_fields);
    TEST_ASSERT_EQUAL(sizeof(ble_mouse_wire_t) * 8, bits);
}

static void scroll_link(void)
{
    set_connected();
    mock_mbuf_from_flat_return = &mock_mbuf_storage;
    advance_ms(100);
}

static void scroll_input(uint8_t buttons, int16_t wheel, int16_t pan)
{
    hid_mouse_report_t m = { .buttons = buttons, .wheel = wheel, .pan = pan };
    ble_send_mouse(0, &m, NULL);
}

static void expect_mouse_bytes(int calls, int buttons, int x, int y, int wheel, int pan)
{
    const uint8_t expected[] = { (uint8_t)buttons, (uint8_t)x, (uint8_t)y,
                                 (uint8_t)wheel, (uint8_t)pan };
    TEST_ASSERT_EQUAL(calls, mock_mbuf_from_flat_calls);
    TEST_ASSERT_EQUAL(sizeof(expected), mock_last_flat_len);
    TEST_ASSERT_EQUAL_UINT8_ARRAY(expected, mock_last_flat, sizeof(expected));
}

static void test_wire_pan_diagonal_coalescing_and_pointer(void)
{
    scroll_link();
    scroll_input(0, 0, 1);
    expect_mouse_bytes(1, 0, 0, 0, 0, 1);
    advance_ms(15);
    scroll_input(0, 0, -1);
    expect_mouse_bytes(2, 0, 0, 0, 0, -1);
    advance_ms(1);
    scroll_input(0, 1, 1);
    send_move(4, -5);
    scroll_input(0, 2, 3);
    advance_ms(13);
    mouse_flush_timer_cb(NULL);
    TEST_ASSERT_EQUAL(2, mock_mbuf_from_flat_calls);
    advance_ms(1);
    mouse_flush_timer_cb(NULL);
    expect_mouse_bytes(3, 0, 4, -5, 3, 4);
}

static void test_pan_bank_caps_both_signs_independently(void)
{
    scroll_link();
    int calls = 0;
    for (int sign = -1; sign <= 1; sign += 2) {
        advance_ms(15);
        scroll_input(0, -sign, sign * 1000);
        expect_mouse_bytes(++calls, 0, 0, 0, -sign, sign * 12);
        for (int i = 0; i < 2; i++) {
            advance_ms(15);
            mouse_flush_timer_cb(NULL);
            expect_mouse_bytes(++calls, 0, 0, 0, 0, sign * 12);
        }
        advance_ms(15);
        mouse_flush_timer_cb(NULL);
        TEST_ASSERT_EQUAL(calls, mock_mbuf_from_flat_calls);
        scroll_input(0, sign * 1000, -sign * 14);
        expect_mouse_bytes(++calls, 0, 0, 0, sign * 12, -sign * 12);
        advance_ms(15);
        mouse_flush_timer_cb(NULL);
        expect_mouse_bytes(++calls, 0, 0, 0, sign * 12, -sign * 2);
        advance_ms(15);
        mouse_flush_timer_cb(NULL);
        expect_mouse_bytes(++calls, 0, 0, 0, sign * 12, 0);
    }
}

static void test_failed_scroll_retries_both_axes_once_with_buttons(void)
{
    for (int notify = 0; notify < 2; notify++) {
        setUp();
        scroll_link();
        if (notify) mock_notify_custom_return = BLE_HS_EBUSY;
        else mock_mbuf_from_flat_return = NULL;
        scroll_input(0, -15, 17);
        expect_mouse_bytes(1, 0, 0, 0, -12, 12);
        TEST_ASSERT_EQUAL(-15, s_pend_wheel);
        TEST_ASSERT_EQUAL(17, s_pend_pan);
        mock_mbuf_from_flat_return = &mock_mbuf_storage;
        mock_notify_custom_return = 0;
        advance_ms(14);
        scroll_input(1, 0, 0);
        mouse_flush_timer_cb(NULL);
        TEST_ASSERT_EQUAL(1, mock_mbuf_from_flat_calls);
        advance_ms(1);
        mouse_flush_timer_cb(NULL);
        expect_mouse_bytes(2, 1, 0, 0, -12, 12);
        advance_ms(15);
        mouse_flush_timer_cb(NULL);
        expect_mouse_bytes(3, 1, 0, 0, -3, 5);
        advance_ms(15);
        mouse_flush_timer_cb(NULL);
        TEST_ASSERT_EQUAL(3, mock_mbuf_from_flat_calls);
        TEST_ASSERT_EQUAL(2 + notify, mock_notify_custom_calls);
        tearDown();
    }
}

static void test_button_edges_during_pan_and_release_backoff(void)
{
    scroll_link();
    scroll_input(0, 0, 1);
    scroll_input(1, 0, 2);
    expect_mouse_bytes(2, 1, 0, 0, 0, 2);
    scroll_input(0, 0, -1);
    expect_mouse_bytes(3, 0, 0, 0, 0, -1);
    scroll_input(1, 0, 3);
    scroll_input(0, 0, 0);
    expect_mouse_bytes(5, 0, 0, 0, 0, 0);
    scroll_input(1, 0, 1);
    advance_ms(15);
    mock_notify_custom_return = BLE_HS_EBUSY;
    scroll_input(1, 2, 4);
    mock_notify_custom_return = 0;
    advance_ms(14);
    scroll_input(0, 0, 0);
    TEST_ASSERT_EQUAL(7, mock_mbuf_from_flat_calls);
    advance_ms(1);
    mouse_flush_timer_cb(NULL);
    expect_mouse_bytes(8, 0, 0, 0, 2, 4);
}

static void test_scroll_link_lifetime(void)
{
    boot_for_switch();
    scroll_input(0, 1, 1);
    TEST_ASSERT_EQUAL(0, s_pend_pan);
    scroll_link();
    scroll_input(0, 20, 20);
    TEST_ASSERT_EQUAL(8, s_pend_pan);
    gap_event(BLE_GAP_EVENT_DISCONNECT);
    TEST_ASSERT_EQUAL(0, s_pend_pan);
    TEST_ASSERT_EQUAL(0, s_pend_wheel);
    s_pend_pan = -4;
    connect_event(42);
    TEST_ASSERT_EQUAL(0, s_pend_pan);
    advance_ms(15);
    scroll_input(0, 20, -20);
    TEST_ASSERT_EQUAL(-8, s_pend_pan);
    ble_on_target_switch(0, 1, NULL);
    TEST_ASSERT_EQUAL(0, s_pend_pan);
    TEST_ASSERT_EQUAL(0, s_pend_wheel);
    scroll_input(0, 7, 8);
    TEST_ASSERT_EQUAL(0, s_pend_pan);
    s_switching = true;
    scroll_input(0, 6, 7);
    TEST_ASSERT_EQUAL(0, s_pend_pan);
    TEST_ASSERT_EQUAL(2, mock_mbuf_from_flat_calls);
    s_pend_pan = 5;
    TEST_ASSERT_TRUE(ble_stack_stop());
    TEST_ASSERT_EQUAL(0, s_pend_pan);
}

static void test_pan_tripwire_names_axis(void)
{
    diag_init(NULL, NULL);
    diag_set(true);
    check_wire_pan(-13, -24, 40);
    TEST_ASSERT_NOT_NULL(strstr(mock_last_log, "pan=-13"));
    diag_set(false);
}

int main(void)
{
    UNITY_BEGIN();
    RUN_TEST(test_wire_pan_diagonal_coalescing_and_pointer);
    RUN_TEST(test_pan_bank_caps_both_signs_independently);
    RUN_TEST(test_failed_scroll_retries_both_axes_once_with_buttons);
    RUN_TEST(test_button_edges_during_pan_and_release_backoff);
    RUN_TEST(test_scroll_link_lifetime);
    RUN_TEST(test_pan_tripwire_names_axis);
    RUN_TEST(test_mouse_map_ends_with_relative_consumer_ac_pan);
    RUN_TEST(test_wheel_tripwire_only_logs_out_of_bounds_with_diagnostics);
    RUN_TEST(test_y_only_then_idle_is_not_a_release);
    RUN_TEST(test_switch_after_gap_entry_blocks_side_effects);
    RUN_TEST(test_registration_filters_report_references);
    RUN_TEST(test_resource_creation_failures_stop_before_ble);
    RUN_TEST(test_startup_failures_request_restart);
    RUN_TEST(test_switch_step_failures_request_restart);
    RUN_TEST(test_already_stopped_and_disconnect_timeout_are_tolerated);
    RUN_TEST(test_hidd_events_and_restart_advertising);
    RUN_TEST(test_gap_failures_and_stale_events_preserve_current_link);
    RUN_TEST(test_lock_contention_and_quiescence_drop_input);
    RUN_TEST(test_timer_without_link_and_zero_button_release);
    RUN_TEST(test_forget_disconnected_skips_termination);
    RUN_TEST(test_ready_subscription);

    /* Keyboard send paths */
    RUN_TEST(test_send_keyboard_not_connected_returns_0);
    RUN_TEST(test_send_keyboard_no_val_handle_returns_0);
    RUN_TEST(test_send_keyboard_dropped_while_disconnected_warns_rate_limited);
    RUN_TEST(test_send_keyboard_no_val_handle_does_not_warn);
    RUN_TEST(test_send_keyboard_mbuf_alloc_fails_returns_neg1);
    RUN_TEST(test_send_keyboard_notify_success_no_free);
    RUN_TEST(test_send_keyboard_notify_fails_does_not_free_mbuf);
    RUN_TEST(test_send_keyboard_notify_error_code_does_not_free_mbuf);

    /* Mouse send paths */
    RUN_TEST(test_send_mouse_not_connected_returns_0);
    RUN_TEST(test_send_mouse_no_val_handle_returns_0);
    RUN_TEST(test_mouse_wire_report_is_5_bytes);
    RUN_TEST(test_send_mouse_first_move_transmits);
    RUN_TEST(test_send_mouse_within_interval_accumulates_instead_of_sending);
    RUN_TEST(test_send_mouse_next_interval_sends_combined_delta);
    RUN_TEST(test_send_mouse_clamps_to_wire_range_and_keeps_remainder);
    RUN_TEST(test_send_mouse_remainder_drains_on_timer_without_new_input);
    RUN_TEST(test_send_mouse_alloc_failure_defers_motion_instead_of_dropping);
    RUN_TEST(test_send_mouse_notify_failure_does_not_free_mbuf_and_keeps_motion);
    RUN_TEST(test_mouse_alloc_failure_backs_off_one_interval);
    RUN_TEST(test_mouse_notify_failure_backs_off_one_interval);
    RUN_TEST(test_mouse_failure_backoff_also_holds_a_pending_click);
    RUN_TEST(test_mouse_success_clears_the_backoff);
    RUN_TEST(test_mouse_failure_warning_is_rate_limited);
    RUN_TEST(test_send_mouse_button_change_bypasses_rate_gate);
    RUN_TEST(test_send_mouse_banked_motion_is_bounded);
    RUN_TEST(test_send_mouse_not_connected_does_not_bank_motion);
    RUN_TEST(test_send_mouse_lock_is_released);

    RUN_TEST(test_wheel_sends_scroll_immediately);
    RUN_TEST(test_wheel_within_interval_combines_up_to_the_cap);
    RUN_TEST(test_wheel_never_exceeds_the_per_packet_cap);
    RUN_TEST(test_wheel_remainder_beyond_the_cap_is_kept_not_dropped);
    RUN_TEST(test_wheel_bank_is_bounded_so_a_stall_cannot_become_a_jump);
    RUN_TEST(test_pointer_still_coalesces);

    /* Port wiring */
    RUN_TEST(test_create_returns_valid_port);
    RUN_TEST(test_create_makes_the_mouse_lock_before_starting_the_host);
    RUN_TEST(test_send_keyboard_ignores_target_parameter);

    /* Forget this target */
    RUN_TEST(test_forget_wipes_only_the_booted_slot);
    RUN_TEST(test_disconnect_caused_by_forget_does_not_readvertise);
    RUN_TEST(test_ordinary_disconnect_still_readvertises);
    RUN_TEST(test_encryption_during_forget_does_not_save_old_keys);

    RUN_TEST(test_usb_callback_only_queues_latest_slot);
    RUN_TEST(test_requests_during_disconnect_switch_again_to_latest);
    RUN_TEST(test_host_stop_failure_reboots);
    RUN_TEST(test_host_timeout_reboots);
    RUN_TEST(test_enable_failure_reboots);
    RUN_TEST(test_switch_quiesces_reports);
    /* Target switch */
    RUN_TEST(test_switch_stops_advertising_before_saving);
    RUN_TEST(test_disconnect_caused_by_switch_does_not_readvertise);
    RUN_TEST(test_encryption_during_switch_does_not_save_again);
    RUN_TEST(test_switch_retries_a_failed_save_once);
    RUN_TEST(test_switch_does_not_loop_on_a_save_that_keeps_failing);
    RUN_TEST(test_switch_away_from_protected_slot);
    RUN_TEST(test_runtime_advertising_errors_keep_usb_alive);
    RUN_TEST(test_switch_fail_hid_stop_reboots);
    RUN_TEST(test_switch_fail_bt_off_reboots);
    RUN_TEST(test_switch_fail_bt_init_reboots);
    RUN_TEST(test_switch_fail_mac_reboots);
    RUN_TEST(test_switch_mock_fields_rc_reboots);
    RUN_TEST(test_switch_mock_adv_rc_reboots);

    RUN_TEST(test_advertising_registers_the_connection_callback);
    RUN_TEST(test_repeat_pairing_deletes_old_bond_and_retries);
    RUN_TEST(test_repeat_pairing_ignores_when_old_bond_survives);
    RUN_TEST(test_connection_callback_leaves_other_events_at_defaults);
    RUN_TEST(test_pnp_id_is_seven_bytes_with_terminator);
    RUN_TEST(test_pnp_id_with_a_zero_byte_is_refused);

    /* Advertising recovery + GAP state under the mouse lock */
    RUN_TEST(test_adv_complete_while_idle_restarts_advertising);
    RUN_TEST(test_adv_complete_listener_does_not_also_restart);
    RUN_TEST(test_adv_complete_while_rebooting_stays_quiet);
    RUN_TEST(test_adv_complete_while_connected_does_not_advertise);
    RUN_TEST(test_encrypted_connect_skips_security_request);
    RUN_TEST(test_unencrypted_connect_requests_security);
    RUN_TEST(test_security_timeout_preserves_encrypted_link);
    RUN_TEST(test_security_timeout_terminates_unencrypted_link);
    RUN_TEST(test_security_timeout_terminates_when_lookup_fails);
    RUN_TEST(test_other_encryption_error_terminates_encrypted_link);
    RUN_TEST(test_connect_whose_link_is_gone_restarts_advertising);
    RUN_TEST(test_connect_whose_link_is_gone_during_reboot_stays_quiet);
    RUN_TEST(test_connect_adopts_link_and_interval_under_the_lock);
    RUN_TEST(test_conn_update_and_disconnect_take_the_lock);

    return UNITY_END();
}
