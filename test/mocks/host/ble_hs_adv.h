/* Mock host/ble_hs_adv.h for host-side testing */
#ifndef MOCK_BLE_HS_ADV_H
#define MOCK_BLE_HS_ADV_H
#include <stdint.h>
#include "ble_hs.h"

#define BLE_HS_ADV_F_DISC_GEN       0x02
#define BLE_HS_ADV_F_BREDR_UNSUP    0x04
#define BLE_HS_ADV_TX_PWR_LVL_AUTO  0

struct ble_hs_adv_fields {
    int flags;
    uint8_t *name;
    int name_len;
    int name_is_complete;
    int tx_pwr_lvl_is_present;
    int tx_pwr_lvl;
    ble_uuid16_t *uuids16;
    int num_uuids16;
    int uuids16_is_complete;
    int appearance;
    int appearance_is_present;
};
#endif
