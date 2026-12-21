/*
 * nvs_bond_manager.c -- Per-slot NVS bond backup and identity management.
 *
 * See nvs_bond_manager.h for the design overview.
 */
#include "adapters/nvs_bond_manager.h"
#include "core/hid_event.h"

#include <string.h>
#include <stdlib.h>
#include "esp_log.h"
#include "esp_mac.h"
#include "nvs.h"

#define TAG "nvs_bond_mgr"

#define NVS_NAMESPACE    "omnihid"
#define NVS_KEY_SLOT     "active_slot"
/* Key is versioned because the level's units changed (whole multipliers ->
 * thirds). The two scales overlap in the 3..12 range, so a stored value cannot
 * be told apart between them -- reading an old one would silently interpret 5x
 * as 1.67x. A new key means the old value is ignored and the default applies
 * once; the stale "mouse_sens" entry is harmless dead weight in NVS. */
#define NVS_KEY_MOUSE_SENS "mouse_sens3"
#define NVS_KEY_SCROLL_LVL "scroll_lvl1"
#define NIMBLE_BOND_NS   "nimble_bond"
#define NVS_PARTITION    "nvs"

/* A slot whose restore failed this boot. Its live store is then incomplete, and
 * the next save -- on any connect -- would replace the good backup with it.
 * The keys are lost at that save, not at the failed restore, so the save is
 * refused instead. -1: none. Cleared by a successful restore or deliberate clear_bonds. */
static int s_protected_slot = -1;

static const char *slot_ns_name(uint8_t slot)
{
    static char buf[16];
    snprintf(buf, sizeof(buf), "ble_bond_%u", slot);
    return buf;
}

/* Copy one entry, whatever its type. Returns the first failure of the read or
 * the write, so the caller can tell a copied key from one that was dropped. */
static esp_err_t copy_entry(nvs_handle_t src_h, nvs_handle_t dst_h,
                            const nvs_entry_info_t *info)
{
    esp_err_t err;

    switch (info->type) {
    case NVS_TYPE_U8: {
        uint8_t v;
        err = nvs_get_u8(src_h, info->key, &v);
        if (err == ESP_OK) err = nvs_set_u8(dst_h, info->key, v);
        return err;
    }
    case NVS_TYPE_I8: {
        int8_t v;
        err = nvs_get_i8(src_h, info->key, &v);
        if (err == ESP_OK) err = nvs_set_i8(dst_h, info->key, v);
        return err;
    }
    case NVS_TYPE_U16: {
        uint16_t v;
        err = nvs_get_u16(src_h, info->key, &v);
        if (err == ESP_OK) err = nvs_set_u16(dst_h, info->key, v);
        return err;
    }
    case NVS_TYPE_I16: {
        int16_t v;
        err = nvs_get_i16(src_h, info->key, &v);
        if (err == ESP_OK) err = nvs_set_i16(dst_h, info->key, v);
        return err;
    }
    case NVS_TYPE_U32: {
        uint32_t v;
        err = nvs_get_u32(src_h, info->key, &v);
        if (err == ESP_OK) err = nvs_set_u32(dst_h, info->key, v);
        return err;
    }
    case NVS_TYPE_I32: {
        int32_t v;
        err = nvs_get_i32(src_h, info->key, &v);
        if (err == ESP_OK) err = nvs_set_i32(dst_h, info->key, v);
        return err;
    }
    case NVS_TYPE_U64: {
        uint64_t v;
        err = nvs_get_u64(src_h, info->key, &v);
        if (err == ESP_OK) err = nvs_set_u64(dst_h, info->key, v);
        return err;
    }
    case NVS_TYPE_I64: {
        int64_t v;
        err = nvs_get_i64(src_h, info->key, &v);
        if (err == ESP_OK) err = nvs_set_i64(dst_h, info->key, v);
        return err;
    }
    case NVS_TYPE_STR: {
        size_t len = 0;
        err = nvs_get_str(src_h, info->key, NULL, &len);
        if (err != ESP_OK) return err;
        char *buf = malloc(len);
        if (!buf) return ESP_ERR_NO_MEM;
        err = nvs_get_str(src_h, info->key, buf, &len);
        if (err == ESP_OK) err = nvs_set_str(dst_h, info->key, buf);
        free(buf);
        return err;
    }
    case NVS_TYPE_BLOB: {
        size_t len = 0;
        err = nvs_get_blob(src_h, info->key, NULL, &len);
        if (err != ESP_OK) return err;
        if (len == 0) return ESP_OK;   /* nothing to carry, as before */
        uint8_t *buf = malloc(len);
        if (!buf) return ESP_ERR_NO_MEM;
        err = nvs_get_blob(src_h, info->key, buf, &len);
        if (err == ESP_OK) err = nvs_set_blob(dst_h, info->key, buf, len);
        free(buf);
        return err;
    }
    default:
        return ESP_ERR_NOT_SUPPORTED;
    }
}

/* More than NimBLE ever stores per slot (bonds, CCCDs, IRKs at their Kconfig
 * maximums come to a few dozen). Hitting it is an error, never a truncation. */
#define COPY_MAX_ENTRIES 64

/* List a namespace's entries into list[] (up to max). Returns how many, or -1
 * if there were more than max. No NVS writes may happen while this runs. */
static int list_entries(const char *ns, nvs_entry_info_t *list, int max)
{
    nvs_iterator_t it = NULL;
    int n = 0;
    esp_err_t err = nvs_entry_find(NVS_PARTITION, ns, NVS_TYPE_ANY, &it);
    while (err == ESP_OK) {
        if (n == max) {
            nvs_release_iterator(it);
            return -1;
        }
        nvs_entry_info(it, &list[n++]);
        err = nvs_entry_next(&it);
    }
    nvs_release_iterator(it);
    return n;
}

/* Read one variable-length value (string or blob) into a fresh buffer. */
static esp_err_t read_var(nvs_handle_t h, const nvs_entry_info_t *info,
                          uint8_t **out, size_t *len)
{
    *out = NULL;
    *len = 0;
    esp_err_t err = (info->type == NVS_TYPE_STR)
        ? nvs_get_str(h, info->key, NULL, len)
        : nvs_get_blob(h, info->key, NULL, len);
    if (err != ESP_OK) return err;
    if (*len == 0) return ESP_OK;
    *out = malloc(*len);
    if (!*out) return ESP_ERR_NO_MEM;
    err = (info->type == NVS_TYPE_STR)
        ? nvs_get_str(h, info->key, (char *)*out, len)
        : nvs_get_blob(h, info->key, *out, len);
    if (err != ESP_OK) {
        free(*out);
        *out = NULL;
    }
    return err;
}

/* True only if the entry reads back from both handles with the same value.
 * Any read failure answers false: the caller then does the full copy, which
 * reports that failure properly. */
static bool entry_equal(nvs_handle_t a_h, nvs_handle_t b_h,
                        const nvs_entry_info_t *info)
{
#define SAME_SCALAR(T, getter) do {                                         \
        T a, b;                                                             \
        return getter(a_h, info->key, &a) == ESP_OK &&                      \
               getter(b_h, info->key, &b) == ESP_OK && a == b;              \
    } while (0)

    switch (info->type) {
    case NVS_TYPE_U8:  SAME_SCALAR(uint8_t,  nvs_get_u8);
    case NVS_TYPE_I8:  SAME_SCALAR(int8_t,   nvs_get_i8);
    case NVS_TYPE_U16: SAME_SCALAR(uint16_t, nvs_get_u16);
    case NVS_TYPE_I16: SAME_SCALAR(int16_t,  nvs_get_i16);
    case NVS_TYPE_U32: SAME_SCALAR(uint32_t, nvs_get_u32);
    case NVS_TYPE_I32: SAME_SCALAR(int32_t,  nvs_get_i32);
    case NVS_TYPE_U64: SAME_SCALAR(uint64_t, nvs_get_u64);
    case NVS_TYPE_I64: SAME_SCALAR(int64_t,  nvs_get_i64);
    case NVS_TYPE_STR:
    case NVS_TYPE_BLOB: {
        uint8_t *a = NULL, *b = NULL;
        size_t a_len = 0, b_len = 0;
        bool same = read_var(a_h, info, &a, &a_len) == ESP_OK &&
                    read_var(b_h, info, &b, &b_len) == ESP_OK &&
                    a_len == b_len &&
                    (a_len == 0 || memcmp(a, b, a_len) == 0);
        free(a);
        free(b);
        return same;
    }
    default:
        return false;
    }
#undef SAME_SCALAR
}

/* True if dst_ns already holds exactly src_list[0..n): the same count, the
 * same keys with the same types, and the same values. Matched by key, not by
 * position -- NVS lists in storage order, which a past GC may have shuffled.
 * Only reads; any doubt (a failed read, a namespace too big to list) answers
 * false so the caller falls through to the full erase-copy-verify path. */
static bool namespace_matches(nvs_handle_t src_h, nvs_handle_t dst_h,
                              const char *dst_ns,
                              const nvs_entry_info_t *src_list, int n)
{
    nvs_entry_info_t *dst_list = malloc(COPY_MAX_ENTRIES * sizeof(*dst_list));
    if (!dst_list) return false;

    bool same = (list_entries(dst_ns, dst_list, COPY_MAX_ENTRIES) == n);
    for (int i = 0; same && i < n; i++) {
        const nvs_entry_info_t *d = NULL;
        for (int j = 0; j < n; j++) {
            if (strncmp(dst_list[j].key, src_list[i].key, sizeof(dst_list[j].key)) == 0) {
                d = &dst_list[j];
                break;
            }
        }
        same = (d != NULL && d->type == src_list[i].type &&
                entry_equal(src_h, dst_h, &src_list[i]));
    }
    free(dst_list);
    return same;
}

/* Copy all entries from one NVS namespace to another.
 * Destination is erased first. If source doesn't exist, destination is left empty.
 *
 * These namespaces hold pairing keys, and a key that silently fails to copy is
 * a pairing the board loses while the computer keeps it -- the link then dies
 * with "key missing" on the next connect. That happened: a save logged
 * "copied 8" and the backup held 1. So:
 *
 *   - The source is listed in full BEFORE anything is written. NVS takes its
 *     lock per call, not across an iteration, and a write that triggers
 *     garbage collection on the page the iterator is on ends the iteration
 *     early with what looks like a normal end. The write doing that can be
 *     this copy's own. Listing first means no write ever runs mid-iteration.
 *   - Every read, write and the commit is checked; only entries actually
 *     written are counted, and each failure is logged by key.
 *   - The destination is counted afterwards and must match.
 *
 * A destination that already matches the source entry for entry is left
 * alone. Every encrypted reconnect saves the bonds (ble_hid_adapter.c,
 * ENC_CHANGE), and nearly always nothing changed -- yet the erase, rewrite and
 * commit cost 70-100ms of flash on the NimBLE host task each time. Comparing
 * is reads only. An empty source still erases: there is nothing to compare,
 * and erasing an empty namespace writes next to nothing. */
static esp_err_t copy_nvs_namespace(const char *src_ns, const char *dst_ns)
{
    nvs_handle_t src_h, dst_h;
    esp_err_t err;

    err = nvs_open(src_ns, NVS_READONLY, &src_h);
    bool src_empty = (err == ESP_ERR_NVS_NOT_FOUND);
    if (err != ESP_OK && !src_empty) {
        ESP_LOGE(TAG, "open src '%s' failed: %s", src_ns, esp_err_to_name(err));
        return err;
    }

    nvs_entry_info_t *list = NULL;
    int n = 0;
    if (!src_empty) {
        list = malloc(COPY_MAX_ENTRIES * sizeof(*list));
        if (!list) {
            nvs_close(src_h);
            return ESP_ERR_NO_MEM;
        }
        n = list_entries(src_ns, list, COPY_MAX_ENTRIES);
        if (n < 0) {
            ESP_LOGE(TAG, "'%s' has more than %d entries -- not copying a partial set",
                     src_ns, COPY_MAX_ENTRIES);
            free(list);
            nvs_close(src_h);
            return ESP_ERR_NO_MEM;
        }
    }

    err = nvs_open(dst_ns, NVS_READWRITE, &dst_h);
    if (err != ESP_OK) {
        ESP_LOGE(TAG, "open dst '%s' failed: %s", dst_ns, esp_err_to_name(err));
        free(list);
        if (!src_empty) nvs_close(src_h);
        return err;
    }
    if (!src_empty && n > 0 && namespace_matches(src_h, dst_h, dst_ns, list, n)) {
        nvs_close(src_h);
        nvs_close(dst_h);
        free(list);
        ESP_LOGI(TAG, "'%s' already matches '%s' (%d entries) -- nothing written",
                 dst_ns, src_ns, n);
        return ESP_OK;
    }

    esp_err_t first_err = nvs_erase_all(dst_h);

    if (src_empty) {
        esp_err_t cerr = nvs_commit(dst_h);
        nvs_close(dst_h);
        ESP_LOGI(TAG, "src '%s' empty — dst '%s' cleared", src_ns, dst_ns);
        return (first_err != ESP_OK) ? first_err : cerr;
    }

    int copied = 0;
    for (int i = 0; i < n; i++) {
        esp_err_t e = copy_entry(src_h, dst_h, &list[i]);
        if (e == ESP_OK) {
            copied++;
        } else {
            if (first_err == ESP_OK) first_err = e;
            ESP_LOGE(TAG, "copy '%s' -> '%s': key '%s' (type 0x%02x) failed: %s",
                     src_ns, dst_ns, list[i].key, list[i].type, esp_err_to_name(e));
        }
    }

    esp_err_t cerr = nvs_commit(dst_h);
    if (cerr != ESP_OK && first_err == ESP_OK) first_err = cerr;
    nvs_close(src_h);
    nvs_close(dst_h);

    /* Read back what landed. Reuses the list buffer: the copy is done with it. */
    if (first_err == ESP_OK) {
        int landed = list_entries(dst_ns, list, COPY_MAX_ENTRIES);
        if (landed != copied) {
            ESP_LOGE(TAG, "'%s' holds %d entries after copying %d from '%s'",
                     dst_ns, landed, copied, src_ns);
            first_err = ESP_ERR_INVALID_STATE;
        }
    }
    free(list);

    if (first_err != ESP_OK) {
        ESP_LOGE(TAG, "copied %d of %d entries: '%s' -> '%s' (%s)",
                 copied, n, src_ns, dst_ns, esp_err_to_name(first_err));
        return first_err;
    }
    ESP_LOGI(TAG, "copied %d entries: '%s' -> '%s'", copied, src_ns, dst_ns);
    return ESP_OK;
}

uint8_t nvs_bond_manager_get_active_slot(void)
{
    nvs_handle_t h;
    uint8_t slot = 0;
    if (nvs_open(NVS_NAMESPACE, NVS_READONLY, &h) == ESP_OK) {
        nvs_get_u8(h, NVS_KEY_SLOT, &slot);
        nvs_close(h);
    }
    if (slot >= OMNIHID_MAX_TARGETS) {
        slot = 0;
    }
    return slot;
}

esp_err_t nvs_bond_manager_set_active_slot(uint8_t slot)
{
    nvs_handle_t h;
    esp_err_t err = nvs_open(NVS_NAMESPACE, NVS_READWRITE, &h);
    if (err != ESP_OK) return err;

    err = nvs_set_u8(h, NVS_KEY_SLOT, slot);
    if (err == ESP_OK) err = nvs_commit(h);
    nvs_close(h);
    return err;
}

uint8_t nvs_bond_manager_get_mouse_sens(void)
{
    nvs_handle_t h;
    uint8_t level = 0;   /* 0 = unset; mouse_settings maps it to the default */
    if (nvs_open(NVS_NAMESPACE, NVS_READONLY, &h) == ESP_OK) {
        nvs_get_u8(h, NVS_KEY_MOUSE_SENS, &level);
        nvs_close(h);
    }
    return level;
}

esp_err_t nvs_bond_manager_set_mouse_sens(uint8_t level)
{
    nvs_handle_t h;
    esp_err_t err = nvs_open(NVS_NAMESPACE, NVS_READWRITE, &h);
    if (err != ESP_OK) return err;

    err = nvs_set_u8(h, NVS_KEY_MOUSE_SENS, level);
    if (err == ESP_OK) err = nvs_commit(h);
    nvs_close(h);
    return err;
}

uint8_t nvs_bond_manager_get_scroll_level(void)
{
    nvs_handle_t h;
    uint8_t level = 0;   /* 0 = unset; scroll_filter maps it to the default */
    if (nvs_open(NVS_NAMESPACE, NVS_READONLY, &h) == ESP_OK) {
        nvs_get_u8(h, NVS_KEY_SCROLL_LVL, &level);
        nvs_close(h);
    }
    return level;
}

esp_err_t nvs_bond_manager_set_scroll_level(uint8_t level)
{
    nvs_handle_t h;
    esp_err_t err = nvs_open(NVS_NAMESPACE, NVS_READWRITE, &h);
    if (err != ESP_OK) return err;

    err = nvs_set_u8(h, NVS_KEY_SCROLL_LVL, level);
    if (err == ESP_OK) err = nvs_commit(h);
    nvs_close(h);
    return err;
}

static esp_err_t erase_namespace(const char *ns)
{
    nvs_handle_t h;
    esp_err_t err = nvs_open(ns, NVS_READWRITE, &h);
    if (err == ESP_ERR_NVS_NOT_FOUND) {
        return ESP_OK;   /* nothing stored is already the desired state */
    }
    if (err != ESP_OK) {
        ESP_LOGE(TAG, "open '%s' for erase failed: %s", ns, esp_err_to_name(err));
        return err;
    }
    err = nvs_erase_all(h);
    if (err == ESP_OK) err = nvs_commit(h);
    nvs_close(h);
    return err;
}

bool nvs_bond_manager_take_once(const char *key)
{
    nvs_handle_t h;
    if (nvs_open(NVS_NAMESPACE, NVS_READWRITE, &h) != ESP_OK) {
        /* Cannot read the latch, so cannot prove this is the first run. Refuse
         * rather than risk repeating a destructive one-shot. */
        ESP_LOGE(TAG, "once-latch '%s': NVS unavailable, refusing to run", key);
        return false;
    }

    uint8_t done = 0;
    nvs_get_u8(h, key, &done);
    if (done) {
        nvs_close(h);
        return false;
    }

    /* Latch BEFORE the caller acts. If the action reboots or browns out
     * halfway, the retry must not repeat it -- a half-cleared bond store is
     * recoverable, a loop that re-clears every boot is what broke this last
     * time. */
    esp_err_t err = nvs_set_u8(h, key, 1);
    if (err == ESP_OK) err = nvs_commit(h);
    nvs_close(h);

    if (err != ESP_OK) {
        ESP_LOGE(TAG, "once-latch '%s': could not persist latch (%s), refusing",
                 key, esp_err_to_name(err));
        return false;
    }

    ESP_LOGW(TAG, "once-latch '%s': firing, will not run again", key);
    return true;
}

esp_err_t nvs_bond_manager_clear_bonds(uint8_t slot)
{
    ESP_LOGW(TAG, "clearing bonds for slot %u — this target must be re-paired", slot);

    esp_err_t err = erase_namespace(slot_ns_name(slot));
    if (slot == s_protected_slot) {
        s_protected_slot = -1;   /* the backup it guarded is gone on purpose */
    }

    /* nimble_bond holds the live keys of whichever slot is currently booted.
     * Erasing it while a different slot is active would throw away THAT
     * target's working pairing, so only touch it when the slot being cleared
     * is the one in use. Clearing an inactive slot is just the stored copy. */
    esp_err_t err2 = ESP_OK;
    if (slot == nvs_bond_manager_get_active_slot()) {
        err2 = erase_namespace(NIMBLE_BOND_NS);
    }

    return (err != ESP_OK) ? err : err2;
}

esp_err_t nvs_bond_manager_restore_bonds(uint8_t slot)
{
    ESP_LOGI(TAG, "restoring bonds for slot %u", slot);
    esp_err_t err = copy_nvs_namespace(slot_ns_name(slot), NIMBLE_BOND_NS);
    if (err != ESP_OK) {
        ESP_LOGE(TAG, "restore of slot %u failed — retrying once", slot);
        err = copy_nvs_namespace(slot_ns_name(slot), NIMBLE_BOND_NS);
    }
    if (err != ESP_OK) {
        s_protected_slot = slot;
        ESP_LOGE(TAG, "restore of slot %u failed twice — its backup is kept as is "
                 "and will not be saved over until a successful restore. If this repeats, "
                 "forget the target (settings mode, Backspace twice).", slot);
    } else if (s_protected_slot == slot) {
        s_protected_slot = -1;
    }
    return err;
}

esp_err_t nvs_bond_manager_save_bonds(uint8_t slot)
{
    if (slot == s_protected_slot) {
        ESP_LOGE(TAG, "not saving bonds for slot %u: last restore failed, "
                 "and saving would replace its backup with an incomplete copy", slot);
        return ESP_ERR_INVALID_STATE;
    }
    ESP_LOGI(TAG, "saving bonds for slot %u", slot);
    return copy_nvs_namespace(NIMBLE_BOND_NS, slot_ns_name(slot));
}

esp_err_t nvs_bond_manager_set_slot_mac(uint8_t slot)
{
    uint8_t mac[6];
    esp_err_t err = esp_read_mac(mac, ESP_MAC_BASE);
    if (err != ESP_OK) return err;

    mac[5] = (mac[5] & 0xF0) | (slot & 0x0F);
    err = esp_base_mac_addr_set(mac);
    if (err != ESP_OK) return err;

    /* IDF v5.5.7 esp_hw_support/mac_addr.c caches ESP_MAC_BT separately in
     * s_mac_table. Refresh it with generate_mac()'s S3 offset on slot changes. */
    uint8_t bt_mac[6];
    memcpy(bt_mac, mac, sizeof(bt_mac));
#if CONFIG_ESP_MAC_UNIVERSAL_MAC_ADDRESSES_FOUR
    bt_mac[5] += 2;
#else
    bt_mac[5] += 1;
#endif
    err = esp_iface_mac_addr_set(bt_mac, ESP_MAC_BT);

    ESP_LOGI(TAG, "slot %u MAC: %02x:%02x:%02x:%02x:%02x:%02x",
             slot, mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]);
    return err;
}
