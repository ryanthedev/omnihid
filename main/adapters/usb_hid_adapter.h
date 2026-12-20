/*
 * usb_hid_adapter.h -- USB Host HID input adapter.
 *
 * Wraps the USB Host HID class driver. On keyboard connect, opens the device,
 * sets boot protocol, and starts receiving input reports. Each report is
 * converted to hid_keyboard_report_t and forwarded to the bridge by calling
 * hid_bridge_on_keyboard() directly from the HID background task context.
 *
 * Usage:
 *   usb_hid_adapter_init();
 *   // Three FreeRTOS tasks run independently after this returns:
 *   //   - usb_lib_task:       handles USB host library events
 *   //   - HID background:     created internally by hid_host_install()
 *   //   - usb_event_task:     dispatches device connect events
 *
 * Constraints:
 *   - Boot protocol only (simpler, universally supported).
 *   - Direct OTG connection (no hub). Hub support requires ESP-IDF 5.4+.
 *   - Serial monitoring via UART/CH343P only -- USB Host takes over the native
 *     USB PHY and the USB-CDC serial port is unavailable while active.
 *   - Disconnect is handled gracefully: device is closed and the adapter
 *     remains ready for the next connect event (no crash, no restart).
 */
#ifndef USB_HID_ADAPTER_H
#define USB_HID_ADAPTER_H

/*
 * Initialize the USB Host HID adapter.
 *
 * Installs the USB Host library and HID class driver in background tasks.
 * After this returns, the adapter listens for device connections independently.
 * Keyboard reports are forwarded to the bridge automatically on each connect.
 *
 * Fatal errors (USB Host install failure) abort via assert -- boot cannot
 * continue without USB Host for this device.
 */
void usb_hid_adapter_init(void);

void usb_hid_adapter_trigger_diag_recover(void);

#endif /* USB_HID_ADAPTER_H */
