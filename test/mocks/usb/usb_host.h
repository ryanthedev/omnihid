/* Mock usb/usb_host.h for host-side testing: the part of the USB Host Library
 * that the vendored HID driver (components/usb_host_hid) needs to compile.
 * Values and layouts follow ESP-IDF; the test defines the functions it uses. */
#ifndef MOCK_USB_HOST_H
#define MOCK_USB_HOST_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include "esp_err.h"
#include "freertos/FreeRTOS.h"

typedef struct mock_usb_device *usb_device_handle_t;
typedef struct mock_usb_client *usb_host_client_handle_t;

/* ---- Descriptors ---- */
#define USB_CLASS_HID                          0x03
#define USB_CLASS_HUB                          0x09
#define USB_STANDARD_DESC_SIZE                 2
#define USB_B_DESCRIPTOR_TYPE_INTERFACE        0x04
#define USB_B_REQUEST_GET_STATUS               0x00
#define USB_B_REQUEST_GET_DESCRIPTOR           0x06
#define USB_BM_ATTRIBUTES_WAKEUP               (1 << 5)
#define USB_B_ENDPOINT_ADDRESS_EP_DIR_MASK     0x80
#define USB_B_ENDPOINT_ADDRESS_EP_NUM_MASK     0x0f

typedef struct {
    uint8_t bLength;
    uint8_t bDescriptorType;
} usb_standard_desc_t;

typedef struct {
    uint8_t  bLength;
    uint8_t  bDescriptorType;
    uint8_t  bDeviceClass;
    uint8_t  bMaxPacketSize0;
    uint16_t idVendor;
    uint16_t idProduct;
} usb_device_desc_t;

typedef struct {
    uint8_t  bLength;
    uint8_t  bDescriptorType;
    uint16_t wTotalLength;
    uint8_t  bNumInterfaces;
    uint8_t  bmAttributes;
} usb_config_desc_t;

typedef struct {
    uint8_t bLength;
    uint8_t bDescriptorType;
    uint8_t bInterfaceNumber;
    uint8_t bAlternateSetting;
    uint8_t bNumEndpoints;
    uint8_t bInterfaceClass;
    uint8_t bInterfaceSubClass;
    uint8_t bInterfaceProtocol;
} usb_intf_desc_t;

typedef struct {
    uint8_t  bLength;
    uint8_t  bDescriptorType;
    uint8_t  bEndpointAddress;
    uint8_t  bmAttributes;
    uint16_t wMaxPacketSize;
} usb_ep_desc_t;

typedef struct {
    uint8_t  bLength;
    uint8_t  bDescriptorType;
    uint16_t wData[1];
} usb_str_desc_t;

#define USB_EP_DESC_GET_EP_DIR(d) (((d)->bEndpointAddress & USB_B_ENDPOINT_ADDRESS_EP_DIR_MASK) != 0)
#define USB_EP_DESC_GET_MPS(d)    ((d)->wMaxPacketSize & 0x7ff)

typedef struct {
    uint8_t dev_addr;
    const usb_str_desc_t *str_desc_manufacturer;
    const usb_str_desc_t *str_desc_product;
    const usb_str_desc_t *str_desc_serial_num;
} usb_device_info_t;

/* ---- Control requests ---- */
typedef struct __attribute__((packed)) {
    uint8_t  bmRequestType;
    uint8_t  bRequest;
    uint16_t wValue;
    uint16_t wIndex;
    uint16_t wLength;
} usb_setup_packet_t;

#define USB_SETUP_PACKET_SIZE               8
#define USB_BM_REQUEST_TYPE_DIR_OUT         (0 << 7)
#define USB_BM_REQUEST_TYPE_DIR_IN          (1 << 7)
#define USB_BM_REQUEST_TYPE_TYPE_STANDARD   (0 << 5)
#define USB_BM_REQUEST_TYPE_TYPE_CLASS      (1 << 5)
#define USB_BM_REQUEST_TYPE_RECIP_DEVICE    (0 << 0)
#define USB_BM_REQUEST_TYPE_RECIP_INTERFACE (1 << 0)

/* ---- Transfers ---- */
typedef enum {
    USB_TRANSFER_STATUS_COMPLETED,
    USB_TRANSFER_STATUS_ERROR,
    USB_TRANSFER_STATUS_TIMED_OUT,
    USB_TRANSFER_STATUS_CANCELED,
    USB_TRANSFER_STATUS_STALL,
    USB_TRANSFER_STATUS_OVERFLOW,
    USB_TRANSFER_STATUS_SKIPPED,
    USB_TRANSFER_STATUS_NO_DEVICE,
} usb_transfer_status_t;

typedef struct usb_transfer_s usb_transfer_t;
typedef void (*usb_transfer_cb_t)(usb_transfer_t *transfer);

struct usb_transfer_s {
    uint8_t *data_buffer;       /* const in ESP-IDF, where the library fills it */
    size_t   data_buffer_size;
    int      num_bytes;
    int      actual_num_bytes;
    uint32_t flags;
    usb_device_handle_t device_handle;
    uint8_t  bEndpointAddress;
    usb_transfer_status_t status;
    uint32_t timeout_ms;
    usb_transfer_cb_t callback;
    void    *context;
};

/* ---- Client events ---- */
typedef enum {
    USB_HOST_CLIENT_EVENT_NEW_DEV,
    USB_HOST_CLIENT_EVENT_DEV_GONE,
} usb_host_client_event_t;

typedef struct {
    usb_host_client_event_t event;
    union {
        struct { uint8_t address; } new_dev;
        struct { usb_device_handle_t dev_hdl; } dev_gone;
    };
} usb_host_client_event_msg_t;

typedef void (*usb_host_client_event_cb_t)(const usb_host_client_event_msg_t *msg, void *arg);

typedef struct {
    bool is_synchronous;
    int  max_num_event_msg;
    struct {
        usb_host_client_event_cb_t client_event_callback;
        void *callback_arg;
    } async;
} usb_host_client_config_t;

/* ---- Functions ---- */
esp_err_t usb_host_client_register(const usb_host_client_config_t *config,
                                   usb_host_client_handle_t *client);
esp_err_t usb_host_client_deregister(usb_host_client_handle_t client);
esp_err_t usb_host_client_handle_events(usb_host_client_handle_t client, TickType_t ticks);
esp_err_t usb_host_client_unblock(usb_host_client_handle_t client);
esp_err_t usb_host_device_open(usb_host_client_handle_t client, uint8_t addr,
                               usb_device_handle_t *dev);
esp_err_t usb_host_device_close(usb_host_client_handle_t client, usb_device_handle_t dev);
esp_err_t usb_host_device_addr_list_fill(int list_len, uint8_t *dev_addr_list, int *num_dev_ret);

typedef struct {
    bool skip_phy_setup;
    int  intr_flags;
} usb_host_config_t;

typedef struct {
    int num_devices;
} usb_host_lib_info_t;

#define ESP_INTR_FLAG_LEVEL1 0
#define USB_HOST_LIB_EVENT_FLAGS_NO_CLIENTS (1u << 0)

esp_err_t usb_host_install(const usb_host_config_t *config);
esp_err_t usb_host_uninstall(void);
esp_err_t usb_host_lib_handle_events(TickType_t timeout_ticks, uint32_t *event_flags_ret);
esp_err_t usb_host_device_free_all(void);
esp_err_t usb_host_lib_info(usb_host_lib_info_t *info_ret);
esp_err_t usb_host_lib_set_root_port_power(bool enable);
esp_err_t usb_host_device_info(usb_device_handle_t dev, usb_device_info_t *info);
esp_err_t usb_host_get_device_descriptor(usb_device_handle_t dev, const usb_device_desc_t **desc);
esp_err_t usb_host_get_active_config_descriptor(usb_device_handle_t dev,
                                                const usb_config_desc_t **desc);
esp_err_t usb_host_interface_claim(usb_host_client_handle_t client, usb_device_handle_t dev,
                                   uint8_t iface, uint8_t alt);
esp_err_t usb_host_interface_release(usb_host_client_handle_t client, usb_device_handle_t dev,
                                     uint8_t iface);
esp_err_t usb_host_endpoint_halt(usb_device_handle_t dev, uint8_t ep);
esp_err_t usb_host_endpoint_flush(usb_device_handle_t dev, uint8_t ep);
esp_err_t usb_host_endpoint_clear(usb_device_handle_t dev, uint8_t ep);
esp_err_t usb_host_transfer_alloc(size_t size, int isoc_packets, usb_transfer_t **transfer);
esp_err_t usb_host_transfer_free(usb_transfer_t *transfer);
esp_err_t usb_host_transfer_submit(usb_transfer_t *transfer);
esp_err_t usb_host_transfer_submit_control(usb_host_client_handle_t client,
                                           usb_transfer_t *transfer);

const usb_standard_desc_t *usb_parse_next_descriptor_of_type(const usb_standard_desc_t *desc,
                                                             uint16_t total, uint8_t type,
                                                             int *offset);
const usb_ep_desc_t *usb_parse_endpoint_descriptor_by_index(const usb_intf_desc_t *iface,
                                                            int index, uint16_t total,
                                                            int *offset);

static inline size_t usb_round_up_to_mps(size_t bytes, uint16_t mps)
{
    return mps ? (bytes + mps - 1) / mps * mps : 0;
}

#endif /* MOCK_USB_HOST_H */
