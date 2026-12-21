/* Mock nimble/nimble_port.h for host-side testing */
#ifndef MOCK_NIMBLE_PORT_H
#define MOCK_NIMBLE_PORT_H
#include "esp_err.h"
esp_err_t esp_nimble_init(void);
static inline void nimble_port_run(void) { }
int nimble_port_stop(void);
esp_err_t esp_nimble_deinit(void);
#endif
