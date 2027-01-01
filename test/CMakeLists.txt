cmake_minimum_required(VERSION 3.16)
project(omnihid_test C)

# Base warnings -- treat warnings as errors
set(CMAKE_C_STANDARD 11)
add_compile_options(-Wall -Wextra -Werror)

# Unity test framework (copied from ESP-IDF)
add_library(unity STATIC unity/unity.c)
target_include_directories(unity PUBLIC unity)

# Project source directories
set(MAIN_DIR "${CMAKE_SOURCE_DIR}/../main")
set(MOCKS_DIR "${CMAKE_SOURCE_DIR}/mocks")

# Core source files (shared across test executables)
set(CORE_SOURCES
    "${MAIN_DIR}/core/target_switcher.c"
    "${MAIN_DIR}/core/hid_bridge.c"
    "${MAIN_DIR}/core/mic_chords.c"
    "${MAIN_DIR}/core/mouse_settings.c"
    "${MAIN_DIR}/core/settings_mode.c"
    "${MAIN_DIR}/core/scroll_filter.c"
    "${MAIN_DIR}/core/diag.c"
)

# Common include path so #include "core/hid_event.h" works
set(CORE_INCLUDES "${MAIN_DIR}")

# test_target_switcher: Phase 1 tests (pure C, pedantic-safe)
add_executable(test_target_switcher
    test_target_switcher.c
    "${MAIN_DIR}/core/target_switcher.c"
)
target_include_directories(test_target_switcher PRIVATE ${CORE_INCLUDES})
target_compile_options(test_target_switcher PRIVATE -pedantic)
target_link_libraries(test_target_switcher PRIVATE unity)

# test_hid_bridge: Phase 2 tests (pure C, pedantic-safe)
add_executable(test_hid_bridge
    test_hid_bridge.c
    ${CORE_SOURCES}
)
target_include_directories(test_hid_bridge PRIVATE ${CORE_INCLUDES})
target_compile_options(test_hid_bridge PRIVATE -pedantic)
target_link_libraries(test_hid_bridge PRIVATE unity)

# test_mic_chords: OmniMic chords, driven through the bridge (pure C).
add_executable(test_mic_chords
    test_mic_chords.c
    ${CORE_SOURCES}
)
target_include_directories(test_mic_chords PRIVATE ${CORE_INCLUDES})
target_compile_options(test_mic_chords PRIVATE -pedantic)
target_link_libraries(test_mic_chords PRIVATE unity)

# test_settings: sensitivity dial + settings-mode keyboard layer (pure C).
add_executable(test_settings
    test_settings.c
    "${MAIN_DIR}/core/mouse_settings.c"
    "${MAIN_DIR}/core/settings_mode.c"
    "${MAIN_DIR}/core/diag.c"
    "${MAIN_DIR}/core/scroll_filter.c"
)
target_include_directories(test_settings PRIVATE ${CORE_INCLUDES})
target_compile_options(test_settings PRIVATE -pedantic)
target_link_libraries(test_settings PRIVATE unity)

# test_scroll_filter: scroll wheel conditioning (pure C, pedantic-safe).
add_executable(test_scroll_filter
    test_scroll_filter.c
    "${MAIN_DIR}/core/scroll_filter.c"
)
target_include_directories(test_scroll_filter PRIVATE ${CORE_INCLUDES})
target_compile_options(test_scroll_filter PRIVATE -pedantic)
target_link_libraries(test_scroll_filter PRIVATE unity)

# test_usb_recovery: when to power-cycle the USB port at boot (pure C).
add_executable(test_usb_recovery
    test_usb_recovery.c
    "${MAIN_DIR}/core/usb_recovery.c"
)
target_include_directories(test_usb_recovery PRIVATE ${CORE_INCLUDES})
target_compile_options(test_usb_recovery PRIVATE -pedantic)
target_link_libraries(test_usb_recovery PRIVATE unity)

# test_hid_desc_filter: which HID interfaces get a host channel (pure C).
add_executable(test_hid_desc_filter
    test_hid_desc_filter.c
    "${MAIN_DIR}/core/hid_desc_filter.c"
)
target_include_directories(test_hid_desc_filter PRIVATE ${CORE_INCLUDES})
target_compile_options(test_hid_desc_filter PRIVATE -pedantic)
target_link_libraries(test_hid_desc_filter PRIVATE unity)

# test_ble_hid_adapter: BLE adapter send paths and mbuf leak fix tests.
# Uses mock headers (mocks/) to shadow ESP-IDF includes. The adapter .c file
# is #included directly by the test to access static functions. No -pedantic
# because the adapter source uses ESP-IDF patterns incompatible with -pedantic.
add_executable(test_ble_hid_adapter test_ble_hid_adapter.c "${MAIN_DIR}/core/diag.c")
target_include_directories(test_ble_hid_adapter PRIVATE ${MOCKS_DIR} ${CORE_INCLUDES})
target_link_libraries(test_ble_hid_adapter PRIVATE unity)

# test_nvs_bond_manager: NVS bond manager bounds checking and error paths.
# Same mock pattern as BLE adapter test.
add_executable(test_nvs_bond_manager test_nvs_bond_manager.c)
target_include_directories(test_nvs_bond_manager PRIVATE ${MOCKS_DIR} ${CORE_INCLUDES})
target_link_libraries(test_nvs_bond_manager PRIVATE unity)

# test_hid_host_ctrl: control transfers of the vendored USB HID driver. The
# driver .c file is #included by the test. It is Espressif's code, written for
# fewer warnings than ours, so those are off for this target only.
set(HID_HOST_DIR "${CMAKE_SOURCE_DIR}/../components/usb_host_hid")
add_executable(test_hid_host_ctrl test_hid_host_ctrl.c)
target_include_directories(test_hid_host_ctrl PRIVATE ${MOCKS_DIR} ${HID_HOST_DIR} ${HID_HOST_DIR}/include)
target_compile_options(test_hid_host_ctrl PRIVATE -Wno-sign-compare -Wno-unused-parameter -Wno-unused-function)
target_link_libraries(test_hid_host_ctrl PRIVATE unity)

add_executable(test_boot_button test_boot_button.c)
target_include_directories(test_boot_button PRIVATE ${CORE_INCLUDES})
target_link_libraries(test_boot_button PRIVATE unity)

add_executable(test_vial_rgb test_vial_rgb.c "${MAIN_DIR}/core/vial_rgb.c")
target_include_directories(test_vial_rgb PRIVATE ${CORE_INCLUDES})
target_compile_options(test_vial_rgb PRIVATE -pedantic)
target_link_libraries(test_vial_rgb PRIVATE unity)

add_executable(test_vial_rgb_adapter test_vial_rgb_adapter.c "${MAIN_DIR}/core/vial_rgb.c")
target_include_directories(test_vial_rgb_adapter PRIVATE ${MOCKS_DIR} ${CORE_INCLUDES})
target_link_libraries(test_vial_rgb_adapter PRIVATE unity)

add_executable(test_usb_dwc_diag test_usb_dwc_diag.c "${MAIN_DIR}/core/usb_dwc_diag.c")
target_include_directories(test_usb_dwc_diag PRIVATE "${MOCKS_DIR}/dwc" ${MOCKS_DIR} ${CORE_INCLUDES})
target_compile_options(test_usb_dwc_diag PRIVATE -pedantic)
target_link_libraries(test_usb_dwc_diag PRIVATE unity)

add_executable(test_usb_hub_probe test_usb_hub_probe.c)
target_include_directories(test_usb_hub_probe PRIVATE ${MOCKS_DIR} ${CORE_INCLUDES})
target_link_libraries(test_usb_hub_probe PRIVATE unity)

add_executable(test_usb_freeze_path
    test_usb_freeze_path.c
    "${MAIN_DIR}/core/usb_recovery.c"
    "${MAIN_DIR}/core/hid_desc_filter.c"
    "${MAIN_DIR}/core/mouse_settings.c"
    "${MAIN_DIR}/core/scroll_filter.c"
    "${MAIN_DIR}/core/diag.c"
)
target_include_directories(test_usb_freeze_path PRIVATE ${MOCKS_DIR} ${CORE_INCLUDES} ${HID_HOST_DIR}/include)
target_compile_options(test_usb_freeze_path PRIVATE -Wno-unused-function -Wno-unused-parameter)
target_link_libraries(test_usb_freeze_path PRIVATE unity)

add_executable(test_main test_main.c ${CORE_SOURCES})
target_include_directories(test_main PRIVATE ${MOCKS_DIR} ${CORE_INCLUDES})
# The FreeRTOS entry point has a required, unused argument.
target_compile_options(test_main PRIVATE -Wno-unused-parameter)
target_link_libraries(test_main PRIVATE unity)

add_executable(test_usb_snapshot test_usb_snapshot.c "${MAIN_DIR}/core/usb_dwc_diag.c")
target_include_directories(test_usb_snapshot PRIVATE "${MOCKS_DIR}/snapshot" "${MOCKS_DIR}/dwc" ${MOCKS_DIR} ${CORE_INCLUDES})
target_link_libraries(test_usb_snapshot PRIVATE unity)

# Convenience target: run all tests
add_custom_target(run_tests
    COMMAND test_usb_snapshot
    COMMAND test_main
    COMMAND test_vial_rgb
    COMMAND test_vial_rgb_adapter
    COMMAND test_usb_dwc_diag
    COMMAND test_usb_hub_probe
    COMMAND test_usb_freeze_path
    COMMAND test_boot_button
    COMMAND test_target_switcher
    COMMAND test_settings
    COMMAND test_scroll_filter
    COMMAND test_hid_bridge
    COMMAND test_mic_chords
    COMMAND test_ble_hid_adapter
    COMMAND test_nvs_bond_manager
    COMMAND test_usb_recovery
    COMMAND test_hid_desc_filter
    COMMAND test_hid_host_ctrl
    DEPENDS test_usb_snapshot test_main test_vial_rgb test_vial_rgb_adapter test_usb_dwc_diag test_usb_hub_probe test_usb_freeze_path test_boot_button test_target_switcher test_settings test_scroll_filter test_hid_bridge test_mic_chords test_ble_hid_adapter test_nvs_bond_manager test_usb_recovery test_hid_desc_filter test_hid_host_ctrl
    COMMENT "Running all omnihid tests"
)
