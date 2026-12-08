// SPDX-License-Identifier: GPL-3.0-or-later
// Unit tests for CODA960 VPU SPS cold-reconfigure & compatibility policy (Issue #22 + Drive #3).

#include "prewarm_h264.h"
#include "sps_policy.h"

#include <cassert>
#include <cstdio>
#include <vector>

int main() {
    // Exact 20-byte 800x480 High Profile Level 3.1 SPS embedded in PREWARM_800X480_H264 (offset 4..24).
    const std::vector<uint8_t> prewarm_sps(
        PREWARM_800X480_H264 + 4,
        PREWARM_800X480_H264 + 24);

    // Drive #3 exact failure: iPhone 17 20-byte 800x480 High Profile SPS differing in
    // nal_ref_idc (0x67 vs 0x27), level_idc (3.2 vs 3.1), and VUI full_range/color bytes.
    std::vector<uint8_t> iphone17_20b_sps = prewarm_sps;
    iphone17_20b_sps[0] = 0x67;  // nal_ref_idc=3 (instead of 0x27 nal_ref_idc=1)
    iphone17_20b_sps[3] = 0x20;  // level_idc=32 (Level 3.2 instead of 3.1)
    iphone17_20b_sps[11] ^= 0x10; // VUI video_full_range_flag 1 -> 0
    iphone17_20b_sps[14] = 0x08;  // VUI matrix_coefficients 6 -> 1 (BT.709)

    // Same 800x480 High Profile with VUI/timing bit flip (iOS M-keyframe AVCC config).
    const std::vector<uint8_t> carplay_sps_a = {
        0x67, 0x64, 0x00, 0x20, 0xac, 0x13, 0x14, 0x50, 0x32, 0x0f,
        0x69, 0xa8, 0x08, 0x08, 0x08, 0x3c, 0x58, 0xb9, 0x60
    };
    std::vector<uint8_t> carplay_sps_vui_flip = carplay_sps_a;
    carplay_sps_vui_flip[11] ^= 0x10;

    // Compatible Baseline 800x480 (profile_idc=66 <= 100, max_ref=2 <= 4, progressive 4:2:0).
    const std::vector<uint8_t> baseline_800x480 = {
        0x67, 0x42, 0xc0, 0x1f, 0x95, 0xb0, 0x32, 0x0f, 0x64
    };

    // Incompatible geometry: 1280x720 High Profile -> MUST cold-reconfigure!
    const std::vector<uint8_t> high_1280x720 = {
        0x67, 0x64, 0x00, 0x1f, 0xac, 0x13, 0x14, 0x50, 0x14, 0x01,
        0x6e, 0x9b, 0x80, 0x80, 0x83, 0x03, 0xc5, 0x8b, 0x96
    };

    // Incompatible DPB depth: 800x480 High Profile requiring max_ref=6 (> prewarm's 4) -> MUST cold-reconfigure!
    const std::vector<uint8_t> high_800x480_ref6 = {
        0x67, 0x64, 0x00, 0x1f, 0xac, 0x13, 0x14, 0x70, 0x32, 0x0f,
        0x69, 0xb8, 0x08, 0x08, 0x30, 0x3c, 0x58, 0xb9, 0xe0
    };

    // Incompatible crop rect: 800x472 cropped -> MUST cold-reconfigure!
    const std::vector<uint8_t> high_800x472_cropped = {
        0x67, 0x64, 0x00, 0x1f, 0xac, 0x13, 0x14, 0x50, 0x32, 0x0f,
        0x7e, 0x59, 0xb8, 0x08, 0x08, 0x30, 0x3c, 0x58, 0xb9, 0x60
    };

    // Incompatible interlaced stream: frame_mbs_only=0 -> MUST cold-reconfigure!
    const std::vector<uint8_t> high_800x480_interlaced = {
        0x67, 0x64, 0x00, 0x1f, 0xac, 0x13, 0x14, 0x50, 0x32, 0x1e, 0x48
    };

    // Truncated / malformed SPS -> fail-closed cold-reconfigure when replacing synthetic!
    const std::vector<uint8_t> corrupt_sps = {0x67, 0x64, 0x00};
    const std::vector<uint8_t> empty_sps;

    // 0. Verify H.264 SPS parser decodes PREWARM_800X480_H264 accurately.
    H264SpsSummary parsed{};
    assert(parse_h264_sps(prewarm_sps.data(), prewarm_sps.size(), parsed));
    assert(parsed.profile_idc == 100);
    assert(parsed.coded_width == 800 && parsed.coded_height == 480);
    assert(parsed.crop_left == 0 && parsed.crop_right == 0 && parsed.crop_top == 0 && parsed.crop_bottom == 0);
    assert(parsed.chroma_format_idc == 1 && parsed.bit_depth_luma == 8 && parsed.bit_depth_chroma == 8);
    assert(parsed.frame_mbs_only);
    assert(parsed.max_num_ref_frames == 4);
    assert(parsed.effective_dpb_frames == 4);

    // 1. Not streaming -> never cold-reconfigure.
    assert(!should_cold_reconfigure_vpu(false, true, true, iphone17_20b_sps, prewarm_sps));
    assert(!should_cold_reconfigure_vpu(false, false, true, high_1280x720, prewarm_sps));

    // 2. Drive #3 regression: compatible 800x480 iPhone 17 / Baseline SPS replacing synthetic
    //    pre-warm SPS MUST stay on the warm prewarmed=1 fast path (zero 78 ms teardown!).
    assert(sps_is_coda_compatible(iphone17_20b_sps, prewarm_sps));
    assert(sps_is_coda_compatible(carplay_sps_a, prewarm_sps));
    assert(sps_is_coda_compatible(baseline_800x480, prewarm_sps));
    assert(!should_cold_reconfigure_vpu(true, false, true, iphone17_20b_sps, prewarm_sps));
    assert(!should_cold_reconfigure_vpu(true, false, true, carplay_sps_a, prewarm_sps));
    assert(!should_cold_reconfigure_vpu(true, false, true, baseline_800x480, prewarm_sps));

    // 3. Synthetic pre-warm SPS matching incoming SPS or absent -> zero-reconfig warm fast path.
    assert(!should_cold_reconfigure_vpu(true, false, true, prewarm_sps, prewarm_sps));
    assert(!should_cold_reconfigure_vpu(true, false, true, empty_sps, prewarm_sps));

    // 4. Genuine CODA960 incompatibility replacing synthetic pre-warm -> MUST cold-reconfigure!
    assert(!sps_is_coda_compatible(high_1280x720, prewarm_sps));
    assert(!sps_is_coda_compatible(high_800x480_ref6, prewarm_sps));
    assert(!sps_is_coda_compatible(high_800x472_cropped, prewarm_sps));
    assert(!sps_is_coda_compatible(high_800x480_interlaced, prewarm_sps));
    assert(!sps_is_coda_compatible(corrupt_sps, prewarm_sps));
    assert(should_cold_reconfigure_vpu(true, false, true, high_1280x720, prewarm_sps));
    assert(should_cold_reconfigure_vpu(true, false, true, high_800x480_ref6, prewarm_sps));
    assert(should_cold_reconfigure_vpu(true, false, true, high_800x472_cropped, prewarm_sps));
    assert(should_cold_reconfigure_vpu(true, false, true, high_800x480_interlaced, prewarm_sps));
    assert(should_cold_reconfigure_vpu(true, false, true, corrupt_sps, prewarm_sps));

    // 5. Issue #22 regression: live real stream receiving same-geometry VUI/timing bit flip
    //    MUST NOT cold-reconfigure (prevents 52ms teardown + VideoEvent::Stopped bounce!).
    assert(!should_cold_reconfigure_vpu(true, false, false, carplay_sps_vui_flip, carplay_sps_a));
    assert(!should_cold_reconfigure_vpu(true, false, false, carplay_sps_a, carplay_sps_a));
    assert(!should_cold_reconfigure_vpu(true, false, false, empty_sps, carplay_sps_a));

    // 6. Genuine geometry/profile change signaled via V4L2_EVENT_SOURCE_CHANGE or decode errors
    //    (needs_reconfigure == true) -> ALWAYS cold-reconfigure while streaming.
    assert(should_cold_reconfigure_vpu(true, true, false, carplay_sps_vui_flip, carplay_sps_a));
    assert(should_cold_reconfigure_vpu(true, true, false, carplay_sps_a, carplay_sps_a));
    assert(should_cold_reconfigure_vpu(true, true, false, empty_sps, carplay_sps_a));

    std::printf("test_sps_policy: ALL PASS\n");
    return 0;
}
