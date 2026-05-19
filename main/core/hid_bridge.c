/*
 * hid_bridge.c -- Routes HID input events to the active output target.
 *
 * Routing logic:
 *   Keyboard: pass through target_switcher first.
 *     - Combo (RAlt+F1-F4): send zero-reports to old target, update active.
 *     - Non-combo: forward to active target.
 *   Mouse: always forward to active target, no interception.
 *
 * The target switcher callback fires AFTER s_active_target is updated and
 * receives old_target as a parameter, so we can still send zero-reports to
 * the correct old target.
 */
#include "core/hid_bridge.h"
#include "core/target_switcher.h"
#include <string.h>

/* Module state -- set by hid_bridge_init */
static const hid_output_port_t *s_output;

/*
 * Switch callback registered with target_switcher.
 *
 * Called by target_switcher when the active target changes (old != new).
 * Sends a zero keyboard report and zero mouse report to the old target
 * to release any held keys or buttons on the target we're leaving.
 */
static void bridge_on_switch(uint8_t old_target, uint8_t new_target, void *ctx)
{
    (void)ctx;

    if (s_output == NULL) {
        return;
    }

    /* Send zero keyboard report to release all keys on old target */
    hid_keyboard_report_t zero_kb;
    memset(&zero_kb, 0, sizeof(zero_kb));
    s_output->send_keyboard(old_target, &zero_kb, s_output->ctx);

    /* Send zero mouse report to release all buttons on old target */
    hid_mouse_report_t zero_mouse;
    memset(&zero_mouse, 0, sizeof(zero_mouse));
    s_output->send_mouse(old_target, &zero_mouse, s_output->ctx);

    /* Notify adapter of target switch (e.g., to update connection parameters).
     * Called after zero-reports so old target has released keys before params change. */
    if (s_output->on_target_switch != NULL) {
        s_output->on_target_switch(old_target, new_target, s_output->ctx);
    }
}

void hid_bridge_init(const hid_output_port_t *output)
{
    /* Store output port pointer -- may be NULL (events silently dropped) */
    s_output = output;

    /* Initialize target switcher; register switch callback for zero-reports */
    target_switcher_init(bridge_on_switch, NULL);
}

void hid_bridge_on_keyboard(const hid_keyboard_report_t *report)
{
    /* Pass report through the target switcher */
    bool consumed = target_switcher_check_and_consume(report);
    if (consumed) {
        /* Switch combo: bridge_on_switch already sent zero-reports */
        return;
    }

    /* Non-combo: forward to active target */
    if (s_output == NULL) {
        return;
    }
    uint8_t target = target_switcher_get_active();
    s_output->send_keyboard(target, report, s_output->ctx);
}

void hid_bridge_on_mouse(const hid_mouse_report_t *report)
{
    /* Mouse events always forward to active target -- no interception */
    if (s_output == NULL) {
        return;
    }
    uint8_t target = target_switcher_get_active();
    s_output->send_mouse(target, report, s_output->ctx);
}
