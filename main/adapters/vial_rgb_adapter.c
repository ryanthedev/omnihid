#include "adapters/vial_rgb_adapter.h"
#include "core/vial_rgb.h"

#include <stdatomic.h>
#include <string.h>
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
static uint8_t s_cancel_ep, s_restore_attempts;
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
    t->num_bytes = ep ? VIAL_RGB_PACKET_SIZE : sizeof(usb_setup_packet_t);
    t->callback = transfer_done;
    esp_err_t err = ep ? usb_host_transfer_submit(t) : usb_host_transfer_submit_control(s_client, t);
    if (!checked("submit", err)) return false;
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
        /* EP0 is shared and managed by USBH. Wait for its callback in the
         * task loop after releasing the interrupt pipes. */
        if (!ep) return false;
        for (int attempt = 0; attempt < 10 && s_busy; attempt++) {
            checked("halt", usb_host_endpoint_halt(s_dev, ep));
            checked("flush", usb_host_endpoint_flush(s_dev, ep));
            pump(pdMS_TO_TICKS(50));
        }
        if (s_busy) {
            s_cancel_ep = ep;
            ESP_LOGW(TAG, "cancellation pending ep=0x%02x", ep);
            return false;
        }
        if (s_attached) checked("clear", usb_host_endpoint_clear(s_dev, ep));
        return false;
    }
    if (!s_attached) return false;
    if (t->status != USB_TRANSFER_STATUS_COMPLETED || t->actual_num_bytes != t->num_bytes) {
        ESP_LOGW(TAG, "ep=0x%02x status=%d bytes=%d", ep, t->status, t->actual_num_bytes);
        if (ep && t->status != USB_TRANSFER_STATUS_COMPLETED) {
            checked("clear", usb_host_endpoint_clear(s_dev, ep));
        }
        return false;
    }
    return true;
}

/* Newly claimed HCD pipes start at DATA0. CLEAR_FEATURE(ENDPOINT_HALT)
 * synchronizes the keyboard even when the endpoint wasn't stalled. */
static bool reset_toggle(uint8_t ep)
{
    const usb_setup_packet_t setup = {
        .bmRequestType = USB_BM_REQUEST_TYPE_DIR_OUT | USB_BM_REQUEST_TYPE_TYPE_STANDARD |
                         USB_BM_REQUEST_TYPE_RECIP_ENDPOINT,
        .bRequest = USB_B_REQUEST_CLEAR_FEATURE,
        .wValue = 0,
        .wIndex = ep,
        .wLength = 0,
    };
    memcpy(s_transfer->data_buffer, &setup, sizeof setup);
    if (transfer(0, 250)) return true;
    ESP_LOGW(TAG, "toggle reset failed ep=0x%02x", ep);
    return false;
}

static bool set_mode(const vial_rgb_state_t *state, TickType_t *sent_at)
{
    vial_rgb_build_set_mode(s_transfer->data_buffer, state);
    if (!transfer(s_out, 250)) return false;
    if (sent_at) *sent_at = xTaskGetTickCount();
    /* Some keyboards don't echo SET. OUT completion determines success. */
    transfer(s_in, 80);
    return s_attached && !s_busy;
}

static bool show_phase(const vial_rgb_state_t *state, unsigned duration_ms)
{
    TickType_t start;
    if (!set_mode(state, &start)) return false;
    TickType_t duration = pdMS_TO_TICKS(duration_ms);
    while (s_attached && s_slot < 0) {
        TickType_t elapsed = xTaskGetTickCount() - start;
        if (elapsed >= duration) break;
        pump(duration - elapsed);
    }
    return s_attached;
}

static bool restore_baseline(void)
{
    /* Retain the original state across a failed restore until success or unplug. */
    while (s_attached && !s_busy && s_restore_attempts < 2) {
        s_restore_attempts++;
        if (set_mode(&s_baseline, NULL)) {
            s_saved = false;
            return true;
        }
    }
    if (s_attached && s_restore_attempts == 2) ESP_LOGW(TAG, "baseline restore failed");
    return false;
}

static bool flash(int slot)
{
    /* IDF allocates both DWC2 channels at claim time. Release between
     * flashes so no channel is reserved while the keyboard is idle. */
    if (!checked("claim", usb_host_interface_claim(s_client, s_dev, s_iface, 0))) return false;
    s_claimed = true;
    if (!reset_toggle(s_out) || !reset_toggle(s_in)) return false;
    if (!s_saved) {
        vial_rgb_build_get_mode(s_transfer->data_buffer);
        if (!transfer(s_out, 250) || !transfer(s_in, 250)) return false;
        if (!vial_rgb_parse_get_mode(s_transfer->data_buffer, &s_baseline)) {
            ESP_LOGW(TAG, "invalid GET_MODE reply");
            return false;
        }
        s_saved = true;
        ESP_LOGI(TAG, "baseline mode=%u speed=%u h=%u s=%u v=%u", s_baseline.mode,
                 s_baseline.speed, s_baseline.hue, s_baseline.sat, s_baseline.val);
    }

    s_restore_attempts = 0;
    const vial_rgb_state_t off = vial_rgb_off_state();
    bool shown;
    do {
        const vial_rgb_state_t color = vial_rgb_slot_flash_state(slot);
        shown = show_phase(&color, 150);
        if (shown && s_slot < 0) shown = show_phase(&off, 70);
        if (shown && s_slot < 0) shown = show_phase(&color, 150);
        if (!shown) break;
        slot = atomic_exchange(&s_slot, -1);
    } while (slot >= 0 && s_attached);

    return restore_baseline() && shown;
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
        /* Never reuse the buffer or tear down an in-flight interrupt pipe.
         * A late completion can still leave a temporary color to restore. */
        if (s_cancel_ep) {
            pump(portMAX_DELAY);
            if (s_busy) continue;
            uint8_t ep = s_cancel_ep;
            s_cancel_ep = 0;
            if (s_attached) {
                checked("clear", usb_host_endpoint_clear(s_dev, ep));
                if (s_saved && s_restore_attempts < 2) restore_baseline();
            }
            continue;
        }
        if (s_claimed) {
            if (!checked("release", usb_host_interface_release(client, s_dev, s_iface))) {
                pump(pdMS_TO_TICKS(50));
                continue;
            }
            s_claimed = false;
        }
        if (s_busy) {
            pump(portMAX_DELAY);
            continue;
        }
        if (s_dev && !s_attached) {
            if (!checked("close", usb_host_device_close(client, s_dev))) {
                pump(pdMS_TO_TICKS(50));
                continue;
            }
            s_dev = NULL;
        }
        if (!s_dev) {
            unsigned request = atomic_exchange(&s_attach, 0);
            if (request) {
                attach(request >> 8, request & 0xff);
                continue;
            }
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
