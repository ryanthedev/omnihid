#include "adapters/vial_rgb_adapter.h"
#include "core/vial_rgb.h"

#include <stdatomic.h>
#include "esp_log.h"
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"
#include "usb/usb_host.h"
#include "usb/usb_helpers.h"

static const char *TAG = "vial_rgb";

/* Latest request wins. Discovery can race task startup, so publish the
 * request before checking whether the client is available to wake. */
static _Atomic(usb_host_client_handle_t) s_client;
static atomic_uint s_attach;
static atomic_int s_slot = -1;
static atomic_bool s_attached;

/* Exclusively owned by vial_rgb_task, including both USB callbacks. */
static usb_device_handle_t s_dev;
static usb_transfer_t *s_transfer;
static uint8_t s_iface, s_out, s_in;
static bool s_busy, s_claimed, s_saved;
static vial_rgb_state_t s_baseline;

static bool checked(const char *op, esp_err_t err)
{
    if (err == ESP_OK) return true;
    ESP_LOGW(TAG, "%s: %s", op, esp_err_to_name(err));
    return false;
}

static void wake_client(void)
{
    usb_host_client_handle_t client = s_client;
    if (client) checked("wake", usb_host_client_unblock(client));
}

void vial_rgb_adapter_attach(uint8_t dev_addr, uint8_t iface_num)
{
    s_attach = (dev_addr << 8) | iface_num;
    wake_client();
}

void vial_rgb_adapter_flash_slot(uint8_t slot)
{
    if (!s_attached) {
        ESP_LOGI(TAG, "slot %u flash skipped: no Vial keyboard", slot);
        return;
    }
    s_slot = slot;
    wake_client();
}

static void client_event(const usb_host_client_event_msg_t *msg, void *arg)
{
    (void)arg;
    if (msg->event == USB_HOST_CLIENT_EVENT_DEV_GONE && msg->dev_gone.dev_hdl == s_dev) {
        s_attached = false;
        s_slot = -1;
        s_saved = false;
    }
}

static void transfer_done(usb_transfer_t *transfer)
{
    (void)transfer;
    s_busy = false;
}

static void pump(TickType_t ticks)
{
    esp_err_t err = usb_host_client_handle_events(s_client, ticks);
    if (err != ESP_ERR_TIMEOUT) checked("events", err);
}

static bool find_endpoints(void)
{
    const usb_config_desc_t *cfg;
    if (!checked("config", usb_host_get_active_config_descriptor(s_dev, &cfg))) return false;
    int offset = 0;
    const usb_intf_desc_t *iface = usb_parse_interface_descriptor(cfg, s_iface, 0, &offset);
    if (!iface || iface->bNumEndpoints != 2 || iface->bInterfaceClass != USB_CLASS_HID) {
        return false;
    }
    s_in = s_out = 0;
    for (int i = 0; i < iface->bNumEndpoints; i++) {
        int pos = offset;
        const usb_ep_desc_t *ep = usb_parse_endpoint_descriptor_by_index(
            iface, i, cfg->wTotalLength, &pos);
        if (!ep || USB_EP_DESC_GET_XFERTYPE(ep) != USB_BM_ATTRIBUTES_XFER_INT ||
            USB_EP_DESC_GET_MPS(ep) != VIAL_RGB_PACKET_SIZE) return false;
        if (USB_EP_DESC_GET_EP_DIR(ep)) s_in = ep->bEndpointAddress;
        else s_out = ep->bEndpointAddress;
    }
    return s_in && s_out;
}

static void attach(uint8_t addr, uint8_t iface)
{
    if (!checked("open", usb_host_device_open(s_client, addr, &s_dev))) return;
    s_iface = iface;
    if (!find_endpoints()) {
        ESP_LOGW(TAG, "invalid Raw HID endpoints addr=%u iface=%u", addr, iface);
        return;
    }
    s_attached = true;
    ESP_LOGI(TAG, "attached addr=%u iface=%u ep_out=0x%02x ep_in=0x%02x",
             addr, iface, s_out, s_in);
}

/* IDF doesn't implement transfer timeouts. Keep dispatching DEV_GONE even
 * during cancellation. Only the completion callback returns buffer ownership. */
static bool transfer(uint8_t ep, unsigned timeout_ms)
{
    if (!s_attached) return false;
    usb_transfer_t *t = s_transfer;
    t->device_handle = s_dev;
    t->bEndpointAddress = ep;
    t->num_bytes = VIAL_RGB_PACKET_SIZE;
    t->callback = transfer_done;
    if (!checked("submit", usb_host_transfer_submit(t))) return false;
    s_busy = true;
    TickType_t start = xTaskGetTickCount();
    TickType_t limit = pdMS_TO_TICKS(timeout_ms);
    while (s_busy && s_attached) {
        TickType_t elapsed = xTaskGetTickCount() - start;
        if (elapsed >= limit) break;
        pump(limit - elapsed);
    }
    if (s_busy) {
        if (s_attached) ESP_LOGW(TAG, "timeout ep=0x%02x", ep);
        do {
            checked("halt", usb_host_endpoint_halt(s_dev, ep));
            checked("flush", usb_host_endpoint_flush(s_dev, ep));
            pump(pdMS_TO_TICKS(50));
        } while (s_busy);
        if (s_attached) checked("clear", usb_host_endpoint_clear(s_dev, ep));
        return false;
    }
    if (!s_attached) return false;
    if (t->status != USB_TRANSFER_STATUS_COMPLETED || t->actual_num_bytes != VIAL_RGB_PACKET_SIZE) {
        ESP_LOGW(TAG, "ep=0x%02x status=%d bytes=%d", ep, t->status, t->actual_num_bytes);
        if (t->status != USB_TRANSFER_STATUS_COMPLETED) {
            checked("clear", usb_host_endpoint_clear(s_dev, ep));
        }
        return false;
    }
    return true;
}

static bool set_mode(const vial_rgb_state_t *state, TickType_t *sent_at)
{
    vial_rgb_build_set_mode(s_transfer->data_buffer, state);
    if (!transfer(s_out, 250)) return false;
    if (sent_at) *sent_at = xTaskGetTickCount();
    /* Some keyboards don't echo SET. OUT completion determines success. */
    transfer(s_in, 40);
    return s_attached;
}

static bool flash(int slot)
{
    /* IDF allocates both DWC2 channels at claim time. Release between
     * flashes so no channel is reserved while the keyboard is idle. */
    if (!checked("claim", usb_host_interface_claim(s_client, s_dev, s_iface, 0))) return false;
    s_claimed = true;
    if (!s_saved) {
        vial_rgb_build_get_mode(s_transfer->data_buffer);
        if (!transfer(s_out, 250) || !transfer(s_in, 250)) return false;
        if (!vial_rgb_parse_get_mode(s_transfer->data_buffer, &s_baseline)) {
            ESP_LOGW(TAG, "invalid GET_MODE reply");
            return false;
        }
        s_saved = true;
    }

    bool shown;
    do {
        vial_rgb_state_t color = vial_rgb_slot_flash_state(slot);
        TickType_t start;
        shown = set_mode(&color, &start);
        if (!shown) break;
        while (s_attached && s_slot < 0) {
            TickType_t elapsed = xTaskGetTickCount() - start;
            if (elapsed >= pdMS_TO_TICKS(220)) break;
            pump(pdMS_TO_TICKS(220) - elapsed);
        }
        slot = atomic_exchange(&s_slot, -1);
    } while (slot >= 0 && s_attached);

    /* Retain the original state across a failed restore until success or unplug. */
    for (int attempt = 0; attempt < 2 && s_attached; attempt++) {
        if (set_mode(&s_baseline, NULL)) {
            s_saved = false;
            return shown;
        }
    }
    if (s_attached) ESP_LOGW(TAG, "baseline restore failed");
    return false;
}

static void vial_rgb_task(void *arg)
{
    (void)arg;
    const usb_host_client_config_t cfg = {
        .is_synchronous = false,
        .max_num_event_msg = 8,
        .async.client_event_callback = client_event,
    };
    usb_host_client_handle_t client;
    if (!checked("allocate", usb_host_transfer_alloc(VIAL_RGB_PACKET_SIZE, 0, &s_transfer))) {
        vTaskDelete(NULL);
        return;
    }
    if (!checked("register", usb_host_client_register(&cfg, &client))) {
        usb_host_transfer_free(s_transfer);
        vTaskDelete(NULL);
        return;
    }
    s_client = client;
    for (;;) {
        if (s_claimed) {
            if (!checked("release", usb_host_interface_release(client, s_dev, s_iface))) {
                pump(pdMS_TO_TICKS(50));
                continue;
            }
            s_claimed = false;
        }
        if (s_dev && !s_attached) {
            if (!checked("close", usb_host_device_close(client, s_dev))) {
                pump(pdMS_TO_TICKS(50));
                continue;
            }
            s_dev = NULL;
        }
        unsigned request = atomic_exchange(&s_attach, 0);
        if (request && !s_dev) {
            attach(request >> 8, request & 0xff);
            continue;
        }
        int slot = atomic_exchange(&s_slot, -1);
        if (slot >= 0) {
            bool done = s_attached && flash(slot);
            ESP_LOGI(TAG, "flash %s", done ? "complete" : "skipped or interrupted");
            continue;
        }
        pump(portMAX_DELAY);
    }
}

void vial_rgb_adapter_init(void)
{
    if (xTaskCreatePinnedToCore(vial_rgb_task, "vial_rgb", 4096, NULL, 3, NULL, 0) != pdPASS) {
        ESP_LOGW(TAG, "cannot start RGB task");
    }
}
