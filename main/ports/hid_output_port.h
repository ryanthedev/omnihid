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
 * Output port: sends HID reports to a specific target device.
 * Adapter creates and fills this struct; core receives a pointer.
 */
typedef struct {
    hid_output_send_keyboard_fn send_keyboard;
    hid_output_send_mouse_fn    send_mouse;
    void                       *ctx;  /* Adapter-owned context */
} hid_output_port_t;

#endif /* HID_OUTPUT_PORT_H */
