/*
 * diag.h -- Runtime on/off switch for the verbose diagnostic logging.
 *
 * The diagnostics that find bugs on this board are far too noisy to leave on:
 * the glitch dump alone prints ~100 lines per burst, and at 115200 baud a
 * chatty mouse path is itself capable of changing the timing it is trying to
 * measure. Compiling them out behind a #define means every experiment costs a
 * rebuild and a reflash, and the interesting events are rare and unpredictable
 * -- by the time the board is back on the cable the moment has passed.
 *
 * So the switch is a runtime one, thrown from the keyboard (settings mode, L).
 * Turn it on when something looks wrong, catch it, turn it off.
 *
 * Default is OFF, and the state is deliberately NOT persisted: a diagnostic
 * mode that survives a reboot is one that gets left on by accident.
 *
 * No ESP-IDF includes -- compiles with plain gcc for host-based testing.
 */
#ifndef DIAG_H
#define DIAG_H

#include <stdbool.h>

/* Called whenever the state changes, so an adapter can announce it. May be
 * NULL. Not called by diag_init itself. */
typedef void (*diag_change_cb_t)(bool enabled, void *ctx);

void diag_init(diag_change_cb_t on_change, void *ctx);

void diag_toggle(void);
void diag_set(bool enabled);

/* Hot path: every gated log site calls this per report, so it stays trivial. */
bool diag_enabled(void);

#endif /* DIAG_H */
