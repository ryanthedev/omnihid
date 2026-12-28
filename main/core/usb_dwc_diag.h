/*
 * usb_dwc_diag.h -- pure C DWC2 activation guard, trace structures and validation
 * helpers for QTD descriptor lists and the periodic frame list.
 */
#ifndef USB_DWC_DIAG_H
#define USB_DWC_DIAG_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#define USB_DWC_HOST_CHANNELS       8u
#define USB_DWC_QTD_MAX_LEN         64u
#define USB_DWC_QTD_LIST_ALIGN      512u
#define USB_DWC_QTD_BYTES           8u
#define USB_DWC_MAX_CAPTURED_QTDS   4u

#define USB_DWC_HCCHAR_CHENA_MASK   (1u << 31)
#define USB_DWC_HCFG_PERSCHEDENA    (1u << 26)
#define USB_DWC_HCFG_FRLISTEN_SHIFT 24u
#define USB_DWC_HCFG_FRLISTEN_MASK  (3u << USB_DWC_HCFG_FRLISTEN_SHIFT)

#define USB_DWC_GUARD_MAX_WAIT_US   96u
#define USB_DWC_GUARD_MAX_READS     4096u
#define USB_DWC_GUARD_EOF_CLKS      1920u
#define USB_DWC_GUARD_SOF_CLKS      960u

bool usb_dwc_guard_interrupt(uint32_t hcchar);
bool usb_dwc_guard_interval_valid(uint32_t hfir);
bool usb_dwc_guard_safe(uint32_t hfir, uint32_t hfnum);

typedef struct {
    uint32_t hfnum_before;
    uint32_t hfnum_after;
    uint32_t hfir;
    int64_t  t_us;
    uint32_t activate_seq;
    uint32_t frame_cross_count;
    uint32_t hcchar;
    uintptr_t xfer_desc_list;
    int32_t  desc_list_len;
    int32_t  start_idx;
    uint32_t last_hcint;
    uint32_t intr_seq;
    uint32_t guard_waits;
    uint32_t guard_timeouts;
    uint32_t guard_max_wait_us;
} usb_dwc_trace_chan_t;

typedef struct {
    bool     valid;
    uint8_t  cur_idx;
    uint8_t  captured_count;
    uint32_t cur_status;
    uint32_t cur_buf;
    uint32_t status[USB_DWC_MAX_CAPTURED_QTDS];
    uint32_t buf[USB_DWC_MAX_CAPTURED_QTDS];
} usb_dwc_qtd_capture_t;

typedef struct {
    bool     valid;
    uint8_t  len;
    uint8_t  nonzero_entries;
    uint8_t  cur_frame_idx;
    uint32_t or_mask;
    uint32_t first_entry;
    uint32_t cur_entry;
    uint8_t  ch_slots[USB_DWC_HOST_CHANNELS];
} usb_dwc_frame_list_summary_t;

/* Record one channel activation into an independent per-channel trace slot. */
void usb_dwc_trace_record_activate(usb_dwc_trace_chan_t traces[USB_DWC_HOST_CHANNELS],
                                   unsigned ch,
                                   uint32_t hfnum_before,
                                   uint32_t hfnum_after,
                                   uint32_t hfir,
                                   int64_t t_us,
                                   uint32_t hcchar,
                                   uintptr_t xfer_desc_list,
                                   int32_t desc_list_len,
                                   int32_t start_idx);

/* Record pre-W1C HCINT into an independent per-channel trace slot. */
void usb_dwc_trace_record_intr(usb_dwc_trace_chan_t traces[USB_DWC_HOST_CHANNELS],
                               unsigned ch,
                               uint32_t pre_clear_hcint);

/* Check whether an address range [addr, addr + byte_len) lies inside
 * [dram_low, dram_high) with the required power-of-two alignment. */
bool usb_dwc_addr_in_internal_ram(uintptr_t addr,
                                  size_t byte_len,
                                  size_t align,
                                  uintptr_t dram_low,
                                  uintptr_t dram_high);

/* Validate and capture raw QTD words for a CHENA=1 channel from the HCD-provided
 * descriptor list recorded in its trace. Never dereferences unvalidated HCDMA or
 * out-of-range/unaligned/stale pointers. */
void usb_dwc_capture_qtds(uint32_t hcchar,
                          uint32_t hcdma,
                          const usb_dwc_trace_chan_t *trace,
                          uintptr_t dram_low,
                          uintptr_t dram_high,
                          usb_dwc_qtd_capture_t *out);

/* Validate and summarize the periodic frame list pointed to by HFLBADDR.
 * Never dereferences unvalidated or out-of-range/unaligned addresses. */
void usb_dwc_summarize_frame_list(uint32_t hcfg,
                                  uint32_t hfnum,
                                  uintptr_t hflbaddr,
                                  uintptr_t dram_low,
                                  uintptr_t dram_high,
                                  usb_dwc_frame_list_summary_t *out);

#endif /* USB_DWC_DIAG_H */
