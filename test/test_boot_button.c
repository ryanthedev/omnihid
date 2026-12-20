#include "unity.h"
#include "core/boot_button.h"

static boot_button_t button;

void setUp(void) { button = (boot_button_t){0}; }
void tearDown(void) {}

void test_bounce_and_short_press(void)
{
    TEST_ASSERT_EQUAL(BOOT_NONE, boot_button_poll(&button, true, 0));
    TEST_ASSERT_EQUAL(BOOT_NONE, boot_button_poll(&button, false, 50));
    TEST_ASSERT_EQUAL(BOOT_NONE, boot_button_poll(&button, true, 100));
    TEST_ASSERT_EQUAL(BOOT_NONE, boot_button_poll(&button, true, 150));
    TEST_ASSERT_EQUAL(BOOT_NONE, boot_button_poll(&button, false, 200));
    TEST_ASSERT_EQUAL(BOOT_NONE, boot_button_poll(&button, true, 250));
    TEST_ASSERT_EQUAL(BOOT_NONE, boot_button_poll(&button, false, 1599));
    TEST_ASSERT_EQUAL(BOOT_RECOVER, boot_button_poll(&button, false, 1649));
    TEST_ASSERT_EQUAL(BOOT_NONE, boot_button_poll(&button, false, 1699));
}

void test_hold_restarts_at_threshold(void)
{
    TEST_ASSERT_EQUAL(BOOT_NONE, boot_button_poll(&button, true, 100));
    TEST_ASSERT_EQUAL(BOOT_NONE, boot_button_poll(&button, true, 150));
    TEST_ASSERT_EQUAL(BOOT_NONE, boot_button_poll(&button, true, 1599));
    TEST_ASSERT_EQUAL(BOOT_RESTART, boot_button_poll(&button, true, 1600));
}

void test_release_at_threshold_restarts(void)
{
    boot_button_poll(&button, true, 100);
    boot_button_poll(&button, true, 150);
    TEST_ASSERT_EQUAL(BOOT_NONE, boot_button_poll(&button, false, 1600));
    TEST_ASSERT_EQUAL(BOOT_RESTART, boot_button_poll(&button, false, 1650));
}

int main(void)
{
    UNITY_BEGIN();
    RUN_TEST(test_bounce_and_short_press);
    RUN_TEST(test_hold_restarts_at_threshold);
    RUN_TEST(test_release_at_threshold_restarts);
    return UNITY_END();
}
