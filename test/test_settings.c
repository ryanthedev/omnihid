/*
 * test_settings.c -- Unity tests for mouse_settings and settings_mode.
 *
 * Covers the sensitivity dial (range, end stops, persistence callback) and the
 * modal keyboard layer (enter/exit, press-edge detection, key capture).
 */
#include "core/mouse_settings.h"
#include "core/settings_mode.h"
#include "core/diag.h"
#include "core/scroll_filter.h"
#include "unity.h"

#include <string.h>

/* ---- Save callback tracking ---- */
static int     saved_calls = 0;
static uint8_t saved_level = 0;

static void mock_save(uint8_t level, void *ctx)
{
    (void)ctx;
    saved_calls++;
    saved_level = level;
}

/* ---- Mode change callback tracking ---- */
static int  mode_change_calls = 0;
static bool mode_last_active  = false;

static void mock_mode_change(bool active, void *ctx)
{
    (void)ctx;
    mode_change_calls++;
    mode_last_active = active;
}

static int  diag_change_calls = 0;
static bool diag_last_enabled = false;

static void mock_diag_change(bool enabled, void *ctx)
{
    (void)ctx;
    diag_change_calls++;
    diag_last_enabled = enabled;
}

static int                   key_cb_calls = 0;
static hid_keyboard_report_t key_cb_last;

static void mock_key_cb(const hid_keyboard_report_t *r, void *ctx)
{
    (void)ctx;
    key_cb_calls++;
    key_cb_last = *r;
}

static int  forget_arm_calls     = 0;
static int  forget_confirm_calls = 0;

static void mock_forget_cb(bool confirmed, void *ctx)
{
    (void)ctx;
    if (confirmed) {
        forget_confirm_calls++;
    } else {
        forget_arm_calls++;
    }
}

void setUp(void)
{
    forget_arm_calls     = 0;
    forget_confirm_calls = 0;
    key_cb_calls = 0;
    memset(&key_cb_last, 0, sizeof(key_cb_last));
    diag_change_calls  = 0;
    diag_last_enabled  = false;
    diag_init(mock_diag_change, NULL);
    saved_calls = 0;
    saved_level = 0;
    mode_change_calls = 0;
    mode_last_active  = false;
    mouse_settings_init(MOUSE_SENS_DEFAULT, mock_save, NULL);
    settings_mode_init(mock_mode_change, NULL);
    settings_mode_set_key_cb(mock_key_cb, NULL);
    settings_mode_set_forget_cb(mock_forget_cb, NULL);
}

void tearDown(void) { }

/* ---- Helpers ---- */

static hid_keyboard_report_t kb(uint8_t mods, uint8_t k0)
{
    hid_keyboard_report_t r;
    memset(&r, 0, sizeof(r));
    r.modifiers = mods;
    r.keys[0]   = k0;
    return r;
}

/* Press then release a key, so the next press is a fresh edge. */
static void tap(uint8_t mods, uint8_t key)
{
    hid_keyboard_report_t down = kb(mods, key);
    hid_keyboard_report_t up   = kb(0, 0);
    settings_mode_check_and_consume(&down);
    settings_mode_check_and_consume(&up);
}

/* ==================================================================
 * MOUSE_SETTINGS
 * ================================================================== */

void test_init_uses_stored_level(void)
{
    mouse_settings_init(8, mock_save, NULL);
    TEST_ASSERT_EQUAL_UINT8(8, mouse_settings_get_level());
    TEST_ASSERT_EQUAL(0, saved_calls);   /* init must not write flash */
}

void test_init_falls_back_to_default_when_unset(void)
{
    mouse_settings_init(0, mock_save, NULL);   /* 0 = nothing stored */
    TEST_ASSERT_EQUAL_UINT8(MOUSE_SENS_DEFAULT, mouse_settings_get_level());
}

void test_init_falls_back_to_default_when_corrupt(void)
{
    mouse_settings_init(200, mock_save, NULL);
    TEST_ASSERT_EQUAL_UINT8(MOUSE_SENS_DEFAULT, mouse_settings_get_level());
}

void test_step_up_and_down(void)
{
    mouse_settings_step(+1);
    TEST_ASSERT_EQUAL_UINT8(MOUSE_SENS_DEFAULT + 1, mouse_settings_get_level());
    mouse_settings_step(-1);
    TEST_ASSERT_EQUAL_UINT8(MOUSE_SENS_DEFAULT, mouse_settings_get_level());
    TEST_ASSERT_EQUAL(2, saved_calls);
}

void test_step_holds_at_end_stops(void)
{
    for (int i = 0; i < 50; i++) {
        mouse_settings_step(+1);
    }
    TEST_ASSERT_EQUAL_UINT8(MOUSE_SENS_MAX, mouse_settings_get_level());

    for (int i = 0; i < 50; i++) {
        mouse_settings_step(-1);
    }
    TEST_ASSERT_EQUAL_UINT8(MOUSE_SENS_MIN, mouse_settings_get_level());
}

void test_no_save_when_value_unchanged(void)
{
    mouse_settings_set_level(MOUSE_SENS_MAX);
    int calls_after_first = saved_calls;

    mouse_settings_set_level(MOUSE_SENS_MAX);
    mouse_settings_step(+1);   /* already at the end stop */

    TEST_ASSERT_EQUAL(calls_after_first, saved_calls);
}

void test_reset_returns_to_default(void)
{
    mouse_settings_set_level(MOUSE_SENS_MAX);
    mouse_settings_reset();
    TEST_ASSERT_EQUAL_UINT8(MOUSE_SENS_DEFAULT, mouse_settings_get_level());
    TEST_ASSERT_EQUAL_UINT8(MOUSE_SENS_DEFAULT, saved_level);
}

void test_curve_slow_movement_uses_floor(void)
{
    mouse_settings_set_level(6 * MOUSE_SENS_SCALE);
    /* Same multiplier for a 1-unit and 2-unit twitch: fine positioning is
     * linear, so slow drags stay predictable. */
    TEST_ASSERT_EQUAL(mouse_settings_factor_scaled(1),
                      mouse_settings_factor_scaled(2));
}

void test_curve_ramps_then_caps_at_level(void)
{
    mouse_settings_set_level(6 * MOUSE_SENS_SCALE);

    int slow = mouse_settings_factor_scaled(2);
    int mid  = mouse_settings_factor_scaled(4);
    int fast = mouse_settings_factor_scaled(50);

    TEST_ASSERT_TRUE(mid > slow);
    TEST_ASSERT_EQUAL(6 * MOUSE_SENS_SCALE, fast);   /* cap IS the level */
    TEST_ASSERT_TRUE(fast >= mid);
}

void test_curve_at_minimum_level_is_passthrough(void)
{
    mouse_settings_set_level(MOUSE_SENS_MIN);
    /* MOUSE_SENS_SCALE in scaled units is 1x. */
    TEST_ASSERT_EQUAL(MOUSE_SENS_SCALE, mouse_settings_factor_scaled(1));
    TEST_ASSERT_EQUAL(MOUSE_SENS_SCALE, mouse_settings_factor_scaled(100));
}

void test_curve_never_exceeds_level(void)
{
    for (uint8_t lvl = MOUSE_SENS_MIN; lvl <= MOUSE_SENS_MAX; lvl++) {
        mouse_settings_set_level(lvl);
        for (int speed = 0; speed < 200; speed++) {
            int f = mouse_settings_factor_scaled(speed);
            TEST_ASSERT_TRUE(f >= MOUSE_SENS_SCALE);   /* never below 1x */
            TEST_ASSERT_TRUE(f <= (int)lvl);
        }
    }
}

/* ==================================================================
 * STEP SIZE AND FRACTIONAL MOTION
 * ================================================================== */

void test_one_step_is_a_third_of_a_multiplier(void)
{
    mouse_settings_set_level(6 * MOUSE_SENS_SCALE);
    int before = mouse_settings_factor_scaled(50);   /* at the cap */

    mouse_settings_step(+1);
    int after = mouse_settings_factor_scaled(50);

    /* One step moves the cap by one scaled unit -- a third of a multiplier,
     * not a whole one. This is the whole point of the fixed-point level. */
    TEST_ASSERT_EQUAL(before + 1, after);
}

void test_three_steps_make_one_whole_multiplier(void)
{
    mouse_settings_set_level(6 * MOUSE_SENS_SCALE);
    for (int i = 0; i < MOUSE_SENS_SCALE; i++) {
        mouse_settings_step(+1);
    }
    TEST_ASSERT_EQUAL_UINT8(7 * MOUSE_SENS_SCALE, mouse_settings_get_level());
}

void test_accelerate_passes_through_at_minimum_level(void)
{
    mouse_accel_state_t st = {0, 0};
    int16_t x, y;

    mouse_settings_set_level(MOUSE_SENS_MIN);
    mouse_settings_accelerate(3, -4, &st, &x, &y);

    TEST_ASSERT_EQUAL_INT16(3, x);
    TEST_ASSERT_EQUAL_INT16(-4, y);
}

void test_accelerate_carries_fractional_motion(void)
{
    mouse_accel_state_t st = {0, 0};
    int16_t x, y;
    int total = 0;

    /* Level 16 puts the slow-movement floor at 8/3 = 2.67x. Truncating every
     * report would deliver a flat 2x and the fractional part of the dial would
     * be invisible; the carry has to make it show up over successive reports. */
    mouse_settings_set_level(16);
    for (int i = 0; i < 3; i++) {
        mouse_settings_accelerate(1, 0, &st, &x, &y);
        total += x;
    }

    TEST_ASSERT_EQUAL(8, total);   /* 3 x 2.67 = 8, not 3 x 2 = 6 */
}

void test_accelerate_carry_never_reverses_direction(void)
{
    mouse_accel_state_t st = {0, 0};
    int16_t x, y;

    mouse_settings_set_level(16);
    for (int i = 0; i < 20; i++) {
        mouse_settings_accelerate(-1, 0, &st, &x, &y);
        TEST_ASSERT_TRUE(x <= 0);   /* leftward input, never a rightward step */
        TEST_ASSERT_TRUE(st.x <= 0);
    }
}

void test_accelerate_residual_stays_sub_unit(void)
{
    mouse_accel_state_t st = {0, 0};
    int16_t x, y;

    /* The carry is a remainder, not an accumulator -- it must never grow into
     * a debt that dumps a jump into some later report. */
    for (uint8_t lvl = MOUSE_SENS_MIN; lvl <= MOUSE_SENS_MAX; lvl++) {
        mouse_settings_set_level(lvl);
        for (int raw = -127; raw <= 127; raw++) {
            mouse_settings_accelerate(raw, raw, &st, &x, &y);
            TEST_ASSERT_TRUE(st.x > -MOUSE_SENS_SCALE && st.x < MOUSE_SENS_SCALE);
            TEST_ASSERT_TRUE(st.y > -MOUSE_SENS_SCALE && st.y < MOUSE_SENS_SCALE);
        }
    }
}

/* ==================================================================
 * SETTINGS_MODE
 * ================================================================== */

void test_mode_starts_inactive_and_forwards(void)
{
    hid_keyboard_report_t r = kb(0, HID_KEY_MINUS);
    TEST_ASSERT_FALSE(settings_mode_check_and_consume(&r));
    TEST_ASSERT_FALSE(settings_mode_is_active());
}

void test_alt_s_enters_mode_and_is_consumed(void)
{
    hid_keyboard_report_t r = kb(HID_MOD_LEFT_ALT, HID_KEY_S);
    TEST_ASSERT_TRUE(settings_mode_check_and_consume(&r));
    TEST_ASSERT_TRUE(settings_mode_is_active());
    TEST_ASSERT_EQUAL(1, mode_change_calls);
    TEST_ASSERT_TRUE(mode_last_active);
}

void test_minus_and_equal_adjust_only_while_active(void)
{
    tap(0, HID_KEY_MINUS);                       /* outside the mode */
    TEST_ASSERT_EQUAL_UINT8(MOUSE_SENS_DEFAULT, mouse_settings_get_level());

    tap(HID_MOD_LEFT_ALT, HID_KEY_S);            /* enter */
    tap(0, HID_KEY_MINUS);
    TEST_ASSERT_EQUAL_UINT8(MOUSE_SENS_DEFAULT - 1, mouse_settings_get_level());

    tap(0, HID_KEY_EQUAL);
    tap(0, HID_KEY_EQUAL);
    TEST_ASSERT_EQUAL_UINT8(MOUSE_SENS_DEFAULT + 1, mouse_settings_get_level());
}

/* A keyboard that repeats its report while a key is held must not run the
 * setting to its end stop. */
void test_held_key_steps_only_once(void)
{
    tap(HID_MOD_LEFT_ALT, HID_KEY_S);

    hid_keyboard_report_t down = kb(0, HID_KEY_MINUS);
    for (int i = 0; i < 10; i++) {
        settings_mode_check_and_consume(&down);
    }

    TEST_ASSERT_EQUAL_UINT8(MOUSE_SENS_DEFAULT - 1, mouse_settings_get_level());
}

void test_zero_resets_while_active(void)
{
    tap(HID_MOD_LEFT_ALT, HID_KEY_S);
    tap(0, HID_KEY_EQUAL);
    tap(0, HID_KEY_EQUAL);
    TEST_ASSERT_NOT_EQUAL(MOUSE_SENS_DEFAULT, mouse_settings_get_level());

    tap(0, HID_KEY_0);
    TEST_ASSERT_EQUAL_UINT8(MOUSE_SENS_DEFAULT, mouse_settings_get_level());
}

void test_esc_exits_mode(void)
{
    tap(HID_MOD_LEFT_ALT, HID_KEY_S);
    TEST_ASSERT_TRUE(settings_mode_is_active());

    tap(0, HID_KEY_ESC);
    TEST_ASSERT_FALSE(settings_mode_is_active());
    TEST_ASSERT_FALSE(mode_last_active);

    /* Back to forwarding */
    hid_keyboard_report_t r = kb(0, HID_KEY_MINUS);
    TEST_ASSERT_FALSE(settings_mode_check_and_consume(&r));
}

void test_alt_s_toggles_mode_off(void)
{
    tap(HID_MOD_LEFT_ALT, HID_KEY_S);
    TEST_ASSERT_TRUE(settings_mode_is_active());

    tap(HID_MOD_LEFT_ALT, HID_KEY_S);
    TEST_ASSERT_FALSE(settings_mode_is_active());
}

/* While adjusting, stray keys must not leak to the computer. */
void test_unrelated_keys_are_swallowed_while_active(void)
{
    tap(HID_MOD_LEFT_ALT, HID_KEY_S);

    hid_keyboard_report_t r = kb(0, 0x04);   /* 'a' */
    TEST_ASSERT_TRUE(settings_mode_check_and_consume(&r));
    TEST_ASSERT_EQUAL_UINT8(MOUSE_SENS_DEFAULT, mouse_settings_get_level());
}

void test_typing_unaffected_when_inactive(void)
{
    hid_keyboard_report_t a   = kb(0, 0x04);
    hid_keyboard_report_t s   = kb(0, HID_KEY_S);       /* S without Alt */
    hid_keyboard_report_t esc = kb(0, HID_KEY_ESC);

    TEST_ASSERT_FALSE(settings_mode_check_and_consume(&a));
    TEST_ASSERT_FALSE(settings_mode_check_and_consume(&s));
    TEST_ASSERT_FALSE(settings_mode_check_and_consume(&esc));
    TEST_ASSERT_FALSE(settings_mode_is_active());
}

/* ==================================================================
 * DIAGNOSTICS TOGGLE (settings mode, L)
 *
 * The switch exists so a rare, unpredictable fault can be captured without a
 * rebuild and reflash. That only holds if it is genuinely reachable from the
 * keyboard and genuinely off until asked for.
 * ================================================================== */

static void test_diag_starts_off(void)
{
    TEST_ASSERT_FALSE(diag_enabled());
}

static void test_l_toggles_diag_while_active(void)
{
    tap(HID_MOD_LEFT_ALT, HID_KEY_S);   /* enter */
    tap(0, HID_KEY_L);
    TEST_ASSERT_TRUE(diag_enabled());
    tap(0, HID_KEY_L);
    TEST_ASSERT_FALSE(diag_enabled());
}

static void test_l_does_nothing_when_mode_inactive(void)
{
    /* Otherwise every 'l' typed into the computer would flip it. */
    tap(0, HID_KEY_L);
    TEST_ASSERT_FALSE(diag_enabled());
    TEST_ASSERT_EQUAL_INT(0, diag_change_calls);
}

static void test_l_is_consumed_not_forwarded(void)
{
    tap(HID_MOD_LEFT_ALT, HID_KEY_S);
    hid_keyboard_report_t r = kb(0, HID_KEY_L);
    TEST_ASSERT_TRUE(settings_mode_check_and_consume(&r));
}

static void test_held_l_toggles_only_once(void)
{
    /* A keyboard that repeats its report while held must not strobe it. */
    tap(HID_MOD_LEFT_ALT, HID_KEY_S);
    hid_keyboard_report_t down = kb(0, HID_KEY_L);
    settings_mode_check_and_consume(&down);
    settings_mode_check_and_consume(&down);
    settings_mode_check_and_consume(&down);
    TEST_ASSERT_TRUE(diag_enabled());
    TEST_ASSERT_EQUAL_INT(1, diag_change_calls);
}

static void test_diag_change_callback_reports_new_state(void)
{
    tap(HID_MOD_LEFT_ALT, HID_KEY_S);
    tap(0, HID_KEY_L);
    TEST_ASSERT_EQUAL_INT(1, diag_change_calls);
    TEST_ASSERT_TRUE(diag_last_enabled);
}

static void test_diag_set_to_same_state_is_not_a_change(void)
{
    diag_set(false);
    TEST_ASSERT_EQUAL_INT(0, diag_change_calls);
    diag_set(true);
    diag_set(true);
    TEST_ASSERT_EQUAL_INT(1, diag_change_calls);
}

static void test_diag_does_not_survive_reinit(void)
{
    /* Not persisted on purpose: a diagnostic mode that outlives a reboot is
     * one that gets left on by accident. */
    diag_set(true);
    diag_init(mock_diag_change, NULL);
    TEST_ASSERT_FALSE(diag_enabled());
}

static void test_toggling_diag_does_not_disturb_sensitivity(void)
{
    tap(HID_MOD_LEFT_ALT, HID_KEY_S);
    uint8_t before = mouse_settings_get_level();
    tap(0, HID_KEY_L);
    TEST_ASSERT_EQUAL_UINT8(before, mouse_settings_get_level());
    TEST_ASSERT_EQUAL_INT(0, saved_calls);
}

/* ==================================================================
 * KEY IDENTIFY (settings mode, K)
 *
 * Exists because the device has no display: "which physical key is LAlt?"
 * is otherwise unanswerable, and a chord that silently fails to fire looks
 * identical to a dead link.
 * ================================================================== */

static void enter_keyid(void)
{
    tap(HID_MOD_LEFT_ALT, HID_KEY_S);   /* settings mode */
    tap(0, HID_KEY_K);                  /* key identify */
}

static void test_keyid_starts_inactive(void)
{
    TEST_ASSERT_FALSE(settings_mode_keyid_is_active());
}

static void test_k_enters_keyid_only_from_settings_mode(void)
{
    tap(0, HID_KEY_K);
    TEST_ASSERT_FALSE(settings_mode_keyid_is_active());
    enter_keyid();
    TEST_ASSERT_TRUE(settings_mode_keyid_is_active());
}

static void test_keyid_reports_a_plain_key(void)
{
    enter_keyid();
    int before = key_cb_calls;
    hid_keyboard_report_t r = kb(0, 0x04);      /* 'a' */
    settings_mode_check_and_consume(&r);
    TEST_ASSERT_EQUAL_INT(before + 1, key_cb_calls);
    TEST_ASSERT_EQUAL_UINT8(0x04, key_cb_last.keys[0]);
}

static void test_keyid_reports_a_modifier_with_no_key(void)
{
    /* The actual question being asked: a bare LAlt press sets only a modifier
     * bit and carries no keycode. If that is not reported, the tool cannot
     * answer "which key is LAlt". */
    enter_keyid();
    int before = key_cb_calls;
    hid_keyboard_report_t r = kb(HID_MOD_LEFT_ALT, 0);
    settings_mode_check_and_consume(&r);
    TEST_ASSERT_EQUAL_INT(before + 1, key_cb_calls);
    TEST_ASSERT_EQUAL_UINT8(HID_MOD_LEFT_ALT, key_cb_last.modifiers);
    TEST_ASSERT_EQUAL_UINT8(0, key_cb_last.keys[0]);
}

static void test_keyid_distinguishes_left_from_right_modifiers(void)
{
    enter_keyid();
    hid_keyboard_report_t r = kb(HID_MOD_RIGHT_ALT, 0);
    settings_mode_check_and_consume(&r);
    TEST_ASSERT_EQUAL_UINT8(HID_MOD_RIGHT_ALT, key_cb_last.modifiers);
}

static void test_keyid_reports_releases_too(void)
{
    enter_keyid();
    hid_keyboard_report_t down = kb(0, 0x04);
    hid_keyboard_report_t up   = kb(0, 0);
    settings_mode_check_and_consume(&down);
    int after_down = key_cb_calls;
    settings_mode_check_and_consume(&up);
    TEST_ASSERT_EQUAL_INT(after_down + 1, key_cb_calls);
}

static void test_keyid_does_not_report_an_unchanged_report(void)
{
    /* A keyboard that repeats its report while held must not spam the view. */
    enter_keyid();
    hid_keyboard_report_t r = kb(0, 0x04);
    settings_mode_check_and_consume(&r);
    int after_first = key_cb_calls;
    settings_mode_check_and_consume(&r);
    settings_mode_check_and_consume(&r);
    TEST_ASSERT_EQUAL_INT(after_first, key_cb_calls);
}

static void test_keyid_consumes_everything_so_nothing_reaches_the_computer(void)
{
    /* The safety property: identifying keys must never type them. */
    enter_keyid();
    hid_keyboard_report_t r = kb(0, 0x04);
    TEST_ASSERT_TRUE(settings_mode_check_and_consume(&r));
}

static void test_keyid_does_not_adjust_sensitivity(void)
{
    /* '-' is a setting key in settings mode; inside key identify it is just
     * another key to report, or pressing it to see what it is would move the
     * dial as a side effect. */
    enter_keyid();
    uint8_t before = mouse_settings_get_level();
    tap(0, HID_KEY_MINUS);
    TEST_ASSERT_EQUAL_UINT8(before, mouse_settings_get_level());
}

static void test_esc_leaves_keyid_but_stays_in_settings_mode(void)
{
    enter_keyid();
    tap(0, HID_KEY_ESC);
    TEST_ASSERT_FALSE(settings_mode_keyid_is_active());
    TEST_ASSERT_TRUE(settings_mode_is_active());
}

static void test_esc_is_reported_before_it_exits(void)
{
    /* Otherwise Esc is the one key the tool can never show you. */
    enter_keyid();
    int before = key_cb_calls;
    hid_keyboard_report_t r = kb(0, HID_KEY_ESC);
    settings_mode_check_and_consume(&r);
    TEST_ASSERT_EQUAL_INT(before + 1, key_cb_calls);
    TEST_ASSERT_EQUAL_UINT8(HID_KEY_ESC, key_cb_last.keys[0]);
}

static void test_leaving_settings_mode_disarms_keyid(void)
{
    /* Never leave the sub-mode armed behind us: re-entering settings mode
     * later would silently swallow keystrokes into the reporter. */
    enter_keyid();
    tap(HID_MOD_LEFT_ALT, HID_KEY_S);        /* exit settings mode */
    TEST_ASSERT_FALSE(settings_mode_keyid_is_active());
    tap(HID_MOD_LEFT_ALT, HID_KEY_S);        /* back in */
    TEST_ASSERT_FALSE(settings_mode_keyid_is_active());
}

static void test_no_key_reports_when_not_identifying(void)
{
    /* The privacy property: outside the sub-mode, keystrokes are never
     * reported -- this is a keyboard tester, not a log of what you type. */
    hid_keyboard_report_t a = kb(0, 0x04);
    settings_mode_check_and_consume(&a);
    tap(HID_MOD_LEFT_ALT, HID_KEY_S);        /* plain settings mode */
    hid_keyboard_report_t b = kb(0, 0x05);
    settings_mode_check_and_consume(&b);
    TEST_ASSERT_EQUAL_INT(0, key_cb_calls);
}

/* ==================================================================
 * FORGET THIS TARGET (Backspace twice)
 * ================================================================== */

static void test_one_backspace_only_arms(void)
{
    tap(HID_MOD_LEFT_ALT, HID_KEY_S);
    tap(0, HID_KEY_BACKSPACE);
    TEST_ASSERT_TRUE(settings_mode_forget_is_armed());
    TEST_ASSERT_EQUAL_INT(1, forget_arm_calls);
    TEST_ASSERT_EQUAL_INT(0, forget_confirm_calls);
}

static void test_second_backspace_confirms(void)
{
    tap(HID_MOD_LEFT_ALT, HID_KEY_S);
    tap(0, HID_KEY_BACKSPACE);
    tap(0, HID_KEY_BACKSPACE);
    TEST_ASSERT_EQUAL_INT(1, forget_confirm_calls);
    TEST_ASSERT_FALSE(settings_mode_forget_is_armed());
}

static void test_other_key_cancels_pending_forget(void)
{
    tap(HID_MOD_LEFT_ALT, HID_KEY_S);
    tap(0, HID_KEY_BACKSPACE);
    tap(0, HID_KEY_MINUS);
    TEST_ASSERT_FALSE(settings_mode_forget_is_armed());
    tap(0, HID_KEY_BACKSPACE);                 /* re-arms, does not confirm */
    TEST_ASSERT_EQUAL_INT(0, forget_confirm_calls);
    TEST_ASSERT_EQUAL_INT(2, forget_arm_calls);
}

static void test_leaving_settings_mode_cancels_pending_forget(void)
{
    tap(HID_MOD_LEFT_ALT, HID_KEY_S);
    tap(0, HID_KEY_BACKSPACE);
    tap(HID_MOD_LEFT_ALT, HID_KEY_S);          /* leave */
    TEST_ASSERT_FALSE(settings_mode_forget_is_armed());
    tap(HID_MOD_LEFT_ALT, HID_KEY_S);          /* come back */
    tap(0, HID_KEY_BACKSPACE);
    TEST_ASSERT_EQUAL_INT(0, forget_confirm_calls);
}

static void test_held_backspace_does_not_confirm(void)
{
    /* A keyboard repeating its report while the key is held must not count
     * as the second press. */
    tap(HID_MOD_LEFT_ALT, HID_KEY_S);
    hid_keyboard_report_t down = kb(0, HID_KEY_BACKSPACE);
    for (int i = 0; i < 5; i++) {
        settings_mode_check_and_consume(&down);
    }
    TEST_ASSERT_EQUAL_INT(1, forget_arm_calls);
    TEST_ASSERT_EQUAL_INT(0, forget_confirm_calls);
}

static void test_backspace_outside_settings_mode_is_forwarded(void)
{
    hid_keyboard_report_t down = kb(0, HID_KEY_BACKSPACE);
    TEST_ASSERT_FALSE(settings_mode_check_and_consume(&down));
    TEST_ASSERT_EQUAL_INT(0, forget_arm_calls);
}

static void test_local_settings_without_callbacks(void)
{
    mouse_settings_init(MOUSE_SENS_DEFAULT, NULL, NULL);
    mouse_settings_set_level(0);
    TEST_ASSERT_EQUAL(MOUSE_SENS_MIN, mouse_settings_get_level());
    mouse_settings_set_level(UINT8_MAX);
    TEST_ASSERT_EQUAL(MOUSE_SENS_MAX, mouse_settings_get_level());

    diag_init(NULL, NULL);
    settings_mode_set_forget_cb(NULL, NULL);
    scroll_filter_init(SCROLL_LEVEL_DEFAULT, NULL, NULL);
    tap(HID_MOD_LEFT_ALT, HID_KEY_S);
    tap(0, HID_KEY_L);
    TEST_ASSERT_TRUE(diag_enabled());
    tap(0, HID_KEY_LBRACKET);
    TEST_ASSERT_EQUAL(SCROLL_LEVEL_DEFAULT - 1, scroll_filter_get_level());
    tap(0, HID_KEY_RBRACKET);
    tap(0, HID_KEY_RBRACKET);
    TEST_ASSERT_EQUAL(SCROLL_LEVEL_DEFAULT + 1, scroll_filter_get_level());
    tap(0, HID_KEY_9);
    TEST_ASSERT_EQUAL(SCROLL_LEVEL_DEFAULT, scroll_filter_get_level());
    tap(0, HID_KEY_BACKSPACE);
    TEST_ASSERT_TRUE(settings_mode_forget_is_armed());
}

static void test_held_mode_keys_and_duplicate_escape(void)
{
    settings_mode_set_key_cb(NULL, NULL);
    hid_keyboard_report_t r = kb(HID_MOD_LEFT_ALT, HID_KEY_S);
    r.keys[1] = HID_KEY_ESC;
    TEST_ASSERT_TRUE(settings_mode_check_and_consume(&r));
    TEST_ASSERT_TRUE(settings_mode_check_and_consume(&r));
    TEST_ASSERT_TRUE(settings_mode_is_active());
    r = kb(0, HID_KEY_K);
    r.keys[1] = HID_KEY_ESC;
    TEST_ASSERT_TRUE(settings_mode_check_and_consume(&r));
    r.keys[0] = 0;
    TEST_ASSERT_TRUE(settings_mode_check_and_consume(&r));
    TEST_ASSERT_TRUE(settings_mode_keyid_is_active());
    r = kb(0, 0);
    TEST_ASSERT_TRUE(settings_mode_check_and_consume(&r));
    tap(0, HID_KEY_ESC);
    TEST_ASSERT_FALSE(settings_mode_keyid_is_active());
    r = kb(0, HID_KEY_ESC);
    r.keys[1] = HID_KEY_ESC;
    TEST_ASSERT_TRUE(settings_mode_check_and_consume(&r));
    TEST_ASSERT_FALSE(settings_mode_is_active());
    TEST_ASSERT_EQUAL(2, mode_change_calls);
}

int main(void)
{
    UNITY_BEGIN();
    RUN_TEST(test_local_settings_without_callbacks);
    RUN_TEST(test_held_mode_keys_and_duplicate_escape);

    RUN_TEST(test_init_uses_stored_level);
    RUN_TEST(test_init_falls_back_to_default_when_unset);
    RUN_TEST(test_init_falls_back_to_default_when_corrupt);
    RUN_TEST(test_step_up_and_down);
    RUN_TEST(test_step_holds_at_end_stops);
    RUN_TEST(test_no_save_when_value_unchanged);
    RUN_TEST(test_reset_returns_to_default);
    RUN_TEST(test_curve_slow_movement_uses_floor);
    RUN_TEST(test_curve_ramps_then_caps_at_level);
    RUN_TEST(test_curve_at_minimum_level_is_passthrough);
    RUN_TEST(test_curve_never_exceeds_level);

    RUN_TEST(test_one_step_is_a_third_of_a_multiplier);
    RUN_TEST(test_three_steps_make_one_whole_multiplier);
    RUN_TEST(test_accelerate_passes_through_at_minimum_level);
    RUN_TEST(test_accelerate_carries_fractional_motion);
    RUN_TEST(test_accelerate_carry_never_reverses_direction);
    RUN_TEST(test_accelerate_residual_stays_sub_unit);

    RUN_TEST(test_mode_starts_inactive_and_forwards);
    RUN_TEST(test_alt_s_enters_mode_and_is_consumed);
    RUN_TEST(test_minus_and_equal_adjust_only_while_active);
    RUN_TEST(test_held_key_steps_only_once);
    RUN_TEST(test_zero_resets_while_active);
    RUN_TEST(test_esc_exits_mode);
    RUN_TEST(test_alt_s_toggles_mode_off);
    RUN_TEST(test_unrelated_keys_are_swallowed_while_active);
    RUN_TEST(test_typing_unaffected_when_inactive);

    RUN_TEST(test_diag_starts_off);
    RUN_TEST(test_l_toggles_diag_while_active);
    RUN_TEST(test_l_does_nothing_when_mode_inactive);
    RUN_TEST(test_l_is_consumed_not_forwarded);
    RUN_TEST(test_held_l_toggles_only_once);
    RUN_TEST(test_diag_change_callback_reports_new_state);
    RUN_TEST(test_diag_set_to_same_state_is_not_a_change);
    RUN_TEST(test_diag_does_not_survive_reinit);
    RUN_TEST(test_toggling_diag_does_not_disturb_sensitivity);

    RUN_TEST(test_keyid_starts_inactive);
    RUN_TEST(test_k_enters_keyid_only_from_settings_mode);
    RUN_TEST(test_keyid_reports_a_plain_key);
    RUN_TEST(test_keyid_reports_a_modifier_with_no_key);
    RUN_TEST(test_keyid_distinguishes_left_from_right_modifiers);
    RUN_TEST(test_keyid_reports_releases_too);
    RUN_TEST(test_keyid_does_not_report_an_unchanged_report);
    RUN_TEST(test_keyid_consumes_everything_so_nothing_reaches_the_computer);
    RUN_TEST(test_keyid_does_not_adjust_sensitivity);
    RUN_TEST(test_esc_leaves_keyid_but_stays_in_settings_mode);
    RUN_TEST(test_esc_is_reported_before_it_exits);
    RUN_TEST(test_leaving_settings_mode_disarms_keyid);
    RUN_TEST(test_no_key_reports_when_not_identifying);

    RUN_TEST(test_one_backspace_only_arms);
    RUN_TEST(test_second_backspace_confirms);
    RUN_TEST(test_other_key_cancels_pending_forget);
    RUN_TEST(test_leaving_settings_mode_cancels_pending_forget);
    RUN_TEST(test_held_backspace_does_not_confirm);
    RUN_TEST(test_backspace_outside_settings_mode_is_forwarded);

    return UNITY_END();
}
