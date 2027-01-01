/* Mock host/ble_hs.h for host-side testing */
#ifndef MOCK_BLE_HS_H
#define MOCK_BLE_HS_H
#include <stdint.h>
#include <string.h>

/* os_mbuf type needed by multiple NimBLE headers */
struct os_mbuf {
    uint8_t data[64];
    uint16_t om_len;
};

#define BLE_HS_CONN_HANDLE_NONE  0xFFFF
#define BLE_HS_EALREADY          2
#define BLE_HS_EBUSY             15
#define BLE_HS_ETIMEOUT          13

/* ble_uuid types */
typedef struct { uint16_t value; } ble_uuid_t;
typedef struct { ble_uuid_t u; uint16_t value; } ble_uuid16_t;
#define BLE_UUID16_INIT(val) { .u = {val}, .value = (val) }
static inline uint16_t ble_uuid_u16(const ble_uuid_t *uuid) { return uuid->value; }

/* ble_hs_cfg */
struct ble_gatt_register_ctxt;
typedef void ble_gatt_register_fn(struct ble_gatt_register_ctxt *ctxt, void *arg);

struct ble_hs_cfg_t {
    int sm_io_cap;
    int sm_bonding;
    int sm_mitm;
    int sm_sc;
    int sm_our_key_dist;
    int sm_their_key_dist;
    ble_gatt_register_fn *gatts_register_cb;
};

extern struct ble_hs_cfg_t ble_hs_cfg;

#define BLE_SM_IO_CAP_NO_IO       3
#define BLE_SM_PAIR_KEY_DIST_ENC  1
#define BLE_SM_PAIR_KEY_DIST_ID   2

/* ble_hs_mbuf functions -- declared here, defined in test file as mocks */
struct os_mbuf *ble_hs_mbuf_from_flat(const void *buf, uint16_t len);
static inline int ble_hs_mbuf_to_flat(struct os_mbuf *om, void *dst,
                                       uint16_t max_len, uint16_t *out_len) {
    if (om->om_len > max_len) return -1;
    memcpy(dst, om->data, om->om_len);
    if (out_len) *out_len = om->om_len;
    return 0;
}

/* os_mbuf_free_chain -- declared here, defined in test file as mock */
int os_mbuf_free_chain(struct os_mbuf *om);

static struct os_mbuf *mock_reference;
static int mock_read_rc;
static inline int ble_att_svr_read_local(uint16_t handle, struct os_mbuf **om) {
    (void)handle; *om = mock_reference; return mock_read_rc;
}

#define BLE_HS_ENOTCONN 7
#endif
