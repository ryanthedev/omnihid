/*
 * usb_recovery.c -- see usb_recovery.h.
 */
#include "core/usb_recovery.h"

#include <string.h>

void usb_recovery_init(usb_recovery_t *r, uint32_t now_ms)
{
    r->since_ms = now_ms;
    r->attempts = 0;
    r->finished = false;
}

usb_recovery_action_t usb_recovery_poll(usb_recovery_t *r, uint32_t now_ms,
                                        bool hid_seen, int devices_on_bus)
{
    if (r->finished) {
        return USB_RECOVERY_DONE;
    }
    if (hid_seen) {
        r->finished = true;
        return USB_RECOVERY_DONE;
    }
    if (devices_on_bus <= 0) {
        /* Unplugged. Restart the wait so a keyboard plugged in later gets
         * the full window to enumerate before anything is judged. */
        r->since_ms = now_ms;
        return USB_RECOVERY_WAIT;
    }
    if ((uint32_t)(now_ms - r->since_ms) < USB_RECOVERY_WAIT_MS) {
        return USB_RECOVERY_WAIT;
    }
    if (r->attempts >= USB_RECOVERY_MAX_ATTEMPTS) {
        r->finished = true;
        return USB_RECOVERY_GIVE_UP;
    }
    r->attempts++;
    r->since_ms = now_ms;
    return USB_RECOVERY_CYCLE;
}

/* ---- Runtime health ---------------------------------------------------- */

void usb_health_init(usb_health_t *h)
{
    *h = (usb_health_t){ 0 };
}

bool usb_health_is_idle(uint32_t now_ms, uint32_t last_report_ms)
{
    return (uint32_t)(now_ms - last_report_ms) >= USB_HEALTH_IDLE_MS;
}

bool usb_health_should_probe(usb_health_t *h, uint32_t now_ms,
                             uint32_t last_report_ms)
{
    if (last_report_ms != h->last_report_ms) {
        h->last_report_ms = last_report_ms;
        h->fails = 0;
        h->cycles = 0;
    }
    return usb_health_is_idle(now_ms, last_report_ms);
}

void usb_health_record_cycle(usb_health_t *h)
{
    if (h->cycles < USB_HEALTH_MAX_CYCLES) {
        h->cycles++;
    }
    h->fails = 0;
}

usb_health_action_t usb_health_on_probe(usb_health_t *h, bool ok)
{
    if (ok) {
        h->fails = 0;
        h->cycles = 0;
        return USB_HEALTH_NONE;
    }
    if (h->fails < USB_HEALTH_PROBE_FAILS) {
        h->fails++;
    }
    if (h->fails < USB_HEALTH_PROBE_FAILS) {
        return USB_HEALTH_NONE;
    }
    if (h->cycles >= USB_HEALTH_MAX_CYCLES) {
        return USB_HEALTH_REBOOT;
    }
    usb_health_record_cycle(h);
    return USB_HEALTH_CYCLE;
}

usb_health_action_t usb_health_on_probe_result(usb_health_t *h, bool ok,
                                               uint32_t last_report_ms)
{
    if (last_report_ms != h->last_report_ms) {
        /* A report arrived during the probe: the bus is alive. */
        h->last_report_ms = last_report_ms;
        h->fails = 0;
        h->cycles = 0;
        return USB_HEALTH_NONE;
    }
    return usb_health_on_probe(h, ok);
}

static void record_first_failure(usb_health_t *h, uint32_t asked_ms,
                                 uint32_t now_ms, bool request_out)
{
    h->first_asked_ms = asked_ms;
    h->first_failed_ms = now_ms;
    h->request_out = request_out;
}

usb_health_action_t usb_health_judge_probe(usb_health_t *h,
                                           usb_probe_outcome_t outcome,
                                           uint32_t asked_ms, uint32_t now_ms,
                                           uint32_t last_report_ms)
{
    if (outcome == USB_PROBE_ANSWERED || last_report_ms != h->last_report_ms) {
        return usb_health_on_probe_result(h, outcome == USB_PROBE_ANSWERED,
                                          last_report_ms);
    }
    if (h->fails > 0 && h->request_out && outcome != USB_PROBE_PENDING) {
        h->fails = 0;   /* late answer */
    }
    if (h->fails == 0) {
        record_first_failure(h, asked_ms, now_ms,
                             outcome == USB_PROBE_TIMEOUT ||
                             outcome == USB_PROBE_PENDING);
    } else if ((uint32_t)(now_ms - h->first_failed_ms) < USB_HEALTH_FAIL_GAP_MS ||
               (uint32_t)(now_ms - h->first_asked_ms) < USB_HEALTH_FREEZE_MS) {
        return USB_HEALTH_NONE;   /* too early to be a second failure */
    }
    return usb_health_on_probe(h, false);
}

usb_health_action_t usb_health_on_missing(usb_health_t *h)
{
    if (h->cycles == 0) {
        h->fails = 0;   /* unplugged: nothing to judge */
        return USB_HEALTH_NONE;
    }
    return usb_health_on_probe(h, false);
}

void usb_health_port_powered(usb_health_t *h, uint32_t now_ms)
{
    h->settling = true;
    h->power_on_ms = now_ms;
}

usb_health_action_t usb_health_judge_missing(usb_health_t *h, uint32_t now_ms)
{
    if (h->settling) {
        if ((uint32_t)(now_ms - h->power_on_ms) < USB_HEALTH_SETTLE_MS) {
            return USB_HEALTH_NONE;
        }
        h->settling = false;
    }
    if (h->fails == 0) {
        record_first_failure(h, now_ms, now_ms, false);
    }
    return usb_health_on_missing(h);
}

bool usb_power_on_should_retry(uint32_t first_try_ms, uint32_t now_ms)
{
    return (uint32_t)(now_ms - first_try_ms) < USB_POWER_ON_GIVE_UP_MS;
}

void usb_probe_stats_ok(usb_probe_stats_t *s, uint32_t took_ms,
                        uint32_t last_report_ms)
{
    s->ok_count = usb_probe_stats_ok_count(s, last_report_ms) + 1u;
    s->report_ms = last_report_ms;
    if (took_ms > s->slowest_ms) {
        s->slowest_ms = took_ms;
    }
}

uint32_t usb_probe_stats_ok_count(const usb_probe_stats_t *s,
                                  uint32_t last_report_ms)
{
    return last_report_ms == s->report_ms ? s->ok_count : 0;
}

/* ---- Transfer errors ---------------------------------------------------- */

static const uint16_t s_restart_delay_ms[USB_RESTART_MAX] = {
    20, 50, 100, 250, 500, 500
};

/* Signed, so it is right across the 32-bit wrap and for a time slightly in
 * the past (an error can wait in the queue behind a later one). */
static int32_t ms_until(uint32_t when_ms, uint32_t now_ms)
{
    return (int32_t)(when_ms - now_ms);
}

static usb_restart_history_t *history_find(usb_restart_t *r, uint64_t id)
{
    for (int i = 0; i < USB_RESTART_SLOTS; i++) {
        if (r->history[i].cycles > 0 && r->history[i].id == id) {
            return &r->history[i];
        }
    }
    return NULL;
}

static void history_expire(usb_restart_t *r, uint32_t now_ms)
{
    for (int i = 0; i < USB_RESTART_SLOTS; i++) {
        usb_restart_history_t *h = &r->history[i];
        if (h->cycles > 0 &&
            ms_until(now_ms, h->last_error_ms) >= USB_RESTART_FORGET_MS) {
            h->cycles = 0;
        }
    }
}

/* Count one port cycle against id. False if there is no room to remember it. */
static bool history_charge(usb_restart_t *r, uint64_t id, uint32_t at_ms)
{
    usb_restart_history_t *h = history_find(r, id);
    for (int i = 0; h == NULL && i < USB_RESTART_SLOTS; i++) {
        if (r->history[i].cycles == 0) {
            h = &r->history[i];
            h->id = id;
        }
    }
    if (h == NULL) {
        return false;
    }
    if (h->cycles < USB_HEALTH_MAX_CYCLES) {
        h->cycles++;
    }
    h->last_error_ms = at_ms;
    return true;
}

void usb_restart_init(usb_restart_t *r)
{
    memset(r, 0, sizeof(*r));
}

int usb_restart_find(const usb_restart_t *r, const void *handle)
{
    for (int i = 0; handle != NULL && i < USB_RESTART_SLOTS; i++) {
        if (r->slots[i].handle == handle) {
            return i;
        }
    }
    return -1;
}

int usb_restart_connect(usb_restart_t *r, const void *handle, uint64_t id)
{
    int slot = usb_restart_find(r, handle);
    for (int i = 0; slot < 0 && i < USB_RESTART_SLOTS; i++) {
        if (r->slots[i].handle == NULL) {
            slot = i;
        }
    }
    if (slot >= 0) {
        r->slots[slot] = (usb_restart_slot_t){ .handle = handle, .id = id };
    }
    return slot;
}

void usb_restart_disconnect(usb_restart_t *r, const void *handle)
{
    int slot = usb_restart_find(r, handle);
    if (slot >= 0) {
        r->slots[slot] = (usb_restart_slot_t){ 0 };
    }
}

void usb_restart_on_reports(usb_restart_t *r, int slot, uint32_t reports)
{
    usb_restart_slot_t *s = &r->slots[slot];
    if (s->handle == NULL || reports == s->reports) {
        return;
    }
    s->reports = reports;
    s->errors = 0;
    s->pending = false;
    s->stopped = false;
    usb_restart_history_t *h = history_find(r, s->id);
    if (h != NULL) {
        h->cycles = 0;
    }
}

usb_restart_action_t usb_restart_on_error(usb_restart_t *r, const void *handle,
                                          uint32_t at_ms)
{
    int slot = usb_restart_find(r, handle);
    if (slot < 0 || r->slots[slot].stopped) {
        return USB_RESTART_IGNORE;
    }
    usb_restart_slot_t *s = &r->slots[slot];

    history_expire(r, at_ms);
    usb_restart_history_t *h = history_find(r, s->id);
    if (h != NULL) {
        h->last_error_ms = at_ms;
    }

    if (s->errors < USB_RESTART_MAX) {
        s->due_ms = at_ms + s_restart_delay_ms[s->errors];
        s->pending = true;
        s->errors++;
        return USB_RESTART_LATER;
    }

    s->pending = false;
    if ((h != NULL && h->cycles >= USB_HEALTH_MAX_CYCLES) ||
        !history_charge(r, s->id, at_ms)) {
        /* No room to count the cycle would mean no limit, so that stops too. */
        s->stopped = true;
        return USB_RESTART_GIVE_UP;
    }
    for (int i = 0; i < USB_RESTART_SLOTS; i++) {
        const usb_restart_slot_t *other = &r->slots[i];
        if (i != slot && other->handle != NULL && other->errors > 0 &&
            other->id != s->id) {
            (void)history_charge(r, other->id, at_ms);
        }
    }
    return USB_RESTART_CYCLE;
}

uint32_t usb_restart_wait_ms(const usb_restart_t *r, uint32_t now_ms,
                             uint32_t max_ms)
{
    uint32_t wait = max_ms;
    for (int i = 0; i < USB_RESTART_SLOTS; i++) {
        if (!r->slots[i].pending) {
            continue;
        }
        int32_t left = ms_until(r->slots[i].due_ms, now_ms);
        if (left <= 0) {
            return 0;
        }
        if ((uint32_t)left < wait) {
            wait = (uint32_t)left;
        }
    }
    return wait;
}

int usb_restart_take_due(usb_restart_t *r, uint32_t now_ms)
{
    history_expire(r, now_ms);

    int due = -1;
    int32_t due_left = 0;
    for (int i = 0; i < USB_RESTART_SLOTS; i++) {
        if (!r->slots[i].pending) {
            continue;
        }
        int32_t left = ms_until(r->slots[i].due_ms, now_ms);
        if (left <= 0 && (due < 0 || left < due_left)) {
            due = i;
            due_left = left;
        }
    }
    if (due >= 0) {
        r->slots[due].pending = false;
    }
    return due;
}

bool usb_restart_is_stopped(const usb_restart_t *r, const void *handle)
{
    int slot = usb_restart_find(r, handle);
    return slot >= 0 && r->slots[slot].stopped;
}
