/*
 * scroll_filter.h -- Conditions both scroll axes between USB in and BLE out.
 *
 * THE INPUT IS A TRACKBALL, NOT A NOTCHED WHEEL. That is the fact the earlier
 * design got wrong and it changes everything downstream. A detented wheel emits
 * a handful of clicks per second and each one means "one line". This ball emits
 * ~165 reports/sec of +/-1 (measured: one every 4-8ms), where each unit is a
 * fraction of a line of rotation. Treating those as detents -- dividing them
 * down and then letting only one leave per BLE packet -- discards most of the
 * motion, which is why scrolling went weak enough to feel broken.
 *
 * So the axis is scaled, not divided: output = input * level / SCROLL_SCALE,
 * with the remainder carried into the next report so slow rotation is not lost
 * to rounding. Same fractional-with-carry arithmetic core/mouse_settings uses
 * for the pointer, and for the same reason.
 *
 * The level is a runtime dial (settings mode, [ and ]) stored in NVS, because
 * the right value is a matter of feel and no amount of reasoning from report
 * rates settles it.
 *
 * Two bounds are load-bearing, both learned from the bug that started this:
 *
 *   Reject:  a report whose magnitude is far past what ball rotation produces
 *            is corruption, not a fast scroll, and scroll damage is cumulative
 *            -- nothing ever scrolls the page back.
 *
 *   Carry:   the remainder is capped at one output unit's worth. A legitimate
 *            stream never holds more than that, so the cap costs nothing and
 *            makes it impossible for one bad report to bank motion that pays
 *            out for seconds afterwards.
 *
 * No ESP-IDF includes -- compiles with plain gcc for host-based testing. Time
 * is injected rather than read, for the same reason.
 */
#ifndef SCROLL_FILTER_H
#define SCROLL_FILTER_H

#include <stdint.h>

/*
 * The level is fixed-point: SCROLL_SCALE units to 1:1. Fine steps matter here
 * because the usable range is narrow -- the difference between "barely moves"
 * and "flies" is well under a factor of two.
 */
#define SCROLL_SCALE        12

#define SCROLL_LEVEL_MIN    1    /* 1/12 of the ball's rotation */
#define SCROLL_LEVEL_MAX    48   /* 4x */
#define SCROLL_LEVEL_DEFAULT 12  /* 1:1 -- the ball's own resolution */

/*
 * Largest |wheel| in one report that ball rotation can produce. The measured
 * device only ever sends 1; the headroom is for a coarser encoder, not for
 * believing a saturated byte.
 */
#define SCROLL_INPUT_MAX    8

/* A gap this long ends a gesture, so leftover carry is dropped rather than
 * paid out into whatever the user does next. */
#define SCROLL_IDLE_MS      200

/* Called when the level changes, so an adapter can persist it. May be NULL. */
typedef void (*scroll_filter_save_cb_t)(uint8_t level, void *ctx);

/* Initialize with the level restored from storage. Out-of-range values (0
 * included, which is what unset NVS reads as) fall back to the default, so
 * first boot and corrupt storage both behave. The callback is NOT invoked. */
void scroll_filter_init(uint8_t level, scroll_filter_save_cb_t save, void *ctx);

uint8_t scroll_filter_get_level(void);

/* Each clamps to range and saves only when the value actually changed. */
void scroll_filter_set_level(uint8_t level);
void scroll_filter_step_level(int delta);
void scroll_filter_reset_level(void);

/*
 * Feed both axes with the same timestamp. They share the speed level and
 * keep independent remainders, gesture timers and rejection counts.
 * scroll_filter_step handles vertical wheel. Positive pan moves right.
 * now_ms is a millisecond clock; only differences matter, so any epoch works.
 */
int16_t scroll_filter_step(int8_t raw_wheel, uint32_t now_ms);
int16_t scroll_filter_step_pan(int8_t raw_pan, uint32_t now_ms);

/* Drop carry. For disconnect and target switch: banked motion belongs to the
 * target that produced it and must not land on the next one. */
void scroll_filter_reset(void);

/* Reports rejected as implausible -- the diagnostic that says whether corrupt
 * wheel bytes are actually arriving. */
uint32_t scroll_filter_rejected(void);
uint32_t scroll_filter_pan_rejected(void);

#endif /* SCROLL_FILTER_H */
