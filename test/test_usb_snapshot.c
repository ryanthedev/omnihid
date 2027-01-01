#include "unity.h"
#include <stdarg.h>
#include <stdio.h>
#include <string.h>
#include "esp_log.h"
#include "adapters/usb_dwc_trace.c"

usb_dwc_dev_t USB_DWC;
static _Alignas(512) uint32_t mock_ram[128];
static int64_t now;
static int forwarded, decoded;
static char logs[8192];
static size_t used;

static void append_log(const char *fmt, ...)
{
    va_list ap;
    va_start(ap, fmt);
    int len = vsnprintf(logs + used, sizeof(logs) - used, fmt, ap);
    va_end(ap);
    TEST_ASSERT_TRUE(len >= 0 && (size_t)len < sizeof(logs) - used);
    used += (size_t)len;
}
#undef ESP_LOGW
#define ESP_LOGW(tag, ...) append_log(__VA_ARGS__)
#include "checked_format.h"
#include "adapters/usb_snapshot.c"
#undef snprintf

void setUp(void)
{
    memset(&USB_DWC, 0, sizeof(USB_DWC));
    memset(s_trace, 0, sizeof(s_trace));
    memset(mock_ram, 0, sizeof(mock_ram));
    format_calls = format_fault_call = 0;
    now = used = forwarded = decoded = 0;
}
void tearDown(void) {}
int64_t esp_timer_get_time(void) { return now; }
void vTaskDelay(TickType_t ticks)
{
    TEST_ASSERT_EQUAL(21, ticks);
    now += ticks * 1000;
    USB_DWC.hfnum_reg.val++;
}
void __real_usb_dwc_hal_chan_activate(usb_dwc_hal_chan_t *obj, void *desc, int len, int idx)
{
    (void)obj;
    TEST_ASSERT_EQUAL_PTR(mock_ram, desc);
    TEST_ASSERT_EQUAL(2, len);
    TEST_ASSERT_EQUAL(0, idx);
    forwarded++;
}
usb_dwc_hal_chan_event_t __real_usb_dwc_hal_chan_decode_intr(usb_dwc_hal_chan_t *obj)
{
    (void)obj;
    decoded++;
    return 9;
}

static void test_trace_wrappers_forward_missing_and_invalid_channels(void)
{
    usb_dwc_hal_chan_t missing = {0};
    usb_dwc_hal_chan_t invalid = { .flags.chan_idx = USB_DWC_HOST_CHANNELS };
    usb_dwc_hal_chan_t *cases[] = { NULL, &missing, &invalid };
    for (unsigned i = 0; i < 3; i++) {
        __wrap_usb_dwc_hal_chan_activate(cases[i], mock_ram, 2, 0);
        TEST_ASSERT_EQUAL(9, __wrap_usb_dwc_hal_chan_decode_intr(cases[i]));
    }
    TEST_ASSERT_EQUAL(3, forwarded);
    TEST_ASSERT_EQUAL(3, decoded);
    TEST_ASSERT_EQUAL(1, s_trace[0].activate_seq);
    TEST_ASSERT_EQUAL(0, s_trace[0].hcchar);
    TEST_ASSERT_EQUAL(0, s_trace[0].intr_seq);
}

static void test_capture_records_two_frames_and_prints_trace_and_descriptors(void)
{
    mock_ram[0] = 42;
    mock_ram[1] = 17;
    USB_DWC.host_chans[0].hcchar_reg.val = USB_DWC_HCCHAR_CHENA_MASK;
    USB_DWC.host_chans[0].hcdma_reg.val = (uint32_t)(uintptr_t)mock_ram;
    usb_dwc_hal_chan_t chan = {0};
    __wrap_usb_dwc_hal_chan_activate(&chan, mock_ram, 2, 0);
    usb_dwc_trace_record_intr(s_trace, 1, 7);
    usb_snapshot_capture();
    TEST_ASSERT_EQUAL(0, s_snap[0].hfnum);
    TEST_ASSERT_EQUAL(1, s_snap[1].hfnum);
    TEST_ASSERT_EQUAL(21000, s_snap[1].t_us);
    TEST_ASSERT_TRUE(s_snap[0].chan[0].qtd.valid);
    /* The controller's 32-bit frame-list register cannot hold a host pointer.
     * Use the production decoder with the full host address for print coverage. */
    usb_dwc_summarize_frame_list(USB_DWC_HCFG_PERSCHEDENA, 0, (uintptr_t)mock_ram,
                                 SOC_DRAM_LOW, SOC_DRAM_HIGH, &s_snap[1].flist);
    usb_snapshot_print("capture");
    TEST_ASSERT_NOT_NULL(strstr(logs, "capture snap=1 flist=unavail"));
    TEST_ASSERT_NOT_NULL(strstr(logs, "capture snap=2 flist len=8 nz=2"));
    TEST_ASSERT_NOT_NULL(strstr(logs, "ch=1 trace seq=0"));
    TEST_ASSERT_NOT_NULL(strstr(logs, "[0]=0000002a:00000011 [1]=00000000:00000000"));
}

static void test_descriptor_format_faults_stop_at_last_complete_entry(void)
{
    for (int i = 0; i < 2; i++) {
        setUp();
        usb_snapshot_capture();
        usb_dwc_qtd_capture_t *q = &s_snap[0].chan[0].qtd;
        q->valid = true;
        q->captured_count = 3;
        q->status[0] = 42;
        format_fault_call = 2;
        format_fault_result = i ? 128 : -1;
        usb_snapshot_print("fault");
        TEST_ASSERT_EQUAL(2, format_calls);
        TEST_ASSERT_NOT_NULL(strstr(logs, "[0]=0000002a:00000000"));
        TEST_ASSERT_NULL(strstr(logs, "[2]="));
    }
}

int main(void)
{
    UNITY_BEGIN();
    RUN_TEST(test_descriptor_format_faults_stop_at_last_complete_entry);
    RUN_TEST(test_trace_wrappers_forward_missing_and_invalid_channels);
    RUN_TEST(test_capture_records_two_frames_and_prints_trace_and_descriptors);
    return UNITY_END();
}
