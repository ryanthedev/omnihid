/*
 * test_hid_bridge.c -- Unity tests for hid_bridge module.
 *
 * Tests cover: output port forwarding, combo consumption via target switcher,
 * zero-report sent to old target on switch, mouse passthrough.
 *
 * Mock strategy: fill hid_output_port_t with functions that record their
 * call arguments. Assert on recorded values.
 */
#include "unity.h"
#include "core/hid_event.h"
#include "core/hid_bridge.h"
#include <string.h>

/* ---- Unity required hooks ---- */

void setUp(void) { }
void tearDown(void) { }

/* ---- Mock output port ---- */

/*
 * Records all calls made through a mock output port.
 * keyboard_calls / mouse_calls: total invocations
 * last_kb_target / last_mouse_target: target index on most recent call
 * last_kb_report / last_mouse_report: copy of report on most recent call
 */
typedef struct {
    int       keyboard_calls;
    int       mouse_calls;
    uint8_t   last_kb_target;
    uint8_t   last_mouse_target;
    hid_keyboard_report_t last_kb_report;
    hid_mouse_report_t    last_mouse_report;
} mock_output_t;

static int mock_send_keyboard(uint8_t target,
                               const hid_keyboard_report_t *report,
                               void *ctx)
{
    mock_output_t *m = (mock_output_t *)ctx;
    m->keyboard_calls++;
    m->last_kb_target = target;
    m->last_kb_report = *report;
    return 0;
}

static int mock_send_mouse(uint8_t target,
                            const hid_mouse_report_t *report,
                            void *ctx)
{
    mock_output_t *m = (mock_output_t *)ctx;
    m->mouse_calls++;
    m->last_mouse_target = target;
    m->last_mouse_report = *report;
    return 0;
}

/* Build a mock output port wired to the given recorder */
static hid_output_port_t make_port(mock_output_t *m)
{
    memset(m, 0, sizeof(*m));
    hid_output_port_t port = {
        .send_keyboard = mock_send_keyboard,
        .send_mouse    = mock_send_mouse,
        .ctx           = m,
    };
    return port;
}

/* Build a keyboard report with one key and given modifier */
static hid_keyboard_report_t make_kb(uint8_t modifiers, uint8_t key)
{
    hid_keyboard_report_t r;
    memset(&r, 0, sizeof(r));
    r.modifiers = modifiers;
    r.keys[0] = key;
    return r;
}

/* Build a mouse report with given fields */
static hid_mouse_report_t make_mouse(uint8_t buttons, int8_t x, int8_t y)
{
    hid_mouse_report_t r;
    r.buttons = buttons;
    r.x = x;
    r.y = y;
    r.wheel = 0;
    return r;
}

/* ---- DW-2.1: init accepts output port pointer ---- */

void test_DW_2_1_init_accepts_output_port(void)
{
    mock_output_t m;
    hid_output_port_t port = make_port(&m);
    /* Must not crash; bridge should accept the pointer */
    hid_bridge_init(&port, 0);
    /* After init, no sends have been made */
    TEST_ASSERT_EQUAL(0, m.keyboard_calls);
    TEST_ASSERT_EQUAL(0, m.mouse_calls);
}

void test_DW_2_1_init_null_port_does_not_crash(void)
{
    /* Defensive: passing NULL should not crash (bridge guards against NULL) */
    hid_bridge_init(NULL, 0);
    /* If we get here, no crash */
    TEST_PASS();
}

/* ---- DW-2.2: keyboard forwarded to active target ---- */

void test_DW_2_2_keyboard_forwarded_to_active_target(void)
{
    mock_output_t m;
    hid_output_port_t port = make_port(&m);
    hid_bridge_init(&port, 0);

    /* Active target starts at 0 after init */
    hid_keyboard_report_t report = make_kb(0x00, 0x04); /* 'A', no modifier */
    hid_bridge_on_keyboard(&report);

    TEST_ASSERT_EQUAL(1, m.keyboard_calls);
    TEST_ASSERT_EQUAL(0, m.last_kb_target);
}

void test_DW_2_2_keyboard_uses_active_target_index(void)
{
    mock_output_t m;
    hid_output_port_t port = make_port(&m);
    hid_bridge_init(&port, 0);

    /* Switch to target 2 via RAlt+F3 */
    hid_keyboard_report_t combo = make_kb(HID_MOD_LEFT_ALT, HID_KEY_3);
    hid_bridge_on_keyboard(&combo);

    /* Now send a normal report -- should go to target 2 */
    hid_keyboard_report_t report = make_kb(0x00, 0x04);
    hid_bridge_on_keyboard(&report);

    /* Last keyboard call after combo should be to target 2 */
    TEST_ASSERT_EQUAL(2, m.last_kb_target);
}

void test_DW_2_2_report_content_forwarded_unchanged(void)
{
    mock_output_t m;
    hid_output_port_t port = make_port(&m);
    hid_bridge_init(&port, 0);

    hid_keyboard_report_t report;
    memset(&report, 0, sizeof(report));
    report.modifiers = 0x02; /* Left Shift */
    report.keys[0]   = 0x04; /* 'A' */
    report.keys[1]   = 0x05; /* 'B' */

    hid_bridge_on_keyboard(&report);

    TEST_ASSERT_EQUAL_UINT8(0x02, m.last_kb_report.modifiers);
    TEST_ASSERT_EQUAL_UINT8(0x04, m.last_kb_report.keys[0]);
    TEST_ASSERT_EQUAL_UINT8(0x05, m.last_kb_report.keys[1]);
}

/* ---- DW-2.3: combos consumed, non-combos forwarded ---- */

void test_DW_2_3_combo_not_forwarded(void)
{
    mock_output_t m;
    hid_output_port_t port = make_port(&m);
    hid_bridge_init(&port, 0);

    /* RAlt+F2 is a switch combo -- must not be forwarded as a keyboard report */
    hid_keyboard_report_t combo = make_kb(HID_MOD_LEFT_ALT, HID_KEY_2);
    hid_bridge_on_keyboard(&combo);

    /*
     * The only keyboard call allowed here is the zero-report to old target
     * (sent by the switch callback). That zero-report goes to target 0 (old).
     * No call should forward the combo itself to any target.
     * We verify by checking that the combo content was NOT forwarded:
     * the last_kb_report (if any) should be the zero report, not the combo.
     */
    if (m.keyboard_calls > 0) {
        /* Any call made must be the zero-report to old target, not the combo */
        TEST_ASSERT_EQUAL_UINT8(0x00, m.last_kb_report.modifiers);
        TEST_ASSERT_EQUAL_UINT8(0x00, m.last_kb_report.keys[0]);
    }
    /* Active target should have switched to 1 */
    /* (Verified via subsequent forwarding test) */
}

void test_DW_2_3_non_combo_forwarded(void)
{
    mock_output_t m;
    hid_output_port_t port = make_port(&m);
    hid_bridge_init(&port, 0);

    /* RAlt + 'A' (0x04) -- not a combo, must forward */
    hid_keyboard_report_t report = make_kb(HID_MOD_LEFT_ALT, 0x04);
    hid_bridge_on_keyboard(&report);

    TEST_ASSERT_EQUAL(1, m.keyboard_calls);
    TEST_ASSERT_EQUAL_UINT8(HID_MOD_LEFT_ALT, m.last_kb_report.modifiers);
    TEST_ASSERT_EQUAL_UINT8(0x04, m.last_kb_report.keys[0]);
}

void test_DW_2_3_non_switch_key_not_consumed(void)
{
    mock_output_t m;
    hid_output_port_t port = make_port(&m);
    hid_bridge_init(&port, 0);

    /* LAlt + key outside 1-4 range -- not a combo, must forward */
    hid_keyboard_report_t report = make_kb(HID_MOD_LEFT_ALT, 0x05);
    hid_bridge_on_keyboard(&report);

    TEST_ASSERT_EQUAL(1, m.keyboard_calls);
    TEST_ASSERT_EQUAL_UINT8(HID_MOD_LEFT_ALT, m.last_kb_report.modifiers);
    TEST_ASSERT_EQUAL_UINT8(0x05, m.last_kb_report.keys[0]);
}

/* ---- DW-2.4: switch sends zero-report to old target ---- */

void test_DW_2_4_switch_sends_zero_keyboard_to_old_target(void)
{
    mock_output_t m;
    hid_output_port_t port = make_port(&m);
    hid_bridge_init(&port, 0);

    /* Switch from target 0 to target 1 */
    hid_keyboard_report_t combo = make_kb(HID_MOD_LEFT_ALT, HID_KEY_2);
    hid_bridge_on_keyboard(&combo);

    /* Bridge must have sent a zero keyboard report to target 0 */
    TEST_ASSERT_GREATER_THAN(0, m.keyboard_calls);

    /* Find if any call was a zero report to target 0 */
    /* Since last_kb_target records the MOST RECENT keyboard call target,
     * and the zero-report is the ONLY keyboard call (combo not forwarded),
     * last_kb_target should be 0 and last_kb_report all zeros. */
    TEST_ASSERT_EQUAL_UINT8(0, m.last_kb_target);
    TEST_ASSERT_EQUAL_UINT8(0x00, m.last_kb_report.modifiers);
    TEST_ASSERT_EQUAL_UINT8(0x00, m.last_kb_report.keys[0]);
}

void test_DW_2_4_switch_sends_zero_mouse_to_old_target(void)
{
    mock_output_t m;
    hid_output_port_t port = make_port(&m);
    hid_bridge_init(&port, 0);

    /* Switch from target 0 to target 1 */
    hid_keyboard_report_t combo = make_kb(HID_MOD_LEFT_ALT, HID_KEY_2);
    hid_bridge_on_keyboard(&combo);

    /* Bridge must have sent a zero mouse report to target 0 */
    TEST_ASSERT_GREATER_THAN(0, m.mouse_calls);
    TEST_ASSERT_EQUAL_UINT8(0, m.last_mouse_target);
    TEST_ASSERT_EQUAL_UINT8(0x00, m.last_mouse_report.buttons);
    TEST_ASSERT_EQUAL_INT8(0, m.last_mouse_report.x);
    TEST_ASSERT_EQUAL_INT8(0, m.last_mouse_report.y);
}

void test_DW_2_4_zero_report_sent_before_forwarding_to_new_target(void)
{
    mock_output_t m;
    hid_output_port_t port = make_port(&m);
    hid_bridge_init(&port, 0);

    /* Switch from 0 to 2 */
    hid_keyboard_report_t combo = make_kb(HID_MOD_LEFT_ALT, HID_KEY_3);
    hid_bridge_on_keyboard(&combo);

    /* After the switch, send a normal report -- goes to new target 2 */
    hid_keyboard_report_t report = make_kb(0x00, 0x04);
    hid_bridge_on_keyboard(&report);

    /* The last keyboard call should now be to target 2 (the normal report) */
    TEST_ASSERT_EQUAL_UINT8(2, m.last_kb_target);
    TEST_ASSERT_EQUAL_UINT8(0x04, m.last_kb_report.keys[0]);
}

void test_DW_2_4_same_target_switch_no_zero_report(void)
{
    mock_output_t m;
    hid_output_port_t port = make_port(&m);
    hid_bridge_init(&port, 0);

    /* Switch to target 0 (already active) -- no actual switch occurs */
    hid_keyboard_report_t combo = make_kb(HID_MOD_LEFT_ALT, HID_KEY_1);
    hid_bridge_on_keyboard(&combo);

    /* No zero-report should be sent (callback only fires on actual change) */
    TEST_ASSERT_EQUAL(0, m.keyboard_calls);
    TEST_ASSERT_EQUAL(0, m.mouse_calls);
}

/* ---- DW-2.5: mouse always forwarded, no interception ---- */

void test_DW_2_5_mouse_forwarded_to_active_target(void)
{
    mock_output_t m;
    hid_output_port_t port = make_port(&m);
    hid_bridge_init(&port, 0);

    hid_mouse_report_t report = make_mouse(0x01, 10, -5);
    hid_bridge_on_mouse(&report);

    TEST_ASSERT_EQUAL(1, m.mouse_calls);
    TEST_ASSERT_EQUAL_UINT8(0, m.last_mouse_target); /* active target is 0 */
    TEST_ASSERT_EQUAL_UINT8(0x01, m.last_mouse_report.buttons);
    TEST_ASSERT_EQUAL_INT8(10,  m.last_mouse_report.x);
    TEST_ASSERT_EQUAL_INT8(-5,  m.last_mouse_report.y);
}

void test_DW_2_5_mouse_forwarded_after_target_switch(void)
{
    mock_output_t m;
    hid_output_port_t port = make_port(&m);
    hid_bridge_init(&port, 0);

    /* Switch to target 3 */
    hid_keyboard_report_t combo = make_kb(HID_MOD_LEFT_ALT, HID_KEY_4);
    hid_bridge_on_keyboard(&combo);

    /* Reset call counts after switch to isolate mouse test */
    m.mouse_calls = 0;

    hid_mouse_report_t report = make_mouse(0x00, 5, 5);
    hid_bridge_on_mouse(&report);

    TEST_ASSERT_EQUAL(1, m.mouse_calls);
    TEST_ASSERT_EQUAL_UINT8(3, m.last_mouse_target); /* active is now 3 */
}

void test_DW_2_5_mouse_content_forwarded_unchanged(void)
{
    mock_output_t m;
    hid_output_port_t port = make_port(&m);
    hid_bridge_init(&port, 0);

    hid_mouse_report_t report;
    report.buttons = 0x03;
    report.x       = 42;
    report.y       = -42;
    report.wheel   = 1;

    hid_bridge_on_mouse(&report);

    TEST_ASSERT_EQUAL_UINT8(0x03, m.last_mouse_report.buttons);
    TEST_ASSERT_EQUAL_INT8(42,   m.last_mouse_report.x);
    TEST_ASSERT_EQUAL_INT8(-42,  m.last_mouse_report.y);
    TEST_ASSERT_EQUAL_INT8(1,    m.last_mouse_report.wheel);
}

/* ---- DW-2.6: initial_target parameter ---- */

void test_DW_2_6_init_with_nonzero_initial_target(void)
{
    mock_output_t m;
    hid_output_port_t port = make_port(&m);
    hid_bridge_init(&port, 2);

    /* First keyboard report should go to target 2 */
    hid_keyboard_report_t report = make_kb(0x00, 0x04);
    hid_bridge_on_keyboard(&report);

    TEST_ASSERT_EQUAL(1, m.keyboard_calls);
    TEST_ASSERT_EQUAL(2, m.last_kb_target);
}

void test_DW_2_6_init_with_nonzero_mouse_goes_to_initial(void)
{
    mock_output_t m;
    hid_output_port_t port = make_port(&m);
    hid_bridge_init(&port, 3);

    hid_mouse_report_t report = make_mouse(0x01, 5, -5);
    hid_bridge_on_mouse(&report);

    TEST_ASSERT_EQUAL(1, m.mouse_calls);
    TEST_ASSERT_EQUAL(3, m.last_mouse_target);
}

/* ---- DW-2.7: NULL port drops events silently ---- */

void test_DW_2_7_keyboard_with_null_port_does_not_crash(void)
{
    hid_bridge_init(NULL, 0);

    hid_keyboard_report_t report = make_kb(0x00, 0x04);
    hid_bridge_on_keyboard(&report);
    /* If we get here, no crash */
    TEST_PASS();
}

void test_DW_2_7_mouse_with_null_port_does_not_crash(void)
{
    hid_bridge_init(NULL, 0);

    hid_mouse_report_t report = make_mouse(0x01, 5, 5);
    hid_bridge_on_mouse(&report);
    TEST_PASS();
}

void test_DW_2_7_combo_with_null_port_does_not_crash(void)
{
    hid_bridge_init(NULL, 0);

    /* LAlt+2 is a switch combo -- bridge_on_switch fires but s_output is NULL */
    hid_keyboard_report_t combo = make_kb(HID_MOD_LEFT_ALT, HID_KEY_2);
    hid_bridge_on_keyboard(&combo);
    TEST_PASS();
}

/* ---- DW-2.8: on_target_switch callback is invoked ---- */

typedef struct {
    int    call_count;
    uint8_t last_old;
    uint8_t last_new;
} switch_record_t;

static int mock_send_keyboard_noop(uint8_t target,
                                    const hid_keyboard_report_t *report,
                                    void *ctx)
{
    (void)target; (void)report; (void)ctx;
    return 0;
}

static int mock_send_mouse_noop(uint8_t target,
                                 const hid_mouse_report_t *report,
                                 void *ctx)
{
    (void)target; (void)report; (void)ctx;
    return 0;
}

static void mock_on_switch(uint8_t old_target, uint8_t new_target, void *ctx)
{
    switch_record_t *rec = (switch_record_t *)ctx;
    rec->call_count++;
    rec->last_old = old_target;
    rec->last_new = new_target;
}

void test_DW_2_8_switch_invokes_on_target_switch_callback(void)
{
    switch_record_t rec = {0};
    hid_output_port_t port = {
        .send_keyboard    = mock_send_keyboard_noop,
        .send_mouse       = mock_send_mouse_noop,
        .on_target_switch = mock_on_switch,
        .ctx              = &rec,
    };
    hid_bridge_init(&port, 0);

    /* Switch from 0 to 2 */
    hid_keyboard_report_t combo = make_kb(HID_MOD_LEFT_ALT, HID_KEY_3);
    hid_bridge_on_keyboard(&combo);

    TEST_ASSERT_EQUAL(1, rec.call_count);
    TEST_ASSERT_EQUAL(0, rec.last_old);
    TEST_ASSERT_EQUAL(2, rec.last_new);
}

void test_DW_2_8_null_on_target_switch_does_not_crash(void)
{
    mock_output_t m;
    hid_output_port_t port = make_port(&m);
    port.on_target_switch = NULL;
    hid_bridge_init(&port, 0);

    /* Switch should still work without crashing */
    hid_keyboard_report_t combo = make_kb(HID_MOD_LEFT_ALT, HID_KEY_2);
    hid_bridge_on_keyboard(&combo);
    TEST_PASS();
}

/* ---- Key remap: Right Ctrl becomes Right Alt (Option) ---- */

void test_remap_right_ctrl_sent_as_right_alt(void)
{
    mock_output_t m;
    hid_output_port_t port = make_port(&m);
    hid_bridge_init(&port, 0);

    hid_keyboard_report_t r = make_kb(HID_MOD_RIGHT_CTRL, 0x04);
    hid_bridge_on_keyboard(&r);

    TEST_ASSERT_EQUAL_UINT8(HID_MOD_RIGHT_ALT, m.last_kb_report.modifiers);
    TEST_ASSERT_EQUAL_UINT8(0x04, m.last_kb_report.keys[0]);
}

void test_remap_keeps_other_modifiers(void)
{
    mock_output_t m;
    hid_output_port_t port = make_port(&m);
    hid_bridge_init(&port, 0);

    hid_keyboard_report_t r = make_kb(HID_MOD_RIGHT_CTRL | HID_MOD_LEFT_SHIFT |
                                      HID_MOD_LEFT_CTRL, 0);
    hid_bridge_on_keyboard(&r);

    TEST_ASSERT_EQUAL_UINT8(HID_MOD_RIGHT_ALT | HID_MOD_LEFT_SHIFT |
                            HID_MOD_LEFT_CTRL, m.last_kb_report.modifiers);
}

void test_remap_right_ctrl_release_releases_alt(void)
{
    mock_output_t m;
    hid_output_port_t port = make_port(&m);
    hid_bridge_init(&port, 0);

    hid_keyboard_report_t down = make_kb(HID_MOD_RIGHT_CTRL, 0);
    hid_bridge_on_keyboard(&down);
    hid_keyboard_report_t up = make_kb(0, 0);
    hid_bridge_on_keyboard(&up);

    TEST_ASSERT_EQUAL_UINT8(0, m.last_kb_report.modifiers);
}

void test_remap_right_ctrl_does_not_trigger_switch(void)
{
    mock_output_t m;
    hid_output_port_t port = make_port(&m);
    hid_bridge_init(&port, 0);

    /* RCtrl+2 becomes RAlt+2: forwarded, not a target switch (LAlt only) */
    hid_keyboard_report_t r = make_kb(HID_MOD_RIGHT_CTRL, HID_KEY_2);
    hid_bridge_on_keyboard(&r);

    TEST_ASSERT_EQUAL(1, m.keyboard_calls);
    TEST_ASSERT_EQUAL_UINT8(0, m.last_kb_target);
    TEST_ASSERT_EQUAL_UINT8(HID_MOD_RIGHT_ALT, m.last_kb_report.modifiers);
}

/* ---- Test runner ---- */

int main(void)
{
    UNITY_BEGIN();

    /* DW-2.1: init */
    RUN_TEST(test_DW_2_1_init_accepts_output_port);
    RUN_TEST(test_DW_2_1_init_null_port_does_not_crash);

    /* DW-2.2: keyboard forwarding */
    RUN_TEST(test_DW_2_2_keyboard_forwarded_to_active_target);
    RUN_TEST(test_DW_2_2_keyboard_uses_active_target_index);
    RUN_TEST(test_DW_2_2_report_content_forwarded_unchanged);

    /* DW-2.3: combo consumption */
    RUN_TEST(test_DW_2_3_combo_not_forwarded);
    RUN_TEST(test_DW_2_3_non_combo_forwarded);
    RUN_TEST(test_DW_2_3_non_switch_key_not_consumed);

    /* DW-2.4: zero-report on switch */
    RUN_TEST(test_DW_2_4_switch_sends_zero_keyboard_to_old_target);
    RUN_TEST(test_DW_2_4_switch_sends_zero_mouse_to_old_target);
    RUN_TEST(test_DW_2_4_zero_report_sent_before_forwarding_to_new_target);
    RUN_TEST(test_DW_2_4_same_target_switch_no_zero_report);

    /* DW-2.5: mouse passthrough */
    RUN_TEST(test_DW_2_5_mouse_forwarded_to_active_target);
    RUN_TEST(test_DW_2_5_mouse_forwarded_after_target_switch);
    RUN_TEST(test_DW_2_5_mouse_content_forwarded_unchanged);

    /* DW-2.6: initial_target parameter */
    RUN_TEST(test_DW_2_6_init_with_nonzero_initial_target);
    RUN_TEST(test_DW_2_6_init_with_nonzero_mouse_goes_to_initial);

    /* DW-2.7: NULL port safety */
    RUN_TEST(test_DW_2_7_keyboard_with_null_port_does_not_crash);
    RUN_TEST(test_DW_2_7_mouse_with_null_port_does_not_crash);
    RUN_TEST(test_DW_2_7_combo_with_null_port_does_not_crash);

    /* DW-2.8: on_target_switch callback */
    RUN_TEST(test_DW_2_8_switch_invokes_on_target_switch_callback);
    RUN_TEST(test_DW_2_8_null_on_target_switch_does_not_crash);

    /* Key remap */
    RUN_TEST(test_remap_right_ctrl_sent_as_right_alt);
    RUN_TEST(test_remap_keeps_other_modifiers);
    RUN_TEST(test_remap_right_ctrl_release_releases_alt);
    RUN_TEST(test_remap_right_ctrl_does_not_trigger_switch);

    return UNITY_END();
}
