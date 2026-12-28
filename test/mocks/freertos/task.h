/* Mock freertos/task.h for host-side testing */
#ifndef MOCK_FREERTOS_TASK_H
#define MOCK_FREERTOS_TASK_H
#include "FreeRTOS.h"
void vTaskDelay(TickType_t ticks);
TickType_t xTaskGetTickCount(void);
typedef void *TaskHandle_t;
typedef int BaseType_t;
#define CONFIG_BT_NIMBLE_PINNED_TO_CORE 0
#define pdPASS 1
BaseType_t xTaskCreatePinnedToCore(void (*fn)(void *), const char *name,
                                   unsigned stack, void *arg, unsigned priority,
                                   TaskHandle_t *out, int core);
void xTaskNotifyGive(TaskHandle_t task);
uint32_t ulTaskNotifyTake(int clear, TickType_t timeout);
void vTaskSuspend(TaskHandle_t task);
void vTaskDelete(TaskHandle_t task);
TaskHandle_t xTaskGetCurrentTaskHandle(void);
#endif
