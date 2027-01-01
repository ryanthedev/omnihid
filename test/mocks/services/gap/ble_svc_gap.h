/* Mock services/gap/ble_svc_gap.h for host-side testing */
#ifndef MOCK_BLE_SVC_GAP_H
#define MOCK_BLE_SVC_GAP_H
#include <stdint.h>
static int mock_name_rc;
static int mock_appearance_rc;
static inline int ble_svc_gap_device_name_set(const char *name) { (void)name; return mock_name_rc; }
static inline int ble_svc_gap_device_appearance_set(uint16_t appearance) { (void)appearance; return mock_appearance_rc; }
#endif
