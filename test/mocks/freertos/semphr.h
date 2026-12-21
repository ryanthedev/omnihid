/* Mock semphr.h for host-side testing.
 *
 * The host tests are single-threaded, so the mutex only needs to satisfy the
 * adapter's take/give calls. The test defines these to track that the lock is
 * actually held around accumulator access. */
#ifndef MOCK_SEMPHR_H
#define MOCK_SEMPHR_H

#include <stdint.h>
#include "FreeRTOS.h"

typedef void *SemaphoreHandle_t;

#define pdTRUE          1
#define pdFALSE         0
#define portMAX_DELAY   ((TickType_t)0xFFFFFFFF)

SemaphoreHandle_t xSemaphoreCreateMutex(void);
int  xSemaphoreTake(SemaphoreHandle_t sem, TickType_t ticks);
int  xSemaphoreGive(SemaphoreHandle_t sem);

SemaphoreHandle_t xSemaphoreCreateBinary(void);
#endif /* MOCK_SEMPHR_H */
