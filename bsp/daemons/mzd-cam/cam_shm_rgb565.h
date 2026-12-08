/* SPDX-License-Identifier: GPL-3.0-or-later */
/*
 * Lock-free 2-slot ping-pong native 720x480 RGB565 shared-memory contract
 * for `/run/mzd/camera.shm` (0640, L1-owned; shared bit-for-bit with mzdd failover & Guests).
 *
 * Layout:
 *   - [0 .. 64)               CamProjectionHeader ("GLPR")
 *   - [4096 .. 696320)        Slot 0 (720x480 RGB565 little-endian = 691,200 B; stride 692,224 B)
 *   - [696320 .. 1388544)     Slot 1 (720x480 RGB565 little-endian = 691,200 B; stride 692,224 B)
 *   Total SHM size = 4096 + 2 * 692224 = 1,388,544 B (0x153000).
 */
#ifndef GREENLIGHT_CAM_SHM_RGB565_H
#define GREENLIGHT_CAM_SHM_RGB565_H

#include <stddef.h>
#include <stdint.h>

#define CAM_SHM_MAGIC               0x474C5052u /* "GLPR" */
#define CAM_SHM_HDR_BYTES           64u
#define CAM_SHM_SLOT0_OFFSET        4096u       /* 0x1000 */
#define CAM_SHM_SLOT_STRIDE         692224u     /* 0xA9000 = 4096-aligned >= 720*480*2 (691200 B) */
#define CAM_SHM_SLOT1_OFFSET        (CAM_SHM_SLOT0_OFFSET + CAM_SHM_SLOT_STRIDE)
#define CAM_SHM_TOTAL_BYTES         (CAM_SHM_SLOT0_OFFSET + 2u * CAM_SHM_SLOT_STRIDE)

#define CAM_PIXFMT_LEGACY_BGRA      0u
#define CAM_PIXFMT_RGB565_PINGPONG  1u

#define CAM_MAX_WIDTH               1024u
#define CAM_MAX_HEIGHT              576u

typedef struct {
    uint32_t magic;
    uint32_t active;
    uint32_t frame_seq;
    uint32_t width;
    uint32_t height;
    uint32_t fps_x10;
    uint32_t provider_kind;
    /* reserved[0] = demand (daemon -> cam)
     * reserved[1] = direct_fb (daemon -> cam)
     * reserved[2] = camera_signal_state (cam -> daemon: 0=legacy, 1=warming, 2=locked)
     * reserved[3] = active_slot (0 or 1 — complete slot holding frame_seq)
     * reserved[4] = pixel_format (1 = CAM_PIXFMT_RGB565_PINGPONG; 0 = legacy 800x480 BGRA)
     * reserved[5] = slot_stride_bytes (692224 = 0xA9000) */
    uint32_t reserved[9];
} CamProjectionHeader;

typedef struct {
    int y_tbl[256];
    int rv_tbl[256];
    int gu_tbl[256];
    int gv_tbl[256];
    int bu_tbl[256];
} CamYuvLut;

static inline void cam_yuv_lut_init(CamYuvLut *lut) {
    for (int i = 0; i < 256; i++) {
        int c = i - 16;
        int d = i - 128;
        lut->y_tbl[i] = 298 * c + 128;
        lut->rv_tbl[i] = 409 * d;
        lut->gu_tbl[i] = 100 * d;
        lut->gv_tbl[i] = 208 * d;
        lut->bu_tbl[i] = 516 * d;
    }
}

static inline uint32_t cam_clamp_u8(int v) {
    if ((unsigned)v > 255u) {
        return (v < 0) ? 0u : 255u;
    }
    return (uint32_t)v;
}

static inline uint16_t cam_pack_rgb565(uint32_t r, uint32_t g, uint32_t b) {
    return (uint16_t)(((r >> 3) << 11) | ((g >> 2) << 5) | (b >> 3));
}

static inline uint16_t cam_yuv_to_rgb565(const CamYuvLut *lut, int y, int u, int v) {
    int yv = lut->y_tbl[y & 0xff];
    int r = (yv + lut->rv_tbl[v & 0xff]) >> 8;
    int g = (yv - lut->gu_tbl[u & 0xff] - lut->gv_tbl[v & 0xff]) >> 8;
    int b = (yv + lut->bu_tbl[u & 0xff]) >> 8;
    return cam_pack_rgb565(cam_clamp_u8(r), cam_clamp_u8(g), cam_clamp_u8(b));
}

/* Convert one L1-cached YUV422 (UYVY or YUYV) row directly to native-width RGB565 (zero scaling). */
static inline void cam_convert_yuv422_row_to_rgb565(
    const CamYuvLut *lut, const uint8_t *src_row, uint16_t *dst_row, int width, int is_yuyv)
{
    int x = 0;
    for (; x + 1 < width; x += 2) {
        const uint8_t *p = src_row + (size_t)x * 2u;
        int y0, y1, u, v;
        if (is_yuyv) {
            y0 = p[0];
            u = p[1];
            y1 = p[2];
            v = p[3];
        } else {
            u = p[0];
            y0 = p[1];
            v = p[2];
            y1 = p[3];
        }
        int rv = lut->rv_tbl[v];
        int guv = lut->gu_tbl[u] + lut->gv_tbl[v];
        int bu = lut->bu_tbl[u];

        int yv0 = lut->y_tbl[y0];
        dst_row[x] = cam_pack_rgb565(
            cam_clamp_u8((yv0 + rv) >> 8),
            cam_clamp_u8((yv0 - guv) >> 8),
            cam_clamp_u8((yv0 + bu) >> 8));

        int yv1 = lut->y_tbl[y1];
        dst_row[x + 1] = cam_pack_rgb565(
            cam_clamp_u8((yv1 + rv) >> 8),
            cam_clamp_u8((yv1 - guv) >> 8),
            cam_clamp_u8((yv1 + bu) >> 8));
    }
    if (x < width) {
        /* Odd-width trailing pixel: buffer has only 2 bytes (p[0..1]), use neutral chroma (128, 128). */
        const uint8_t *p = src_row + (size_t)x * 2u;
        int y0 = is_yuyv ? p[0] : p[1];
        dst_row[x] = cam_yuv_to_rgb565(lut, y0, 128, 128);
    }
}

/* Compute measured frame rate in tenths of fps (e.g. 29970/1000 -> 300, 30.31 fps -> 303) safely. */
static inline uint32_t cam_measure_fps_x10(uint32_t frames, uint64_t elapsed_ms) {
    if (frames == 0u || elapsed_ms == 0u) {
        return 0u;
    }
    uint64_t num = (uint64_t)frames * 10000u + (elapsed_ms / 2u);
    return (uint32_t)(num / elapsed_ms);
}

static inline uint32_t cam_shm_next_slot(uint32_t current_slot) {
    return (current_slot == 0u) ? 1u : 0u;
}

static inline size_t cam_shm_slot_offset(uint32_t slot) {
    return (size_t)CAM_SHM_SLOT0_OFFSET + (size_t)(slot & 1u) * (size_t)CAM_SHM_SLOT_STRIDE;
}

static inline uint16_t *cam_shm_slot_pixels(uint8_t *shm, uint32_t slot) {
    return (uint16_t *)(shm + cam_shm_slot_offset(slot));
}

/* Lock-free publish protocol with explicit fps_x10: caller MUST finish writing all rows of `slot` BEFORE calling. */
static inline void cam_shm_publish_slot_with_fps(
    uint8_t *shm,
    uint32_t slot,
    uint32_t width,
    uint32_t height,
    uint32_t fps_x10,
    uint32_t sig_state,
    uint32_t *seq_io)
{
    CamProjectionHeader *hdr = (CamProjectionHeader *)shm;
    uint32_t s = slot & 1u;

    __sync_synchronize();
    hdr->magic = CAM_SHM_MAGIC;
    hdr->width = width;
    hdr->height = height;
    hdr->fps_x10 = (fps_x10 > 0u) ? fps_x10 : 300u;
    hdr->provider_kind = 3u;
    hdr->reserved[2] = sig_state;
    hdr->reserved[3] = s;
    hdr->reserved[4] = CAM_PIXFMT_RGB565_PINGPONG;
    hdr->reserved[5] = CAM_SHM_SLOT_STRIDE;
    __sync_synchronize();
    hdr->frame_seq = ++(*seq_io);
    hdr->active = 1u;
    __sync_synchronize();
}

/* Legacy 30.0 fps convenience wrapper preserving exact existing API contract. */
static inline void cam_shm_publish_slot(
    uint8_t *shm, uint32_t slot, uint32_t width, uint32_t height, uint32_t sig_state, uint32_t *seq_io)
{
    cam_shm_publish_slot_with_fps(shm, slot, width, height, 300u, sig_state, seq_io);
}

#endif /* GREENLIGHT_CAM_SHM_RGB565_H */
