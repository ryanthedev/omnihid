# Cyboard scroll compatibility

## Code and host evidence

The mouse input notification grows from four to five bytes. Buttons, X, Y
and Wheel keep their original offsets. The fifth byte is signed, relative
Consumer AC Pan in the same physical collection and report ID 2.

A host run of ESP-IDF v5.5.7’s `esp_hid_parse_report_map` on the old and
new maps produced the same six entries in order. Only the report-mode
mouse input changed length. Boot mouse input stayed at three bytes.
Keyboard input and LED output stayed at eight and one byte respectively
in both modes. The map grew from 119 to 128 bytes within NimBLE’s
512-byte report-map buffer.

In the SDK’s `components/esp_hid/src/nimble_hidd.c`, the HID service
uses the report IDs, types and presence of boot reports to register its
attributes. Those inputs are unchanged. The GATT layout and report
references remain the same, including keyboard input (1, input) and
mouse input (2, input). Numeric handles are assigned at registration.
We expect the same handles for the same stack configuration and service
order. Actual handle values still need device verification.

The firmware configuration has `CONFIG_BT_NIMBLE_GATT_CACHING` off.
This does not control a computer’s HID descriptor cache. Slot MAC
derivation, saved bonds, PnP ID, device version and the existing one-time
migration are unchanged. This change adds no bond clearing.

## Host cache risk

A bonded host may reconnect and encrypt successfully while using an older
map. It might ignore the fifth byte or discard the whole notification,
including pointer and buttons. No host-specific behavior has been verified.
Stop rollout and record the OS, target, reconnect status and affected
inputs if a previously working bond fails. Preserve that evidence before
changing pairings. Forgetting the device and re-pairing may be needed on
each affected computer. The README explains how the owner can also
[forget a target on the board](../README.md#forgetting-a-target-re-pairing-a-computer)
if required. That operation clears the target and reboots the device.

## Owner checks on hardware, all unverified

- [ ] For every already-bonded computer, record host and OS, verify reconnect
      with the existing bond and check keyboard input before any re-pair.
- [ ] Compare GATT handles and report references to the previous build and
      confirm the host reads the 40-bit report-mode mouse input.
- [ ] Check right and left direction and diagonal feel in a scrollable view.
- [ ] Compare vertical feel and pointer speed and precision to the previous build.
- [ ] Click, drag while panning, then release. Check for stuck buttons.
- [ ] Switch targets during a scroll, switch back and reconnect. Check for
      stale movement and keyboard or mouse input loss.
- [ ] Repeat the checks on each host after any owner-selected re-pair.
