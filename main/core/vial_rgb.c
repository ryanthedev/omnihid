#include "core/vial_rgb.h"
#include <string.h>

void vial_rgb_build_get_mode(uint8_t pkt[VIAL_RGB_PACKET_SIZE])
{
    memset(pkt, 0, VIAL_RGB_PACKET_SIZE);
    pkt[0] = VIA_ID_LIGHTING_GET_VALUE;
    pkt[1] = VIALRGB_CMD_GET_MODE;
}

bool vial_rgb_parse_get_mode(const uint8_t pkt[VIAL_RGB_PACKET_SIZE], vial_rgb_state_t *out)
{
    if (pkt[0] != VIA_ID_LIGHTING_GET_VALUE || pkt[1] != VIALRGB_CMD_GET_MODE) {
        return false;
    }
    out->mode = pkt[2] | (pkt[3] << 8);
    out->speed = pkt[4];
    out->hue = pkt[5];
    out->sat = pkt[6];
    out->val = pkt[7];
    return true;
}

/* Volatile SET only. Never persist a temporary color to EEPROM. */
void vial_rgb_build_set_mode(uint8_t pkt[VIAL_RGB_PACKET_SIZE], const vial_rgb_state_t *state)
{
    memset(pkt, 0, VIAL_RGB_PACKET_SIZE);
    pkt[0] = VIA_ID_LIGHTING_SET_VALUE;
    pkt[1] = VIALRGB_CMD_SET_MODE;
    pkt[2] = state->mode & 0xff;
    pkt[3] = state->mode >> 8;
    pkt[4] = state->speed;
    pkt[5] = state->hue;
    pkt[6] = state->sat;
    pkt[7] = state->val;
}

vial_rgb_state_t vial_rgb_slot_flash_state(uint8_t slot)
{
    static const uint8_t hues[] = {170, 85, 128, 205};
    return (vial_rgb_state_t){
        .mode = VIALRGB_EFFECT_SOLID_COLOR, .speed = 128,
        .hue = hues[slot % 4], .sat = 255, .val = 255,
    };
}

vial_rgb_state_t vial_rgb_off_state(void)
{
    return (vial_rgb_state_t){.mode = VIALRGB_EFFECT_OFF};
}
