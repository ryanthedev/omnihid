/* Mock usb/usb_helpers.h for host-side testing. */
#ifndef MOCK_USB_HELPERS_H
#define MOCK_USB_HELPERS_H

#include "usb/usb_host.h"

#define USB_BM_ATTRIBUTES_XFERTYPE_MASK 0x03
#define USB_BM_ATTRIBUTES_XFER_INT      0x03
#define USB_EP_DESC_GET_XFERTYPE(d)     ((d)->bmAttributes & USB_BM_ATTRIBUTES_XFERTYPE_MASK)

const usb_intf_desc_t *usb_parse_interface_descriptor(const usb_config_desc_t *config_desc,
                                                      uint8_t bInterfaceNumber,
                                                      uint8_t bAlternateSetting,
                                                      int *offset);

#endif /* MOCK_USB_HELPERS_H */
