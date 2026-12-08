/* SPDX-License-Identifier: GPL-3.0-or-later */
#pragma once

#include <cstddef>
#include <cstdint>
#include <vector>

struct H264SpsSummary {
    uint8_t profile_idc = 0;
    uint8_t level_idc = 0;
    uint32_t chroma_format_idc = 1;
    uint32_t bit_depth_luma = 8;
    uint32_t bit_depth_chroma = 8;
    uint32_t coded_width = 0;
    uint32_t coded_height = 0;
    uint32_t crop_left = 0;
    uint32_t crop_right = 0;
    uint32_t crop_top = 0;
    uint32_t crop_bottom = 0;
    bool frame_mbs_only = false;
    uint32_t max_num_ref_frames = 0;
    uint32_t effective_dpb_frames = 0;
};

namespace detail {

struct H264BitReader {
    const uint8_t* data;
    size_t bits_total;
    size_t bit_pos = 0;

    bool read_bits(size_t n, uint32_t& out) {
        if (n > 32 || bit_pos + n > bits_total) return false;
        uint32_t val = 0;
        for (size_t i = 0; i < n; ++i) {
            size_t idx = bit_pos + i;
            uint32_t bit = (data[idx >> 3] >> (7u - (idx & 7u))) & 1u;
            val = (val << 1) | bit;
        }
        bit_pos += n;
        out = val;
        return true;
    }

    bool skip_bits(size_t n) {
        if (bit_pos + n > bits_total) return false;
        bit_pos += n;
        return true;
    }

    bool read_ue(uint32_t& out) {
        size_t zeros = 0;
        uint32_t bit = 0;
        while (true) {
            if (!read_bits(1, bit)) return false;
            if (bit == 1) break;
            ++zeros;
            if (zeros > 24) return false;
        }
        if (zeros == 0) {
            out = 0;
            return true;
        }
        uint32_t suffix = 0;
        if (!read_bits(zeros, suffix)) return false;
        out = ((1u << zeros) - 1u) + suffix;
        return true;
    }

    bool read_se(int32_t& out) {
        uint32_t u = 0;
        if (!read_ue(u)) return false;
        if (u & 1u) {
            out = static_cast<int32_t>((u + 1u) >> 1);
        } else {
            out = -static_cast<int32_t>(u >> 1);
        }
        return true;
    }

    bool skip_scaling_list(size_t size) {
        int32_t last_scale = 8;
        int32_t next_scale = 8;
        for (size_t j = 0; j < size; ++j) {
            if (next_scale != 0) {
                int32_t delta = 0;
                if (!read_se(delta)) return false;
                next_scale = (last_scale + delta + 256) % 256;
            }
            last_scale = (next_scale == 0) ? last_scale : next_scale;
        }
        return true;
    }

    bool skip_hrd_params() {
        uint32_t cpb_cnt_minus1 = 0;
        if (!read_ue(cpb_cnt_minus1) || cpb_cnt_minus1 > 31) return false;
        if (!skip_bits(8)) return false; // bit_rate_scale(4) + cpb_size_scale(4)
        for (uint32_t i = 0; i <= cpb_cnt_minus1; ++i) {
            uint32_t dummy = 0;
            if (!read_ue(dummy) || !read_ue(dummy) || !skip_bits(1)) return false;
        }
        // initial_cpb_removal_delay_length_minus1(5) + cpb_removal_delay_length_minus1(5) +
        // dpb_output_delay_length_minus1(5) + time_offset_length(5)
        return skip_bits(20);
    }
};

inline bool is_high_profile_idc(uint8_t p) {
    return p == 100 || p == 110 || p == 122 || p == 244 || p == 44 ||
           p == 83 || p == 86 || p == 118 || p == 128 || p == 138 ||
           p == 139 || p == 134 || p == 135;
}

inline bool is_supported_coda_profile(uint8_t p) {
    return p == 66 || p == 77 || p == 88 || p == 100;
}

} // namespace detail

// Pure, zero-allocation ITU-T H.264 §7.3.2.1.1 SPS RBSP parser.
// Accepts raw SPS NAL payload starting at the NAL header byte (0x27 / 0x67, type == 7).
// Fails closed (returns false) on any truncation, overflow, or invalid syntax.
inline bool parse_h264_sps(const uint8_t* nal, size_t len, H264SpsSummary& out) {
    out = H264SpsSummary{};
    if (!nal || len < 4 || len > 256 || (nal[0] & 0x1Fu) != 7u) {
        return false;
    }

    // Strip Annex-B emulation-prevention bytes (0x00 0x00 0x03 -> 0x00 0x00) into stack RBSP.
    uint8_t rbsp[256];
    size_t rbsp_len = 0;
    size_t i = 1;
    while (i < len) {
        if (i + 2 < len && nal[i] == 0x00 && nal[i + 1] == 0x00 && nal[i + 2] == 0x03) {
            if (rbsp_len + 2 > sizeof(rbsp)) return false;
            rbsp[rbsp_len++] = 0x00;
            rbsp[rbsp_len++] = 0x00;
            i += 3;
        } else {
            if (rbsp_len + 1 > sizeof(rbsp)) return false;
            rbsp[rbsp_len++] = nal[i++];
        }
    }
    if (rbsp_len < 3) return false;

    detail::H264BitReader br{rbsp, rbsp_len * 8u, 0};
    uint32_t profile_idc = 0, constraints = 0, level_idc = 0, sps_id = 0;
    if (!br.read_bits(8, profile_idc) ||
        !br.read_bits(8, constraints) ||
        !br.read_bits(8, level_idc) ||
        !br.read_ue(sps_id)) {
        return false;
    }
    (void)constraints;
    (void)sps_id;
    out.profile_idc = static_cast<uint8_t>(profile_idc);
    out.level_idc = static_cast<uint8_t>(level_idc);

    if (detail::is_high_profile_idc(out.profile_idc)) {
        uint32_t chroma = 0, bd_luma = 0, bd_chroma = 0, qpprime = 0, scaling_present = 0;
        if (!br.read_ue(chroma) || chroma > 3) return false;
        out.chroma_format_idc = chroma;
        if (chroma == 3 && !br.skip_bits(1)) return false; // separate_colour_plane_flag
        if (!br.read_ue(bd_luma) || bd_luma > 6) return false;
        if (!br.read_ue(bd_chroma) || bd_chroma > 6) return false;
        out.bit_depth_luma = bd_luma + 8u;
        out.bit_depth_chroma = bd_chroma + 8u;
        if (!br.read_bits(1, qpprime) || !br.read_bits(1, scaling_present)) return false;
        (void)qpprime;
        if (scaling_present) {
            size_t count = (chroma != 3) ? 8u : 12u;
            for (size_t k = 0; k < count; ++k) {
                uint32_t list_present = 0;
                if (!br.read_bits(1, list_present)) return false;
                if (list_present && !br.skip_scaling_list(k < 6 ? 16u : 64u)) return false;
            }
        }
    }

    uint32_t log2_max_fn_m4 = 0, poc_type = 0;
    if (!br.read_ue(log2_max_fn_m4) || log2_max_fn_m4 > 12) return false;
    if (!br.read_ue(poc_type) || poc_type > 2) return false;
    if (poc_type == 0) {
        uint32_t log2_max_poc_m4 = 0;
        if (!br.read_ue(log2_max_poc_m4) || log2_max_poc_m4 > 12) return false;
    } else if (poc_type == 1) {
        int32_t dummy_se = 0;
        uint32_t cycle = 0;
        if (!br.skip_bits(1) || !br.read_se(dummy_se) || !br.read_se(dummy_se)) return false;
        if (!br.read_ue(cycle) || cycle > 255) return false;
        for (uint32_t k = 0; k < cycle; ++k) {
            if (!br.read_se(dummy_se)) return false;
        }
    }

    uint32_t max_ref = 0, gaps = 0, w_mbs_m1 = 0, h_map_m1 = 0, frame_mbs_only = 0;
    if (!br.read_ue(max_ref) || max_ref > 16) return false;
    if (!br.read_bits(1, gaps)) return false;
    (void)gaps;
    if (!br.read_ue(w_mbs_m1) || w_mbs_m1 > 511) return false;
    if (!br.read_ue(h_map_m1) || h_map_m1 > 511) return false;
    if (!br.read_bits(1, frame_mbs_only)) return false;
    if (!frame_mbs_only && !br.skip_bits(1)) return false; // mb_adaptive_frame_field_flag
    if (!br.skip_bits(1)) return false;                    // direct_8x8_inference_flag

    out.max_num_ref_frames = max_ref;
    out.effective_dpb_frames = max_ref;
    out.frame_mbs_only = (frame_mbs_only != 0);
    out.coded_width = (w_mbs_m1 + 1u) * 16u;
    out.coded_height = (2u - frame_mbs_only) * (h_map_m1 + 1u) * 16u;

    uint32_t cropping = 0;
    if (!br.read_bits(1, cropping)) return false;
    if (cropping) {
        if (!br.read_ue(out.crop_left) || !br.read_ue(out.crop_right) ||
            !br.read_ue(out.crop_top) || !br.read_ue(out.crop_bottom)) {
            return false;
        }
    }

    uint32_t vui_present = 0;
    if (!br.read_bits(1, vui_present)) return false;
    if (vui_present) {
        uint32_t flag = 0;
        if (!br.read_bits(1, flag)) return false; // aspect_ratio_info_present_flag
        if (flag) {
            uint32_t ar_idc = 0;
            if (!br.read_bits(8, ar_idc)) return false;
            if (ar_idc == 255 && !br.skip_bits(32)) return false;
        }
        if (!br.read_bits(1, flag)) return false; // overscan_info_present_flag
        if (flag && !br.skip_bits(1)) return false;
        if (!br.read_bits(1, flag)) return false; // video_signal_type_present_flag
        if (flag) {
            uint32_t colour_desc = 0;
            if (!br.skip_bits(4) || !br.read_bits(1, colour_desc)) return false;
            if (colour_desc && !br.skip_bits(24)) return false;
        }
        if (!br.read_bits(1, flag)) return false; // chroma_loc_info_present_flag
        if (flag) {
            uint32_t dummy = 0;
            if (!br.read_ue(dummy) || !br.read_ue(dummy)) return false;
        }
        if (!br.read_bits(1, flag)) return false; // timing_info_present_flag
        if (flag && !br.skip_bits(65)) return false; // 32 + 32 + 1
        uint32_t nal_hrd = 0, vcl_hrd = 0;
        if (!br.read_bits(1, nal_hrd)) return false;
        if (nal_hrd && !br.skip_hrd_params()) return false;
        if (!br.read_bits(1, vcl_hrd)) return false;
        if (vcl_hrd && !br.skip_hrd_params()) return false;
        if ((nal_hrd || vcl_hrd) && !br.skip_bits(1)) return false; // low_delay_hrd_flag
        if (!br.skip_bits(1)) return false;                         // pic_struct_present_flag
        uint32_t bsr = 0;
        if (!br.read_bits(1, bsr)) return false; // bitstream_restriction_flag
        if (bsr) {
            uint32_t dummy = 0, max_reorder = 0, max_dec_fb = 0;
            if (!br.skip_bits(1) || !br.read_ue(dummy) || !br.read_ue(dummy) ||
                !br.read_ue(dummy) || !br.read_ue(dummy) ||
                !br.read_ue(max_reorder) || !br.read_ue(max_dec_fb)) {
                return false;
            }
            (void)max_reorder;
            if (max_dec_fb > out.effective_dpb_frames) {
                out.effective_dpb_frames = max_dec_fb;
            }
        }
    }

    return out.coded_width > 0 && out.coded_height > 0;
}

// Verify whether an incoming real H.264 SPS is CODA960 SEQ_INIT buffer-compatible with the
// currently active (synthetic pre-warm) SPS: exact coded & cropped geometry, progressive 8-bit
// 4:2:0, compatible H.264 profile (<= active), and DPB reference count fitting inside active DPB.
inline bool sps_is_coda_compatible(
    const std::vector<uint8_t>& incoming_sps,
    const std::vector<uint8_t>& active_sps)
{
    if (incoming_sps.empty() || active_sps.empty()) return false;
    if (incoming_sps == active_sps) return true;

    H264SpsSummary inc{};
    H264SpsSummary act{};
    if (!parse_h264_sps(incoming_sps.data(), incoming_sps.size(), inc) ||
        !parse_h264_sps(active_sps.data(), active_sps.size(), act)) {
        return false;
    }

    if (inc.coded_width != act.coded_width || inc.coded_height != act.coded_height) return false;
    if (inc.crop_left != act.crop_left || inc.crop_right != act.crop_right ||
        inc.crop_top != act.crop_top || inc.crop_bottom != act.crop_bottom) return false;
    if (inc.chroma_format_idc != 1 || act.chroma_format_idc != 1) return false;
    if (inc.bit_depth_luma != 8 || inc.bit_depth_chroma != 8 ||
        act.bit_depth_luma != 8 || act.bit_depth_chroma != 8) return false;
    if (!inc.frame_mbs_only || !act.frame_mbs_only) return false;
    if (!detail::is_supported_coda_profile(inc.profile_idc) ||
        !detail::is_supported_coda_profile(act.profile_idc) ||
        inc.profile_idc > act.profile_idc) return false;
    if (inc.effective_dpb_frames > act.effective_dpb_frames) return false;

    return true;
}

// Decide whether CODA960 must perform a cold V4L2 teardown/re-init before submitting a VCL frame.
//
// Rules (GitHub Issue #22 + Drive #3 VPU pre-warm):
//   1. Never cold-reconfigure if OUTPUT streaming has not started yet.
//   2. Always cold-reconfigure when `needs_reconfigure` is set (kernel `V4L2_EVENT_SOURCE_CHANGE`
//      or consecutive CODA960 `V4L2_BUF_FLAG_ERROR` decode failures).
//   3. When replacing the synthetic boot pre-warm SPS (`active_sps_is_synthetic == true`), stay
//      on the warm `prewarmed=1` CODA960 fast path whenever `incoming_sps` is CODA960-compatible
//      (same 800x480 geometry/crop, progressive 8-bit 4:2:0, compatible profile & DPB <= active)
//      — different iPhone models vary in nal_ref_idc, level_idc, or VUI color/range bytes without
//      requiring a 78 ms teardown. Cold-reconfigure only on genuine incompatibility or parse fail.
//   4. Once a real stream is live (`active_sps_is_synthetic == false`), same-geometry in-band VUI
//      updates pass straight through without emitting `VideoEvent::Stopped` (Issue #22).
inline bool should_cold_reconfigure_vpu(
    bool out_streaming,
    bool needs_reconfigure,
    bool active_sps_is_synthetic,
    const std::vector<uint8_t>& incoming_sps,
    const std::vector<uint8_t>& active_sps)
{
    if (!out_streaming) return false;
    if (needs_reconfigure) return true;
    if (active_sps_is_synthetic && !incoming_sps.empty() && !active_sps.empty()) {
        return !sps_is_coda_compatible(incoming_sps, active_sps);
    }
    return false;
}
