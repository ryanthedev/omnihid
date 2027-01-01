/*
 * settings_mode.c -- Modal keyboard layer for adjusting settings.
 */
#include "core/settings_mode.h"
#include "core/mouse_settings.h"
#include "core/diag.h"
#include "core/scroll_filter.h"
#include <stddef.h>

static bool                      s_active;
static settings_mode_change_cb_t s_on_change;
static void                     *s_cb_ctx;

/* Keys held in the previous report, for press-edge detection. */
static uint8_t s_prev_keys[6];
static uint8_t s_prev_mods;

/* Key identify sub-mode (K): report keystrokes instead of acting on them. */
static bool                   s_keyid;
static settings_mode_key_cb_t s_key_cb;
static void                  *s_key_ctx;

/* Forget this target (Backspace twice): armed by the first press. */
static bool                      s_forget_armed;
static settings_mode_forget_cb_t s_forget_cb;
static void                     *s_forget_ctx;

void settings_mode_init(settings_mode_change_cb_t on_change, void *ctx)
{
    s_active       = false;
    s_on_change    = on_change;
    s_cb_ctx       = ctx;
    s_keyid        = false;
    s_forget_armed = false;
    s_prev_mods = 0;
    for (int i = 0; i < 6; i++) {
        s_prev_keys[i] = 0;
    }
}

void settings_mode_set_key_cb(settings_mode_key_cb_t cb, void *ctx)
{
    s_key_cb  = cb;
    s_key_ctx = ctx;
}

bool settings_mode_keyid_is_active(void)
{
    return s_keyid;
}

void settings_mode_set_forget_cb(settings_mode_forget_cb_t cb, void *ctx)
{
    s_forget_cb  = cb;
    s_forget_ctx = ctx;
}

bool settings_mode_forget_is_armed(void)
{
    return s_forget_armed;
}

bool settings_mode_is_active(void)
{
    return s_active;
}

static bool key_in(const uint8_t *keys, uint8_t key)
{
    /* Callers supply a nonzero key, never a padding slot. */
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
    if (!s_active) {
        s_keyid        = false;   /* never leave the sub-mode armed behind us */
        s_forget_armed = false;   /* nor a pending forget */
    }
    if (s_on_change != NULL) {
        s_on_change(s_active, s_cb_ctx);
    }
}

static void remember(const hid_keyboard_report_t *report)
{
    for (int i = 0; i < 6; i++) {
        s_prev_keys[i] = report->keys[i];
    }
    s_prev_mods = report->modifiers;
}

/* True when this report differs from the last one in any way. Key identify
 * reports on change rather than on press edge, so releases show up too -- and
 * so a key that only sets a modifier bit is visible at all. */
static bool report_changed(const hid_keyboard_report_t *report)
{
    if (report->modifiers != s_prev_mods) {
        return true;
    }
    for (int i = 0; i < 6; i++) {
        if (report->keys[i] != s_prev_keys[i]) {
            return true;
        }
    }
    return false;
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

    /* Key identify: report the keystroke rather than acting on it. Esc is
     * reported first and then leaves, so the user gets to see Esc itself. */
    if (s_keyid) {
        if (report_changed(report) && s_key_cb != NULL) {
            s_key_cb(report, s_key_ctx);
        }
        if (key_in(report->keys, HID_KEY_ESC) &&
            !key_in(s_prev_keys, HID_KEY_ESC)) {
            s_keyid = false;
        }
        remember(report);
        return true;
    }

    /* Active: act on newly pressed keys only, and swallow everything else so
     * stray typing does not leak to the computer mid-adjustment. */
    for (int i = 0; i < 6; i++) {
        uint8_t key = report->keys[i];
        if (key == 0 || key_in(s_prev_keys, key)) {
            continue;   /* held from the previous report, not a fresh press */
        }

        if (key == HID_KEY_BACKSPACE) {
            bool confirmed = s_forget_armed;
            s_forget_armed = !confirmed;
            if (s_forget_cb != NULL) {
                s_forget_cb(confirmed, s_forget_ctx);
            }
            continue;
        }
        s_forget_armed = false;   /* any other key cancels a pending forget */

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
        case HID_KEY_K:
            s_keyid = true;
            break;
        case HID_KEY_LBRACKET:
            scroll_filter_step_level(-1);
            break;
        case HID_KEY_RBRACKET:
            scroll_filter_step_level(+1);
            break;
        case HID_KEY_9:
            scroll_filter_reset_level();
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
