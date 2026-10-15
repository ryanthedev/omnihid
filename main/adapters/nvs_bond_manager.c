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

/* Copy all entries from one NVS namespace to another.
 * Destination is erased first. If source doesn't exist, destination is left empty.
 *
 * Every entry's read and write is checked. These namespaces hold pairing keys,
 * and a key that silently fails to copy is a pairing the board loses while the
 * computer keeps it -- the link then dies with "key missing" on the next
 * connect. This used to count entries visited rather than entries written, so
 * a save that dropped 7 of 8 keys still logged "copied 8". Any failure is
 * logged by key and returned. */
static esp_err_t copy_nvs_namespace(const char *src_ns, const char *dst_ns)
{
    nvs_handle_t dst_h;
    esp_err_t err;

    err = nvs_open(dst_ns, NVS_READWRITE, &dst_h);
    if (err != ESP_OK) {
        ESP_LOGE(TAG, "open dst '%s' failed: %s", dst_ns, esp_err_to_name(err));
        return err;
    }
    nvs_erase_all(dst_h);

    nvs_handle_t src_h;
    err = nvs_open(src_ns, NVS_READONLY, &src_h);
    if (err == ESP_ERR_NVS_NOT_FOUND) {
        ESP_LOGI(TAG, "src '%s' empty — dst '%s' cleared", src_ns, dst_ns);
        nvs_commit(dst_h);
        nvs_close(dst_h);
        return ESP_OK;
    }
    if (err != ESP_OK) {
        ESP_LOGE(TAG, "open src '%s' failed: %s", src_ns, esp_err_to_name(err));
        nvs_commit(dst_h);
        nvs_close(dst_h);
        return err;
    }

    nvs_iterator_t it = NULL;
    err = nvs_entry_find(NVS_PARTITION, src_ns, NVS_TYPE_ANY, &it);

    int copied = 0;
    int failed = 0;
    esp_err_t first_err = ESP_OK;
    while (err == ESP_OK) {
        nvs_entry_info_t info;
        nvs_entry_info(it, &info);

        esp_err_t e = copy_entry(src_h, dst_h, &info);
        if (e == ESP_OK) {
            copied++;
        } else {
            failed++;
            if (first_err == ESP_OK) first_err = e;
            ESP_LOGE(TAG, "copy '%s' -> '%s': key '%s' (type 0x%02x) failed: %s",
                     src_ns, dst_ns, info.key, info.type, esp_err_to_name(e));
        }
        err = nvs_entry_next(&it);
    }
    nvs_release_iterator(it);

    esp_err_t cerr = nvs_commit(dst_h);
    if (cerr != ESP_OK && first_err == ESP_OK) first_err = cerr;
    nvs_close(src_h);
    nvs_close(dst_h);

    if (first_err != ESP_OK) {
        ESP_LOGE(TAG, "copied %d of %d entries: '%s' -> '%s' (%s)",
                 copied, copied + failed, src_ns, dst_ns, esp_err_to_name(first_err));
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
    return copy_nvs_namespace(slot_ns_name(slot), NIMBLE_BOND_NS);
}

esp_err_t nvs_bond_manager_save_bonds(uint8_t slot)
{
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

    ESP_LOGI(TAG, "slot %u MAC: %02x:%02x:%02x:%02x:%02x:%02x",
             slot, mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]);
    return err;
}
