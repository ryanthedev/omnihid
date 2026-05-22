/* Mock host/ble_gatt.h for host-side testing */
#ifndef MOCK_BLE_GATT_H
#define MOCK_BLE_GATT_H
#include "ble_hs.h"

struct ble_gatt_chr_def {
    const ble_uuid_t *uuid;
};

struct ble_gatt_dsc_def {
    const ble_uuid_t *uuid;
};

struct ble_gatt_register_ctxt {
    int op;
    struct {
        struct ble_gatt_chr_def *chr_def;
        uint16_t val_handle;
    } chr;
    struct {
        struct ble_gatt_dsc_def *dsc_def;
        uint16_t handle;
    } dsc;
};

#define BLE_GATT_REGISTER_OP_CHR 1
#define BLE_GATT_REGISTER_OP_DSC 2

/* ble_gatts_notify_custom -- declared here, defined in test file as mock */
int ble_gatts_notify_custom(uint16_t conn_handle, uint16_t val_handle,
                            struct os_mbuf *om);

#endif
