/* Mock esp_check.h for host-side testing: same control flow, no message. */
#ifndef MOCK_ESP_CHECK_H
#define MOCK_ESP_CHECK_H
#include "esp_err.h"
#define ESP_RETURN_ON_ERROR(x, tag, ...) do { \
        esp_err_t err_rc_ = (x); \
        if (err_rc_ != ESP_OK) { return err_rc_; } \
    } while (0)
#define ESP_RETURN_ON_FALSE(a, err, tag, ...) do { \
        if (!(a)) { return (err); } \
    } while (0)
#define ESP_GOTO_ON_ERROR(x, label, tag, ...) do { \
        esp_err_t err_rc_ = (x); \
        if (err_rc_ != ESP_OK) { ret = err_rc_; goto label; } \
    } while (0)
#define ESP_GOTO_ON_FALSE(a, err, label, tag, ...) do { \
        if (!(a)) { ret = (err); goto label; } \
    } while (0)
#endif
