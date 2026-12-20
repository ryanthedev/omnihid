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

/* =========================================================================
 * Runtime health: catch a keyboard that froze AFTER boot.
 *
 * The boot policy above stops once a HID device is up. In the field the USB
 * side has also frozen mid-session: no error, no disconnect, the keyboard
 * just stops producing reports until the board is power-cycled. A keyboard
 * that is merely not being typed on looks the same from the report stream,
 * so once the stream has been idle for USB_HEALTH_IDLE_MS the adapter asks
 * the keyboard a question over the control pipe (GET_PROTOCOL) and feeds
 * the answer here:
 *
 *   - Any successful probe, or any new USB report: healthy, counters reset.
 *   - USB_HEALTH_PROBE_FAILS consecutive failed probes: power-cycle the root
 *     port (USB_HEALTH_CYCLE). The failure count restarts after each cycle.
 *   - Still failing after USB_HEALTH_MAX_CYCLES cycles: reboot the chip
 *     (USB_HEALTH_REBOOT), the last resort short of a physical replug.
 *
 * The keyboard can also be missing at probe time. Before any cycle that is
 * an unplug and nothing is judged; after a cycle it means the keyboard did
 * not come back, and it counts as a failed probe.
 *
 * Owned by a single task; no locking.
 * ========================================================================= */
#define USB_HEALTH_IDLE_MS       3000
#define USB_HEALTH_PROBE_FAILS   2
#define USB_HEALTH_MAX_CYCLES    2

typedef enum {
    USB_HEALTH_NONE,        /* healthy, or not enough evidence yet */
    USB_HEALTH_CYCLE,       /* power-cycle the root port now */
    USB_HEALTH_REBOOT,      /* cycling did not help: restart the chip */
} usb_health_action_t;

typedef struct {
    uint8_t  fails;           /* consecutive failed probes since the last cycle */
    uint8_t  cycles;          /* port cycles since the keyboard was last healthy */
    uint32_t last_report_ms;  /* report timestamp seen at the previous check */
} usb_health_t;

void usb_health_init(usb_health_t *h);

/* True once the report stream has been quiet for USB_HEALTH_IDLE_MS. */
bool usb_health_is_idle(uint32_t now_ms, uint32_t last_report_ms);

/*
 * Call before probing, with the timestamp of the latest USB input report.
 * A report newer than the last check proves the bus is alive and resets the
 * counters. Returns true if the stream is idle and a probe is due.
 */
bool usb_health_should_probe(usb_health_t *h, uint32_t now_ms,
                             uint32_t last_report_ms);

/* Account for a runtime cycle, including recovery outside the probe loop. */
void usb_health_record_cycle(usb_health_t *h);

/* Feed one probe result. */
usb_health_action_t usb_health_on_probe(usb_health_t *h, bool ok);

/*
 * Feed one probe result, re-reading the report timestamp AFTER the probe
 * returned. The probe is a blocking control transfer; if an input report
 * arrived while it ran, the keyboard is alive whatever the probe said, so
 * the counters reset and nothing is cycled or rebooted. Otherwise this is
 * usb_health_on_probe().
 */
usb_health_action_t usb_health_on_probe_result(usb_health_t *h, bool ok,
                                               uint32_t last_report_ms);

/* The keyboard to probe is not on the bus (see above). */
usb_health_action_t usb_health_on_missing(usb_health_t *h);

#endif /* USB_RECOVERY_H */
