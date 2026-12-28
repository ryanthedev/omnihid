/*
 * usb_snapshot.c -- see usb_snapshot.h.
 */
#include "adapters/usb_snapshot.h"
#include "adapters/usb_dwc_trace.h"
#include "core/usb_dwc_diag.h"

#include <inttypes.h>
#include <stdint.h>
#include <stdio.h>
#include "esp_log.h"
#include "esp_timer.h"
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"
#include "soc/soc.h"
#include "soc/usb_dwc_struct.h"

#define TAG "usb_snapshot"

#define SNAPSHOT_COUNT   2
#define SNAPSHOT_GAP_MS  20
#define HOST_CHANNELS    USB_DWC_HOST_CHANNELS

typedef struct {
    uint32_t hcchar, hcint, hcintmsk, hctsiz, hcdma, hcdmab;
    usb_dwc_trace_chan_t trace;
    usb_dwc_qtd_capture_t qtd;
} chan_snapshot_t;

typedef struct {
    int64_t  t_us;
    uint32_t gintsts, gintmsk, hcfg, hfnum, hprt, hflbaddr, haint;
    uint32_t gnptxsts, hptxsts, grstctl, gahbcfg, haintmsk, hfir;
    usb_dwc_frame_list_summary_t flist;
    chan_snapshot_t chan[HOST_CHANNELS];
} snapshot_t;

static snapshot_t s_snap[SNAPSHOT_COUNT];
static usb_dwc_trace_chan_t s_trace_tmp[HOST_CHANNELS];
static portMUX_TYPE s_mux = portMUX_INITIALIZER_UNLOCKED;

/* Const, so a register write here does not compile. Reading these registers
 * has no side effect (the interrupt flags clear on a write of 1). */
static const usb_dwc_dev_t *const s_dwc = &USB_DWC;

static void take(snapshot_t *s)
{
    /* A few dozen reads. The lock keeps the USB interrupt from changing the
     * channels halfway through; it is delayed, not lost. */
    taskENTER_CRITICAL(&s_mux);
    s->t_us     = esp_timer_get_time();
    s->gintsts  = s_dwc->gintsts_reg.val;
    s->gintmsk  = s_dwc->gintmsk_reg.val;
    s->hcfg     = s_dwc->hcfg_reg.val;
    s->hfnum    = s_dwc->hfnum_reg.val;
    s->hprt     = s_dwc->hprt_reg.val;
    s->hflbaddr = s_dwc->hflbaddr_reg.val;
    s->haint    = s_dwc->haint_reg.val;
    s->gnptxsts = s_dwc->gnptxsts_reg.val;
    s->hptxsts  = s_dwc->hptxsts_reg.val;
    s->grstctl  = s_dwc->grstctl_reg.val;
    s->gahbcfg  = s_dwc->gahbcfg_reg.val;
    s->haintmsk = s_dwc->haintmsk_reg.val;
    s->hfir     = s_dwc->hfir_reg.val;

    usb_dwc_trace_read_all(s_trace_tmp);
    for (unsigned i = 0; i < HOST_CHANNELS; i++) {
        chan_snapshot_t *c = &s->chan[i];
        c->hcchar   = s_dwc->host_chans[i].hcchar_reg.val;
        c->hcint    = s_dwc->host_chans[i].hcint_reg.val;
        c->hcintmsk = s_dwc->host_chans[i].hcintmsk_reg.val;
        c->hctsiz   = s_dwc->host_chans[i].hctsiz_reg.val;
        c->hcdma    = s_dwc->host_chans[i].hcdma_reg.val;
        c->hcdmab   = s_dwc->host_chans[i].hcdmab_reg.val;
        c->trace    = s_trace_tmp[i];
        usb_dwc_capture_qtds(c->hcchar, c->hcdma, &c->trace,
                             (uintptr_t)SOC_DRAM_LOW, (uintptr_t)SOC_DRAM_HIGH,
                             &c->qtd);
    }
    usb_dwc_summarize_frame_list(s->hcfg, s->hfnum, (uintptr_t)s->hflbaddr,
                                 (uintptr_t)SOC_DRAM_LOW, (uintptr_t)SOC_DRAM_HIGH,
                                 &s->flist);
    taskEXIT_CRITICAL(&s_mux);
}

void usb_snapshot_capture(void)
{
    take(&s_snap[0]);
    /* The first tick is a partial one, so one more makes it at least the gap. */
    vTaskDelay(pdMS_TO_TICKS(SNAPSHOT_GAP_MS) + 1);
    take(&s_snap[1]);
}

void usb_snapshot_print(const char *prefix)
{
    for (int n = 0; n < SNAPSHOT_COUNT; n++) {
        const snapshot_t *s = &s_snap[n];
        ESP_LOGW(TAG, "%s snap=%d t_us=%" PRId64 " GINTSTS=%08" PRIx32
                      " GINTMSK=%08" PRIx32 " HCFG=%08" PRIx32 " HFNUM=%08" PRIx32
                      " HPRT=%08" PRIx32 " HFLBADDR=%08" PRIx32 " HAINT=%08" PRIx32,
                 prefix, n + 1, s->t_us, s->gintsts, s->gintmsk, s->hcfg, s->hfnum,
                 s->hprt, s->hflbaddr, s->haint);
        ESP_LOGW(TAG, "%s snap=%d GNPTXSTS=%08" PRIx32 " HPTXSTS=%08" PRIx32
                      " GRSTCTL=%08" PRIx32 " GAHBCFG=%08" PRIx32
                      " HAINTMSK=%08" PRIx32 " HFIR=%08" PRIx32,
                 prefix, n + 1, s->gnptxsts, s->hptxsts, s->grstctl, s->gahbcfg,
                 s->haintmsk, s->hfir);
        if (s->flist.valid) {
            const usb_dwc_frame_list_summary_t *f = &s->flist;
            ESP_LOGW(TAG, "%s snap=%d flist len=%u nz=%u mask=%08" PRIx32
                          " first=%08" PRIx32 " cur[%u]=%08" PRIx32
                          " slots=[%u,%u,%u,%u,%u,%u,%u,%u]",
                     prefix, n + 1, (unsigned)f->len, (unsigned)f->nonzero_entries,
                     f->or_mask, f->first_entry, (unsigned)f->cur_frame_idx,
                     f->cur_entry,
                     (unsigned)f->ch_slots[0], (unsigned)f->ch_slots[1],
                     (unsigned)f->ch_slots[2], (unsigned)f->ch_slots[3],
                     (unsigned)f->ch_slots[4], (unsigned)f->ch_slots[5],
                     (unsigned)f->ch_slots[6], (unsigned)f->ch_slots[7]);
        } else {
            ESP_LOGW(TAG, "%s snap=%d flist=unavail", prefix, n + 1);
        }

        for (unsigned i = 0; i < HOST_CHANNELS; i++) {
            const chan_snapshot_t *c = &s->chan[i];
            ESP_LOGW(TAG, "%s snap=%d ch=%u HCCHAR=%08" PRIx32 " HCINT=%08" PRIx32
                          " HCINTMSK=%08" PRIx32 " HCTSIZ=%08" PRIx32
                          " HCDMA=%08" PRIx32 " HCDMAB=%08" PRIx32,
                     prefix, n + 1, i, c->hcchar, c->hcint, c->hcintmsk,
                     c->hctsiz, c->hcdma, c->hcdmab);
            if (c->trace.activate_seq > 0u || c->trace.intr_seq > 0u) {
                const usb_dwc_trace_chan_t *tr = &c->trace;
                ESP_LOGW(TAG, "%s snap=%d ch=%u trace seq=%" PRIu32 " xcross=%" PRIu32
                              " hf_b=%08" PRIx32 " hf_a=%08" PRIx32 " hfir=%08" PRIx32
                              " t_us=%" PRId64 " hcchar=%08" PRIx32 " list=%08" PRIx32
                              " len=%" PRId32 " start=%" PRId32
                              " last_hcint=%08" PRIx32 " iseq=%" PRIu32
                              " gw=%" PRIu32 " gt=%" PRIu32 " gmax=%" PRIu32,
                         prefix, n + 1, i, tr->activate_seq, tr->frame_cross_count,
                         tr->hfnum_before, tr->hfnum_after, tr->hfir, tr->t_us,
                         tr->hcchar, (uint32_t)tr->xfer_desc_list, tr->desc_list_len,
                         tr->start_idx, tr->last_hcint, tr->intr_seq,
                         tr->guard_waits, tr->guard_timeouts, tr->guard_max_wait_us);
            }
            if (c->qtd.valid) {
                const usb_dwc_qtd_capture_t *q = &c->qtd;
                char buf[128];
                int pos = 0;
                for (unsigned k = 0; k < q->captured_count && pos < (int)sizeof(buf); k++) {
                    int w = snprintf(buf + pos, sizeof(buf) - (size_t)pos,
                                     "%s[%u]=%08" PRIx32 ":%08" PRIx32,
                                     k ? " " : "", k, q->status[k], q->buf[k]);
                    if (w < 0) break;
                    pos += w;
                }
                ESP_LOGW(TAG, "%s snap=%d ch=%u qtd cur=%u cur_w=%08" PRIx32 ":%08" PRIx32
                              " n=%u %s",
                         prefix, n + 1, i, (unsigned)q->cur_idx,
                         q->cur_status, q->cur_buf, (unsigned)q->captured_count, buf);
            }
        }
    }
}
