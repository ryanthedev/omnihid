idf_component_register(
    SRCS "main.c"
          "core/target_switcher.c"
          "core/hid_bridge.c"
          "adapters/ble_hid_adapter.c"
          "adapters/nvs_bond_manager.c"
          "adapters/usb_hid_adapter.c"
    INCLUDE_DIRS "."
    REQUIRES esp_hid nvs_flash usb espressif__usb_host_hid
)
