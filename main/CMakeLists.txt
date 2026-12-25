idf_component_register(
    SRCS "main.c"
          "core/target_switcher.c"
          "core/hid_bridge.c"
          "core/mic_chords.c"
          "core/mouse_settings.c"
          "core/settings_mode.c"
          "core/scroll_filter.c"
          "core/diag.c"
          "core/usb_recovery.c"
          "core/hid_desc_filter.c"
          "core/vial_rgb.c"
          "adapters/vial_rgb_adapter.c"
          "adapters/ble_hid_adapter.c"
          "adapters/nvs_bond_manager.c"
          "adapters/usb_hid_adapter.c"
    INCLUDE_DIRS "."
    REQUIRES esp_driver_gpio esp_hid nvs_flash usb espressif__usb_host_hid
)
