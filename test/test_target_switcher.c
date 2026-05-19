/*
 * test_target_switcher.c -- Unity tests for target switcher module.
 *
 * Tests cover: combo detection, combo consumption, target tracking,
 * non-combo passthrough, and edge cases.
 */
#include "unity.h"
#include "core/hid_event.h"
#include "core/target_switcher.h"
#include "ports/hid_output_port.h"
#include "ports/hid_input_port.h"
#include <string.h>

/* ---- Unity required hooks ---- */

void setUp(void) { }
void tearDown(void) { }

/* ---- Test helpers ---- */

/* Build a keyboard report with given modifier and up to 6 keys */
static hid_keyboard_report_t make_report(uint8_t modifiers, uint8_t k0,
                                          uint8_t k1, uint8_t k2,
                                          uint8_t k3, uint8_t k4,
                                          uint8_t k5)
{
    hid_keyboard_report_t r;
    memset(&r, 0, sizeof(r));
    r.modifiers = modifiers;
    r.keys[0] = k0;
    r.keys[1] = k1;
    r.keys[2] = k2;
    r.keys[3] = k3;
    r.keys[4] = k4;
    r.keys[5] = k5;
    return r;
}

/* Shorthand for a report with one key */
static hid_keyboard_report_t make_report_1(uint8_t modifiers, uint8_t key)
{
    return make_report(modifiers, key, 0, 0, 0, 0, 0);
}

/* Callback tracking for switch notifications */
typedef struct {
    int    call_count;
    uint8_t last_old;
    uint8_t last_new;
} switch_record_t;

static void record_switch(uint8_t old_target, uint8_t new_target, void *ctx)
{
    switch_record_t *rec = (switch_record_t *)ctx;
    rec->call_count++;
    rec->last_old = old_target;
    rec->last_new = new_target;
}

/* ---- DW-1.1: Report struct sizes ---- */

void test_DW_1_1_keyboard_report_is_8_bytes(void)
{
    TEST_ASSERT_EQUAL(8, sizeof(hid_keyboard_report_t));
}

void test_DW_1_1_mouse_report_is_4_bytes(void)
{
    TEST_ASSERT_EQUAL(4, sizeof(hid_mouse_report_t));
}

void test_DW_1_1_modifier_bit_layout(void)
{
    /* Right Alt is bit 6 = mask 0x40 per USB HID spec */
    TEST_ASSERT_EQUAL_HEX8(0x40, HID_MOD_RIGHT_ALT);
    /* F1 through F4 usage codes */
    TEST_ASSERT_EQUAL_HEX8(0x3A, HID_KEY_F1);
    TEST_ASSERT_EQUAL_HEX8(0x3B, HID_KEY_F2);
    TEST_ASSERT_EQUAL_HEX8(0x3C, HID_KEY_F3);
    TEST_ASSERT_EQUAL_HEX8(0x3D, HID_KEY_F4);
}

/* ---- DW-1.2: Port struct functionality ---- */

static int mock_send_keyboard(uint8_t target,
                               const hid_keyboard_report_t *report,
                               void *ctx)
{
    (void)target;
    (void)report;
    int *call_count = (int *)ctx;
    (*call_count)++;
    return 0;
}

static int mock_send_mouse(uint8_t target,
                            const hid_mouse_report_t *report,
                            void *ctx)
{
    (void)target;
    (void)report;
    int *call_count = (int *)ctx;
    (*call_count)++;
    return 0;
}

void test_DW_1_2_output_port_struct_callable(void)
{
    int kb_calls = 0;
    int mouse_calls = 0;
    hid_output_port_t port = {
        .send_keyboard = mock_send_keyboard,
        .send_mouse    = mock_send_mouse,
        .ctx           = NULL,
    };

    hid_keyboard_report_t kb = {0};
    hid_mouse_report_t ms = {0};

    port.ctx = &kb_calls;
    TEST_ASSERT_EQUAL(0, port.send_keyboard(0, &kb, port.ctx));
    TEST_ASSERT_EQUAL(1, kb_calls);

    port.ctx = &mouse_calls;
    TEST_ASSERT_EQUAL(0, port.send_mouse(0, &ms, port.ctx));
    TEST_ASSERT_EQUAL(1, mouse_calls);
}

static int mock_input_start(void *ctx)
{
    int *started = (int *)ctx;
    *started = 1;
    return 0;
}

static int mock_input_stop(void *ctx)
{
    int *started = (int *)ctx;
    *started = 0;
    return 0;
}

void test_DW_1_2_input_port_struct_callable(void)
{
    int started = 0;
    hid_input_port_t port = {
        .start = mock_input_start,
        .stop  = mock_input_stop,
        .ctx   = &started,
    };

    TEST_ASSERT_EQUAL(0, port.start(port.ctx));
    TEST_ASSERT_EQUAL(1, started);
    TEST_ASSERT_EQUAL(0, port.stop(port.ctx));
    TEST_ASSERT_EQUAL(0, started);
}

/* ---- DW-1.3: Combo detection and target switching ---- */

void test_DW_1_3_ralt_f1_switches_to_target_0(void)
{
    switch_record_t rec = {0};
    target_switcher_init(record_switch, &rec);

    /* First switch to target 1 so we can verify switching to 0 */
    hid_keyboard_report_t r = make_report_1(HID_MOD_RIGHT_ALT, HID_KEY_F2);
    target_switcher_check_and_consume(&r);
    TEST_ASSERT_EQUAL(1, target_switcher_get_active());

    /* Now switch to target 0 */
    r = make_report_1(HID_MOD_RIGHT_ALT, HID_KEY_F1);
    bool consumed = target_switcher_check_and_consume(&r);
    TEST_ASSERT_TRUE(consumed);
    TEST_ASSERT_EQUAL(0, target_switcher_get_active());
}

void test_DW_1_3_ralt_f2_switches_to_target_1(void)
{
    target_switcher_init(NULL, NULL);
    hid_keyboard_report_t r = make_report_1(HID_MOD_RIGHT_ALT, HID_KEY_F2);
    bool consumed = target_switcher_check_and_consume(&r);
    TEST_ASSERT_TRUE(consumed);
    TEST_ASSERT_EQUAL(1, target_switcher_get_active());
}

void test_DW_1_3_ralt_f3_switches_to_target_2(void)
{
    target_switcher_init(NULL, NULL);
    hid_keyboard_report_t r = make_report_1(HID_MOD_RIGHT_ALT, HID_KEY_F3);
    bool consumed = target_switcher_check_and_consume(&r);
    TEST_ASSERT_TRUE(consumed);
    TEST_ASSERT_EQUAL(2, target_switcher_get_active());
}

void test_DW_1_3_ralt_f4_switches_to_target_3(void)
{
    target_switcher_init(NULL, NULL);
    hid_keyboard_report_t r = make_report_1(HID_MOD_RIGHT_ALT, HID_KEY_F4);
    bool consumed = target_switcher_check_and_consume(&r);
    TEST_ASSERT_TRUE(consumed);
    TEST_ASSERT_EQUAL(3, target_switcher_get_active());
}

void test_DW_1_3_combo_consumed_returns_true(void)
{
    target_switcher_init(NULL, NULL);
    hid_keyboard_report_t r = make_report_1(HID_MOD_RIGHT_ALT, HID_KEY_F1);
    TEST_ASSERT_TRUE(target_switcher_check_and_consume(&r));
}

/* ---- DW-1.4: Non-combo passthrough ---- */

void test_DW_1_4_no_ralt_forwards(void)
{
    target_switcher_init(NULL, NULL);
    /* Regular 'A' key (0x04), no modifiers */
    hid_keyboard_report_t r = make_report_1(0x00, 0x04);
    TEST_ASSERT_FALSE(target_switcher_check_and_consume(&r));
}

void test_DW_1_4_ralt_without_fkey_forwards(void)
{
    target_switcher_init(NULL, NULL);
    /* Right Alt + 'A' key -- not a combo, should forward */
    hid_keyboard_report_t r = make_report_1(HID_MOD_RIGHT_ALT, 0x04);
    TEST_ASSERT_FALSE(target_switcher_check_and_consume(&r));
}

void test_DW_1_4_ralt_with_non_fkey_forwards(void)
{
    target_switcher_init(NULL, NULL);
    /* Right Alt + F5 (0x3E) -- outside F1-F4 range */
    hid_keyboard_report_t r = make_report_1(HID_MOD_RIGHT_ALT, 0x3E);
    TEST_ASSERT_FALSE(target_switcher_check_and_consume(&r));
}

void test_DW_1_4_left_alt_f1_forwards(void)
{
    target_switcher_init(NULL, NULL);
    /* Left Alt + F1 -- NOT a switch combo (only Right Alt triggers) */
    hid_keyboard_report_t r = make_report_1(HID_MOD_LEFT_ALT, HID_KEY_F1);
    TEST_ASSERT_FALSE(target_switcher_check_and_consume(&r));
}

/* ---- DW-1.5: Edge cases ---- */

void test_DW_1_5_multiple_keys_with_combo(void)
{
    target_switcher_init(NULL, NULL);
    /* RAlt + F2 + some other key -- F2 should still trigger switch */
    hid_keyboard_report_t r = make_report(HID_MOD_RIGHT_ALT,
                                           0x04, HID_KEY_F2, 0, 0, 0, 0);
    TEST_ASSERT_TRUE(target_switcher_check_and_consume(&r));
    TEST_ASSERT_EQUAL(1, target_switcher_get_active());
}

void test_DW_1_5_ralt_release_after_combo(void)
{
    target_switcher_init(NULL, NULL);
    /* Do a combo: RAlt+F2 */
    hid_keyboard_report_t r = make_report_1(HID_MOD_RIGHT_ALT, HID_KEY_F2);
    target_switcher_check_and_consume(&r);
    TEST_ASSERT_EQUAL(1, target_switcher_get_active());

    /* Release all keys (empty report) -- should forward, not consume */
    hid_keyboard_report_t empty = {0};
    TEST_ASSERT_FALSE(target_switcher_check_and_consume(&empty));
    /* Target should remain at 1 */
    TEST_ASSERT_EQUAL(1, target_switcher_get_active());
}

void test_DW_1_5_initial_target_is_zero(void)
{
    target_switcher_init(NULL, NULL);
    TEST_ASSERT_EQUAL(0, target_switcher_get_active());
}

void test_DW_1_5_switch_to_same_target(void)
{
    switch_record_t rec = {0};
    target_switcher_init(record_switch, &rec);

    /* Switch to target 0 (already active) -- should consume but NOT callback */
    hid_keyboard_report_t r = make_report_1(HID_MOD_RIGHT_ALT, HID_KEY_F1);
    bool consumed = target_switcher_check_and_consume(&r);
    TEST_ASSERT_TRUE(consumed);
    TEST_ASSERT_EQUAL(0, target_switcher_get_active());
    TEST_ASSERT_EQUAL(0, rec.call_count);  /* No callback -- same target */
}

void test_DW_1_5_empty_report_forwards(void)
{
    target_switcher_init(NULL, NULL);
    hid_keyboard_report_t r = {0};
    TEST_ASSERT_FALSE(target_switcher_check_and_consume(&r));
}

void test_DW_1_5_callback_receives_correct_targets(void)
{
    switch_record_t rec = {0};
    target_switcher_init(record_switch, &rec);

    /* Switch from 0 to 2 */
    hid_keyboard_report_t r = make_report_1(HID_MOD_RIGHT_ALT, HID_KEY_F3);
    target_switcher_check_and_consume(&r);
    TEST_ASSERT_EQUAL(1, rec.call_count);
    TEST_ASSERT_EQUAL(0, rec.last_old);
    TEST_ASSERT_EQUAL(2, rec.last_new);

    /* Switch from 2 to 1 */
    r = make_report_1(HID_MOD_RIGHT_ALT, HID_KEY_F2);
    target_switcher_check_and_consume(&r);
    TEST_ASSERT_EQUAL(2, rec.call_count);
    TEST_ASSERT_EQUAL(2, rec.last_old);
    TEST_ASSERT_EQUAL(1, rec.last_new);
}

void test_DW_1_5_ralt_plus_other_modifiers_with_fkey(void)
{
    target_switcher_init(NULL, NULL);
    /* RAlt + LShift + F2 -- RAlt is set, so combo should trigger */
    hid_keyboard_report_t r = make_report_1(
        HID_MOD_RIGHT_ALT | HID_MOD_LEFT_SHIFT, HID_KEY_F2);
    TEST_ASSERT_TRUE(target_switcher_check_and_consume(&r));
    TEST_ASSERT_EQUAL(1, target_switcher_get_active());
}

void test_DW_1_5_fkey_in_later_slot(void)
{
    target_switcher_init(NULL, NULL);
    /* RAlt held, F3 in key slot 5 (last slot) */
    hid_keyboard_report_t r = make_report(HID_MOD_RIGHT_ALT,
                                           0, 0, 0, 0, 0, HID_KEY_F3);
    TEST_ASSERT_TRUE(target_switcher_check_and_consume(&r));
    TEST_ASSERT_EQUAL(2, target_switcher_get_active());
}

void test_DW_1_5_null_callback_no_crash(void)
{
    /* Init with NULL callback -- should not crash on switch */
    target_switcher_init(NULL, NULL);
    hid_keyboard_report_t r = make_report_1(HID_MOD_RIGHT_ALT, HID_KEY_F2);
    bool consumed = target_switcher_check_and_consume(&r);
    TEST_ASSERT_TRUE(consumed);
    TEST_ASSERT_EQUAL(1, target_switcher_get_active());
}

/* ---- Test runner ---- */

int main(void)
{
    UNITY_BEGIN();

    /* DW-1.1: Report struct sizes */
    RUN_TEST(test_DW_1_1_keyboard_report_is_8_bytes);
    RUN_TEST(test_DW_1_1_mouse_report_is_4_bytes);
    RUN_TEST(test_DW_1_1_modifier_bit_layout);

    /* DW-1.2: Port struct functionality */
    RUN_TEST(test_DW_1_2_output_port_struct_callable);
    RUN_TEST(test_DW_1_2_input_port_struct_callable);

    /* DW-1.3: Combo detection */
    RUN_TEST(test_DW_1_3_ralt_f1_switches_to_target_0);
    RUN_TEST(test_DW_1_3_ralt_f2_switches_to_target_1);
    RUN_TEST(test_DW_1_3_ralt_f3_switches_to_target_2);
    RUN_TEST(test_DW_1_3_ralt_f4_switches_to_target_3);
    RUN_TEST(test_DW_1_3_combo_consumed_returns_true);

    /* DW-1.4: Non-combo passthrough */
    RUN_TEST(test_DW_1_4_no_ralt_forwards);
    RUN_TEST(test_DW_1_4_ralt_without_fkey_forwards);
    RUN_TEST(test_DW_1_4_ralt_with_non_fkey_forwards);
    RUN_TEST(test_DW_1_4_left_alt_f1_forwards);

    /* DW-1.5: Edge cases */
    RUN_TEST(test_DW_1_5_multiple_keys_with_combo);
    RUN_TEST(test_DW_1_5_ralt_release_after_combo);
    RUN_TEST(test_DW_1_5_initial_target_is_zero);
    RUN_TEST(test_DW_1_5_switch_to_same_target);
    RUN_TEST(test_DW_1_5_empty_report_forwards);
    RUN_TEST(test_DW_1_5_callback_receives_correct_targets);
    RUN_TEST(test_DW_1_5_ralt_plus_other_modifiers_with_fkey);
    RUN_TEST(test_DW_1_5_fkey_in_later_slot);
    RUN_TEST(test_DW_1_5_null_callback_no_crash);

    return UNITY_END();
}
