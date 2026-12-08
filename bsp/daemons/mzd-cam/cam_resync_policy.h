/* SPDX-License-Identifier: GPL-3.0-or-later */
/*
 * Pure C11 state machine governing backup camera FIM / IN_LOCK / V4L2_BUF_FLAG_ERROR resyncs.
 *
 * Guarantees (Drive #3 -> Drive #4):
 *   1. Park -> Reverse (demand 0 -> 1) requests draining stale queued FIM events and resets
 *      per-session counters so stale Park events never trigger a Reverse-enter double stall.
 *   2. When ADV7182 I2C lock telemetry is available, FIM events arriving while unlocked or
 *      before the 1-shot IN_LOCK V-sync snap are ignored.
 *   3. Post-lock FIM resyncs enforce a 3000 ms cooldown AND a strict cap of 2 resyncs per
 *      Reverse engagement so an off-spec OEM analog camera oscillator can never cause an
 *      infinite ~1 s reset loop.
 *   4. Hardware V4L2_BUF_FLAG_ERROR (IPU NFB4EOF) recovery stays active across cooldowns.
 */
#ifndef GREENLIGHT_CAM_RESYNC_POLICY_H
#define GREENLIGHT_CAM_RESYNC_POLICY_H

#include <stdint.h>

#define FIM_RESYNC_COOLDOWN_MS      3000u
#define MAX_FIM_RESYNCS_PER_REVERSE 2u
#define CAM_FIM_DRAIN_MAX_EVENTS    64
#define CAM_BG_I2C_POLL_UNLOCKED_MS 150u
#define CAM_BG_I2C_POLL_LOCKED_MS   500u

typedef int (*CamPollPriFn)(void *ctx);
typedef int (*CamDqEventFn)(void *ctx, uint32_t *out_type, uint32_t *out_pending);

/* Non-blocking, bounded V4L2 event drain:
 * ALWAYS checks poll(POLLPRI, timeout=0) BEFORE invoking VIDIOC_DQEVENT so kernel
 * v4l2_event_dequeue() can NEVER sleep/deadlock on an empty queue, stops immediately
 * on ENOENT/EAGAIN (dq_fn < 0) or pending == 0, and caps iterations at CAM_FIM_DRAIN_MAX_EVENTS. */
static inline int cam_drain_events_nonblocking(
    CamPollPriFn poll_pri_fn, CamDqEventFn dq_fn, void *ctx, uint32_t target_type)
{
    int saw_target = 0;
    for (int i = 0; i < CAM_FIM_DRAIN_MAX_EVENTS; i++) {
        if (!poll_pri_fn(ctx)) {
            break;
        }
        uint32_t ev_type = 0;
        uint32_t pending = 0;
        if (dq_fn(ctx, &ev_type, &pending) < 0) {
            break;
        }
        if (ev_type == target_type) {
            saw_target = 1;
        }
        if (pending == 0u) {
            break;
        }
    }
    return saw_target;
}

typedef struct {
    int prev_demand;
    int snap_done;
    int bg_locked_snapped;
    unsigned fim_resyncs_this_reverse;
    int fim_cap_logged;
    uint64_t last_resync_ms;
} CamResyncState;

static inline void cam_resync_init(CamResyncState *st) {
    st->prev_demand = 0;
    st->snap_done = 0;
    st->bg_locked_snapped = 0;
    st->fim_resyncs_this_reverse = 0;
    st->fim_cap_logged = 0;
    st->last_resync_ms = 0;
}

/* Update Reverse demand state. Returns 1 on a 0 -> 1 rising edge (caller must drain stale FIM events). */
static inline int cam_resync_on_demand(CamResyncState *st, int demand) {
    if (!demand) {
        st->prev_demand = 0;
        st->snap_done = 0;
        st->fim_resyncs_this_reverse = 0;
        st->fim_cap_logged = 0;
        return 0;
    }
    if (!st->prev_demand) {
        st->prev_demand = 1;
        st->snap_done = 0;
        st->fim_resyncs_this_reverse = 0;
        st->fim_cap_logged = 0;
        return 1;
    }
    return 0;
}

static inline int cam_resync_cooldown_ok(const CamResyncState *st, uint64_t now_ms) {
    if (st->last_resync_ms == 0) {
        return 1;
    }
    if (now_ms < st->last_resync_ms) {
        return 0;
    }
    return (now_ms - st->last_resync_ms) >= FIM_RESYNC_COOLDOWN_MS;
}

static inline int cam_resync_fim_cap_reached(const CamResyncState *st) {
    return st->fim_resyncs_this_reverse >= MAX_FIM_RESYNCS_PER_REVERSE;
}

static inline int cam_resync_should_in_lock_snap(const CamResyncState *st, int demand, int hw_locked) {
    return (demand && hw_locked == 1 && !st->snap_done) ? 1 : 0;
}

static inline void cam_resync_record_in_lock_snap(CamResyncState *st, uint64_t now_ms) {
    st->snap_done = 1;
    st->last_resync_ms = now_ms;
}

static inline int cam_resync_should_fim(
    const CamResyncState *st, int demand, int i2c_ok, int hw_locked, uint64_t now_ms)
{
    if (!demand) {
        return 0;
    }
    if (i2c_ok && (hw_locked != 1 || !st->snap_done)) {
        return 0;
    }
    if (cam_resync_fim_cap_reached(st)) {
        return 0;
    }
    return cam_resync_cooldown_ok(st, now_ms);
}

static inline void cam_resync_record_fim(CamResyncState *st, uint64_t now_ms) {
    st->fim_resyncs_this_reverse++;
    st->last_resync_ms = now_ms;
}

static inline int cam_resync_should_buf_err(const CamResyncState *st, int demand, uint64_t now_ms) {
    if (!demand) {
        return 0;
    }
    return cam_resync_cooldown_ok(st, now_ms);
}

static inline void cam_resync_record_buf_err(CamResyncState *st, uint64_t now_ms) {
    st->last_resync_ms = now_ms;
}

/* Decide whether to read-only poll ADV7182 STATUS1/STATUS3 on this frame:
 * - While Reverse is active (demand=1): every frame (30 Hz).
 * - While idle/pre-warming (demand=0): every 150 ms until locked+snapped, then 500 ms to detect
 *   highway 0x004b power-off so the next low-speed pre-warm triggers a fresh background V-sync snap. */
static inline int cam_resync_should_poll_i2c_now(
    int demand, int bg_hw_locked, int bg_locked_snapped, uint64_t now_ms, uint64_t last_poll_ms)
{
    if (demand || last_poll_ms == 0u) {
        return 1;
    }
    if (now_ms < last_poll_ms) {
        return 1;
    }
    uint64_t interval = (bg_hw_locked == 1 && bg_locked_snapped)
        ? (uint64_t)CAM_BG_I2C_POLL_LOCKED_MS
        : (uint64_t)CAM_BG_I2C_POLL_UNLOCKED_MS;
    return ((now_ms - last_poll_ms) >= interval) ? 1 : 0;
}

/* Process a read-only ADV7182 lock sample (even while demand==0!).
 * - When hw_locked==0 (power-off / unlocked): clears bg_locked_snapped & snap_done.
 * - When hw_locked==1 and not yet snapped: returns 1 so caller runs 1-shot adv7182_in_lock
 *   STREAMOFF -> re-QBUF -> STREAMON immediately (in the background before Reverse engages!). */
static inline int cam_resync_on_bg_lock_sample(CamResyncState *st, int hw_locked) {
    if (hw_locked == 0) {
        st->bg_locked_snapped = 0;
        st->snap_done = 0;
        return 0;
    }
    if (hw_locked == 1 && !st->bg_locked_snapped && !st->snap_done) {
        return 1;
    }
    return 0;
}

static inline void cam_resync_record_bg_in_lock_snap(CamResyncState *st, uint64_t now_ms) {
    st->bg_locked_snapped = 1;
    st->snap_done = 1;
    st->last_resync_ms = now_ms;
}

/* Reverse demand edge helper that preserves an already-valid background ADV7182 lock+snap so
 * shifting into Reverse enters with <16 ms instant video (ZERO redundant STREAMOFF/STREAMON!). */
static inline int cam_resync_on_demand_preserve_bg_lock(
    CamResyncState *st, int demand, int bg_hw_locked)
{
    int edge = cam_resync_on_demand(st, demand);
    if (bg_hw_locked == 0) {
        st->bg_locked_snapped = 0;
    } else if (st->bg_locked_snapped && bg_hw_locked == 1) {
        st->snap_done = 1;
    }
    return edge;
}

#endif /* GREENLIGHT_CAM_RESYNC_POLICY_H */
