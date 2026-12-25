/*
 * mic_chords.h -- Keyboard chords that control the OmniMic microphone.
 *
 *     LAlt+Shift+1..4   pin the microphone to slot 0..3
 *     LAlt+Shift+0      the microphone follows the keyboard target again
 *     LAlt+Shift+M      toggle microphone mute
 *
 * "Shift" is either Shift key. None of these touch the keyboard target; LAlt+1-4
 * without Shift stays with target_switcher.
 *
 * SERIAL LOG INTERFACE (stable -- the OmniMic router on the Mac tails the log).
 * The device only announces the request. Each press prints exactly one line, at
 * INFO level whether or not diagnostics are on, with one of these payloads:
 *
 *     OMNIMIC cmd=pin slot=N      (N = 0..3)
 *     OMNIMIC cmd=follow
 *     OMNIMIC cmd=mute-toggle
 *
 * The same router reads slot changes from this log, so a payload must never
 * contain anything tools/omnimic-rs/crates/omnimic/src/slot_fsm.rs matches on.
 *
 * Chords fire on PRESS: a held key, a repeated report, or modifiers added to a
 * key that is already down do not fire.
 *
 * A chord key is hidden from the computer from the moment it is down together
 * with the modifiers until it is released, even if the modifiers go up first.
 * Everything else in the report, modifiers included, is still forwarded, so
 * nothing gets stuck on the computer.
 *
 * No ESP-IDF includes -- compiles with plain gcc for host-based testing.
 */
#ifndef MIC_CHORDS_H
#define MIC_CHORDS_H

#include "core/hid_event.h"

/* Called once per chord press with one of the payloads above (a static string).
 * Runs on the keyboard report path, so it must not block. */
typedef void (*mic_chords_cb_t)(const char *payload, void *ctx);

/* Set the callback (may be NULL) and forget all held keys. */
void mic_chords_init(mic_chords_cb_t on_command, void *ctx);

/*
 * Run a keyboard report through the chords: fires the callback for each newly
 * pressed chord and removes hidden keys from the report in place. The caller
 * passes on what is left.
 */
void mic_chords_filter(hid_keyboard_report_t *report);

/*
 * Track a report that another layer (settings mode) has consumed. Never fires,
 * but keeps the held keys current, so that a key pressed there is not taken for
 * a new press afterwards.
 */
void mic_chords_observe(const hid_keyboard_report_t *report);

#endif /* MIC_CHORDS_H */
