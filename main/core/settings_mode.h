/*
 * settings_mode.h -- A modal keyboard layer for adjusting device settings.
 *
 * LAlt+S enters settings mode. While active, keystrokes are consumed by the
 * device instead of being forwarded to the computer:
 *
 *     -  /  _     sensitivity down one step
 *     =  /  +     sensitivity up one step
 *     0           reset sensitivity to default
 *     L           toggle verbose diagnostic logging (see core/diag.h)
 *     Esc         leave settings mode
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
 * Offer a keyboard report to settings mode.
 *
 * Returns true if the report was consumed (the mode handled it and it must NOT
 * be forwarded to the computer), false to forward as normal.
 */
bool settings_mode_check_and_consume(const hid_keyboard_report_t *report);

bool settings_mode_is_active(void);

#endif /* SETTINGS_MODE_H */
