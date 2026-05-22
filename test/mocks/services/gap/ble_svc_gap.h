/* Mock services/gap/ble_svc_gap.h for host-side testing */
#ifndef MOCK_BLE_SVC_GAP_H
#define MOCK_BLE_SVC_GAP_H
#include <stdint.h>
static inline int ble_svc_gap_device_name_set(const char *name) { (void)name; return 0; }
static inline int ble_svc_gap_device_appearance_set(uint16_t appearance) { (void)appearance; return 0; }
#endif
