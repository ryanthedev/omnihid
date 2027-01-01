/* Exercise the firmware wiring with in-memory hardware and adapter doubles. */
#include "unity.h"
#include <setjmp.h>
#include <stdarg.h>
#include <stdio.h>
#include <string.h>
#include "esp_log.h"
#include "esp_err.h"
static int create_result;
static esp_err_t checked;
#undef ESP_ERROR_CHECK
#define ESP_ERROR_CHECK(expr) do { checked = (expr); } while (0)

static char last_log[256];
static void record_log(const char *fmt, ...)
{
    va_list ap;
    va_start(ap, fmt);
    vsnprintf(last_log, sizeof(last_log), fmt, ap);
    va_end(ap);
}

#undef ESP_LOGI
#undef ESP_LOGW
#define ESP_LOGI(tag, ...) record_log(__VA_ARGS__)
#define ESP_LOGW(tag, ...) record_log(__VA_ARGS__)
#include "checked_format.h"
#include "main.c"
#undef snprintf

static esp_err_t startup, storage;
static int erases, clears, forgotten, recoveries, restarts, tick;
static bool migrate, usb_ready, rgb_ready;
static uint8_t flashed, sens, scroll;
static void (*button_task)(void *);
static ble_ready_cb_t ready;
static jmp_buf done;

void setUp(void)
{
    startup = storage = ESP_OK;
    erases = clears = forgotten = recoveries = restarts = tick = 0;
    migrate = usb_ready = rgb_ready = false;
    flashed = sens = scroll = 0;
    format_calls = format_fault_call = mock_loge_calls = 0;
    create_result = pdPASS;
    button_task = NULL;
    ready = NULL;
}
void tearDown(void) {}

esp_err_t nvs_flash_init(void) { return erases ? ESP_OK : startup; }
esp_err_t nvs_flash_erase(void) { erases++; return ESP_OK; }
uint8_t nvs_bond_manager_get_active_slot(void) { return 2; }
esp_err_t nvs_bond_manager_restore_bonds(uint8_t slot)
{
    TEST_ASSERT_EQUAL(2, slot);
    return ESP_OK;
}
bool nvs_bond_manager_take_once(const char *key)
{
    TEST_ASSERT_EQUAL_STRING("clr_t12_v1", key);
    return migrate;
}
esp_err_t nvs_bond_manager_clear_bonds(uint8_t slot)
{
    TEST_ASSERT_EQUAL(clears, slot);
    clears++;
    return ESP_OK;
}
esp_err_t nvs_bond_manager_set_slot_mac(uint8_t slot)
{
    TEST_ASSERT_EQUAL(2, slot);
    return storage;
}
uint8_t nvs_bond_manager_get_mouse_sens(void) { return MOUSE_SENS_DEFAULT; }
uint8_t nvs_bond_manager_get_scroll_level(void) { return SCROLL_LEVEL_DEFAULT; }
esp_err_t nvs_bond_manager_set_mouse_sens(uint8_t level) { sens = level; return storage; }
esp_err_t nvs_bond_manager_set_scroll_level(uint8_t level) { scroll = level; return storage; }
void ble_hid_adapter_set_ready_cb(ble_ready_cb_t cb, void *ctx)
{
    TEST_ASSERT_NULL(ctx);
    ready = cb;
}
hid_output_port_t ble_hid_adapter_create(uint8_t slot)
{
    TEST_ASSERT_EQUAL(2, slot);
    return (hid_output_port_t){0};
}
void ble_hid_adapter_forget_current_target(void) { forgotten++; }
void vial_rgb_adapter_flash_slot(uint8_t slot) { flashed = slot; }
void usb_hid_adapter_init(void) { usb_ready = true; }
void vial_rgb_adapter_init(void) { rgb_ready = true; }
void usb_hid_adapter_trigger_diag_recover(void) { recoveries++; }
void esp_restart(void) { restarts++; }
void esp_log_level_set(const char *tag, esp_log_level_t level)
{
    TEST_ASSERT_EQUAL_STRING("NimBLE", tag);
    TEST_ASSERT_EQUAL(ESP_LOG_WARN, level);
}
esp_err_t gpio_config(const gpio_config_t *config)
{
    TEST_ASSERT_EQUAL(1, config->pin_bit_mask);
    TEST_ASSERT_EQUAL(GPIO_PULLUP_ENABLE, config->pull_up_en);
    return ESP_OK;
}
BaseType_t xTaskCreatePinnedToCore(void (*fn)(void *), const char *name,
                                   unsigned stack, void *arg, unsigned priority,
                                   TaskHandle_t *out, int core)
{
    (void)stack; (void)arg; (void)priority; (void)out;
    TEST_ASSERT_EQUAL_STRING("boot_button", name);
    TEST_ASSERT_EQUAL(1, core);
    button_task = fn;
    return create_result;
}
int gpio_get_level(int pin)
{
    TEST_ASSERT_EQUAL(GPIO_NUM_0, pin);
    return tick == 2 || tick == 3;
}
int64_t esp_timer_get_time(void) { return tick * 50000; }
void vTaskDelay(TickType_t ticks)
{
    TEST_ASSERT_EQUAL(50, ticks);
    if (++tick == 35) longjmp(done, 1);
}

static void test_boot_wires_button_and_ready_notifications(void)
{
    app_main();
    TEST_ASSERT_EQUAL(0, erases);
    TEST_ASSERT_EQUAL(0, clears);
    TEST_ASSERT_TRUE(usb_ready && rgb_ready);
    TEST_ASSERT_TRUE(ready != NULL && button_task != NULL);
    ready(2, NULL);
    TEST_ASSERT_EQUAL(2, flashed);
    if (setjmp(done) == 0) button_task(NULL);
    TEST_ASSERT_EQUAL(1, recoveries);
    TEST_ASSERT_EQUAL(1, restarts);
}

static void test_storage_recovery_and_persistence(void)
{
    startup = ESP_ERR_NVS_NO_FREE_PAGES;
    migrate = true;
    storage = ESP_FAIL;
    app_main();
    TEST_ASSERT_EQUAL(1, erases);
    TEST_ASSERT_EQUAL(2, clears);
    TEST_ASSERT_EQUAL(1, mock_loge_calls);
    mouse_settings_step(1);
    TEST_ASSERT_EQUAL(MOUSE_SENS_DEFAULT + 1, sens);
    scroll_filter_step_level(1);
    TEST_ASSERT_EQUAL(SCROLL_LEVEL_DEFAULT + 1, scroll);
    storage = ESP_OK;
    mouse_settings_reset();
    scroll_filter_reset_level();
    TEST_ASSERT_EQUAL(MOUSE_SENS_DEFAULT, sens);
    TEST_ASSERT_EQUAL(SCROLL_LEVEL_DEFAULT, scroll);
}

static void test_settings_callbacks_and_key_formatting(void)
{
    startup = ESP_ERR_NVS_NEW_VERSION_FOUND;
    app_main();
    TEST_ASSERT_EQUAL(1, erases);
    diag_set(true);
    TEST_ASSERT_NOT_NULL(strstr(last_log, "ON"));
    diag_set(false);
    TEST_ASSERT_NOT_NULL(strstr(last_log, "OFF"));
    hid_keyboard_report_t r = { .modifiers = HID_MOD_LEFT_ALT, .keys = { HID_KEY_S } };
    hid_bridge_on_keyboard(&r);
    TEST_ASSERT_NOT_NULL(strstr(last_log, "ENTERED"));
    r = (hid_keyboard_report_t){ .keys = { HID_KEY_ESC } };
    hid_bridge_on_keyboard(&r);
    TEST_ASSERT_NOT_NULL(strstr(last_log, "exited"));
    on_forget(false, NULL);
    TEST_ASSERT_EQUAL(0, forgotten);
    on_forget(true, NULL);
    TEST_ASSERT_EQUAL(1, forgotten);
    on_key_report(&r, NULL);
    TEST_ASSERT_NOT_NULL(strstr(last_log, "[-]"));
    r.modifiers = 255;
    on_key_report(&r, NULL);
    TEST_ASSERT_NOT_NULL(strstr(last_log, "[LCtrl+LShift+LAlt+LGui+RCtrl+RShift+RAlt+RGui]"));
    format_fault_call = format_calls + 1;
    format_fault_result = -1;
    on_key_report(&r, NULL);
    TEST_ASSERT_NOT_NULL(strstr(last_log, "[-]"));
    format_fault_call = format_calls + 1;
    format_fault_result = 64;
    on_key_report(&r, NULL);
    TEST_ASSERT_NOT_NULL(strstr(last_log, "[-]"));
}

static void test_button_task_failure_reaches_error_check(void)
{
    create_result = pdFALSE;
    app_main();
    TEST_ASSERT_EQUAL(ESP_ERR_NO_MEM, checked);
}

int main(void)
{
    UNITY_BEGIN();
    RUN_TEST(test_button_task_failure_reaches_error_check);
    RUN_TEST(test_boot_wires_button_and_ready_notifications);
    RUN_TEST(test_storage_recovery_and_persistence);
    RUN_TEST(test_settings_callbacks_and_key_formatting);
    return UNITY_END();
}
