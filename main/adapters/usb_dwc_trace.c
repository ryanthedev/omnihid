/*
 * usb_dwc_trace.c -- IRAM_ATTR linker wrappers for usb_dwc_hal_chan_activate
 * and usb_dwc_hal_chan_decode_intr (-Wl,--wrap=...).
 *
 * Bound interrupt CHENA delays near frame boundaries. No MC/EC changes,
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
    const uint32_t hfir = USB_DWC.hfir_reg.val;
    const uint32_t hcchar = chan_obj && chan_obj->regs ? chan_obj->regs->hcchar_reg.val : 0u;
    bool waited = false;
    bool timeout = false;
    uint32_t elapsed_us = 0;

    if (usb_dwc_guard_interrupt(hcchar)) {
        if (!usb_dwc_guard_interval_valid(hfir)) {
            timeout = true;
        } else if (!usb_dwc_guard_safe(hfir, USB_DWC.hfnum_reg.val)) {
            waited = true;
            const int64_t start_us = esp_timer_get_time();
            // The initial unsafe sample counts toward the guard read limit.
            unsigned reads = 1;
            do {
                const uint32_t hfnum = USB_DWC.hfnum_reg.val;
                reads++;
                elapsed_us = (uint32_t)(esp_timer_get_time() - start_us);
                timeout = elapsed_us >= USB_DWC_GUARD_MAX_WAIT_US ||
                          reads >= USB_DWC_GUARD_MAX_READS;
                if (timeout || usb_dwc_guard_safe(hfir, hfnum)) {
                    break;
                }
            } while (true);
        }
    }

    // Bracket only the HAL call, even if the guard crossed a frame or timed out.
    const uint32_t hfnum_before = USB_DWC.hfnum_reg.val;
    __real_usb_dwc_hal_chan_activate(chan_obj, xfer_desc_list, desc_list_len, start_idx);
    const uint32_t hfnum_after = USB_DWC.hfnum_reg.val;
    const int64_t t_us = esp_timer_get_time();

    if (chan_obj != NULL) {
        const unsigned ch = chan_obj->flags.chan_idx;
        if (ch < USB_DWC_HOST_CHANNELS) {
            usb_dwc_trace_chan_t *tr = &s_trace[ch];
            if (waited) {
                tr->guard_waits++;
                if (elapsed_us > tr->guard_max_wait_us) {
                    tr->guard_max_wait_us = elapsed_us;
                }
            }
            if (timeout) {
                tr->guard_timeouts++;
            }
            usb_dwc_trace_record_activate(s_trace, ch, hfnum_before, hfnum_after, hfir, t_us,
                                          chan_obj->regs ? chan_obj->regs->hcchar_reg.val : 0u,
                                          (uintptr_t)xfer_desc_list, desc_list_len, start_idx);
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
