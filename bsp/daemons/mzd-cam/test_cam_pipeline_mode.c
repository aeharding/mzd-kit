/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Host unit tests for #68 IPU2 VDIC 60p vs weave 30i pipeline mode detection & fallback watchdog. */
#include <assert.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

#include "cam_dmabuf_ipc.h"
#include "cam_pipeline_mode.h"

static void test_detect_from_prpvf_sink_field(void) {
    /* Linux UAPI V4L2_CID_DEINTERLACING_MODE = V4L2_CID_IMAGE_PROC_CLASS_BASE (0x009f0900) + 4 */
    assert(CAM_V4L2_CID_DEINTERLACING_MODE == 0x009f0904u);
    assert(CAM_VDIC_MOTION_HIGH == 3);

    /* VDIC 60p active: ipu2_ic_prpvf:0 reports progressive V4L2_FIELD_NONE (1) */
    assert(cam_pipeline_detect_from_prpvf_sink(/*ok=*/1, CAM_V4L2_FIELD_NONE, /*no_vdic=*/0)
           == CAM_PIPE_VDIC_60P);

    /* Explicit A/B override (GREENLIGHT_CAM_NO_VDIC=1) forces weave 30i */
    assert(cam_pipeline_detect_from_prpvf_sink(/*ok=*/1, CAM_V4L2_FIELD_NONE, /*no_vdic=*/1)
           == CAM_PIPE_WEAVE_30I);

    /* Query failed -> fail closed to proven weave 30i */
    assert(cam_pipeline_detect_from_prpvf_sink(/*ok=*/0, CAM_V4L2_FIELD_NONE, /*no_vdic=*/0)
           == CAM_PIPE_WEAVE_30I);

    /* Interlaced/sequential sink fields -> weave 30i */
    assert(cam_pipeline_detect_from_prpvf_sink(/*ok=*/1, CAM_V4L2_FIELD_SEQ_BT, 0)
           == CAM_PIPE_WEAVE_30I);
    assert(cam_pipeline_detect_from_prpvf_sink(/*ok=*/1, CAM_V4L2_FIELD_SEQ_TB, 0)
           == CAM_PIPE_WEAVE_30I);
    assert(cam_pipeline_detect_from_prpvf_sink(/*ok=*/1, CAM_V4L2_FIELD_INTERLACED_BT, 0)
           == CAM_PIPE_WEAVE_30I);
    assert(cam_pipeline_detect_from_prpvf_sink(/*ok=*/1, CAM_V4L2_FIELD_ALTERNATE, 0)
           == CAM_PIPE_WEAVE_30I);
    assert(cam_pipeline_detect_from_prpvf_sink(/*ok=*/1, CAM_V4L2_FIELD_ANY, 0)
           == CAM_PIPE_WEAVE_30I);
}

static void test_mode_configs_and_60p_ring_headroom(void) {
    CamPipelineConfig vdic = cam_pipeline_config_for_mode(CAM_PIPE_VDIC_60P);
    assert(vdic.mode == CAM_PIPE_VDIC_60P);
    assert(vdic.prpvf_src_field == CAM_V4L2_FIELD_NONE);
    assert(vdic.capture_field_primary == CAM_V4L2_FIELD_NONE);
    assert(vdic.capture_field_fallback == CAM_V4L2_FIELD_NONE);
    assert(vdic.num_mmap_bufs == 6u);
    assert(vdic.num_mmap_bufs <= CAM_DMABUF_MAX_BUFS);
    assert(vdic.nominal_fps_x10 == 600u);
    assert(vdic.post_restart_drop_frames == 4);
    assert(vdic.log_frame_interval == 300u);
    assert(vdic.warm_dma_log_interval == 600u);
    assert(strcmp(vdic.mode_name, "vdic_60p") == 0);

    /* Verify 6-buffer ring gives >= 3 daemon-held slots (displayed + retiring + pending)
     * while preserving >= 2 queued buffers in IPU2 IDMAC at locked 60 Hz VSYNC! */
    CamDmabufRingState ring6;
    cam_dmabuf_ring_init(&ring6, vdic.num_mmap_bufs);
    assert(ring6.max_daemon_held >= 3u);
    assert(ring6.nbufs - ring6.max_daemon_held == CAM_DMABUF_MIN_V4L2_QUEUED);

    CamPipelineConfig weave = cam_pipeline_config_for_mode(CAM_PIPE_WEAVE_30I);
    assert(weave.mode == CAM_PIPE_WEAVE_30I);
    assert(weave.prpvf_src_field == CAM_V4L2_FIELD_SEQ_BT);
    assert(weave.capture_field_primary == CAM_V4L2_FIELD_INTERLACED_BT);
    assert(weave.capture_field_fallback == CAM_V4L2_FIELD_INTERLACED);
    assert(weave.num_mmap_bufs == 4u);
    assert(weave.nominal_fps_x10 == 300u);
    assert(weave.post_restart_drop_frames == 2);
    assert(weave.log_frame_interval == 150u);
    assert(weave.warm_dma_log_interval == 300u);
    assert(strcmp(weave.mode_name, "weave_30i") == 0);
}

static void test_capture_field_validation(void) {
    /* VDIC 60p requires negotiated progressive field == V4L2_FIELD_NONE */
    assert(cam_pipeline_capture_field_ok(CAM_PIPE_VDIC_60P, CAM_V4L2_FIELD_NONE) == 1);
    assert(cam_pipeline_capture_field_ok(CAM_PIPE_VDIC_60P, CAM_V4L2_FIELD_INTERLACED_BT) == 0);
    assert(cam_pipeline_capture_field_ok(CAM_PIPE_VDIC_60P, CAM_V4L2_FIELD_SEQ_BT) == 0);

    /* Weave 30i accepts existing interlaced/sequential layouts */
    assert(cam_pipeline_capture_field_ok(CAM_PIPE_WEAVE_30I, CAM_V4L2_FIELD_INTERLACED_BT) == 1);
    assert(cam_pipeline_capture_field_ok(CAM_PIPE_WEAVE_30I, CAM_V4L2_FIELD_INTERLACED) == 1);
    assert(cam_pipeline_capture_field_ok(CAM_PIPE_WEAVE_30I, CAM_V4L2_FIELD_SEQ_BT) == 1);
}

static void test_vdic_startup_fallback_watchdog(void) {
    /* Before 2500 ms with 0 frames -> wait */
    assert(cam_pipeline_vdic_startup_timed_out(CAM_PIPE_VDIC_60P, 0u, 1000u, 1000u) == 0);
    assert(cam_pipeline_vdic_startup_timed_out(CAM_PIPE_VDIC_60P, 0u, 1000u, 3499u) == 0);

    /* At >= 2500 ms with 0 frames -> trigger fail-safe weave fallback! */
    assert(cam_pipeline_vdic_startup_timed_out(CAM_PIPE_VDIC_60P, 0u, 1000u, 3500u) == 1);
    assert(cam_pipeline_vdic_startup_timed_out(CAM_PIPE_VDIC_60P, 0u, 1000u, 9000u) == 1);

    /* Clock monotonicity safety (now < streamon) -> never spuriously trips */
    assert(cam_pipeline_vdic_startup_timed_out(CAM_PIPE_VDIC_60P, 0u, 5000u, 4000u) == 0);

    /* Once >= 1 frame has been received -> NEVER spuriously falls back */
    assert(cam_pipeline_vdic_startup_timed_out(CAM_PIPE_VDIC_60P, 1u, 1000u, 90000u) == 0);

    /* Already in weave 30i -> never triggers VDIC fallback */
    assert(cam_pipeline_vdic_startup_timed_out(CAM_PIPE_WEAVE_30I, 0u, 1000u, 90000u) == 0);

    /* Error fallback predicate: strictly VDIC + 0 frames */
    assert(cam_pipeline_should_vdic_fallback_on_err(CAM_PIPE_VDIC_60P, 0u) == 1);
    assert(cam_pipeline_should_vdic_fallback_on_err(CAM_PIPE_VDIC_60P, 1u) == 0);
    assert(cam_pipeline_should_vdic_fallback_on_err(CAM_PIPE_WEAVE_30I, 0u) == 0);
}

int main(void) {
    test_detect_from_prpvf_sink_field();
    test_mode_configs_and_60p_ring_headroom();
    test_capture_field_validation();
    test_vdic_startup_fallback_watchdog();
    printf("test_cam_pipeline_mode: ALL TESTS PASSED\n");
    return 0;
}
