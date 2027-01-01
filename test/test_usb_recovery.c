/*
 * test_usb_recovery.c -- when to power-cycle the USB port at boot.
 *
 * The field failure: after a target switch the hub (address 1) came back but
 * the keyboard behind it never did, with nothing logged, until a power-off.
 * These pin the policy: recover only that case, wait long enough not to
 * fight a slow but healthy enumeration, and never loop.
 */

#include "unity.h"
#include "core/usb_recovery.h"

static usb_recovery_t r;

void setUp(void)    { usb_recovery_init(&r, 1000); }
void tearDown(void) { }

void test_keyboard_arriving_finishes_without_a_cycle(void)
{
    TEST_ASSERT_EQUAL(USB_RECOVERY_WAIT, usb_recovery_poll(&r, 1500, false, 1));
    TEST_ASSERT_EQUAL(USB_RECOVERY_DONE, usb_recovery_poll(&r, 1600, true, 2));
    /* and stays done, even if the keyboard is unplugged later */
    TEST_ASSERT_EQUAL(USB_RECOVERY_DONE, usb_recovery_poll(&r, 99000, false, 1));
}

void test_hub_without_keyboard_is_given_the_full_wait(void)
{
    TEST_ASSERT_EQUAL(USB_RECOVERY_WAIT,
                      usb_recovery_poll(&r, 1000 + USB_RECOVERY_WAIT_MS - 1, false, 1));
}

/* The field failure itself. */
void test_hub_without_keyboard_after_the_wait_cycles_the_port(void)
{
    TEST_ASSERT_EQUAL(USB_RECOVERY_CYCLE,
                      usb_recovery_poll(&r, 1000 + USB_RECOVERY_WAIT_MS, false, 1));
}

void test_wait_restarts_after_each_cycle(void)
{
    uint32_t t = 1000 + USB_RECOVERY_WAIT_MS;
    TEST_ASSERT_EQUAL(USB_RECOVERY_CYCLE, usb_recovery_poll(&r, t, false, 1));
    TEST_ASSERT_EQUAL(USB_RECOVERY_WAIT,
                      usb_recovery_poll(&r, t + USB_RECOVERY_WAIT_MS - 1, false, 1));
    TEST_ASSERT_EQUAL(USB_RECOVERY_CYCLE,
                      usb_recovery_poll(&r, t + USB_RECOVERY_WAIT_MS, false, 1));
}

void test_empty_bus_never_cycles(void)
{
    /* An unplugged keyboard: power-cycling an empty port fixes nothing. */
    for (uint32_t t = 1000; t < 60000; t += 500) {
        TEST_ASSERT_EQUAL(USB_RECOVERY_WAIT, usb_recovery_poll(&r, t, false, 0));
    }
}

void test_keyboard_plugged_in_late_gets_a_fresh_wait(void)
{
    usb_recovery_poll(&r, 30000, false, 0);   /* nothing plugged in yet */
    TEST_ASSERT_EQUAL(USB_RECOVERY_WAIT, usb_recovery_poll(&r, 30500, false, 1));
    TEST_ASSERT_EQUAL(USB_RECOVERY_WAIT,
                      usb_recovery_poll(&r, 30000 + USB_RECOVERY_WAIT_MS - 1, false, 1));
}

void test_gives_up_once_after_the_last_attempt_then_stops(void)
{
    uint32_t t = 1000;
    for (int i = 0; i < USB_RECOVERY_MAX_ATTEMPTS; i++) {
        t += USB_RECOVERY_WAIT_MS;
        TEST_ASSERT_EQUAL(USB_RECOVERY_CYCLE, usb_recovery_poll(&r, t, false, 1));
    }
    t += USB_RECOVERY_WAIT_MS;
    TEST_ASSERT_EQUAL(USB_RECOVERY_GIVE_UP, usb_recovery_poll(&r, t, false, 1));
    TEST_ASSERT_EQUAL(USB_RECOVERY_DONE, usb_recovery_poll(&r, t + 99999, false, 1));
}

void test_clock_wraparound_does_not_cycle_early(void)
{
    usb_recovery_init(&r, 0xFFFFFF00u);
    TEST_ASSERT_EQUAL(USB_RECOVERY_WAIT, usb_recovery_poll(&r, 0x00000100u, false, 1));
}

/* ==================================================================
 * Runtime health: a keyboard that freezes after boot.
 * ================================================================== */

static usb_health_t h;

/* Fail probes until the machine asks for something other than NONE. */
static usb_health_action_t fail_until_action(void)
{
    usb_health_action_t a = USB_HEALTH_NONE;
    for (int i = 0; i < USB_HEALTH_PROBE_FAILS && a == USB_HEALTH_NONE; i++) {
        a = usb_health_on_probe(&h, false);
    }
    return a;
}

void test_health_idle_threshold_is_one_second(void)
{
    TEST_ASSERT_EQUAL(1000, USB_HEALTH_IDLE_MS);
    TEST_ASSERT_FALSE(usb_health_is_idle(5000 + USB_HEALTH_IDLE_MS - 1, 5000));
    TEST_ASSERT_TRUE(usb_health_is_idle(5000 + USB_HEALTH_IDLE_MS, 5000));
}

void test_health_idle_survives_clock_wraparound(void)
{
    TEST_ASSERT_FALSE(usb_health_is_idle(0x00000100u, 0xFFFFFF00u));
}

void test_health_one_failed_probe_does_nothing(void)
{
    usb_health_init(&h);
    TEST_ASSERT_EQUAL(USB_HEALTH_NONE, usb_health_on_probe(&h, false));
}

void test_health_two_failed_probes_cycle_the_port(void)
{
    usb_health_init(&h);
    TEST_ASSERT_EQUAL(USB_HEALTH_NONE, usb_health_on_probe(&h, false));
    TEST_ASSERT_EQUAL(USB_HEALTH_CYCLE, usb_health_on_probe(&h, false));
}

void test_health_reboots_after_two_cycles_still_failing(void)
{
    usb_health_init(&h);
    TEST_ASSERT_EQUAL(USB_HEALTH_CYCLE, fail_until_action());
    TEST_ASSERT_EQUAL(USB_HEALTH_CYCLE, fail_until_action());
    /* the failure count restarts after a cycle: one failure is not enough */
    TEST_ASSERT_EQUAL(USB_HEALTH_NONE, usb_health_on_probe(&h, false));
    TEST_ASSERT_EQUAL(USB_HEALTH_REBOOT, usb_health_on_probe(&h, false));
}

void test_health_ok_probe_resets_failures(void)
{
    usb_health_init(&h);
    TEST_ASSERT_EQUAL(USB_HEALTH_NONE, usb_health_on_probe(&h, false));
    TEST_ASSERT_EQUAL(USB_HEALTH_NONE, usb_health_on_probe(&h, true));
    TEST_ASSERT_EQUAL(USB_HEALTH_NONE, usb_health_on_probe(&h, false));
}

void test_health_ok_probe_resets_cycle_count(void)
{
    usb_health_init(&h);
    TEST_ASSERT_EQUAL(USB_HEALTH_CYCLE, fail_until_action());
    TEST_ASSERT_EQUAL(USB_HEALTH_CYCLE, fail_until_action());
    usb_health_on_probe(&h, true);   /* recovered */
    /* a later freeze starts over with a cycle, not a reboot */
    TEST_ASSERT_EQUAL(USB_HEALTH_CYCLE, fail_until_action());
}

void test_health_new_report_resets_counters(void)
{
    usb_health_init(&h);
    TEST_ASSERT_TRUE(usb_health_should_probe(&h, 20000, 0));
    TEST_ASSERT_EQUAL(USB_HEALTH_CYCLE, fail_until_action());
    TEST_ASSERT_EQUAL(USB_HEALTH_NONE, usb_health_on_probe(&h, false));
    /* a report arrives: the bus is alive */
    TEST_ASSERT_FALSE(usb_health_should_probe(&h, 21000, 20500));
    TEST_ASSERT_EQUAL(0, h.fails);
    TEST_ASSERT_EQUAL(0, h.cycles);
    TEST_ASSERT_EQUAL(USB_HEALTH_NONE, usb_health_on_probe(&h, false));
}

void test_health_same_report_time_keeps_counters(void)
{
    usb_health_init(&h);
    TEST_ASSERT_TRUE(usb_health_should_probe(&h, 20000, 5000));
    TEST_ASSERT_EQUAL(USB_HEALTH_NONE, usb_health_on_probe(&h, false));
    TEST_ASSERT_TRUE(usb_health_should_probe(&h, 25000, 5000));
    TEST_ASSERT_EQUAL(USB_HEALTH_CYCLE, usb_health_on_probe(&h, false));
}

void test_health_missing_keyboard_before_any_cycle_is_an_unplug(void)
{
    usb_health_init(&h);
    for (int i = 0; i < 10; i++) {
        TEST_ASSERT_EQUAL(USB_HEALTH_NONE, usb_health_on_missing(&h));
    }
}

void test_health_missing_keyboard_after_a_cycle_counts_as_failure(void)
{
    usb_health_init(&h);
    TEST_ASSERT_EQUAL(USB_HEALTH_CYCLE, fail_until_action());
    /* the keyboard never came back after the cycle */
    TEST_ASSERT_EQUAL(USB_HEALTH_NONE, usb_health_on_missing(&h));
    TEST_ASSERT_EQUAL(USB_HEALTH_CYCLE, usb_health_on_missing(&h));
    TEST_ASSERT_EQUAL(USB_HEALTH_NONE, usb_health_on_missing(&h));
    TEST_ASSERT_EQUAL(USB_HEALTH_REBOOT, usb_health_on_missing(&h));
}

void test_health_report_during_failing_probe_is_not_a_failure(void)
{
    usb_health_init(&h);
    TEST_ASSERT_TRUE(usb_health_should_probe(&h, 20000, 5000));
    TEST_ASSERT_EQUAL(USB_HEALTH_NONE, usb_health_on_probe_result(&h, false, 5000));
    TEST_ASSERT_EQUAL(1, h.fails);
    /* the second probe times out, but a report landed while it blocked */
    TEST_ASSERT_TRUE(usb_health_should_probe(&h, 25000, 5000));
    TEST_ASSERT_EQUAL(USB_HEALTH_NONE, usb_health_on_probe_result(&h, false, 25100));
    TEST_ASSERT_EQUAL(0, h.fails);
    TEST_ASSERT_EQUAL(0, h.cycles);
}

void test_health_report_during_probe_prevents_reboot(void)
{
    usb_health_init(&h);
    TEST_ASSERT_TRUE(usb_health_should_probe(&h, 20000, 5000));
    TEST_ASSERT_EQUAL(USB_HEALTH_CYCLE, fail_until_action());
    TEST_ASSERT_EQUAL(USB_HEALTH_CYCLE, fail_until_action());
    TEST_ASSERT_EQUAL(USB_HEALTH_NONE, usb_health_on_probe(&h, false));
    /* this failure would reboot, but input arrived mid-probe */
    TEST_ASSERT_EQUAL(USB_HEALTH_NONE, usb_health_on_probe_result(&h, false, 60000));
    TEST_ASSERT_EQUAL(0, h.cycles);
    /* and the new timestamp is now the baseline for the next check */
    TEST_ASSERT_FALSE(usb_health_should_probe(&h, 60500, 60000));
    TEST_ASSERT_EQUAL(USB_HEALTH_NONE, usb_health_on_probe_result(&h, false, 60000));
    TEST_ASSERT_EQUAL(1, h.fails);
}

void test_health_probe_result_without_new_report_counts_normally(void)
{
    usb_health_init(&h);
    TEST_ASSERT_TRUE(usb_health_should_probe(&h, 20000, 5000));
    TEST_ASSERT_EQUAL(USB_HEALTH_NONE, usb_health_on_probe_result(&h, false, 5000));
    TEST_ASSERT_EQUAL(USB_HEALTH_CYCLE, usb_health_on_probe_result(&h, false, 5000));
}

void test_health_ok_connect_probe_clears_past_cycles(void)
{
    /* reconnect after a cycle: the connect-time GET_PROTOCOL succeeded */
    usb_health_init(&h);
    TEST_ASSERT_EQUAL(USB_HEALTH_CYCLE, fail_until_action());
    usb_health_on_probe(&h, true);
    /* a later deliberate unplug is just an unplug, never a reboot */
    for (int i = 0; i < 10; i++) {
        TEST_ASSERT_EQUAL(USB_HEALTH_NONE, usb_health_on_missing(&h));
    }
}

void test_external_cycle_escalates_if_keyboard_stays_missing(void)
{
    usb_health_init(&h);
    usb_health_on_probe(&h, false);
    usb_health_record_cycle(&h);
    TEST_ASSERT_EQUAL(1, h.cycles);
    TEST_ASSERT_EQUAL(0, h.fails);
    TEST_ASSERT_EQUAL(USB_HEALTH_NONE, usb_health_on_missing(&h));
    TEST_ASSERT_EQUAL(USB_HEALTH_CYCLE, usb_health_on_missing(&h));
    usb_health_record_cycle(&h);
    TEST_ASSERT_EQUAL(USB_HEALTH_MAX_CYCLES, h.cycles);
    TEST_ASSERT_EQUAL(USB_HEALTH_NONE, usb_health_on_missing(&h));
    TEST_ASSERT_EQUAL(USB_HEALTH_REBOOT, usb_health_on_missing(&h));
}

/* ---- When a failed probe counts ---- */

#define JUDGE(outcome, asked, now) \
    usb_health_judge_probe(&h, USB_PROBE_##outcome, (asked), (now), 0)

/* First failure: asked at t, timed out at t + 1000. */
static void first_timeout(uint32_t t)
{
    usb_health_init(&h);
    TEST_ASSERT_EQUAL(USB_HEALTH_NONE, JUDGE(TIMEOUT, t, t + 1000));
    TEST_ASSERT_EQUAL(1, h.fails);
}

void test_judge_pending_within_a_second_is_the_same_failure(void)
{
    first_timeout(10000);
    TEST_ASSERT_EQUAL(USB_HEALTH_NONE, JUDGE(PENDING, 11010, 11010));
    TEST_ASSERT_EQUAL(USB_HEALTH_NONE, JUDGE(PENDING, 11999, 11999));
    TEST_ASSERT_EQUAL(1, h.fails);
    TEST_ASSERT_EQUAL(USB_HEALTH_CYCLE, JUDGE(PENDING, 12000, 12000));
}

/* A request left over from before (the one at connect) is not a freeze yet. */
void test_judge_pending_as_first_failure(void)
{
    usb_health_init(&h);
    TEST_ASSERT_EQUAL(USB_HEALTH_NONE, JUDGE(PENDING, 10000, 10000));
    TEST_ASSERT_EQUAL(1, h.fails);
    TEST_ASSERT_EQUAL(USB_HEALTH_NONE, JUDGE(PENDING, 11999, 11999));
    TEST_ASSERT_EQUAL(USB_HEALTH_CYCLE, JUDGE(PENDING, 12000, 12000));
}

/* Errors that come back at once do not shorten the two seconds. */
void test_judge_fast_errors_take_two_seconds(void)
{
    usb_health_init(&h);
    TEST_ASSERT_EQUAL(USB_HEALTH_NONE, JUDGE(FAILED, 10000, 10001));
    TEST_ASSERT_EQUAL(USB_HEALTH_NONE, JUDGE(FAILED, 11000, 11001));
    TEST_ASSERT_EQUAL(USB_HEALTH_CYCLE, JUDGE(FAILED, 12000, 12001));
}

/* A timeout that ends a tick early: the first probe is still under 2 s old. */
void test_judge_needs_two_seconds_since_the_first_probe(void)
{
    usb_health_init(&h);
    TEST_ASSERT_EQUAL(USB_HEALTH_NONE, JUDGE(TIMEOUT, 10000, 10990));
    TEST_ASSERT_EQUAL(USB_HEALTH_NONE, JUDGE(PENDING, 11995, 11995));
    TEST_ASSERT_EQUAL(USB_HEALTH_CYCLE, JUDGE(PENDING, 12000, 12000));
}

/* The next probe could be sent, so the pending one has finished. */
void test_judge_late_answer_starts_the_count_again(void)
{
    static const usb_probe_outcome_t next[] = { USB_PROBE_TIMEOUT, USB_PROBE_FAILED };
    for (int i = 0; i < 2; i++) {
        first_timeout(10000);
        TEST_ASSERT_EQUAL(USB_HEALTH_NONE,
                          usb_health_judge_probe(&h, next[i], 12000, 13000, 0));
        TEST_ASSERT_EQUAL(1, h.fails);
        TEST_ASSERT_EQUAL(USB_HEALTH_NONE, JUDGE(PENDING, 13999, 13999));
        TEST_ASSERT_EQUAL(1, h.fails);
    }
}

/* It can also have ended with an error, so the way to the reboot stays open. */
void test_judge_late_answer_keeps_the_cycles(void)
{
    first_timeout(10000);
    TEST_ASSERT_EQUAL(USB_HEALTH_CYCLE, JUDGE(PENDING, 12000, 12000));
    TEST_ASSERT_EQUAL(USB_HEALTH_NONE, JUDGE(TIMEOUT, 20000, 21000));
    TEST_ASSERT_EQUAL(USB_HEALTH_NONE, JUDGE(TIMEOUT, 22000, 23000));
    TEST_ASSERT_EQUAL(1, h.fails);
    TEST_ASSERT_EQUAL(1, h.cycles);
}

void test_judge_answer_resets_everything(void)
{
    first_timeout(10000);
    TEST_ASSERT_EQUAL(USB_HEALTH_CYCLE, JUDGE(PENDING, 12000, 12000));
    TEST_ASSERT_EQUAL(USB_HEALTH_NONE, JUDGE(TIMEOUT, 20000, 21000));
    TEST_ASSERT_EQUAL(USB_HEALTH_NONE, JUDGE(ANSWERED, 22000, 22002));
    TEST_ASSERT_EQUAL(0, h.fails);
    TEST_ASSERT_EQUAL(0, h.cycles);
    TEST_ASSERT_EQUAL(USB_HEALTH_NONE, JUDGE(TIMEOUT, 23000, 24000));
    TEST_ASSERT_EQUAL(1, h.fails);
}

void test_judge_input_during_the_probe_means_alive(void)
{
    first_timeout(10000);
    TEST_ASSERT_EQUAL(USB_HEALTH_NONE,
                      usb_health_judge_probe(&h, USB_PROBE_PENDING, 12000, 12000, 11990));
    TEST_ASSERT_EQUAL(0, h.fails);
    /* the request is still pending: a first failure, not a second one */
    TEST_ASSERT_EQUAL(USB_HEALTH_NONE,
                      usb_health_judge_probe(&h, USB_PROBE_PENDING, 13000, 13000, 11990));
    TEST_ASSERT_EQUAL(1, h.fails);
}

void test_judge_input_between_probes_means_alive(void)
{
    first_timeout(10000);
    TEST_ASSERT_FALSE(usb_health_should_probe(&h, 12000, 11500));
    TEST_ASSERT_TRUE(usb_health_should_probe(&h, 12500, 11500));
    TEST_ASSERT_EQUAL(USB_HEALTH_NONE,
                      usb_health_judge_probe(&h, USB_PROBE_PENDING, 12500, 12500, 11500));
    TEST_ASSERT_EQUAL(1, h.fails);
}

void test_judge_survives_clock_wraparound(void)
{
    uint32_t t = 0xFFFFFFFFu - 1499;   /* wraps between the two failures */
    first_timeout(t);
    TEST_ASSERT_EQUAL(USB_HEALTH_NONE, JUDGE(PENDING, t + 1999, t + 1999));
    TEST_ASSERT_EQUAL(USB_HEALTH_CYCLE, JUDGE(PENDING, t + 2000, t + 2000));
}

/* The keyboard comes back after each cycle but never answers. */
void test_judge_two_cycles_then_reboot(void)
{
    static const usb_health_action_t expect[] = {
        USB_HEALTH_CYCLE, USB_HEALTH_CYCLE, USB_HEALTH_REBOOT
    };
    uint32_t t = 10000;
    usb_health_init(&h);
    for (int i = 0; i < 3; i++, t += 10000) {
        TEST_ASSERT_EQUAL(USB_HEALTH_NONE, JUDGE(TIMEOUT, t, t + 1000));
        TEST_ASSERT_EQUAL(USB_HEALTH_NONE, JUDGE(PENDING, t + 1010, t + 1010));
        TEST_ASSERT_EQUAL(expect[i], JUDGE(PENDING, t + 2000, t + 2000));
        usb_health_port_powered(&h, t + 2500);
    }
}

/* ---- Settle time after a port cycle ---- */

static void check_settle(uint32_t on)
{
    usb_health_init(&h);
    TEST_ASSERT_EQUAL(USB_HEALTH_CYCLE, fail_until_action());
    usb_health_port_powered(&h, on);
    for (uint32_t t = 0; t < USB_HEALTH_SETTLE_MS; t += 100) {
        TEST_ASSERT_EQUAL(USB_HEALTH_NONE, usb_health_judge_missing(&h, on + t));
    }
    TEST_ASSERT_EQUAL(USB_HEALTH_NONE, usb_health_judge_missing(&h, on + 2999));
    TEST_ASSERT_EQUAL(0, h.fails);
    TEST_ASSERT_EQUAL(USB_HEALTH_NONE, usb_health_judge_missing(&h, on + 3000));
    TEST_ASSERT_EQUAL(1, h.fails);
    TEST_ASSERT_EQUAL(USB_HEALTH_CYCLE, usb_health_judge_missing(&h, on + 4000));
}

void test_settle_keyboard_missing_after_a_cycle(void)
{
    TEST_ASSERT_EQUAL(3000, USB_HEALTH_SETTLE_MS);
    check_settle(10000);
    check_settle(0xFFFFFFFFu - 1500);   /* wraps during the settle time */
}

void test_settle_applies_to_every_cycle_then_reboot(void)
{
    static const usb_health_action_t expect[] = { USB_HEALTH_CYCLE, USB_HEALTH_REBOOT };
    uint32_t on = 10000;
    usb_health_init(&h);
    usb_health_record_cycle(&h);
    for (int i = 0; i < 2; i++, on += 5000) {
        usb_health_port_powered(&h, on);
        TEST_ASSERT_EQUAL(USB_HEALTH_NONE, usb_health_judge_missing(&h, on + 1000));
        TEST_ASSERT_EQUAL(USB_HEALTH_NONE, usb_health_judge_missing(&h, on + 2000));
        TEST_ASSERT_EQUAL(USB_HEALTH_NONE, usb_health_judge_missing(&h, on + 3000));
        TEST_ASSERT_EQUAL(expect[i], usb_health_judge_missing(&h, on + 4000));
    }
}

void test_settle_unplugged_without_a_cycle_is_never_judged(void)
{
    usb_health_init(&h);
    for (uint32_t t = 0; t < 60000; t += 1000) {
        TEST_ASSERT_EQUAL(USB_HEALTH_NONE, usb_health_judge_missing(&h, t));
    }
}

void test_power_on_is_retried_for_three_seconds(void)
{
    uint32_t t = 0xFFFFFFFFu - 1500;
    TEST_ASSERT_TRUE(usb_power_on_should_retry(t, t));
    TEST_ASSERT_TRUE(usb_power_on_should_retry(t, t + 2999));
    TEST_ASSERT_FALSE(usb_power_on_should_retry(t, t + 3000));
}

/* ==================================================================
 * Transfer errors: bounded restarts.
 * ================================================================== */

static usb_restart_t x;
static const char dev_a, dev_b, dev_c;   /* addresses stand in for handles */
#define ID_A 0x100000001ull
#define ID_B 0x100000002ull

static const uint32_t delays[USB_RESTART_MAX] = { 20, 50, 100, 250, 500, 500 };

/* Fail at t, then fail again right after every restart, until the policy
 * asks for something else. Checks each delay. *t ends at the last error. */
static usb_restart_action_t storm(const void *handle, uint32_t *t)
{
    int slot = usb_restart_find(&x, handle);
    for (int n = 0; n < USB_RESTART_MAX; n++) {
        TEST_ASSERT_EQUAL(USB_RESTART_LATER, usb_restart_on_error(&x, handle, *t));
        TEST_ASSERT_EQUAL_UINT32(delays[n], usb_restart_wait_ms(&x, *t, 2000));
        TEST_ASSERT_EQUAL(-1, usb_restart_take_due(&x, *t + delays[n] - 1));
        *t += delays[n];
        TEST_ASSERT_EQUAL(slot, usb_restart_take_due(&x, *t));
        TEST_ASSERT_EQUAL(-1, usb_restart_take_due(&x, *t));
    }
    return usb_restart_on_error(&x, handle, *t);
}

/* What a port cycle does to an interface: gone, then back as a new one. */
static void reconnect(const void *handle, uint64_t id)
{
    usb_restart_disconnect(&x, handle);
    TEST_ASSERT_TRUE(usb_restart_connect(&x, handle, id) >= 0);
}

/* Use up the cycles, ending with the interface connected again. */
static void storm_through_all_cycles(uint32_t *t)
{
    for (int i = 0; i < USB_HEALTH_MAX_CYCLES; i++) {
        TEST_ASSERT_EQUAL(USB_RESTART_CYCLE, storm(&dev_a, t));
        reconnect(&dev_a, ID_A);
        *t += 1000;
    }
}

void test_restart_six_times_then_one_cycle(void)
{
    uint32_t t = 5000;
    usb_restart_init(&x);
    usb_restart_connect(&x, &dev_a, ID_A);
    TEST_ASSERT_EQUAL(USB_RESTART_CYCLE, storm(&dev_a, &t));
    TEST_ASSERT_EQUAL_UINT32(5000 + 1420, t);
    /* the seventh error leaves nothing to restart */
    TEST_ASSERT_EQUAL_UINT32(2000, usb_restart_wait_ms(&x, t, 2000));
    TEST_ASSERT_EQUAL(-1, usb_restart_take_due(&x, t + 10000));
}

void test_restart_survives_clock_wraparound(void)
{
    uint32_t t = 0xFFFFFFFFu - 200;   /* wraps inside the fourth delay */
    usb_restart_init(&x);
    usb_restart_connect(&x, &dev_a, ID_A);
    TEST_ASSERT_EQUAL(USB_RESTART_CYCLE, storm(&dev_a, &t));
    TEST_ASSERT_TRUE(t < 2000);
}

void test_restart_overdue_deadline_means_no_wait(void)
{
    usb_restart_init(&x);
    int a = usb_restart_connect(&x, &dev_a, ID_A);
    usb_restart_on_error(&x, &dev_a, 0xFFFFFFF0u);   /* due at 0x00000004 */
    TEST_ASSERT_EQUAL_UINT32(4, usb_restart_wait_ms(&x, 0, 2000));
    TEST_ASSERT_EQUAL_UINT32(0, usb_restart_wait_ms(&x, 4, 2000));
    TEST_ASSERT_EQUAL_UINT32(0, usb_restart_wait_ms(&x, 5000, 2000));
    TEST_ASSERT_EQUAL(a, usb_restart_take_due(&x, 5000));
}

void test_restart_wait_never_exceeds_the_limit(void)
{
    usb_restart_init(&x);
    usb_restart_connect(&x, &dev_a, ID_A);
    TEST_ASSERT_EQUAL_UINT32(2000, usb_restart_wait_ms(&x, 1000, 2000));
    usb_restart_on_error(&x, &dev_a, 1000);
    TEST_ASSERT_EQUAL_UINT32(5, usb_restart_wait_ms(&x, 1000, 5));
}

void test_restart_report_clears_the_count(void)
{
    usb_restart_init(&x);
    int a = usb_restart_connect(&x, &dev_a, ID_A);
    for (int n = 0; n < USB_RESTART_MAX; n++) {
        usb_restart_on_error(&x, &dev_a, 1000);
    }
    usb_restart_on_reports(&x, a, 1);
    uint32_t t = 3000;
    TEST_ASSERT_EQUAL(USB_RESTART_CYCLE, storm(&dev_a, &t));   /* all six again */
}

void test_restart_unchanged_report_count_clears_nothing(void)
{
    usb_restart_init(&x);
    int a = usb_restart_connect(&x, &dev_a, ID_A);
    usb_restart_on_reports(&x, a, 7);
    usb_restart_on_error(&x, &dev_a, 1000);
    usb_restart_on_reports(&x, a, 7);
    usb_restart_on_error(&x, &dev_a, 1100);
    TEST_ASSERT_EQUAL_UINT32(50, usb_restart_wait_ms(&x, 1100, 2000));
}

void test_restart_new_connect_clears_the_count(void)
{
    usb_restart_init(&x);
    usb_restart_connect(&x, &dev_a, ID_A);
    for (int n = 0; n < USB_RESTART_MAX; n++) {
        usb_restart_on_error(&x, &dev_a, 1000);
    }
    reconnect(&dev_a, ID_A);
    TEST_ASSERT_EQUAL(USB_RESTART_LATER, usb_restart_on_error(&x, &dev_a, 2000));
    TEST_ASSERT_EQUAL_UINT32(20, usb_restart_wait_ms(&x, 2000, 2000));
}

void test_restart_disconnect_cancels_it(void)
{
    usb_restart_init(&x);
    usb_restart_connect(&x, &dev_a, ID_A);
    usb_restart_on_error(&x, &dev_a, 1000);
    usb_restart_disconnect(&x, &dev_a);
    TEST_ASSERT_EQUAL_UINT32(2000, usb_restart_wait_ms(&x, 1000, 2000));
    TEST_ASSERT_EQUAL(-1, usb_restart_take_due(&x, 9000));
}

void test_restart_error_after_disconnect_is_ignored(void)
{
    usb_restart_init(&x);
    usb_restart_connect(&x, &dev_a, ID_A);
    usb_restart_disconnect(&x, &dev_a);
    TEST_ASSERT_EQUAL(USB_RESTART_IGNORE, usb_restart_on_error(&x, &dev_a, 1000));
    TEST_ASSERT_EQUAL(USB_RESTART_IGNORE, usb_restart_on_error(&x, NULL, 1000));
    TEST_ASSERT_EQUAL(-1, usb_restart_take_due(&x, 9000));
}

void test_restart_interfaces_are_independent(void)
{
    usb_restart_init(&x);
    int a = usb_restart_connect(&x, &dev_a, ID_A);
    int b = usb_restart_connect(&x, &dev_b, ID_B);
    usb_restart_on_error(&x, &dev_a, 1000);
    usb_restart_on_error(&x, &dev_a, 1000);          /* a: second, due 1050 */
    usb_restart_on_error(&x, &dev_b, 1010);          /* b: first, due 1030 */
    TEST_ASSERT_EQUAL_UINT32(20, usb_restart_wait_ms(&x, 1010, 2000));
    TEST_ASSERT_EQUAL(b, usb_restart_take_due(&x, 1030));
    TEST_ASSERT_EQUAL_UINT32(20, usb_restart_wait_ms(&x, 1030, 2000));
    /* b reports, then goes away: a's restart is untouched */
    usb_restart_on_reports(&x, b, 1);
    usb_restart_disconnect(&x, &dev_b);
    TEST_ASSERT_EQUAL(a, usb_restart_take_due(&x, 1050));
}

void test_restart_oldest_deadline_first(void)
{
    usb_restart_init(&x);
    int a = usb_restart_connect(&x, &dev_a, ID_A);
    int b = usb_restart_connect(&x, &dev_b, ID_B);
    usb_restart_on_error(&x, &dev_a, 1010);
    usb_restart_on_error(&x, &dev_b, 1000);
    TEST_ASSERT_EQUAL(b, usb_restart_take_due(&x, 2000));
    TEST_ASSERT_EQUAL(a, usb_restart_take_due(&x, 2000));
}

void test_restart_gives_up_once_after_the_last_cycle(void)
{
    uint32_t t = 1000;
    usb_restart_init(&x);
    usb_restart_connect(&x, &dev_a, ID_A);
    storm_through_all_cycles(&t);
    TEST_ASSERT_FALSE(usb_restart_is_stopped(&x, &dev_a));
    TEST_ASSERT_EQUAL(USB_RESTART_GIVE_UP, storm(&dev_a, &t));
    TEST_ASSERT_TRUE(usb_restart_is_stopped(&x, &dev_a));
    TEST_ASSERT_EQUAL(USB_RESTART_IGNORE, usb_restart_on_error(&x, &dev_a, t));
    /* and time alone does not start it again */
    TEST_ASSERT_EQUAL(-1, usb_restart_take_due(&x, t + USB_RESTART_FORGET_MS));
    TEST_ASSERT_TRUE(usb_restart_is_stopped(&x, &dev_a));
}

/* Someone else's port cycle reconnects it: no new round of cycles. */
void test_restart_reconnect_after_giving_up_gives_up_again(void)
{
    uint32_t t = 1000;
    usb_restart_init(&x);
    usb_restart_connect(&x, &dev_a, ID_A);
    storm_through_all_cycles(&t);
    for (int i = 0; i < 5; i++) {
        TEST_ASSERT_EQUAL(USB_RESTART_GIVE_UP, storm(&dev_a, &t));
        reconnect(&dev_a, ID_A);
        TEST_ASSERT_FALSE(usb_restart_is_stopped(&x, &dev_a));
    }
}

void test_restart_report_clears_the_cycles(void)
{
    uint32_t t = 1000;
    usb_restart_init(&x);
    usb_restart_connect(&x, &dev_a, ID_A);
    storm_through_all_cycles(&t);
    usb_restart_on_reports(&x, usb_restart_find(&x, &dev_a), 1);
    TEST_ASSERT_EQUAL(USB_RESTART_CYCLE, storm(&dev_a, &t));
}

void test_restart_report_elsewhere_keeps_the_cycles(void)
{
    uint32_t t = 1000;
    usb_restart_init(&x);
    usb_restart_connect(&x, &dev_a, ID_A);
    int b = usb_restart_connect(&x, &dev_b, ID_B);
    storm_through_all_cycles(&t);
    usb_restart_on_reports(&x, b, 1);
    TEST_ASSERT_EQUAL(USB_RESTART_GIVE_UP, storm(&dev_a, &t));
}

/* The time runs from the last error, not from the cycle, and across a wrap. */
void test_restart_a_minute_without_errors_clears_the_cycles(void)
{
    uint32_t t = 0xFFFFFFFFu - 10000;
    usb_restart_init(&x);
    usb_restart_connect(&x, &dev_a, ID_A);
    storm_through_all_cycles(&t);
    usb_restart_on_error(&x, &dev_a, t);
    TEST_ASSERT_TRUE(usb_restart_take_due(&x, t + USB_RESTART_FORGET_MS - 1) >= 0);
    t += USB_RESTART_FORGET_MS - 1;
    reconnect(&dev_a, ID_A);
    TEST_ASSERT_EQUAL(USB_RESTART_GIVE_UP, storm(&dev_a, &t));

    reconnect(&dev_a, ID_A);
    t += USB_RESTART_FORGET_MS;
    usb_restart_take_due(&x, t);
    TEST_ASSERT_EQUAL(USB_RESTART_CYCLE, storm(&dev_a, &t));
}

/* A queued error can be handled after one with a later time. */
void test_restart_older_error_time_does_not_clear_the_cycles(void)
{
    uint32_t t = 1000;
    usb_restart_init(&x);
    usb_restart_connect(&x, &dev_a, ID_A);
    usb_restart_connect(&x, &dev_b, ID_B);
    storm_through_all_cycles(&t);
    usb_restart_on_error(&x, &dev_a, t);
    usb_restart_on_error(&x, &dev_b, t - 5);
    usb_restart_disconnect(&x, &dev_b);
    reconnect(&dev_a, ID_A);
    TEST_ASSERT_EQUAL(USB_RESTART_GIVE_UP, storm(&dev_a, &t));
}

/* A dropped keyboard fails on every interface: they share the cycles. */
void test_restart_cycle_counts_for_every_failing_interface(void)
{
    uint32_t t = 1000;
    usb_restart_init(&x);
    usb_restart_connect(&x, &dev_a, ID_A);
    usb_restart_connect(&x, &dev_b, ID_B);
    usb_restart_connect(&x, &dev_c, 3);
    for (int i = 0; i < USB_HEALTH_MAX_CYCLES; i++) {
        TEST_ASSERT_EQUAL(USB_RESTART_LATER, usb_restart_on_error(&x, &dev_b, t));
        for (int n = 0; n < USB_RESTART_MAX; n++) {
            usb_restart_on_error(&x, &dev_a, t);
        }
        TEST_ASSERT_EQUAL(USB_RESTART_CYCLE, usb_restart_on_error(&x, &dev_a, t));
        reconnect(&dev_a, ID_A);
        reconnect(&dev_b, ID_B);
        reconnect(&dev_c, 3);
    }
    TEST_ASSERT_EQUAL(USB_RESTART_GIVE_UP, storm(&dev_b, &t));
    /* c never failed, so it still has its own */
    TEST_ASSERT_EQUAL(USB_RESTART_CYCLE, storm(&dev_c, &t));
}

void test_restart_slots_are_limited_and_reused(void)
{
    static const char dev[USB_RESTART_SLOTS + 1];
    usb_restart_init(&x);
    for (int i = 0; i < USB_RESTART_SLOTS; i++) {
        TEST_ASSERT_EQUAL(i, usb_restart_connect(&x, &dev[i], (uint64_t)i));
    }
    TEST_ASSERT_EQUAL(-1, usb_restart_connect(&x, &dev[USB_RESTART_SLOTS], 99));
    /* the same handle again takes its own slot, not a second one */
    TEST_ASSERT_EQUAL(3, usb_restart_connect(&x, &dev[3], 3));
    usb_restart_disconnect(&x, &dev[5]);
    TEST_ASSERT_EQUAL(5, usb_restart_connect(&x, &dev[USB_RESTART_SLOTS], 99));
}

void test_probe_stats_count_since_the_last_report(void)
{
    usb_probe_stats_t s = { 0 };
    usb_probe_stats_ok(&s, 4, 1000);
    usb_probe_stats_ok(&s, 9, 1000);
    usb_probe_stats_ok(&s, 3, 1000);
    TEST_ASSERT_EQUAL_UINT32(3, usb_probe_stats_ok_count(&s, 1000));
    TEST_ASSERT_EQUAL_UINT32(9, s.slowest_ms);
    /* a report arrived: no probe has succeeded since */
    TEST_ASSERT_EQUAL_UINT32(0, usb_probe_stats_ok_count(&s, 8000));
    usb_probe_stats_ok(&s, 2, 8000);
    TEST_ASSERT_EQUAL_UINT32(1, usb_probe_stats_ok_count(&s, 8000));
    TEST_ASSERT_EQUAL_UINT32(9, s.slowest_ms);
}

static void test_probe_failure_counter_saturates_at_reboot(void)
{
    usb_health_t health = { .cycles = USB_HEALTH_MAX_CYCLES };
    for (int i = 0; i < USB_HEALTH_PROBE_FAILS + 1; i++) {
        usb_health_on_probe(&health, false);
    }
    TEST_ASSERT_EQUAL(USB_HEALTH_REBOOT, usb_health_on_probe(&health, false));
    TEST_ASSERT_EQUAL(USB_HEALTH_PROBE_FAILS, health.fails);
}

static void test_history_exhaustion_stops_new_identity(void)
{
    uint32_t t = 0;
    usb_restart_init(&x);
    for (unsigned i = 0; i < USB_RESTART_SLOTS; i++) {
        reconnect(&dev_a, ID_A + i);
        TEST_ASSERT_EQUAL(USB_RESTART_CYCLE, storm(&dev_a, &t));
    }
    reconnect(&dev_a, ID_A + USB_RESTART_SLOTS);
    TEST_ASSERT_EQUAL(USB_RESTART_GIVE_UP, storm(&dev_a, &t));
    TEST_ASSERT_TRUE(usb_restart_is_stopped(&x, &dev_a));
    usb_restart_disconnect(&x, &dev_a);
    usb_restart_on_reports(&x, 0, 1);
    TEST_ASSERT_EQUAL(0, x.slots[0].reports);
    TEST_ASSERT_FALSE(usb_restart_is_stopped(&x, &dev_a));
}

static void test_same_identity_shares_cycle_and_equal_deadlines_are_stable(void)
{
    usb_restart_init(&x);
    TEST_ASSERT_EQUAL(0, usb_restart_connect(&x, &dev_a, ID_A));
    TEST_ASSERT_EQUAL(1, usb_restart_connect(&x, &dev_b, ID_A));
    for (int i = 0; i < USB_RESTART_MAX; i++) {
        TEST_ASSERT_EQUAL(USB_RESTART_LATER, usb_restart_on_error(&x, &dev_a, 0));
        TEST_ASSERT_EQUAL(USB_RESTART_LATER, usb_restart_on_error(&x, &dev_b, 0));
        TEST_ASSERT_EQUAL(0, usb_restart_take_due(&x, delays[i]));
        TEST_ASSERT_EQUAL(1, usb_restart_take_due(&x, delays[i]));
    }
    TEST_ASSERT_EQUAL(USB_RESTART_CYCLE, usb_restart_on_error(&x, &dev_a, 600));
    TEST_ASSERT_EQUAL(1, x.history[0].cycles);
}

int main(void)
{
    UNITY_BEGIN();
    RUN_TEST(test_probe_failure_counter_saturates_at_reboot);
    RUN_TEST(test_history_exhaustion_stops_new_identity);
    RUN_TEST(test_same_identity_shares_cycle_and_equal_deadlines_are_stable);
    RUN_TEST(test_external_cycle_escalates_if_keyboard_stays_missing);
    RUN_TEST(test_keyboard_arriving_finishes_without_a_cycle);
    RUN_TEST(test_hub_without_keyboard_is_given_the_full_wait);
    RUN_TEST(test_hub_without_keyboard_after_the_wait_cycles_the_port);
    RUN_TEST(test_wait_restarts_after_each_cycle);
    RUN_TEST(test_empty_bus_never_cycles);
    RUN_TEST(test_keyboard_plugged_in_late_gets_a_fresh_wait);
    RUN_TEST(test_gives_up_once_after_the_last_attempt_then_stops);
    RUN_TEST(test_clock_wraparound_does_not_cycle_early);
    RUN_TEST(test_health_idle_threshold_is_one_second);
    RUN_TEST(test_health_idle_survives_clock_wraparound);
    RUN_TEST(test_health_one_failed_probe_does_nothing);
    RUN_TEST(test_health_two_failed_probes_cycle_the_port);
    RUN_TEST(test_health_reboots_after_two_cycles_still_failing);
    RUN_TEST(test_health_ok_probe_resets_failures);
    RUN_TEST(test_health_ok_probe_resets_cycle_count);
    RUN_TEST(test_health_new_report_resets_counters);
    RUN_TEST(test_health_same_report_time_keeps_counters);
    RUN_TEST(test_health_missing_keyboard_before_any_cycle_is_an_unplug);
    RUN_TEST(test_health_missing_keyboard_after_a_cycle_counts_as_failure);
    RUN_TEST(test_health_report_during_failing_probe_is_not_a_failure);
    RUN_TEST(test_health_report_during_probe_prevents_reboot);
    RUN_TEST(test_health_probe_result_without_new_report_counts_normally);
    RUN_TEST(test_health_ok_connect_probe_clears_past_cycles);
    RUN_TEST(test_judge_pending_within_a_second_is_the_same_failure);
    RUN_TEST(test_judge_pending_as_first_failure);
    RUN_TEST(test_judge_fast_errors_take_two_seconds);
    RUN_TEST(test_judge_needs_two_seconds_since_the_first_probe);
    RUN_TEST(test_judge_late_answer_starts_the_count_again);
    RUN_TEST(test_judge_late_answer_keeps_the_cycles);
    RUN_TEST(test_judge_answer_resets_everything);
    RUN_TEST(test_judge_input_during_the_probe_means_alive);
    RUN_TEST(test_judge_input_between_probes_means_alive);
    RUN_TEST(test_judge_survives_clock_wraparound);
    RUN_TEST(test_judge_two_cycles_then_reboot);
    RUN_TEST(test_settle_keyboard_missing_after_a_cycle);
    RUN_TEST(test_settle_applies_to_every_cycle_then_reboot);
    RUN_TEST(test_settle_unplugged_without_a_cycle_is_never_judged);
    RUN_TEST(test_power_on_is_retried_for_three_seconds);
    RUN_TEST(test_restart_six_times_then_one_cycle);
    RUN_TEST(test_restart_survives_clock_wraparound);
    RUN_TEST(test_restart_overdue_deadline_means_no_wait);
    RUN_TEST(test_restart_wait_never_exceeds_the_limit);
    RUN_TEST(test_restart_report_clears_the_count);
    RUN_TEST(test_restart_unchanged_report_count_clears_nothing);
    RUN_TEST(test_restart_new_connect_clears_the_count);
    RUN_TEST(test_restart_disconnect_cancels_it);
    RUN_TEST(test_restart_error_after_disconnect_is_ignored);
    RUN_TEST(test_restart_interfaces_are_independent);
    RUN_TEST(test_restart_oldest_deadline_first);
    RUN_TEST(test_restart_gives_up_once_after_the_last_cycle);
    RUN_TEST(test_restart_reconnect_after_giving_up_gives_up_again);
    RUN_TEST(test_restart_report_clears_the_cycles);
    RUN_TEST(test_restart_report_elsewhere_keeps_the_cycles);
    RUN_TEST(test_restart_a_minute_without_errors_clears_the_cycles);
    RUN_TEST(test_restart_older_error_time_does_not_clear_the_cycles);
    RUN_TEST(test_restart_cycle_counts_for_every_failing_interface);
    RUN_TEST(test_restart_slots_are_limited_and_reused);
    RUN_TEST(test_probe_stats_count_since_the_last_report);
    return UNITY_END();
}
