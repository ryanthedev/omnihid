/*
 * hid_input_port.h -- Input port interface for HID device lifecycle.
 *
 * Adapters (e.g., USB Host) fill this struct with their implementations.
 * The actual report delivery happens by calling bridge functions directly
 * from adapter callbacks -- this port handles lifecycle (start/stop) only.
 * No ESP-IDF includes -- compiles with plain gcc.
 */
#ifndef HID_INPUT_PORT_H
#define HID_INPUT_PORT_H

/*
 * Function pointer types for input lifecycle operations.
 * Return 0 on success, non-zero on failure.
 */
typedef int (*hid_input_start_fn)(void *ctx);
typedef int (*hid_input_stop_fn)(void *ctx);

/*
 * Input port: manages HID input device lifecycle.
 * Adapter creates and fills this struct; core receives a pointer.
 */
typedef struct {
    hid_input_start_fn  start;
    hid_input_stop_fn   stop;
    void               *ctx;  /* Adapter-owned context */
} hid_input_port_t;

#endif /* HID_INPUT_PORT_H */
