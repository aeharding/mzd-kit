/* SPDX-License-Identifier: GPL-3.0-or-later */
/*
 * Pure C11 pipeline mode detection, capture configuration, and startup fallback
 * watchdog for greenlight-v4l2-cam (#68 IPU2 VDIC 60p hardware deinterlacer).
 *
 * Kernel graph invariants (verified against Linux 7.3.7 drivers/staging/media/imx/):
 *   - VDIC 60p direct path (`ipu2_csi1:1 -> ipu2_vdic:0 -> ipu2_vdic:2 -> ipu2_ic_prp:0
 *     -> ipu2_ic_prpvf:0`): `vdic_try_fmt` always outputs `V4L2_FIELD_NONE` at 59.94p,
 *     so `ipu2_ic_prpvf:0` active sink pad reports `field == V4L2_FIELD_NONE (1)`.
 *     `ipu2_ic_prpvf:1` and `/dev/video6` MUST therefore negotiate `V4L2_FIELD_NONE`
 *     (disabling IDMAC interweave), with 6 CMA DMABUFs (`max_daemon_held = 4`) so
 *     60 Hz display VSYNC double-buffering (`displayed + retiring + pending = 3`) never
 *     drops frames or starves the 2-buffer IDMAC minimum.
 *   - Weave 30i fallback path (`ipu2_csi1:1 -> ipu2_ic_prp:0 -> ipu2_ic_prpvf:0`):
 *     `ipu2_ic_prpvf:0` active sink pad reports `V4L2_FIELD_SEQ_BT (6)` (or query
 *     unavailable), so `ipu2_ic_prpvf:1` keeps `V4L2_FIELD_SEQ_BT`, `/dev/video6`
 *     negotiates `V4L2_FIELD_INTERLACED_BT (9)` (fallback `V4L2_FIELD_INTERLACED (4)`),
 *     and 4 CMA DMABUFs (`max_daemon_held = 2`) preserve exact Drive #9a behavior.
 */
#ifndef GREENLIGHT_CAM_PIPELINE_MODE_H
#define GREENLIGHT_CAM_PIPELINE_MODE_H

#include <stdint.h>

/* Linux UAPI enum v4l2_field values (stable ABI across all kernels, host-testable on macOS). */
#define CAM_V4L2_FIELD_ANY           0u
#define CAM_V4L2_FIELD_NONE          1u
#define CAM_V4L2_FIELD_INTERLACED    4u
#define CAM_V4L2_FIELD_SEQ_TB        5u
#define CAM_V4L2_FIELD_SEQ_BT        6u
#define CAM_V4L2_FIELD_ALTERNATE     7u
#define CAM_V4L2_FIELD_INTERLACED_BT 9u

/* Linux UAPI V4L2_CID_DEINTERLACING_MODE (V4L2_CID_IMAGE_PROC_CLASS_BASE + 4) and imx-media-vdic HIGH_MOTION */
#define CAM_V4L2_CID_DEINTERLACING_MODE 0x009f0904u
#define CAM_VDIC_MOTION_HIGH            3

#define CAM_MMAP_BUFS_WEAVE_30I         4u
#define CAM_MMAP_BUFS_VDIC_60P          6u
#define CAM_POST_RESTART_DROP_WEAVE_30I 2
#define CAM_POST_RESTART_DROP_VDIC_60P  4

/* Strictly > kernel IMX_MEDIA_EOF_TIMEOUT (1000 ms) so any VDIC hardware stall triggers
 * clean automatic fallback to weave_30i well before the driver shifts into Reverse. */
#define CAM_VDIC_FIRST_FRAME_TIMEOUT_MS 2500u

typedef enum {
    CAM_PIPE_WEAVE_30I = 0,
    CAM_PIPE_VDIC_60P = 1
} CamPipelineMode;

typedef struct {
    CamPipelineMode mode;
    uint32_t prpvf_src_field;
    uint32_t capture_field_primary;
    uint32_t capture_field_fallback;
    uint32_t num_mmap_bufs;
    uint32_t nominal_fps_x10;
    int post_restart_drop_frames;
    uint32_t log_frame_interval;
    uint32_t warm_dma_log_interval;
    const char *mode_name;
} CamPipelineConfig;

/* Auto-detect VDIC 60p progressive mode from `ipu2_ic_prpvf:0` active sink pad field.
 * Fails closed to CAM_PIPE_WEAVE_30I on any query error, interlaced/sequential field,
 * or explicit GREENLIGHT_CAM_NO_VDIC=1 override. */
static inline CamPipelineMode cam_pipeline_detect_from_prpvf_sink(
    int sink_query_ok, uint32_t sink_field, int force_no_vdic)
{
    if (!force_no_vdic && sink_query_ok && sink_field == CAM_V4L2_FIELD_NONE) {
        return CAM_PIPE_VDIC_60P;
    }
    return CAM_PIPE_WEAVE_30I;
}

static inline CamPipelineConfig cam_pipeline_config_for_mode(CamPipelineMode mode) {
    CamPipelineConfig cfg;
    if (mode == CAM_PIPE_VDIC_60P) {
        cfg.mode = CAM_PIPE_VDIC_60P;
        cfg.prpvf_src_field = CAM_V4L2_FIELD_NONE;
        cfg.capture_field_primary = CAM_V4L2_FIELD_NONE;
        cfg.capture_field_fallback = CAM_V4L2_FIELD_NONE;
        cfg.num_mmap_bufs = CAM_MMAP_BUFS_VDIC_60P;
        cfg.nominal_fps_x10 = 600u;
        cfg.post_restart_drop_frames = CAM_POST_RESTART_DROP_VDIC_60P;
        cfg.log_frame_interval = 300u;     /* ~5 s @ 60 fps */
        cfg.warm_dma_log_interval = 600u;  /* ~10 s @ 60 fps */
        cfg.mode_name = "vdic_60p";
    } else {
        cfg.mode = CAM_PIPE_WEAVE_30I;
        cfg.prpvf_src_field = CAM_V4L2_FIELD_SEQ_BT;
        cfg.capture_field_primary = CAM_V4L2_FIELD_INTERLACED_BT;
        cfg.capture_field_fallback = CAM_V4L2_FIELD_INTERLACED;
        cfg.num_mmap_bufs = CAM_MMAP_BUFS_WEAVE_30I;
        cfg.nominal_fps_x10 = 300u;
        cfg.post_restart_drop_frames = CAM_POST_RESTART_DROP_WEAVE_30I;
        cfg.log_frame_interval = 150u;     /* ~5 s @ 30 fps */
        cfg.warm_dma_log_interval = 300u;  /* ~10 s @ 30 fps */
        cfg.mode_name = "weave_30i";
    }
    return cfg;
}

/* Verify that VIDIOC_S_FMT accepted the expected field layout:
 * - In VDIC 60p mode, capture node MUST report progressive V4L2_FIELD_NONE.
 * - In weave 30i mode, preserve existing behavior (any accepted interlaced/sequential field). */
static inline int cam_pipeline_capture_field_ok(CamPipelineMode mode, uint32_t negotiated_field) {
    if (mode == CAM_PIPE_VDIC_60P) {
        return (negotiated_field == CAM_V4L2_FIELD_NONE) ? 1 : 0;
    }
    return 1;
}

/* Returns 1 iff VDIC 60p has failed to deliver its very first frame within the bounded
 * startup timeout (triggering one-shot runtime fallback to weave_30i). Never fires once
 * >= 1 frame has been received or when already running in weave_30i mode. */
static inline int cam_pipeline_vdic_startup_timed_out(
    CamPipelineMode mode, uint64_t dma_frames, uint64_t streamon_ms, uint64_t now_ms)
{
    if (mode != CAM_PIPE_VDIC_60P || dma_frames > 0u) {
        return 0;
    }
    if (now_ms < streamon_ms) {
        return 0;
    }
    return ((now_ms - streamon_ms) >= (uint64_t)CAM_VDIC_FIRST_FRAME_TIMEOUT_MS) ? 1 : 0;
}

/* Returns 1 iff a fatal error before the first frame in VDIC 60p mode should re-wire
 * the media graph to weave_30i before exiting for supervisor restart. */
static inline int cam_pipeline_should_vdic_fallback_on_err(
    CamPipelineMode mode, uint64_t dma_frames)
{
    return (mode == CAM_PIPE_VDIC_60P && dma_frames == 0u) ? 1 : 0;
}

#endif /* GREENLIGHT_CAM_PIPELINE_MODE_H */
