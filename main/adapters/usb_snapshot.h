/*
 * usb_snapshot.h -- read-only pictures of the USB host controller.
 *
 * For a keyboard that froze: recovering it power-cycles the port and destroys
 * what the controller knew. This reads its registers, twice, about 20 ms
 * apart, so what moved and what stood still can be compared. It writes no
 * register and sends nothing on the bus.
 *
 * Not reentrant: both calls belong to usb_event_task.
 */
#ifndef USB_SNAPSHOT_H
#define USB_SNAPSHOT_H

/* Take both snapshots into static memory. Blocks for 20 to 30 ms. */
void usb_snapshot_capture(void);

/* Log the last capture, every line starting with prefix. */
void usb_snapshot_print(const char *prefix);

#endif /* USB_SNAPSHOT_H */
