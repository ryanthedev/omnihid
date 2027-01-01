#pragma once
#include "esp_err.h"
enum { GPIO_NUM_0, GPIO_MODE_INPUT, GPIO_PULLUP_ENABLE };
typedef struct {
    uint64_t pin_bit_mask;
    int mode, pull_up_en;
} gpio_config_t;
esp_err_t gpio_config(const gpio_config_t *config);
int gpio_get_level(int pin);
