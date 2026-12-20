/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Host unit tests for zero-copy RG16 DMABUF camera IPC & V4L2 ring ownership state machine. */
#include <assert.h>
#include <stdint.h>
#include <stdio.h>

#include "cam_dmabuf_ipc.h"
#include "cam_shm_rgb565.h"

static void test_wire_contract(void) {
    assert(sizeof(CamRegisterBuffersV2Msg) == 40);
    assert(sizeof(CamPresentMsg) == 20);
    assert(sizeof(CamReleaseMsg) == 8);

    CamRegisterBuffersV2Msg reg;
    cam_fill_register_rg16(&reg, 4u, 800u, 480u, 1600u, 768000u);
    assert(reg.cmd == CAM_IPC_CMD_REGISTER_V2);
    assert(reg.count == 4u);
    assert(reg.width == 800u);
    assert(reg.height == 480u);
    assert(reg.y_stride == 1600u);
    assert(reg.u_offset == 0u);
    assert(reg.v_offset == 0u);
    assert(reg.uv_stride == 0u);
    assert(reg.buf_size == 768000u);
    assert(reg.fourcc == 0x36314752u); /* 'RG16' */

    assert(cam_encode_present_signal(0u) == 0x200u);
    assert(cam_encode_present_signal(1u) == 0x201u);
    assert(cam_encode_present_signal(2u) == 0x202u);
    assert((cam_encode_present_signal(2u) & 0x100u) == 0u); /* Disjoint from CarPlay luma flag */
}

static void test_ring_starvation_guard_and_normal_cycle(void) {
    CamDmabufRingState st;
    cam_dmabuf_ring_init(&st, 4u);
    assert(st.nbufs == 4u);
    assert(st.max_daemon_held == 2u);
    assert(st.held_count == 0u);
    assert(cam_dmabuf_ring_in_v4l2_count(&st) == 4u);

    /* Frame 0: DQBUF(0) -> PRESENT(0) -> held=1, in_v4l2=3 */
    assert(cam_dmabuf_ring_on_dqbuf(&st, 0u) == 1);
    assert(cam_dmabuf_ring_can_present(&st) == 1);
    assert(cam_dmabuf_ring_mark_presented(&st, 0u) == 1);
    assert(st.held_count == 1u);
    assert(cam_dmabuf_ring_in_v4l2_count(&st) == 3u);

    /* Frame 1: DQBUF(1) -> PRESENT(1) -> held=2, in_v4l2=2 (IDMAC minimum preserved!) */
    assert(cam_dmabuf_ring_on_dqbuf(&st, 1u) == 1);
    assert(cam_dmabuf_ring_can_present(&st) == 1);
    assert(cam_dmabuf_ring_mark_presented(&st, 1u) == 1);
    assert(st.held_count == 2u);
    assert(cam_dmabuf_ring_in_v4l2_count(&st) == 2u);

    /* Frame 2 arrives while daemon still holds 0 & 1 -> MUST NOT present; re-QBUF immediately! */
    assert(cam_dmabuf_ring_on_dqbuf(&st, 2u) == 1);
    assert(cam_dmabuf_ring_can_present(&st) == 0);
    assert(cam_dmabuf_ring_mark_presented(&st, 2u) == 0);
    cam_dmabuf_ring_on_qbuf(&st, 2u);
    assert(st.held_count == 2u);
    assert(cam_dmabuf_ring_in_v4l2_count(&st) == 2u);

    /* Daemon VSYNC flips to 1 and sends RELEASE(0) -> QBUF(0) -> held=1, in_v4l2=3 */
    assert(cam_dmabuf_ring_on_release(&st, 0u) == 1);
    assert(st.held_count == 1u);
    assert(cam_dmabuf_ring_in_v4l2_count(&st) == 3u);

    /* Duplicate/stale/out-of-range RELEASE(0) or RELEASE(99) MUST be ignored (0 = no QBUF!) */
    assert(cam_dmabuf_ring_on_release(&st, 0u) == 0);
    assert(cam_dmabuf_ring_on_release(&st, 2u) == 0);
    assert(cam_dmabuf_ring_on_release(&st, 99u) == 0);
    assert(st.held_count == 1u);
}

static void test_disconnect_reclaim_excludes_active_dqbuf(void) {
    CamDmabufRingState st;
    cam_dmabuf_ring_init(&st, 4u);

    assert(cam_dmabuf_ring_on_dqbuf(&st, 0u) == 1);
    assert(cam_dmabuf_ring_mark_presented(&st, 0u) == 1);
    assert(cam_dmabuf_ring_on_dqbuf(&st, 1u) == 1);
    assert(cam_dmabuf_ring_mark_presented(&st, 1u) == 1);
    /* Suppose buffer 2 is currently dequeued in the active loop iteration when socket drops */
    assert(cam_dmabuf_ring_on_dqbuf(&st, 2u) == 1);

    uint32_t reclaim[CAM_DMABUF_MAX_BUFS];
    uint32_t n = cam_dmabuf_ring_collect_reclaim(&st, reclaim, CAM_DMABUF_MAX_BUFS);
    assert(n == 2u);
    assert(reclaim[0] == 0u);
    assert(reclaim[1] == 1u);
    assert(st.held_count == 0u);
    /* Buffer 2 stays DEQUEUED so active loop re-QBUFs it once (zero double-QBUF!) */
    assert(st.state[2] == CAM_BUF_DEQUEUED);
    cam_dmabuf_ring_on_qbuf(&st, 2u);
    assert(cam_dmabuf_ring_in_v4l2_count(&st) == 4u);
}

static void test_stream_restart_ignores_late_release(void) {
    CamDmabufRingState st;
    cam_dmabuf_ring_init(&st, 4u);

    assert(cam_dmabuf_ring_on_dqbuf(&st, 3u) == 1);
    assert(cam_dmabuf_ring_mark_presented(&st, 3u) == 1);
    assert(st.held_count == 1u);

    /* P1-1: Prepare restart closes active IPC socket, zeroes reconnect timestamp for immediate
     * next-tick re-registration, and resets all 4 buffers to IN_V4L2 before STREAMOFF/QBUF/STREAMON. */
    uint64_t last_try_ms = 12345u;
    assert(cam_dmabuf_ring_prepare_restart(&st, /*ipc_connected=*/1, &last_try_ms) == 1);
    assert(last_try_ms == 0u);
    assert(cam_ipc_should_retry_connect(100u, last_try_ms, CAM_IPC_RECONNECT_INTERVAL_MS) == 1);
    assert(cam_ipc_should_retry_connect(200u, 100u, CAM_IPC_RECONNECT_INTERVAL_MS) == 0);
    assert(cam_ipc_should_retry_connect(350u, 100u, CAM_IPC_RECONNECT_INTERVAL_MS) == 1);
    assert(st.held_count == 0u);
    assert(cam_dmabuf_ring_in_v4l2_count(&st) == 4u);

    /* Without an active IPC socket, prepare_restart still resets ring & returns 0 (no STOP needed). */
    last_try_ms = 5000u;
    assert(cam_dmabuf_ring_prepare_restart(&st, /*ipc_connected=*/0, &last_try_ms) == 0);
    assert(last_try_ms == 0u);

    /* Late in-flight RELEASE(3) from display consumer MUST be ignored (already re-QBUF'd!) */
    assert(cam_dmabuf_ring_on_release(&st, 3u) == 0);
    assert(cam_dmabuf_ring_in_v4l2_count(&st) == 4u);

    /* Post-restart fresh socket lifecycle: drop bufs 0 & 1, then PRESENT(2) and PRESENT(3).
     * Stale pre-restart RELEASE(3) was dropped when old socket closed, so post-restart buf 3
     * remains safely held by display consumer until post-restart RELEASE(2) / RELEASE(3) arrives! */
    assert(cam_dmabuf_ring_on_dqbuf(&st, 0u) == 1);
    cam_dmabuf_ring_on_qbuf(&st, 0u);
    assert(cam_dmabuf_ring_on_dqbuf(&st, 1u) == 1);
    cam_dmabuf_ring_on_qbuf(&st, 1u);
    assert(cam_dmabuf_ring_on_dqbuf(&st, 2u) == 1);
    assert(cam_dmabuf_ring_mark_presented(&st, 2u) == 1);
    assert(cam_dmabuf_ring_on_dqbuf(&st, 3u) == 1);
    assert(cam_dmabuf_ring_mark_presented(&st, 3u) == 1);
    assert(st.held_count == 2u);
    assert(st.state[3] == CAM_BUF_HELD_BY_DAEMON);
    assert(cam_dmabuf_ring_in_v4l2_count(&st) == 2u);
}

static void test_two_buffer_ring_never_starves_idmac(void) {
    CamDmabufRingState st;
    cam_dmabuf_ring_init(&st, 2u);
    assert(st.max_daemon_held == 0u);
    assert(cam_dmabuf_ring_can_present(&st) == 0);
}

static void test_rgb565_800_to_720_shm_fallback_downsample(void) {
    uint16_t src[800];
    uint16_t dst[720];
    for (int x = 0; x < 800; x++) {
        src[x] = (uint16_t)x;
    }
    cam_downsample_rgb565_row(src, 800, dst, 720);
    assert(dst[0] == 0u);
    assert(dst[360] == 400u);
    assert(dst[719] == 798u);
    for (int x = 1; x < 720; x++) {
        assert(dst[x] > dst[x - 1]);
    }
    /* Verify fallback frame fits cleanly in CAM_SHM_SLOT_STRIDE */
    assert((size_t)CAM_SHM_FALLBACK_W * (size_t)CAM_SHM_FALLBACK_H * 2u <= CAM_SHM_SLOT_STRIDE);

    /* Identity passthrough */
    uint16_t same[720];
    cam_downsample_rgb565_row(dst, 720, same, 720);
    for (int x = 0; x < 720; x++) {
        assert(same[x] == dst[x]);
    }
}

static void test_six_buffer_vdic_60p_vsync_headroom(void) {
    CamDmabufRingState st;
    cam_dmabuf_ring_init(&st, 6u);
    assert(st.nbufs == 6u);
    assert(st.max_daemon_held == 4u);
    assert(cam_dmabuf_ring_in_v4l2_count(&st) == 6u);

    /* At 59.94 fps vs 60.011 Hz LVDS VSYNC, display consumer holds 3 simultaneous buffers during
     * swap_buffers() (buf 0 retiring, buf 1 scanning out, buf 2 pending) while IDMAC keeps 3 queued! */
    for (uint32_t i = 0u; i < 3u; i++) {
        assert(cam_dmabuf_ring_on_dqbuf(&st, i) == 1);
        assert(cam_dmabuf_ring_can_present(&st) == 1);
        assert(cam_dmabuf_ring_mark_presented(&st, i) == 1);
    }
    assert(st.held_count == 3u);
    assert(cam_dmabuf_ring_in_v4l2_count(&st) == 3u);
    /* Even a 4th transient frame before RELEASE still preserves >= 2 IDMAC buffers */
    assert(cam_dmabuf_ring_on_dqbuf(&st, 3u) == 1);
    assert(cam_dmabuf_ring_can_present(&st) == 1);
    assert(cam_dmabuf_ring_mark_presented(&st, 3u) == 1);
    assert(st.held_count == 4u);
    assert(cam_dmabuf_ring_in_v4l2_count(&st) == 2u);
    /* 5th frame before RELEASE MUST stay in V4L2 so IDMAC never drops below 2 */
    assert(cam_dmabuf_ring_on_dqbuf(&st, 4u) == 1);
    assert(cam_dmabuf_ring_can_present(&st) == 0);
    cam_dmabuf_ring_on_qbuf(&st, 4u);
    assert(cam_dmabuf_ring_in_v4l2_count(&st) == 2u);
    /* VSYNC releases buf 0 -> returns cleanly to V4L2 */
    assert(cam_dmabuf_ring_on_release(&st, 0u) == 1);
    assert(st.held_count == 3u);
    assert(cam_dmabuf_ring_in_v4l2_count(&st) == 3u);
}

static void test_inplace_restart_and_warmup_grace(void) {
    CamDmabufRingState st;
    cam_dmabuf_ring_init(&st, 4u);

    /* Fresh ring (held == 0) can restart V4L2 in-place without tearing down camera.sock! */
    assert(cam_dmabuf_ring_can_restart_inplace(&st) == 1);

    /* Even with a locally dequeued frame (not presented to consumer), held == 0 -> in-place OK! */
    assert(cam_dmabuf_ring_on_dqbuf(&st, 0u) == 1);
    assert(cam_dmabuf_ring_can_restart_inplace(&st) == 1);

    /* Once consumer holds >= 1 buffer, in-place restart MUST return 0 (fallback to IPC reset). */
    assert(cam_dmabuf_ring_mark_presented(&st, 0u) == 1);
    assert(cam_dmabuf_ring_can_restart_inplace(&st) == 0);

    /* After consumer releases all held buffers, in-place restart is allowed again! */
    assert(cam_dmabuf_ring_on_release(&st, 0u) == 1);
    assert(cam_dmabuf_ring_can_restart_inplace(&st) == 1);

    /* Cold warmup grace window suppresses CAM_SIGNAL_WARMING (1) only for < CAM_WARMUP_GRACE_MS. */
    assert(cam_dmabuf_should_suppress_warming_present(1u, 1u, 1000u, 1000u, CAM_WARMUP_GRACE_MS) == 1);
    assert(cam_dmabuf_should_suppress_warming_present(1u, 1u, 1357u, 1000u, CAM_WARMUP_GRACE_MS) == 1);
    assert(cam_dmabuf_should_suppress_warming_present(1u, 1u, 1599u, 1000u, CAM_WARMUP_GRACE_MS) == 1);
    assert(cam_dmabuf_should_suppress_warming_present(1u, 1u, 1600u, 1000u, CAM_WARMUP_GRACE_MS) == 0);
    /* Locked (2) and Legacy (0) frames are NEVER suppressed! */
    assert(cam_dmabuf_should_suppress_warming_present(2u, 1u, 1050u, 1000u, CAM_WARMUP_GRACE_MS) == 0);
    assert(cam_dmabuf_should_suppress_warming_present(0u, 1u, 1050u, 1000u, CAM_WARMUP_GRACE_MS) == 0);
    /* Monotonic underflow / zero grace fail closed (never suppress). */
    assert(cam_dmabuf_should_suppress_warming_present(1u, 1u, 900u, 1000u, CAM_WARMUP_GRACE_MS) == 0);
    assert(cam_dmabuf_should_suppress_warming_present(1u, 1u, 1050u, 1000u, 0u) == 0);
}

int main(void) {
    test_wire_contract();
    test_ring_starvation_guard_and_normal_cycle();
    test_six_buffer_vdic_60p_vsync_headroom();
    test_disconnect_reclaim_excludes_active_dqbuf();
    test_stream_restart_ignores_late_release();
    test_two_buffer_ring_never_starves_idmac();
    test_rgb565_800_to_720_shm_fallback_downsample();
    test_inplace_restart_and_warmup_grace();
    printf("test_cam_dmabuf_ipc: ALL TESTS PASSED\n");
    return 0;
}
