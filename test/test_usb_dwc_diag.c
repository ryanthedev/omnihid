/*
 * test_usb_dwc_diag.c -- pure C tests for DWC2 per-channel trace isolation,
 * QTD descriptor-list validation, and periodic frame-list summary.
 */

#include "unity.h"
#include "core/usb_dwc_diag.h"

#include <stdint.h>
#include <string.h>

#include "adapters/usb_dwc_trace.c"

#define INTR (3u << 18)
#define HFNUM(rem, frame) (((rem) << 16) | (frame))

static mock_dwc_t dwc;
static mock_chan_regs_t regs;
static usb_dwc_hal_chan_t chan;
static uint32_t list[6];
static unsigned accesses, calls, ticks, tick_us;
static uint32_t rollover_read, after;

void setUp(void)
{
    memset(s_trace, 0, sizeof(s_trace));
    dwc.hfir_reg.val = 48000u;
    dwc.hfnum_reg.val = HFNUM(100u, 7u);
    regs.hcchar_reg.val = INTR;
    chan.regs = &regs;
    chan.flags.chan_idx = 2;
    accesses = calls = ticks = tick_us = rollover_read = after = 0;
}

mock_dwc_t *mock_dwc_read(void)
{
    // First access reads HFIR. Subsequent accesses read HFNUM.
    accesses++;
    TEST_ASSERT_TRUE(accesses <= 4099u);
    if (rollover_read && accesses == rollover_read + 1u) {
        dwc.hfnum_reg.val = HFNUM(48000u, 8u);
    } else if (rollover_read && accesses == rollover_read + 2u) {
        dwc.hfnum_reg.val = HFNUM(47040u, 8u);
    }
    return &dwc;
}

int64_t esp_timer_get_time(void)
{
    return 1000000 + ticks++ * tick_us;
}

void __real_usb_dwc_hal_chan_activate(usb_dwc_hal_chan_t *obj, void *desc, int len, int idx)
{
    TEST_ASSERT_EQUAL_PTR(&chan, obj);
    TEST_ASSERT_EQUAL_PTR(list, desc);
    TEST_ASSERT_EQUAL_INT(3, len);
    TEST_ASSERT_EQUAL_INT(1, idx);
    calls++;
    if (after) {
        dwc.hfnum_reg.val = after;
    }
}

usb_dwc_hal_chan_event_t __real_usb_dwc_hal_chan_decode_intr(usb_dwc_hal_chan_t *obj)
{
    obj->regs->hcint_reg.val = 0;
    return 7;
}

static void activate(unsigned guard_reads)
{
    accesses = calls = ticks = 0;
    __wrap_usb_dwc_hal_chan_activate(&chan, list, 3, 1);
    TEST_ASSERT_EQUAL_UINT32(1, calls);
    TEST_ASSERT_EQUAL_UINT32(guard_reads + 3u, accesses);
}

void test_guard_policy(void)
{
    for (unsigned type = 0; type < 4; type++) {
        regs.hcchar_reg.val = (type << 18) | 0xFFF3FFFFu;
        TEST_ASSERT_EQUAL_INT(type == 3, usb_dwc_guard_interrupt(regs.hcchar_reg.val));
        if (type != 3) {
            activate(0);
        }
    }
    TEST_ASSERT_FALSE(usb_dwc_guard_safe(48000u, HFNUM(1919u, 1u)));
    TEST_ASSERT_TRUE(usb_dwc_guard_safe(48000u, HFNUM(1920u, 1u)));
    TEST_ASSERT_TRUE(usb_dwc_guard_safe(0x80000000u | 48000u, HFNUM(47040u, 1u)));
    TEST_ASSERT_FALSE(usb_dwc_guard_safe(48000u, HFNUM(47041u, 1u)));
    dwc.hfir_reg.val = 4800u;
    dwc.hfnum_reg.val = HFNUM(1920u, 1u);
    activate(1);
    TEST_ASSERT_EQUAL_UINT32(0, s_trace[2].guard_waits);
    TEST_ASSERT_EQUAL_UINT32(0, s_trace[2].guard_timeouts);
    TEST_ASSERT_EQUAL_UINT32(0, s_trace[2].guard_max_wait_us);
}

void test_guard_invalid_interval(void)
{
    const uint32_t intervals[] = {0u, 1u, 4799u, 0x80000001u};
    for (unsigned i = 0; i < sizeof(intervals) / sizeof(intervals[0]); i++) {
        dwc.hfir_reg.val = intervals[i];
        activate(0);
        TEST_ASSERT_EQUAL_UINT32(1, ticks); // trace timestamp only
        TEST_ASSERT_EQUAL_UINT32(i + 1, s_trace[2].guard_timeouts);
    }
    TEST_ASSERT_EQUAL_UINT32(0, s_trace[2].guard_waits);
    TEST_ASSERT_EQUAL_UINT32(0, s_trace[2].guard_max_wait_us);
}

void test_guard_rollover_and_limits(void)
{
    rollover_read = 2;
    tick_us = 12;
    activate(3);
    TEST_ASSERT_EQUAL_UINT32(1, s_trace[2].guard_waits);
    TEST_ASSERT_EQUAL_UINT32(0, s_trace[2].guard_timeouts);
    TEST_ASSERT_EQUAL_UINT32(24, s_trace[2].guard_max_wait_us);
    TEST_ASSERT_EQUAL_HEX32(HFNUM(47040u, 8u), s_trace[2].hfnum_before);
    TEST_ASSERT_EQUAL_UINT32(0, s_trace[2].frame_cross_count);

    rollover_read = 0;
    dwc.hfnum_reg.val = HFNUM(100u, 8u);
    after = HFNUM(47990u, 9u);
    activate(9); // initial sample plus eight 12 us polls
    TEST_ASSERT_EQUAL_UINT32(2, s_trace[2].guard_waits);
    TEST_ASSERT_EQUAL_UINT32(1, s_trace[2].guard_timeouts);
    TEST_ASSERT_EQUAL_UINT32(96, s_trace[2].guard_max_wait_us);
    TEST_ASSERT_EQUAL_UINT32(1, s_trace[2].frame_cross_count);

    tick_us = 0;
    activate(4096);
    TEST_ASSERT_EQUAL_UINT32(3, s_trace[2].guard_waits);
    TEST_ASSERT_EQUAL_UINT32(2, s_trace[2].guard_timeouts);
    TEST_ASSERT_EQUAL_UINT32(96, s_trace[2].guard_max_wait_us);

    chan.flags.chan_idx = 4;
    tick_us = 5;
    rollover_read = 2;
    after = 0;
    activate(3);
    regs.hcint_reg.val = 42;
    TEST_ASSERT_EQUAL_INT(7, __wrap_usb_dwc_hal_chan_decode_intr(&chan));
    usb_dwc_trace_chan_t copy[USB_DWC_HOST_CHANNELS];
    usb_dwc_trace_read_all(copy);
    TEST_ASSERT_EQUAL_UINT32(42, copy[4].last_hcint);
    TEST_ASSERT_EQUAL_UINT32(1, copy[4].guard_waits);
    TEST_ASSERT_EQUAL_UINT32(0, copy[4].guard_timeouts);
    TEST_ASSERT_EQUAL_UINT32(10, copy[4].guard_max_wait_us);
    TEST_ASSERT_EQUAL_UINT32(3, copy[2].guard_waits);
    TEST_ASSERT_EQUAL_UINT32(2, copy[2].guard_timeouts);
    TEST_ASSERT_EQUAL_UINT32(96, copy[2].guard_max_wait_us);
}

void tearDown(void) {}

void test_trace_preserves_independent_ch2_and_ch4_histories(void)
{
    usb_dwc_trace_chan_t traces[USB_DWC_HOST_CHANNELS];
    memset(traces, 0, sizeof(traces));

    usb_dwc_trace_record_activate(traces, 2, 0x00100100u, 0x00080100u, 0x0000BB80u,
                                  1000, 0x80800008u, 0x3FC90000u, 3, 0);
    usb_dwc_trace_record_intr(traces, 2, 0x00000003u);

    /* ch4 crosses frame boundary (0x0101 -> 0x0102) */
    usb_dwc_trace_record_activate(traces, 4, 0x00010101u, 0xBB700102u, 0x0000BB80u,
                                  2000, 0x80C80040u, 0x3FC90200u, 1, 0);
    usb_dwc_trace_record_intr(traces, 4, 0x00000002u);

    /* Second activation on ch4 must not perturb ch2 */
    usb_dwc_trace_record_activate(traces, 4, 0x00200103u, 0x00100103u, 0x0000BB80u,
                                  3000, 0x80C80040u, 0x3FC90200u, 1, 0);

    TEST_ASSERT_EQUAL_UINT32(1, traces[2].activate_seq);
    TEST_ASSERT_EQUAL_UINT32(0, traces[2].frame_cross_count);
    TEST_ASSERT_EQUAL_HEX32(0x00100100u, traces[2].hfnum_before);
    TEST_ASSERT_EQUAL_HEX32(0x00080100u, traces[2].hfnum_after);
    TEST_ASSERT_EQUAL_HEX32(0x00000003u, traces[2].last_hcint);
    TEST_ASSERT_EQUAL_UINT32(1, traces[2].intr_seq);
    TEST_ASSERT_EQUAL_HEX32(0x3FC90000u, (uint32_t)traces[2].xfer_desc_list);

    TEST_ASSERT_EQUAL_UINT32(2, traces[4].activate_seq);
    TEST_ASSERT_EQUAL_UINT32(1, traces[4].frame_cross_count);
    TEST_ASSERT_EQUAL_HEX32(0x00200103u, traces[4].hfnum_before);
    TEST_ASSERT_EQUAL_HEX32(0x00100103u, traces[4].hfnum_after);
    TEST_ASSERT_EQUAL_HEX32(0x00000002u, traces[4].last_hcint);
    TEST_ASSERT_EQUAL_UINT32(1, traces[4].intr_seq);
    TEST_ASSERT_EQUAL_HEX32(0x3FC90200u, (uint32_t)traces[4].xfer_desc_list);

    /* Out-of-range channel indices are ignored safely */
    usb_dwc_trace_record_activate(traces, 8, 1, 2, 3, 4, 5, 6, 1, 0);
    usb_dwc_trace_record_intr(traces, 9, 0xFFu);
}

void test_qtd_capture_valid_chena1_channel(void)
{
    /* Create a 512-byte aligned QTD list inside a simulated internal-RAM window. */
    static uint32_t raw_mem[512];
    uintptr_t base = ((uintptr_t)raw_mem + 511u) & ~(uintptr_t)511u;
    uintptr_t dram_low = (uintptr_t)raw_mem;
    uintptr_t dram_high = (uintptr_t)(raw_mem + 512);

    uint32_t *qtds = (uint32_t *)base;
    qtds[0] = 0x80000008u; qtds[1] = 0x3FCA1000u; /* SETUP */
    qtds[2] = 0x80000001u; qtds[3] = 0x3FCA1008u; /* DATA */
    qtds[4] = 0x86000000u; qtds[5] = 0x00000000u; /* STATUS */

    usb_dwc_trace_chan_t tr = {
        .activate_seq = 1,
        .xfer_desc_list = base,
        .desc_list_len = 3,
        .start_idx = 0,
    };
    uint32_t hcdma = ((uint32_t)base & 0xFFFFFE00u) | (1u << 3); /* cur_idx = 1 */
    usb_dwc_qtd_capture_t cap;

    usb_dwc_capture_qtds(USB_DWC_HCCHAR_CHENA_MASK | 0x40u, hcdma, &tr,
                         dram_low, dram_high, &cap);

    TEST_ASSERT_TRUE(cap.valid);
    TEST_ASSERT_EQUAL_UINT8(1, cap.cur_idx);
    TEST_ASSERT_EQUAL_UINT8(3, cap.captured_count);
    TEST_ASSERT_EQUAL_HEX32(0x80000001u, cap.cur_status);
    TEST_ASSERT_EQUAL_HEX32(0x3FCA1008u, cap.cur_buf);
    TEST_ASSERT_EQUAL_HEX32(0x80000008u, cap.status[0]);
    TEST_ASSERT_EQUAL_HEX32(0x3FCA1000u, cap.buf[0]);
    TEST_ASSERT_EQUAL_HEX32(0x86000000u, cap.status[2]);
}

void test_qtd_capture_skips_closed_channel_and_invalid_pointers(void)
{
    static uint32_t raw_mem[512];
    uintptr_t base = ((uintptr_t)raw_mem + 511u) & ~(uintptr_t)511u;
    uintptr_t dram_low = (uintptr_t)raw_mem;
    uintptr_t dram_high = (uintptr_t)(raw_mem + 512);

    usb_dwc_trace_chan_t tr = {
        .activate_seq = 1,
        .xfer_desc_list = base,
        .desc_list_len = 3,
        .start_idx = 0,
    };
    uint32_t hcdma = ((uint32_t)base & 0xFFFFFE00u);
    usb_dwc_qtd_capture_t cap;

    /* 1. Closed channel (CHENA=0, e.g. ch7): must skip */
    usb_dwc_capture_qtds(0x00000040u, hcdma, &tr, dram_low, dram_high, &cap);
    TEST_ASSERT_FALSE(cap.valid);

    /* 2. HCDMA base mismatch (stale trace pointer): must skip */
    usb_dwc_capture_qtds(USB_DWC_HCCHAR_CHENA_MASK, hcdma ^ 0x200u, &tr,
                         dram_low, dram_high, &cap);
    TEST_ASSERT_FALSE(cap.valid);

    /* 3. Unaligned descriptor list (not 512B aligned): must skip */
    tr.xfer_desc_list = base + 8u;
    usb_dwc_capture_qtds(USB_DWC_HCCHAR_CHENA_MASK, hcdma, &tr,
                         dram_low, dram_high, &cap);
    TEST_ASSERT_FALSE(cap.valid);

    /* 4. Out of internal DRAM range: must skip without dereferencing */
    tr.xfer_desc_list = 0xDEADB000u;
    usb_dwc_capture_qtds(USB_DWC_HCCHAR_CHENA_MASK, 0xDEADB000u, &tr,
                         dram_low, dram_high, &cap);
    TEST_ASSERT_FALSE(cap.valid);

    /* 5. Out-of-bounds cur_idx (>= desc_list_len): must skip */
    tr.xfer_desc_list = base;
    usb_dwc_capture_qtds(USB_DWC_HCCHAR_CHENA_MASK, hcdma | (3u << 3), &tr,
                         dram_low, dram_high, &cap);
    TEST_ASSERT_FALSE(cap.valid);

    /* 6. Invalid desc_list_len (0 or >64) or start_idx: must skip */
    tr.desc_list_len = 0;
    usb_dwc_capture_qtds(USB_DWC_HCCHAR_CHENA_MASK, hcdma, &tr,
                         dram_low, dram_high, &cap);
    TEST_ASSERT_FALSE(cap.valid);

    tr.desc_list_len = 65;
    usb_dwc_capture_qtds(USB_DWC_HCCHAR_CHENA_MASK, hcdma, &tr,
                         dram_low, dram_high, &cap);
    TEST_ASSERT_FALSE(cap.valid);

    tr.desc_list_len = 3;
    tr.start_idx = 3;
    usb_dwc_capture_qtds(USB_DWC_HCCHAR_CHENA_MASK, hcdma, &tr,
                         dram_low, dram_high, &cap);
    TEST_ASSERT_FALSE(cap.valid);
}

void test_frame_list_summary_valid_and_invalid(void)
{
    uint32_t flist[16];
    memset(flist, 0, sizeof(flist));
    flist[0] = (1u << 3) | (1u << 4);
    flist[4] = (1u << 4);
    flist[8] = (1u << 3);
    flist[12] = (1u << 4);

    uintptr_t dram_low = (uintptr_t)flist;
    uintptr_t dram_high = (uintptr_t)(flist + 16);
    /* PERSCHEDENA=1, FRLISTEN=1 (16 entries) */
    uint32_t hcfg = USB_DWC_HCFG_PERSCHEDENA | (1u << USB_DWC_HCFG_FRLISTEN_SHIFT);
    usb_dwc_frame_list_summary_t sum;

    usb_dwc_summarize_frame_list(hcfg, 0x00100014u, (uintptr_t)flist,
                                 dram_low, dram_high, &sum);
    TEST_ASSERT_TRUE(sum.valid);
    TEST_ASSERT_EQUAL_UINT8(16, sum.len);
    TEST_ASSERT_EQUAL_UINT8(4, sum.nonzero_entries);
    TEST_ASSERT_EQUAL_HEX32((1u << 3) | (1u << 4), sum.or_mask);
    TEST_ASSERT_EQUAL_HEX32((1u << 3) | (1u << 4), sum.first_entry);
    TEST_ASSERT_EQUAL_UINT8(4, sum.cur_frame_idx); /* 0x14 & 15 == 4 */
    TEST_ASSERT_EQUAL_HEX32((1u << 4), sum.cur_entry);
    TEST_ASSERT_EQUAL_UINT8(2, sum.ch_slots[3]);
    TEST_ASSERT_EQUAL_UINT8(3, sum.ch_slots[4]);
    TEST_ASSERT_EQUAL_UINT8(0, sum.ch_slots[2]);

    /* Periodic schedule disabled -> invalid */
    usb_dwc_summarize_frame_list(0u, 0u, (uintptr_t)flist, dram_low, dram_high, &sum);
    TEST_ASSERT_FALSE(sum.valid);

    /* Unaligned or out-of-bounds address -> invalid (no dereference) */
    usb_dwc_summarize_frame_list(hcfg, 0u, (uintptr_t)flist + 2u, dram_low, dram_high, &sum);
    TEST_ASSERT_FALSE(sum.valid);

    usb_dwc_summarize_frame_list(hcfg, 0u, 0xDEADBEE0u, dram_low, dram_high, &sum);
    TEST_ASSERT_FALSE(sum.valid);

    /* Length exceeds DRAM high -> invalid */
    uint32_t hcfg64 = USB_DWC_HCFG_PERSCHEDENA | (3u << USB_DWC_HCFG_FRLISTEN_SHIFT);
    usb_dwc_summarize_frame_list(hcfg64, 0u, (uintptr_t)flist, dram_low, dram_high, &sum);
    TEST_ASSERT_FALSE(sum.valid);
}

static void test_invalid_windows_and_optional_destinations(void)
{
    TEST_ASSERT_FALSE(usb_dwc_guard_safe(0, 0));
    TEST_ASSERT_FALSE(usb_dwc_addr_in_internal_ram(0, 1, 1, 0, 16));
    TEST_ASSERT_FALSE(usb_dwc_addr_in_internal_ram(4, 0, 1, 0, 16));
    TEST_ASSERT_FALSE(usb_dwc_addr_in_internal_ram(4, 1, 1, 4, 4));
    TEST_ASSERT_FALSE(usb_dwc_addr_in_internal_ram(16, 1, 1, 4, 16));
    TEST_ASSERT_TRUE(usb_dwc_addr_in_internal_ram(15, 1, 1, 4, 16));
    usb_dwc_trace_record_intr(NULL, 0, 1);
    usb_dwc_trace_record_activate(NULL, 0, 0, 0, 0, 0, 0, 0, 0, 0);
    usb_dwc_summarize_frame_list(0, 0, 0, 0, 0, NULL);
    usb_dwc_capture_qtds(0, 0, NULL, 0, 0, NULL);
    TEST_ASSERT_EQUAL(0, s_trace[0].activate_seq);
    TEST_ASSERT_EQUAL(0, s_trace[0].intr_seq);
}

static void test_capture_requires_live_trace_and_limits_dump(void)
{
    static _Alignas(512) uint32_t words[12] = { 42 };
    uintptr_t base = (uintptr_t)words;
    uintptr_t end = base + sizeof(words);
    uint32_t enabled = USB_DWC_HCCHAR_CHENA_MASK;
    usb_dwc_qtd_capture_t cap = { .valid = true };
    usb_dwc_trace_chan_t tr = { .desc_list_len = 6 };
    usb_dwc_capture_qtds(enabled, (uint32_t)base, NULL, base, end, &cap);
    TEST_ASSERT_FALSE(cap.valid);
    usb_dwc_capture_qtds(enabled, (uint32_t)base, &tr, base, end, &cap);
    TEST_ASSERT_FALSE(cap.valid);
    tr.activate_seq = 1;
    usb_dwc_capture_qtds(enabled, (uint32_t)base, &tr, base, end, &cap);
    TEST_ASSERT_FALSE(cap.valid);
    tr.xfer_desc_list = base;
    tr.start_idx = -1;
    usb_dwc_capture_qtds(enabled, (uint32_t)base, &tr, base, end, &cap);
    TEST_ASSERT_FALSE(cap.valid);
    tr.start_idx = 0;
    usb_dwc_capture_qtds(enabled, (uint32_t)base, &tr, base, end, &cap);
    TEST_ASSERT_TRUE(cap.valid);
    TEST_ASSERT_EQUAL(USB_DWC_MAX_CAPTURED_QTDS, cap.captured_count);
    TEST_ASSERT_EQUAL(42, cap.status[0]);
}

int main(void)
{
    UNITY_BEGIN();
    RUN_TEST(test_invalid_windows_and_optional_destinations);
    RUN_TEST(test_capture_requires_live_trace_and_limits_dump);
    RUN_TEST(test_guard_policy);
    RUN_TEST(test_guard_invalid_interval);
    RUN_TEST(test_guard_rollover_and_limits);
    RUN_TEST(test_trace_preserves_independent_ch2_and_ch4_histories);
    RUN_TEST(test_qtd_capture_valid_chena1_channel);
    RUN_TEST(test_qtd_capture_skips_closed_channel_and_invalid_pointers);
    RUN_TEST(test_frame_list_summary_valid_and_invalid);
    return UNITY_END();
}
