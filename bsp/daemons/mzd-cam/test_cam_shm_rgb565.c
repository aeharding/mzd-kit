/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Host unit tests for Drive #5 lock-free 2-slot ping-pong 720x480 RGB565 camera SHM contract. */

#include "cam_shm_rgb565.h"

#include <assert.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static void test_shm_layout_and_header_contract(void) {
    assert(sizeof(CamProjectionHeader) == 64u);
    assert(offsetof(CamProjectionHeader, magic) == 0u);
    assert(offsetof(CamProjectionHeader, active) == 4u);
    assert(offsetof(CamProjectionHeader, frame_seq) == 8u);
    assert(offsetof(CamProjectionHeader, width) == 12u);
    assert(offsetof(CamProjectionHeader, height) == 16u);
    assert(offsetof(CamProjectionHeader, fps_x10) == 20u);
    assert(offsetof(CamProjectionHeader, provider_kind) == 24u);
    assert(offsetof(CamProjectionHeader, reserved) + 0u * sizeof(uint32_t) == 28u); /* demand */
    assert(offsetof(CamProjectionHeader, reserved) + 1u * sizeof(uint32_t) == 32u); /* direct_fb */
    assert(offsetof(CamProjectionHeader, reserved) + 2u * sizeof(uint32_t) == 36u); /* camera_signal_state */
    assert(offsetof(CamProjectionHeader, reserved) + 3u * sizeof(uint32_t) == 40u); /* active_slot */
    assert(offsetof(CamProjectionHeader, reserved) + 4u * sizeof(uint32_t) == 44u); /* pixel_format */
    assert(offsetof(CamProjectionHeader, reserved) + 5u * sizeof(uint32_t) == 48u); /* slot_stride_bytes */

    assert(CAM_SHM_SLOT0_OFFSET == 4096u);
    assert(CAM_SHM_SLOT_STRIDE == 692224u);
    assert((CAM_SHM_SLOT_STRIDE & 4095u) == 0u);
    assert(CAM_SHM_SLOT_STRIDE >= 720u * 480u * 2u);
    assert(CAM_SHM_SLOT1_OFFSET == 696320u);
    assert(CAM_SHM_TOTAL_BYTES == 1388544u);
    assert(CAM_PIXFMT_RGB565_PINGPONG == 1u);

    assert(cam_shm_slot_offset(0u) == 4096u);
    assert(cam_shm_slot_offset(1u) == 696320u);
    assert(cam_shm_next_slot(0u) == 1u);
    assert(cam_shm_next_slot(1u) == 0u);
}

static void test_yuv_to_rgb565_conversion(void) {
    CamYuvLut lut;
    cam_yuv_lut_init(&lut);

    /* Pure black (BT.601 studio Y=16, U=128, V=128) -> 0x0000 */
    assert(cam_yuv_to_rgb565(&lut, 16, 128, 128) == 0x0000u);
    /* Pure white (BT.601 studio Y=235, U=128, V=128) -> 0xFFFF */
    assert(cam_yuv_to_rgb565(&lut, 235, 128, 128) == 0xFFFFu);
    /* Out-of-range clamping (Y=0 / Y=255) -> never overflows 5/6/5 bitfields */
    assert(cam_yuv_to_rgb565(&lut, 0, 128, 128) == 0x0000u);
    assert(cam_yuv_to_rgb565(&lut, 255, 128, 128) == 0xFFFFu);

    /* BT.601 Red (Y=81, U=90, V=240) -> strong R5, low G6/B5 */
    uint16_t red = cam_yuv_to_rgb565(&lut, 81, 90, 240);
    assert((red >> 11) >= 30u);
    assert(((red >> 5) & 0x3Fu) <= 2u);
    assert((red & 0x1Fu) <= 2u);

    /* BT.601 Green (Y=145, U=54, V=34) -> strong G6, low R5/B5 */
    uint16_t green = cam_yuv_to_rgb565(&lut, 145, 54, 34);
    assert((green >> 11) <= 2u);
    assert(((green >> 5) & 0x3Fu) >= 60u);
    assert((green & 0x1Fu) <= 2u);

    /* BT.601 Blue (Y=41, U=240, V=110) -> strong B5, low R5/G6 */
    uint16_t blue = cam_yuv_to_rgb565(&lut, 41, 240, 110);
    assert((blue >> 11) <= 2u);
    assert(((blue >> 5) & 0x3Fu) <= 2u);
    assert((blue & 0x1Fu) >= 30u);

    /* UYVY row conversion: pair0=(black, white), pair1=(red, red) */
    const uint8_t uyvy[8] = { 128, 16, 128, 235, 90, 81, 240, 81 };
    uint16_t out_uyvy[4] = { 0, 0, 0, 0 };
    cam_convert_yuv422_row_to_rgb565(&lut, uyvy, out_uyvy, 4, /*is_yuyv=*/0);
    assert(out_uyvy[0] == 0x0000u);
    assert(out_uyvy[1] == 0xFFFFu);
    assert(out_uyvy[2] == red);
    assert(out_uyvy[3] == red);

    /* YUYV row conversion: pair0=(white, black), pair1=(blue, blue) */
    const uint8_t yuyv[8] = { 235, 128, 16, 128, 41, 240, 41, 110 };
    uint16_t out_yuyv[4] = { 0, 0, 0, 0 };
    cam_convert_yuv422_row_to_rgb565(&lut, yuyv, out_yuyv, 4, /*is_yuyv=*/1);
    assert(out_yuyv[0] == 0xFFFFu);
    assert(out_yuyv[1] == 0x0000u);
    assert(out_yuyv[2] == blue);
    assert(out_yuyv[3] == blue);

    /* Odd width trailing pixel check: strictly 6-byte buffer (3*2) -> zero OOB reads, neutral chroma */
    const uint8_t uyvy_odd[6] = { 128, 16, 128, 235, 128, 235 };
    uint16_t out_odd[3] = { 0, 0, 0 };
    cam_convert_yuv422_row_to_rgb565(&lut, uyvy_odd, out_odd, 3, /*is_yuyv=*/0);
    assert(out_odd[0] == 0x0000u);
    assert(out_odd[1] == 0xFFFFu);
    assert(out_odd[2] == 0xFFFFu);

    /* Measured fps_x10 helper: 29.97 fps -> 300, 30.31 fps rolling -> 303, zero-safe */
    assert(cam_measure_fps_x10(0u, 5000u) == 0u);
    assert(cam_measure_fps_x10(150u, 0u) == 0u);
    assert(cam_measure_fps_x10(150u, 5005u) == 300u);
    assert(cam_measure_fps_x10(150u, 4949u) == 303u);
    assert(cam_measure_fps_x10(300u, 10010u) == 300u);
}

static void test_ping_pong_slot_isolation_and_alternation(void) {
    uint8_t *shm = (uint8_t *)calloc(1u, CAM_SHM_TOTAL_BYTES);
    assert(shm != NULL);

    CamProjectionHeader *hdr = (CamProjectionHeader *)shm;
    uint32_t seq = 0u;
    uint32_t current_slot = 1u; /* First publish lands on slot 0 */
    const uint32_t w = 720u;
    const uint32_t h = 480u;
    const size_t pixels = (size_t)w * (size_t)h;

    /* Frame 1 -> Slot 0 filled with 0x1234 */
    uint32_t next0 = cam_shm_next_slot(current_slot);
    assert(next0 == 0u);
    uint16_t *slot0 = cam_shm_slot_pixels(shm, next0);
    assert((uint8_t *)slot0 == shm + CAM_SHM_SLOT0_OFFSET);
    for (size_t i = 0; i < pixels; i++) {
        slot0[i] = 0x1234u;
    }
    cam_shm_publish_slot(shm, next0, w, h, /*sig_state=*/2u, &seq);
    current_slot = next0;

    assert(hdr->magic == CAM_SHM_MAGIC);
    assert(hdr->active == 1u);
    assert(hdr->frame_seq == 1u);
    assert(hdr->width == 720u);
    assert(hdr->height == 480u);
    assert(hdr->fps_x10 == 300u);
    assert(hdr->provider_kind == 3u);
    assert(hdr->reserved[2] == 2u);
    assert(hdr->reserved[3] == 0u);
    assert(hdr->reserved[4] == CAM_PIXFMT_RGB565_PINGPONG);
    assert(hdr->reserved[5] == CAM_SHM_SLOT_STRIDE);

    /* Frame 2 -> Slot 1 filled with 0xABCD; Slot 0 MUST remain 100% untouched! */
    uint32_t next1 = cam_shm_next_slot(current_slot);
    assert(next1 == 1u);
    uint16_t *slot1 = cam_shm_slot_pixels(shm, next1);
    assert((uint8_t *)slot1 == shm + CAM_SHM_SLOT1_OFFSET);
    for (size_t i = 0; i < pixels; i++) {
        slot1[i] = 0xABCDu;
    }
    /* Before publish, reader still sees active_slot==0 with untouched 0x1234 */
    assert(hdr->reserved[3] == 0u);
    assert(slot0[0] == 0x1234u && slot0[pixels - 1u] == 0x1234u);

    cam_shm_publish_slot(shm, next1, w, h, /*sig_state=*/2u, &seq);
    current_slot = next1;
    assert(hdr->frame_seq == 2u);
    assert(hdr->reserved[3] == 1u);
    assert(slot0[0] == 0x1234u && slot0[pixels - 1u] == 0x1234u);
    assert(slot1[0] == 0xABCDu && slot1[pixels - 1u] == 0xABCDu);

    /* Frame 3 -> alternates back to Slot 0 while Slot 1 stays 100% untouched */
    uint32_t next2 = cam_shm_next_slot(current_slot);
    assert(next2 == 0u);
    uint16_t *slot0_again = cam_shm_slot_pixels(shm, next2);
    slot0_again[0] = 0xF800u;
    slot0_again[pixels - 1u] = 0x001Fu;
    cam_shm_publish_slot(shm, next2, w, h, /*sig_state=*/1u, &seq);
    assert(hdr->frame_seq == 3u);
    assert(hdr->reserved[2] == 1u);
    assert(hdr->reserved[3] == 0u);
    assert(slot1[0] == 0xABCDu && slot1[pixels - 1u] == 0xABCDu);

    /* Frame 4 -> VDIC 60p explicit fps_x10 publish (599 = 59.9 fps; zero falls back to 300) */
    uint32_t next3 = cam_shm_next_slot(next2);
    cam_shm_publish_slot_with_fps(shm, next3, w, h, /*fps_x10=*/599u, /*sig_state=*/2u, &seq);
    assert(hdr->frame_seq == 4u);
    assert(hdr->fps_x10 == 599u);
    assert(hdr->reserved[3] == 1u);
    cam_shm_publish_slot_with_fps(shm, next2, w, h, /*fps_x10=*/0u, /*sig_state=*/2u, &seq);
    assert(hdr->frame_seq == 5u);
    assert(hdr->fps_x10 == 300u);

    free(shm);
}

int main(void) {
    test_shm_layout_and_header_contract();
    test_yuv_to_rgb565_conversion();
    test_ping_pong_slot_isolation_and_alternation();
    printf("test_cam_shm_rgb565: ALL PASS\n");
    return 0;
}
