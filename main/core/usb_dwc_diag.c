/*
 * usb_dwc_diag.c -- pure C DWC2 trace helpers and validated QTD / frame-list
 * readers. No ESP-IDF headers; fully host-testable under -pedantic.
 */
#include "core/usb_dwc_diag.h"

#include <string.h>

bool usb_dwc_guard_interrupt(uint32_t hcchar)
{
    return ((hcchar >> 18) & 3u) == 3u;
}

bool usb_dwc_guard_interval_valid(uint32_t hfir)
{
    return (hfir & 0xFFFFu) >= 4800u;
}

bool usb_dwc_guard_safe(uint32_t hfir, uint32_t hfnum)
{
    const uint32_t frint = hfir & 0xFFFFu;
    const uint32_t frrem = hfnum >> 16;
    return usb_dwc_guard_interval_valid(hfir) &&
           frrem >= USB_DWC_GUARD_EOF_CLKS && frrem <= frint - USB_DWC_GUARD_SOF_CLKS;
}

void usb_dwc_trace_record_activate(usb_dwc_trace_chan_t traces[USB_DWC_HOST_CHANNELS],
                                   unsigned ch,
                                   uint32_t hfnum_before,
                                   uint32_t hfnum_after,
                                   uint32_t hfir,
                                   int64_t t_us,
                                   uint32_t hcchar,
                                   uintptr_t xfer_desc_list,
                                   int32_t desc_list_len,
                                   int32_t start_idx)
{
    if (traces == NULL || ch >= USB_DWC_HOST_CHANNELS) {
        return;
    }
    usb_dwc_trace_chan_t *tr = &traces[ch];
    tr->hfnum_before = hfnum_before;
    tr->hfnum_after = hfnum_after;
    tr->hfir = hfir;
    tr->t_us = t_us;
    tr->activate_seq++;
    if ((hfnum_before & 0xFFFFu) != (hfnum_after & 0xFFFFu)) {
        tr->frame_cross_count++;
    }
    tr->hcchar = hcchar;
    tr->xfer_desc_list = xfer_desc_list;
    tr->desc_list_len = desc_list_len;
    tr->start_idx = start_idx;
}

void usb_dwc_trace_record_intr(usb_dwc_trace_chan_t traces[USB_DWC_HOST_CHANNELS],
                               unsigned ch,
                               uint32_t pre_clear_hcint)
{
    if (traces == NULL || ch >= USB_DWC_HOST_CHANNELS) {
        return;
    }
    traces[ch].last_hcint = pre_clear_hcint;
    traces[ch].intr_seq++;
}

bool usb_dwc_addr_in_internal_ram(uintptr_t addr,
                                  size_t byte_len,
                                  size_t align,
                                  uintptr_t dram_low,
                                  uintptr_t dram_high)
{
    if (addr == 0u || byte_len == 0u || dram_high <= dram_low) {
        return false;
    }
    if (align > 1u && (addr & (align - 1u)) != 0u) {
        return false;
    }
    if (addr < dram_low || addr >= dram_high) {
        return false;
    }
    return byte_len <= (size_t)(dram_high - addr);
}

void usb_dwc_capture_qtds(uint32_t hcchar,
                          uint32_t hcdma,
                          const usb_dwc_trace_chan_t *trace,
                          uintptr_t dram_low,
                          uintptr_t dram_high,
                          usb_dwc_qtd_capture_t *out)
{
    if (out == NULL) {
        return;
    }
    memset(out, 0, sizeof(*out));

    /* Only inspect channels actively enabled (CHENA=1). */
    if ((hcchar & USB_DWC_HCCHAR_CHENA_MASK) == 0u || trace == NULL) {
        return;
    }
    if (trace->activate_seq == 0u || trace->xfer_desc_list == 0u) {
        return;
    }
    if (trace->desc_list_len <= 0 || (uint32_t)trace->desc_list_len > USB_DWC_QTD_MAX_LEN) {
        return;
    }
    if (trace->start_idx < 0 || trace->start_idx >= trace->desc_list_len) {
        return;
    }

    /* Require the live HCDMA descriptor base [31:9] to match the HCD-provided
     * list pointer so stale pointers from closed/reassigned channels are skipped. */
    uint32_t hcdma_base = hcdma & 0xFFFFFE00u;
    uint32_t list_low32 = (uint32_t)trace->xfer_desc_list;
    if (hcdma_base != (list_low32 & 0xFFFFFE00u)) {
        return;
    }

    uint32_t cur_idx = (hcdma >> 3) & 0x3Fu;
    if (cur_idx >= (uint32_t)trace->desc_list_len) {
        return;
    }

    size_t byte_len = (size_t)trace->desc_list_len * USB_DWC_QTD_BYTES;
    if (!usb_dwc_addr_in_internal_ram(trace->xfer_desc_list, byte_len,
                                      USB_DWC_QTD_LIST_ALIGN, dram_low, dram_high)) {
        return;
    }

    const volatile uint32_t *words = (const volatile uint32_t *)trace->xfer_desc_list;
    out->valid = true;
    out->cur_idx = (uint8_t)cur_idx;
    out->cur_status = words[cur_idx * 2u];
    out->cur_buf = words[cur_idx * 2u + 1u];

    uint32_t count = (uint32_t)trace->desc_list_len;
    if (count > USB_DWC_MAX_CAPTURED_QTDS) {
        count = USB_DWC_MAX_CAPTURED_QTDS;
    }
    out->captured_count = (uint8_t)count;
    for (uint32_t i = 0u; i < count; i++) {
        out->status[i] = words[i * 2u];
        out->buf[i] = words[i * 2u + 1u];
    }
}

void usb_dwc_summarize_frame_list(uint32_t hcfg,
                                  uint32_t hfnum,
                                  uintptr_t hflbaddr,
                                  uintptr_t dram_low,
                                  uintptr_t dram_high,
                                  usb_dwc_frame_list_summary_t *out)
{
    if (out == NULL) {
        return;
    }
    memset(out, 0, sizeof(*out));

    if ((hcfg & USB_DWC_HCFG_PERSCHEDENA) == 0u) {
        return;
    }
    uint32_t frlisten = (hcfg & USB_DWC_HCFG_FRLISTEN_MASK) >> USB_DWC_HCFG_FRLISTEN_SHIFT;
    uint32_t entries = 8u << frlisten; /* 8, 16, 32, or 64 */
    size_t byte_len = (size_t)entries * sizeof(uint32_t);
    if (!usb_dwc_addr_in_internal_ram(hflbaddr, byte_len, sizeof(uint32_t),
                                      dram_low, dram_high)) {
        return;
    }

    const volatile uint32_t *list = (const volatile uint32_t *)hflbaddr;
    out->valid = true;
    out->len = (uint8_t)entries;
    out->first_entry = list[0];
    uint32_t cur_idx = (hfnum & 0xFFFFu) & (entries - 1u);
    out->cur_frame_idx = (uint8_t)cur_idx;
    out->cur_entry = list[cur_idx];

    for (uint32_t i = 0u; i < entries; i++) {
        uint32_t entry = list[i];
        if (entry != 0u) {
            out->nonzero_entries++;
            out->or_mask |= entry;
            for (unsigned ch = 0u; ch < USB_DWC_HOST_CHANNELS; ch++) {
                if ((entry & (1u << ch)) != 0u) {
                    out->ch_slots[ch]++;
                }
            }
        }
    }
}
