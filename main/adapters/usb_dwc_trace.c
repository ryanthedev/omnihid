/*
 * usb_dwc_trace.c -- IRAM_ATTR linker wrappers for usb_dwc_hal_chan_activate
 * and usb_dwc_hal_chan_decode_intr (-Wl,--wrap=...).
 *
 * Strictly observational: no CHENA delay, no frame guard, no MC/EC changes,
 * no allocations, no logging. Forwards every HCD call once with unchanged
 * arguments and return value.
 */
#include "adapters/usb_dwc_trace.h"

#include <string.h>
#include "esp_attr.h"
#include "esp_timer.h"
#include "hal/usb_dwc_hal.h"
#include "soc/usb_dwc_struct.h"

void __real_usb_dwc_hal_chan_activate(usb_dwc_hal_chan_t *chan_obj,
                                      void *xfer_desc_list,
                                      int desc_list_len,
                                      int start_idx);
usb_dwc_hal_chan_event_t __real_usb_dwc_hal_chan_decode_intr(usb_dwc_hal_chan_t *chan_obj);

static DRAM_ATTR usb_dwc_trace_chan_t s_trace[USB_DWC_HOST_CHANNELS];

void IRAM_ATTR __wrap_usb_dwc_hal_chan_activate(usb_dwc_hal_chan_t *chan_obj,
                                                void *xfer_desc_list,
                                                int desc_list_len,
                                                int start_idx)
{
    const uint32_t hfnum_before = USB_DWC.hfnum_reg.val;
    const uint32_t hfir = USB_DWC.hfir_reg.val;

    __real_usb_dwc_hal_chan_activate(chan_obj, xfer_desc_list, desc_list_len, start_idx);

    const uint32_t hfnum_after = USB_DWC.hfnum_reg.val;
    const int64_t t_us = esp_timer_get_time();

    if (chan_obj != NULL) {
        const unsigned ch = chan_obj->flags.chan_idx;
        if (ch < USB_DWC_HOST_CHANNELS) {
            const uint32_t hcchar = chan_obj->regs ? chan_obj->regs->hcchar_reg.val : 0u;
            usb_dwc_trace_chan_t *tr = &s_trace[ch];
            tr->hfnum_before = hfnum_before;
            tr->hfnum_after = hfnum_after;
            tr->hfir = hfir;
            tr->t_us = t_us;
            tr->activate_seq++;
            if ((hfnum_before & 0xFFFFu) != (hfnum_after & 0xFFFFu)) {
                tr->frame_cross_count++;
            }
            tr->hcchar = hcchar;
            tr->xfer_desc_list = (uintptr_t)xfer_desc_list;
            tr->desc_list_len = (int32_t)desc_list_len;
            tr->start_idx = (int32_t)start_idx;
        }
    }
}

usb_dwc_hal_chan_event_t IRAM_ATTR __wrap_usb_dwc_hal_chan_decode_intr(usb_dwc_hal_chan_t *chan_obj)
{
    if (chan_obj != NULL) {
        const unsigned ch = chan_obj->flags.chan_idx;
        if (ch < USB_DWC_HOST_CHANNELS && chan_obj->regs != NULL) {
            s_trace[ch].last_hcint = chan_obj->regs->hcint_reg.val;
            s_trace[ch].intr_seq++;
        }
    }
    return __real_usb_dwc_hal_chan_decode_intr(chan_obj);
}

void usb_dwc_trace_read_all(usb_dwc_trace_chan_t out[USB_DWC_HOST_CHANNELS])
{
    memcpy(out, s_trace, sizeof(s_trace));
}
