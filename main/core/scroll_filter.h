/*
 * scroll_filter.h -- Conditions the scroll wheel between USB in and BLE out.
 *
 * The wheel needs its own filter for a reason the pointer does not: it is the
 * only axis whose garbage is CUMULATIVE. A bogus X delta moves the cursor once
 * and the next real report corrects it; a bogus wheel delta scrolls the
 * document and nothing ever scrolls it back. So the wheel path has to reject
 * bad input rather than ride it out, and it must never bank more movement than
 * it can justify.
 *
 * Two measured facts from hardware drive the design:
 *
 *   1. This mouse emits exactly +/-1 per detent, every time (serial capture,
 *      2026-07-23). A wheel byte outside a small band is therefore not a fast
 *      scroll -- there is no such thing on this device -- it is corruption.
 *
 *   2. The optical sensor intermittently sprays ~20 incoherent reports over
 *      ~300ms. The pointer path already suppresses those, but it forwards the
 *      rest of the report untouched, so whatever lands in the wheel byte
 *      during a burst goes straight to the host.
 *
 * The accumulator that turns raw detents into emitted ticks is the part that
 * made this violent rather than merely wrong. It divides input by
 * SCROLL_DIVISOR, and it used to bank the remainder without limit: one
 * saturated report banked enough to pay out a tick per USB report for several
 * seconds, which is what sent the page to the bottom. The carry is now capped
 * at SCROLL_DIVISOR-1 -- the most a legitimate stream can ever hold -- which
 * costs nothing in normal scrolling and makes runaway structurally impossible.
 *
 * No ESP-IDF includes -- compiles with plain gcc for host-based testing. Time
 * is injected rather than read, for the same reason.
 */
#ifndef SCROLL_FILTER_H
#define SCROLL_FILTER_H

#include <stdint.h>

/*
 * Largest |wheel| in one report that could have come from a physical detent.
 * The measured device only ever sends 1; the headroom is for a higher
 * resolution encoder, not for believing a saturated byte.
 */
#define SCROLL_DETENT_MAX   4

/* Raw detents per emitted tick. Sets scroll speed: lower is faster. */
#define SCROLL_DIVISOR      4

/*
 * Most carry the divider can legitimately hold. A stream of in-range detents
 * never leaves more than this behind, so clamping here is a no-op on real
 * input and a hard stop on anything else.
 */
#define SCROLL_CARRY_MAX    (SCROLL_DIVISOR - 1)

/* A gap between detents this long means a scroll ended; stale carry is dropped
 * rather than being paid out into whatever the user does next. */
#define SCROLL_IDLE_MS      200

/*
 * Feed one report's wheel byte, get back the tick to send (-1, 0 or +1).
 * now_ms is a millisecond clock; only differences matter, so any epoch works.
 */
int8_t scroll_filter_step(int8_t raw_wheel, uint32_t now_ms);

/* Drop all carry. For disconnect and target switch: banked motion belongs to
 * the target that produced it and must not land on the next one. */
void scroll_filter_reset(void);

/* Count of reports rejected as implausible -- the diagnostic that says whether
 * corrupt wheel bytes are actually arriving, which was never instrumented. */
uint32_t scroll_filter_rejected(void);

#endif /* SCROLL_FILTER_H */
