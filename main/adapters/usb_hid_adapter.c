/*
 * usb_hid_adapter.c -- USB Host HID input adapter.
 *
 * Architecture:
 *   Three FreeRTOS tasks cooperate to deliver keyboard reports to the bridge:
 *
 *   1. usb_lib_task (core 0, priority 2):
 *      Calls usb_host_install() then loops on usb_host_lib_handle_events().
 *      Handles USB bus-level events (device attach, detach, power).
 *
 *   2. HID background task (created by hid_host_install, core 0, priority 5):
 *      Handles HID class events. Fires hid_host_device_callback() on connect,
 *      and hid_host_interface_callback() on each input report or disconnect.
 *
 *   3. usb_event_task (core 0, priority 4):
 *      Dequeues connect events from s_event_queue and calls
 *      hid_host_device_open() + set_protocol + hid_host_device_start().
 *      Separating connect handling from the HID background task avoids calling
 *      blocking USB control transfers from within the driver's event callback.
 *
 * Report path:
 *   USB keyboard → HID background task callback → hid_bridge_on_keyboard()
 *   (bridge is called directly; no additional queue on the report hot path)
 *
 * Disconnect path:
 *   HID background task callback (DISCONNECTED) → hid_host_device_close()
 *   No crash; next connect event re-opens the device automatically.
 */
#include "adapters/usb_hid_adapter.h"

#include <string.h>
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"
#include "freertos/queue.h"
#include "esp_log.h"
#include "esp_err.h"
#include "usb/usb_host.h"
#include "usb/hid_host.h"
#include "usb/hid_usage_keyboard.h"

#include "core/hid_bridge.h"
#include "core/hid_event.h"

#define TAG "usb_hid_adapter"

/* Protocol name strings for logging (indexed by hid_protocol_t) */
static const char *s_proto_names[] = { "NONE", "KEYBOARD", "MOUSE" };

/* -------------------------------------------------------------------------
 * Event queue: connect events from HID driver callback → usb_event_task.
 * Interface callbacks (input reports, disconnect) fire on the HID background
 * task and call the bridge / close the device directly -- they do NOT use
 * this queue. Only device-level connect events are queued here.
 * ------------------------------------------------------------------------- */
typedef struct {
    hid_host_device_handle_t handle;
    hid_host_driver_event_t  event;
    void                    *arg;
} usb_event_t;

static QueueHandle_t s_event_queue = NULL;

/* -------------------------------------------------------------------------
 * hid_host_interface_callback -- fires from HID background task on each
 * interface event (input report, disconnect, transfer error).
 *
 * INPUT_REPORT:
 *   Fetch raw boot report, convert to hid_keyboard_report_t, call bridge.
 *   Logs modifier byte and first key code at DEBUG level for hardware verify.
 *
 * DISCONNECTED:
 *   Log and close the device. The adapter stays ready; the next connect event
 *   from hid_host_device_callback will re-open and start the device.
 *
 * TRANSFER_ERROR:
 *   Log and continue -- transient errors (USB glitch) should not crash.
 * ------------------------------------------------------------------------- */
static void hid_host_interface_callback(hid_host_device_handle_t handle,
                                        const hid_host_interface_event_t event,
                                        void *arg)
{
    hid_host_dev_params_t params;
    esp_err_t err;

    err = hid_host_device_get_params(handle, &params);
    if (err != ESP_OK) {
        ESP_LOGE(TAG, "get_params failed in interface callback: %s",
                 esp_err_to_name(err));
        return;
    }

    switch (event) {
    case HID_HOST_INTERFACE_EVENT_INPUT_REPORT: {
        uint8_t data[64] = { 0 };
        size_t  data_len = 0;

        err = hid_host_device_get_raw_input_report_data(handle, data,
                                                        sizeof(data),
                                                        &data_len);
        if (err != ESP_OK) {
            ESP_LOGE(TAG, "get_raw_input_report_data failed: %s",
                     esp_err_to_name(err));
            break;
        }

        if (params.sub_class == HID_SUBCLASS_BOOT_INTERFACE &&
            params.proto == HID_PROTOCOL_KEYBOARD) {
            if (data_len < sizeof(hid_keyboard_input_report_boot_t)) {
                ESP_LOGW(TAG, "short keyboard report: %u bytes (expected %u)",
                         (unsigned)data_len,
                         (unsigned)sizeof(hid_keyboard_input_report_boot_t));
                break;
            }

            const hid_keyboard_input_report_boot_t *kb =
                (const hid_keyboard_input_report_boot_t *)data;

            hid_keyboard_report_t report;
            report.modifiers = kb->modifier.val;
            report.reserved  = 0;
            memcpy(report.keys, kb->key, sizeof(report.keys));

            hid_bridge_on_keyboard(&report);
        } else if (data_len >= 4) {
            /* Cyboard sends 6-byte reports with a report ID prefix:
             *   byte 0: report ID (0x02 = mouse)
             *   byte 1: buttons
             *   byte 2: X (signed)
             *   byte 3: Y (signed)
             *   byte 4: vertical wheel (signed)
             *   byte 5: horizontal pan (signed)
             * For devices without a report ID, byte 0 is buttons directly. */
            int off = 0;
            if (data_len >= 5 && (data[0] == 0x01 || data[0] == 0x02 || data[0] == 0x03)) {
                off = 1;
            }

            int8_t raw_x     = (int8_t)data[off + 1];
            int8_t raw_y     = (int8_t)data[off + 2];
            int8_t raw_wheel = (data_len > (size_t)(off + 3)) ? (int8_t)data[off + 3] : 0;

            /* Mouse acceleration: slow moves stay precise, fast moves amplify.
             * speed = magnitude of raw movement vector
             * factor = base + speed * gain, ramping from ~3x to ~15x */
            int abs_x = raw_x < 0 ? -raw_x : raw_x;
            int abs_y = raw_y < 0 ? -raw_y : raw_y;
            int speed = (abs_x > abs_y) ? abs_x + (abs_y >> 1)
                                        : abs_y + (abs_x >> 1);

            int factor;
            if (speed <= 1)      factor = 2;
            else if (speed <= 3) factor = 1 + (speed - 1) * 2;
            else if (speed <= 8) factor = 5 + (speed - 3);
            else                 factor = 12 + (speed - 8);
            if (factor > 20) factor = 20;

            int16_t scaled_x = (int16_t)raw_x * factor;
            int16_t scaled_y = (int16_t)raw_y * factor;

            if (scaled_x > 127) scaled_x = 127;
            if (scaled_x < -128) scaled_x = -128;
            if (scaled_y > 127) scaled_y = 127;
            if (scaled_y < -128) scaled_y = -128;

            static int16_t wheel_accum = 0;

            /* Accumulate wheel ticks; only emit when threshold reached */
            wheel_accum += raw_wheel;
            int8_t emit_wheel = 0;
            if (wheel_accum >= 4) {
                emit_wheel = 1;
                wheel_accum -= 4;
            } else if (wheel_accum <= -4) {
                emit_wheel = -1;
                wheel_accum += 4;
            }

            hid_mouse_report_t mouse;
            mouse.buttons = data[off];
            mouse.x       = (int8_t)scaled_x;
            mouse.y       = (int8_t)scaled_y;
            mouse.wheel   = emit_wheel;

            static uint8_t prev_buttons = 0;
            if (mouse.buttons || mouse.x || mouse.y || mouse.wheel ||
                prev_buttons != mouse.buttons) {
                hid_bridge_on_mouse(&mouse);
            }
            prev_buttons = mouse.buttons;
        } else if (data_len > 0) {
            ESP_LOGI(TAG, "USB iface %u: len=%u data=[%02x %02x %02x]",
                     params.iface_num, (unsigned)data_len,
                     data[0], data_len > 1 ? data[1] : 0,
                     data_len > 2 ? data[2] : 0);
        }
        break;
    }

    case HID_HOST_INTERFACE_EVENT_DISCONNECTED:
        /* Log the disconnect and close the device handle.
         * The adapter stays alive; the next plug-in will trigger a new
         * HID_HOST_DRIVER_EVENT_CONNECTED and the device re-opens. */
        ESP_LOGI(TAG, "USB HID device disconnected (protocol=%s)",
                 s_proto_names[params.proto]);

        /* Send a zero keyboard report before closing so the BLE host releases
         * any keys that were held when the USB device was unplugged.
         * Must happen before hid_host_device_close() to avoid referencing the
         * handle after it is freed. */
        if (params.proto == HID_PROTOCOL_KEYBOARD) {
            hid_keyboard_report_t zero = { 0 };
            hid_bridge_on_keyboard(&zero);
        }

        err = hid_host_device_close(handle);
        if (err != ESP_OK) {
            ESP_LOGW(TAG, "hid_host_device_close failed: %s",
                     esp_err_to_name(err));
        }
        break;

    case HID_HOST_INTERFACE_EVENT_TRANSFER_ERROR:
        /* Transient transfer errors (USB glitch, cable noise). Log and
         * continue -- the driver will retry on the next interrupt poll. */
        ESP_LOGW(TAG, "USB HID transfer error (protocol=%s)",
                 s_proto_names[params.proto]);
        break;

    default:
        ESP_LOGW(TAG, "unhandled interface event %d", (int)event);
        break;
    }
}

/* -------------------------------------------------------------------------
 * hid_host_device_callback -- fires from HID background task when a new
 * HID device is detected. Puts the event on s_event_queue for processing
 * by usb_event_task (which can safely call blocking USB control transfers).
 * ------------------------------------------------------------------------- */
static void hid_host_device_callback(hid_host_device_handle_t handle,
                                     const hid_host_driver_event_t event,
                                     void *arg)
{
    const usb_event_t evt = {
        .handle = handle,
        .event  = event,
        .arg    = arg,
    };

    if (s_event_queue == NULL) {
        ESP_LOGE(TAG, "device callback fired before queue initialized");
        return;
    }

    /* Non-blocking send -- if the queue is full, drop this event and log.
     * A full queue means usb_event_task is stalled, which should not happen
     * in normal operation (single device, events are rare). */
    if (xQueueSend(s_event_queue, &evt, 0) != pdTRUE) {
        ESP_LOGE(TAG, "event queue full, dropping device event");
    }
}

/* -------------------------------------------------------------------------
 * usb_event_task -- dequeues device connect events and opens/starts the device.
 *
 * Runs the hid_host_device_open() + set_protocol + hid_host_device_start()
 * sequence outside the driver's callback context so blocking USB control
 * transfers (set_protocol, set_idle) are safe.
 * ------------------------------------------------------------------------- */
static void usb_event_task(void *arg)
{
    usb_event_t evt;
    esp_err_t err;

    while (true) {
        if (xQueueReceive(s_event_queue, &evt, portMAX_DELAY) != pdTRUE) {
            continue;
        }

        if (evt.event != HID_HOST_DRIVER_EVENT_CONNECTED) {
            /* Currently the only defined driver event is CONNECTED.
             * Log and skip any future events we don't handle yet. */
            ESP_LOGW(TAG, "unhandled driver event %d", (int)evt.event);
            continue;
        }

        hid_host_dev_params_t params;
        err = hid_host_device_get_params(evt.handle, &params);
        if (err != ESP_OK) {
            ESP_LOGE(TAG, "get_params failed in event task: %s",
                     esp_err_to_name(err));
            continue;
        }

        ESP_LOGI(TAG, "USB HID device connected (protocol=%s, addr=%u, iface=%u)",
                 s_proto_names[params.proto], params.addr, params.iface_num);

        /* Open the interface and register the input/disconnect callback */
        const hid_host_device_config_t dev_config = {
            .callback     = hid_host_interface_callback,
            .callback_arg = NULL,
        };

        err = hid_host_device_open(evt.handle, &dev_config);
        if (err != ESP_OK) {
            ESP_LOGE(TAG, "hid_host_device_open failed: %s",
                     esp_err_to_name(err));
            continue;
        }

        /* For boot-subclass devices, force boot protocol so report format is
         * the fixed 8-byte structure we parse. Devices default to report
         * protocol on power-up; without this they may send variable-length
         * report-protocol data we can't parse without a report descriptor. */
        if (params.sub_class == HID_SUBCLASS_BOOT_INTERFACE) {
            err = hid_class_request_set_protocol(evt.handle,
                                                 HID_REPORT_PROTOCOL_BOOT);
            if (err != ESP_OK) {
                ESP_LOGW(TAG, "set_protocol(BOOT) failed: %s (continuing)",
                         esp_err_to_name(err));
                /* Non-fatal: device may already be in boot protocol.
                 * Continue and attempt to start -- reports will reveal
                 * whether the protocol is correct. */
            }

            /* Suppress repeated reports when no key is held.
             * Idle rate 0 = only send reports on state change (HID spec 7.2.4).
             * This reduces bridge load; report_id=0 applies to all inputs. */
            if (params.proto == HID_PROTOCOL_KEYBOARD) {
                err = hid_class_request_set_idle(evt.handle, 0, 0);
                if (err != ESP_OK) {
                    ESP_LOGW(TAG, "set_idle failed: %s (non-fatal)",
                             esp_err_to_name(err));
                }
            }
        }

        /* Begin receiving input reports. The interface callback will fire
         * for each report from this point on. */
        err = hid_host_device_start(evt.handle);
        if (err != ESP_OK) {
            ESP_LOGE(TAG, "hid_host_device_start failed: %s",
                     esp_err_to_name(err));
            /* Close on start failure to avoid a leaked open handle */
            hid_host_device_close(evt.handle);
            continue;
        }

        ESP_LOGI(TAG, "USB HID device started (protocol=%s)",
                 s_proto_names[params.proto]);
    }
}

/* -------------------------------------------------------------------------
 * usb_lib_task -- installs the USB Host library and handles USB bus events.
 *
 * Pinned to core 0 to keep USB DWC interrupt on the same core as USB Host.
 * Notifies the creating task once usb_host_install() succeeds so that
 * usb_hid_adapter_init() can safely call hid_host_install() immediately after.
 * ------------------------------------------------------------------------- */
static void usb_lib_task(void *arg)
{
    const usb_host_config_t host_config = {
        .skip_phy_setup = false,        /* Configure USB PHY for OTG on GPIO19/20 */
        .intr_flags     = ESP_INTR_FLAG_LEVEL1,
    };

    esp_err_t err = usb_host_install(&host_config);
    if (err != ESP_OK) {
        ESP_LOGE(TAG, "usb_host_install failed: %s", esp_err_to_name(err));
        /* Notify caller so it doesn't block forever, then self-delete */
        xTaskNotifyGive((TaskHandle_t)arg);
        vTaskDelete(NULL);
        return;
    }

    ESP_LOGI(TAG, "USB Host installed");
    /* Notify usb_hid_adapter_init() that USB Host is ready */
    xTaskNotifyGive((TaskHandle_t)arg);

    /* Handle USB library events indefinitely.
     * USB_HOST_LIB_EVENT_FLAGS_NO_CLIENTS fires if all HID clients
     * deregister (e.g., hid_host_uninstall). We don't uninstall in normal
     * operation, so this loop runs for the lifetime of the firmware. */
    while (true) {
        uint32_t event_flags;
        usb_host_lib_handle_events(portMAX_DELAY, &event_flags);

        if (event_flags & USB_HOST_LIB_EVENT_FLAGS_NO_CLIENTS) {
            ESP_LOGI(TAG, "USB Host: no clients, freeing all devices");
            usb_host_device_free_all();
            break;
        }
    }

    ESP_LOGI(TAG, "USB Host shutting down");
    vTaskDelay(pdMS_TO_TICKS(10)); /* Allow clients to clean up */
    usb_host_uninstall();
    vTaskDelete(NULL);
}

/* -------------------------------------------------------------------------
 * usb_hid_adapter_init -- public entry point.
 *
 * Creates the event queue and three background tasks, then returns.
 * app_main can proceed (or return) after calling this; the tasks run
 * independently for the lifetime of the firmware.
 * ------------------------------------------------------------------------- */
void usb_hid_adapter_init(void)
{
    /* Create the event queue before starting tasks that post to it */
    s_event_queue = xQueueCreate(10, sizeof(usb_event_t));
    configASSERT(s_event_queue != NULL);

    /* Start the USB library task and wait for it to finish installing the
     * USB Host library before we call hid_host_install(). */
    BaseType_t created = xTaskCreatePinnedToCore(
        usb_lib_task,
        "usb_lib",
        4096,
        xTaskGetCurrentTaskHandle(), /* arg = handle to notify on ready */
        2,
        NULL,
        0 /* Core 0 -- USB DWC interrupt must match task core */
    );
    configASSERT(created == pdTRUE);

    /* Block until usb_lib_task signals that usb_host_install() returned.
     * Timeout of 2 seconds; if USB Host doesn't start in 2s something is
     * fundamentally wrong with the hardware or config. */
    uint32_t notified = ulTaskNotifyTake(pdTRUE, pdMS_TO_TICKS(2000));
    if (!notified) {
        ESP_LOGE(TAG, "USB Host install timed out -- USB adapter will not function");
        return;
    }

    /* Install the HID class driver with a background task so report events
     * and the device callback fire from a dedicated FreeRTOS task context
     * rather than from the USB library interrupt. */
    const hid_host_driver_config_t hid_config = {
        .create_background_task = true,
        .task_priority          = 5,
        .stack_size             = 4096,
        .core_id                = 0,
        .callback               = hid_host_device_callback,
        .callback_arg           = NULL,
    };

    esp_err_t err = hid_host_install(&hid_config);
    if (err != ESP_OK) {
        ESP_LOGE(TAG, "hid_host_install failed: %s -- USB adapter disabled",
                 esp_err_to_name(err));
        return;
    }

    /* Start the event processing task that handles device open/start */
    created = xTaskCreatePinnedToCore(
        usb_event_task,
        "usb_events",
        4096,
        NULL,
        4,
        NULL,
        0
    );
    configASSERT(created == pdTRUE);

    ESP_LOGI(TAG, "USB HID adapter ready -- waiting for device");
}
