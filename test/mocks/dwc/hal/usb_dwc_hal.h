#pragma once
#include <stdint.h>

typedef struct {
    struct { uint32_t val; } hcchar_reg, hcint_reg;
} mock_chan_regs_t;

typedef struct {
    struct { unsigned chan_idx; } flags;
    mock_chan_regs_t *regs;
} usb_dwc_hal_chan_t;

typedef int usb_dwc_hal_chan_event_t;
