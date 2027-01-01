/* Format messages so expressions in diagnostic calls run on the host. */
#ifndef MOCK_ESP_LOG_H
#define MOCK_ESP_LOG_H
#include <stdio.h>
#include <stdarg.h>
static void (*mock_after_log)(void);
static char mock_last_log[512];
static inline void mock_log(const char *fmt, ...) __attribute__((format(printf, 1, 2)));
static inline void mock_log(const char *fmt, ...)
{
    va_list args;
    va_start(args, fmt);
    vsnprintf(mock_last_log, sizeof(mock_last_log), fmt, args);
    va_end(args);
    if (mock_after_log) mock_after_log();
}
static int mock_loge_calls __attribute__((unused));
#define ESP_LOGE(tag, ...) do { mock_loge_calls++; mock_log(__VA_ARGS__); } while(0)
/* Warnings are counted so tests can assert a log storm is rate-limited. */
static int mock_logw_calls __attribute__((unused)) = 0;
#define ESP_LOGW(tag, ...) do { mock_logw_calls++; mock_log(__VA_ARGS__); } while(0)
#define ESP_LOGI(tag, ...) do { mock_log(__VA_ARGS__); } while(0)
#define ESP_LOGD(tag, ...) do { mock_log(__VA_ARGS__); } while(0)
#define ESP_EARLY_LOGE ESP_LOGE
#define ESP_LOG_BUFFER_HEXDUMP(tag, buf, len, level) ((void)0)
#define ESP_LOGV(tag, ...) do { mock_log(__VA_ARGS__); } while(0)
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
