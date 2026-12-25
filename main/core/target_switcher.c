/*
 * target_switcher.c -- Detects LAlt+1-4 combos and manages active target.
 *
 * Detection logic:
 *   1. If Left Alt modifier bit is NOT set, forward (return false)
 *   2. If a Shift is held too, forward: LAlt+Shift+1-4 belongs to mic_chords
 *   3. Scan all 6 key slots for keys 1-4 (0x1E-0x21)
 *   4. If found: compute target index, update state, invoke callback, consume
 *   5. If not found: forward (LAlt held for other combos)
 */
#include "core/target_switcher.h"

/* Module state -- reset by init */
static uint8_t           s_active_target;
static target_switch_cb_t s_on_switch;
static void              *s_cb_ctx;

void target_switcher_init(uint8_t initial_target, target_switch_cb_t on_switch,
                          void *ctx)
{
    s_active_target = initial_target;
    s_on_switch = on_switch;
    s_cb_ctx = ctx;
}

bool target_switcher_check_and_consume(const hid_keyboard_report_t *report)
{
    if ((report->modifiers & HID_MOD_LEFT_ALT) == 0 ||
        (report->modifiers & HID_MOD_ANY_SHIFT) != 0) {
        return false;
    }

    for (int i = 0; i < 6; i++) {
        uint8_t key = report->keys[i];
        if (key >= HID_KEY_1 && key <= HID_KEY_4) {
            uint8_t new_target = key - HID_KEY_1;
            if (new_target != s_active_target) {
                uint8_t old_target = s_active_target;
                s_active_target = new_target;
                if (s_on_switch != NULL) {
                    s_on_switch(old_target, new_target, s_cb_ctx);
                }
            }
            return true;
        }
    }

    return false;
}

uint8_t target_switcher_get_active(void)
{
    return s_active_target;
}
