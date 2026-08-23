/* scroll_filter.c -- see scroll_filter.h for the rationale. */

#include "core/scroll_filter.h"

static int16_t  s_accum    = 0;   /* sub-tick carry, bounded by SCROLL_CARRY_MAX */
static uint32_t s_last_ms  = 0;   /* time of the last accepted detent, 0 = none */
static uint32_t s_rejected = 0;

void scroll_filter_reset(void)
{
    s_accum   = 0;
    s_last_ms = 0;
}

uint32_t scroll_filter_rejected(void)
{
    return s_rejected;
}

static inline int sign_of(int v)
{
    return (v > 0) - (v < 0);
}

int8_t scroll_filter_step(int8_t raw_wheel, uint32_t now_ms)
{
    /* Not a detent this device can produce. Drop it and keep going -- the
     * carry still ages below, so a burst cannot freeze the idle logic. */
    if (raw_wheel > SCROLL_DETENT_MAX || raw_wheel < -SCROLL_DETENT_MAX) {
        s_rejected++;
        raw_wheel = 0;
    }

    /* Age the carry. A pause long enough to be a separate scroll gesture
     * invalidates the remainder left by the previous one. */
    if (s_last_ms != 0 && (now_ms - s_last_ms) > SCROLL_IDLE_MS) {
        s_accum   = 0;
        s_last_ms = 0;
    }

    if (raw_wheel == 0) {
        return 0;   /* nothing to add, and carry alone never emits */
    }

    /* Reversing direction abandons the carry rather than spending the new
     * detents paying it off -- otherwise the first flick back up feels dead. */
    if (sign_of(raw_wheel) != sign_of(s_accum)) {
        s_accum = 0;
    }
    s_last_ms = now_ms;

    s_accum += raw_wheel;

    int8_t tick = 0;
    if (s_accum >= SCROLL_DIVISOR) {
        tick     =  1;
        s_accum -= SCROLL_DIVISOR;
    } else if (s_accum <= -SCROLL_DIVISOR) {
        tick     = -1;
        s_accum += SCROLL_DIVISOR;
    }

    /* The invariant the runaway bug violated: whatever happens above, no more
     * than one tick's worth of movement is ever left banked. */
    if (s_accum >  SCROLL_CARRY_MAX) s_accum =  SCROLL_CARRY_MAX;
    if (s_accum < -SCROLL_CARRY_MAX) s_accum = -SCROLL_CARRY_MAX;

    return tick;
}
