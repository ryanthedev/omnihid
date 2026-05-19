/*
 * target_switcher.c -- Detects RAlt+F1-F4 combos and manages active target.
 *
 * Detection logic (from DESIGN.md):
 *   1. If Right Alt modifier bit is NOT set, forward (return false)
 *   2. Scan all 6 key slots for F1-F4 (0x3A-0x3D)
 *   3. If found: compute target index, update state, invoke callback, consume
 *   4. If not found: forward (RAlt held for other combos)
 */
#include "core/target_switcher.h"

/* Module state -- reset by init */
static uint8_t           s_active_target;
static target_switch_cb_t s_on_switch;
static void              *s_cb_ctx;

void target_switcher_init(target_switch_cb_t on_switch, void *ctx)
{
    s_active_target = 0;
    s_on_switch = on_switch;
    s_cb_ctx = ctx;
}

bool target_switcher_check_and_consume(const hid_keyboard_report_t *report)
{
    /* Check for Right Alt held */
    if ((report->modifiers & HID_MOD_RIGHT_ALT) == 0) {
        return false;
    }

    /* Right Alt is held -- scan key array for F1-F4 */
    for (int i = 0; i < 6; i++) {
        uint8_t key = report->keys[i];
        if (key >= HID_KEY_F1 && key <= HID_KEY_F4) {
            uint8_t new_target = key - HID_KEY_F1;
            if (new_target != s_active_target) {
                uint8_t old_target = s_active_target;
                s_active_target = new_target;
                if (s_on_switch != NULL) {
                    s_on_switch(old_target, new_target, s_cb_ctx);
                }
            }
            return true;  /* Consumed -- combo detected */
        }
    }

    /* Right Alt held but no F1-F4 found -- forward normally */
    return false;
}

uint8_t target_switcher_get_active(void)
{
    return s_active_target;
}
