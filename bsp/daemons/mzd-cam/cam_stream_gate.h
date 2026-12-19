/* SPDX-License-Identifier: GPL-3.0-or-later */
/*
 * Pure C11 Reverse-gated V4L2 DMA capture state machine and read-only `/run/mzd/state.shm`
 * seqlock Reverse reader for `mzd-cam` (Wave 19A).
 *
 * Guarantees:
 *   1. Zero idle DMA overhead: when Reverse is FALSE (normal forward driving), `mzd-cam` stays
 *      in `CAM_GATE_IDLE` (`VIDIOC_STREAMOFF`, 0 MB/s LPDDR2 DMA, 0 IPU2 EOF IRQs) while keeping
 *      `/dev/video6`, its exported CMA DMABUFs, and `/run/mzd/camera.sock` warm and registered.
 *   2. Instant FMVSS 111 wake: polls Reverse demand every `CAM_IDLE_POLL_MS` (20 ms) from BOTH
 *      `/run/mzd/camera.shm` (`CamShmHeader.demand`) AND `/run/mzd/state.shm` (`MZD_FLAG_REVERSE_ACTIVE`)
 *      so Reverse engagement immediately triggers `VIDIOC_STREAMON` well under 200 ms.
 *   3. Rapid R -> D -> R parking continuity: holds `VIDIOC_STREAMON` warm for `CAM_STREAM_COOLDOWN_MS`
 *      (3000 ms) after Reverse clears, returning to `CAM_GATE_STREAMING` with 0 ms latency if Reverse
 *      re-engages during cooldown, and cleanly entering `VIDIOC_STREAMOFF` once cooldown expires.
 *   4. Commit-after-ioctl safety: state advances to `STREAMING` / `IDLE` only when the caller commits
 *      a successful `VIDIOC_STREAMON` / `VIDIOC_STREAMOFF` ioctl.
 */
#ifndef MZD_CAM_STREAM_GATE_H
#define MZD_CAM_STREAM_GATE_H

#include <stddef.h>
#include <stdint.h>

#define CAM_STREAM_COOLDOWN_MS        3000u
#define CAM_IDLE_POLL_MS              20
#define CAM_ACTIVE_POLL_MS            200

/* Mirrors sdk/include/mzd.h (`struct mzd_state_shm` offsets 0..16) for standalone C11 builds. */
#define CAM_STATE_SHM_PATH            "/run/mzd/state.shm"
#define CAM_STATE_SHM_MAGIC_LE        0x53445A4Du /* "MZDS" little-endian */
#define CAM_STATE_SHM_VERSION         1u
#define CAM_STATE_SHM_SIZE            64u
#define CAM_STATE_FLAG_REVERSE_ACTIVE (1u << 2)   /* MZD_FLAG_REVERSE_ACTIVE */

typedef struct {
    uint32_t magic_le;
    uint16_t version;
    uint16_t size_bytes;
    uint32_t seq;
    uint32_t flags;
} CamStateShmPrefix;

#if defined(__STDC_VERSION__) && __STDC_VERSION__ >= 201112L
_Static_assert(sizeof(CamStateShmPrefix) == 16, "CamStateShmPrefix must match mzd_state_shm 0..16");
_Static_assert(offsetof(CamStateShmPrefix, seq) == 8, "mzd_state_shm.seq must be at offset 8");
_Static_assert(offsetof(CamStateShmPrefix, flags) == 12, "mzd_state_shm.flags must be at offset 12");
#endif

typedef enum {
    CAM_GATE_IDLE = 0,      /* VIDIOC_STREAMOFF: 0 MB/s DMA, 0 IPU2 IRQs */
    CAM_GATE_STREAMING = 1, /* VIDIOC_STREAMON: Reverse demand active (or always_on) */
    CAM_GATE_COOLDOWN = 2   /* VIDIOC_STREAMON: post-Reverse warm hold before STREAMOFF */
} CamStreamGatePhase;

typedef enum {
    CAM_GATE_ACT_NONE = 0,
    CAM_GATE_ACT_STREAMON = 1,
    CAM_GATE_ACT_STREAMOFF = 2
} CamStreamGateAction;

typedef struct {
    CamStreamGatePhase phase;
    uint64_t cooldown_start_ms;
    uint64_t cooldown_ms;
    uint32_t streamon_count;
    uint32_t streamoff_count;
    int always_on;
} CamStreamGate;

static inline void cam_stream_gate_init(CamStreamGate *g, uint64_t cooldown_ms, int always_on) {
    g->phase = CAM_GATE_IDLE;
    g->cooldown_start_ms = 0u;
    g->cooldown_ms = (cooldown_ms > 0u) ? cooldown_ms : (uint64_t)CAM_STREAM_COOLDOWN_MS;
    g->streamon_count = 0u;
    g->streamoff_count = 0u;
    g->always_on = always_on ? 1 : 0;
}

static inline int cam_stream_gate_is_streaming(const CamStreamGate *g) {
    return (g->phase != CAM_GATE_IDLE) ? 1 : 0;
}

static inline CamStreamGateAction cam_stream_gate_step(
    CamStreamGate *g, int demand, uint64_t now_ms)
{
    int active_req = (demand != 0 || g->always_on != 0) ? 1 : 0;
    switch (g->phase) {
    case CAM_GATE_IDLE:
        if (active_req) {
            return CAM_GATE_ACT_STREAMON;
        }
        return CAM_GATE_ACT_NONE;

    case CAM_GATE_STREAMING:
        if (!active_req) {
            g->phase = CAM_GATE_COOLDOWN;
            g->cooldown_start_ms = now_ms;
        }
        return CAM_GATE_ACT_NONE;

    case CAM_GATE_COOLDOWN:
        if (active_req) {
            g->phase = CAM_GATE_STREAMING;
            g->cooldown_start_ms = 0u;
            return CAM_GATE_ACT_NONE;
        }
        if (now_ms >= g->cooldown_start_ms && (now_ms - g->cooldown_start_ms) >= g->cooldown_ms) {
            return CAM_GATE_ACT_STREAMOFF;
        }
        return CAM_GATE_ACT_NONE;
    }
    return CAM_GATE_ACT_NONE;
}

static inline void cam_stream_gate_commit_streamon(CamStreamGate *g) {
    g->phase = CAM_GATE_STREAMING;
    g->cooldown_start_ms = 0u;
    g->streamon_count++;
}

static inline void cam_stream_gate_commit_streamoff(CamStreamGate *g) {
    g->phase = CAM_GATE_IDLE;
    g->cooldown_start_ms = 0u;
    g->streamoff_count++;
}

/* Compute bounded poll() timeout in ms:
 * - IDLE: 20 ms for fast FMVSS 111 Reverse wake with ~0% CPU.
 * - COOLDOWN: min(remaining, CAM_ACTIVE_POLL_MS) (>= 1 ms) so STREAMOFF fires promptly even if
 *   no V4L2 frames are arriving (e.g. bench CMU with no camera plugged in).
 * - STREAMING: CAM_ACTIVE_POLL_MS (200 ms). */
static inline int cam_stream_gate_poll_timeout_ms(const CamStreamGate *g, uint64_t now_ms) {
    if (g->phase == CAM_GATE_IDLE) {
        return CAM_IDLE_POLL_MS;
    }
    if (g->phase == CAM_GATE_COOLDOWN) {
        if (now_ms < g->cooldown_start_ms) {
            return CAM_ACTIVE_POLL_MS;
        }
        uint64_t elapsed = now_ms - g->cooldown_start_ms;
        if (elapsed >= g->cooldown_ms) {
            return 1;
        }
        uint64_t rem = g->cooldown_ms - elapsed;
        if (rem > (uint64_t)CAM_ACTIVE_POLL_MS) {
            return CAM_ACTIVE_POLL_MS;
        }
        return (rem == 0u) ? 1 : (int)rem;
    }
    return CAM_ACTIVE_POLL_MS;
}

/* Lock-free bounded seqlock read of MZD_FLAG_REVERSE_ACTIVE from page-aligned /run/mzd/state.shm.
 * Returns 1 if header is valid and REVERSE_ACTIVE is set; 0 if clear, invalid, or torn. */
static inline int cam_state_shm_read_reverse(
    const volatile CamStateShmPrefix *p, size_t mapped_len)
{
    if (p == NULL || mapped_len < CAM_STATE_SHM_SIZE) {
        return 0;
    }
    for (int attempt = 0; attempt < 8; attempt++) {
        uint32_t seq1 = p->seq;
        if ((seq1 & 1u) != 0u) {
            continue;
        }
        __sync_synchronize();
        uint32_t magic = p->magic_le;
        uint16_t ver = p->version;
        uint16_t sz = p->size_bytes;
        uint32_t flags = p->flags;
        __sync_synchronize();
        uint32_t seq2 = p->seq;
        if (seq1 == seq2) {
            if (magic != CAM_STATE_SHM_MAGIC_LE
                || ver != CAM_STATE_SHM_VERSION
                || sz < CAM_STATE_SHM_SIZE) {
                return 0;
            }
            return ((flags & CAM_STATE_FLAG_REVERSE_ACTIVE) != 0u) ? 1 : 0;
        }
    }
    return 0;
}

static inline int cam_fuse_reverse_demand(uint32_t cam_shm_demand, int state_shm_reverse) {
    return (cam_shm_demand != 0u || state_shm_reverse != 0) ? 1 : 0;
}

#endif /* MZD_CAM_STREAM_GATE_H */
