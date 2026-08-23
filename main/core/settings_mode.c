/*
 * settings_mode.c -- Modal keyboard layer for adjusting settings.
 */
#include "core/settings_mode.h"
#include "core/mouse_settings.h"
#include "core/diag.h"
#include <stddef.h>

static bool                      s_active;
static settings_mode_change_cb_t s_on_change;
static void                     *s_cb_ctx;

/* Keys held in the previous report, for press-edge detection. */
static uint8_t s_prev_keys[6];

void settings_mode_init(settings_mode_change_cb_t on_change, void *ctx)
{
    s_active    = false;
    s_on_change = on_change;
    s_cb_ctx    = ctx;
    for (int i = 0; i < 6; i++) {
        s_prev_keys[i] = 0;
    }
}

bool settings_mode_is_active(void)
{
    return s_active;
}

static bool key_in(const uint8_t *keys, uint8_t key)
{
    if (key == 0) {
        return false;
    }
    for (int i = 0; i < 6; i++) {
        if (keys[i] == key) {
            return true;
        }
    }
    return false;
}

static void set_active(bool active)
{
    if (s_active == active) {
        return;
    }
    s_active = active;
    if (s_on_change != NULL) {
        s_on_change(s_active, s_cb_ctx);
    }
}

static void remember(const hid_keyboard_report_t *report)
{
    for (int i = 0; i < 6; i++) {
        s_prev_keys[i] = report->keys[i];
    }
}

bool settings_mode_check_and_consume(const hid_keyboard_report_t *report)
{
    bool alt = (report->modifiers & HID_MOD_LEFT_ALT) != 0;

    /* LAlt+S toggles the mode, from inside or outside it. */
    if (alt && key_in(report->keys, HID_KEY_S) &&
        !key_in(s_prev_keys, HID_KEY_S)) {
        set_active(!s_active);
        remember(report);
        return true;
    }

    if (!s_active) {
        remember(report);
        return false;
    }

    /* Active: act on newly pressed keys only, and swallow everything else so
     * stray typing does not leak to the computer mid-adjustment. */
    for (int i = 0; i < 6; i++) {
        uint8_t key = report->keys[i];
        if (key == 0 || key_in(s_prev_keys, key)) {
            continue;   /* held from the previous report, not a fresh press */
        }

        switch (key) {
        case HID_KEY_MINUS:
            mouse_settings_step(-1);
            break;
        case HID_KEY_EQUAL:
            mouse_settings_step(+1);
            break;
        case HID_KEY_0:
            mouse_settings_reset();
            break;
        case HID_KEY_L:
            diag_toggle();
            break;
        case HID_KEY_ESC:
            set_active(false);
            break;
        default:
            break;   /* consumed and ignored */
        }
    }

    remember(report);
    return true;
}
