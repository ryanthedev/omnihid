/* Mock esp_system.h for host-side testing */
#ifndef MOCK_ESP_SYSTEM_H
#define MOCK_ESP_SYSTEM_H
void esp_restart(void);
uint32_t esp_get_free_heap_size(void);
#endif
