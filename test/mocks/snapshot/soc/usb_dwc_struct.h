#pragma once
#include <stdint.h>
typedef struct {
    struct { uint32_t val; } gintsts_reg, gintmsk_reg, hcfg_reg, hfnum_reg,
        hprt_reg, hflbaddr_reg, haint_reg, gnptxsts_reg, hptxsts_reg,
        grstctl_reg, gahbcfg_reg, haintmsk_reg, hfir_reg;
    struct {
        struct { uint32_t val; } hcchar_reg, hcint_reg, hcintmsk_reg,
            hctsiz_reg, hcdma_reg, hcdmab_reg;
    } host_chans[8];
} usb_dwc_dev_t;
extern usb_dwc_dev_t USB_DWC;
