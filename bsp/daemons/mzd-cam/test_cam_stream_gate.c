/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Host C11 unit tests for cam_stream_gate.h (Reverse-gated V4L2 DMA + state.shm seqlock). */
#include <assert.h>
#include <stdio.h>
#include <string.h>

#include "cam_stream_gate.h"

static void test_idle_boot_zero_dma_and_instant_reverse_wake(void) {
    CamStreamGate g;
    cam_stream_gate_init(&g, CAM_STREAM_COOLDOWN_MS, 0);

    assert(g.phase == CAM_GATE_IDLE);
    assert(cam_stream_gate_is_streaming(&g) == 0);
    assert(cam_stream_gate_poll_timeout_ms(&g, 100u) == CAM_IDLE_POLL_MS);

    /* Forward driving stays strictly IDLE (0 STREAMONs, 0 MB/s DMA) */
    assert(cam_stream_gate_step(&g, 0, 100u) == CAM_GATE_ACT_NONE);
    assert(cam_stream_gate_step(&g, 0, 60000u) == CAM_GATE_ACT_NONE);
    assert(g.phase == CAM_GATE_IDLE);
    assert(g.streamon_count == 0u);

    /* Reverse engages -> requests immediate STREAMON */
    assert(cam_stream_gate_step(&g, 1, 60020u) == CAM_GATE_ACT_STREAMON);
    /* Before commit (e.g. if ioctl failed), gate remains IDLE and retries cleanly */
    assert(g.phase == CAM_GATE_IDLE);
    cam_stream_gate_commit_streamon(&g);
    assert(g.phase == CAM_GATE_STREAMING);
    assert(cam_stream_gate_is_streaming(&g) == 1);
    assert(g.streamon_count == 1u);
    assert(cam_stream_gate_poll_timeout_ms(&g, 60020u) == CAM_ACTIVE_POLL_MS);

    /* Staying in Reverse emits NONE */
    assert(cam_stream_gate_step(&g, 1, 65000u) == CAM_GATE_ACT_NONE);
    assert(g.phase == CAM_GATE_STREAMING);
}

static void test_cooldown_rapid_rdr_and_repeated_cycles(void) {
    CamStreamGate g;
    cam_stream_gate_init(&g, 3000u, 0);

    /* Cycle 1: Reverse ON -> OFF -> re-engage at +2999 ms (inside cooldown: 0 STREAMOFF!) */
    assert(cam_stream_gate_step(&g, 1, 1000u) == CAM_GATE_ACT_STREAMON);
    cam_stream_gate_commit_streamon(&g);

    assert(cam_stream_gate_step(&g, 0, 5000u) == CAM_GATE_ACT_NONE);
    assert(g.phase == CAM_GATE_COOLDOWN);
    assert(cam_stream_gate_is_streaming(&g) == 1);
    assert(cam_stream_gate_poll_timeout_ms(&g, 5000u) == CAM_ACTIVE_POLL_MS);
    assert(cam_stream_gate_poll_timeout_ms(&g, 7950u) == 50);

    /* Still warm at +2999 ms */
    assert(cam_stream_gate_step(&g, 0, 7999u) == CAM_GATE_ACT_NONE);
    assert(g.phase == CAM_GATE_COOLDOWN);
    assert(cam_stream_gate_poll_timeout_ms(&g, 7999u) == 1);

    /* Rapid R -> D -> R re-entry at +2999 ms cancels cooldown with ZERO STREAMOFF! */
    assert(cam_stream_gate_step(&g, 1, 7999u) == CAM_GATE_ACT_NONE);
    assert(g.phase == CAM_GATE_STREAMING);
    assert(g.streamon_count == 1u);
    assert(g.streamoff_count == 0u);

    /* Reverse clears again at 10000 ms -> expires at 13000 ms -> STREAMOFF */
    assert(cam_stream_gate_step(&g, 0, 10000u) == CAM_GATE_ACT_NONE);
    assert(g.phase == CAM_GATE_COOLDOWN);
    assert(cam_stream_gate_step(&g, 0, 12999u) == CAM_GATE_ACT_NONE);
    assert(cam_stream_gate_step(&g, 0, 13000u) == CAM_GATE_ACT_STREAMOFF);
    cam_stream_gate_commit_streamoff(&g);
    assert(g.phase == CAM_GATE_IDLE);
    assert(cam_stream_gate_is_streaming(&g) == 0);
    assert(g.streamoff_count == 1u);

    /* Cycle 2..5: repeated clean R <-> D cycles across a road trip */
    uint64_t t = 20000u;
    for (uint32_t cycle = 2u; cycle <= 5u; cycle++) {
        assert(cam_stream_gate_step(&g, 1, t) == CAM_GATE_ACT_STREAMON);
        cam_stream_gate_commit_streamon(&g);
        assert(g.streamon_count == cycle);

        t += 4000u;
        assert(cam_stream_gate_step(&g, 0, t) == CAM_GATE_ACT_NONE);
        assert(g.phase == CAM_GATE_COOLDOWN);

        t += 3000u;
        assert(cam_stream_gate_step(&g, 0, t) == CAM_GATE_ACT_STREAMOFF);
        cam_stream_gate_commit_streamoff(&g);
        assert(g.phase == CAM_GATE_IDLE);
        assert(g.streamoff_count == cycle);
        t += 5000u;
    }
}

static void test_always_on_diagnostic_override(void) {
    CamStreamGate g;
    cam_stream_gate_init(&g, 3000u, 1);

    assert(cam_stream_gate_step(&g, 0, 0u) == CAM_GATE_ACT_STREAMON);
    cam_stream_gate_commit_streamon(&g);
    assert(g.phase == CAM_GATE_STREAMING);

    /* Never enters cooldown or STREAMOFF when always_on == 1 */
    assert(cam_stream_gate_step(&g, 0, 1000u) == CAM_GATE_ACT_NONE);
    assert(cam_stream_gate_step(&g, 0, 60000u) == CAM_GATE_ACT_NONE);
    assert(g.phase == CAM_GATE_STREAMING);
    assert(g.streamoff_count == 0u);
}

static void test_state_shm_seqlock_and_demand_fusion(void) {
    CamStateShmPrefix snap;
    memset(&snap, 0, sizeof(snap));
    snap.magic_le = CAM_STATE_SHM_MAGIC_LE;
    snap.version = CAM_STATE_SHM_VERSION;
    snap.size_bytes = CAM_STATE_SHM_SIZE;
    snap.seq = 4u; /* even = stable */
    snap.flags = 0u;

    assert(cam_state_shm_read_reverse(&snap, CAM_STATE_SHM_SIZE) == 0);
    assert(cam_fuse_reverse_demand(0u, 0) == 0);

    /* Reverse bit set in state.shm triggers demand even before camera.shm.demand updates */
    snap.seq = 6u;
    snap.flags = CAM_STATE_FLAG_REVERSE_ACTIVE;
    assert(cam_state_shm_read_reverse(&snap, CAM_STATE_SHM_SIZE) == 1);
    assert(cam_fuse_reverse_demand(0u, 1) == 1);

    /* Camera SHM demand also triggers even if state.shm is absent */
    assert(cam_state_shm_read_reverse(NULL, 0u) == 0);
    assert(cam_fuse_reverse_demand(1u, 0) == 1);

    /* Odd seqlock (writer active) fails closed to 0 */
    snap.seq = 7u;
    assert(cam_state_shm_read_reverse(&snap, CAM_STATE_SHM_SIZE) == 0);

    /* Corrupt magic / version / truncated mapping fail closed to 0 */
    snap.seq = 8u;
    assert(cam_state_shm_read_reverse(&snap, 32u) == 0);
    snap.magic_le = 0x12345678u;
    assert(cam_state_shm_read_reverse(&snap, CAM_STATE_SHM_SIZE) == 0);
    snap.magic_le = CAM_STATE_SHM_MAGIC_LE;
    snap.version = 2u;
    assert(cam_state_shm_read_reverse(&snap, CAM_STATE_SHM_SIZE) == 0);
}

int main(void) {
    test_idle_boot_zero_dma_and_instant_reverse_wake();
    test_cooldown_rapid_rdr_and_repeated_cycles();
    test_always_on_diagnostic_override();
    test_state_shm_seqlock_and_demand_fusion();
    printf("test_cam_stream_gate: ALL PASS\n");
    return 0;
}
