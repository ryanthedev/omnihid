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

void test_health_idle_threshold_is_three_seconds(void)
{
    TEST_ASSERT_EQUAL(3000, USB_HEALTH_IDLE_MS);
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
    TEST_ASSERT_FALSE(usb_health_should_probe(&h, 61000, 60000));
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

int main(void)
{
    UNITY_BEGIN();
    RUN_TEST(test_external_cycle_escalates_if_keyboard_stays_missing);
    RUN_TEST(test_keyboard_arriving_finishes_without_a_cycle);
    RUN_TEST(test_hub_without_keyboard_is_given_the_full_wait);
    RUN_TEST(test_hub_without_keyboard_after_the_wait_cycles_the_port);
    RUN_TEST(test_wait_restarts_after_each_cycle);
    RUN_TEST(test_empty_bus_never_cycles);
    RUN_TEST(test_keyboard_plugged_in_late_gets_a_fresh_wait);
    RUN_TEST(test_gives_up_once_after_the_last_attempt_then_stops);
    RUN_TEST(test_clock_wraparound_does_not_cycle_early);
    RUN_TEST(test_health_idle_threshold_is_three_seconds);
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
    return UNITY_END();
}
