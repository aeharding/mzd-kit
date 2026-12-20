/* SPDX-License-Identifier: GPL-3.0-or-later */
/*
 * Zero-copy RG16 (DRM_FORMAT_RGB565 800x480) DMABUF IPC protocol & V4L2 ring
 * ownership state machine for `mzd-cam` L1 server (`/run/mzd/camera.sock`).
 *
 * Wire structures match Layer-1 camera.sock ABI (mzd-protocol) bit-for-bit:
 *   - REGISTER_BUFFERS_V2 (cmd=4, 40 bytes + SCM_RIGHTS DMABUF fds, explicit DRM fourcc)
 *   - PRESENT             (cmd=2, 20 bytes; word 4 carries 0x200 | sig_state)
 *   - STOP                (cmd=3,  4 bytes)
 *   - RELEASE             (cmd=10, 8 bytes, mzdd -> mzd-cam)
 *
 * V4L2 Ring Safety Invariant (i.MX6Q IPUv3 IDMAC):
 *   IDMAC requires >= 2 buffers queued in V4L2 to stream continuously without stalling.
 *   With 4 MMAP buffers, max_daemon_held = nbufs - 2 = 2:
 *   - At most 2 buffers are ever held by the display consumer simultaneously (1 displayed + 1 pending).
 *   - Stale, duplicate, or post-restart RELEASE frames are ignored safely (zero double-QBUF).
 *   - Socket disconnect immediately reclaims every daemon-held buffer back to V4L2.
 */
#ifndef MZD_CAM_DMABUF_IPC_H
#define MZD_CAM_DMABUF_IPC_H

#include <stddef.h>
#include <stdint.h>
#include <string.h>

#define CAM_IPC_SOCK_PATH              "/run/mzd/camera.sock"
#define CAM_IPC_CMD_REGISTER_BUFFERS   1u
#define CAM_IPC_CMD_PRESENT            2u
#define CAM_IPC_CMD_STOP               3u
#define CAM_IPC_CMD_REGISTER_V2        4u
#define CAM_IPC_CMD_RELEASE            10u

/* DRM_FORMAT_RGB565 = fourcc_code('R', 'G', '1', '6') */
#define CAM_DRM_FORMAT_RGB565          0x36314752u
/* PresentMsg word 4 bit flag indicating low 8 bits carry camera_signal_state (0..=2) */
#define CAM_PRESENT_FLAG_SIGNAL        0x200u

/* Proven GC2000 Etnaviv + IPU2 IC prpvf zero-copy capture geometry */
#define CAM_RG16_WIDTH                 800u
#define CAM_RG16_HEIGHT                480u
#define CAM_RG16_STRIDE                1600u
#define CAM_RG16_BUF_SIZE              768000u

/* Fallback SHM dimensions when RG16 capture is running while camera.sock is disconnected */
#define CAM_SHM_FALLBACK_W             720u
#define CAM_SHM_FALLBACK_H             480u

#define CAM_DMABUF_MAX_BUFS            8u
#define CAM_DMABUF_MIN_V4L2_QUEUED     2u
#define CAM_IPC_RECONNECT_INTERVAL_MS  250u
/* Cold 6 V camera warmup grace window (ms) after VIDIOC_STREAMON during which unlocked
 * CAM_SIGNAL_WARMING DMABUF PRESENT frames are suppressed so:
 *   1. Guests keep showing a clean warming veil (no false "No Camera Signal" flash), and
 *   2. held_count stays 0 so adv7182_in_lock restarts V4L2 in-place with zero camera.sock teardown. */
#define CAM_WARMUP_GRACE_MS            600u

typedef struct {
    uint32_t cmd;
    uint32_t count;
    uint32_t width;
    uint32_t height;
    uint32_t y_stride;
    uint32_t u_offset;
    uint32_t v_offset;
    uint32_t uv_stride;
    uint32_t buf_size;
    uint32_t fourcc;
} CamRegisterBuffersV2Msg;

typedef struct {
    uint32_t cmd;
    uint32_t buf_idx;
    uint32_t seq;
    uint32_t fps_x10;
    uint32_t meta_word;
} CamPresentMsg;

typedef struct {
    uint32_t cmd;
    uint32_t buf_idx;
} CamReleaseMsg;

#if defined(__STDC_VERSION__) && __STDC_VERSION__ >= 201112L
_Static_assert(sizeof(CamRegisterBuffersV2Msg) == 40, "CamRegisterBuffersV2Msg must be 40 bytes");
_Static_assert(sizeof(CamPresentMsg) == 20, "CamPresentMsg must be 20 bytes");
_Static_assert(sizeof(CamReleaseMsg) == 8, "CamReleaseMsg must be 8 bytes");
#endif

static inline uint32_t cam_encode_present_signal(uint32_t sig_state) {
    return CAM_PRESENT_FLAG_SIGNAL | (sig_state & 0xFFu);
}

static inline void cam_fill_register_rg16(
    CamRegisterBuffersV2Msg *msg,
    uint32_t count,
    uint32_t width,
    uint32_t height,
    uint32_t stride,
    uint32_t buf_size)
{
    memset(msg, 0, sizeof(*msg));
    msg->cmd = CAM_IPC_CMD_REGISTER_V2;
    msg->count = count;
    msg->width = width;
    msg->height = height;
    msg->y_stride = stride;
    msg->u_offset = 0u;
    msg->v_offset = 0u;
    msg->uv_stride = 0u;
    msg->buf_size = buf_size;
    msg->fourcc = CAM_DRM_FORMAT_RGB565;
}

typedef enum {
    CAM_BUF_IN_V4L2 = 0,
    CAM_BUF_DEQUEUED = 1,
    CAM_BUF_HELD_BY_DAEMON = 2
} CamBufOwner;

typedef struct {
    uint32_t nbufs;
    uint32_t max_daemon_held;
    uint32_t held_count;
    uint8_t state[CAM_DMABUF_MAX_BUFS];
} CamDmabufRingState;

static inline void cam_dmabuf_ring_init(CamDmabufRingState *st, uint32_t nbufs) {
    memset(st, 0, sizeof(*st));
    if (nbufs > CAM_DMABUF_MAX_BUFS) {
        nbufs = CAM_DMABUF_MAX_BUFS;
    }
    st->nbufs = nbufs;
    st->max_daemon_held = (nbufs > CAM_DMABUF_MIN_V4L2_QUEUED)
        ? (nbufs - CAM_DMABUF_MIN_V4L2_QUEUED)
        : 0u;
    st->held_count = 0u;
    for (uint32_t i = 0u; i < nbufs; i++) {
        st->state[i] = (uint8_t)CAM_BUF_IN_V4L2;
    }
}

static inline int cam_dmabuf_ring_on_dqbuf(CamDmabufRingState *st, uint32_t idx) {
    if (idx >= st->nbufs) {
        return 0;
    }
    if (st->state[idx] == (uint8_t)CAM_BUF_HELD_BY_DAEMON && st->held_count > 0u) {
        st->held_count--;
    }
    st->state[idx] = (uint8_t)CAM_BUF_DEQUEUED;
    return 1;
}

static inline int cam_dmabuf_ring_can_present(const CamDmabufRingState *st) {
    return (st->max_daemon_held > 0u && st->held_count < st->max_daemon_held) ? 1 : 0;
}

static inline int cam_dmabuf_ring_mark_presented(CamDmabufRingState *st, uint32_t idx) {
    if (idx >= st->nbufs || st->state[idx] != (uint8_t)CAM_BUF_DEQUEUED) {
        return 0;
    }
    if (!cam_dmabuf_ring_can_present(st)) {
        return 0;
    }
    st->state[idx] = (uint8_t)CAM_BUF_HELD_BY_DAEMON;
    st->held_count++;
    return 1;
}

static inline void cam_dmabuf_ring_on_qbuf(CamDmabufRingState *st, uint32_t idx) {
    if (idx >= st->nbufs) {
        return;
    }
    if (st->state[idx] == (uint8_t)CAM_BUF_HELD_BY_DAEMON && st->held_count > 0u) {
        st->held_count--;
    }
    st->state[idx] = (uint8_t)CAM_BUF_IN_V4L2;
}

/* Returns 1 iff `idx` was held by the display consumer and MUST now be re-queued via VIDIOC_QBUF.
 * Returns 0 for stale, duplicate, out-of-range, or post-restart RELEASE messages. */
static inline int cam_dmabuf_ring_on_release(CamDmabufRingState *st, uint32_t idx) {
    if (idx >= st->nbufs || st->state[idx] != (uint8_t)CAM_BUF_HELD_BY_DAEMON) {
        return 0;
    }
    st->state[idx] = (uint8_t)CAM_BUF_IN_V4L2;
    if (st->held_count > 0u) {
        st->held_count--;
    }
    return 1;
}

/* Collect all daemon-held buffer indices on camera.sock disconnect and mark them IN_V4L2.
 * Leaves any currently CAM_BUF_DEQUEUED buffer untouched so the caller re-QBUFs it once. */
static inline uint32_t cam_dmabuf_ring_collect_reclaim(
    CamDmabufRingState *st, uint32_t *out_idxs, uint32_t max_out)
{
    uint32_t n = 0u;
    for (uint32_t i = 0u; i < st->nbufs; i++) {
        if (st->state[i] == (uint8_t)CAM_BUF_HELD_BY_DAEMON) {
            st->state[i] = (uint8_t)CAM_BUF_IN_V4L2;
            if (n < max_out) {
                out_idxs[n++] = i;
            }
        }
    }
    st->held_count = 0u;
    return n;
}

/* Reset all buffers back to CAM_BUF_IN_V4L2 immediately after STREAMOFF -> QBUF all -> STREAMON. */
static inline void cam_dmabuf_ring_on_stream_restart(CamDmabufRingState *st) {
    st->held_count = 0u;
    for (uint32_t i = 0u; i < st->nbufs; i++) {
        st->state[i] = (uint8_t)CAM_BUF_IN_V4L2;
    }
}

/* Returns 1 iff the consumer currently holds ZERO buffers (`held_count == 0` and no buffer
 * slot is in `CAM_BUF_HELD_BY_DAEMON`), proving `restart_stream` (STREAMOFF -> QBUF all ->
 * STREAMON on the same already-exported CMA DMABUFs) can run cleanly IN-PLACE without closing
 * `/run/mzd/camera.sock` or sending `CAM_IPC_CMD_STOP` (Wave 25). */
static inline int cam_dmabuf_ring_can_restart_inplace(const CamDmabufRingState *st) {
    if (st->held_count != 0u) {
        return 0;
    }
    for (uint32_t i = 0u; i < st->nbufs; i++) {
        if (st->state[i] == (uint8_t)CAM_BUF_HELD_BY_DAEMON) {
            return 0;
        }
    }
    return 1;
}

/* Returns 1 while a fresh STREAMON is still inside the cold camera lock warmup grace window
 * and ADV7182 has not locked yet (`sig_state == warming_sig`). Suppressing unlocked DMABUF
 * PRESENT frames during this brief window prevents a false "No Signal" flash AND keeps
 * `held_count == 0` so `adv7182_in_lock` executes in-place without tearing down `camera.sock`. */
static inline int cam_dmabuf_should_suppress_warming_present(
    uint32_t sig_state,
    uint32_t warming_sig,
    uint64_t now_ms,
    uint64_t streamon_ms,
    uint64_t grace_ms)
{
    if (sig_state != warming_sig || grace_ms == 0u || now_ms < streamon_ms) {
        return 0;
    }
    return ((now_ms - streamon_ms) < grace_ms) ? 1 : 0;
}

/* Pure restart-isolation transition executed right before STREAMOFF -> QBUF all -> STREAMON:
 * resets local buffer ownership and clears `last_ipc_try_ms` to 0 so the main loop reconnects
 * immediately on a fresh SOCK_SEQPACKET socket (dropping all pre-restart in-flight RELEASE
 * frames at the kernel boundary and forcing the display consumer to detach any pre-restart EGLImage).
 * Returns 1 iff an active IPC socket must be sent CAM_IPC_CMD_STOP and closed before restart. */
static inline int cam_dmabuf_ring_prepare_restart(
    CamDmabufRingState *st, int ipc_connected, uint64_t *last_ipc_try_ms)
{
    cam_dmabuf_ring_on_stream_restart(st);
    if (last_ipc_try_ms != NULL) {
        *last_ipc_try_ms = 0u;
    }
    return ipc_connected ? 1 : 0;
}

static inline int cam_ipc_should_retry_connect(
    uint64_t now_ms, uint64_t last_try_ms, uint64_t interval_ms)
{
    if (last_try_ms == 0u) {
        return 1;
    }
    return (now_ms >= last_try_ms && (now_ms - last_try_ms) >= interval_ms) ? 1 : 0;
}

static inline uint32_t cam_dmabuf_ring_in_v4l2_count(const CamDmabufRingState *st) {
    uint32_t n = 0u;
    for (uint32_t i = 0u; i < st->nbufs; i++) {
        if (st->state[i] == (uint8_t)CAM_BUF_IN_V4L2) {
            n++;
        }
    }
    return n;
}

/* Horizontal decimation for seamless SHM fallback when capturing 800x480 RGB565 while
 * camera.sock is disconnected (fits 720x480 RGB565 = 691,200 B <= CAM_SHM_SLOT_STRIDE). */
static inline void cam_downsample_rgb565_row(
    const uint16_t *src, int src_w, uint16_t *dst, int dst_w)
{
    if (src_w <= 0 || dst_w <= 0) {
        return;
    }
    if (src_w == dst_w) {
        memcpy(dst, src, (size_t)dst_w * sizeof(uint16_t));
        return;
    }
    for (int x = 0; x < dst_w; x++) {
        int sx = (int)(((uint32_t)x * (uint32_t)src_w) / (uint32_t)dst_w);
        if (sx >= src_w) {
            sx = src_w - 1;
        }
        dst[x] = src[sx];
    }
}

#endif /* MZD_CAM_DMABUF_IPC_H */
