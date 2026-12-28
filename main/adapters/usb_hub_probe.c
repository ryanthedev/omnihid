/*
 * usb_hub_probe.c -- see usb_hub_probe.h.
 */
#include "adapters/usb_hub_probe.h"

#include <stddef.h>
#include <string.h>
#include "esp_err.h"
#include "esp_log.h"
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"
#include "usb/usb_host.h"

static const char *TAG = "usb_hub_probe";

#define USB_HUB_PROBE_TIMEOUT_MS         200u
#define USB_HUB_PROBE_POST_OFF_WAIT_MS   250u
#define USB_HUB_PROBE_XFER_BUF_SIZE      64u
#define USB_HUB_PROBE_POLL_MAX_ITERS     8u

static usb_host_client_handle_t s_client;
static usb_transfer_t *s_xfer;
static usb_device_handle_t s_dev;
static bool s_inflight;

static void hub_client_event_cb(const usb_host_client_event_msg_t *msg, void *arg)
{
    (void)msg;
    (void)arg;
    /* Servicing NEW_DEV keeps the diagnostic client queue from overflowing.
     * We intentionally do not depend on hub DEV_GONE (usb_host can swallow it);
     * hub device lifetime is governed strictly by s_inflight. */
}

static void hub_xfer_done_cb(usb_transfer_t *transfer)
{
    (void)transfer;
    s_inflight = false;
}

static void hub_close_if_idle(void)
{
    if (!s_inflight && s_dev != NULL && s_client != NULL) {
        esp_err_t err = usb_host_device_close(s_client, s_dev);
        if (err != ESP_OK) {
            ESP_LOGW(TAG, "hub device close failed: %s", esp_err_to_name(err));
        }
        s_dev = NULL;
    }
}

void usb_hub_probe_init(void)
{
    if (s_client != NULL) {
        return;
    }
    esp_err_t err = usb_host_transfer_alloc(USB_HUB_PROBE_XFER_BUF_SIZE, 0, &s_xfer);
    if (err != ESP_OK) {
        ESP_LOGW(TAG, "hub probe transfer alloc failed: %s", esp_err_to_name(err));
        s_xfer = NULL;
        return;
    }
    const usb_host_client_config_t cfg = {
        .is_synchronous = false,
        .max_num_event_msg = 16,
        .async = {
            .client_event_callback = hub_client_event_cb,
            .callback_arg = NULL,
        },
    };
    err = usb_host_client_register(&cfg, &s_client);
    if (err != ESP_OK) {
        ESP_LOGW(TAG, "hub probe client register failed: %s", esp_err_to_name(err));
        usb_host_transfer_free(s_xfer);
        s_xfer = NULL;
        s_client = NULL;
    }
}

void usb_hub_probe_poll(void)
{
    if (s_client == NULL) {
        return;
    }
    for (unsigned i = 0; i < USB_HUB_PROBE_POLL_MAX_ITERS; i++) {
        esp_err_t err = usb_host_client_handle_events(s_client, 0);
        if (err != ESP_OK) {
            break;
        }
    }
    hub_close_if_idle();
}

bool usb_hub_probe_is_inflight(void)
{
    return s_inflight;
}

usb_hub_probe_result_t usb_hub_probe_run(void)
{
    if (s_client == NULL || s_xfer == NULL) {
        ESP_LOGW(TAG, "USB_FREEZE hub_probe=unavail reason=client_uninit");
        return USB_HUB_PROBE_UNAVAIL;
    }

    usb_hub_probe_poll();
    if (s_inflight) {
        ESP_LOGW(TAG, "USB_FREEZE hub_probe=unavail reason=prev_inflight");
        return USB_HUB_PROBE_TIMEOUT;
    }

    uint8_t addrs[8];
    int num_addrs = 0;
    esp_err_t err = usb_host_device_addr_list_fill(sizeof(addrs), addrs, &num_addrs);
    if (err != ESP_OK || num_addrs <= 0) {
        ESP_LOGW(TAG, "USB_FREEZE hub_probe=unavail reason=no_devices");
        return USB_HUB_PROBE_UNAVAIL;
    }

    uint8_t hub_addr = 0;
    for (int i = 0; i < num_addrs; i++) {
        usb_device_handle_t dev = NULL;
        if (usb_host_device_open(s_client, addrs[i], &dev) != ESP_OK || dev == NULL) {
            continue;
        }
        const usb_device_desc_t *desc = NULL;
        if (usb_host_get_device_descriptor(dev, &desc) == ESP_OK &&
            desc != NULL && desc->bDeviceClass == USB_CLASS_HUB) {
            s_dev = dev;
            hub_addr = addrs[i];
            break;
        }
        usb_host_device_close(s_client, dev);
    }

    if (s_dev == NULL) {
        ESP_LOGW(TAG, "USB_FREEZE hub_probe=unavail reason=no_hub");
        return USB_HUB_PROBE_UNAVAIL;
    }

    usb_setup_packet_t *setup = (usb_setup_packet_t *)s_xfer->data_buffer;
    setup->bmRequestType = USB_BM_REQUEST_TYPE_DIR_IN |
                           USB_BM_REQUEST_TYPE_TYPE_STANDARD |
                           USB_BM_REQUEST_TYPE_RECIP_DEVICE;
    setup->bRequest = USB_B_REQUEST_GET_STATUS;
    setup->wValue = 0;
    setup->wIndex = 0;
    setup->wLength = 2;

    s_xfer->device_handle = s_dev;
    s_xfer->bEndpointAddress = 0;
    s_xfer->num_bytes = USB_SETUP_PACKET_SIZE + 2;
    s_xfer->timeout_ms = USB_HUB_PROBE_TIMEOUT_MS;
    s_xfer->callback = hub_xfer_done_cb;
    s_xfer->context = NULL;

    s_inflight = true;
    err = usb_host_transfer_submit_control(s_client, s_xfer);
    if (err != ESP_OK) {
        s_inflight = false;
        hub_close_if_idle();
        ESP_LOGW(TAG, "USB_FREEZE hub_probe=err addr=%u submit=%s",
                 (unsigned)hub_addr, esp_err_to_name(err));
        return USB_HUB_PROBE_ERROR;
    }

    const TickType_t start = xTaskGetTickCount();
    const TickType_t limit = pdMS_TO_TICKS(USB_HUB_PROBE_TIMEOUT_MS);
    while (s_inflight) {
        TickType_t elapsed = xTaskGetTickCount() - start;
        if (elapsed >= limit) {
            break;
        }
        esp_err_t herr = usb_host_client_handle_events(s_client, limit - elapsed);
        if (herr != ESP_OK && herr != ESP_ERR_TIMEOUT) {
            break;
        }
    }

    if (s_inflight) {
        /* Never close s_dev or free s_xfer while the URB is in flight. */
        ESP_LOGW(TAG, "USB_FREEZE hub_probe=timeout addr=%u", (unsigned)hub_addr);
        return USB_HUB_PROBE_TIMEOUT;
    }

    if (s_xfer->status == USB_TRANSFER_STATUS_COMPLETED &&
        s_xfer->actual_num_bytes >= USB_SETUP_PACKET_SIZE + 2) {
        uint8_t s0 = s_xfer->data_buffer[USB_SETUP_PACKET_SIZE];
        uint8_t s1 = s_xfer->data_buffer[USB_SETUP_PACKET_SIZE + 1];
        hub_close_if_idle();
        ESP_LOGW(TAG, "USB_FREEZE hub_probe=ok addr=%u status=%02x %02x",
                 (unsigned)hub_addr, (unsigned)s0, (unsigned)s1);
        return USB_HUB_PROBE_OK;
    }

    int status = (int)s_xfer->status;
    int actual = s_xfer->actual_num_bytes;
    hub_close_if_idle();
    ESP_LOGW(TAG, "USB_FREEZE hub_probe=err addr=%u status=%d bytes=%d",
             (unsigned)hub_addr, status, actual);
    return USB_HUB_PROBE_ERROR;
}

void usb_hub_probe_after_power_off(void)
{
    if (s_client == NULL || !s_inflight) {
        hub_close_if_idle();
        return;
    }

    const TickType_t start = xTaskGetTickCount();
    const TickType_t limit = pdMS_TO_TICKS(USB_HUB_PROBE_POST_OFF_WAIT_MS);
    while (s_inflight) {
        TickType_t elapsed = xTaskGetTickCount() - start;
        if (elapsed >= limit) {
            break;
        }
        esp_err_t herr = usb_host_client_handle_events(s_client, limit - elapsed);
        if (herr != ESP_OK && herr != ESP_ERR_TIMEOUT) {
            break;
        }
    }

    if (!s_inflight) {
        hub_close_if_idle();
    } else {
        /* Still pending: retain ownership for deferred cleanup so power-on is
         * never delayed. */
        ESP_LOGW(TAG, "USB_FREEZE hub_probe=deferred_cleanup");
    }
}
