/* Mock freertos/task.h for host-side testing */
#ifndef MOCK_FREERTOS_TASK_H
#define MOCK_FREERTOS_TASK_H
#include "FreeRTOS.h"
static inline void vTaskDelay(TickType_t ticks) { (void)ticks; }
#endif
