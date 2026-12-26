/* Mock esp_err.h for host-side testing */
#ifndef MOCK_ESP_ERR_H
#define MOCK_ESP_ERR_H
#include <stdint.h>
typedef int esp_err_t;
#define ESP_OK              0
#define ESP_FAIL            (-1)
#define ESP_ERR_NVS_NOT_FOUND  0x1102
#define ESP_ERR_NO_MEM         0x101
#define ESP_ERR_NOT_SUPPORTED  0x106
#define ESP_ERR_INVALID_STATE  0x103
#define ESP_ERR_INVALID_ARG    0x102
#define ESP_ERR_INVALID_SIZE   0x104
#define ESP_ERR_NOT_FOUND      0x105
#define ESP_ERR_TIMEOUT        0x107
#define ESP_ERR_INVALID_RESPONSE 0x108
#define ESP_ERR_NOT_FINISHED   0x10C
#define ESP_ERROR_CHECK(x)  (void)(x)
static inline const char *esp_err_to_name(esp_err_t err) { (void)err; return "MOCK"; }
#endif
