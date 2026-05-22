/* Mock esp_mac.h for host-side testing */
#ifndef MOCK_ESP_MAC_H
#define MOCK_ESP_MAC_H
#include "esp_err.h"
#include <stdint.h>
#define ESP_MAC_BASE 0
static inline esp_err_t esp_read_mac(uint8_t *mac, int type) {
    (void)type;
    /* Return a dummy MAC */
    mac[0] = 0xAA; mac[1] = 0xBB; mac[2] = 0xCC;
    mac[3] = 0xDD; mac[4] = 0xEE; mac[5] = 0xF0;
    return ESP_OK;
}
static inline esp_err_t esp_base_mac_addr_set(const uint8_t *mac) {
    (void)mac; return ESP_OK;
}
#endif
