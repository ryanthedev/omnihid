/*
 * usb_dwc_trace.h -- IRAM linker wrappers for DWC2 channel activation and
 * pre-W1C interrupt capture.
 */
#ifndef USB_DWC_TRACE_H
#define USB_DWC_TRACE_H

#include "core/usb_dwc_diag.h"

/* Copy the per-channel activation and interrupt trace array into out.
 * Call inside a critical section if synchronizing with register reads. */
void usb_dwc_trace_read_all(usb_dwc_trace_chan_t out[USB_DWC_HOST_CHANNELS]);

#endif /* USB_DWC_TRACE_H */
