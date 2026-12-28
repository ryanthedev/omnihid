/* Mock freertos/queue.h for host-side testing. */
#ifndef MOCK_FREERTOS_QUEUE_H
#define MOCK_FREERTOS_QUEUE_H

#include <stddef.h>
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"

typedef void *QueueHandle_t;

QueueHandle_t xQueueCreate(unsigned length, size_t item_size);
BaseType_t xQueueSend(QueueHandle_t queue, const void *item, TickType_t ticks);
BaseType_t xQueueReceive(QueueHandle_t queue, void *item, TickType_t ticks);
unsigned uxQueueMessagesWaiting(QueueHandle_t queue);

#endif /* MOCK_FREERTOS_QUEUE_H */
