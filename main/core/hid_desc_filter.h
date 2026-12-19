/*
 * hid_desc_filter.h -- classify a HID Report Descriptor by its top-level usage.
 *
 * Why this exists: the ESP32-S3 USB host controller (DWC2) has only 8 host
 * channels, and every started HID interface holds one for its interrupt IN
 * endpoint. A keyboard behind a hub, plus a trackball exposing several
 * "NONE"-protocol interfaces (Vial/QMK raw HID, consumer control, system
 * control, ...), runs the controller out of channels and input silently stops.
 * The adapter reads each non-boot interface's report descriptor and only
 * starts the ones that carry a mouse or keyboard; the rest are closed.
 *
 * Pure C, no ESP-IDF: tested on the host.
 *
 * Classification walks the descriptor's short and long items (HID 1.11,
 * section 6.2.2) and looks at the Usage attached to each top-level
 * Collection:
 *   - Generic Desktop (0x01) / Mouse (0x02) or Pointer (0x01) -> MOUSE
 *   - Generic Desktop (0x01) / Keyboard (0x06) or Keypad (0x07) -> KEYBOARD
 *   - anything else (vendor 0xFF60 raw HID, consumer 0x0C, ...)  -> OTHER
 * Nested collections are ignored, so a joystick's inner Pointer collection
 * does not make it a mouse.
 *
 * A composite descriptor (report IDs) can hold several top-level
 * collections. MOUSE wins over KEYBOARD: the adapter parses every non-boot
 * interface as a mouse, and either answer starts the interface anyway.
 *
 * A truncated descriptor is classified from the items that fit; the walk
 * stops at the first item whose data would run past the end.
 */
#ifndef HID_DESC_FILTER_H
#define HID_DESC_FILTER_H

#include <stddef.h>
#include <stdint.h>

#define HID_USAGE_PAGE_GENERIC_DESKTOP  0x01
#define HID_USAGE_GD_POINTER            0x01
#define HID_USAGE_GD_MOUSE              0x02
#define HID_USAGE_GD_KEYBOARD           0x06
#define HID_USAGE_GD_KEYPAD             0x07

typedef enum {
    HID_DESC_OTHER = 0,
    HID_DESC_MOUSE,
    HID_DESC_KEYBOARD,
} hid_desc_type_t;

/*
 * desc, len:         the raw report descriptor. desc may be NULL when len is 0.
 * first_usage_page:  optional (may be NULL). Receives the value of the first
 *                    Usage Page item in the descriptor, or 0 if there is none.
 *                    For logging which kind of interface was skipped.
 */
hid_desc_type_t hid_desc_classify(const uint8_t *desc, size_t len,
                                  uint16_t *first_usage_page);

#endif /* HID_DESC_FILTER_H */
