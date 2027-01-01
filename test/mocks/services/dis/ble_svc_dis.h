/* Mock services/dis/ble_svc_dis.h for host-side testing */
#ifndef MOCK_BLE_SVC_DIS_H
#define MOCK_BLE_SVC_DIS_H
static const char *mock_dis_pnp_id __attribute__((unused)) = 0;
static int mock_pnp_rc;
static inline int ble_svc_dis_pnp_id_set(const char *value) { mock_dis_pnp_id = value; return mock_pnp_rc; }
#endif
