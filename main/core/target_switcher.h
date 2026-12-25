/*
 * target_switcher.h -- Detects LAlt+1-4 combos and manages active target.
 *
 * Pure logic module with no hardware dependencies. Receives keyboard reports
 * and determines whether they are target-switch combos. Tracks the active
 * target index (0 to OMNIHID_MAX_TARGETS-1).
 *
 * No ESP-IDF includes -- compiles with plain gcc.
 */
#ifndef TARGET_SWITCHER_H
#define TARGET_SWITCHER_H

#include "core/hid_event.h"
#include <stdbool.h>

/*
 * Callback invoked when the active target changes.
 * old_target: previous target index (0-3)
 * new_target: new target index (0-3)
 * ctx: user-provided context from init
 */
typedef void (*target_switch_cb_t)(uint8_t old_target, uint8_t new_target,
                                   void *ctx);

/*
 * Initialize the target switcher.
 * initial_target: starting target index (restored from NVS on boot)
 * on_switch: optional callback for switch notifications (may be NULL)
 * ctx: passed to callback
 */
void target_switcher_init(uint8_t initial_target, target_switch_cb_t on_switch,
                          void *ctx);

/*
 * Check a keyboard report for LAlt+1-4 combo. With either Shift held it is not a
 * combo: LAlt+Shift+1-4 belongs to mic_chords.
 *
 * Returns true if the report was consumed (it was a switch combo).
 * Returns false if the report should be forwarded normally.
 *
 * When a combo is detected:
 *   - Active target is updated
 *   - on_switch callback is invoked (if registered and target changed)
 *   - Report is consumed (caller must NOT forward it)
 */
bool target_switcher_check_and_consume(const hid_keyboard_report_t *report);

/*
 * Get the currently active target index (0 to OMNIHID_MAX_TARGETS-1).
 */
uint8_t target_switcher_get_active(void);

#endif /* TARGET_SWITCHER_H */
