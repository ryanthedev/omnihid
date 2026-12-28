#pragma once
#include <stdint.h>

typedef struct {
    struct { uint32_t val; } hfir_reg, hfnum_reg;
} mock_dwc_t;

mock_dwc_t *mock_dwc_read(void);
#define USB_DWC (*mock_dwc_read())
