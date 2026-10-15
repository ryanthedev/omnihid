/*
 * usb_recovery.c -- see usb_recovery.h.
 */
#include "core/usb_recovery.h"

void usb_recovery_init(usb_recovery_t *r, uint32_t now_ms)
{
    r->since_ms = now_ms;
    r->attempts = 0;
    r->finished = false;
}

usb_recovery_action_t usb_recovery_poll(usb_recovery_t *r, uint32_t now_ms,
                                        bool hid_seen, int devices_on_bus)
{
    if (r->finished) {
        return USB_RECOVERY_DONE;
    }
    if (hid_seen) {
        r->finished = true;
        return USB_RECOVERY_DONE;
    }
    if (devices_on_bus <= 0) {
        /* Unplugged. Restart the wait so a keyboard plugged in later gets
         * the full window to enumerate before anything is judged. */
        r->since_ms = now_ms;
        return USB_RECOVERY_WAIT;
    }
    if ((uint32_t)(now_ms - r->since_ms) < USB_RECOVERY_WAIT_MS) {
        return USB_RECOVERY_WAIT;
    }
    if (r->attempts >= USB_RECOVERY_MAX_ATTEMPTS) {
        r->finished = true;
        return USB_RECOVERY_GIVE_UP;
    }
    r->attempts++;
    r->since_ms = now_ms;
    return USB_RECOVERY_CYCLE;
}
