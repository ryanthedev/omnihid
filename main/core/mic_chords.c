/*
 * mic_chords.c -- Keyboard chords that control the OmniMic microphone.
 *
 * Two sets of keys carry over between reports: the keys that were down (to tell
 * a press from a held key) and the subset hidden from the computer.
 */
#include "core/mic_chords.h"
#include <stdbool.h>
#include <string.h>

#define NUM_KEYS (sizeof(((hid_keyboard_report_t *)0)->keys))

/* Usage codes 0x01-0x03 are keyboard errors (such as too many keys down), not
 * keys. */
#define HID_KEY_FIRST_ERROR 0x01
#define HID_KEY_LAST_ERROR  0x03

/* Serial log interface, see mic_chords.h. */
static const struct {
    uint8_t     key;
    const char *payload;
} s_chords[] = {
    { HID_KEY_1, "OMNIMIC cmd=pin slot=0" },
    { HID_KEY_2, "OMNIMIC cmd=pin slot=1" },
    { HID_KEY_3, "OMNIMIC cmd=pin slot=2" },
    { HID_KEY_4, "OMNIMIC cmd=pin slot=3" },
    { HID_KEY_0, "OMNIMIC cmd=follow" },
    { HID_KEY_M, "OMNIMIC cmd=mute-toggle" },
};

static mic_chords_cb_t s_on_command;
static void           *s_cb_ctx;
static uint8_t         s_down[NUM_KEYS];     /* keys down in the last report */
static uint8_t         s_hidden[NUM_KEYS];   /* of those, hidden until released */

void mic_chords_init(mic_chords_cb_t on_command, void *ctx)
{
    s_on_command = on_command;
    s_cb_ctx     = ctx;
    memset(s_down, 0, sizeof(s_down));
    memset(s_hidden, 0, sizeof(s_hidden));
}

static bool key_in(const uint8_t *keys, uint8_t key)
{
    return memchr(keys, key, NUM_KEYS) != NULL;
}

static const char *chord_payload(uint8_t key)
{
    for (size_t i = 0; i < sizeof(s_chords) / sizeof(s_chords[0]); i++) {
        if (s_chords[i].key == key) {
            return s_chords[i].payload;
        }
    }
    return NULL;
}

/* An error report says nothing about which keys are down. */
static bool is_error_report(const hid_keyboard_report_t *report)
{
    for (size_t i = 0; i < NUM_KEYS; i++) {
        if (report->keys[i] >= HID_KEY_FIRST_ERROR &&
            report->keys[i] <= HID_KEY_LAST_ERROR) {
            return true;
        }
    }
    return false;
}

/* Bring s_down and s_hidden up to date with a report. Fires for new chord
 * presses if fire is set. */
static void track(const hid_keyboard_report_t *report, bool fire)
{
    if (is_error_report(report)) {
        return;
    }

    bool chord_mods = (report->modifiers & HID_MOD_LEFT_ALT) != 0 &&
                      (report->modifiers & HID_MOD_ANY_SHIFT) != 0;
    uint8_t hidden[NUM_KEYS] = { 0 };
    size_t  num_hidden = 0;

    for (size_t i = 0; i < NUM_KEYS; i++) {
        uint8_t key = report->keys[i];
        if (key == 0 || key_in(hidden, key)) {
            continue;
        }

        const char *payload = chord_mods ? chord_payload(key) : NULL;
        if (payload == NULL && !key_in(s_hidden, key)) {
            continue;   /* not a chord key, now or since it was pressed */
        }
        hidden[num_hidden++] = key;

        if (payload != NULL && fire && !key_in(s_down, key) &&
            s_on_command != NULL) {
            s_on_command(payload, s_cb_ctx);
        }
    }

    memcpy(s_hidden, hidden, sizeof(s_hidden));
    memcpy(s_down, report->keys, sizeof(s_down));
}

void mic_chords_filter(hid_keyboard_report_t *report)
{
    track(report, true);

    size_t kept = 0;
    for (size_t i = 0; i < NUM_KEYS; i++) {
        uint8_t key = report->keys[i];
        if (key != 0 && !key_in(s_hidden, key)) {
            report->keys[kept++] = key;
        }
    }
    memset(&report->keys[kept], 0, NUM_KEYS - kept);
}

void mic_chords_observe(const hid_keyboard_report_t *report)
{
    track(report, false);
}
