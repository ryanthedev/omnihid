cmake_minimum_required(VERSION 3.16)

include($ENV{IDF_PATH}/tools/cmake/project.cmake)

# DIS PnP ID (0x2A50) is enabled via CONFIG_BT_NIMBLE_SVC_DIS_PNP_ID=y in
# sdkconfig.defaults (IDF 5.5+ controls MYNEWT_VAL_BLE_SVC_DIS_PNP_ID_READ_PERM
# from Kconfig); its payload is set in ble_hid_adapter.c (publish_pnp_id).
project(omnihid)
