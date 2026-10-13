/* scroll_filter.c -- see scroll_filter.h for the rationale. */

#include "core/scroll_filter.h"
#include <stddef.h>

static uint8_t  s_level    = SCROLL_LEVEL_DEFAULT;
static int32_t  s_carry    = 0;   /* sub-unit remainder, bounded */
static uint32_t s_last_ms  = 0;   /* last accepted report, 0 = none */
static uint32_t s_rejected = 0;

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
    s_carry    = 0;
    s_last_ms  = 0;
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
    s_carry = 0;

    if (s_save != NULL) {
        s_save(s_level, s_save_ctx);
    }
}

void scroll_filter_set_level(uint8_t level)   { apply_level((int)level); }
void scroll_filter_step_level(int delta)      { apply_level((int)s_level + delta); }
void scroll_filter_reset_level(void)          { apply_level(SCROLL_LEVEL_DEFAULT); }

void scroll_filter_reset(void)
{
    s_carry   = 0;
    s_last_ms = 0;
}

uint32_t scroll_filter_rejected(void)
{
    return s_rejected;
}

int16_t scroll_filter_step(int8_t raw_wheel, uint32_t now_ms)
{
    /* Not rotation this device can produce. Drop it, but fall through so the
     * carry still ages -- a burst must not freeze the idle logic. */
    if (raw_wheel > SCROLL_INPUT_MAX || raw_wheel < -SCROLL_INPUT_MAX) {
        s_rejected++;
        raw_wheel = 0;
    }

    if (s_last_ms != 0 && (now_ms - s_last_ms) > SCROLL_IDLE_MS) {
        s_carry   = 0;
        s_last_ms = 0;
    }

    if (raw_wheel == 0) {
        return 0;
    }

    /* Reversing abandons the carry rather than spending the new rotation
     * paying it off -- otherwise the first move back up feels dead. */
    if ((raw_wheel > 0) != (s_carry >= 0)) {
        s_carry = 0;
    }
    s_last_ms = now_ms;

    /* Scale with the remainder carried, so slow rotation is not rounded away
     * at exactly the speeds where fine positioning happens. */
    int32_t scaled = (int32_t)raw_wheel * (int32_t)s_level + s_carry;
    int16_t out    = (int16_t)(scaled / SCROLL_SCALE);
    s_carry        = scaled % SCROLL_SCALE;

    /* Never bank more than one output unit's worth. A legitimate stream never
     * exceeds this, so it costs nothing and makes a runaway impossible. */
    if (s_carry >=  SCROLL_SCALE) s_carry =  SCROLL_SCALE - 1;
    if (s_carry <= -SCROLL_SCALE) s_carry = -(SCROLL_SCALE - 1);

    return out;
}
