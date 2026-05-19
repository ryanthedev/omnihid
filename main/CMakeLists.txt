idf_component_register(
    SRCS "main.c"
          "core/target_switcher.c"
          "core/hid_bridge.c"
          "adapters/ble_hid_adapter.c"
    INCLUDE_DIRS "."
    REQUIRES esp_hid nvs_flash
)
