/* Mock nimble/nimble_port.h for host-side testing */
#ifndef MOCK_NIMBLE_PORT_H
#define MOCK_NIMBLE_PORT_H
#include "esp_err.h"
static inline esp_err_t esp_nimble_init(void) { return ESP_OK; }
static inline void nimble_port_run(void) { }
#endif
