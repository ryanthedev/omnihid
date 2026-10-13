cmake_minimum_required(VERSION 3.16)

include($ENV{IDF_PATH}/tools/cmake/project.cmake)

# Publish the Device Information PnP ID characteristic. NimBLE leaves it out by
# default (read perm -1) and IDF 5.3 has no Kconfig for it; HOGP hosts use it
# to identify the keyboard. The value is set in ble_hid_adapter.c
# (publish_pnp_id), which explains why esp_hid's own copy cannot be used.
idf_build_set_property(COMPILE_DEFINITIONS "MYNEWT_VAL_BLE_SVC_DIS_PNP_ID_READ_PERM=0" APPEND)
project(omnihid)
