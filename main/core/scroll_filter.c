/* scroll_filter.c -- see scroll_filter.h for the rationale. */

#include "core/scroll_filter.h"
#include <stddef.h>

typedef struct {
    int32_t carry;
    uint32_t last_ms;
    uint32_t rejected;
} scroll_axis_t;

static uint8_t s_level = SCROLL_LEVEL_DEFAULT;
static scroll_axis_t s_wheel, s_pan;

static scroll_filter_save_cb_t s_save;
static void                   *s_save_ctx;

static uint8_t clamp_level(uint8_t level)
{
    if (level < SCROLL_LEVEL_MIN || level > SCROLL_LEVEL_MAX) {
        return SCROLL_LEVEL_DEFAULT;
    }
    return level;
}

void scroll_filter_init(uint8_t level, scroll_filter_save_cb_t save, void *ctx)
{
    s_level    = clamp_level(level);
    scroll_filter_reset();
    s_save     = save;
    s_save_ctx = ctx;
}

uint8_t scroll_filter_get_level(void)
{
    return s_level;
}

static void apply_level(int level)
{
    if (level < SCROLL_LEVEL_MIN) level = SCROLL_LEVEL_MIN;
    if (level > SCROLL_LEVEL_MAX) level = SCROLL_LEVEL_MAX;

    if ((uint8_t)level == s_level) {
        return;   /* no save on a no-op, so an end stop does not write flash */
    }
    s_level = (uint8_t)level;

    /* The carry was measured in the old level's units; keeping it would spend
     * it at the new rate. */
    s_wheel.carry = s_pan.carry = 0;

    if (s_save != NULL) {
        s_save(s_level, s_save_ctx);
    }
}

void scroll_filter_set_level(uint8_t level)   { apply_level((int)level); }
void scroll_filter_step_level(int delta)      { apply_level((int)s_level + delta); }
void scroll_filter_reset_level(void)          { apply_level(SCROLL_LEVEL_DEFAULT); }

void scroll_filter_reset(void)
{
    s_wheel.carry = s_pan.carry = 0;
    s_wheel.last_ms = s_pan.last_ms = 0;
}

uint32_t scroll_filter_rejected(void)
{
    return s_wheel.rejected;
}

uint32_t scroll_filter_pan_rejected(void)
{
    return s_pan.rejected;
}

static int16_t step_axis(scroll_axis_t *axis, int8_t raw, uint32_t now_ms)
{
    /* Not rotation this device can produce. Drop it, but fall through so the
     * carry still ages -- a burst must not freeze the idle logic. */
    if (raw > SCROLL_INPUT_MAX || raw < -SCROLL_INPUT_MAX) {
        axis->rejected++;
        raw = 0;
    }

    if (axis->last_ms != 0 && (now_ms - axis->last_ms) > SCROLL_IDLE_MS) {
        axis->carry   = 0;
        axis->last_ms = 0;
    }

    if (raw == 0) {
        return 0;
    }

    /* Reversing abandons the carry rather than spending the new rotation
     * paying it off -- otherwise the first move back up feels dead. */
    if ((raw > 0) != (axis->carry >= 0)) {
        axis->carry = 0;
    }
    axis->last_ms = now_ms;

    /* Scale with the remainder carried, so slow rotation is not rounded away
     * at exactly the speeds where fine positioning happens. */
    int32_t scaled = (int32_t)raw * (int32_t)s_level + axis->carry;
    int16_t out    = (int16_t)(scaled / SCROLL_SCALE);
    /* The signed remainder has magnitude strictly below SCROLL_SCALE. */
    axis->carry = scaled % SCROLL_SCALE;

    return out;
}

int16_t scroll_filter_step(int8_t raw_wheel, uint32_t now_ms)
{
    return step_axis(&s_wheel, raw_wheel, now_ms);
}

int16_t scroll_filter_step_pan(int8_t raw_pan, uint32_t now_ms)
{
    return step_axis(&s_pan, raw_pan, now_ms);
}
