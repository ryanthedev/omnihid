/*
 * hid_event.h -- HID report types matching USB boot protocol.
 *
 * These structs must compile with plain gcc (no ESP-IDF includes).
 * Keyboard: 8 bytes per USB HID boot protocol.
 * Mouse: 4 bytes per USB HID boot protocol.
 */
#ifndef HID_EVENT_H
#define HID_EVENT_H

#include <stdint.h>
#include <stddef.h>

/* ---------- Modifier key bit masks (byte 0 of keyboard report) ---------- */
#define HID_MOD_LEFT_CTRL   (1 << 0)
#define HID_MOD_LEFT_SHIFT  (1 << 1)
#define HID_MOD_LEFT_ALT    (1 << 2)
#define HID_MOD_LEFT_GUI    (1 << 3)
#define HID_MOD_RIGHT_CTRL  (1 << 4)
#define HID_MOD_RIGHT_SHIFT (1 << 5)
#define HID_MOD_RIGHT_ALT   (1 << 6)
#define HID_MOD_RIGHT_GUI   (1 << 7)
#define HID_MOD_ANY_SHIFT   (HID_MOD_LEFT_SHIFT | HID_MOD_RIGHT_SHIFT)

/* ---------- HID usage codes for target switching and mic chords ---------- */
#define HID_KEY_1   0x1E
#define HID_KEY_2   0x1F
#define HID_KEY_3   0x20
#define HID_KEY_4   0x21
#define HID_KEY_M   0x10

/* ---------- HID usage codes for settings mode ---------- */
#define HID_KEY_0      0x27
#define HID_KEY_S      0x16
#define HID_KEY_L      0x0F
#define HID_KEY_K      0x0E
#define HID_KEY_9      0x26
#define HID_KEY_LBRACKET 0x2F
#define HID_KEY_RBRACKET 0x30
#define HID_KEY_MINUS  0x2D
#define HID_KEY_EQUAL  0x2E
#define HID_KEY_ESC    0x29
#define HID_KEY_BACKSPACE 0x2A

/* ---------- Keyboard boot report (8 bytes) ---------- */
typedef struct {
    uint8_t modifiers;   /* Modifier bitmap (see HID_MOD_* above) */
    uint8_t reserved;    /* Always 0x00 */
    uint8_t keys[6];     /* Up to 6 simultaneous key codes (0x00 = none) */
} __attribute__((packed)) hid_keyboard_report_t;

/* ---------- Mouse movement event (internal, NOT a wire format) ----------
 *
 * X/Y are wider than the 8-bit USB/BLE boot-protocol fields on purpose. The
 * USB mouse reports at ~118Hz but a BLE link only transmits once per
 * connection interval (~15ms), so an output adapter has to combine several
 * input reports into one transmission -- and a combined delta routinely
 * exceeds what a signed byte holds. Clamping to the wire range is the output
 * adapter's job, at the moment it builds the packet; carrying anything that
 * does not fit is too (see ble_hid_adapter). Keeping this struct wider means
 * motion is never destroyed before it reaches the layer that owns that
 * decision. */
typedef struct {
    uint8_t buttons;     /* Button bitmap: bit0=left, bit1=right, bit2=middle */
    int16_t x;           /* X displacement (relative), full resolution */
    int16_t y;           /* Y displacement (relative), full resolution */
    /* Wider than the 8-bit wire field for the same reason X/Y are: the
     * trackball's scroll axis is scaled, so one input report can produce more
     * than a byte's worth of output. Clamping belongs to the output adapter,
     * at the moment it builds the packet. */
    int16_t wheel;       /* Scroll displacement (relative), full resolution */
    int16_t pan;         /* Horizontal scroll, positive to the right */
} hid_mouse_report_t;

/* Maximum number of switchable targets */
#define OMNIHID_MAX_TARGETS 4

#endif /* HID_EVENT_H */
