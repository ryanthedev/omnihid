/*
 * test_nvs_bond_manager.c -- Unity tests for NVS bond manager.
 *
 * Tests cover: get_active_slot bounds checking, set_active_slot success/failure,
 * restore_bonds/save_bonds delegation, set_slot_mac address derivation.
 *
 * Mock strategy: provide mock implementations of NVS and MAC functions with
 * configurable return values and call tracking. The bond manager .c file
 * is #included directly to test its static helpers.
 */

#include <stdint.h>
#include <string.h>
#include <stdio.h>
#include <stdlib.h>

/* ---- Mock NVS implementation ---- */

/* Track NVS calls for assertions */
static int mock_nvs_open_calls = 0;
static int mock_nvs_close_calls = 0;
static int mock_nvs_commit_calls = 0;
static int mock_nvs_erase_all_calls = 0;
static int mock_nvs_set_u8_calls = 0;
static int mock_nvs_get_u8_calls = 0;

/* Configurable return values */
static int mock_nvs_open_return = 0;       /* ESP_OK */
static int mock_nvs_set_u8_return = 0;
static int mock_nvs_commit_return = 0;

/* Simulated stored slot value for get_active_slot */
static uint8_t mock_stored_slot = 0;
static int mock_nvs_get_u8_return = 0;

/* Last values passed to set_u8 */
static char mock_set_u8_last_key[16] = {0};
static uint8_t mock_set_u8_last_val = 0;

/* Last namespace passed to nvs_open */
static char mock_nvs_open_last_ns[32] = {0};
static int mock_nvs_open_last_mode = 0;

/* Track entry_find for copy_nvs_namespace */
static int mock_entry_find_return = 0x105; /* ESP_ERR_NVS_NOT_FOUND by default */

/* A small namespace-aware NVS fake, so a copy can be compared with what the
 * destination already holds.
 *
 * Source entries: the first namespace opened READONLY that holds nothing yet is
 * seeded with mock_entries blobs, keys "k0".."kN", each 16 bytes of value
 * blob_byte(i) -- so setting mock_entries before a save or restore gives that
 * copy a source. Every other namespace starts empty unless a test seeds it.
 * Writes land in the store; erase_all empties it.
 *
 * A read or write of key "k<i>" fails when i matches the *_fail_at value (-1:
 * never). When mock_relist_entries >= 0, a listing of a namespace this test
 * has written to sees only that many entries (the copy's read-back). */
#define FAKE_NS_MAX   8
#define FAKE_ENT_MAX  70
#define FAKE_VAL_MAX  32
typedef struct {
    char     key[16];
    int      type;
    uint8_t  val[FAKE_VAL_MAX];
    size_t   len;
} fake_entry_t;
typedef struct {
    char         name[16];
    int          used;
    int          seeded;     /* materialised: either seeded or written to */
    int          written;
    int          n;
    fake_entry_t e[FAKE_ENT_MAX];
} fake_ns_t;
static fake_ns_t fake_ns[FAKE_NS_MAX];
static char      fake_handle_ns[256][16];

static int mock_entries = 0;
static int mock_relist_entries = -1;
static int mock_entry_total = 0;
static int mock_entry_pos = 0;
static fake_ns_t *mock_iter_ns = NULL;
static int mock_find_calls = 0;
static int mock_iterating = 0;
static int mock_wrote_while_iterating = 0;
static int mock_get_blob_fail_at = -1;
static int mock_get_blob_fail_times = 1000;   /* how many times that read fails */
static int mock_set_blob_fail_at = -1;
static int mock_set_blob_calls = 0;
static int mock_get_blob_calls = 0;

static uint8_t blob_byte(int i) { return (uint8_t)(0xA0 + i); }

static fake_ns_t *fake_find(const char *name, int create)
{
    for (int i = 0; i < FAKE_NS_MAX; i++)
        if (fake_ns[i].used && strcmp(fake_ns[i].name, name) == 0) return &fake_ns[i];
    if (!create) return NULL;
    for (int i = 0; i < FAKE_NS_MAX; i++) {
        if (!fake_ns[i].used) {
            memset(&fake_ns[i], 0, sizeof(fake_ns[i]));
            fake_ns[i].used = 1;
            strncpy(fake_ns[i].name, name, sizeof(fake_ns[i].name) - 1);
            return &fake_ns[i];
        }
    }
    return NULL;
}

static fake_entry_t *fake_entry(fake_ns_t *ns, const char *key)
{
    for (int i = 0; i < ns->n; i++)
        if (strcmp(ns->e[i].key, key) == 0) return &ns->e[i];
    return NULL;
}

/* Put (or overwrite) one blob in a namespace. Tests use it to pre-seed. */
static void fake_put(fake_ns_t *ns, const char *key, int type, const void *val, size_t len)
{
    fake_entry_t *e = fake_entry(ns, key);
    if (!e) e = &ns->e[ns->n++];
    memset(e, 0, sizeof(*e));
    strncpy(e->key, key, sizeof(e->key) - 1);
    e->type = type;
    e->len  = len;
    memcpy(e->val, val, len);
    ns->seeded = 1;
}

/* Seed a namespace with the same "k0".."k<n-1>" blobs a source gets. */
static void fake_seed(const char *name, int n)
{
    fake_ns_t *ns = fake_find(name, 1);
    for (int i = 0; i < n; i++) {
        char key[16];
        uint8_t v[16];
        snprintf(key, sizeof(key), "k%d", i);
        memset(v, blob_byte(i), sizeof(v));
        fake_put(ns, key, 0x42 /* NVS_TYPE_BLOB */, v, sizeof(v));
    }
    ns->seeded = 1;
}

static fake_ns_t *fake_ns_of(uint32_t h) { return fake_find(fake_handle_ns[h & 0xFF], 1); }

/* Handle counter */
static uint32_t mock_handle_counter = 1;

/* esp_err.h definitions (must match what nvs_bond_manager.c expects) */
typedef int esp_err_t;
#define ESP_OK                 0
#define ESP_FAIL               (-1)
#define ESP_ERR_NVS_NOT_FOUND  0x1102
#define ESP_ERR_NO_MEM         0x101
#define ESP_ERR_NOT_SUPPORTED  0x106
#define ESP_ERR_INVALID_STATE  0x103

/* esp_log.h mock */
#define ESP_LOGE(tag, ...) do { if(0) printf(__VA_ARGS__); } while(0)
#define ESP_LOGW(tag, ...) do { if(0) printf(__VA_ARGS__); } while(0)
#define ESP_LOGI(tag, ...) do { if(0) printf(__VA_ARGS__); } while(0)
#define ESP_LOGD(tag, ...) do { if(0) printf(__VA_ARGS__); } while(0)

static inline const char *esp_err_to_name(esp_err_t err) { (void)err; return "MOCK"; }

/* Guard real esp headers -- we define everything inline */
#define MOCK_ESP_ERR_H
#define MOCK_ESP_LOG_H

/* NVS types */
typedef uint32_t nvs_handle_t;
typedef void *nvs_iterator_t;

typedef enum {
    NVS_TYPE_U8   = 0x01,
    NVS_TYPE_I8   = 0x11,
    NVS_TYPE_U16  = 0x02,
    NVS_TYPE_I16  = 0x12,
    NVS_TYPE_U32  = 0x04,
    NVS_TYPE_I32  = 0x14,
    NVS_TYPE_U64  = 0x08,
    NVS_TYPE_I64  = 0x18,
    NVS_TYPE_STR  = 0x21,
    NVS_TYPE_BLOB = 0x42,
    NVS_TYPE_ANY  = 0xFF,
} nvs_type_t;

typedef struct {
    char key[16];
    nvs_type_t type;
} nvs_entry_info_t;

#define NVS_READONLY  0
#define NVS_READWRITE 1

static int fail_alloc, fail_data_read;
static esp_err_t source_error, destination_error, erase_error;

static void *test_alloc(size_t size)
{
    if (fail_alloc > 0 && --fail_alloc == 0) return NULL;
    return malloc(size);
}

/* NVS function implementations */
esp_err_t nvs_open(const char *ns, int open_mode, nvs_handle_t *out_handle)
{
    mock_nvs_open_calls++;
    strncpy(mock_nvs_open_last_ns, ns, sizeof(mock_nvs_open_last_ns) - 1);
    mock_nvs_open_last_mode = open_mode;
    if (mock_nvs_open_return != ESP_OK) return mock_nvs_open_return;
    if (open_mode == NVS_READONLY && source_error) return source_error;
    if (open_mode == NVS_READWRITE && destination_error) return destination_error;
    *out_handle = mock_handle_counter++;
    strncpy(fake_handle_ns[*out_handle & 0xFF], ns, 15);
    fake_ns_t *f = fake_find(ns, 1);
    if (open_mode == 0 /* NVS_READONLY */ && !f->seeded && mock_entries > 0)
        fake_seed(ns, mock_entries);
    return ESP_OK;
}

void nvs_close(nvs_handle_t h) { (void)h; mock_nvs_close_calls++; }

esp_err_t nvs_commit(nvs_handle_t h) { (void)h; mock_nvs_commit_calls++; return mock_nvs_commit_return; }

esp_err_t nvs_erase_all(nvs_handle_t h)
{
    mock_nvs_erase_all_calls++;
    if (erase_error) return erase_error;
    fake_ns_t *ns = fake_ns_of(h);
    ns->n = 0;
    ns->seeded = 1;
    ns->written = 1;
    return ESP_OK;
}

esp_err_t nvs_get_u8(nvs_handle_t h, const char *key, uint8_t *out)
{
    (void)h; (void)key;
    mock_nvs_get_u8_calls++;
    if (mock_nvs_get_u8_return != ESP_OK) return mock_nvs_get_u8_return;
    if (strcmp(key, "scalar") == 0) {
        fake_entry_t *entry = fake_entry(fake_ns_of(h), key);
        if (!entry || entry->type != NVS_TYPE_U8) return ESP_ERR_NVS_NOT_FOUND;
        *out = entry->val[0];
        return ESP_OK;
    }
    *out = mock_stored_slot;
    return ESP_OK;
}

esp_err_t nvs_set_u8(nvs_handle_t h, const char *key, uint8_t val)
{
    (void)h;
    mock_nvs_set_u8_calls++;
    strncpy(mock_set_u8_last_key, key, sizeof(mock_set_u8_last_key) - 1);
    mock_set_u8_last_val = val;
    if (strcmp(key, "scalar") == 0 && mock_nvs_set_u8_return == ESP_OK)
        fake_put(fake_ns_of(h), key, NVS_TYPE_U8, &val, sizeof(val));
    return mock_nvs_set_u8_return;
}

#define FAKE_SCALAR(suffix, type_name, kind)                                \
    esp_err_t nvs_get_##suffix(nvs_handle_t h, const char *key, type_name *v) \
    {                                                                        \
        fake_entry_t *e = fake_entry(fake_ns_of(h), key);                    \
        if (!e || e->type != kind || e->len != sizeof(*v))                   \
            return ESP_ERR_NVS_NOT_FOUND;                                    \
        memcpy(v, e->val, sizeof(*v));                                       \
        return ESP_OK;                                                       \
    }                                                                        \
    esp_err_t nvs_set_##suffix(nvs_handle_t h, const char *key, type_name v)   \
    {                                                                        \
        fake_put(fake_ns_of(h), key, kind, &v, sizeof(v));                    \
        return ESP_OK;                                                       \
    }

FAKE_SCALAR(i8, int8_t, NVS_TYPE_I8)
FAKE_SCALAR(u16, uint16_t, NVS_TYPE_U16)
FAKE_SCALAR(i16, int16_t, NVS_TYPE_I16)
FAKE_SCALAR(u32, uint32_t, NVS_TYPE_U32)
FAKE_SCALAR(i32, int32_t, NVS_TYPE_I32)
FAKE_SCALAR(u64, uint64_t, NVS_TYPE_U64)
FAKE_SCALAR(i64, int64_t, NVS_TYPE_I64)
#undef FAKE_SCALAR

esp_err_t nvs_get_str(nvs_handle_t h, const char *key, char *out, size_t *len)
{
    fake_entry_t *e = fake_entry(fake_ns_of(h), key);
    if (!e || e->type != NVS_TYPE_STR) return ESP_ERR_NVS_NOT_FOUND;
    if (out) {
        if (fail_data_read || *len < e->len) return ESP_FAIL;
        memcpy(out, e->val, e->len);
    }
    *len = e->len;
    return ESP_OK;
}

esp_err_t nvs_set_str(nvs_handle_t h, const char *key, const char *val)
{
    fake_put(fake_ns_of(h), key, NVS_TYPE_STR, val, strlen(val) + 1);
    return ESP_OK;
}

esp_err_t nvs_get_blob(nvs_handle_t h, const char *key, void *out, size_t *len)
{
    mock_get_blob_calls++;
    if (atoi(key + 1) == mock_get_blob_fail_at && mock_get_blob_fail_times > 0) {
        mock_get_blob_fail_times--;
        return ESP_FAIL;
    }
    fake_entry_t *e = fake_entry(fake_ns_of(h), key);
    if (!e || e->type != NVS_TYPE_BLOB) return ESP_ERR_NVS_NOT_FOUND;
    if (out) {
        if (fail_data_read || *len < e->len) return ESP_FAIL;
        memcpy(out, e->val, e->len);
    }
    *len = e->len;
    return ESP_OK;
}
esp_err_t nvs_set_blob(nvs_handle_t h, const char *key, const void *val, size_t len)
{
    mock_set_blob_calls++;
    if (mock_iterating) mock_wrote_while_iterating = 1;
    if (atoi(key + 1) == mock_set_blob_fail_at) return ESP_FAIL;
    fake_ns_t *ns = fake_ns_of(h);
    fake_put(ns, key, NVS_TYPE_BLOB, val, len <= FAKE_VAL_MAX ? len : FAKE_VAL_MAX);
    ns->written = 1;
    return ESP_OK;
}

esp_err_t nvs_entry_find(const char *partition, const char *ns, nvs_type_t type,
                          nvs_iterator_t *it) {
    (void)partition; (void)type; (void)it;
    mock_find_calls++;
    mock_entry_pos = 0;
    mock_iter_ns = fake_find(ns, 1);
    mock_entry_total = mock_iter_ns->n;
    if (mock_iter_ns->written && mock_relist_entries >= 0 &&
        mock_relist_entries < mock_entry_total)
        mock_entry_total = mock_relist_entries;
    if (mock_entry_total > 0) { mock_iterating = 1; return ESP_OK; }
    return mock_entry_find_return;
}
esp_err_t nvs_entry_info(nvs_iterator_t it, nvs_entry_info_t *info)
{
    (void)it;
    const fake_entry_t *e = &mock_iter_ns->e[mock_entry_pos];
    memset(info->key, 0, sizeof(info->key));
    strncpy(info->key, e->key, sizeof(info->key) - 1);
    info->type = (nvs_type_t)e->type;
    return ESP_OK;
}
esp_err_t nvs_entry_next(nvs_iterator_t *it)
{
    (void)it;
    if (++mock_entry_pos < mock_entry_total) return ESP_OK;
    mock_iterating = 0;
    return ESP_ERR_NVS_NOT_FOUND;
}
void nvs_release_iterator(nvs_iterator_t it) { (void)it; mock_iterating = 0; }

/* ---- Mock esp_mac.h ---- */
#define ESP_MAC_BASE 0
#define ESP_MAC_BT 1
#define CONFIG_ESP_MAC_UNIVERSAL_MAC_ADDRESSES_FOUR 1
static uint8_t bt_mac[6];
esp_err_t esp_iface_mac_addr_set(const uint8_t *mac, int type)
{
    if (type != ESP_MAC_BT) return ESP_FAIL;
    memcpy(bt_mac, mac, sizeof(bt_mac));
    return ESP_OK;
}

static uint8_t mock_base_mac[6] = {0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xF0};
static int mock_read_mac_return = 0;
static int mock_read_mac_calls = 0;
static uint8_t mock_set_mac_last[6] = {0};
static int mock_set_mac_calls = 0;
static int mock_set_mac_return = 0;

esp_err_t esp_read_mac(uint8_t *mac, int type)
{
    (void)type;
    mock_read_mac_calls++;
    if (mock_read_mac_return != ESP_OK) return mock_read_mac_return;
    memcpy(mac, mock_base_mac, 6);
    return ESP_OK;
}

esp_err_t esp_base_mac_addr_set(const uint8_t *mac)
{
    mock_set_mac_calls++;
    memcpy(mock_set_mac_last, mac, 6);
    return mock_set_mac_return;
}

/* Guard the real headers so the #includes in the .c file are no-ops */
#define MOCK_NVS_H
#define MOCK_ESP_MAC_H

/* Guard hid_event.h -- it's included from nvs_bond_manager.c but we need it from main/ */

/* ---- Include the source under test ---- */
#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Wunused-parameter"
#define malloc test_alloc
#include "checked_format.h"
#include "adapters/nvs_bond_manager.c"
#undef snprintf
#undef malloc
#pragma GCC diagnostic pop

/* ---- Unity ---- */
#include "unity.h"

/* ---- Unity hooks ---- */

void setUp(void)
{
    fail_alloc = fail_data_read = 0;
    source_error = destination_error = erase_error = ESP_OK;
    mock_nvs_open_calls    = 0;
    mock_nvs_close_calls   = 0;
    mock_nvs_commit_calls  = 0;
    mock_nvs_erase_all_calls = 0;
    mock_nvs_set_u8_calls  = 0;
    mock_nvs_get_u8_calls  = 0;
    mock_nvs_open_return   = ESP_OK;
    mock_nvs_set_u8_return = ESP_OK;
    mock_nvs_commit_return = ESP_OK;
    mock_nvs_get_u8_return = ESP_OK;
    mock_stored_slot       = 0;
    mock_entry_find_return = ESP_ERR_NVS_NOT_FOUND;
    mock_entries           = 0;
    mock_relist_entries    = -1;
    mock_entry_total       = 0;
    mock_entry_pos         = 0;
    mock_find_calls        = 0;
    mock_iterating         = 0;
    mock_wrote_while_iterating = 0;
    mock_get_blob_fail_at  = -1;
    mock_get_blob_fail_times = 1000;
    s_protected_slot       = -1;
    mock_set_blob_fail_at  = -1;
    mock_set_blob_calls    = 0;
    mock_get_blob_calls    = 0;
    mock_iter_ns           = NULL;
    memset(fake_ns, 0, sizeof(fake_ns));
    memset(fake_handle_ns, 0, sizeof(fake_handle_ns));
    mock_handle_counter    = 1;
    mock_read_mac_return   = ESP_OK;
    mock_read_mac_calls    = 0;
    mock_set_mac_calls     = 0;
    mock_set_mac_return    = ESP_OK;
    memset(mock_nvs_open_last_ns, 0, sizeof(mock_nvs_open_last_ns));
    memset(mock_set_u8_last_key, 0, sizeof(mock_set_u8_last_key));
    memcpy(mock_base_mac, (uint8_t[]){0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xF0}, 6);
}

void tearDown(void) { }

/* ==================================================================
 * GET_ACTIVE_SLOT TESTS
 * ================================================================== */

/* Normal read: slot stored in NVS is returned */
void test_get_active_slot_returns_stored_value(void)
{
    mock_stored_slot = 2;
    uint8_t slot = nvs_bond_manager_get_active_slot();
    TEST_ASSERT_EQUAL(2, slot);
}

/* Slot 0 is valid */
void test_get_active_slot_returns_zero(void)
{
    mock_stored_slot = 0;
    uint8_t slot = nvs_bond_manager_get_active_slot();
    TEST_ASSERT_EQUAL(0, slot);
}

/* Slot 3 is valid (MAX_TARGETS - 1) */
void test_get_active_slot_returns_max_valid(void)
{
    mock_stored_slot = 3;
    uint8_t slot = nvs_bond_manager_get_active_slot();
    TEST_ASSERT_EQUAL(3, slot);
}

/* Bounds check: slot >= MAX_TARGETS returns 0 */
void test_get_active_slot_bounds_check_4(void)
{
    mock_stored_slot = 4; /* OMNIHID_MAX_TARGETS = 4 */
    uint8_t slot = nvs_bond_manager_get_active_slot();
    TEST_ASSERT_EQUAL(0, slot);
}

void test_get_active_slot_bounds_check_255(void)
{
    mock_stored_slot = 255;
    uint8_t slot = nvs_bond_manager_get_active_slot();
    TEST_ASSERT_EQUAL(0, slot);
}

/* NVS open fails: should return 0 (default) */
void test_get_active_slot_nvs_open_fails(void)
{
    mock_nvs_open_return = ESP_FAIL;
    uint8_t slot = nvs_bond_manager_get_active_slot();
    TEST_ASSERT_EQUAL(0, slot);
}

/* NVS get_u8 fails: slot stays at 0 (initialized value) */
void test_get_active_slot_nvs_get_fails(void)
{
    mock_nvs_get_u8_return = ESP_FAIL;
    uint8_t slot = nvs_bond_manager_get_active_slot();
    TEST_ASSERT_EQUAL(0, slot);
}

/* ==================================================================
 * SET_ACTIVE_SLOT TESTS
 * ================================================================== */

void test_set_active_slot_success(void)
{
    esp_err_t err = nvs_bond_manager_set_active_slot(2);
    TEST_ASSERT_EQUAL(ESP_OK, err);
    TEST_ASSERT_EQUAL(1, mock_nvs_set_u8_calls);
    TEST_ASSERT_EQUAL(2, mock_set_u8_last_val);
    TEST_ASSERT_EQUAL_STRING("active_slot", mock_set_u8_last_key);
    TEST_ASSERT_EQUAL(1, mock_nvs_commit_calls);
}

void test_set_active_slot_nvs_open_fails(void)
{
    mock_nvs_open_return = ESP_FAIL;
    esp_err_t err = nvs_bond_manager_set_active_slot(1);
    TEST_ASSERT_EQUAL(ESP_FAIL, err);
    TEST_ASSERT_EQUAL(0, mock_nvs_set_u8_calls);
}

void test_set_active_slot_nvs_set_fails(void)
{
    mock_nvs_set_u8_return = ESP_FAIL;
    esp_err_t err = nvs_bond_manager_set_active_slot(1);
    /* When set fails, commit should not return ESP_OK */
    TEST_ASSERT_NOT_EQUAL(ESP_OK, err);
}

void test_set_active_slot_nvs_commit_fails(void)
{
    mock_nvs_commit_return = ESP_FAIL;
    esp_err_t err = nvs_bond_manager_set_active_slot(1);
    TEST_ASSERT_EQUAL(ESP_FAIL, err);
}

/* ==================================================================
 * RESTORE_BONDS / SAVE_BONDS TESTS
 * ================================================================== */

/* restore_bonds opens the slot namespace and nimble_bond */
void test_restore_bonds_delegates_to_copy(void)
{
    esp_err_t err = nvs_bond_manager_restore_bonds(2);
    TEST_ASSERT_EQUAL(ESP_OK, err);
    /* copy_nvs_namespace opens dst then src */
    TEST_ASSERT_GREATER_THAN(0, mock_nvs_open_calls);
}

/* save_bonds opens nimble_bond and the slot namespace */
void test_save_bonds_delegates_to_copy(void)
{
    esp_err_t err = nvs_bond_manager_save_bonds(1);
    TEST_ASSERT_EQUAL(ESP_OK, err);
    TEST_ASSERT_GREATER_THAN(0, mock_nvs_open_calls);
}

/* restore_bonds when dst open fails */
void test_restore_bonds_open_fails(void)
{
    mock_nvs_open_return = ESP_FAIL;
    esp_err_t err = nvs_bond_manager_restore_bonds(0);
    TEST_ASSERT_NOT_EQUAL(ESP_OK, err);
}

/* save_bonds when dst open fails */
void test_save_bonds_open_fails(void)
{
    mock_nvs_open_return = ESP_FAIL;
    esp_err_t err = nvs_bond_manager_save_bonds(0);
    TEST_ASSERT_NOT_EQUAL(ESP_OK, err);
}

/* restore_bonds: when source namespace doesn't exist, dst is just cleared */
void test_restore_bonds_empty_source_clears_dst(void)
{
    /* The first nvs_open (for dst) returns OK, then entry_find returns NOT_FOUND
     * which means the src has no entries. This is the normal "empty source" path. */
    mock_entry_find_return = ESP_ERR_NVS_NOT_FOUND;

    esp_err_t err = nvs_bond_manager_restore_bonds(0);
    TEST_ASSERT_EQUAL(ESP_OK, err);
    /* Should have erased the destination */
    TEST_ASSERT_GREATER_THAN(0, mock_nvs_erase_all_calls);
}

/* ==================================================================
 * SET_SLOT_MAC TESTS
 * ================================================================== */

/* Normal: modifies low nibble of last MAC byte */
void test_set_slot_mac_modifies_low_nibble(void)
{
    mock_base_mac[5] = 0xF0; /* high nibble = 0xF, low nibble = 0 */

    esp_err_t err = nvs_bond_manager_set_slot_mac(2);

    TEST_ASSERT_EQUAL(ESP_OK, err);
    TEST_ASSERT_EQUAL(1, mock_set_mac_calls);
    /* slot 2: low nibble should be 2, high nibble preserved */
    TEST_ASSERT_EQUAL_HEX8(0xF2, mock_set_mac_last[5]);
    /* Other bytes unchanged */
    TEST_ASSERT_EQUAL_HEX8(0xAA, mock_set_mac_last[0]);
    TEST_ASSERT_EQUAL_HEX8(0xBB, mock_set_mac_last[1]);
}

void test_set_slot_mac_slot_0(void)
{
    mock_base_mac[5] = 0xAB;
    nvs_bond_manager_set_slot_mac(0);
    TEST_ASSERT_EQUAL_HEX8(0xA0, mock_set_mac_last[5]);
}

void test_set_slot_mac_slot_3(void)
{
    mock_base_mac[5] = 0xA0;
    nvs_bond_manager_set_slot_mac(3);
    TEST_ASSERT_EQUAL_HEX8(0xA3, mock_set_mac_last[5]);
}

/* esp_read_mac fails */
void test_set_slot_mac_read_mac_fails(void)
{
    mock_read_mac_return = ESP_FAIL;
    esp_err_t err = nvs_bond_manager_set_slot_mac(0);
    TEST_ASSERT_EQUAL(ESP_FAIL, err);
    TEST_ASSERT_EQUAL(0, mock_set_mac_calls);
}

/* ==================================================================
 * SLOT_NS_NAME TESTS
 * ================================================================== */

void test_slot_ns_name_format(void)
{
    /* slot_ns_name is a static function included from the .c file */
    const char *name = slot_ns_name(0);
    TEST_ASSERT_EQUAL_STRING("ble_bond_0", name);

    name = slot_ns_name(3);
    TEST_ASSERT_EQUAL_STRING("ble_bond_3", name);
}

/* ==================================================================
 * Test runner
 * ================================================================== */

/* ==================================================================
 * COPY -- a key that fails to copy must be reported, not counted
 * ================================================================== */

void test_copy_of_every_entry_succeeds(void)
{
    mock_entries = 8;
    TEST_ASSERT_EQUAL(ESP_OK, nvs_bond_manager_save_bonds(0));
    TEST_ASSERT_EQUAL_INT(8, mock_set_blob_calls);
}

/* The field failure: a save that kept 1 of 8 keys still logged "copied 8"
 * and returned ESP_OK, so nothing upstream could react. */
void test_copy_with_a_failed_write_returns_an_error(void)
{
    mock_entries = 8;
    mock_set_blob_fail_at = 3;
    TEST_ASSERT_NOT_EQUAL(ESP_OK, nvs_bond_manager_save_bonds(0));
    TEST_ASSERT_EQUAL_INT(8, mock_set_blob_calls);   /* the rest still copied */
}

void test_copy_with_a_failed_read_returns_an_error(void)
{
    mock_entries = 8;
    mock_get_blob_fail_at = 5;
    TEST_ASSERT_NOT_EQUAL(ESP_OK, nvs_bond_manager_save_bonds(0));
    TEST_ASSERT_EQUAL_INT(7, mock_set_blob_calls);   /* the unreadable one is skipped */
}

/* NVS locks per call, not per iteration: a write that triggers garbage
 * collection can end an iteration early as if it were done. The copy's own
 * writes must therefore never happen while an iterator is open. */
void test_copy_lists_the_source_before_writing(void)
{
    mock_entries = 8;
    TEST_ASSERT_EQUAL(ESP_OK, nvs_bond_manager_save_bonds(0));
    TEST_ASSERT_EQUAL_INT(0, mock_wrote_while_iterating);
}

void test_copy_whose_destination_comes_up_short_returns_an_error(void)
{
    mock_entries = 8;
    mock_relist_entries = 1;   /* the field failure: 8 written, 1 found */
    TEST_ASSERT_NOT_EQUAL(ESP_OK, nvs_bond_manager_save_bonds(0));
}

void test_copy_from_an_empty_source_clears_the_destination(void)
{
    mock_nvs_open_return = ESP_OK;
    mock_entries = 0;
    TEST_ASSERT_EQUAL(ESP_OK, nvs_bond_manager_restore_bonds(3));
    TEST_ASSERT_EQUAL_INT(1, mock_nvs_erase_all_calls);
    TEST_ASSERT_EQUAL_INT(0, mock_set_blob_calls);
}

void test_copy_with_a_failed_commit_returns_an_error(void)
{
    mock_entries = 2;
    mock_nvs_commit_return = ESP_FAIL;
    TEST_ASSERT_NOT_EQUAL(ESP_OK, nvs_bond_manager_save_bonds(0));
}

/* ==================================================================
 * BOOT-RESTORE GUARD -- a failed restore must not lead to a save over
 * the good backup
 * ================================================================== */

void test_restore_that_fails_once_is_retried(void)
{
    mock_entries = 8;
    mock_get_blob_fail_at = 2;
    mock_get_blob_fail_times = 1;
    TEST_ASSERT_EQUAL(ESP_OK, nvs_bond_manager_restore_bonds(0));
    TEST_ASSERT_EQUAL(ESP_OK, nvs_bond_manager_save_bonds(0));   /* not protected */
}

/* The field failure's second half: a short restore, then the next connect's
 * save replaced the 8-key backup with the 1 key that made it across. */
void test_failed_restore_blocks_saving_over_that_backup(void)
{
    mock_entries = 8;
    mock_get_blob_fail_at = 2;   /* fails every time */
    TEST_ASSERT_NOT_EQUAL(ESP_OK, nvs_bond_manager_restore_bonds(0));

    int erases = mock_nvs_erase_all_calls;
    int writes = mock_set_blob_calls;
    TEST_ASSERT_EQUAL(ESP_ERR_INVALID_STATE, nvs_bond_manager_save_bonds(0));
    TEST_ASSERT_EQUAL_INT(erases, mock_nvs_erase_all_calls);   /* backup untouched */
    TEST_ASSERT_EQUAL_INT(writes, mock_set_blob_calls);
}

void test_later_restore_unprotects_only_matching_slot(void)
{
    mock_entries = 8;
    mock_get_blob_fail_at = 2;
    TEST_ASSERT_NOT_EQUAL(ESP_OK, nvs_bond_manager_restore_bonds(0));
    mock_get_blob_fail_at = -1;
    TEST_ASSERT_EQUAL(ESP_OK, nvs_bond_manager_restore_bonds(1));
    TEST_ASSERT_EQUAL(ESP_ERR_INVALID_STATE, nvs_bond_manager_save_bonds(0));
    TEST_ASSERT_EQUAL(ESP_OK, nvs_bond_manager_restore_bonds(0));
    TEST_ASSERT_EQUAL(ESP_OK, nvs_bond_manager_save_bonds(0));
}

void test_slot_change_refreshes_cached_bt_mac(void)
{
    TEST_ASSERT_EQUAL(ESP_OK, nvs_bond_manager_set_slot_mac(3));
    TEST_ASSERT_EQUAL_HEX8(0xF5, bt_mac[5]);
    TEST_ASSERT_EQUAL(ESP_OK, nvs_bond_manager_set_slot_mac(0));
    TEST_ASSERT_EQUAL_HEX8(0xF2, bt_mac[5]);
}

void test_failed_restore_does_not_block_other_slots(void)
{
    mock_entries = 8;
    mock_get_blob_fail_at = 2;
    nvs_bond_manager_restore_bonds(0);
    mock_get_blob_fail_at = -1;
    TEST_ASSERT_EQUAL(ESP_OK, nvs_bond_manager_save_bonds(1));
}

void test_forget_lifts_the_protection(void)
{
    mock_entries = 8;
    mock_get_blob_fail_at = 2;
    nvs_bond_manager_restore_bonds(0);
    nvs_bond_manager_clear_bonds(0);
    mock_get_blob_fail_at = -1;
    TEST_ASSERT_EQUAL(ESP_OK, nvs_bond_manager_save_bonds(0));
}

/* ==================================================================
 * UNCHANGED BONDS -- a reconnect must not rewrite flash for nothing
 *
 * Every encrypted reconnect saves the bonds. Erase + rewrite + commit stalled
 * the NimBLE host task 70-100ms each time, though nothing had changed.
 * ================================================================== */

static void set_dst_blob(const char *ns, const char *key, uint8_t fill)
{
    uint8_t v[16];
    memset(v, fill, sizeof(v));
    fake_put(fake_find(ns, 1), key, NVS_TYPE_BLOB, v, sizeof(v));
}

void test_save_over_an_identical_backup_writes_nothing(void)
{
    mock_entries = 8;
    fake_seed("ble_bond_0", 8);
    TEST_ASSERT_EQUAL(ESP_OK, nvs_bond_manager_save_bonds(0));
    TEST_ASSERT_EQUAL_INT(0, mock_nvs_erase_all_calls);
    TEST_ASSERT_EQUAL_INT(0, mock_set_blob_calls);
    TEST_ASSERT_EQUAL_INT(0, mock_nvs_commit_calls);
    TEST_ASSERT_EQUAL_INT(mock_nvs_open_calls, mock_nvs_close_calls);  /* no handle leak */
}

void test_restore_into_an_identical_live_store_writes_nothing(void)
{
    mock_entries = 8;
    fake_seed("nimble_bond", 8);
    TEST_ASSERT_EQUAL(ESP_OK, nvs_bond_manager_restore_bonds(2));
    TEST_ASSERT_EQUAL_INT(0, mock_nvs_erase_all_calls);
    TEST_ASSERT_EQUAL_INT(0, mock_set_blob_calls);
    TEST_ASSERT_EQUAL_INT(0, mock_nvs_commit_calls);
}

/* NVS lists in storage order; the same entries in another order are equal. */
void test_identical_entries_in_another_order_still_match(void)
{
    mock_entries = 3;
    fake_ns_t *d = fake_find("ble_bond_0", 1);
    uint8_t v[16];
    for (int i = 2; i >= 0; i--) {
        char key[16];
        snprintf(key, sizeof(key), "k%d", i);
        memset(v, blob_byte(i), sizeof(v));
        fake_put(d, key, NVS_TYPE_BLOB, v, sizeof(v));
    }
    TEST_ASSERT_EQUAL(ESP_OK, nvs_bond_manager_save_bonds(0));
    TEST_ASSERT_EQUAL_INT(0, mock_set_blob_calls);
}

void test_a_changed_value_is_copied_and_verified(void)
{
    mock_entries = 8;
    fake_seed("ble_bond_0", 8);
    set_dst_blob("ble_bond_0", "k3", 0x00);    /* a re-pair changed one key */
    TEST_ASSERT_EQUAL(ESP_OK, nvs_bond_manager_save_bonds(0));
    TEST_ASSERT_EQUAL_INT(1, mock_nvs_erase_all_calls);
    TEST_ASSERT_EQUAL_INT(8, mock_set_blob_calls);
    TEST_ASSERT_EQUAL_INT(1, mock_nvs_commit_calls);
    fake_entry_t *e = fake_entry(fake_find("ble_bond_0", 0), "k3");
    TEST_ASSERT_NOT_NULL(e);
    TEST_ASSERT_EQUAL_HEX8(blob_byte(3), e->val[0]);   /* the new value landed */
}

void test_a_changed_value_whose_copy_comes_up_short_still_fails(void)
{
    mock_entries = 8;
    fake_seed("ble_bond_0", 8);
    set_dst_blob("ble_bond_0", "k3", 0x00);
    mock_relist_entries = 1;                    /* the read-back verify still runs */
    TEST_ASSERT_NOT_EQUAL(ESP_OK, nvs_bond_manager_save_bonds(0));
}

void test_a_value_of_another_length_is_copied(void)
{
    mock_entries = 4;
    fake_seed("ble_bond_0", 4);
    uint8_t v[8];
    memset(v, blob_byte(1), sizeof(v));         /* same prefix, shorter */
    fake_put(fake_find("ble_bond_0", 0), "k1", NVS_TYPE_BLOB, v, sizeof(v));
    TEST_ASSERT_EQUAL(ESP_OK, nvs_bond_manager_save_bonds(0));
    TEST_ASSERT_EQUAL_INT(4, mock_set_blob_calls);
}

void test_a_missing_entry_is_copied(void)
{
    mock_entries = 8;
    fake_seed("ble_bond_0", 7);
    TEST_ASSERT_EQUAL(ESP_OK, nvs_bond_manager_save_bonds(0));
    TEST_ASSERT_EQUAL_INT(1, mock_nvs_erase_all_calls);
    TEST_ASSERT_EQUAL_INT(8, mock_set_blob_calls);
}

void test_an_extra_entry_is_erased_by_the_copy(void)
{
    mock_entries = 4;
    fake_seed("ble_bond_0", 5);                 /* a bond the live store dropped */
    TEST_ASSERT_EQUAL(ESP_OK, nvs_bond_manager_save_bonds(0));
    TEST_ASSERT_EQUAL_INT(1, mock_nvs_erase_all_calls);
    TEST_ASSERT_EQUAL_INT(4, fake_find("ble_bond_0", 0)->n);
}

void test_a_renamed_key_is_copied(void)
{
    mock_entries = 3;
    fake_seed("ble_bond_0", 2);
    set_dst_blob("ble_bond_0", "k9", blob_byte(2));   /* same count, other key */
    TEST_ASSERT_EQUAL(ESP_OK, nvs_bond_manager_save_bonds(0));
    TEST_ASSERT_EQUAL_INT(3, mock_set_blob_calls);
    TEST_ASSERT_NULL(fake_entry(fake_find("ble_bond_0", 0), "k9"));
}

void test_a_key_of_another_type_is_copied(void)
{
    mock_entries = 2;
    fake_seed("ble_bond_0", 2);
    fake_put(fake_find("ble_bond_0", 0), "k1", NVS_TYPE_STR, "x", 2);
    TEST_ASSERT_EQUAL(ESP_OK, nvs_bond_manager_save_bonds(0));
    TEST_ASSERT_EQUAL_INT(2, mock_set_blob_calls);
    TEST_ASSERT_EQUAL_INT(NVS_TYPE_BLOB, fake_entry(fake_find("ble_bond_0", 0), "k1")->type);
}

/* A read that fails during the comparison is doubt, not a match: the full
 * copy runs, and its own checks decide the result. */
void test_a_failed_read_while_comparing_falls_through_to_the_copy(void)
{
    mock_entries = 8;
    fake_seed("ble_bond_0", 8);
    mock_get_blob_fail_at = 4;
    mock_get_blob_fail_times = 1;
    TEST_ASSERT_EQUAL(ESP_OK, nvs_bond_manager_save_bonds(0));
    TEST_ASSERT_EQUAL_INT(1, mock_nvs_erase_all_calls);
    TEST_ASSERT_EQUAL_INT(8, mock_set_blob_calls);
}

/* The comparison only reads. Nothing may be written while it lists dst. */
void test_comparing_never_writes_while_iterating(void)
{
    mock_entries = 8;
    fake_seed("ble_bond_0", 8);
    set_dst_blob("ble_bond_0", "k7", 0x11);
    TEST_ASSERT_EQUAL(ESP_OK, nvs_bond_manager_save_bonds(0));
    TEST_ASSERT_EQUAL_INT(0, mock_wrote_while_iterating);
}

static void test_settings_storage_and_failure_paths(void)
{
    mock_stored_slot = 13;
    TEST_ASSERT_EQUAL(13, nvs_bond_manager_get_scroll_level());
    TEST_ASSERT_EQUAL(13, nvs_bond_manager_get_mouse_sens());
    TEST_ASSERT_EQUAL(ESP_OK, nvs_bond_manager_set_scroll_level(17));
    TEST_ASSERT_EQUAL_STRING("scroll_lvl1", mock_set_u8_last_key);
    TEST_ASSERT_EQUAL(17, mock_set_u8_last_val);
    TEST_ASSERT_EQUAL(ESP_OK, nvs_bond_manager_set_mouse_sens(12));
    TEST_ASSERT_EQUAL_STRING("mouse_sens3", mock_set_u8_last_key);
    mock_nvs_set_u8_return = ESP_FAIL;
    TEST_ASSERT_EQUAL(ESP_FAIL, nvs_bond_manager_set_scroll_level(8));
    TEST_ASSERT_EQUAL(ESP_FAIL, nvs_bond_manager_set_mouse_sens(9));
    mock_nvs_open_return = ESP_ERR_NO_MEM;
    TEST_ASSERT_EQUAL(0, nvs_bond_manager_get_scroll_level());
    TEST_ASSERT_EQUAL(0, nvs_bond_manager_get_mouse_sens());
    TEST_ASSERT_EQUAL(ESP_ERR_NO_MEM, nvs_bond_manager_set_scroll_level(8));
    TEST_ASSERT_EQUAL(ESP_ERR_NO_MEM, nvs_bond_manager_set_mouse_sens(9));
    TEST_ASSERT_EQUAL(2, mock_nvs_commit_calls);
    mock_set_mac_return = ESP_FAIL;
    TEST_ASSERT_EQUAL(ESP_FAIL, nvs_bond_manager_set_slot_mac(1));
}

static void test_one_shot_requires_successful_persistence(void)
{
    mock_nvs_open_return = ESP_FAIL;
    TEST_ASSERT_FALSE(nvs_bond_manager_take_once("once"));
    mock_nvs_open_return = ESP_OK;
    mock_stored_slot = 1;
    TEST_ASSERT_FALSE(nvs_bond_manager_take_once("once"));
    TEST_ASSERT_EQUAL(0, mock_nvs_set_u8_calls);
    mock_stored_slot = 0;
    mock_nvs_set_u8_return = ESP_FAIL;
    TEST_ASSERT_FALSE(nvs_bond_manager_take_once("once"));
    TEST_ASSERT_EQUAL(0, mock_nvs_commit_calls);
    mock_nvs_set_u8_return = ESP_OK;
    mock_nvs_commit_return = ESP_FAIL;
    TEST_ASSERT_FALSE(nvs_bond_manager_take_once("once"));
    mock_nvs_commit_return = ESP_OK;
    TEST_ASSERT_TRUE(nvs_bond_manager_take_once("once"));
    TEST_ASSERT_EQUAL_STRING("once", mock_set_u8_last_key);
    TEST_ASSERT_EQUAL(1, mock_set_u8_last_val);
}

static void test_clear_inactive_preserves_live_store_and_protection(void)
{
    s_protected_slot = 0;
    fake_seed(NIMBLE_BOND_NS, 1);
    TEST_ASSERT_EQUAL(ESP_OK, nvs_bond_manager_clear_bonds(1));
    TEST_ASSERT_EQUAL(1, fake_find(NIMBLE_BOND_NS, 0)->n);
    TEST_ASSERT_EQUAL(0, s_protected_slot);
    destination_error = ESP_ERR_NVS_NOT_FOUND;
    TEST_ASSERT_EQUAL(ESP_OK, nvs_bond_manager_clear_bonds(1));
    destination_error = ESP_FAIL;
    TEST_ASSERT_EQUAL(ESP_FAIL, nvs_bond_manager_clear_bonds(1));
    destination_error = ESP_OK;
    erase_error = ESP_ERR_NO_MEM;
    TEST_ASSERT_EQUAL(ESP_ERR_NO_MEM, nvs_bond_manager_clear_bonds(1));
    TEST_ASSERT_EQUAL(1, mock_nvs_commit_calls);
}

static void test_copy_handles_missing_source_and_destination_faults(void)
{
    destination_error = ESP_FAIL;
    TEST_ASSERT_EQUAL(ESP_FAIL, copy_nvs_namespace("source", "dest"));
    TEST_ASSERT_EQUAL(1, mock_nvs_close_calls);
    source_error = ESP_ERR_NVS_NOT_FOUND;
    TEST_ASSERT_EQUAL(ESP_FAIL, copy_nvs_namespace("source", "dest"));
    TEST_ASSERT_EQUAL(1, mock_nvs_close_calls);
    destination_error = ESP_OK;
    fake_seed("dest", 1);
    erase_error = ESP_ERR_INVALID_STATE;
    TEST_ASSERT_EQUAL(erase_error, copy_nvs_namespace("source", "dest"));
    TEST_ASSERT_EQUAL(1, fake_find("dest", 0)->n);
    erase_error = ESP_OK;
    TEST_ASSERT_EQUAL(ESP_OK, copy_nvs_namespace("source", "dest"));
    TEST_ASSERT_EQUAL(0, fake_find("dest", 0)->n);
}

static void test_copy_capacity_and_first_error(void)
{
    fake_seed("source", COPY_MAX_ENTRIES + 1);
    fake_seed("dest", 1);
    TEST_ASSERT_EQUAL(ESP_ERR_NO_MEM, copy_nvs_namespace("source", "dest"));
    TEST_ASSERT_FALSE(mock_iterating);
    fail_alloc = 1;
    TEST_ASSERT_EQUAL(ESP_ERR_NO_MEM, copy_nvs_namespace("source", "dest"));
    TEST_ASSERT_EQUAL(0, mock_nvs_erase_all_calls);
    fake_find("source", 0)->n = 1;
    fail_alloc = 2;
    TEST_ASSERT_EQUAL(ESP_OK, copy_nvs_namespace("source", "dest"));
    TEST_ASSERT_EQUAL(1, mock_nvs_erase_all_calls);
    erase_error = ESP_ERR_INVALID_STATE;
    mock_get_blob_fail_at = 0;
    mock_nvs_commit_return = ESP_FAIL;
    TEST_ASSERT_EQUAL(erase_error, copy_nvs_namespace("source", "dest"));
}

static void test_copy_and_compare_scalar_types(void)
{
    const nvs_type_t kinds[] = { NVS_TYPE_U8, NVS_TYPE_I8, NVS_TYPE_U16, NVS_TYPE_I16,
                                 NVS_TYPE_U32, NVS_TYPE_I32, NVS_TYPE_U64, NVS_TYPE_I64 };
    nvs_handle_t a, b;
    TEST_ASSERT_EQUAL(ESP_OK, nvs_open("a", NVS_READWRITE, &a));
    TEST_ASSERT_EQUAL(ESP_OK, nvs_open("b", NVS_READWRITE, &b));
    const uint8_t bytes[] = { 0xff, 1, 2, 3, 4, 5, 6, 7 };
    for (unsigned i = 0; i < sizeof(kinds) / sizeof(kinds[0]); i++) {
        nvs_entry_info_t info = { .key = "scalar", .type = kinds[i] };
        size_t width = 1u << (i / 2);
        fake_ns_of(a)->n = fake_ns_of(b)->n = 0;
        TEST_ASSERT_FALSE(entry_equal(a, b, &info));
        TEST_ASSERT_EQUAL(ESP_ERR_NVS_NOT_FOUND, copy_entry(a, b, &info));
        fake_put(fake_ns_of(a), info.key, info.type, bytes, width);
        TEST_ASSERT_FALSE(entry_equal(a, b, &info));
        TEST_ASSERT_EQUAL(ESP_OK, copy_entry(a, b, &info));
        TEST_ASSERT_EQUAL_MEMORY(bytes, fake_ns_of(b)->e[0].val, width);
        TEST_ASSERT_TRUE(entry_equal(a, b, &info));
        fake_ns_of(b)->e[0].val[0] ^= 1;
        TEST_ASSERT_FALSE(entry_equal(a, b, &info));
    }
    nvs_entry_info_t unknown = { .key = "scalar", .type = NVS_TYPE_ANY };
    TEST_ASSERT_FALSE(entry_equal(a, b, &unknown));
    TEST_ASSERT_EQUAL(ESP_ERR_NOT_SUPPORTED, copy_entry(a, b, &unknown));
}

static void test_variable_values_allocation_and_second_read_faults(void)
{
    nvs_handle_t a, b;
    TEST_ASSERT_EQUAL(ESP_OK, nvs_open("a", NVS_READWRITE, &a));
    TEST_ASSERT_EQUAL(ESP_OK, nvs_open("b", NVS_READWRITE, &b));
    nvs_entry_info_t info = { .key = "k0", .type = NVS_TYPE_STR };
    TEST_ASSERT_EQUAL(ESP_ERR_NVS_NOT_FOUND, copy_entry(a, b, &info));
    for (int i = 0; i < 2; i++) {
        info.type = i ? NVS_TYPE_BLOB : NVS_TYPE_STR;
        fake_put(fake_ns_of(a), info.key, info.type, "abc", 4);
        TEST_ASSERT_FALSE(entry_equal(a, b, &info));
        fail_alloc = 1;
        TEST_ASSERT_EQUAL(ESP_ERR_NO_MEM, copy_entry(a, b, &info));
        fail_alloc = 1;
        TEST_ASSERT_FALSE(entry_equal(a, b, &info));
        fail_data_read = 1;
        TEST_ASSERT_EQUAL(ESP_FAIL, copy_entry(a, b, &info));
        TEST_ASSERT_FALSE(entry_equal(a, b, &info));
        fail_data_read = 0;
        TEST_ASSERT_EQUAL(ESP_OK, copy_entry(a, b, &info));
        TEST_ASSERT_TRUE(entry_equal(a, b, &info));
    }
    fake_put(fake_ns_of(a), info.key, info.type, "", 0);
    fake_put(fake_ns_of(b), info.key, info.type, "", 0);
    TEST_ASSERT_TRUE(entry_equal(a, b, &info));
    TEST_ASSERT_EQUAL(ESP_OK, copy_entry(a, b, &info));
}

int main(void)
{
    UNITY_BEGIN();
    RUN_TEST(test_settings_storage_and_failure_paths);
    RUN_TEST(test_one_shot_requires_successful_persistence);
    RUN_TEST(test_clear_inactive_preserves_live_store_and_protection);
    RUN_TEST(test_copy_handles_missing_source_and_destination_faults);
    RUN_TEST(test_copy_capacity_and_first_error);
    RUN_TEST(test_copy_and_compare_scalar_types);
    RUN_TEST(test_variable_values_allocation_and_second_read_faults);

    /* get_active_slot */
    RUN_TEST(test_get_active_slot_returns_stored_value);
    RUN_TEST(test_get_active_slot_returns_zero);
    RUN_TEST(test_get_active_slot_returns_max_valid);
    RUN_TEST(test_get_active_slot_bounds_check_4);
    RUN_TEST(test_get_active_slot_bounds_check_255);
    RUN_TEST(test_get_active_slot_nvs_open_fails);
    RUN_TEST(test_get_active_slot_nvs_get_fails);

    /* set_active_slot */
    RUN_TEST(test_set_active_slot_success);
    RUN_TEST(test_set_active_slot_nvs_open_fails);
    RUN_TEST(test_set_active_slot_nvs_set_fails);
    RUN_TEST(test_set_active_slot_nvs_commit_fails);

    /* restore/save bonds */
    RUN_TEST(test_restore_bonds_delegates_to_copy);
    RUN_TEST(test_save_bonds_delegates_to_copy);
    RUN_TEST(test_restore_bonds_open_fails);
    RUN_TEST(test_save_bonds_open_fails);
    RUN_TEST(test_copy_of_every_entry_succeeds);
    RUN_TEST(test_copy_with_a_failed_write_returns_an_error);
    RUN_TEST(test_copy_with_a_failed_read_returns_an_error);
    RUN_TEST(test_copy_with_a_failed_commit_returns_an_error);
    RUN_TEST(test_copy_lists_the_source_before_writing);
    RUN_TEST(test_copy_whose_destination_comes_up_short_returns_an_error);
    RUN_TEST(test_copy_from_an_empty_source_clears_the_destination);
    RUN_TEST(test_restore_that_fails_once_is_retried);
    RUN_TEST(test_failed_restore_blocks_saving_over_that_backup);
    RUN_TEST(test_failed_restore_does_not_block_other_slots);
    RUN_TEST(test_forget_lifts_the_protection);
    RUN_TEST(test_restore_bonds_empty_source_clears_dst);

    /* unchanged bonds are not rewritten */
    RUN_TEST(test_save_over_an_identical_backup_writes_nothing);
    RUN_TEST(test_restore_into_an_identical_live_store_writes_nothing);
    RUN_TEST(test_identical_entries_in_another_order_still_match);
    RUN_TEST(test_a_changed_value_is_copied_and_verified);
    RUN_TEST(test_a_changed_value_whose_copy_comes_up_short_still_fails);
    RUN_TEST(test_a_value_of_another_length_is_copied);
    RUN_TEST(test_a_missing_entry_is_copied);
    RUN_TEST(test_an_extra_entry_is_erased_by_the_copy);
    RUN_TEST(test_a_renamed_key_is_copied);
    RUN_TEST(test_a_key_of_another_type_is_copied);
    RUN_TEST(test_a_failed_read_while_comparing_falls_through_to_the_copy);
    RUN_TEST(test_comparing_never_writes_while_iterating);

    RUN_TEST(test_later_restore_unprotects_only_matching_slot);
    RUN_TEST(test_slot_change_refreshes_cached_bt_mac);
    /* set_slot_mac */
    RUN_TEST(test_set_slot_mac_modifies_low_nibble);
    RUN_TEST(test_set_slot_mac_slot_0);
    RUN_TEST(test_set_slot_mac_slot_3);
    RUN_TEST(test_set_slot_mac_read_mac_fails);

    /* slot_ns_name */
    RUN_TEST(test_slot_ns_name_format);

    return UNITY_END();
}
