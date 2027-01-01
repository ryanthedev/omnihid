/* Mock host/ble_gap.h for host-side testing */
#ifndef MOCK_BLE_GAP_H
#define MOCK_BLE_GAP_H
#include <stdint.h>
#include "ble_hs.h"

struct ble_gap_conn_desc {
    struct { uint8_t val[6]; } peer_id_addr;
    struct { uint8_t encrypted:1; } sec_state;
    uint16_t conn_itvl;   /* connection interval, 1.25ms units */
};

struct ble_gap_event_listener { int dummy; };

struct ble_gap_adv_params {
    int conn_mode;
    int disc_mode;
    int itvl_min;
    int itvl_max;
};

struct ble_gap_event {
    int type;
    union {
        struct { int status; uint16_t conn_handle; } connect;
        struct { int status; uint16_t conn_handle; } enc_change;
        struct { uint16_t conn_handle; uint8_t cur_key_size; uint8_t cur_authenticated:1; uint8_t cur_sc:1;
                 uint8_t new_key_size; uint8_t new_authenticated:1; uint8_t new_sc:1; uint8_t new_bonding:1; } repeat_pairing;
        struct { uint16_t conn_handle; struct { uint8_t action; } params; } passkey;
        struct { uint16_t conn_handle; uint16_t attr_handle; uint8_t reason; uint8_t prev_notify:1; uint8_t cur_notify:1; uint8_t prev_indicate:1; uint8_t cur_indicate:1; } subscribe;
        struct { struct { uint16_t conn_handle; struct { uint8_t val[6]; } peer_id_addr; } conn; int reason; } disconnect;
        struct { int status; uint16_t conn_handle; } conn_update;
        struct { int reason; } adv_complete;
    };
};

#define BLE_GAP_CONN_MODE_UND      1
#define BLE_GAP_DISC_MODE_GEN      1
#define BLE_GAP_ADV_ITVL_MS(x)    (x)
#define BLE_GAP_EVENT_CONNECT      0
#define BLE_GAP_EVENT_DISCONNECT   1
#define BLE_GAP_EVENT_ENC_CHANGE   2
#define BLE_GAP_EVENT_REPEAT_PAIRING 3
#define BLE_GAP_EVENT_CONN_UPDATE  4
#define BLE_GAP_EVENT_ADV_COMPLETE 9
#define BLE_GAP_EVENT_NOTIFY_TX    13
#define BLE_GAP_EVENT_PASSKEY_ACTION 11
#define BLE_GAP_EVENT_SUBSCRIBE    14
#define BLE_GAP_REPEAT_PAIRING_RETRY 1
#define BLE_GAP_REPEAT_PAIRING_IGNORE 2
#define BLE_ERR_REM_USER_CONN_TERM 0x13
#define BLE_ERR_CONN_LIMIT         0x09
#define BLE_HS_FOREVER             0
#define BLE_OWN_ADDR_PUBLIC        0

static int mock_fields_rc __attribute__((unused));
static int mock_adv_rc __attribute__((unused));
static const int *mock_adv_lock_depth __attribute__((unused));
static int mock_unlocked_adv_calls __attribute__((unused));
static int mock_adv_stop_rc;
static int mock_terminate_rc;
static int mock_register_rc;
static inline int ble_gap_adv_set_fields(void *fields)
{
    (void)fields;
    if (mock_adv_lock_depth && !*mock_adv_lock_depth) mock_unlocked_adv_calls++;
    return mock_fields_rc;
}

/* Counted so tests can assert a path did or did not re-advertise. */
static int mock_adv_start_calls __attribute__((unused)) = 0;
static int mock_adv_stop_calls  __attribute__((unused)) = 0;
static void *mock_adv_cb         __attribute__((unused)) = 0;

static struct ble_gap_adv_params mock_params __attribute__((unused));
static inline int ble_gap_adv_start(int own_addr, void *direct_addr, int dur,
                                     struct ble_gap_adv_params *params,
                                     void *cb, void *arg) {
    (void)own_addr; (void)direct_addr; (void)dur; (void)params; (void)cb; (void)arg;
    if (mock_adv_lock_depth && !*mock_adv_lock_depth) mock_unlocked_adv_calls++;
    mock_params = *params;
    mock_adv_start_calls++;
    mock_adv_cb = cb;
    return mock_adv_rc;
}
static inline int ble_gap_adv_stop(void) { mock_adv_stop_calls++; return mock_adv_stop_rc; }
/* Settable so tests can model a link that dropped before CONNECT was handled. */
static int      mock_conn_find_rc   __attribute__((unused)) = 0;
static uint16_t mock_conn_itvl      __attribute__((unused)) = 0;
static uint8_t mock_conn_encrypted __attribute__((unused));
static int mock_security_initiate_calls __attribute__((unused));
static int mock_terminate_calls __attribute__((unused));
static inline int ble_gap_conn_find(uint16_t handle, struct ble_gap_conn_desc *desc) {
    (void)handle;
    if (mock_conn_find_rc != 0) return mock_conn_find_rc;
    if (desc) {
        __builtin_memset(desc, 0, sizeof(*desc));
        desc->conn_itvl = mock_conn_itvl;
        desc->sec_state.encrypted = mock_conn_encrypted;
    }
    return 0;
}
static inline int ble_gap_terminate(uint16_t handle, int reason) {
    mock_terminate_calls++;
    (void)handle; (void)reason; return mock_terminate_rc;
}
static inline int ble_gap_security_initiate(uint16_t handle) {
    (void)handle;
    mock_security_initiate_calls++;
    return 0;
}
typedef int (*ble_gap_event_fn)(struct ble_gap_event *event, void *arg);
static inline int ble_gap_event_listener_register(struct ble_gap_event_listener *l,
                                                    ble_gap_event_fn cb, void *arg) {
    (void)l; (void)cb; (void)arg; return mock_register_rc;
}

int ble_gap_event_listener_unregister(struct ble_gap_event_listener *l);
#endif
