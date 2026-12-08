/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Host unit tests for backup camera FIM / IN_LOCK resync state machine & non-blocking event drain (Drive #3/#4). */

#include "cam_resync_policy.h"

#include <assert.h>
#include <stdio.h>

typedef struct {
    int pri_ready;
    int poll_calls;
    int dq_calls;
    int storm_mode;
    int return_eagain;
    int queue_idx;
    int queue_len;
    uint32_t types[4];
} MockDrainCtx;

static int mock_poll_pri(void *ctx_ptr) {
    MockDrainCtx *c = (MockDrainCtx *)ctx_ptr;
    c->poll_calls++;
    if (c->storm_mode) {
        return 1;
    }
    return c->pri_ready && (c->queue_idx < c->queue_len || c->return_eagain);
}

static int mock_dqevent(void *ctx_ptr, uint32_t *out_type, uint32_t *out_pending) {
    MockDrainCtx *c = (MockDrainCtx *)ctx_ptr;
    c->dq_calls++;
    if (c->return_eagain) {
        return -1;
    }
    if (c->storm_mode) {
        *out_type = 0x08000001u;
        *out_pending = 1u;
        return 0;
    }
    if (c->queue_idx >= c->queue_len) {
        return -1;
    }
    *out_type = c->types[c->queue_idx++];
    *out_pending = (uint32_t)(c->queue_len - c->queue_idx);
    return 0;
}

int main(void) {
    CamResyncState st;
    cam_resync_init(&st);

    /* 1. Idle in Park (demand=0): FIM / buf error never trigger resync. */
    assert(cam_resync_on_demand(&st, 0) == 0);
    assert(cam_resync_should_fim(&st, /*demand=*/0, /*i2c_ok=*/1, /*hw_locked=*/0, 1000) == 0);
    assert(cam_resync_should_buf_err(&st, /*demand=*/0, 1000) == 0);

    /* 2. Park -> Reverse (demand 0 -> 1): MUST request draining stale queued FIM events! */
    assert(cam_resync_on_demand(&st, 1) == 1);
    assert(cam_resync_on_demand(&st, 1) == 0); /* steady demand=1 does not re-trigger drain */

    /* 3. Drive #3 bug: FIM arriving while camera is still warming up (hw_locked==0) OR before
     *    the 1-shot IN_LOCK snap MUST NOT fire a premature resync (prevents 1.33s double stall!). */
    assert(cam_resync_should_fim(&st, 1, 1, /*hw_locked=*/0, 1100) == 0);
    assert(cam_resync_should_fim(&st, 1, 1, /*hw_locked=*/1, 1150) == 0); /* snap not done yet */

    /* 4. First hardware lock of this Reverse session -> triggers ONE latched V-sync snap. */
    assert(cam_resync_should_in_lock_snap(&st, 1, /*hw_locked=*/0) == 0);
    assert(cam_resync_should_in_lock_snap(&st, 1, /*hw_locked=*/1) == 1);
    cam_resync_record_in_lock_snap(&st, 1200);
    assert(cam_resync_should_in_lock_snap(&st, 1, /*hw_locked=*/1) == 0); /* strictly 1-shot */

    /* 5. FIM within 3000ms cooldown after snap -> suppressed. */
    assert(cam_resync_should_fim(&st, 1, 1, 1, 2000) == 0);
    assert(cam_resync_should_fim(&st, 1, 1, 1, 4199) == 0);

    /* 6. Genuine post-lock FIM glitches after cooldown -> allowed up to MAX_FIM_RESYNCS_PER_REVERSE (2),
     *    then CAPPED so an off-spec analog camera crystal can NEVER infinite-loop every ~1s! */
    assert(cam_resync_should_fim(&st, 1, 1, 1, 4200) == 1);
    cam_resync_record_fim(&st, 4200);
    assert(st.fim_resyncs_this_reverse == 1);

    assert(cam_resync_should_fim(&st, 1, 1, 1, 7199) == 0); /* cooldown */
    assert(cam_resync_should_fim(&st, 1, 1, 1, 7200) == 1);
    cam_resync_record_fim(&st, 7200);
    assert(st.fim_resyncs_this_reverse == 2);
    assert(cam_resync_fim_cap_reached(&st) == 1);

    /* 3rd FIM event in same Reverse engagement -> capped (returns 0 forever until Reverse exit)! */
    assert(cam_resync_should_fim(&st, 1, 1, 1, 20000) == 0);
    assert(cam_resync_should_fim(&st, 1, 1, 1, 90000) == 0);

    /* Hardware V4L2_BUF_FLAG_ERROR still recovers after cooldown even if FIM cap reached. */
    assert(cam_resync_should_buf_err(&st, 1, 8000) == 0);
    assert(cam_resync_should_buf_err(&st, 1, 10200) == 1);
    cam_resync_record_buf_err(&st, 10200);

    /* 7. Exit Reverse (1 -> 0) and re-enter (0 -> 1): fresh 1-shot snap + fresh FIM cap budget! */
    assert(cam_resync_on_demand(&st, 0) == 0);
    assert(st.fim_resyncs_this_reverse == 0);
    assert(st.snap_done == 0);
    assert(cam_resync_on_demand(&st, 1) == 1);
    assert(cam_resync_should_in_lock_snap(&st, 1, 1) == 1);
    cam_resync_record_in_lock_snap(&st, 30000);
    assert(cam_resync_should_fim(&st, 1, 1, 1, 33000) == 1);

    /* 8. Legacy mode (i2c_ok == 0): FIM allowed after cooldown without IN_LOCK gate, still capped at 2. */
    cam_resync_init(&st);
    assert(cam_resync_on_demand(&st, 1) == 1);
    assert(cam_resync_should_fim(&st, 1, /*i2c_ok=*/0, /*hw_locked=*/-1, 1000) == 1);
    cam_resync_record_fim(&st, 1000);
    assert(cam_resync_should_fim(&st, 1, 0, -1, 4000) == 1);
    cam_resync_record_fim(&st, 4000);
    assert(cam_resync_should_fim(&st, 1, 0, -1, 9000) == 0); /* capped */

    /* 9. Drive #4 bench P0 catch: drain MUST poll POLLPRI first (0 dqevent calls when queue empty ->
     *    never blocks in kernel v4l2_event_dequeue!), handle EAGAIN/ENOENT, drain mixed queues,
     *    and bound runaway storms to CAM_FIM_DRAIN_MAX_EVENTS (64)! */
    {
        MockDrainCtx empty = {0};
        assert(cam_drain_events_nonblocking(mock_poll_pri, mock_dqevent, &empty, 0x08000001u) == 0);
        assert(empty.poll_calls == 1);
        assert(empty.dq_calls == 0); /* MUST NOT call VIDIOC_DQEVENT when POLLPRI not ready! */

        MockDrainCtx eagain = {0};
        eagain.pri_ready = 1;
        eagain.return_eagain = 1;
        assert(cam_drain_events_nonblocking(mock_poll_pri, mock_dqevent, &eagain, 0x08000001u) == 0);
        assert(eagain.dq_calls == 1);

        MockDrainCtx mixed = {0};
        mixed.pri_ready = 1;
        mixed.queue_len = 2;
        mixed.types[0] = 0x12345678u;
        mixed.types[1] = 0x08000001u;
        assert(cam_drain_events_nonblocking(mock_poll_pri, mock_dqevent, &mixed, 0x08000001u) == 1);
        assert(mixed.dq_calls == 2);

        MockDrainCtx storm = {0};
        storm.storm_mode = 1;
        assert(cam_drain_events_nonblocking(mock_poll_pri, mock_dqevent, &storm, 0x08000001u) == 1);
        assert(storm.dq_calls == CAM_FIM_DRAIN_MAX_EVENTS);
    }

    /* 10. Drive #9 OEM-beating background pre-lock & instant <16 ms Reverse entry:
     *     - Continuous read-only ADV7182 poll cadence (150ms unlocked, 500ms locked, always when demand=1).
     *     - Boot / <15 km/h background lock triggers 1-shot snap BEFORE Reverse engages.
     *     - Shifting into Reverse preserves bg_locked_snapped -> ZERO redundant STREAMOFF/STREAMON!
     *     - Highway 0x004b shutoff (hw_locked -> 0) clears bg_locked_snapped so next low-speed
     *       pre-warm cleanly runs a fresh background 1-shot snap before parking! */
    {
        CamResyncState bg;
        cam_resync_init(&bg);
        assert(cam_resync_should_poll_i2c_now(0, -1, 0, 100, 0) == 1);
        assert(cam_resync_should_poll_i2c_now(0, 0, 0, 200, 100) == 0);
        assert(cam_resync_should_poll_i2c_now(0, 0, 0, 250, 100) == 1);
        assert(cam_resync_should_poll_i2c_now(1, 1, 1, 101, 100) == 1);

        /* Camera warming up in background (demand=0, hw_locked=0) -> no snap yet */
        assert(cam_resync_on_bg_lock_sample(&bg, 0) == 0);
        assert(bg.bg_locked_snapped == 0);

        /* OEM camera finishes cold boot at t=1050ms -> background 1-shot snap fires NOW! */
        assert(cam_resync_on_bg_lock_sample(&bg, 1) == 1);
        cam_resync_record_bg_in_lock_snap(&bg, 1050);
        assert(bg.bg_locked_snapped == 1);
        assert(bg.snap_done == 1);
        assert(cam_resync_on_bg_lock_sample(&bg, 1) == 0); /* strictly 1-shot */
        assert(cam_resync_should_poll_i2c_now(0, 1, 1, 1400, 1050) == 0);
        assert(cam_resync_should_poll_i2c_now(0, 1, 1, 1550, 1050) == 1);

        /* Shift into Reverse at t=5000ms -> rising edge drains FIM, preserves snap_done=1 (0 ms resync!) */
        assert(cam_resync_on_demand_preserve_bg_lock(&bg, 1, 1) == 1);
        assert(bg.snap_done == 1);
        assert(cam_resync_on_bg_lock_sample(&bg, 1) == 0);
        assert(cam_resync_should_in_lock_snap(&bg, 1, 1) == 0);

        /* Exit Reverse -> drive onto highway -> 0x004b turns OFF -> hw_locked drops to 0 */
        assert(cam_resync_on_demand_preserve_bg_lock(&bg, 0, 1) == 0);
        assert(bg.bg_locked_snapped == 1);
        assert(cam_resync_on_bg_lock_sample(&bg, 0) == 0);
        assert(bg.bg_locked_snapped == 0);
        assert(bg.snap_done == 0);

        /* Exit highway (<15 km/h) -> 0x004b turns ON -> ADV7182 locks in background -> fresh snap! */
        assert(cam_resync_on_bg_lock_sample(&bg, 1) == 1);
        cam_resync_record_bg_in_lock_snap(&bg, 120000);
        assert(bg.bg_locked_snapped == 1);
        assert(cam_resync_on_demand_preserve_bg_lock(&bg, 1, 1) == 1);
        assert(bg.snap_done == 1);
    }

    printf("test_cam_resync_policy: ALL PASS\n");
    return 0;
}
