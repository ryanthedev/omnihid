/*
 * mouse_settings.h -- Pointer sensitivity, adjustable at runtime.
 *
 * Sensitivity is a single level (MOUSE_SENS_MIN..MOUSE_SENS_MAX) rather than a
 * set of independent knobs, so there is exactly one thing for the user to turn.
 * The level drives the whole acceleration curve: it IS the maximum multiplier,
 * and the slow-movement multiplier and the speed at which the curve tops out
 * are derived from it. Deriving them keeps the curve's shape sane at every
 * setting -- a high cap with a low floor would make fine positioning twitchy.
 *
 * The level is fixed-point (see MOUSE_SENS_SCALE), so the multiplier it stands
 * for is fractional and the curve cannot be applied by plain multiplication.
 *
 * Persistence is injected: this module decides when the level changed, the
 * adapter layer decides how to store it (NVS). Keeps core free of ESP-IDF.
 *
 * No ESP-IDF includes -- compiles with plain gcc for host-based testing.
 */
#ifndef MOUSE_SETTINGS_H
#define MOUSE_SETTINGS_H

#include <stdint.h>

/*
 * The level is stored in thirds of a multiplier, not whole multipliers, so one
 * step of the dial is a third of a multiplier. Whole-multiplier steps were too
 * coarse to land on a comfortable setting: at the low end a single step was a
 * 100% change. Everything below counts in these units -- level 15 is 5x.
 */
#define MOUSE_SENS_SCALE    3

#define MOUSE_SENS_MIN      3   /* 1x everywhere -- raw hardware movement */
#define MOUSE_SENS_MAX      36  /* 12x */
#define MOUSE_SENS_DEFAULT  15  /* 5x */

/* Called when the level changes, so the adapter can persist it. */
typedef void (*mouse_settings_save_cb_t)(uint8_t level, void *ctx);

/*
 * Initialize with the level restored from storage (out-of-range values fall
 * back to MOUSE_SENS_DEFAULT, so first boot and corrupt storage both behave).
 * The save callback is NOT invoked during init.
 */
void mouse_settings_init(uint8_t level, mouse_settings_save_cb_t save, void *ctx);

uint8_t mouse_settings_get_level(void);

/* Set/step/reset. Each clamps to range and invokes the save callback only when
 * the value actually changed. */
void mouse_settings_set_level(uint8_t level);
void mouse_settings_step(int delta);
void mouse_settings_reset(void);

/*
 * The acceleration curve: multiplier for a given movement speed, where speed
 * is the magnitude of one input report's delta. The multiplier comes back in
 * MOUSE_SENS_SCALE units, same as the level -- a return of 15 means 5x. It is
 * NOT a whole multiplier and must not be applied to a delta directly; use
 * mouse_settings_accelerate, which handles the fractional part.
 *
 *   speed <= 2      -> floor multiplier (fine positioning stays precise)
 *   speed <  level  -> ramps one whole multiplier per unit of speed
 *   speed >= level  -> level (the cap)
 */
int mouse_settings_factor_scaled(int speed);

/*
 * Carried sub-unit motion, one instance per input stream. Zero-initialize it;
 * mouse_settings_accelerate owns it from then on.
 */
typedef struct {
    int16_t x;
    int16_t y;
} mouse_accel_state_t;

/*
 * Apply the curve to one report's raw delta.
 *
 * Because the multiplier is fractional, dividing back down to whole units
 * discards up to MOUSE_SENS_SCALE-1 of motion per report. At the speeds where
 * fine positioning happens that rounding is most of the movement, so the
 * remainder is carried in *st and folded into the next report -- otherwise a
 * third-of-a-multiplier step would produce no felt difference at all.
 *
 * st must not be NULL. Output is full-resolution (16-bit): fitting motion into
 * the 8-bit BLE wire format belongs to the output adapter.
 */
void mouse_settings_accelerate(int raw_x, int raw_y, mouse_accel_state_t *st,
                               int16_t *out_x, int16_t *out_y);

#endif /* MOUSE_SETTINGS_H */
