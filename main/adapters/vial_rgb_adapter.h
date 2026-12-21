#pragma once

#include <stdint.h>

void vial_rgb_adapter_init(void);
void vial_rgb_adapter_attach(uint8_t dev_addr, uint8_t iface_num);
void vial_rgb_adapter_flash_slot(uint8_t slot);
