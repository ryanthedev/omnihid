/* Mock esp_timer.h for host-side testing.
 *
 * esp_timer_get_time() is defined by the test so it can drive the mouse
 * rate-gate clock; the timer create/start calls are no-ops because the drain
 * timer's behaviour is exercised by calling mouse_flush_timer_cb() directly. */
#ifndef MOCK_ESP_TIMER_H
#define MOCK_ESP_TIMER_H

#include <stdint.h>
#include <stdbool.h>
#include "esp_err.h"

typedef struct esp_timer *esp_timer_handle_t;

typedef struct {
    void (*callback)(void *arg);
    void       *arg;
    int         dispatch_method;
    const char *name;
    bool        skip_unhandled_events;
} esp_timer_create_args_t;

int64_t   esp_timer_get_time(void);
esp_err_t esp_timer_create(const esp_timer_create_args_t *args,
                           esp_timer_handle_t *out_handle);
esp_err_t esp_timer_start_periodic(esp_timer_handle_t timer, uint64_t period_us);

esp_err_t esp_timer_stop(esp_timer_handle_t timer);
#endif /* MOCK_ESP_TIMER_H */
