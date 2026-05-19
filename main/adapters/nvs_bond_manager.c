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
#define NIMBLE_BOND_NS   "nimble_bond"
#define NVS_PARTITION    "nvs"

static const char *slot_ns_name(uint8_t slot)
{
    static char buf[16];
    snprintf(buf, sizeof(buf), "ble_bond_%u", slot);
    return buf;
}

/* Copy all entries from one NVS namespace to another.
 * Destination is erased first. If source doesn't exist, destination is left empty. */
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

    int count = 0;
    while (err == ESP_OK) {
        nvs_entry_info_t info;
        nvs_entry_info(it, &info);

        switch (info.type) {
        case NVS_TYPE_U8: {
            uint8_t v;
            if (nvs_get_u8(src_h, info.key, &v) == ESP_OK)
                nvs_set_u8(dst_h, info.key, v);
            break;
        }
        case NVS_TYPE_I8: {
            int8_t v;
            if (nvs_get_i8(src_h, info.key, &v) == ESP_OK)
                nvs_set_i8(dst_h, info.key, v);
            break;
        }
        case NVS_TYPE_U16: {
            uint16_t v;
            if (nvs_get_u16(src_h, info.key, &v) == ESP_OK)
                nvs_set_u16(dst_h, info.key, v);
            break;
        }
        case NVS_TYPE_I16: {
            int16_t v;
            if (nvs_get_i16(src_h, info.key, &v) == ESP_OK)
                nvs_set_i16(dst_h, info.key, v);
            break;
        }
        case NVS_TYPE_U32: {
            uint32_t v;
            if (nvs_get_u32(src_h, info.key, &v) == ESP_OK)
                nvs_set_u32(dst_h, info.key, v);
            break;
        }
        case NVS_TYPE_I32: {
            int32_t v;
            if (nvs_get_i32(src_h, info.key, &v) == ESP_OK)
                nvs_set_i32(dst_h, info.key, v);
            break;
        }
        case NVS_TYPE_U64: {
            uint64_t v;
            if (nvs_get_u64(src_h, info.key, &v) == ESP_OK)
                nvs_set_u64(dst_h, info.key, v);
            break;
        }
        case NVS_TYPE_I64: {
            int64_t v;
            if (nvs_get_i64(src_h, info.key, &v) == ESP_OK)
                nvs_set_i64(dst_h, info.key, v);
            break;
        }
        case NVS_TYPE_STR: {
            size_t len = 0;
            if (nvs_get_str(src_h, info.key, NULL, &len) == ESP_OK) {
                char *buf = malloc(len);
                if (buf && nvs_get_str(src_h, info.key, buf, &len) == ESP_OK)
                    nvs_set_str(dst_h, info.key, buf);
                free(buf);
            }
            break;
        }
        case NVS_TYPE_BLOB: {
            size_t len = 0;
            if (nvs_get_blob(src_h, info.key, NULL, &len) == ESP_OK && len > 0) {
                uint8_t *buf = malloc(len);
                if (buf && nvs_get_blob(src_h, info.key, buf, &len) == ESP_OK)
                    nvs_set_blob(dst_h, info.key, buf, len);
                free(buf);
            }
            break;
        }
        default:
            ESP_LOGW(TAG, "unknown NVS type %d for key '%s'", info.type, info.key);
            break;
        }

        count++;
        err = nvs_entry_next(&it);
    }
    nvs_release_iterator(it);

    nvs_commit(dst_h);
    nvs_close(src_h);
    nvs_close(dst_h);

    ESP_LOGI(TAG, "copied %d entries: '%s' -> '%s'", count, src_ns, dst_ns);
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
