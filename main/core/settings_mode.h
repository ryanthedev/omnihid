/*
 * settings_mode.h -- A modal keyboard layer for adjusting device settings.
 *
 * LAlt+S enters settings mode. While active, keystrokes are consumed by the
 * device instead of being forwarded to the computer:
 *
 *     -  /  _     sensitivity down one step
 *     =  /  +     sensitivity up one step
 *     0           reset sensitivity to default
 *     [  /  ]     scroll speed down / up one step
 *     9           reset scroll speed to default
 *     L           toggle verbose diagnostic logging (see core/diag.h)
 *     K           key identify: report every keystroke until Esc
 *     Bksp Bksp   forget this target's pairings (device reboots, see below)
 *     Esc         leave settings mode (or leave key identify, if in it)
 *     LAlt+S      leave settings mode (same chord toggles)
 *
 * Only three chords are consumed globally (enter, and the two exits), which is
 * why this is a mode rather than a set of always-live chords -- adjusting is
 * rare, and every always-live chord is one the computer can never receive.
 *
 * Keys act on PRESS, not while held: a report is only acted on for keys that
 * were not down in the previous report. Without that, a keyboard that repeats
 * its report while a key is held would run the setting to its end stop.
 *
 * Everything is forwarded untouched when the mode is not active, so the
 * ordinary typing path is unaffected.
 *
 * No ESP-IDF includes -- compiles with plain gcc for host-based testing.
 */
#ifndef SETTINGS_MODE_H
#define SETTINGS_MODE_H

#include <stdbool.h>
#include "core/hid_event.h"

/* Called on entering and leaving the mode, so an adapter can surface it
 * (log line, LED, whatever). May be NULL. */
typedef void (*settings_mode_change_cb_t)(bool active, void *ctx);

void settings_mode_init(settings_mode_change_cb_t on_change, void *ctx);

/*
 * Key identify (settings mode, K).
 *
 * There is no display on this device, so "which physical key is LAlt?" is
 * otherwise unanswerable -- you press something and either the chord fires or
 * nothing visible happens, which is indistinguishable from a dead link. This
 * reports each keystroke out the serial log instead.
 *
 * It lives inside settings mode deliberately: that layer already swallows the
 * keyboard, so nothing pressed while identifying can reach the computer. It is
 * a keyboard tester, not a log of what you type -- outside this sub-mode no
 * keystroke is ever reported.
 *
 * The callback fires on any change to the report (press AND release), so a key
 * that only sets a modifier bit still shows up.
 */
typedef void (*settings_mode_key_cb_t)(const hid_keyboard_report_t *report,
                                       void *ctx);

void settings_mode_set_key_cb(settings_mode_key_cb_t cb, void *ctx);

bool settings_mode_keyid_is_active(void);

/*
 * Forget this target (settings mode, Backspace twice).
 *
 * A target can get into a state where the computer connects but never
 * encrypts, and only wiping the board's half of the pairing gets it out. This
 * does that for whichever target is booted, without a reflash.
 *
 * It takes two presses because it is destructive: the first arms it and fires
 * the callback with confirmed=false (so the adapter can say so -- there is no
 * display), the second fires it with confirmed=true. Any other key, or leaving
 * settings mode, disarms it.
 */
typedef void (*settings_mode_forget_cb_t)(bool confirmed, void *ctx);

void settings_mode_set_forget_cb(settings_mode_forget_cb_t cb, void *ctx);

bool settings_mode_forget_is_armed(void);

/*
 * Offer a keyboard report to settings mode.
 *
 * Returns true if the report was consumed (the mode handled it and it must NOT
 * be forwarded to the computer), false to forward as normal.
 */
bool settings_mode_check_and_consume(const hid_keyboard_report_t *report);

bool settings_mode_is_active(void);

#endif /* SETTINGS_MODE_H */
