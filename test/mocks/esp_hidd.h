/* Mock esp_hidd.h for host-side testing */
#ifndef MOCK_ESP_HIDD_H
#define MOCK_ESP_HIDD_H
#include "esp_err.h"
#include <stdint.h>

typedef void *esp_hidd_dev_t;
typedef char *esp_event_base_t;

typedef enum {
    ESP_HIDD_START_EVENT, ESP_HIDD_CONNECT_EVENT, ESP_HIDD_DISCONNECT_EVENT,
    ESP_HIDD_PROTOCOL_MODE_EVENT, ESP_HIDD_OUTPUT_EVENT, ESP_HIDD_STOP_EVENT
} esp_hidd_event_t;

typedef struct {
    struct { int reason; } disconnect;
    struct { int map_index; int protocol_mode; } protocol_mode;
    struct { int report_id; int length; } output;
} esp_hidd_event_data_t;

#define ESP_HID_TRANSPORT_BLE 1

typedef struct {
    const uint8_t *data;
    int len;
} esp_hid_raw_report_map_t;

typedef struct {
    int vendor_id; int product_id; int version;
    const char *device_name; const char *manufacturer_name;
    const char *serial_number;
    esp_hid_raw_report_map_t *report_maps;
    int report_maps_len;
} esp_hid_device_config_t;

static int mock_hid_rc;
static inline esp_err_t esp_hidd_dev_init(esp_hid_device_config_t *cfg, int transport,
                                           void (*cb)(void *, esp_event_base_t, int32_t, void *),
                                           esp_hidd_dev_t **dev) {
    (void)cfg; (void)transport; (void)cb; (void)dev; return mock_hid_rc;
}
esp_err_t esp_hidd_dev_deinit(esp_hidd_dev_t *dev);
#endif
