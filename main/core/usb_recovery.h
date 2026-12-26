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
 *   - Any answer, even a rejection, or any new USB report: healthy, counters
 *     reset.
 *   - USB_HEALTH_PROBE_FAILS consecutive failed probes: power-cycle the root
 *     port (USB_HEALTH_CYCLE). The failure count restarts after each cycle.
 *     A second failure counts only USB_HEALTH_FAIL_GAP_MS after the first was
 *     recorded and USB_HEALTH_FREEZE_MS after the first probe was sent. The
 *     USB stack cannot cancel a request that timed out, so on a frozen
 *     keyboard the next probe fails at once because that one is still
 *     pending: the same silence, not new evidence.
 *   - Still failing after USB_HEALTH_MAX_CYCLES cycles: reboot the chip
 *     (USB_HEALTH_REBOOT), the last resort short of a physical replug.
 *
 * The keyboard can also be missing at probe time. Before any cycle that is
 * an unplug and nothing is judged; after a cycle it means the keyboard did
 * not come back, and it counts as a failed probe -- but not until
 * USB_HEALTH_SETTLE_MS after the port was powered on again, because a normal
 * enumeration takes about 0.9 s.
 *
 * Owned by a single task; no locking.
 * ========================================================================= */
#define USB_HEALTH_IDLE_MS          1000
#define USB_HEALTH_PROBE_TIMEOUT_MS 1000
#define USB_HEALTH_PROBE_FAILS      2
#define USB_HEALTH_FAIL_GAP_MS      1000
#define USB_HEALTH_FREEZE_MS        2000
#define USB_HEALTH_SETTLE_MS        3000
#define USB_HEALTH_MAX_CYCLES       2

typedef enum {
    USB_HEALTH_NONE,        /* healthy, or not enough evidence yet */
    USB_HEALTH_CYCLE,       /* power-cycle the root port now */
    USB_HEALTH_REBOOT,      /* cycling did not help: restart the chip */
} usb_health_action_t;

typedef enum {
    USB_PROBE_ANSWERED,     /* the keyboard answered, if only to reject it */
    USB_PROBE_TIMEOUT,      /* sent, no answer in time; it stays pending */
    USB_PROBE_PENDING,      /* not sent: an earlier request is still pending */
    USB_PROBE_FAILED,       /* any other error */
} usb_probe_outcome_t;

typedef struct {
    uint8_t  fails;           /* consecutive failed probes since the last cycle */
    uint8_t  cycles;          /* port cycles since the keyboard was last healthy */
    uint32_t last_report_ms;  /* report timestamp seen at the previous check */
    uint32_t first_asked_ms;  /* first failed probe: when it was sent ... */
    uint32_t first_failed_ms; /* ... and when it was recorded */
    bool     request_out;     /* the first failure left a request pending */
    bool     settling;        /* the port was cycled at power_on_ms */
    uint32_t power_on_ms;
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

/*
 * Judge one probe sent at asked_ms that ended at now_ms, with the timing rules
 * above. last_report_ms is read after the probe, as in
 * usb_health_on_probe_result().
 *
 * If a request was left pending and this probe was not refused for it, that
 * request has finished in between: a late answer. This probe is then the first
 * failure again. The cycles are kept, because the request can also have ended
 * with an error; only an answer seen by a probe clears them.
 */
usb_health_action_t usb_health_judge_probe(usb_health_t *h,
                                           usb_probe_outcome_t outcome,
                                           uint32_t asked_ms, uint32_t now_ms,
                                           uint32_t last_report_ms);

/* The keyboard to probe is not on the bus (see above). */
usb_health_action_t usb_health_on_missing(usb_health_t *h);

/* The port is powered again after a cycle at runtime: starts the settle time. */
void usb_health_port_powered(usb_health_t *h, uint32_t now_ms);

/* usb_health_on_missing(), but nothing is judged during the settle time. */
usb_health_action_t usb_health_judge_missing(usb_health_t *h, uint32_t now_ms);

/* Powering the port on can fail while the USB stack still handles the power
 * off. The caller tries again every USB_POWER_ON_RETRY_MS as long as this
 * returns true. */
#define USB_POWER_ON_RETRY_MS    100
#define USB_POWER_ON_GIVE_UP_MS  3000
bool usb_power_on_should_retry(uint32_t first_try_ms, uint32_t now_ms);

/* What the health probes said, for the freeze log. Zero-initialise it for
 * each keyboard connect. Takes no part in any decision. */
typedef struct {
    uint32_t ok_count;     /* successful probes since the last report */
    uint32_t slowest_ms;   /* slowest successful probe since the connect */
    uint32_t report_ms;    /* report timestamp ok_count belongs to */
} usb_probe_stats_t;

void usb_probe_stats_ok(usb_probe_stats_t *s, uint32_t took_ms,
                        uint32_t last_report_ms);

/* Successful probes since the report at last_report_ms. */
uint32_t usb_probe_stats_ok_count(const usb_probe_stats_t *s,
                                  uint32_t last_report_ms);

/* =========================================================================
 * Transfer errors: restart an interface's IN transfer, but not for ever.
 *
 * The HID driver does not resubmit an IN transfer that failed, so the
 * adapter has to restart the interface. In the field a keyboard that dropped
 * off its hub failed every transfer at once, and restarting it without a
 * pause starved the idle task until the watchdog rebooted the board.
 *
 *   - Errors are counted per interface. An input report on that interface,
 *     or a new connect, starts the count again.
 *   - Errors 1..USB_RESTART_MAX: restart after 20, 50, 100, 250, 500, 500 ms.
 *     The caller waits for the nearest deadline (usb_restart_wait_ms) and
 *     then takes what is due (usb_restart_take_due). A disconnect in between
 *     cancels the restart.
 *   - The next error in a row: USB_RESTART_CYCLE, power-cycle the root port.
 *   - After USB_HEALTH_MAX_CYCLES such cycles in a row: USB_RESTART_GIVE_UP,
 *     once. The interface stays stopped until its next connect.
 *
 * There is no reboot for transfer errors. A reboot does to the keyboard only
 * what the port cycles already did (VBUS stays on), it drops the BLE link,
 * and doing it just once would need a flag that survives it.
 *
 * The cycles in a row must outlive the interface, because each one makes it
 * enumerate again. They are kept under an id the caller builds from the
 * device and interface number, and are forgotten after an input report on
 * that interface or USB_RESTART_FORGET_MS without a transfer error on it. A
 * keyboard that merely answers GET_PROTOCOL again does not clear them. A
 * cycle counts for every interface that was failing at the time, so several
 * interfaces of one bad device share the limit instead of each using it up.
 *
 * Owned by a single task; no locking.
 * ========================================================================= */
#define USB_RESTART_MAX         6
#define USB_RESTART_FORGET_MS   60000
#define USB_RESTART_SLOTS       8       /* the controller has 8 host channels */

typedef enum {
    USB_RESTART_IGNORE,     /* not a live interface, or already given up */
    USB_RESTART_LATER,      /* deadline stored: wait for usb_restart_take_due */
    USB_RESTART_CYCLE,      /* power-cycle the root port now */
    USB_RESTART_GIVE_UP,    /* returned once: leave the interface stopped */
} usb_restart_action_t;

typedef struct {
    const void *handle;     /* NULL: free slot */
    uint64_t    id;
    uint32_t    reports;    /* report count seen at the previous check */
    uint32_t    due_ms;     /* restart deadline, valid while pending */
    uint8_t     errors;     /* consecutive errors with no report since */
    bool        pending;
    bool        stopped;    /* given up */
} usb_restart_slot_t;

typedef struct {
    uint64_t id;
    uint32_t last_error_ms;
    uint8_t  cycles;        /* 0: free entry */
} usb_restart_history_t;

typedef struct {
    usb_restart_slot_t    slots[USB_RESTART_SLOTS];
    usb_restart_history_t history[USB_RESTART_SLOTS];
} usb_restart_t;

void usb_restart_init(usb_restart_t *r);

/* A new interface is about to start. Its report count starts at 0. Returns
 * its slot number, or -1 if all are taken. */
int usb_restart_connect(usb_restart_t *r, const void *handle, uint64_t id);

/* The interface is gone: forget it and any restart it was waiting for. */
void usb_restart_disconnect(usb_restart_t *r, const void *handle);

/* Slot number of a live interface, or -1. */
int usb_restart_find(const usb_restart_t *r, const void *handle);

/* Feed the number of input reports the interface has delivered since its
 * connect. Call it before usb_restart_on_error(). */
void usb_restart_on_reports(usb_restart_t *r, int slot, uint32_t reports);

/* An IN transfer failed at at_ms, or an attempted restart did. */
usb_restart_action_t usb_restart_on_error(usb_restart_t *r, const void *handle,
                                          uint32_t at_ms);

/* How long the caller may sleep: ms to the nearest deadline, at most max_ms. */
uint32_t usb_restart_wait_ms(const usb_restart_t *r, uint32_t now_ms,
                             uint32_t max_ms);

/* The slot whose restart is due (the oldest deadline first), or -1. Each
 * deadline is returned once. Call it regularly: it also ages the cycles. */
int usb_restart_take_due(usb_restart_t *r, uint32_t now_ms);

/* The interface was given up and is waiting for its next connect. */
bool usb_restart_is_stopped(const usb_restart_t *r, const void *handle);

#endif /* USB_RECOVERY_H */
