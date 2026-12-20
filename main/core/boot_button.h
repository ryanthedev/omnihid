#ifndef BOOT_BUTTON_H
#define BOOT_BUTTON_H

#include <stdbool.h>
#include <stdint.h>

#define BOOT_LONG_PRESS_MS 1500

typedef enum { BOOT_NONE, BOOT_RECOVER, BOOT_RESTART } boot_action_t;

typedef struct {
    bool sample;
    bool pressed;
    uint32_t edge_ms;
    uint32_t start_ms;
} boot_button_t;

/* Require two matching samples 50 ms apart. Time from the first sample
 * of each stable edge so release debounce doesn't extend a short press.
 * BOOT_RESTART is terminal: the caller restarts immediately. */
static inline boot_action_t boot_button_poll(boot_button_t *b, bool down, uint32_t now)
{
    if (down != b->sample) {
        b->sample = down;
        b->edge_ms = now;
        return BOOT_NONE;
    }
    if (down != b->pressed) {
        b->pressed = down;
        if (!down) {
            return b->edge_ms - b->start_ms >= BOOT_LONG_PRESS_MS
                   ? BOOT_RESTART : BOOT_RECOVER;
        }
        b->start_ms = b->edge_ms;
    }
    return down && now - b->start_ms >= BOOT_LONG_PRESS_MS ? BOOT_RESTART : BOOT_NONE;
}

#endif
