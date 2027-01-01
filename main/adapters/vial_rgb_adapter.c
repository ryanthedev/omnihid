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

/* Exclusively owned by vial_rgb_task, including both USB callbacks.
 * Separate OUT and IN transfers keep an unacknowledged IN drain armed without
 * blocking on usb_host_endpoint_halt() or mutating an in-flight transfer. */
static usb_device_handle_t s_dev;
static usb_transfer_t *s_out_transfer;
static usb_transfer_t *s_in_transfer;
static uint8_t s_iface, s_out, s_in;
static bool s_out_busy, s_in_busy, s_claimed, s_saved;
static bool s_out_timed_out, s_in_needs_clear;
static uint8_t s_restore_attempts;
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

static void out_transfer_done(usb_transfer_t *transfer)
{
    (void)transfer;
    s_out_busy = false;
}

static void in_transfer_done(usb_transfer_t *transfer)
{
    s_in_busy = false;
    if (transfer->status != USB_TRANSFER_STATUS_COMPLETED &&
        transfer->status != USB_TRANSFER_STATUS_CANCELED &&
        transfer->status != USB_TRANSFER_STATUS_NO_DEVICE) {
        s_in_needs_clear = true;
    }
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
    /* Keep both pipes until DEV_GONE. Reclaiming starts the host at DATA0
     * while the RP2040 keyboard retains its previous data toggles. */
    if (!checked("claim", usb_host_interface_claim(s_client, s_dev, s_iface, 0))) return;
    s_claimed = true;
    s_attached = true;
    ESP_LOGI(TAG, "attached addr=%u iface=%u ep_out=0x%02x ep_in=0x%02x",
             addr, iface, s_out, s_in);
}

/* IDF doesn't implement transfer timeouts, and usb_host_endpoint_halt() can
 * block forever if DWC2 is wedged and never raises CHHLTD. On timeout, leave
 * the transfer owned by usb_host and keep pumping for late completion or
 * DEV_GONE without mutating, reusing, or freeing the transfer. */
static bool wait_transfer(const bool *busy, unsigned timeout_ms)
{
    TickType_t start = xTaskGetTickCount();
    TickType_t limit = pdMS_TO_TICKS(timeout_ms);
    while (*busy && s_attached) {
        TickType_t elapsed = xTaskGetTickCount() - start;
        if (elapsed >= limit) break;
        pump(limit - elapsed);
    }
    return !*busy;
}

static bool send_out(unsigned timeout_ms)
{
    if (!s_attached || s_out_busy) return false;
    usb_transfer_t *t = s_out_transfer;
    t->device_handle = s_dev;
    t->bEndpointAddress = s_out;
    t->num_bytes = VIAL_RGB_PACKET_SIZE;
    t->callback = out_transfer_done;
    s_out_busy = true;
    if (!checked("submit_out", usb_host_transfer_submit(t))) {
        s_out_busy = false;
        return false;
    }
    if (!wait_transfer(&s_out_busy, timeout_ms)) {
        s_out_timed_out = true;
        if (s_attached) ESP_LOGW(TAG, "timeout ep=0x%02x (waiting for late completion or disconnect)", s_out);
        return false;
    }
    if (!s_attached) return false;
    if (t->status != USB_TRANSFER_STATUS_COMPLETED || t->actual_num_bytes != t->num_bytes) {
        ESP_LOGW(TAG, "ep=0x%02x status=%d bytes=%d", s_out, t->status, t->actual_num_bytes);
        if (t->status != USB_TRANSFER_STATUS_COMPLETED) {
            checked("clear", usb_host_endpoint_clear(s_dev, s_out));
        }
        return false;
    }
    return true;
}

static bool arm_in(void)
{
    if (!s_attached) return false;
    if (s_in_busy) return true;
    if (s_in_needs_clear) {
        s_in_needs_clear = false;
        checked("clear", usb_host_endpoint_clear(s_dev, s_in));
    }
    usb_transfer_t *t = s_in_transfer;
    t->device_handle = s_dev;
    t->bEndpointAddress = s_in;
    t->num_bytes = VIAL_RGB_PACKET_SIZE;
    t->callback = in_transfer_done;
    s_in_busy = true;
    if (!checked("submit_in", usb_host_transfer_submit(t))) {
        s_in_busy = false;
        return false;
    }
    return true;
}

static bool recv_in(unsigned timeout_ms, bool required)
{
    if (!arm_in()) return false;
    if (!wait_transfer(&s_in_busy, timeout_ms)) {
        if (required && s_attached) {
            ESP_LOGW(TAG, "timeout ep=0x%02x (waiting for late completion or disconnect)", s_in);
        }
        return false;
    }
    if (!s_attached) return false;
    usb_transfer_t *t = s_in_transfer;
    if (t->status != USB_TRANSFER_STATUS_COMPLETED || t->actual_num_bytes != t->num_bytes) {
        ESP_LOGW(TAG, "ep=0x%02x status=%d bytes=%d", s_in, t->status, t->actual_num_bytes);
        if (s_in_needs_clear) {
            s_in_needs_clear = false;
            checked("clear", usb_host_endpoint_clear(s_dev, s_in));
        }
        return false;
    }
    return true;
}

static bool set_mode(const vial_rgb_state_t *state, TickType_t *sent_at)
{
    if (!s_attached || s_out_busy) return false;
    vial_rgb_build_set_mode(s_out_transfer->data_buffer, state);
    if (!send_out(250)) return false;
    if (sent_at) *sent_at = xTaskGetTickCount();
    /* Some keyboards don't echo SET. OUT completion determines success; if an
     * IN drain is not already armed, arm it and wait briefly for an echo
     * without halting the pipe if none arrives. */
    if (!s_in_busy) {
        recv_in(250, false);
    }
    /* send_out completed. The IN drain cannot submit an OUT transfer. */
    return s_attached;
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
    while (s_attached && !s_out_busy && s_restore_attempts < 2) {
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
    if (!s_saved) {
        if (s_out_busy) return false;
        vial_rgb_build_get_mode(s_out_transfer->data_buffer);
        if (!send_out(250) || !recv_in(250, true)) return false;
        if (!vial_rgb_parse_get_mode(s_in_transfer->data_buffer, &s_baseline)) {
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
        shown = show_phase(&color, 1200);
        if (shown && s_slot < 0) shown = show_phase(&off, 250);
        if (shown && s_slot < 0) shown = show_phase(&color, 1200);
        if (!shown) break;
        slot = atomic_exchange(&s_slot, -1);
        /* A successful phase ended attached. Only pumping USB events can
         * deliver DEV_GONE, and the slot exchange does not pump. */
    } while (slot >= 0);

    return restore_baseline() && shown;
}

static void vial_rgb_step(usb_host_client_handle_t client)
{
    /* Clear any pending IN error once idle on a live device. */
    if (!s_in_busy && s_in_needs_clear) {
        s_in_needs_clear = false;
        if (s_attached) checked("clear", usb_host_endpoint_clear(s_dev, s_in));
    }

    /* Handle late completion of a timed-out OUT transfer once idle. */
    if (s_out_timed_out && !s_out_busy) {
        s_out_timed_out = false;
        if (s_attached) {
            if (s_out_transfer->status != USB_TRANSFER_STATUS_COMPLETED) {
                checked("clear", usb_host_endpoint_clear(s_dev, s_out));
            }
            if (s_saved && s_restore_attempts < 2) restore_baseline();
        }
        return;
    }

    /* Never reuse a transfer or tear down an in-flight interrupt pipe. */
    if (s_out_busy) {
        pump(portMAX_DELAY);
        return;
    }

    if (s_dev && !s_attached) {
        /* Wait for any in-flight IN transfer to finish before release/close. */
        if (s_in_busy) {
            pump(portMAX_DELAY);
            return;
        }
        if (s_claimed) {
            if (!checked("release", usb_host_interface_release(client, s_dev, s_iface))) {
                pump(pdMS_TO_TICKS(50));
                return;
            }
            s_claimed = false;
        }
        if (!checked("close", usb_host_device_close(client, s_dev))) {
            pump(pdMS_TO_TICKS(50));
            return;
        }
        s_dev = NULL;
        s_in_needs_clear = false;
        s_out_timed_out = false;
    }

    if (!s_dev) {
        unsigned request = atomic_exchange(&s_attach, 0);
        if (request) {
            attach(request >> 8, request & 0xff);
            return;
        }
    }

    int slot = atomic_exchange(&s_slot, -1);
    if (slot >= 0) {
        bool done = s_attached && flash(slot);
        ESP_LOGI(TAG, "flash %s", done ? "complete" : "skipped or interrupted");
        return;
    }

    pump(portMAX_DELAY);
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
    if (!checked("allocate_out", usb_host_transfer_alloc(VIAL_RGB_PACKET_SIZE, 0, &s_out_transfer))) {
        vTaskDelete(NULL);
        return;
    }
    if (!checked("allocate_in", usb_host_transfer_alloc(VIAL_RGB_PACKET_SIZE, 0, &s_in_transfer))) {
        usb_host_transfer_free(s_out_transfer);
        s_out_transfer = NULL;
        vTaskDelete(NULL);
        return;
    }
    if (!checked("register", usb_host_client_register(&cfg, &client))) {
        usb_host_transfer_free(s_in_transfer);
        usb_host_transfer_free(s_out_transfer);
        s_in_transfer = NULL;
        s_out_transfer = NULL;
        vTaskDelete(NULL);
        return;
    }
    s_client = client;
    for (;;) {
        vial_rgb_step(client);
    }
}

void vial_rgb_adapter_init(void)
{
    if (xTaskCreatePinnedToCore(vial_rgb_task, "vial_rgb", 4096, NULL, 3, NULL, 0) != pdPASS) {
        ESP_LOGW(TAG, "cannot start RGB task");
    }
}
