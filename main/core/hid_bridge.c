/*
 * hid_bridge.c -- Routes HID input events to the active output target.
 *
 * Routing logic:
 *   Keyboard: pass through target_switcher first.
 *     - Combo (LAlt+1-4): send zero-reports, then trigger adapter switch.
 *     - Non-combo: forward to active target.
 *   Mouse: always forward to active target, no interception.
 */
#include "core/hid_bridge.h"
#include "core/target_switcher.h"
#include "core/settings_mode.h"
#include <string.h>

/* Module state -- set by hid_bridge_init */
static const hid_output_port_t *s_output;

/* Release held keys on old target, then notify adapter of the switch.
 * In single-connection mode, the adapter's callback saves bonds and reboots. */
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

void hid_bridge_init(const hid_output_port_t *output, uint8_t initial_target)
{
    s_output = output;
    target_switcher_init(initial_target, bridge_on_switch, NULL);
}

/* Key remap: Right Ctrl acts as Right Alt (Option on macOS).
 *
 * Applied before every other layer, so settings mode, the target switcher
 * and the computer all see the remapped key -- there is no Right Ctrl.
 * Both are modifier bits in byte 0 of the boot report, so the remap is a
 * bit move; press and release follow automatically because each report
 * carries the full modifier state. If Right Alt is already held, the result
 * is just Right Alt. */
static uint8_t remap_modifiers(uint8_t mods)
{
    if (mods & HID_MOD_RIGHT_CTRL) {
        mods = (uint8_t)((mods & ~HID_MOD_RIGHT_CTRL) | HID_MOD_RIGHT_ALT);
    }
    return mods;
}

void hid_bridge_on_keyboard(const hid_keyboard_report_t *in)
{
    hid_keyboard_report_t remapped = *in;
    remapped.modifiers = remap_modifiers(in->modifiers);
    const hid_keyboard_report_t *report = &remapped;

    /* Settings mode goes first: while it is active it owns the keyboard, so a
     * target-switch chord typed during adjustment should not also switch. */
    if (settings_mode_check_and_consume(report)) {
        return;
    }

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
