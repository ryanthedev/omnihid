#include <string.h>
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"
#include "esp_log.h"
#include "nvs_flash.h"

#define TAG "omnihid"

void app_main(void)
{
    ESP_ERROR_CHECK(nvs_flash_init());

    ESP_LOGW(TAG, "=== OmniHID SERIAL TEST ===");
    ESP_LOGW(TAG, "If you can read this, UART is working.");

    int count = 0;
    while (1) {
        ESP_LOGW(TAG, "heartbeat %d", count++);
        vTaskDelay(pdMS_TO_TICKS(2000));
    }
}
