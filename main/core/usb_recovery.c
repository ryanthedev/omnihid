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

/* ---- Runtime health ---------------------------------------------------- */

void usb_health_init(usb_health_t *h)
{
    h->fails = 0;
    h->cycles = 0;
    h->last_report_ms = 0;
}

bool usb_health_is_idle(uint32_t now_ms, uint32_t last_report_ms)
{
    return (uint32_t)(now_ms - last_report_ms) >= USB_HEALTH_IDLE_MS;
}

bool usb_health_should_probe(usb_health_t *h, uint32_t now_ms,
                             uint32_t last_report_ms)
{
    if (last_report_ms != h->last_report_ms) {
        h->last_report_ms = last_report_ms;
        h->fails = 0;
        h->cycles = 0;
    }
    return usb_health_is_idle(now_ms, last_report_ms);
}

void usb_health_record_cycle(usb_health_t *h)
{
    if (h->cycles < USB_HEALTH_MAX_CYCLES) {
        h->cycles++;
    }
    h->fails = 0;
}

usb_health_action_t usb_health_on_probe(usb_health_t *h, bool ok)
{
    if (ok) {
        h->fails = 0;
        h->cycles = 0;
        return USB_HEALTH_NONE;
    }
    if (h->fails < USB_HEALTH_PROBE_FAILS) {
        h->fails++;
    }
    if (h->fails < USB_HEALTH_PROBE_FAILS) {
        return USB_HEALTH_NONE;
    }
    if (h->cycles >= USB_HEALTH_MAX_CYCLES) {
        return USB_HEALTH_REBOOT;
    }
    usb_health_record_cycle(h);
    return USB_HEALTH_CYCLE;
}

usb_health_action_t usb_health_on_probe_result(usb_health_t *h, bool ok,
                                               uint32_t last_report_ms)
{
    if (last_report_ms != h->last_report_ms) {
        /* A report arrived during the probe: the bus is alive. */
        h->last_report_ms = last_report_ms;
        h->fails = 0;
        h->cycles = 0;
        return USB_HEALTH_NONE;
    }
    return usb_health_on_probe(h, ok);
}

usb_health_action_t usb_health_on_missing(usb_health_t *h)
{
    if (h->cycles == 0) {
        h->fails = 0;   /* unplugged: nothing to judge */
        return USB_HEALTH_NONE;
    }
    return usb_health_on_probe(h, false);
}
