/*
 * test_scroll_filter.c -- scroll wheel conditioning.
 *
 * The bug these exist for: the page randomly scrolling to the very top or
 * bottom while the user was scrolling normally. The wheel divider banked its
 * remainder without limit, so one corrupt report could buy hundreds of ticks
 * that paid out one per USB report afterwards. runaway_* below is the
 * regression guard; the rest pin the behaviour that had to survive the fix.
 */

#include "unity.h"
#include "core/scroll_filter.h"

/* Reports arrive at ~50Hz on this device (20ms). */
#define DT 20

static uint32_t s_now;

void setUp(void)
{
    scroll_filter_reset();
    s_now = 1000;   /* not 0 -- 0 is the "no detent yet" sentinel */
}

void tearDown(void) {}

/* Feed one report and advance the clock. */
static int8_t feed(int8_t w)
{
    int8_t t = scroll_filter_step(w, s_now);
    s_now += DT;
    return t;
}

/* Sum the ticks emitted by n reports of the same wheel value. */
static int drain(int8_t w, int n)
{
    int total = 0;
    for (int i = 0; i < n; i++) total += feed(w);
    return total;
}

/* ---------------- normal scrolling ---------------- */

static void test_divides_detents_by_the_divisor(void)
{
    /* SCROLL_DIVISOR raw detents make exactly one tick. */
    for (int i = 0; i < SCROLL_DIVISOR - 1; i++) {
        TEST_ASSERT_EQUAL_INT8(0, feed(1));
    }
    TEST_ASSERT_EQUAL_INT8(1, feed(1));
}

static void test_scrolls_down_as_well_as_up(void)
{
    TEST_ASSERT_EQUAL_INT(-1, drain(-1, SCROLL_DIVISOR));
}

static void test_steady_scrolling_holds_its_rate(void)
{
    /* 40 detents must produce 40/DIVISOR ticks -- no drift, no loss. */
    TEST_ASSERT_EQUAL_INT(40 / SCROLL_DIVISOR, drain(1, 40));
}

static void test_never_emits_more_than_one_tick_per_report(void)
{
    for (int i = 0; i < 20; i++) {
        int8_t t = feed(SCROLL_DETENT_MAX);
        TEST_ASSERT_TRUE(t <= 1 && t >= -1);
    }
}

static void test_zero_wheel_emits_nothing(void)
{
    TEST_ASSERT_EQUAL_INT(0, drain(0, 50));
}

/* ---------------- the runaway ---------------- */

static void test_runaway_saturated_report_cannot_buy_later_ticks(void)
{
    /* The exact shape of the bug: one saturated byte, then the user stops
     * touching the wheel while still moving the mouse. Before the fix this
     * paid out ~31 ticks. It must now pay out none. */
    feed(127);
    TEST_ASSERT_EQUAL_INT(0, drain(0, 200));
}

static void test_runaway_glitch_burst_cannot_buy_later_ticks(void)
{
    /* ~20 incoherent reports, the measured burst length, signs thrashing. */
    for (int i = 0; i < 20; i++) feed((int8_t)(i % 2 ? 125 : -118));
    TEST_ASSERT_EQUAL_INT(0, drain(0, 500));
}

static void test_implausible_reports_emit_nothing_at_all(void)
{
    TEST_ASSERT_EQUAL_INT(0, drain(60, 30));
    TEST_ASSERT_EQUAL_INT(0, drain(-127, 30));
}

static void test_implausible_reports_are_counted(void)
{
    uint32_t before = scroll_filter_rejected();
    feed(100);
    feed(-100);
    TEST_ASSERT_EQUAL_UINT32(before + 2, scroll_filter_rejected());
}

static void test_real_detents_are_not_counted_as_rejects(void)
{
    uint32_t before = scroll_filter_rejected();
    drain(1, 20);
    drain(-1, 20);
    drain(0, 20);
    TEST_ASSERT_EQUAL_UINT32(before, scroll_filter_rejected());
}

static void test_a_burst_does_not_disturb_the_scroll_around_it(void)
{
    /* Garbage in the middle of a real scroll must cost nothing but itself:
     * 8 good detents still make 8/DIVISOR ticks. */
    int total = 0;
    total += drain(1, 4);
    total += drain(127, 5);      /* burst */
    total += drain(1, 4);
    TEST_ASSERT_EQUAL_INT(8 / SCROLL_DIVISOR, total);
}

/* ---------------- carry hygiene ---------------- */

static void test_carry_is_dropped_after_an_idle_gap(void)
{
    drain(1, SCROLL_DIVISOR - 1);       /* bank a partial tick */
    s_now += SCROLL_IDLE_MS + 1 - DT;   /* gap of IDLE+1 since that detent */
    /* The gesture ended, so the next lone detent starts from zero and must
     * NOT complete the abandoned tick. */
    TEST_ASSERT_EQUAL_INT8(0, feed(1));
}

static void test_carry_survives_a_gap_shorter_than_idle(void)
{
    drain(1, SCROLL_DIVISOR - 1);
    s_now += SCROLL_IDLE_MS - 1 - DT;   /* gap of IDLE-1: same gesture */
    TEST_ASSERT_EQUAL_INT8(1, feed(1));
}

static void test_reversing_direction_abandons_the_carry(void)
{
    drain(1, SCROLL_DIVISOR - 1);       /* nearly a tick upward */
    /* Scrolling back down must not spend its first detents cancelling that. */
    TEST_ASSERT_EQUAL_INT(-1, drain(-1, SCROLL_DIVISOR));
}

static void test_reset_drops_the_carry(void)
{
    drain(1, SCROLL_DIVISOR - 1);
    scroll_filter_reset();
    TEST_ASSERT_EQUAL_INT8(0, feed(1));
}

static void test_reset_after_a_burst_leaves_nothing_banked(void)
{
    drain(127, 10);
    scroll_filter_reset();
    TEST_ASSERT_EQUAL_INT(0, drain(0, 100));
}

/* ---------------- clock robustness ---------------- */

static void test_survives_millisecond_clock_wraparound(void)
{
    /* esp_timer ms truncated to uint32 wraps after ~49 days. Unsigned
     * subtraction still yields the true delta, so scrolling must not break. */
    s_now = 0xFFFFFFF0u;
    drain(1, SCROLL_DIVISOR - 1);
    TEST_ASSERT_EQUAL_INT8(1, feed(1));   /* wrapped mid-gesture, carry kept */
}

int main(void)
{
    UNITY_BEGIN();
    RUN_TEST(test_divides_detents_by_the_divisor);
    RUN_TEST(test_scrolls_down_as_well_as_up);
    RUN_TEST(test_steady_scrolling_holds_its_rate);
    RUN_TEST(test_never_emits_more_than_one_tick_per_report);
    RUN_TEST(test_zero_wheel_emits_nothing);
    RUN_TEST(test_runaway_saturated_report_cannot_buy_later_ticks);
    RUN_TEST(test_runaway_glitch_burst_cannot_buy_later_ticks);
    RUN_TEST(test_implausible_reports_emit_nothing_at_all);
    RUN_TEST(test_implausible_reports_are_counted);
    RUN_TEST(test_real_detents_are_not_counted_as_rejects);
    RUN_TEST(test_a_burst_does_not_disturb_the_scroll_around_it);
    RUN_TEST(test_carry_is_dropped_after_an_idle_gap);
    RUN_TEST(test_carry_survives_a_gap_shorter_than_idle);
    RUN_TEST(test_reversing_direction_abandons_the_carry);
    RUN_TEST(test_reset_drops_the_carry);
    RUN_TEST(test_reset_after_a_burst_leaves_nothing_banked);
    RUN_TEST(test_survives_millisecond_clock_wraparound);
    return UNITY_END();
}
