/*
 * test_mic_chords.c -- Unity tests for the OmniMic microphone chords.
 *
 * Reports go in through hid_bridge_on_keyboard(), as from the USB adapter, so
 * the order of settings mode, mic chords and target switcher is covered too.
 */
#include "unity.h"
#include "core/hid_bridge.h"
#include "core/hid_event.h"
#include "core/mic_chords.h"
#include "core/settings_mode.h"
#include <string.h>

#define LALT   HID_MOD_LEFT_ALT
#define LSHIFT HID_MOD_LEFT_SHIFT
#define RSHIFT HID_MOD_RIGHT_SHIFT
#define CHORD  (LALT | LSHIFT)
#define KEY_A  0x04
#define KEY_B  0x05
#define KEY_ROLLOVER 0x01

/* ---- Recorders ---- */

static int         cmd_calls;
static const char *cmd_last;

static void record_cmd(const char *payload, void *ctx)
{
    (void)ctx;
    cmd_calls++;
    cmd_last = payload;
}

static int                   kb_calls;
static uint8_t               kb_target;
static hid_keyboard_report_t kb_last;
static bool                  kb_seen[256];   /* every key the computer ever got */
static int                   switch_calls;
static uint8_t               switch_new;

static int record_keyboard(uint8_t target, const hid_keyboard_report_t *report,
                           void *ctx)
{
    (void)ctx;
    kb_calls++;
    kb_target = target;
    kb_last   = *report;
    for (int i = 0; i < 6; i++) {
        kb_seen[report->keys[i]] = true;
    }
    return 0;
}

static int record_mouse(uint8_t target, const hid_mouse_report_t *report,
                        void *ctx)
{
    (void)target; (void)report; (void)ctx;
    return 0;
}

static void record_switch(uint8_t old_target, uint8_t new_target, void *ctx)
{
    (void)old_target; (void)ctx;
    switch_calls++;
    switch_new = new_target;
}

static const hid_output_port_t port = {
    .send_keyboard    = record_keyboard,
    .send_mouse       = record_mouse,
    .on_target_switch = record_switch,
};

void setUp(void)
{
    cmd_calls = 0;
    cmd_last  = "";
    kb_calls  = 0;
    kb_target = 0xFF;
    memset(&kb_last, 0, sizeof(kb_last));
    memset(kb_seen, 0, sizeof(kb_seen));
    switch_calls = 0;
    switch_new   = 0xFF;
    settings_mode_init(NULL, NULL);
    mic_chords_init(record_cmd, NULL);
    hid_bridge_init(&port, 0);
}

void tearDown(void) { }

/* ---- Helpers ---- */

static void send2(uint8_t modifiers, uint8_t k0, uint8_t k1)
{
    hid_keyboard_report_t r = { .modifiers = modifiers, .keys = { k0, k1 } };
    hid_bridge_on_keyboard(&r);
}

static void send(uint8_t modifiers, uint8_t key)
{
    send2(modifiers, key, 0);
}

static void expect_commands(int calls, const char *last)
{
    TEST_ASSERT_EQUAL(calls, cmd_calls);
    TEST_ASSERT_EQUAL_STRING(last, cmd_last);
}

/* The computer's current view of the keyboard. */
static void expect_computer(uint8_t modifiers, uint8_t k0, uint8_t k1)
{
    const uint8_t keys[6] = { k0, k1 };
    TEST_ASSERT_EQUAL_HEX8(modifiers, kb_last.modifiers);
    TEST_ASSERT_EQUAL_HEX8_ARRAY(keys, kb_last.keys, 6);
}

/* ---- Commands ---- */

static const struct {
    uint8_t     key;
    const char *payload;
} chords[] = {
    { HID_KEY_1, "OMNIMIC cmd=pin slot=0" },
    { HID_KEY_2, "OMNIMIC cmd=pin slot=1" },
    { HID_KEY_3, "OMNIMIC cmd=pin slot=2" },
    { HID_KEY_4, "OMNIMIC cmd=pin slot=3" },
    { HID_KEY_0, "OMNIMIC cmd=follow" },
    { HID_KEY_M, "OMNIMIC cmd=mute-toggle" },
};
#define NUM_CHORDS (sizeof(chords) / sizeof(chords[0]))

void test_each_chord_announces_once_with_any_shift(void)
{
    const uint8_t shifts[] = { LSHIFT, RSHIFT, LSHIFT | RSHIFT };

    for (size_t s = 0; s < sizeof(shifts); s++) {
        for (size_t c = 0; c < NUM_CHORDS; c++) {
            setUp();
            uint8_t mods = LALT | shifts[s];
            send(mods, 0);
            send(mods, chords[c].key);
            expect_commands(1, chords[c].payload);
            expect_computer(mods, 0, 0);
            send(mods, 0);
            send(0, 0);
            expect_commands(1, chords[c].payload);
            expect_computer(0, 0, 0);
            TEST_ASSERT_FALSE(kb_seen[chords[c].key]);
            TEST_ASSERT_EQUAL(0, switch_calls);
            TEST_ASSERT_EQUAL(0, kb_target);
        }
    }
}

/* What slot_fsm.rs in tools/omnimic-rs reads as a slot change, reboot or skip. */
void test_payloads_never_look_like_a_slot_change(void)
{
    static const char *const forbidden[] = {
        "bond", "protected", "snapshot", "advertising as", "BLE connected=",
        "switching slot", "switch complete", "slot ", "forgetting",
        "restarting", "rst:0x", "OmniHID", "initialized",
    };
    for (size_t c = 0; c < NUM_CHORDS; c++) {
        setUp();
        send(CHORD, chords[c].key);
        TEST_ASSERT_EQUAL(1, cmd_calls);
        for (size_t f = 0; f < sizeof(forbidden) / sizeof(forbidden[0]); f++) {
            TEST_ASSERT_NULL(strstr(cmd_last, forbidden[f]));
        }
    }
}

void test_chord_needs_left_alt_and_shift(void)
{
    const uint8_t mods[] = { 0, LSHIFT, RSHIFT, LALT, HID_MOD_RIGHT_ALT | LSHIFT };
    for (size_t i = 0; i < sizeof(mods); i++) {
        setUp();
        send(mods[i], HID_KEY_M);
        expect_commands(0, "");
        expect_computer(mods[i], HID_KEY_M, 0);
    }
}

void test_other_key_with_chord_modifiers_is_forwarded(void)
{
    send(CHORD, KEY_A);
    expect_commands(0, "");
    expect_computer(CHORD, KEY_A, 0);
}

void test_null_callback_and_null_output_do_not_crash(void)
{
    mic_chords_init(NULL, NULL);
    hid_bridge_init(NULL, 0);
    send(CHORD, HID_KEY_1);
    expect_commands(0, "");
}

void test_chord_works_without_an_output(void)
{
    hid_bridge_init(NULL, 0);
    send(CHORD, HID_KEY_1);
    expect_commands(1, "OMNIMIC cmd=pin slot=0");
}

/* ---- Press only ---- */

void test_held_chord_fires_once(void)
{
    for (int i = 0; i < 5; i++) {
        send(CHORD, HID_KEY_M);
    }
    expect_commands(1, "OMNIMIC cmd=mute-toggle");
    TEST_ASSERT_FALSE(kb_seen[HID_KEY_M]);
}

void test_second_press_fires_again(void)
{
    send(CHORD, HID_KEY_M);
    send(CHORD, 0);
    send(CHORD, HID_KEY_M);
    expect_commands(2, "OMNIMIC cmd=mute-toggle");
}

void test_changing_digit_fires_for_the_new_digit(void)
{
    send(CHORD, HID_KEY_1);
    send(CHORD, HID_KEY_2);                 /* direct change */
    expect_commands(2, "OMNIMIC cmd=pin slot=1");
    send2(CHORD, HID_KEY_2, HID_KEY_3);     /* overlapping change */
    expect_commands(3, "OMNIMIC cmd=pin slot=2");
    send(CHORD, HID_KEY_3);                 /* 3 moves to another key position */
    expect_commands(3, "OMNIMIC cmd=pin slot=2");
    TEST_ASSERT_EQUAL(0, switch_calls);
    expect_computer(CHORD, 0, 0);
}

void test_other_key_changes_do_not_refire(void)
{
    send(CHORD, HID_KEY_1);
    send2(CHORD, KEY_A, HID_KEY_1);
    expect_computer(CHORD, KEY_A, 0);
    send(CHORD, HID_KEY_1);
    expect_computer(CHORD, 0, 0);
    expect_commands(1, "OMNIMIC cmd=pin slot=0");
}

void test_toggling_modifiers_with_key_held_does_not_refire(void)
{
    send(CHORD, HID_KEY_1);
    send(LALT, HID_KEY_1);
    send(LALT | RSHIFT, HID_KEY_1);
    send(0, HID_KEY_1);
    send(CHORD, HID_KEY_1);
    expect_commands(1, "OMNIMIC cmd=pin slot=0");
    TEST_ASSERT_FALSE(kb_seen[HID_KEY_1]);
    TEST_ASSERT_EQUAL(0, switch_calls);
}

/* A typed key that is still down when the modifiers arrive is not a press. The
 * computer sees it released, and never sees it as part of the chord. */
void test_modifiers_added_to_a_held_key_do_not_fire(void)
{
    send(0, HID_KEY_M);
    expect_computer(0, HID_KEY_M, 0);
    send(CHORD, HID_KEY_M);
    expect_commands(0, "");
    expect_computer(CHORD, 0, 0);
    send(0, HID_KEY_M);
    expect_computer(0, 0, 0);
}

/* Too many keys down: the keyboard sends 0x01 in every position and the real
 * keys are unknown. That is not a release. */
void test_rollover_error_is_not_a_release(void)
{
    hid_keyboard_report_t rollover = { .modifiers = CHORD };
    memset(rollover.keys, KEY_ROLLOVER, sizeof(rollover.keys));

    send(CHORD, HID_KEY_1);
    hid_bridge_on_keyboard(&rollover);
    send(CHORD, HID_KEY_1);
    expect_commands(1, "OMNIMIC cmd=pin slot=0");
    send(0, HID_KEY_1);
    TEST_ASSERT_FALSE(kb_seen[HID_KEY_1]);
}

/* ---- Early modifier release ---- */

void test_early_modifier_release_keeps_the_key_hidden(void)
{
    const uint8_t left_over[] = { 0, LSHIFT, LALT };   /* what is still down */

    for (size_t m = 0; m < sizeof(left_over); m++) {
        for (size_t c = 0; c < NUM_CHORDS; c++) {
            setUp();
            send(CHORD, chords[c].key);
            send(left_over[m], chords[c].key);
            expect_computer(left_over[m], 0, 0);
            send(0, chords[c].key);
            expect_computer(0, 0, 0);
            TEST_ASSERT_FALSE(kb_seen[chords[c].key]);
            TEST_ASSERT_EQUAL(1, cmd_calls);
            TEST_ASSERT_EQUAL(0, switch_calls);

            /* Released and pressed again it is an ordinary key. */
            send(0, 0);
            send(0, chords[c].key);
            expect_computer(0, chords[c].key, 0);
        }
    }
}

void test_other_keys_and_modifiers_pass_while_key_is_hidden(void)
{
    send(CHORD, HID_KEY_1);
    send(0, HID_KEY_1);
    send2(0, HID_KEY_1, KEY_A);
    expect_computer(0, KEY_A, 0);
    send2(HID_MOD_LEFT_CTRL, HID_KEY_1, KEY_B);
    expect_computer(HID_MOD_LEFT_CTRL, KEY_B, 0);
    send(0, HID_KEY_1);
    expect_computer(0, 0, 0);
    TEST_ASSERT_FALSE(kb_seen[HID_KEY_1]);
}

void test_key_held_before_the_chord_is_not_stuck(void)
{
    send(0, KEY_A);
    send(CHORD, KEY_A);
    send2(CHORD, KEY_A, HID_KEY_1);
    expect_computer(CHORD, KEY_A, 0);
    send(CHORD, HID_KEY_1);             /* A goes up while the chord is held */
    expect_computer(CHORD, 0, 0);
    expect_commands(1, "OMNIMIC cmd=pin slot=0");
}

/* ---- Keyboard target ---- */

void test_lalt_digit_still_switches_target(void)
{
    for (uint8_t slot = 1; slot < OMNIHID_MAX_TARGETS; slot++) {
        setUp();
        send(LALT, 0);
        send(LALT, (uint8_t)(HID_KEY_1 + slot));
        TEST_ASSERT_EQUAL(1, switch_calls);
        TEST_ASSERT_EQUAL(slot, switch_new);
        TEST_ASSERT_FALSE(kb_seen[HID_KEY_1 + slot]);
        expect_commands(0, "");
    }
    setUp();
    send(LALT, HID_KEY_1);      /* already active: consumed, no switch */
    TEST_ASSERT_EQUAL(0, switch_calls);
    TEST_ASSERT_EQUAL(0, kb_calls);
}

void test_shift_added_to_a_held_target_switch_does_nothing_more(void)
{
    send(LALT, HID_KEY_2);
    send(CHORD, HID_KEY_2);
    send(LALT, HID_KEY_2);
    TEST_ASSERT_EQUAL(1, switch_calls);
    expect_commands(0, "");
    TEST_ASSERT_FALSE(kb_seen[HID_KEY_2]);
}

void test_target_switch_works_while_a_chord_key_is_held(void)
{
    send(CHORD, HID_KEY_1);
    send2(LALT, HID_KEY_1, HID_KEY_3);
    TEST_ASSERT_EQUAL(1, switch_calls);
    TEST_ASSERT_EQUAL(2, switch_new);
    expect_commands(1, "OMNIMIC cmd=pin slot=0");
}

/* ---- Settings mode ---- */

void test_chords_do_nothing_in_settings_mode(void)
{
    send(LALT, HID_KEY_S);
    send(0, 0);
    int calls_before = kb_calls;
    for (size_t c = 0; c < NUM_CHORDS; c++) {
        send(CHORD, chords[c].key);
        send(0, 0);
    }
    TEST_ASSERT_TRUE(settings_mode_is_active());
    expect_commands(0, "");
    TEST_ASSERT_EQUAL(calls_before, kb_calls);
    TEST_ASSERT_EQUAL(0, switch_calls);
}

void test_chord_held_across_leaving_settings_mode_does_not_fire(void)
{
    send(LALT, HID_KEY_S);
    send(0, 0);
    send(CHORD, HID_KEY_1);
    send2(CHORD, HID_KEY_1, HID_KEY_ESC);
    TEST_ASSERT_FALSE(settings_mode_is_active());
    send(CHORD, HID_KEY_1);
    send(0, HID_KEY_1);
    expect_commands(0, "");
    TEST_ASSERT_FALSE(kb_seen[HID_KEY_1]);
    send(CHORD, 0);
    send(CHORD, HID_KEY_1);
    expect_commands(1, "OMNIMIC cmd=pin slot=0");
}

void test_key_released_in_settings_mode_is_no_longer_hidden(void)
{
    send(CHORD, HID_KEY_1);
    send2(CHORD, HID_KEY_1, HID_KEY_S);
    TEST_ASSERT_TRUE(settings_mode_is_active());
    send(0, 0);
    send(0, HID_KEY_ESC);
    send(0, HID_KEY_1);         /* the next report the computer gets */
    expect_computer(0, HID_KEY_1, 0);
    expect_commands(1, "OMNIMIC cmd=pin slot=0");
}

static void test_duplicate_chord_usage_fires_once_and_hides_both(void)
{
    send2(CHORD, HID_KEY_M, HID_KEY_M);
    expect_commands(1, "OMNIMIC cmd=mute-toggle");
    expect_computer(CHORD, 0, 0);
}

int main(void)
{
    UNITY_BEGIN();
    RUN_TEST(test_duplicate_chord_usage_fires_once_and_hides_both);
    RUN_TEST(test_each_chord_announces_once_with_any_shift);
    RUN_TEST(test_payloads_never_look_like_a_slot_change);
    RUN_TEST(test_chord_needs_left_alt_and_shift);
    RUN_TEST(test_other_key_with_chord_modifiers_is_forwarded);
    RUN_TEST(test_null_callback_and_null_output_do_not_crash);
    RUN_TEST(test_chord_works_without_an_output);
    RUN_TEST(test_held_chord_fires_once);
    RUN_TEST(test_second_press_fires_again);
    RUN_TEST(test_changing_digit_fires_for_the_new_digit);
    RUN_TEST(test_other_key_changes_do_not_refire);
    RUN_TEST(test_toggling_modifiers_with_key_held_does_not_refire);
    RUN_TEST(test_modifiers_added_to_a_held_key_do_not_fire);
    RUN_TEST(test_rollover_error_is_not_a_release);
    RUN_TEST(test_early_modifier_release_keeps_the_key_hidden);
    RUN_TEST(test_other_keys_and_modifiers_pass_while_key_is_hidden);
    RUN_TEST(test_key_held_before_the_chord_is_not_stuck);
    RUN_TEST(test_lalt_digit_still_switches_target);
    RUN_TEST(test_shift_added_to_a_held_target_switch_does_nothing_more);
    RUN_TEST(test_target_switch_works_while_a_chord_key_is_held);
    RUN_TEST(test_chords_do_nothing_in_settings_mode);
    RUN_TEST(test_chord_held_across_leaving_settings_mode_does_not_fire);
    RUN_TEST(test_key_released_in_settings_mode_is_no_longer_hidden);
    return UNITY_END();
}
