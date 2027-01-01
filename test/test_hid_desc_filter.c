/*
 * test_hid_desc_filter.c -- which HID interfaces are worth a host channel.
 *
 * The ESP32-S3 USB host has 8 channels. Starting every interface a
 * keyboard/trackball combo exposes (raw HID, consumer control, ...) used
 * them up and input stopped without a word. These pin the classifier the
 * adapter uses to start only the mouse and keyboard interfaces.
 */
#include <stdint.h>
#include <stddef.h>

#include "unity.h"
#include "core/hid_desc_filter.h"

#define LEN(a) (sizeof(a) / sizeof((a)[0]))

void setUp(void)    { }
void tearDown(void) { }

/* Standard 3-button boot-style mouse. */
static const uint8_t k_mouse[] = {
    0x05, 0x01,        /* Usage Page (Generic Desktop) */
    0x09, 0x02,        /* Usage (Mouse) */
    0xA1, 0x01,        /* Collection (Application) */
    0x09, 0x01,        /*   Usage (Pointer) */
    0xA1, 0x00,        /*   Collection (Physical) */
    0x05, 0x09,        /*     Usage Page (Button) */
    0x19, 0x01, 0x29, 0x03,
    0x15, 0x00, 0x25, 0x01,
    0x95, 0x03, 0x75, 0x01, 0x81, 0x02,
    0x95, 0x01, 0x75, 0x05, 0x81, 0x03,
    0x05, 0x01,        /*     Usage Page (Generic Desktop) */
    0x09, 0x30, 0x09, 0x31, 0x09, 0x38,
    0x15, 0x81, 0x25, 0x7F,
    0x75, 0x08, 0x95, 0x03, 0x81, 0x06,
    0xC0,              /*   End Collection */
    0xC0,              /* End Collection */
};

/* Composite: mouse (report ID 2) followed by consumer control (report ID 3),
 * the layout of the trackball's mouse interface. */
static const uint8_t k_composite_mouse[] = {
    0x05, 0x01, 0x09, 0x02, 0xA1, 0x01,
    0x85, 0x02,                         /* Report ID (2) */
    0x09, 0x01, 0xA1, 0x00,
    0x05, 0x09, 0x19, 0x01, 0x29, 0x05,
    0x15, 0x00, 0x25, 0x01, 0x95, 0x05, 0x75, 0x01, 0x81, 0x02,
    0x95, 0x01, 0x75, 0x03, 0x81, 0x01,
    0x05, 0x01, 0x09, 0x30, 0x09, 0x31,
    0x16, 0x01, 0x80, 0x26, 0xFF, 0x7F, /* Logical Min/Max (2-byte data) */
    0x75, 0x10, 0x95, 0x02, 0x81, 0x06,
    0xC0, 0xC0,
    0x05, 0x0C, 0x09, 0x01, 0xA1, 0x01, /* Consumer Control */
    0x85, 0x03,                         /* Report ID (3) */
    0x75, 0x10, 0x95, 0x01, 0x15, 0x01, 0x26, 0xFF, 0x02,
    0x19, 0x01, 0x2A, 0xFF, 0x02, 0x81, 0x00,
    0xC0,
};

/* Boot keyboard. */
static const uint8_t k_keyboard[] = {
    0x05, 0x01, 0x09, 0x06, 0xA1, 0x01,
    0x05, 0x07, 0x19, 0xE0, 0x29, 0xE7,
    0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x08, 0x81, 0x02,
    0x95, 0x01, 0x75, 0x08, 0x81, 0x01,
    0x05, 0x08, 0x19, 0x01, 0x29, 0x05, 0x95, 0x05, 0x75, 0x01, 0x91, 0x02,
    0x95, 0x01, 0x75, 0x03, 0x91, 0x01,
    0x05, 0x07, 0x19, 0x00, 0x2A, 0xFF, 0x00,
    0x15, 0x00, 0x26, 0xFF, 0x00, 0x95, 0x06, 0x75, 0x08, 0x81, 0x00,
    0xC0,
};

/* Vial / QMK raw HID: vendor page 0xFF60, usage 0x61. */
static const uint8_t k_vial_raw[] = {
    0x06, 0x60, 0xFF,  /* Usage Page (Vendor 0xFF60) */
    0x09, 0x61,        /* Usage (0x61) */
    0xA1, 0x01,
    0x09, 0x62, 0x15, 0x00, 0x26, 0xFF, 0x00, 0x95, 0x20, 0x75, 0x08, 0x81, 0x02,
    0x09, 0x63, 0x15, 0x00, 0x26, 0xFF, 0x00, 0x95, 0x20, 0x75, 0x08, 0x91, 0x02,
    0xC0,
};

/* Consumer control alone. */
static const uint8_t k_consumer[] = {
    0x05, 0x0C, 0x09, 0x01, 0xA1, 0x01,
    0x85, 0x03, 0x75, 0x10, 0x95, 0x01, 0x15, 0x01, 0x26, 0xFF, 0x02,
    0x19, 0x01, 0x2A, 0xFF, 0x02, 0x81, 0x00,
    0xC0,
};

void test_mouse_is_mouse(void)
{
    uint16_t page = 0xDEAD;
    TEST_ASSERT_EQUAL(HID_DESC_MOUSE, hid_desc_classify(k_mouse, LEN(k_mouse), &page));
    TEST_ASSERT_EQUAL_HEX16(0x01, page);
}

void test_composite_mouse_with_report_id_is_mouse(void)
{
    uint16_t page = 0;
    TEST_ASSERT_EQUAL(HID_DESC_MOUSE,
                      hid_desc_classify(k_composite_mouse, LEN(k_composite_mouse), &page));
    TEST_ASSERT_EQUAL_HEX16(0x01, page);
}

void test_keyboard_is_keyboard(void)
{
    uint16_t page = 0;
    TEST_ASSERT_EQUAL(HID_DESC_KEYBOARD,
                      hid_desc_classify(k_keyboard, LEN(k_keyboard), &page));
    TEST_ASSERT_EQUAL_HEX16(0x01, page);
}

void test_keypad_is_keyboard(void)
{
    static const uint8_t d[] = { 0x05, 0x01, 0x09, 0x07, 0xA1, 0x01, 0xC0 };
    TEST_ASSERT_EQUAL(HID_DESC_KEYBOARD, hid_desc_classify(d, LEN(d), NULL));
}

void test_top_level_pointer_is_mouse(void)
{
    static const uint8_t d[] = { 0x05, 0x01, 0x09, 0x01, 0xA1, 0x01, 0xC0 };
    TEST_ASSERT_EQUAL(HID_DESC_MOUSE, hid_desc_classify(d, LEN(d), NULL));
}

void test_vial_raw_hid_is_other_and_reports_vendor_page(void)
{
    uint16_t page = 0;
    TEST_ASSERT_EQUAL(HID_DESC_OTHER, hid_desc_classify(k_vial_raw, LEN(k_vial_raw), &page));
    TEST_ASSERT_EQUAL_HEX16(0xFF60, page);
}

void test_consumer_control_is_other(void)
{
    uint16_t page = 0;
    TEST_ASSERT_EQUAL(HID_DESC_OTHER, hid_desc_classify(k_consumer, LEN(k_consumer), &page));
    TEST_ASSERT_EQUAL_HEX16(0x0C, page);
}

void test_system_control_on_generic_desktop_is_other(void)
{
    /* Generic Desktop page, but System Control (0x80) is not an input
     * device we forward. */
    static const uint8_t d[] = {
        0x05, 0x01, 0x09, 0x80, 0xA1, 0x01, 0x85, 0x04,
        0x19, 0x81, 0x29, 0x83, 0x15, 0x00, 0x25, 0x01,
        0x75, 0x01, 0x95, 0x03, 0x81, 0x02, 0x95, 0x05, 0x81, 0x01, 0xC0,
    };
    uint16_t page = 0;
    TEST_ASSERT_EQUAL(HID_DESC_OTHER, hid_desc_classify(d, LEN(d), &page));
    TEST_ASSERT_EQUAL_HEX16(0x01, page);
}

void test_nested_pointer_in_joystick_is_not_a_mouse(void)
{
    static const uint8_t d[] = {
        0x05, 0x01, 0x09, 0x04, 0xA1, 0x01,   /* Joystick application */
        0x09, 0x01, 0xA1, 0x00,               /*   Pointer, physical */
        0x09, 0x30, 0x09, 0x31, 0x15, 0x81, 0x25, 0x7F,
        0x75, 0x08, 0x95, 0x02, 0x81, 0x02,
        0xC0, 0xC0,
    };
    TEST_ASSERT_EQUAL(HID_DESC_OTHER, hid_desc_classify(d, LEN(d), NULL));
}

void test_keyboard_and_mouse_composite_prefers_mouse(void)
{
    static const uint8_t d[] = {
        0x05, 0x01, 0x09, 0x06, 0xA1, 0x01, 0x85, 0x01,
        0x05, 0x07, 0x19, 0xE0, 0x29, 0xE7, 0x75, 0x01, 0x95, 0x08, 0x81, 0x02,
        0xC0,
        0x05, 0x01, 0x09, 0x02, 0xA1, 0x01, 0x85, 0x02,
        0x09, 0x30, 0x75, 0x08, 0x95, 0x01, 0x81, 0x06,
        0xC0,
    };
    TEST_ASSERT_EQUAL(HID_DESC_MOUSE, hid_desc_classify(d, LEN(d), NULL));
}

void test_extended_usage_carries_its_own_page(void)
{
    /* 4-byte Usage 0x00010002 (Generic Desktop / Mouse), no Usage Page item. */
    static const uint8_t d[] = { 0x0B, 0x02, 0x00, 0x01, 0x00, 0xA1, 0x01, 0xC0 };
    uint16_t page = 0xDEAD;
    TEST_ASSERT_EQUAL(HID_DESC_MOUSE, hid_desc_classify(d, LEN(d), &page));
    TEST_ASSERT_EQUAL_HEX16(0, page);   /* no Usage Page item at all */
}

void test_usage_does_not_leak_past_a_main_item(void)
{
    /* Usage (Mouse) is consumed by the Input item; the collection that
     * follows has no usage of its own. */
    static const uint8_t d[] = {
        0x05, 0x01, 0x09, 0x02, 0x81, 0x02, 0xA1, 0x01, 0xC0,
    };
    TEST_ASSERT_EQUAL(HID_DESC_OTHER, hid_desc_classify(d, LEN(d), NULL));
}

void test_long_item_is_skipped(void)
{
    static const uint8_t d[] = {
        0xFE, 0x03, 0x10, 0xAA, 0xBB, 0xCC,    /* long item, 3 data bytes */
        0x05, 0x01, 0x09, 0x02, 0xA1, 0x01, 0xC0,
    };
    uint16_t page = 0;
    TEST_ASSERT_EQUAL(HID_DESC_MOUSE, hid_desc_classify(d, LEN(d), &page));
    TEST_ASSERT_EQUAL_HEX16(0x01, page);
}

void test_truncated_long_item_stops_cleanly(void)
{
    /* Claims 5 data bytes, only 1 present. Bytes after the header must not
     * be parsed as items (0x09 0x02 0xA1 would otherwise read as a mouse). */
    static const uint8_t d[] = { 0x05, 0x01, 0xFE, 0x05, 0x00, 0x09 };
    uint16_t page = 0;
    TEST_ASSERT_EQUAL(HID_DESC_OTHER, hid_desc_classify(d, LEN(d), &page));
    TEST_ASSERT_EQUAL_HEX16(0x01, page);
}

void test_truncated_long_item_header_stops_cleanly(void)
{
    static const uint8_t d[] = { 0xFE, 0x05 };
    TEST_ASSERT_EQUAL(HID_DESC_OTHER, hid_desc_classify(d, LEN(d), NULL));
}

void test_truncated_short_item_data_stops_cleanly(void)
{
    /* Usage Page with a 2-byte value but only one byte left. */
    static const uint8_t d[] = { 0x06, 0x60 };
    uint16_t page = 0xDEAD;
    TEST_ASSERT_EQUAL(HID_DESC_OTHER, hid_desc_classify(d, LEN(d), &page));
    TEST_ASSERT_EQUAL_HEX16(0, page);
}

void test_truncated_after_collection_keeps_what_was_seen(void)
{
    /* Cut inside the mouse collection: the top-level usage already decided. */
    TEST_ASSERT_EQUAL(HID_DESC_MOUSE, hid_desc_classify(k_mouse, 7, NULL));
}

void test_truncated_before_collection_is_other(void)
{
    TEST_ASSERT_EQUAL(HID_DESC_OTHER, hid_desc_classify(k_mouse, 4, NULL));
}

void test_empty_and_null_are_other(void)
{
    uint16_t page = 0xDEAD;
    TEST_ASSERT_EQUAL(HID_DESC_OTHER, hid_desc_classify(NULL, 0, &page));
    TEST_ASSERT_EQUAL_HEX16(0, page);
    TEST_ASSERT_EQUAL(HID_DESC_OTHER, hid_desc_classify(k_mouse, 0, NULL));
}

/* Push Generic Desktop, switch to a vendor page, Pop back, then a Mouse
 * collection: the Usage resolves against the restored page. */
void test_push_pop_restores_usage_page_for_mouse(void)
{
    static const uint8_t d[] = {
        0x05, 0x01,        /* Usage Page (Generic Desktop) */
        0xA4,              /* Push */
        0x06, 0x00, 0xFF,  /* Usage Page (Vendor 0xFF00) */
        0xB4,              /* Pop -> Generic Desktop */
        0x09, 0x02,        /* Usage (Mouse) */
        0xA1, 0x01, 0xC0,
    };
    uint16_t page = 0;
    TEST_ASSERT_EQUAL(HID_DESC_MOUSE, hid_desc_classify(d, LEN(d), &page));
    TEST_ASSERT_EQUAL_HEX16(0x01, page);
}

void test_push_pop_restores_usage_page_for_keyboard(void)
{
    static const uint8_t d[] = {
        0x05, 0x01, 0xA4, 0x05, 0x0C, 0xB4,
        0x09, 0x06, 0xA1, 0x01, 0xC0,
    };
    TEST_ASSERT_EQUAL(HID_DESC_KEYBOARD, hid_desc_classify(d, LEN(d), NULL));
}

/* Without the Pop, the same Usage lands on the vendor page. */
void test_push_then_vendor_page_without_pop_is_other(void)
{
    static const uint8_t d[] = {
        0x05, 0x01, 0xA4, 0x06, 0x00, 0xFF,
        0x09, 0x02, 0xA1, 0x01, 0xC0,
    };
    TEST_ASSERT_EQUAL(HID_DESC_OTHER, hid_desc_classify(d, LEN(d), NULL));
}

/* Pop restores a vendor page too: a Mouse usage after it is not a mouse. */
void test_pop_restores_vendor_page(void)
{
    static const uint8_t d[] = {
        0x06, 0x00, 0xFF, 0xA4, 0x05, 0x01, 0xB4,
        0x09, 0x02, 0xA1, 0x01, 0xC0,
    };
    TEST_ASSERT_EQUAL(HID_DESC_OTHER, hid_desc_classify(d, LEN(d), NULL));
}

/* Nine Pushes overflow the 8-deep stack; the unmatched ninth Pop must not
 * disturb the page, and the remaining Pops still pair up correctly. */
void test_push_overflow_keeps_pops_paired(void)
{
    static const uint8_t d[] = {
        0x05, 0x01,                                     /* Generic Desktop */
        0xA4,                                           /* Push #1 (GD) */
        0x06, 0x00, 0xFF,                               /* vendor */
        0xA4, 0xA4, 0xA4, 0xA4, 0xA4, 0xA4, 0xA4, 0xA4, /* Push #2..#9 */
        0xB4, 0xB4, 0xB4, 0xB4, 0xB4, 0xB4, 0xB4, 0xB4, /* Pop #9..#2 (vendor) */
        0xB4,                                           /* Pop #1 -> GD */
        0x09, 0x02, 0xA1, 0x01, 0xC0,
    };
    TEST_ASSERT_EQUAL(HID_DESC_MOUSE, hid_desc_classify(d, LEN(d), NULL));
}

void test_pop_on_empty_stack_is_ignored(void)
{
    static const uint8_t d[] = {
        0x05, 0x01, 0xB4, 0x09, 0x02, 0xA1, 0x01, 0xC0,
    };
    TEST_ASSERT_EQUAL(HID_DESC_MOUSE, hid_desc_classify(d, LEN(d), NULL));
}

static void test_unmatched_end_does_not_hide_next_collection(void)
{
    const uint8_t desc[] = { 0xc0, 0x05, 1, 0x09, 2, 0xa1, 1, 0xc0 };
    TEST_ASSERT_EQUAL(HID_DESC_MOUSE, hid_desc_classify(desc, LEN(desc), NULL));
}

int main(void)
{
    UNITY_BEGIN();
    RUN_TEST(test_unmatched_end_does_not_hide_next_collection);
    RUN_TEST(test_mouse_is_mouse);
    RUN_TEST(test_composite_mouse_with_report_id_is_mouse);
    RUN_TEST(test_keyboard_is_keyboard);
    RUN_TEST(test_keypad_is_keyboard);
    RUN_TEST(test_top_level_pointer_is_mouse);
    RUN_TEST(test_vial_raw_hid_is_other_and_reports_vendor_page);
    RUN_TEST(test_consumer_control_is_other);
    RUN_TEST(test_system_control_on_generic_desktop_is_other);
    RUN_TEST(test_nested_pointer_in_joystick_is_not_a_mouse);
    RUN_TEST(test_keyboard_and_mouse_composite_prefers_mouse);
    RUN_TEST(test_extended_usage_carries_its_own_page);
    RUN_TEST(test_usage_does_not_leak_past_a_main_item);
    RUN_TEST(test_long_item_is_skipped);
    RUN_TEST(test_truncated_long_item_stops_cleanly);
    RUN_TEST(test_truncated_long_item_header_stops_cleanly);
    RUN_TEST(test_truncated_short_item_data_stops_cleanly);
    RUN_TEST(test_truncated_after_collection_keeps_what_was_seen);
    RUN_TEST(test_push_pop_restores_usage_page_for_mouse);
    RUN_TEST(test_push_pop_restores_usage_page_for_keyboard);
    RUN_TEST(test_push_then_vendor_page_without_pop_is_other);
    RUN_TEST(test_pop_restores_vendor_page);
    RUN_TEST(test_push_overflow_keeps_pops_paired);
    RUN_TEST(test_pop_on_empty_stack_is_ignored);
    RUN_TEST(test_truncated_before_collection_is_other);
    RUN_TEST(test_empty_and_null_are_other);
    return UNITY_END();
}
