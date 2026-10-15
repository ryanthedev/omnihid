/*
 * usb_recovery.h -- decide when to power-cycle the USB port at boot.
 *
 * The input keyboard sits behind a hub (the hub enumerates at address 1, the
 * keyboard at 2). A target switch reboots the chip without cutting VBUS, so
 * the hub stays powered through it, and on roughly 1 boot in 100 the hub
 * comes back while the keyboard behind it never does. No error is logged;
 * the keyboard just stays dark until it is replugged.
 *
 * This module is the policy only, with no hardware calls, so it can be tested
 * on the host. The USB adapter polls it and does what it says:
 *
 *   - A HID device has appeared: done, nothing to recover.
 *   - Nothing on the bus at all: keep waiting (the keyboard is unplugged,
 *     and power-cycling an empty port fixes nothing).
 *   - Something on the bus (the hub) but no HID device for
 *     USB_RECOVERY_WAIT_MS: power-cycle the port, the software equivalent of
 *     a replug. The wait restarts after each cycle so the bus can enumerate.
 *   - After USB_RECOVERY_MAX_ATTEMPTS cycles: give up once, then done, so an
 *     odd device can never put the port in an endless power loop.
 */
#ifndef USB_RECOVERY_H
#define USB_RECOVERY_H

#include <stdbool.h>
#include <stdint.h>

/* A healthy boot has the keyboard up about 0.5 s after USB Host installs. */
#define USB_RECOVERY_WAIT_MS       3000
#define USB_RECOVERY_MAX_ATTEMPTS  3

typedef enum {
    USB_RECOVERY_WAIT,      /* nothing to do yet */
    USB_RECOVERY_CYCLE,     /* power-cycle the root port now */
    USB_RECOVERY_GIVE_UP,   /* returned once, after the last attempt failed */
    USB_RECOVERY_DONE,      /* finished: stop polling */
} usb_recovery_action_t;

typedef struct {
    uint32_t since_ms;      /* start of the current wait */
    uint8_t  attempts;      /* cycles performed */
    bool     finished;
} usb_recovery_t;

void usb_recovery_init(usb_recovery_t *r, uint32_t now_ms);

/*
 * hid_seen:      a HID interface has connected since boot.
 * devices_on_bus: devices the USB Host currently knows (hub included).
 */
usb_recovery_action_t usb_recovery_poll(usb_recovery_t *r, uint32_t now_ms,
                                        bool hid_seen, int devices_on_bus);

#endif /* USB_RECOVERY_H */
