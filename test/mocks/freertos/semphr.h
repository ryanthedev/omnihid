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

typedef struct {
    int depth;
    int max_depth;
    int unmatched_gives;
} mock_mutex_t;

static inline int mock_mutex_take(mock_mutex_t *mutex)
{
    mutex->depth++;
    if (mutex->depth > mutex->max_depth) mutex->max_depth = mutex->depth;
    return 1;
}

static inline int mock_mutex_give(mock_mutex_t *mutex)
{
    if (!mutex->depth) {
        mutex->unmatched_gives++;
        return 0;
    }
    mutex->depth--;
    return 1;
}

#define pdTRUE          1
#define pdFALSE         0
#define portMAX_DELAY   ((TickType_t)0xFFFFFFFF)

SemaphoreHandle_t xSemaphoreCreateMutex(void);
int  xSemaphoreTake(SemaphoreHandle_t sem, TickType_t ticks);
int  xSemaphoreGive(SemaphoreHandle_t sem);

SemaphoreHandle_t xSemaphoreCreateBinary(void);

typedef struct { int unused; } StaticSemaphore_t;
SemaphoreHandle_t xSemaphoreCreateMutexStatic(StaticSemaphore_t *buffer);
void vSemaphoreDelete(SemaphoreHandle_t sem);
#endif /* MOCK_SEMPHR_H */
