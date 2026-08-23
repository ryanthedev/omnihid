/* diag.c -- see diag.h. */

#include "core/diag.h"
#include <stddef.h>

static bool             s_enabled;
static diag_change_cb_t s_on_change;
static void            *s_cb_ctx;

void diag_init(diag_change_cb_t on_change, void *ctx)
{
    s_enabled   = false;
    s_on_change = on_change;
    s_cb_ctx    = ctx;
}

bool diag_enabled(void)
{
    return s_enabled;
}

void diag_set(bool enabled)
{
    if (s_enabled == enabled) {
        return;   /* no callback for a no-op change */
    }
    s_enabled = enabled;
    if (s_on_change != NULL) {
        s_on_change(s_enabled, s_cb_ctx);
    }
}

void diag_toggle(void)
{
    diag_set(!s_enabled);
}
