/* Mock nimble/nimble_port_freertos.h for host-side testing */
#ifndef MOCK_NIMBLE_PORT_FREERTOS_H
#define MOCK_NIMBLE_PORT_FREERTOS_H
#include "esp_err.h"
static inline void nimble_port_freertos_deinit(void) { }
/* Defined by the test, so it can check what exists when the host task starts. */
esp_err_t esp_nimble_enable(void (*fn)(void *));
#endif
