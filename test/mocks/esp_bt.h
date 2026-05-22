/* Mock esp_bt.h for host-side testing */
#ifndef MOCK_ESP_BT_H
#define MOCK_ESP_BT_H
#include "esp_err.h"
#define ESP_BT_MODE_CLASSIC_BT 0
#define ESP_BT_MODE_BLE        1
typedef struct { int dummy; } esp_bt_controller_config_t;
#define BT_CONTROLLER_INIT_CONFIG_DEFAULT() { .dummy = 0 }
static inline esp_err_t esp_bt_controller_mem_release(int mode) { (void)mode; return ESP_OK; }
static inline esp_err_t esp_bt_controller_init(esp_bt_controller_config_t *cfg) { (void)cfg; return ESP_OK; }
static inline esp_err_t esp_bt_controller_enable(int mode) { (void)mode; return ESP_OK; }
#endif
