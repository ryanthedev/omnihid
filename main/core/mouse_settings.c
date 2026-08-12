/*
 * mouse_settings.c -- Pointer sensitivity level and acceleration curve.
 */
#include "core/mouse_settings.h"
#include <stddef.h>

/* Speed at or below which movement is treated as fine positioning. */
#define SLOW_SPEED  2

/* The floor multiplier is this fraction of the cap. A curve-shape constant --
 * unrelated to MOUSE_SENS_SCALE, which happens to share the value. */
#define FLOOR_FRACTION  3

static uint8_t                  s_level = MOUSE_SENS_DEFAULT;
static mouse_settings_save_cb_t s_save;
static void                    *s_save_ctx;

static uint8_t clamp_level(uint8_t level)
{
    if (level < MOUSE_SENS_MIN || level > MOUSE_SENS_MAX) {
        return MOUSE_SENS_DEFAULT;
    }
    return level;
}

void mouse_settings_init(uint8_t level, mouse_settings_save_cb_t save, void *ctx)
{
    s_level    = clamp_level(level);
    s_save     = save;
    s_save_ctx = ctx;
}

uint8_t mouse_settings_get_level(void)
{
    return s_level;
}

void mouse_settings_set_level(uint8_t level)
{
    /* Out-of-range here means a step past an end stop -- hold at the end stop
     * rather than snapping back to the default, which is what clamp_level does
     * for storage values. */
    if (level < MOUSE_SENS_MIN) {
        level = MOUSE_SENS_MIN;
    } else if (level > MOUSE_SENS_MAX) {
        level = MOUSE_SENS_MAX;
    }

    if (level == s_level) {
        return;   /* no change -- do not spend a flash write */
    }

    s_level = level;
    if (s_save != NULL) {
        s_save(s_level, s_save_ctx);
    }
}

void mouse_settings_step(int delta)
{
    int next = (int)s_level + delta;
    if (next < MOUSE_SENS_MIN) {
        next = MOUSE_SENS_MIN;
    } else if (next > MOUSE_SENS_MAX) {
        next = MOUSE_SENS_MAX;
    }
    mouse_settings_set_level((uint8_t)next);
}

void mouse_settings_reset(void)
{
    mouse_settings_set_level(MOUSE_SENS_DEFAULT);
}

int mouse_settings_factor_scaled(int speed)
{
    int cap = (int)s_level;   /* scaled: the level IS the maximum multiplier */

    /* Floor rises with the cap so the curve keeps its shape: a 12x cap over a
     * 1x floor would be unusable for fine work. */
    int floor_factor = MOUSE_SENS_SCALE + cap / FLOOR_FRACTION;
    if (floor_factor > cap) {
        floor_factor = cap;
    }

    if (speed <= SLOW_SPEED) {
        return floor_factor;
    }

    /* The ramp is one whole multiplier per unit of speed -- the step size got
     * finer, the curve's steepness did not. */
    int factor = floor_factor + (speed - SLOW_SPEED) * MOUSE_SENS_SCALE;
    return (factor > cap) ? cap : factor;
}

void mouse_settings_accelerate(int raw_x, int raw_y, mouse_accel_state_t *st,
                               int16_t *out_x, int16_t *out_y)
{
    /* Dominant axis plus half the other -- a cheap integer stand-in for vector
     * magnitude, so diagonal motion accelerates like straight motion does. */
    int abs_x = (raw_x < 0) ? -raw_x : raw_x;
    int abs_y = (raw_y < 0) ? -raw_y : raw_y;
    int speed = (abs_x > abs_y) ? abs_x + (abs_y >> 1)
                                : abs_y + (abs_x >> 1);

    int factor = mouse_settings_factor_scaled(speed);

    int scaled_x = raw_x * factor + st->x;
    int scaled_y = raw_y * factor + st->y;

    /* Truncation is toward zero on both signs, so the remainder keeps the sign
     * of the motion and a leftward carry can never nudge the pointer right. */
    int whole_x = scaled_x / MOUSE_SENS_SCALE;
    int whole_y = scaled_y / MOUSE_SENS_SCALE;

    st->x = (int16_t)(scaled_x - whole_x * MOUSE_SENS_SCALE);
    st->y = (int16_t)(scaled_y - whole_y * MOUSE_SENS_SCALE);

    *out_x = (int16_t)whole_x;
    *out_y = (int16_t)whole_y;
}
