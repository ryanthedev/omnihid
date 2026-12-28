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
          "core/usb_dwc_diag.c"
          "core/hid_desc_filter.c"
          "core/vial_rgb.c"
          "adapters/vial_rgb_adapter.c"
          "adapters/ble_hid_adapter.c"
          "adapters/nvs_bond_manager.c"
          "adapters/usb_hid_adapter.c"
          "adapters/usb_hub_probe.c"
          "adapters/usb_dwc_trace.c"
          "adapters/usb_snapshot.c"
    LDFRAGMENTS "usb_dwc.lf"
    INCLUDE_DIRS "."
    REQUIRES esp_driver_gpio esp_hid nvs_flash usb usb_host_hid
)

target_link_libraries(${COMPONENT_LIB} INTERFACE
    "-Wl,--wrap=usb_dwc_hal_chan_activate"
    "-Wl,--wrap=usb_dwc_hal_chan_decode_intr"
    "-Wl,--undefined=__wrap_usb_dwc_hal_chan_activate"
    "-Wl,--undefined=__wrap_usb_dwc_hal_chan_decode_intr"
)
