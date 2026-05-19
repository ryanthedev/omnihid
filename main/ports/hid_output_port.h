/*
 * hid_output_port.h -- Output port interface for sending HID reports to targets.
 *
 * Adapters (e.g., BLE) fill this struct with their implementations.
 * Core logic receives a pointer to this struct and calls through it.
 * No ESP-IDF includes -- compiles with plain gcc.
 */
#ifndef HID_OUTPUT_PORT_H
#define HID_OUTPUT_PORT_H

#include "core/hid_event.h"

/*
 * Function pointer types for output operations.
 * Return 0 on success, non-zero on failure.
 */
typedef int (*hid_output_send_keyboard_fn)(uint8_t target,
                                           const hid_keyboard_report_t *report,
                                           void *ctx);

typedef int (*hid_output_send_mouse_fn)(uint8_t target,
                                        const hid_mouse_report_t *report,
                                        void *ctx);

/*
 * Optional notification: called when the active target changes.
 *
 * Allows the adapter to update connection parameters for the old and new
 * targets (e.g., switch active target to low-latency interval, move inactive
 * target to power-saving interval). May be NULL -- bridge is NULL-safe.
 *
 * Called AFTER zero-reports have been sent to old_target and AFTER the
 * active target index has been updated.
 */
typedef void (*hid_output_on_switch_fn)(uint8_t old_target, uint8_t new_target,
                                        void *ctx);

/*
 * Output port: sends HID reports to a specific target device.
 * Adapter creates and fills this struct; core receives a pointer.
 */
typedef struct {
    hid_output_send_keyboard_fn send_keyboard;
    hid_output_send_mouse_fn    send_mouse;
    hid_output_on_switch_fn     on_target_switch; /* optional, may be NULL */
    void                       *ctx;  /* Adapter-owned context */
} hid_output_port_t;

#endif /* HID_OUTPUT_PORT_H */
