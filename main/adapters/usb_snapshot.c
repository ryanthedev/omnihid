/*
 * usb_snapshot.c -- see usb_snapshot.h.
 */
#include "adapters/usb_snapshot.h"

#include <inttypes.h>
#include <stdint.h>
#include "esp_log.h"
#include "esp_timer.h"
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"
#include "soc/usb_dwc_struct.h"

#define TAG "usb_snapshot"

#define SNAPSHOT_COUNT   2
#define SNAPSHOT_GAP_MS  20
#define HOST_CHANNELS    8

typedef struct {
    uint32_t hcchar, hcint, hcintmsk, hctsiz, hcdma;
} chan_snapshot_t;

typedef struct {
    int64_t  t_us;
    uint32_t gintsts, gintmsk, hcfg, hfnum, hprt, hflbaddr, haint;
    chan_snapshot_t chan[HOST_CHANNELS];
} snapshot_t;

static snapshot_t s_snap[SNAPSHOT_COUNT];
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
    for (int i = 0; i < HOST_CHANNELS; i++) {
        s->chan[i].hcchar   = s_dwc->host_chans[i].hcchar_reg.val;
        s->chan[i].hcint    = s_dwc->host_chans[i].hcint_reg.val;
        s->chan[i].hcintmsk = s_dwc->host_chans[i].hcintmsk_reg.val;
        s->chan[i].hctsiz   = s_dwc->host_chans[i].hctsiz_reg.val;
        s->chan[i].hcdma    = s_dwc->host_chans[i].hcdma_reg.val;
    }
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
        for (int i = 0; i < HOST_CHANNELS; i++) {
            const chan_snapshot_t *c = &s->chan[i];
            ESP_LOGW(TAG, "%s snap=%d ch=%d HCCHAR=%08" PRIx32 " HCINT=%08" PRIx32
                          " HCINTMSK=%08" PRIx32 " HCTSIZ=%08" PRIx32 " HCDMA=%08" PRIx32,
                     prefix, n + 1, i, c->hcchar, c->hcint, c->hcintmsk, c->hctsiz,
                     c->hcdma);
        }
    }
}
