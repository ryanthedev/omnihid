> **OmniHID copy.** This is `espressif/usb_host_hid` 1.3.0 from the ESP Component
> Registry (esp-usb commit `6a0c2f11f0509d7fda8647d138ce6b96fcc0a691`, Apache-2.0,
> see `LICENSE`), without `test_app`, `host_test` and `CHECKSUMS.json`. It takes the
> place of the registry version because it is a component of this project. We changed
> `hid_host.c` and `include/usb/hid_host.h`:
>
> - A control transfer tracks in-flight ownership per device: ownership is reserved
>   before submission, rolled back if submission is rejected, and released only in
>   `ctrl_xfer_done()`. While `usb_host` owns `ctrl_xfer` (including after a caller
>   timeout), new control requests return `ESP_ERR_NOT_FINISHED` immediately before
>   modifying SETUP, payload, metadata, or buffer allocation. Completion signaling
>   is sequenced so a late callback cannot satisfy a subsequent request.
> - A control transfer checks the status afterwards: a STALL is
>   `ESP_ERR_INVALID_RESPONSE`, any other failure `ESP_FAIL`. Both used to look like
>   success with 0 bytes.
> - A reply shorter than the setup packet is `ESP_ERR_INVALID_SIZE`, never a copy with
>   a negative length. `hid_class_request_get_protocol()` also returns it for an empty
>   reply.
> - New: `hid_class_request_get_protocol_timeout()`, with a timeout in ms.
> - `in_xfer_done()` checks `usb_host_transfer_submit(in_xfer)` on live interfaces;
>   resubmission failure logs the error and emits `HID_HOST_INTERFACE_EVENT_TRANSFER_ERROR`
>   so the caller's recovery policy can restart the interface.
>
> `test/test_hid_host_ctrl.c` in this repository tests these changes.

# USB Host HID (Human Interface Device) Driver

[![Component Registry](https://components.espressif.com/components/espressif/usb_host_hid/badge.svg)](https://components.espressif.com/components/espressif/usb_host_hid) ![maintenance-status](https://img.shields.io/badge/maintenance-passively--maintained-yellowgreen.svg) ![changelog](https://img.shields.io/badge/Keep_a_Changelog-blue?logo=keepachangelog&logoColor=E05735)

This directory contains an implementation of a USB HID Driver implemented on top of the [USB Host Library](https://components.espressif.com/components/espressif/usb).

HID driver allows access to HID devices.

## Usage

The following steps outline the typical API call pattern of the HID Class Driver:

1. Install the USB Host Library via 'usb_host_install()'

2. Install the HID driver via 'hid_host_install()'

3. The HID Host driver device callback provide the following events (via two callbacks):

   - HID_HOST_DRIVER_EVENT_CONNECTED
   - HID_HOST_INTERFACE_EVENT_INPUT_REPORT
   - HID_HOST_INTERFACE_EVENT_TRANSFER_ERROR
   - HID_HOST_INTERFACE_EVENT_DISCONNECTED

4. Specific HID device can be opened or closed with:

   - 'hid_host_device_open()'
   - 'hid_host_device_close()'

5. To enable / disable data receiving in case of event (keyboard key was pressed or mouse device was moved e.t.c) use:

   - 'hid_host_device_start()'
   - 'hid_host_device_stop()'

6. HID Class specific device requests:

   - 'hid_host_interface_get_report_descriptor()'
   - 'hid_class_request_get_report()'
   - 'hid_class_request_get_idle()'
   - 'hid_class_request_get_protocol()'
   - 'hid_class_request_set_report()'
   - 'hid_class_request_set_idle()'
   - 'hid_class_request_set_protocol()'

7. When HID device event occurs the driver call an interface callback with events:

   - HID_HOST_INTERFACE_EVENT_INPUT_REPORT
   - HID_HOST_INTERFACE_EVENT_TRANSFER_ERROR
   - HID_HOST_INTERFACE_EVENT_DISCONNECTED

8. The HID driver can be uninstalled via 'hid_host_uninstall()'

## Known issues

- Empty

## Examples

- For an example, refer to [hid_host_example](https://github.com/espressif/esp-idf/tree/master/examples/peripherals/usb/host/hid)

## Supported Devices

- HID Driver support any HID compatible device with a USB bIterfaceClass 0x03 (Human Interface Device).
- There are two options to handle HID device input data: either in RAW format or via special event handlers (which are available only for HID Devices which support Boot Protocol).
