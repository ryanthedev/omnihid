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

int main(void)
{
    UNITY_BEGIN();
    RUN_TEST(test_keyboard_arriving_finishes_without_a_cycle);
    RUN_TEST(test_hub_without_keyboard_is_given_the_full_wait);
    RUN_TEST(test_hub_without_keyboard_after_the_wait_cycles_the_port);
    RUN_TEST(test_wait_restarts_after_each_cycle);
    RUN_TEST(test_empty_bus_never_cycles);
    RUN_TEST(test_keyboard_plugged_in_late_gets_a_fresh_wait);
    RUN_TEST(test_gives_up_once_after_the_last_attempt_then_stops);
    RUN_TEST(test_clock_wraparound_does_not_cycle_early);
    return UNITY_END();
}
