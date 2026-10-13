/*
 * test_scroll_filter.c -- scroll axis conditioning.
 *
 * The input is a TRACKBALL: ~165 reports/sec of +/-1, where each unit is a
 * fraction of a line of ball rotation -- not a detent meaning "one line".
 * Treating it as detents made scrolling too weak to use; runaway_* guards the
 * original bug (a page thrown to its end) while the scaling tests guard the
 * fix for the weakness that followed.
 */

#include "unity.h"
#include "core/scroll_filter.h"

/* Ball reports arrive every 4-8ms on this device. */
#define DT 6

static uint32_t s_now;
static int      saved_calls;
static uint8_t  saved_level;

static void mock_save(uint8_t level, void *ctx)
{
    (void)ctx;
    saved_calls++;
    saved_level = level;
}

void setUp(void)
{
    saved_calls = 0;
    saved_level = 0;
    scroll_filter_init(SCROLL_LEVEL_DEFAULT, mock_save, NULL);
    scroll_filter_reset();
    s_now = 1000;   /* not 0 -- 0 is the "no report yet" sentinel */
}

void tearDown(void) {}

static int16_t feed(int8_t w)
{
    int16_t out = scroll_filter_step(w, s_now);
    s_now += DT;
    return out;
}

static int drain(int8_t w, int n)
{
    int total = 0;
    for (int i = 0; i < n; i++) total += feed(w);
    return total;
}

/* ---------------- the level dial ---------------- */

static void test_init_uses_stored_level(void)
{
    scroll_filter_init(20, mock_save, NULL);
    TEST_ASSERT_EQUAL_UINT8(20, scroll_filter_get_level());
}

static void test_init_falls_back_when_unset(void)
{
    /* Unset NVS reads as 0. */
    scroll_filter_init(0, mock_save, NULL);
    TEST_ASSERT_EQUAL_UINT8(SCROLL_LEVEL_DEFAULT, scroll_filter_get_level());
}

static void test_init_falls_back_when_corrupt(void)
{
    scroll_filter_init(200, mock_save, NULL);
    TEST_ASSERT_EQUAL_UINT8(SCROLL_LEVEL_DEFAULT, scroll_filter_get_level());
}

static void test_step_up_and_down(void)
{
    scroll_filter_step_level(+1);
    TEST_ASSERT_EQUAL_UINT8(SCROLL_LEVEL_DEFAULT + 1, scroll_filter_get_level());
    scroll_filter_step_level(-1);
    TEST_ASSERT_EQUAL_UINT8(SCROLL_LEVEL_DEFAULT, scroll_filter_get_level());
}

static void test_step_holds_at_end_stops(void)
{
    for (int i = 0; i < 200; i++) scroll_filter_step_level(-1);
    TEST_ASSERT_EQUAL_UINT8(SCROLL_LEVEL_MIN, scroll_filter_get_level());
    for (int i = 0; i < 400; i++) scroll_filter_step_level(+1);
    TEST_ASSERT_EQUAL_UINT8(SCROLL_LEVEL_MAX, scroll_filter_get_level());
}

static void test_no_save_when_level_unchanged(void)
{
    /* Sitting on an end stop must not write flash on every keypress. */
    scroll_filter_set_level(SCROLL_LEVEL_MIN);
    int after = saved_calls;
    scroll_filter_step_level(-1);
    scroll_filter_step_level(-1);
    TEST_ASSERT_EQUAL_INT(after, saved_calls);
}

static void test_reset_returns_to_default(void)
{
    scroll_filter_set_level(SCROLL_LEVEL_MAX);
    scroll_filter_reset_level();
    TEST_ASSERT_EQUAL_UINT8(SCROLL_LEVEL_DEFAULT, scroll_filter_get_level());
}

static void test_level_change_is_saved(void)
{
    scroll_filter_step_level(+1);
    TEST_ASSERT_EQUAL_INT(1, saved_calls);
    TEST_ASSERT_EQUAL_UINT8(SCROLL_LEVEL_DEFAULT + 1, saved_level);
}

/* ---------------- scaling ---------------- */

static void test_default_level_is_one_to_one(void)
{
    /* The whole point of the trackball fix: at the default, ball rotation
     * reaches the host at its own resolution rather than a quarter of it. */
    TEST_ASSERT_EQUAL_INT(30, drain(1, 30));
}

static void test_higher_level_scrolls_further_for_the_same_motion(void)
{
    scroll_filter_set_level(SCROLL_SCALE * 2);   /* 2x */
    TEST_ASSERT_EQUAL_INT(60, drain(1, 30));
}

static void test_lower_level_scrolls_less_for_the_same_motion(void)
{
    scroll_filter_set_level(SCROLL_SCALE / 2);   /* 0.5x */
    TEST_ASSERT_EQUAL_INT(15, drain(1, 30));
}

static void test_slow_rotation_is_carried_not_rounded_away(void)
{
    /* At a quarter rate, four reports must still produce one unit -- rounding
     * each report to zero independently is how fine scrolling dies. */
    scroll_filter_set_level(SCROLL_SCALE / 4);
    TEST_ASSERT_EQUAL_INT(1, drain(1, 4));
}

static void test_scrolls_down_as_well_as_up(void)
{
    TEST_ASSERT_EQUAL_INT(-30, drain(-1, 30));
}

static void test_minimum_level_still_scrolls_eventually(void)
{
    /* A dial position that silently does nothing is a broken end stop. */
    scroll_filter_set_level(SCROLL_LEVEL_MIN);
    TEST_ASSERT_TRUE(drain(1, SCROLL_SCALE * 2) > 0);
}

static void test_zero_input_emits_nothing(void)
{
    TEST_ASSERT_EQUAL_INT(0, drain(0, 50));
}

/* ---------------- the runaway ---------------- */

static void test_runaway_saturated_report_cannot_buy_later_scroll(void)
{
    feed(127);
    TEST_ASSERT_EQUAL_INT(0, drain(0, 200));
}

static void test_runaway_burst_cannot_buy_later_scroll(void)
{
    for (int i = 0; i < 20; i++) feed((int8_t)(i % 2 ? 125 : -118));
    TEST_ASSERT_EQUAL_INT(0, drain(0, 500));
}

static void test_implausible_reports_emit_nothing(void)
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

static void test_real_rotation_is_not_counted_as_rejects(void)
{
    uint32_t before = scroll_filter_rejected();
    drain(1, 20);
    drain(-1, 20);
    TEST_ASSERT_EQUAL_UINT32(before, scroll_filter_rejected());
}

static void test_a_burst_does_not_disturb_the_scroll_around_it(void)
{
    int total = 0;
    total += drain(1, 10);
    total += drain(127, 5);      /* burst */
    total += drain(1, 10);
    TEST_ASSERT_EQUAL_INT(20, total);
}

/* ---------------- carry hygiene ---------------- */

static void test_carry_is_dropped_after_an_idle_gap(void)
{
    scroll_filter_set_level(SCROLL_SCALE / 4);
    drain(1, 3);                        /* bank a partial unit */
    s_now += SCROLL_IDLE_MS + 1 - DT;   /* gesture ends */
    TEST_ASSERT_EQUAL_INT16(0, feed(1));
}

static void test_carry_survives_a_gap_shorter_than_idle(void)
{
    scroll_filter_set_level(SCROLL_SCALE / 4);
    drain(1, 3);
    s_now += SCROLL_IDLE_MS - 1 - DT;   /* same gesture */
    TEST_ASSERT_EQUAL_INT16(1, feed(1));
}

static void test_reversing_direction_abandons_the_carry(void)
{
    scroll_filter_set_level(SCROLL_SCALE / 4);
    drain(1, 3);
    TEST_ASSERT_EQUAL_INT(-1, drain(-1, 4));
}

static void test_changing_level_drops_stale_carry(void)
{
    /* The carry was measured in the old level's units. */
    scroll_filter_set_level(SCROLL_SCALE / 4);
    drain(1, 3);
    scroll_filter_set_level(SCROLL_SCALE);
    TEST_ASSERT_EQUAL_INT16(1, feed(1));   /* 1:1, not 1 plus stale carry */
}

static void test_reset_drops_the_carry(void)
{
    scroll_filter_set_level(SCROLL_SCALE / 4);
    drain(1, 3);
    scroll_filter_reset();
    TEST_ASSERT_EQUAL_INT16(0, feed(1));
}

static void test_survives_millisecond_clock_wraparound(void)
{
    scroll_filter_set_level(SCROLL_SCALE / 4);
    s_now = 0xFFFFFFF0u;
    drain(1, 3);
    TEST_ASSERT_EQUAL_INT16(1, feed(1));
}

int main(void)
{
    UNITY_BEGIN();
    RUN_TEST(test_init_uses_stored_level);
    RUN_TEST(test_init_falls_back_when_unset);
    RUN_TEST(test_init_falls_back_when_corrupt);
    RUN_TEST(test_step_up_and_down);
    RUN_TEST(test_step_holds_at_end_stops);
    RUN_TEST(test_no_save_when_level_unchanged);
    RUN_TEST(test_reset_returns_to_default);
    RUN_TEST(test_level_change_is_saved);

    RUN_TEST(test_default_level_is_one_to_one);
    RUN_TEST(test_higher_level_scrolls_further_for_the_same_motion);
    RUN_TEST(test_lower_level_scrolls_less_for_the_same_motion);
    RUN_TEST(test_slow_rotation_is_carried_not_rounded_away);
    RUN_TEST(test_scrolls_down_as_well_as_up);
    RUN_TEST(test_minimum_level_still_scrolls_eventually);
    RUN_TEST(test_zero_input_emits_nothing);

    RUN_TEST(test_runaway_saturated_report_cannot_buy_later_scroll);
    RUN_TEST(test_runaway_burst_cannot_buy_later_scroll);
    RUN_TEST(test_implausible_reports_emit_nothing);
    RUN_TEST(test_implausible_reports_are_counted);
    RUN_TEST(test_real_rotation_is_not_counted_as_rejects);
    RUN_TEST(test_a_burst_does_not_disturb_the_scroll_around_it);

    RUN_TEST(test_carry_is_dropped_after_an_idle_gap);
    RUN_TEST(test_carry_survives_a_gap_shorter_than_idle);
    RUN_TEST(test_reversing_direction_abandons_the_carry);
    RUN_TEST(test_changing_level_drops_stale_carry);
    RUN_TEST(test_reset_drops_the_carry);
    RUN_TEST(test_survives_millisecond_clock_wraparound);
    return UNITY_END();
}
