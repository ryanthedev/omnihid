/*
 * hid_desc_filter.c -- see hid_desc_filter.h.
 */
#include "core/hid_desc_filter.h"

#include <stdbool.h>

/* Item prefix fields (HID 1.11, 6.2.2.2). */
#define ITEM_LONG_PREFIX     0xFE
#define ITEM_TYPE_MAIN       0
#define ITEM_TYPE_GLOBAL     1
#define ITEM_TYPE_LOCAL      2
#define MAIN_TAG_COLLECTION  0x0A
#define MAIN_TAG_END_COLL    0x0C
#define GLOBAL_TAG_USAGE_PG  0x00
#define GLOBAL_TAG_PUSH      0x0A
#define GLOBAL_TAG_POP       0x0B
#define GLOBAL_STACK_DEPTH   8
#define LOCAL_TAG_USAGE      0x00

static uint32_t item_value(const uint8_t *data, size_t size)
{
    uint32_t v = 0;
    for (size_t i = 0; i < size; i++) {
        v |= (uint32_t)data[i] << (8u * (uint32_t)i);
    }
    return v;
}

static hid_desc_type_t usage_type(uint32_t page, uint32_t usage)
{
    if (page != HID_USAGE_PAGE_GENERIC_DESKTOP) {
        return HID_DESC_OTHER;
    }
    switch (usage) {
    case HID_USAGE_GD_MOUSE:
    case HID_USAGE_GD_POINTER:
        return HID_DESC_MOUSE;
    case HID_USAGE_GD_KEYBOARD:
    case HID_USAGE_GD_KEYPAD:
        return HID_DESC_KEYBOARD;
    default:
        return HID_DESC_OTHER;
    }
}

hid_desc_type_t hid_desc_classify(const uint8_t *desc, size_t len,
                                  uint16_t *first_usage_page)
{
    bool     have_first_page = false;
    uint16_t first_page      = 0;
    uint32_t usage_page      = 0;      /* current global Usage Page */
    bool     have_usage      = false;  /* a Usage local item since the last main item */
    uint32_t usage           = 0;
    bool     usage_extended  = false;  /* 4-byte Usage: page in the high 16 bits */
    unsigned depth           = 0;      /* collection nesting */
    bool     saw_mouse       = false;
    bool     saw_keyboard    = false;
    /* Push/Pop save and restore the global state; only Usage Page matters
     * here. Pushes beyond the stack are counted so their Pops stay paired. */
    uint32_t page_stack[GLOBAL_STACK_DEPTH];
    unsigned stack_top       = 0;
    unsigned stack_overflow  = 0;

    size_t pos = 0;
    while (desc != NULL && pos < len) {
        uint8_t prefix = desc[pos];

        if (prefix == ITEM_LONG_PREFIX) {
            /* Long item: prefix, bDataSize, bLongItemTag, data. No long item
             * tags are defined, so it is skipped whole. */
            if (len - pos < 3) {
                break;
            }
            size_t data_size = desc[pos + 1];
            if (len - pos - 3 < data_size) {
                break;
            }
            pos += 3 + data_size;
            continue;
        }

        size_t  size = (size_t)(prefix & 0x03u);
        if (size == 3) {
            size = 4;
        }
        uint8_t type = (uint8_t)((prefix >> 2) & 0x03u);
        uint8_t tag  = (uint8_t)((prefix >> 4) & 0x0Fu);

        if (len - pos - 1 < size) {
            break;   /* truncated: the item's data runs past the end */
        }
        uint32_t value = item_value(&desc[pos + 1], size);
        pos += 1 + size;

        if (type == ITEM_TYPE_GLOBAL && tag == GLOBAL_TAG_USAGE_PG) {
            usage_page = value;
            if (!have_first_page) {
                have_first_page = true;
                first_page = (uint16_t)value;
            }
        } else if (type == ITEM_TYPE_GLOBAL && tag == GLOBAL_TAG_PUSH) {
            if (stack_top < GLOBAL_STACK_DEPTH) {
                page_stack[stack_top++] = usage_page;
            } else {
                stack_overflow++;
            }
        } else if (type == ITEM_TYPE_GLOBAL && tag == GLOBAL_TAG_POP) {
            if (stack_overflow > 0) {
                stack_overflow--;   /* its state was never saved */
            } else if (stack_top > 0) {
                usage_page = page_stack[--stack_top];
            }
        } else if (type == ITEM_TYPE_LOCAL && tag == LOCAL_TAG_USAGE) {
            have_usage     = true;
            usage          = value;
            usage_extended = (size == 4);
        } else if (type == ITEM_TYPE_MAIN) {
            if (tag == MAIN_TAG_COLLECTION) {
                if (depth == 0 && have_usage) {
                    uint32_t page = usage_extended ? (usage >> 16) : usage_page;
                    uint32_t id   = usage_extended ? (usage & 0xFFFFu) : usage;
                    hid_desc_type_t t = usage_type(page, id);
                    if (t == HID_DESC_MOUSE) {
                        saw_mouse = true;
                    } else if (t == HID_DESC_KEYBOARD) {
                        saw_keyboard = true;
                    }
                }
                depth++;
            } else if (tag == MAIN_TAG_END_COLL) {
                if (depth > 0) {
                    depth--;
                }
            }
            /* Local items apply to the next main item only. */
            have_usage = false;
        }
    }

    if (first_usage_page != NULL) {
        *first_usage_page = first_page;
    }
    if (saw_mouse) {
        return HID_DESC_MOUSE;
    }
    if (saw_keyboard) {
        return HID_DESC_KEYBOARD;
    }
    return HID_DESC_OTHER;
}
