/* SPDX-License-Identifier: GPL-3.0-or-later */
/*
 * hello_cmu.c — Minimal zero-dependency C11 Guest starter for mzd-kit.
 *
 * Build (host or ARMv7):
 *   cc -std=c11 -Wall -Wextra -Werror -Wpedantic -I sdk/include \
 *      sdk/templates/hello-cmu/c/hello_cmu.c -o hello-cmu-c
 *
 * Demonstrates:
 *   1. < 50 ns lock-free Reverse polling from /run/mzd/state.shm via mzd_state_shm_read().
 *   2. 16-byte binary input reading from /run/mzd/input.sock (rotary, buttons, touch).
 *   3. 16-byte binary HAL commands (SetBrightness, SetVolume, GuestReady, PowerdownReady)
 *      over /run/mzd/hal.sock with ACK verification (Layer 1 mzdd owns /run/mzd/healthy).
 */

#ifdef __APPLE__
#define _DARWIN_C_SOURCE
#else
#define _POSIX_C_SOURCE 200809L
#endif

#include "mzd.h"

#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>

#ifdef __linux__
#define MZD_UNIX_SOCK_TYPE SOCK_SEQPACKET
#else
#define MZD_UNIX_SOCK_TYPE SOCK_STREAM
#endif

static volatile sig_atomic_t g_stop = 0;
static uint8_t g_hal_rx[MZD_HAL_HDR_SIZE + MZD_MAX_HAL_PAYLOAD_BYTES];

struct hello_ui_state {
    time_t started_at;
    uint32_t freq_khz;
    uint8_t band;
    uint32_t frame_count;
    char last_input[64];
    int has_touch;
    int16_t touch_x;
    int16_t touch_y;
};

/* ISO 15008 >= 22 px cap-height floor on 7.0" 800x480 133-PPI TN-LVDS (8 * 3 = 24 px). */
#define MZD_ISO15008_MIN_TEXT_PX 22u
#define MZD_GLYPH_W              5u
#define MZD_GLYPH_H              8u
#define MZD_MIN_TEXT_SCALE       3u
_Static_assert(MZD_GLYPH_H * MZD_MIN_TEXT_SCALE >= MZD_ISO15008_MIN_TEXT_PX,
               "hello_cmu.c minimum text height must meet ISO 15008 >= 22 px floor");
/* Quiescent Neutral Slate for benign muted audio (docs/mazda-ux-invariants.md §5 — never red). */
#define MZD_MUTED_SLATE_XRGB     0x94A3B8u

static const uint8_t *c_glyph_5x8(char raw_ch) {
    static const uint8_t G_SPACE[8] = {0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00};
    static const uint8_t G_A[8] = {0x0E, 0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11};
    static const uint8_t G_B[8] = {0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x11, 0x1E};
    static const uint8_t G_C[8] = {0x0E, 0x11, 0x10, 0x10, 0x10, 0x10, 0x11, 0x0E};
    static const uint8_t G_D[8] = {0x1C, 0x12, 0x11, 0x11, 0x11, 0x11, 0x12, 0x1C};
    static const uint8_t G_E[8] = {0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10, 0x1F};
    static const uint8_t G_F[8] = {0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10, 0x10};
    static const uint8_t G_G[8] = {0x0E, 0x11, 0x10, 0x10, 0x17, 0x11, 0x11, 0x0F};
    static const uint8_t G_H[8] = {0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11, 0x11};
    static const uint8_t G_I[8] = {0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E};
    static const uint8_t G_J[8] = {0x07, 0x02, 0x02, 0x02, 0x02, 0x02, 0x12, 0x0C};
    static const uint8_t G_K[8] = {0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11, 0x11};
    static const uint8_t G_L[8] = {0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F};
    static const uint8_t G_M[8] = {0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11, 0x11};
    static const uint8_t G_N[8] = {0x11, 0x19, 0x19, 0x15, 0x15, 0x13, 0x13, 0x11};
    static const uint8_t G_O[8] = {0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E};
    static const uint8_t G_P[8] = {0x1E, 0x11, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10};
    static const uint8_t G_Q[8] = {0x0E, 0x11, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D};
    static const uint8_t G_R[8] = {0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11, 0x11};
    static const uint8_t G_S[8] = {0x0E, 0x11, 0x10, 0x0E, 0x01, 0x01, 0x11, 0x0E};
    static const uint8_t G_T[8] = {0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04};
    static const uint8_t G_U[8] = {0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E};
    static const uint8_t G_V[8] = {0x11, 0x11, 0x11, 0x11, 0x0A, 0x0A, 0x04, 0x04};
    static const uint8_t G_W[8] = {0x11, 0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11};
    static const uint8_t G_X[8] = {0x11, 0x11, 0x0A, 0x04, 0x04, 0x0A, 0x11, 0x11};
    static const uint8_t G_Y[8] = {0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04, 0x04};
    static const uint8_t G_Z[8] = {0x1F, 0x01, 0x02, 0x04, 0x04, 0x08, 0x10, 0x1F};
    static const uint8_t G_0[8] = {0x0E, 0x11, 0x13, 0x15, 0x15, 0x19, 0x11, 0x0E};
    static const uint8_t G_1[8] = {0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E};
    static const uint8_t G_2[8] = {0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F};
    static const uint8_t G_3[8] = {0x0E, 0x11, 0x01, 0x0E, 0x01, 0x01, 0x11, 0x0E};
    static const uint8_t G_4[8] = {0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02, 0x02};
    static const uint8_t G_5[8] = {0x1F, 0x10, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E};
    static const uint8_t G_6[8] = {0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x11, 0x0E};
    static const uint8_t G_7[8] = {0x1F, 0x01, 0x02, 0x04, 0x04, 0x08, 0x08, 0x08};
    static const uint8_t G_8[8] = {0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x11, 0x0E};
    static const uint8_t G_9[8] = {0x0E, 0x11, 0x11, 0x0F, 0x01, 0x01, 0x02, 0x0C};
    static const uint8_t G_DOT[8] = {0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C};
    static const uint8_t G_COL[8] = {0x00, 0x0C, 0x0C, 0x00, 0x00, 0x0C, 0x0C, 0x00};
    static const uint8_t G_SL[8] = {0x01, 0x01, 0x02, 0x04, 0x04, 0x08, 0x10, 0x10};
    static const uint8_t G_DASH[8] = {0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00, 0x00};
    static const uint8_t G_PLUS[8] = {0x00, 0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00};
    static const uint8_t G_PCT[8] = {0x19, 0x19, 0x02, 0x04, 0x04, 0x08, 0x13, 0x13};
    static const uint8_t G_EXCL[8] = {0x04, 0x04, 0x04, 0x04, 0x04, 0x00, 0x04, 0x04};
    static const uint8_t G_LP[8] = {0x02, 0x04, 0x08, 0x08, 0x08, 0x08, 0x04, 0x02};
    static const uint8_t G_RP[8] = {0x08, 0x04, 0x02, 0x02, 0x02, 0x02, 0x04, 0x08};
    static const uint8_t G_COMMA[8] = {0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x04, 0x08};
    static const uint8_t G_LT[8] = {0x00, 0x02, 0x04, 0x08, 0x10, 0x08, 0x04, 0x02};
    static const uint8_t G_GT[8] = {0x00, 0x08, 0x04, 0x02, 0x01, 0x02, 0x04, 0x08};
    static const uint8_t G_EQ[8] = {0x00, 0x00, 0x1F, 0x00, 0x00, 0x1F, 0x00, 0x00};
    static const uint8_t G_HASH[8] = {0x00, 0x0A, 0x1F, 0x0A, 0x0A, 0x1F, 0x0A, 0x00};

    char ch = raw_ch;
    if (ch >= 'a' && ch <= 'z') {
        ch = (char)(ch - ('a' - 'A'));
    }
    switch (ch) {
        case 'A': return G_A;
        case 'B': return G_B;
        case 'C': return G_C;
        case 'D': return G_D;
        case 'E': return G_E;
        case 'F': return G_F;
        case 'G': return G_G;
        case 'H': return G_H;
        case 'I': return G_I;
        case 'J': return G_J;
        case 'K': return G_K;
        case 'L': return G_L;
        case 'M': return G_M;
        case 'N': return G_N;
        case 'O': return G_O;
        case 'P': return G_P;
        case 'Q': return G_Q;
        case 'R': return G_R;
        case 'S': return G_S;
        case 'T': return G_T;
        case 'U': return G_U;
        case 'V': return G_V;
        case 'W': return G_W;
        case 'X': return G_X;
        case 'Y': return G_Y;
        case 'Z': return G_Z;
        case '0': return G_0;
        case '1': return G_1;
        case '2': return G_2;
        case '3': return G_3;
        case '4': return G_4;
        case '5': return G_5;
        case '6': return G_6;
        case '7': return G_7;
        case '8': return G_8;
        case '9': return G_9;
        case '.': return G_DOT;
        case ':': return G_COL;
        case '/': return G_SL;
        case '-': return G_DASH;
        case '+': return G_PLUS;
        case '%': return G_PCT;
        case '!': return G_EXCL;
        case '(': return G_LP;
        case ')': return G_RP;
        case ',': return G_COMMA;
        case '<': return G_LT;
        case '>': return G_GT;
        case '=': return G_EQ;
        case '#': return G_HASH;
        default:  return G_SPACE;
    }
}

static void fb_fill_rect(uint32_t *fb, size_t x, size_t y, size_t rw, size_t rh, uint32_t col) {
    size_t x0 = (x < MZD_DISPLAY_SHM_WIDTH) ? x : MZD_DISPLAY_SHM_WIDTH;
    size_t y0 = (y < MZD_DISPLAY_SHM_HEIGHT) ? y : MZD_DISPLAY_SHM_HEIGHT;
    size_t x1 = (x + rw < MZD_DISPLAY_SHM_WIDTH) ? (x + rw) : MZD_DISPLAY_SHM_WIDTH;
    size_t y1 = (y + rh < MZD_DISPLAY_SHM_HEIGHT) ? (y + rh) : MZD_DISPLAY_SHM_HEIGHT;
    for (size_t row = y0; row < y1; ++row) {
        uint32_t *line = fb + row * MZD_DISPLAY_SHM_WIDTH;
        for (size_t col_i = x0; col_i < x1; ++col_i) {
            line[col_i] = col;
        }
    }
}

static void fb_draw_rect(uint32_t *fb, size_t x, size_t y, size_t rw, size_t rh, uint32_t col) {
    fb_fill_rect(fb, x, y, rw, 2u, col);
    fb_fill_rect(fb, x, (rh > 2u) ? (y + rh - 2u) : y, rw, 2u, col);
    fb_fill_rect(fb, x, y, 2u, rh, col);
    fb_fill_rect(fb, (rw > 2u) ? (x + rw - 2u) : x, y, 2u, rh, col);
}

static void fb_draw_text_clipped(uint32_t *fb, size_t x, size_t y, size_t max_x,
                                 const char *s, size_t scale, uint32_t col) {
    if (scale < MZD_MIN_TEXT_SCALE) {
        scale = MZD_MIN_TEXT_SCALE;
    }
    size_t glyph_px_w = MZD_GLYPH_W * scale;
    size_t advance = (MZD_GLYPH_W + 1u) * scale;
    size_t cx = x;
    for (size_t i = 0u; s[i] != '\0'; ++i) {
        if (cx + glyph_px_w > max_x) {
            break;
        }
        const uint8_t *g = c_glyph_5x8(s[i]);
        for (size_t row = 0u; row < MZD_GLYPH_H; ++row) {
            for (size_t c = 0u; c < MZD_GLYPH_W; ++c) {
                if ((g[row] & (1u << (4u - c))) != 0u) {
                    fb_fill_rect(fb, cx + c * scale, y + row * scale, scale, scale, col);
                }
            }
        }
        cx += advance;
    }
}

static struct mzd_display_shm_hdr *open_sim_display_from_env(void) {
    const char *path = getenv(MZD_ENV_SIM_DISPLAY_SHM);
    if (path == NULL || path[0] == '\0') {
        return NULL;
    }
    int fd = open(path, O_RDWR | O_NOFOLLOW);
    if (fd < 0) {
        return NULL;
    }
    struct stat st;
    if (fstat(fd, &st) != 0 || !S_ISREG(st.st_mode) ||
        st.st_size < (off_t)MZD_DISPLAY_SHM_TOTAL_BYTES) {
        close(fd);
        return NULL;
    }
    struct mzd_display_shm_hdr *hdr = (struct mzd_display_shm_hdr *)mmap(
        NULL, MZD_DISPLAY_SHM_TOTAL_BYTES, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    close(fd);
    if (hdr == MAP_FAILED) {
        return NULL;
    }
    if (hdr->magic != MZD_DISPLAY_SHM_MAGIC ||
        hdr->version != MZD_DISPLAY_SHM_VERSION ||
        hdr->width != MZD_DISPLAY_SHM_WIDTH ||
        hdr->height != MZD_DISPLAY_SHM_HEIGHT) {
        munmap(hdr, MZD_DISPLAY_SHM_TOTAL_BYTES);
        return NULL;
    }
    return hdr;
}

static void render_sim_display(struct mzd_display_shm_hdr *disp,
                               const struct mzd_state_shm *snap,
                               struct hello_ui_state *ui) {
    if (disp == NULL) {
        return;
    }
    uint32_t slot = mzd_display_shm_back_slot(disp);
    uint32_t *fb = (uint32_t *)mzd_display_shm_slot_ptr(disp, slot);

    int night = (snap->flags & MZD_FLAG_NIGHT_MODE) != 0u;
    int rev = (snap->flags & MZD_FLAG_REVERSE_ACTIVE) != 0u;
    int muted = (snap->flags & MZD_FLAG_MUTED) != 0u;
    int bose = (snap->flags & MZD_FLAG_BOSE_AMP) != 0u;

    /* Semantic palette per docs/mazda-ux-invariants.md §§4-5:
     * - Emerald accent for C11 template; Red strictly reserved for faults & Reverse interlock.
     * - Muted volume bar uses Quiescent Neutral Slate (0x94A3B8), never red. */
    uint32_t bg = night ? 0x03060Au : 0x0C1320u;
    uint32_t bar = night ? 0x0D131Fu : 0x162236u;
    uint32_t card = night ? 0x0B101Bu : 0x131E30u;
    uint32_t track = 0x06090Fu;
    uint32_t border = rev ? 0xDC2626u : (night ? 0x1F6B52u : 0x10B981u);
    uint32_t accent = night ? 0x6EE7B7u : 0x34D399u;
    uint32_t fg = 0xF2F6FCu;
    uint32_t sub = night ? 0xA3B4CCu : 0xB8C7DCu;

    fb_fill_rect(fb, 0u, 0u, MZD_DISPLAY_SHM_WIDTH, MZD_DISPLAY_SHM_HEIGHT, bg);
    fb_fill_rect(fb, 0u, 0u, MZD_DISPLAY_SHM_WIDTH, 58u, bar);
    fb_fill_rect(fb, 0u, 58u, MZD_DISPLAY_SHM_WIDTH, 3u, border);

    /* Top status bar: all labels 24 px (scale=3, >= 22 px ISO 15008 floor). */
    fb_draw_text_clipped(fb, 16u, 17u, 272u, "HELLO-CMU C11", 3u, fg);
    time_t now = time(NULL);
    unsigned long elapsed = (now >= ui->started_at) ? (unsigned long)(now - ui->started_at) : 0ul;
    char buf[96];
    snprintf(buf, sizeof(buf), "%02lu:%02lu", (elapsed / 60ul) % 100ul, elapsed % 60ul);
    fb_draw_text_clipped(fb, 286u, 17u, 400u, buf, 3u, accent);

    snprintf(buf, sizeof(buf), "%u.%uV", (unsigned)(snap->battery_mv / 1000u),
             (unsigned)((snap->battery_mv % 1000u) / 100u));
    fb_draw_text_clipped(fb, 414u, 17u, 520u, buf, 3u, fg);

    fb_fill_rect(fb, 532u, 9u, 118u, 40u, night ? 0x283552u : 0x1E4B7Au);
    fb_draw_text_clipped(fb, night ? 547u : 565u, 17u, 646u, night ? "NIGHT" : "DAY", 3u, fg);
    fb_fill_rect(fb, 664u, 9u, 120u, 40u, rev ? 0xDC2626u : 0x166534u);
    fb_draw_text_clipped(fb, 689u, 17u, 780u, rev ? "REV!" : "SAFE", 3u, fg);

    /* Left card: FM/AM Radio & Reverse Status (x = 20..390) */
    fb_fill_rect(fb, 20u, 74u, 370u, 304u, card);
    fb_draw_rect(fb, 20u, 74u, 370u, 304u, border);
    fb_draw_text_clipped(fb, 36u, 92u, 374u, "TUNER / RADIO", 3u, sub);
    if (ui->band == MZD_BAND_FM) {
        snprintf(buf, sizeof(buf), "%u.%u MHZ", (unsigned)(ui->freq_khz / 1000u),
                 (unsigned)((ui->freq_khz % 1000u) / 100u));
    } else {
        snprintf(buf, sizeof(buf), "%u KHZ", (unsigned)ui->freq_khz);
    }
    /* Hero frequency at 48 px (scale=6, inside 44-58 px glanceable hero range). */
    fb_draw_text_clipped(fb, 36u, 136u, 374u, buf, 6u, fg);
    fb_draw_text_clipped(fb, 36u, 204u, 374u,
                         (ui->band == MZD_BAND_FM) ? "FM STEREO" : "AM MONO", 3u, accent);
    fb_draw_text_clipped(fb, 36u, 264u, 374u,
                         rev ? "REVERSE: ACTIVE!" : "REVERSE: OFF",
                         3u, rev ? 0xF87171u : 0x6EE7B7u);
    const char *gear_str = "UNKNOWN";
    switch (snap->gear) {
        case MZD_GEAR_PARK:    gear_str = "PARK"; break;
        case MZD_GEAR_REVERSE: gear_str = "REVERSE"; break;
        case MZD_GEAR_NEUTRAL: gear_str = "NEUTRAL"; break;
        case MZD_GEAR_DRIVE:   gear_str = "DRIVE"; break;
        case MZD_GEAR_LOW:     gear_str = "LOW"; break;
        default: break;
    }
    snprintf(buf, sizeof(buf), "%s %u.%u KPH", gear_str,
             (unsigned)(snap->speed_kph_x10 / 10u),
             (unsigned)(snap->speed_kph_x10 % 10u));
    fb_draw_text_clipped(fb, 36u, 314u, 374u, buf, 3u, sub);

    /* Right card: Audio Volume & Display Backlight (x = 410..780) */
    fb_fill_rect(fb, 410u, 74u, 370u, 304u, card);
    fb_draw_rect(fb, 410u, 74u, 370u, 304u, border);
    if (muted) {
        snprintf(buf, sizeof(buf), "VOL %02u/%u MUTE",
                 (unsigned)snap->volume, (unsigned)snap->max_volume);
    } else {
        snprintf(buf, sizeof(buf), "VOLUME %02u/%u",
                 (unsigned)snap->volume, (unsigned)snap->max_volume);
    }
    fb_draw_text_clipped(fb, 426u, 92u, 764u, buf, 3u, fg);
    fb_fill_rect(fb, 426u, 128u, 338u, 28u, track);
    unsigned max_v = snap->max_volume ? (unsigned)snap->max_volume : 1u;
    size_t vol_w = ((size_t)snap->volume * 338u) / max_v;
    if (vol_w > 338u) vol_w = 338u;
    fb_fill_rect(fb, 426u, 128u, vol_w, 28u, muted ? MZD_MUTED_SLATE_XRGB : accent);

    snprintf(buf, sizeof(buf), "BACKLIGHT %u%%", (unsigned)snap->backlight_pct);
    fb_draw_text_clipped(fb, 426u, 180u, 764u, buf, 3u, fg);
    fb_fill_rect(fb, 426u, 216u, 338u, 28u, track);
    size_t bl_w = ((size_t)(snap->backlight_pct > 100u ? 100u : snap->backlight_pct) * 338u) / 100u;
    fb_fill_rect(fb, 426u, 216u, bl_w, 28u, 0xF59E0Bu);

    fb_draw_text_clipped(fb, 426u, 264u, 764u,
                         bose ? "AMP: BOSE (0-63)" : "AMP: STD (0-100)", 3u, sub);
    ui->frame_count += 1u;
    snprintf(buf, sizeof(buf), "SEQ:%u FRM:#%u", (unsigned)snap->seq,
             (unsigned)ui->frame_count);
    fb_draw_text_clipped(fb, 426u, 314u, 764u, buf, 3u, sub);

    /* Bottom status banner (24 px single-row input indicator) */
    fb_fill_rect(fb, 20u, 394u, 760u, 70u, card);
    fb_draw_rect(fb, 20u, 394u, 760u, 70u, border);
    fb_draw_text_clipped(fb, 36u, 417u, 108u, "IN:", 3u, sub);
    fb_draw_text_clipped(fb, 108u, 417u, 764u, ui->last_input, 3u, fg);

    if (ui->has_touch) {
        size_t cx = (ui->touch_x < 8) ? 8u : ((ui->touch_x > 791) ? 791u : (size_t)ui->touch_x);
        size_t cy = (ui->touch_y < 8) ? 8u : ((ui->touch_y > 471) ? 471u : (size_t)ui->touch_y);
        fb_fill_rect(fb, cx - 8u, cy - 1u, 17u, 3u, 0x7DD3FCu);
        fb_fill_rect(fb, cx - 1u, cy - 8u, 3u, 17u, 0x7DD3FCu);
    }

    (void)mzd_display_shm_present(disp, slot, MZD_DISPLAY_PIXFMT_XRGB8888);
}

static void handle_sig(int sig) {
    (void)sig;
    g_stop = 1;
}

static int join_path(char *dst, size_t dst_sz, const char *dir, const char *leaf) {
    int n = snprintf(dst, dst_sz, "%s/%s", dir, leaf);
    return (n > 0 && (size_t)n < dst_sz) ? 0 : -1;
}

static int connect_unix_sock(const char *path) {
    struct sockaddr_un addr;
    size_t len = strlen(path);
    if (len == 0 || len >= sizeof(addr.sun_path)) {
        fprintf(stderr, "error: socket path too long: %s\n", path);
        return -1;
    }

    int fd = socket(AF_UNIX, MZD_UNIX_SOCK_TYPE, 0);
    if (fd < 0) {
        perror("socket");
        return -1;
    }

    memset(&addr, 0, sizeof(addr));
    addr.sun_family = AF_UNIX;
    memcpy(addr.sun_path, path, len + 1);

    if (connect(fd, (const struct sockaddr *)&addr, (socklen_t)sizeof(addr)) != 0) {
        fprintf(stderr, "error: connect(%s): %s\n", path, strerror(errno));
        close(fd);
        return -1;
    }
    return fd;
}

static int send_all(int fd, const void *buf, size_t len) {
    const uint8_t *p = (const uint8_t *)buf;
    size_t off = 0;
    while (off < len) {
        ssize_t n = send(fd, p + off, len - off, 0);
        if (n < 0) {
            if (errno == EINTR) {
                continue;
            }
            return -1;
        }
        if (n == 0) {
            return -1;
        }
        off += (size_t)n;
    }
    return 0;
}

#ifndef __linux__
static int read_exact(int fd, void *buf, size_t len) {
    uint8_t *p = (uint8_t *)buf;
    size_t off = 0;
    while (off < len) {
        ssize_t n = recv(fd, p + off, len - off, 0);
        if (n < 0) {
            if (errno == EINTR) {
                continue;
            }
            return -1;
        }
        if (n == 0) {
            return 0; /* clean EOF */
        }
        off += (size_t)n;
    }
    return 1;
}
#endif

static int hal_send_cmd(int fd, uint16_t op, uint32_t id, bool want_ack,
                        const void *payload, uint32_t payload_len) {
    uint8_t frame[MZD_HAL_HDR_SIZE + 64];
    if (payload_len > 64u) {
        return -1;
    }
    struct mzd_hal_hdr hdr;
    hdr.magic_ver = MZD_HAL_MAGIC_VER;
    hdr.op = op;
    hdr.flags = (uint16_t)(MZD_HAL_FLAG_CMD | (want_ack ? MZD_HAL_FLAG_WANT_ACK : 0u));
    hdr.status = 0u;
    hdr.id = id;
    hdr.payload_len = payload_len;

    memcpy(frame, &hdr, MZD_HAL_HDR_SIZE);
    if (payload_len > 0u && payload != NULL) {
        memcpy(frame + MZD_HAL_HDR_SIZE, payload, payload_len);
    }
    return send_all(fd, frame, MZD_HAL_HDR_SIZE + payload_len);
}

/* Returns 1 on frame received, 0 on EOF, -1 on protocol or I/O error. */
static int hal_recv_frame(int fd, struct mzd_hal_hdr *hdr_out) {
#ifdef __linux__
    /* SOCK_SEQPACKET delivers one whole frame per recv(); MSG_TRUNC detects oversize frames. */
    ssize_t n;
    do {
        n = recv(fd, g_hal_rx, sizeof(g_hal_rx), MSG_TRUNC);
    } while (n < 0 && errno == EINTR);
    if (n == 0) {
        return 0;
    }
    if (n < (ssize_t)MZD_HAL_HDR_SIZE || (size_t)n > sizeof(g_hal_rx)) {
        return -1;
    }
    memcpy(hdr_out, g_hal_rx, MZD_HAL_HDR_SIZE);
    if (hdr_out->magic_ver != MZD_HAL_MAGIC_VER ||
        hdr_out->payload_len > MZD_MAX_HAL_PAYLOAD_BYTES ||
        (size_t)n != MZD_HAL_HDR_SIZE + (size_t)hdr_out->payload_len) {
        return -1;
    }
    return 1;
#else
    /* macOS dev/sim streams the identical [hdr(16) || payload] bytes over SOCK_STREAM. */
    int rc = read_exact(fd, g_hal_rx, MZD_HAL_HDR_SIZE);
    if (rc <= 0) {
        return rc;
    }
    memcpy(hdr_out, g_hal_rx, MZD_HAL_HDR_SIZE);
    if (hdr_out->magic_ver != MZD_HAL_MAGIC_VER ||
        hdr_out->payload_len > MZD_MAX_HAL_PAYLOAD_BYTES) {
        return -1;
    }
    if (hdr_out->payload_len > 0u) {
        rc = read_exact(fd, g_hal_rx + MZD_HAL_HDR_SIZE, hdr_out->payload_len);
        if (rc <= 0) {
            return -1;
        }
    }
    return 1;
#endif
}

static int input_recv_event(int fd, struct mzd_input_event *ev_out) {
#ifdef __linux__
    ssize_t n;
    do {
        n = recv(fd, ev_out, sizeof(*ev_out), MSG_TRUNC);
    } while (n < 0 && errno == EINTR);
    if (n == 0) {
        return 0;
    }
    return (n == (ssize_t)sizeof(*ev_out)) ? 1 : -1;
#else
    return read_exact(fd, ev_out, sizeof(*ev_out));
#endif
}

static int hal_wait_ack(int fd, uint32_t expected_id, uint16_t *status_out,
                        struct hello_ui_state *ui) {
    for (unsigned attempt = 0; attempt < 64u; ++attempt) {
        struct pollfd pfd;
        pfd.fd = fd;
        pfd.events = POLLIN;
        pfd.revents = 0;
        int prc = poll(&pfd, 1, 2000);
        if (prc < 0) {
            if (errno == EINTR) {
                continue;
            }
            return -1;
        }
        if (prc == 0 || (pfd.revents & (POLLERR | POLLNVAL))) {
            return -1; /* timed out or socket error waiting for ACK */
        }
        struct mzd_hal_hdr hdr;
        int rc = hal_recv_frame(fd, &hdr);
        if (rc <= 0) {
            return -1;
        }
        if (hdr.op == MZD_OP_EVT_TUNER && hdr.payload_len >= sizeof(struct mzd_evt_tuner) &&
            ui != NULL) {
            struct mzd_evt_tuner tuner;
            memcpy(&tuner, g_hal_rx + MZD_HAL_HDR_SIZE, sizeof(tuner));
            ui->freq_khz = tuner.freq_khz;
            ui->band = tuner.band;
        }
        if (hdr.op == MZD_OP_ACK && hdr.id == expected_id) {
            *status_out = hdr.status;
            return 0;
        }
    }
    return -1;
}

int main(void) {
    signal(SIGPIPE, SIG_IGN);
    signal(SIGINT, handle_sig);
    signal(SIGTERM, handle_sig);

    const char *run_dir = getenv("MZD_RUN_DIR");
    if (run_dir == NULL || run_dir[0] == '\0') {
        run_dir = MZD_DEFAULT_RUN_DIR;
    }

    char shm_path[256], input_path[256], hal_path[256];
    if (join_path(shm_path, sizeof(shm_path), run_dir, "state.shm") != 0 ||
        join_path(input_path, sizeof(input_path), run_dir, "input.sock") != 0 ||
        join_path(hal_path, sizeof(hal_path), run_dir, "hal.sock") != 0) {
        fprintf(stderr, "error: MZD_RUN_DIR path too long\n");
        return 1;
    }

    /* 1. Map /run/mzd/state.shm RO (O_NOFOLLOW + fstat size guard prevents SIGBUS). */
    int shm_fd = open(shm_path, O_RDONLY | O_NOFOLLOW);
    if (shm_fd < 0) {
        fprintf(stderr, "error: open(%s): %s\n", shm_path, strerror(errno));
        return 1;
    }
    struct stat st;
    if (fstat(shm_fd, &st) != 0 || !S_ISREG(st.st_mode) ||
        st.st_size < (off_t)sizeof(struct mzd_state_shm)) {
        fprintf(stderr, "error: %s is not a valid >= %zu-byte regular file\n",
                shm_path, sizeof(struct mzd_state_shm));
        close(shm_fd);
        return 1;
    }
    const struct mzd_state_shm *shm = (const struct mzd_state_shm *)mmap(
        NULL, sizeof(struct mzd_state_shm), PROT_READ, MAP_SHARED, shm_fd, 0);
    close(shm_fd);
    if (shm == MAP_FAILED) {
        perror("mmap(state.shm)");
        return 1;
    }

    struct mzd_state_shm snap;
    if (!mzd_state_shm_read(shm, &snap)) {
        fprintf(stderr, "error: invalid state.shm header\n");
        munmap((void *)(uintptr_t)shm, sizeof(struct mzd_state_shm));
        return 1;
    }
    int last_reverse = (snap.flags & MZD_FLAG_REVERSE_ACTIVE) ? 1 : 0;
    printf("[hello-cmu-c] state.shm seq=%u reverse=%d backlight=%u%% vol=%u/%u\n",
           snap.seq, last_reverse, snap.backlight_pct, snap.volume, snap.max_volume);

    /* 2. Connect to input.sock (16 B events) and hal.sock (binary C-ABI + TLV). */
    int input_fd = connect_unix_sock(input_path);
    int hal_fd = connect_unix_sock(hal_path);
    if (input_fd < 0 || hal_fd < 0) {
        if (input_fd >= 0) close(input_fd);
        if (hal_fd >= 0) close(hal_fd);
        munmap((void *)(uintptr_t)shm, sizeof(struct mzd_state_shm));
        return 1;
    }

    /* 3. Send SetBrightness, SetVolume, GuestReady, verify ACKs, and open optional display.shm. */
    struct hello_ui_state ui;
    memset(&ui, 0, sizeof(ui));
    ui.started_at = time(NULL);
    ui.freq_khz = 89900u;
    ui.band = MZD_BAND_FM;
    snprintf(ui.last_input, sizeof(ui.last_input), "%s", "READY - WAITING FOR INPUT");
    struct mzd_display_shm_hdr *disp = open_sim_display_from_env();

    uint8_t bright_payload[4] = { snap.backlight_pct ? snap.backlight_pct : 70u, 0u, 0u, 0u };
    struct mzd_cmd_set_volume vol_payload = { snap.volume, MZD_STREAM_MEDIA, { 0u, 0u } };
    uint16_t status = MZD_STATUS_OK;

    if (hal_send_cmd(hal_fd, MZD_OP_CMD_SET_BRIGHTNESS, 1u, true, bright_payload, 4u) != 0 ||
        hal_wait_ack(hal_fd, 1u, &status, &ui) != 0) {
        fprintf(stderr, "error: SetBrightness handshake failed\n");
        if (disp != NULL) munmap(disp, MZD_DISPLAY_SHM_TOTAL_BYTES);
        close(input_fd);
        close(hal_fd);
        munmap((void *)(uintptr_t)shm, sizeof(struct mzd_state_shm));
        return 1;
    }
    if (status != MZD_STATUS_OK) {
        fprintf(stderr, "warn: SetBrightness returned status=%u\n", status);
    }

    if (hal_send_cmd(hal_fd, MZD_OP_CMD_SET_VOLUME, 2u, true, &vol_payload,
                     (uint32_t)sizeof(vol_payload)) != 0 ||
        hal_wait_ack(hal_fd, 2u, &status, &ui) != 0) {
        fprintf(stderr, "error: SetVolume handshake failed\n");
        if (disp != NULL) munmap(disp, MZD_DISPLAY_SHM_TOTAL_BYTES);
        close(input_fd);
        close(hal_fd);
        munmap((void *)(uintptr_t)shm, sizeof(struct mzd_state_shm));
        return 1;
    }
    if (status != MZD_STATUS_OK) {
        fprintf(stderr, "warn: SetVolume returned status=%u\n", status);
    }

    struct mzd_cmd_guest_ready ready_payload = { 0u }; /* fail-safe: L1 owns Reverse failover */
    if (hal_send_cmd(hal_fd, MZD_OP_CMD_GUEST_READY, 3u, true, &ready_payload,
                     (uint32_t)sizeof(ready_payload)) != 0 ||
        hal_wait_ack(hal_fd, 3u, &status, &ui) != 0 ||
        status != MZD_STATUS_OK) {
        fprintf(stderr, "error: CmdGuestReady rejected (status=%u)\n", status);
        if (disp != NULL) munmap(disp, MZD_DISPLAY_SHM_TOTAL_BYTES);
        close(input_fd);
        close(hal_fd);
        munmap((void *)(uintptr_t)shm, sizeof(struct mzd_state_shm));
        return 1;
    }

    printf("[hello-cmu-c] ready (CmdGuestReady acked; mzdd manages healthy)\n");
    fflush(stdout);
    (void)mzd_state_shm_read(shm, &snap);
    render_sim_display(disp, &snap, &ui);

    /* 4. Poll input.sock + hal.sock while checking state.shm Reverse state (< 50 ns). */
    while (!g_stop) {
        if (mzd_state_shm_read(shm, &snap)) {
            int rev = (snap.flags & MZD_FLAG_REVERSE_ACTIVE) ? 1 : 0;
            if (rev != last_reverse) {
                last_reverse = rev;
                printf("[hello-cmu-c] reverse=%d\n", rev);
            }
        }
        render_sim_display(disp, &snap, &ui);

        struct pollfd pfds[2];
        pfds[0].fd = input_fd;
        pfds[0].events = POLLIN;
        pfds[0].revents = 0;
        pfds[1].fd = hal_fd;
        pfds[1].events = POLLIN;
        pfds[1].revents = 0;

        int prc = poll(pfds, 2, 100);
        if (prc < 0) {
            if (errno == EINTR) {
                continue;
            }
            perror("poll");
            break;
        }
        if (prc == 0) {
            continue;
        }
        if ((pfds[0].revents & (POLLERR | POLLNVAL)) ||
            (pfds[1].revents & (POLLERR | POLLNVAL))) {
            break;
        }

        if (pfds[0].revents & (POLLIN | POLLHUP)) {
            struct mzd_input_event ev;
            int irc = input_recv_event(input_fd, &ev);
            if (irc <= 0) {
                break;
            }
            if (ev.kind == MZD_INPUT_KIND_ROTARY) {
                printf("[hello-cmu-c] rotary commander delta=%d\n", (int)ev.x);
                snprintf(ui.last_input, sizeof(ui.last_input), "DIAL CMD %+d", (int)ev.x);
            } else if (ev.kind == MZD_INPUT_KIND_BUTTON) {
                printf("[hello-cmu-c] button code=%u phase=%u\n", ev.code, ev.phase);
                snprintf(ui.last_input, sizeof(ui.last_input), "BUTTON CODE %u PHASE %u",
                         (unsigned)ev.code, (unsigned)ev.phase);
            } else if (ev.kind == MZD_INPUT_KIND_TOUCH) {
                printf("[hello-cmu-c] touch slot=%u phase=%u (%d,%d)\n",
                       ev.code, ev.phase, (int)ev.x, (int)ev.y);
                ui.has_touch = 1;
                ui.touch_x = ev.x;
                ui.touch_y = ev.y;
                snprintf(ui.last_input, sizeof(ui.last_input), "TOUCH %d %d PHASE %u",
                         (int)ev.x, (int)ev.y, (unsigned)ev.phase);
            }
            fflush(stdout);
        }

        if (pfds[1].revents & (POLLIN | POLLHUP)) {
            struct mzd_hal_hdr hdr;
            int hrc = hal_recv_frame(hal_fd, &hdr);
            if (hrc <= 0) {
                break;
            }
            if (hdr.op == MZD_OP_EVT_TUNER && hdr.payload_len >= sizeof(struct mzd_evt_tuner)) {
                struct mzd_evt_tuner tuner;
                memcpy(&tuner, g_hal_rx + MZD_HAL_HDR_SIZE, sizeof(tuner));
                ui.freq_khz = tuner.freq_khz;
                ui.band = tuner.band;
            } else if (hdr.op == MZD_OP_EVT_VOLUME_UI &&
                       hdr.payload_len >= sizeof(struct mzd_evt_volume_ui)) {
                struct mzd_evt_volume_ui vol;
                memcpy(&vol, g_hal_rx + MZD_HAL_HDR_SIZE, sizeof(vol));
                if (vol.user_initiated) {
                    snprintf(ui.last_input, sizeof(ui.last_input), "VOLUME %u/%u%s",
                             (unsigned)vol.level, (unsigned)vol.max_level,
                             vol.music_muted ? " MUTED" : "");
                }
            } else if (hdr.op == MZD_OP_EVT_YIELD_DRM_MASTER) {
                (void)hal_send_cmd(hal_fd, MZD_OP_CMD_DRM_YIELDED, 5u, false, NULL, 0u);
            } else if (hdr.op == MZD_OP_EVT_SHUTDOWN_REQUESTED) {
                (void)mzd_state_shm_read(shm, &snap);
                render_sim_display(disp, &snap, &ui);
                printf("[hello-cmu-c] shutdown requested -> PowerdownReady\n");
                fflush(stdout);
                (void)hal_send_cmd(hal_fd, MZD_OP_CMD_POWERDOWN_READY, 4u, true, NULL, 0u);
                break;
            }
        }
    }

    if (disp != NULL) {
        munmap(disp, MZD_DISPLAY_SHM_TOTAL_BYTES);
    }
    close(input_fd);
    close(hal_fd);
    munmap((void *)(uintptr_t)shm, sizeof(struct mzd_state_shm));
    return 0;
}
