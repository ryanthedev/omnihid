/*
 * usb_hub_probe.h -- independent external-hub EP0 GET_STATUS diagnostic probe
 * for USB_FREEZE events.
 *
 * Uses a dedicated diagnostic USB Host client and control transfer owned by
 * usb_event_task. Never closes the hub device or frees its transfer while a
 * control URB is in flight.
 */
#ifndef USB_HUB_PROBE_H
#define USB_HUB_PROBE_H

#include <stdbool.h>
#include <stdint.h>

typedef enum {
    USB_HUB_PROBE_OK,
    USB_HUB_PROBE_UNAVAIL,
    USB_HUB_PROBE_TIMEOUT,
    USB_HUB_PROBE_ERROR,
} usb_hub_probe_result_t;

/* Register the dedicated diagnostic USB client and allocate its EP0 transfer.
 * Call once after usb_host_install() succeeds. */
void usb_hub_probe_init(void);

/* Non-blocking drain of diagnostic client events (prevents NEW_DEV queue
 * overflow) and deferred close of any hub device whose timed-out URB has since
 * completed. Call periodically from usb_event_task. */
void usb_hub_probe_poll(void);

/* Probe the external hub (bDeviceClass == USB_CLASS_HUB) with standard EP0
 * GET_STATUS (0x80, 0x00, 0, 0, len=2, 200 ms timeout) and log
 * "USB_FREEZE hub_probe=...". Call ONLY on USB_FREEZE after snapshot capture
 * and before recovery. */
usb_hub_probe_result_t usb_hub_probe_run(void);

/* True while a timed-out hub probe URB is still owned by usb_host. */
bool usb_hub_probe_is_inflight(void);

/* Called after usb_host_lib_set_root_port_power(false) when a hub probe timed
 * out: pumps the diagnostic client for a bounded wait, closes the hub device
 * once idle, or retains ownership for deferred cleanup without delaying power
 * restoration. */
void usb_hub_probe_after_power_off(void);

#endif /* USB_HUB_PROBE_H */
