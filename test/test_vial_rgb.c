#include "unity.h"
#include "core/vial_rgb.h"
#include <string.h>

void setUp(void) {}
void tearDown(void) {}

static void packets(void)
{
    uint8_t pkt[VIAL_RGB_PACKET_SIZE];
    const uint8_t get[32] = {8, 0x41};
    const uint8_t set[32] = {7, 0x41, 0xcd, 0xab, 1, 2, 3, 4};
    const vial_rgb_state_t state = {0xabcd, 1, 2, 3, 4};
    memset(pkt, 255, sizeof pkt);
    vial_rgb_build_get_mode(pkt);
    TEST_ASSERT_EQUAL_UINT8_ARRAY(get, pkt, 32);
    TEST_ASSERT_NOT_EQUAL_UINT8(9, pkt[0]);
    memset(pkt, 255, sizeof pkt);
    vial_rgb_build_set_mode(pkt, &state);
    TEST_ASSERT_EQUAL_UINT8_ARRAY(set, pkt, 32);
    TEST_ASSERT_NOT_EQUAL_UINT8(9, pkt[0]);
}

static void replies(void)
{
    uint8_t pkt[32] = {8, 0x41, 0x34, 0x12, 4, 3, 2, 1};
    vial_rgb_state_t state;
    TEST_ASSERT_TRUE(vial_rgb_parse_get_mode(pkt, &state));
    TEST_ASSERT_EQUAL_UINT16(0x1234, state.mode);
    TEST_ASSERT_EQUAL_UINT8(4, state.speed);
    TEST_ASSERT_EQUAL_UINT8(3, state.hue);
    TEST_ASSERT_EQUAL_UINT8(2, state.sat);
    TEST_ASSERT_EQUAL_UINT8(1, state.val);
    pkt[0] = 7;
    TEST_ASSERT_FALSE(vial_rgb_parse_get_mode(pkt, &state));
    pkt[0] = 8;
    pkt[1]++;
    TEST_ASSERT_FALSE(vial_rgb_parse_get_mode(pkt, &state));
}

static void colors(void)
{
    const uint8_t hues[] = {170, 85, 128, 205};
    for (int i = 0; i <= 255; i++) {
        vial_rgb_state_t s = vial_rgb_slot_flash_state(i);
        TEST_ASSERT_EQUAL_UINT16(2, s.mode);
        TEST_ASSERT_EQUAL_UINT8(128, s.speed);
        TEST_ASSERT_EQUAL_UINT8(hues[i % 4], s.hue);
        TEST_ASSERT_EQUAL_UINT8(255, s.sat);
        TEST_ASSERT_EQUAL_UINT8(255, s.val);
    }
}

static void off(void)
{
    const vial_rgb_state_t state = vial_rgb_off_state();
    TEST_ASSERT_EQUAL_UINT16(0, state.mode);
    TEST_ASSERT_EQUAL_UINT8(0, state.speed);
    TEST_ASSERT_EQUAL_UINT8(0, state.hue);
    TEST_ASSERT_EQUAL_UINT8(0, state.sat);
    TEST_ASSERT_EQUAL_UINT8(0, state.val);
}

int main(void)
{
    UNITY_BEGIN();
    RUN_TEST(packets);
    RUN_TEST(replies);
    RUN_TEST(colors);
    RUN_TEST(off);
    return UNITY_END();
}
