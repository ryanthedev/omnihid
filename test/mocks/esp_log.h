/* Mock esp_log.h for host-side testing.
 * Uses a dummy printf to accept variadic args without warnings. */
#ifndef MOCK_ESP_LOG_H
#define MOCK_ESP_LOG_H
#include <stdio.h>
/* Swallow all log calls. The (void)sizeof(printf(...)) trick evaluates
 * the format string and args for type-checking at compile time but
 * generates no code, and works with zero variadic args in C11. */
static int mock_loge_calls __attribute__((unused));
#define ESP_LOGE(tag, ...) do { mock_loge_calls++; if(0) printf(__VA_ARGS__); } while(0)
/* Warnings are counted so tests can assert a log storm is rate-limited. */
static int mock_logw_calls __attribute__((unused)) = 0;
#define ESP_LOGW(tag, ...) do { mock_logw_calls++; if(0) printf(__VA_ARGS__); } while(0)
#define ESP_LOGI(tag, ...) do { if(0) printf(__VA_ARGS__); } while(0)
#define ESP_LOGD(tag, ...) do { if(0) printf(__VA_ARGS__); } while(0)
#define ESP_EARLY_LOGE ESP_LOGE
#define ESP_LOG_BUFFER_HEXDUMP(tag, buf, len, level) ((void)0)
#define ESP_LOGV(tag, ...) do { if(0) printf(__VA_ARGS__); } while(0)
typedef enum {
    ESP_LOG_NONE,
    ESP_LOG_ERROR,
    ESP_LOG_WARN,
    ESP_LOG_INFO,
    ESP_LOG_DEBUG,
    ESP_LOG_VERBOSE,
} esp_log_level_t;
void esp_log_level_set(const char *tag, esp_log_level_t level);
#endif
