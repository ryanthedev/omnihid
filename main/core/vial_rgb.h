#pragma once

#include <stdbool.h>
#include <stdint.h>

enum {
    VIAL_RGB_USAGE_PAGE = 0xFF60,
    VIAL_RGB_PACKET_SIZE = 32,
    VIA_ID_LIGHTING_SET_VALUE = 0x07,
    VIA_ID_LIGHTING_GET_VALUE = 0x08,
    VIALRGB_CMD_GET_MODE = 0x41,
    VIALRGB_CMD_SET_MODE = 0x41,
    VIALRGB_EFFECT_OFF = 0,
    VIALRGB_EFFECT_SOLID_COLOR = 2,
};

typedef struct {
    uint16_t mode;
    uint8_t speed;
    uint8_t hue;
    uint8_t sat;
    uint8_t val;
} vial_rgb_state_t;

void vial_rgb_build_get_mode(uint8_t pkt[VIAL_RGB_PACKET_SIZE]);
bool vial_rgb_parse_get_mode(const uint8_t pkt[VIAL_RGB_PACKET_SIZE], vial_rgb_state_t *out);
void vial_rgb_build_set_mode(uint8_t pkt[VIAL_RGB_PACKET_SIZE], const vial_rgb_state_t *state);
vial_rgb_state_t vial_rgb_slot_flash_state(uint8_t slot);
vial_rgb_state_t vial_rgb_off_state(void);
