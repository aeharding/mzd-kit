// SPDX-License-Identifier: GPL-3.0-or-later
//! Automated C11 <-> Rust golden wire-vector parity test against `sdk/include/mzd.h`.
//!
//! Compiles a strict C11 harness (`cc -std=c11 -Wall -Wextra -Werror -Wpedantic`) — plus a
//! C++17 header check when a C++ compiler is available — against `sdk/include/mzd.h`, executes
//! the compiled C11 binary, and asserts byte-for-byte wire parity with `mzd-protocol` across:
//! - Every constant, flag bit, opcode (`0x0001..=0x0013`, `0x00FF`, `0x0100..=0x0170`, `0x0F00`),
//!   TLV tag (`0x0001..=0x0013`), enum discriminant, and struct size/alignment/offset.
//! - Raw binary structs (`mzd_state_shm` + live C11 `mzd_state_shm_read` seqlock, `mzd_input_event`,
//!   `mzd_cam_shm_hdr`, and all 5 DMABUF wire structs).
//! - Complete framed HAL messages built in C11 using `mzd.h` structs + 4-byte-aligned TLVs and
//!   compared byte-for-byte with `HalFrame::encode()` and decoded identically via `HalFrame::decode()`.

use mzd_protocol::{
    tlv_tags, AckStatus, AudioEqDescriptor, AudioEqParam, AudioStream, BluetoothDevice,
    CamShmHeader, CameraSignalState, CapabilitySupport, DisplayShmHeader, DisplayShmHost,
    DmabufPresent, DmabufRegV1, DmabufRegV2, DmabufRelease, DmabufStop, DrmYieldReason,
    GnssFixObservation, GnssFixQuality, GuestStorageBacking, GuestStorageInfo, HalAck, HalCommand,
    HalEvent, HalFlags, HalFrame, HalHello, HalOpcode, HudGuidanceSource, IgnitionState, InputKind,
    InputPhase, InterlockBlock, MzdFlags, MzdHalHdr, MzdInputEvent, MzdStateShm, NightModePolicy,
    PowerPhase, PowertrainTelemetry, RadioBand, ReverseSource, RotaryId, ShutdownReason, SimInject,
    StateShmWriter, TimeObservation, TimeSource, UsbBundleInfo, UsbUpdateMode, VehicleGear,
    VehicleRegion, VehicleSettingDescriptor, VehicleSettingKey, VehicleSettingValue, VideoStandard,
    VolumeEventOrigin, VolumeUiEvent, ACC_OFF_POWER_CUT_MS, AMP_MAX_VOLUME_BOSE,
    AMP_MAX_VOLUME_STANDARD, AM_EU_MAX_KHZ, AM_EU_MIN_KHZ, AM_EU_STEP_KHZ, AM_JP_MAX_KHZ,
    AM_JP_MIN_KHZ, AM_JP_STEP_KHZ, AM_NA_MAX_KHZ, AM_NA_MIN_KHZ, AM_NA_STEP_KHZ,
    BACKLIGHT_SCALE_MAX_RAMP_MS, BATTERY_FRESH_TTL_MS, BOOT_PROMPT_YIELD_TIMEOUT_MS,
    BRIGHTNESS_STEP_MAX, BRIGHTNESS_STEP_MIN, BT_FLAG_DISCOVERABLE, BT_FLAG_PAIRABLE,
    BT_FLAG_READY, CAM_PIXFMT_RGB565_PINGPONG, CAM_SHM_HEADER_SIZE, CAM_SHM_MAGIC,
    CAM_SHM_PROVIDER_MZD_CAM, CAM_SHM_SIGNAL_LOCKED, CAM_SHM_SIGNAL_UNKNOWN,
    CAM_SHM_SIGNAL_WARMING, CAM_SHM_SLOT0_OFFSET, CAM_SHM_SLOT_STRIDE_BYTES, CAM_SHM_TOTAL_BYTES,
    CRASH_LOOP_BANNER_THRESHOLD, CRITICAL_BATTERY_MV, DISPLAY_PIXFMT_RGBA8888,
    DISPLAY_PIXFMT_XRGB8888, DISPLAY_SHM_HEADER_SIZE, DISPLAY_SHM_HEIGHT, DISPLAY_SHM_MAGIC,
    DISPLAY_SHM_PIXEL_COUNT, DISPLAY_SHM_SLOT0_OFFSET, DISPLAY_SHM_SLOT_STRIDE_BYTES,
    DISPLAY_SHM_STRIDE_BYTES, DISPLAY_SHM_TOTAL_BYTES, DISPLAY_SHM_VERSION, DISPLAY_SHM_WIDTH,
    DRM_YIELD_TIMEOUT_MS, ESCAPE_HATCH_HOLD_MS, FM_EU_MAX_KHZ, FM_EU_MIN_KHZ, FM_EU_STEP_KHZ,
    FM_JP_MAX_KHZ, FM_JP_MIN_KHZ, FM_JP_STEP_KHZ, FM_NA_MAX_KHZ, FM_NA_MIN_KHZ, FM_NA_STEP_KHZ,
    FOURCC_NV12, FOURCC_RG16, FOURCC_YU12, GNSS_VALID_ALT, GNSS_VALID_GEOID, GNSS_VALID_HDOP,
    GNSS_VALID_HEADING, GNSS_VALID_POS, GNSS_VALID_SPEED, GNSS_VALID_UTC, GUEST_CAP_BOOT_UI,
    GUEST_CAP_REVERSE_RENDER, GUEST_QUIESCE_BUDGET_MS, INPUT_FLAG_REPEAT,
    INPUT_FLAG_REVERSE_ACTIVE, INPUT_FLAG_SIM, INPUT_FLAG_STEALTH_DARK, INPUT_FLAG_WAKE_CONSUMED,
    LOW_BATTERY_CUTOFF_MV, LOW_BATTERY_HYSTERESIS_MV, MAX_DMABUF_FDS, MAX_GNSS_NMEA_SENTENCES,
    MAX_GNSS_NMEA_SENTENCE_BYTES, MAX_HAL_PAYLOAD_BYTES, MAX_PLAUSIBLE_BATTERY_MV,
    MAX_POWER_HOLD_MS, MAX_VPU_FRAME_BYTES, MIN_PLAUSIBLE_BATTERY_MV, MIN_SAFE_BATTERY_MV,
    MZD_HAL_HDR_SIZE, MZD_HAL_MAGIC_VER, MZD_STATE_MAGIC, MZD_STATE_SIZE, MZD_STATE_VERSION,
    NAV_SILENCE_HOLD_MS, PRESENT_FLAG_CAM_SIGNAL, PRESENT_FLAG_RIGHT_EDGE_LUMA, PROMPT_MIN_VOLUME,
    PROTOCOL_VERSION, PT_VALID_ACCEL_PEDAL, PT_VALID_AMBIENT_TEMP, PT_VALID_BARO_KPA,
    PT_VALID_CAN_BATTERY_MV, PT_VALID_COOLANT_TEMP, PT_VALID_EPAS_POWER, PT_VALID_FUEL_LEVEL,
    PT_VALID_ODOMETER_KM, PT_VALID_PCM_SPEED, PT_VALID_RPM, PT_VALID_STEERING_TORQUE,
    STICKY_LATCH_MS, TIME_FLAG_HAS_DST_OFFSET, TIME_FLAG_HAS_UNCERTAINTY, TIME_FLAG_HAS_UTC_OFFSET,
    TIME_FLAG_VALID, TLV_HDR_LEN, UNCALIBRATED_POWER_HOLD_MS, USB_BUNDLE_FLAG_CAN_INSTALL,
    USB_BUNDLE_FLAG_HAS_INITRAMFS, USB_BUNDLE_FLAG_PRESENT, VIP_POWER_CUT_CEILING_MS,
    WDI_PERIOD_MS,
};
use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::fs;
use std::mem::{align_of, offset_of, size_of};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let id = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("mzd-protocol-{prefix}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir for C11 golden harness");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Locate `sdk/include` inside the `mzd-kit` repository.
///
/// Fails hard if running inside the workspace (`sdk/crates/mzd-protocol`) without
/// `sdk/include/mzd.h` (never silently skips in-repo). Returns `None` ONLY when running from a
/// standalone packaged crate (e.g. `cargo package` / crates.io tarball) where the parent
/// `sdk/include/` tree does not exist.
fn resolve_c_include_dir() -> Option<PathBuf> {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let include_dir = manifest_dir.join("../../include");
    let header = include_dir.join("mzd.h");
    if header.is_file() {
        return Some(include_dir);
    }

    let is_packaged_tarball = manifest_dir.join("Cargo.toml.orig").is_file();
    let in_repo_sdk_layout = manifest_dir.parent().and_then(|p| p.file_name())
        == Some(OsStr::new("crates"))
        && manifest_dir
            .parent()
            .and_then(|p| p.parent())
            .and_then(|p| p.file_name())
            == Some(OsStr::new("sdk"))
        && manifest_dir.join("../../../Cargo.toml").is_file();
    assert!(
        is_packaged_tarball || !in_repo_sdk_layout,
        "sdk/include/mzd.h is missing inside the mzd-kit workspace (expected at {})",
        header.display()
    );
    eprintln!(
        "[c_abi_golden] skipping C11 header parity (standalone packaged crate without sdk/include/mzd.h)"
    );
    None
}

fn c_compiler() -> String {
    std::env::var("CC")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "cc".to_owned())
}

fn cxx_compiler() -> String {
    std::env::var("CXX")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "c++".to_owned())
}

/// Parse framed binary records `[u32 name_len][name utf8][u32 data_len][data bytes]` emitted by C11.
fn parse_binary_records(raw: &[u8]) -> HashMap<String, Vec<u8>> {
    let mut out = HashMap::new();
    let mut off = 0usize;
    while off < raw.len() {
        assert!(
            off + 4 <= raw.len(),
            "truncated record name length at offset {off}"
        );
        let name_len = u32::from_le_bytes(raw[off..off + 4].try_into().unwrap()) as usize;
        off += 4;
        assert!(
            off + name_len + 4 <= raw.len(),
            "truncated record name/data_len at offset {off}"
        );
        let name = std::str::from_utf8(&raw[off..off + name_len])
            .expect("valid UTF-8 record name")
            .to_owned();
        off += name_len;
        let data_len = u32::from_le_bytes(raw[off..off + 4].try_into().unwrap()) as usize;
        off += 4;
        assert!(
            off + data_len <= raw.len(),
            "truncated record data for '{name}' at offset {off}"
        );
        let data = raw[off..off + data_len].to_vec();
        off += data_len;
        let prev = out.insert(name.clone(), data);
        assert!(prev.is_none(), "duplicate golden record '{name}'");
    }
    out
}

/// Parse `key=val\n` u64 table emitted by the C11 harness.
fn parse_u64_table(raw: &[u8]) -> HashMap<String, u64> {
    let text = std::str::from_utf8(raw).expect("valid UTF-8 constants table");
    let mut map = HashMap::new();
    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        let (k, v) = line
            .split_once('=')
            .unwrap_or_else(|| panic!("malformed constant line: {line}"));
        let parsed: u64 = v
            .parse()
            .unwrap_or_else(|e| panic!("invalid u64 value in '{line}': {e}"));
        let prev = map.insert(k.to_owned(), parsed);
        assert!(prev.is_none(), "duplicate constant key '{k}'");
    }
    map
}

fn raw_bytes_of<T>(val: &T) -> &[u8] {
    // SAFETY: Caller only passes packed/repr(C) zero-padding structs whose full size is initialized.
    unsafe { std::slice::from_raw_parts((val as *const T).cast::<u8>(), size_of::<T>()) }
}

const C11_HARNESS_SRC: &str = r#"
/* SPDX-License-Identifier: GPL-3.0-or-later */
#ifdef __APPLE__
#define _DARWIN_C_SOURCE
#else
#define _POSIX_C_SOURCE 200809L
#endif

#include "mzd.h"

#include <fcntl.h>
#include <inttypes.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

static void write_u32_le(FILE *fp, uint32_t v) {
    uint8_t b[4];
    b[0] = (uint8_t)(v & 0xFFu);
    b[1] = (uint8_t)((v >> 8) & 0xFFu);
    b[2] = (uint8_t)((v >> 16) & 0xFFu);
    b[3] = (uint8_t)((v >> 24) & 0xFFu);
    if (fwrite(b, 1u, 4u, fp) != 4u) {
        exit(2);
    }
}

static void emit_record(const char *name, const void *data, size_t len) {
    size_t nlen = strlen(name);
    write_u32_le(stdout, (uint32_t)nlen);
    if (fwrite(name, 1u, nlen, stdout) != nlen) {
        exit(2);
    }
    write_u32_le(stdout, (uint32_t)len);
    if (len > 0u && fwrite(data, 1u, len, stdout) != len) {
        exit(2);
    }
}

static void buf_append(uint8_t *buf, size_t cap, size_t *pos, const void *src, size_t len) {
    if (*pos + len > cap) {
        fprintf(stderr, "harness buffer overflow\n");
        exit(3);
    }
    if (len > 0u) {
        memcpy(buf + *pos, src, len);
        *pos += len;
    }
}

static void buf_push_tlv(uint8_t *buf, size_t cap, size_t *pos, uint16_t tag,
                         const void *val, size_t len) {
    struct mzd_tlv_hdr th;
    th.tag = tag;
    th.len = (uint16_t)len;
    buf_append(buf, cap, pos, &th, sizeof(th));
    buf_append(buf, cap, pos, val, len);
    size_t pad = mzd_align4(len) - len;
    static const uint8_t zeros[4] = { 0u, 0u, 0u, 0u };
    if (pad > 0u) {
        buf_append(buf, cap, pos, zeros, pad);
    }
}

static void buf_push_tlv_str(uint8_t *buf, size_t cap, size_t *pos, uint16_t tag, const char *s) {
    buf_push_tlv(buf, cap, pos, tag, s, strlen(s));
}

static void emit_hal_frame(const char *name, uint16_t op, uint16_t flags, uint16_t status,
                           uint32_t id, const uint8_t *payload, size_t payload_len) {
    uint8_t frame[MZD_HAL_HDR_SIZE + 1024u];
    size_t pos = 0u;
    struct mzd_hal_hdr hdr;
    hdr.magic_ver = MZD_HAL_MAGIC_VER;
    hdr.op = op;
    hdr.flags = flags;
    hdr.status = status;
    hdr.id = id;
    hdr.payload_len = (uint32_t)payload_len;
    buf_append(frame, sizeof(frame), &pos, &hdr, sizeof(hdr));
    buf_append(frame, sizeof(frame), &pos, payload, payload_len);
    emit_record(name, frame, pos);
}

static void emit_constants_and_layouts(void) {
    char text[16384];
    size_t pos = 0u;

#define ADD_U64(k, v) do { \
    int w = snprintf(text + pos, sizeof(text) - pos, "%s=%" PRIu64 "\n", (k), (uint64_t)(v)); \
    if (w < 0 || (size_t)w >= sizeof(text) - pos) { exit(4); } \
    pos += (size_t)w; \
} while (0)

    /* Core ceilings & protocol metadata */
    ADD_U64("MZD_PROTOCOL_VERSION", MZD_PROTOCOL_VERSION);
    ADD_U64("MZD_MAX_HAL_PAYLOAD_BYTES", MZD_MAX_HAL_PAYLOAD_BYTES);
    ADD_U64("MZD_MAX_VPU_FRAME_BYTES", MZD_MAX_VPU_FRAME_BYTES);
    ADD_U64("MZD_MAX_DMABUF_FDS", MZD_MAX_DMABUF_FDS);
    ADD_U64("MZD_MIN_PLAUSIBLE_BATT_MV", MZD_MIN_PLAUSIBLE_BATT_MV);
    ADD_U64("MZD_MAX_PLAUSIBLE_BATT_MV", MZD_MAX_PLAUSIBLE_BATT_MV);
    ADD_U64("MZD_MIN_SAFE_BATTERY_MV", MZD_MIN_SAFE_BATTERY_MV);
    ADD_U64("MZD_CRITICAL_BATTERY_MV", MZD_CRITICAL_BATTERY_MV);
    ADD_U64("MZD_LOW_BATTERY_CUTOFF_MV", MZD_LOW_BATTERY_CUTOFF_MV);
    ADD_U64("MZD_LOW_BATTERY_HYSTERESIS_MV", MZD_LOW_BATTERY_HYSTERESIS_MV);
    ADD_U64("MZD_UNCALIBRATED_POWER_HOLD_MS", MZD_UNCALIBRATED_POWER_HOLD_MS);
    ADD_U64("MZD_BATTERY_FRESH_TTL_MS", MZD_BATTERY_FRESH_TTL_MS);
    ADD_U64("MZD_ACC_OFF_POWER_CUT_MS", MZD_ACC_OFF_POWER_CUT_MS);
    ADD_U64("MZD_GUEST_QUIESCE_BUDGET_MS", MZD_GUEST_QUIESCE_BUDGET_MS);
    ADD_U64("MZD_MAX_POWER_HOLD_MS", MZD_MAX_POWER_HOLD_MS);
    ADD_U64("MZD_VIP_POWER_CUT_CEILING_MS", MZD_VIP_POWER_CUT_CEILING_MS);
    ADD_U64("MZD_WDI_PERIOD_MS", MZD_WDI_PERIOD_MS);
    ADD_U64("MZD_NAV_SILENCE_HOLD_MS", MZD_NAV_SILENCE_HOLD_MS);
    ADD_U64("MZD_ESCAPE_HATCH_HOLD_MS", MZD_ESCAPE_HATCH_HOLD_MS);
    ADD_U64("MZD_DRM_YIELD_TIMEOUT_MS", MZD_DRM_YIELD_TIMEOUT_MS);
    ADD_U64("MZD_BOOT_PROMPT_YIELD_TIMEOUT_MS", MZD_BOOT_PROMPT_YIELD_TIMEOUT_MS);
    ADD_U64("MZD_CRASH_LOOP_BANNER_THRESHOLD", MZD_CRASH_LOOP_BANNER_THRESHOLD);
    ADD_U64("MZD_AMP_MAX_VOLUME_BOSE", MZD_AMP_MAX_VOLUME_BOSE);
    ADD_U64("MZD_AMP_MAX_VOLUME_STANDARD", MZD_AMP_MAX_VOLUME_STANDARD);
    ADD_U64("MZD_PROMPT_MIN_VOLUME", MZD_PROMPT_MIN_VOLUME);
    ADD_U64("MZD_STICKY_LATCH_MS", MZD_STICKY_LATCH_MS);
    ADD_U64("MZD_BRIGHTNESS_STEP_MIN_U8", (uint8_t)(int8_t)MZD_BRIGHTNESS_STEP_MIN);
    ADD_U64("MZD_BRIGHTNESS_STEP_MAX_U8", (uint8_t)(int8_t)MZD_BRIGHTNESS_STEP_MAX);
    ADD_U64("MZD_EQ_BASS_MIN_U8", (uint8_t)(int8_t)MZD_EQ_BASS_MIN);
    ADD_U64("MZD_EQ_BASS_MAX_U8", (uint8_t)(int8_t)MZD_EQ_BASS_MAX);
    ADD_U64("MZD_EQ_TREBLE_MIN_U8", (uint8_t)(int8_t)MZD_EQ_TREBLE_MIN);
    ADD_U64("MZD_EQ_TREBLE_MAX_U8", (uint8_t)(int8_t)MZD_EQ_TREBLE_MAX);
    ADD_U64("MZD_EQ_FADE_MIN_U8", (uint8_t)(int8_t)MZD_EQ_FADE_MIN);
    ADD_U64("MZD_EQ_FADE_MAX_U8", (uint8_t)(int8_t)MZD_EQ_FADE_MAX);
    ADD_U64("MZD_EQ_BALANCE_MIN_U8", (uint8_t)(int8_t)MZD_EQ_BALANCE_MIN);
    ADD_U64("MZD_EQ_BALANCE_MAX_U8", (uint8_t)(int8_t)MZD_EQ_BALANCE_MAX);
    ADD_U64("MZD_EQ_SPEED_VOL_MIN_U8", (uint8_t)(int8_t)MZD_EQ_SPEED_VOL_MIN);
    ADD_U64("MZD_EQ_SPEED_VOL_MAX_U8", (uint8_t)(int8_t)MZD_EQ_SPEED_VOL_MAX);
    ADD_U64("MZD_EQ_CENTERPOINT_MIN_U8", (uint8_t)(int8_t)MZD_EQ_CENTERPOINT_MIN);
    ADD_U64("MZD_EQ_CENTERPOINT_MAX_U8", (uint8_t)(int8_t)MZD_EQ_CENTERPOINT_MAX);
    ADD_U64("MZD_EQ_AUDIOPILOT_MIN_U8", (uint8_t)(int8_t)MZD_EQ_AUDIOPILOT_MIN);
    ADD_U64("MZD_EQ_AUDIOPILOT_MAX_U8", (uint8_t)(int8_t)MZD_EQ_AUDIOPILOT_MAX);
    ADD_U64("MZD_FM_NA_MIN_KHZ", MZD_FM_NA_MIN_KHZ);
    ADD_U64("MZD_FM_NA_MAX_KHZ", MZD_FM_NA_MAX_KHZ);
    ADD_U64("MZD_FM_NA_STEP_KHZ", MZD_FM_NA_STEP_KHZ);
    ADD_U64("MZD_AM_NA_MIN_KHZ", MZD_AM_NA_MIN_KHZ);
    ADD_U64("MZD_AM_NA_MAX_KHZ", MZD_AM_NA_MAX_KHZ);
    ADD_U64("MZD_AM_NA_STEP_KHZ", MZD_AM_NA_STEP_KHZ);
    ADD_U64("MZD_FM_EU_MIN_KHZ", MZD_FM_EU_MIN_KHZ);
    ADD_U64("MZD_FM_EU_MAX_KHZ", MZD_FM_EU_MAX_KHZ);
    ADD_U64("MZD_FM_EU_STEP_KHZ", MZD_FM_EU_STEP_KHZ);
    ADD_U64("MZD_AM_EU_MIN_KHZ", MZD_AM_EU_MIN_KHZ);
    ADD_U64("MZD_AM_EU_MAX_KHZ", MZD_AM_EU_MAX_KHZ);
    ADD_U64("MZD_AM_EU_STEP_KHZ", MZD_AM_EU_STEP_KHZ);
    ADD_U64("MZD_FM_JP_MIN_KHZ", MZD_FM_JP_MIN_KHZ);
    ADD_U64("MZD_FM_JP_MAX_KHZ", MZD_FM_JP_MAX_KHZ);
    ADD_U64("MZD_FM_JP_STEP_KHZ", MZD_FM_JP_STEP_KHZ);
    ADD_U64("MZD_AM_JP_MIN_KHZ", MZD_AM_JP_MIN_KHZ);
    ADD_U64("MZD_AM_JP_MAX_KHZ", MZD_AM_JP_MAX_KHZ);
    ADD_U64("MZD_AM_JP_STEP_KHZ", MZD_AM_JP_STEP_KHZ);

    /* state.shm constants & all 19 flags */
    ADD_U64("MZD_STATE_MAGIC_LE", MZD_STATE_MAGIC_LE);
    ADD_U64("MZD_STATE_VERSION", MZD_STATE_VERSION);
    ADD_U64("MZD_STATE_SIZE_BYTES", MZD_STATE_SIZE_BYTES);
    ADD_U64("MZD_FLAG_REVERSE_GPIO", MZD_FLAG_REVERSE_GPIO);
    ADD_U64("MZD_FLAG_REVERSE_VIP", MZD_FLAG_REVERSE_VIP);
    ADD_U64("MZD_FLAG_REVERSE_ACTIVE", MZD_FLAG_REVERSE_ACTIVE);
    ADD_U64("MZD_FLAG_ACC_ON", MZD_FLAG_ACC_ON);
    ADD_U64("MZD_FLAG_STEALTH_DARK", MZD_FLAG_STEALTH_DARK);
    ADD_U64("MZD_FLAG_NIGHT_MODE", MZD_FLAG_NIGHT_MODE);
    ADD_U64("MZD_FLAG_SCREEN_OFF", MZD_FLAG_SCREEN_OFF);
    ADD_U64("MZD_FLAG_MUTED", MZD_FLAG_MUTED);
    ADD_U64("MZD_FLAG_BOSE_AMP", MZD_FLAG_BOSE_AMP);
    ADD_U64("MZD_FLAG_DRM_FAILOVER", MZD_FLAG_DRM_FAILOVER);
    ADD_U64("MZD_FLAG_PREWAKE_ACTIVE", MZD_FLAG_PREWAKE_ACTIVE);
    ADD_U64("MZD_FLAG_QUIESCING", MZD_FLAG_QUIESCING);
    ADD_U64("MZD_FLAG_HAL_READY", MZD_FLAG_HAL_READY);
    ADD_U64("MZD_FLAG_PARKING_BRAKE", MZD_FLAG_PARKING_BRAKE);
    ADD_U64("MZD_FLAG_DUCKED", MZD_FLAG_DUCKED);
    ADD_U64("MZD_FLAG_CAMERA_LOCKED", MZD_FLAG_CAMERA_LOCKED);
    ADD_U64("MZD_FLAG_GUEST_READY", MZD_FLAG_GUEST_READY);
    ADD_U64("MZD_FLAG_BT_PAIRING_ACTIVE", MZD_FLAG_BT_PAIRING_ACTIVE);
    ADD_U64("MZD_FLAG_CRASH_RECOVERY", MZD_FLAG_CRASH_RECOVERY);
    ADD_U64("MZD_FLAG_POWER_HOLD_ACTIVE", MZD_FLAG_POWER_HOLD_ACTIVE);
    ADD_U64("MZD_FLAG_BATTERY_FRESH", MZD_FLAG_BATTERY_FRESH);
    ADD_U64("MZD_FLAG_LIVE_USB", MZD_FLAG_LIVE_USB);
    ADD_U64("MZD_POWER_PHASE_RUNNING", MZD_POWER_PHASE_RUNNING);
    ADD_U64("MZD_POWER_PHASE_PREWAKE", MZD_POWER_PHASE_PREWAKE);
    ADD_U64("MZD_POWER_PHASE_ACC_OFF_DEBOUNCE", MZD_POWER_PHASE_ACC_OFF_DEBOUNCE);
    ADD_U64("MZD_POWER_PHASE_POWER_HOLD", MZD_POWER_PHASE_POWER_HOLD);
    ADD_U64("MZD_POWER_PHASE_QUIESCING", MZD_POWER_PHASE_QUIESCING);
    ADD_U64("MZD_POWER_PHASE_POWERING_DOWN", MZD_POWER_PHASE_POWERING_DOWN);

    /* input.sock constants */
    ADD_U64("MZD_INPUT_KIND_ROTARY", MZD_INPUT_KIND_ROTARY);
    ADD_U64("MZD_INPUT_KIND_BUTTON", MZD_INPUT_KIND_BUTTON);
    ADD_U64("MZD_INPUT_KIND_TOUCH", MZD_INPUT_KIND_TOUCH);
    ADD_U64("MZD_ROTARY_COMMANDER", MZD_ROTARY_COMMANDER);
    ADD_U64("MZD_ROTARY_VOLUME", MZD_ROTARY_VOLUME);
    ADD_U64("MZD_KEY_NAV", MZD_KEY_NAV);
    ADD_U64("MZD_KEY_HOME", MZD_KEY_HOME);
    ADD_U64("MZD_KEY_MUSIC", MZD_KEY_MUSIC);
    ADD_U64("MZD_KEY_BACK", MZD_KEY_BACK);
    ADD_U64("MZD_KEY_FAVORITES", MZD_KEY_FAVORITES);
    ADD_U64("MZD_KEY_COMMANDER_PUSH", MZD_KEY_COMMANDER_PUSH);
    ADD_U64("MZD_KEY_COMMANDER_UP", MZD_KEY_COMMANDER_UP);
    ADD_U64("MZD_KEY_COMMANDER_DOWN", MZD_KEY_COMMANDER_DOWN);
    ADD_U64("MZD_KEY_COMMANDER_LEFT", MZD_KEY_COMMANDER_LEFT);
    ADD_U64("MZD_KEY_COMMANDER_RIGHT", MZD_KEY_COMMANDER_RIGHT);
    ADD_U64("MZD_KEY_SWC_VOL_UP", MZD_KEY_SWC_VOL_UP);
    ADD_U64("MZD_KEY_SWC_VOL_DOWN", MZD_KEY_SWC_VOL_DOWN);
    ADD_U64("MZD_KEY_SWC_MUTE", MZD_KEY_SWC_MUTE);
    ADD_U64("MZD_KEY_SWC_TRACK_NEXT", MZD_KEY_SWC_TRACK_NEXT);
    ADD_U64("MZD_KEY_SWC_TRACK_PREV", MZD_KEY_SWC_TRACK_PREV);
    ADD_U64("MZD_KEY_SWC_VOICE", MZD_KEY_SWC_VOICE);
    ADD_U64("MZD_KEY_SWC_CALL_ANSWER", MZD_KEY_SWC_CALL_ANSWER);
    ADD_U64("MZD_KEY_SWC_CALL_HANGUP", MZD_KEY_SWC_CALL_HANGUP);
    ADD_U64("MZD_PHASE_UP", MZD_PHASE_UP);
    ADD_U64("MZD_PHASE_DOWN", MZD_PHASE_DOWN);
    ADD_U64("MZD_PHASE_MOVE", MZD_PHASE_MOVE);
    ADD_U64("MZD_PHASE_CANCEL", MZD_PHASE_CANCEL);
    ADD_U64("MZD_INPUT_FLAG_SIM", MZD_INPUT_FLAG_SIM);
    ADD_U64("MZD_INPUT_FLAG_REPEAT", MZD_INPUT_FLAG_REPEAT);
    ADD_U64("MZD_INPUT_FLAG_WAKE_CONSUMED", MZD_INPUT_FLAG_WAKE_CONSUMED);
    ADD_U64("MZD_INPUT_FLAG_REVERSE_ACTIVE", MZD_INPUT_FLAG_REVERSE_ACTIVE);
    ADD_U64("MZD_INPUT_FLAG_STEALTH_DARK", MZD_INPUT_FLAG_STEALTH_DARK);

    /* HAL header, flags, statuses */
    ADD_U64("MZD_HAL_MAGIC_VER", MZD_HAL_MAGIC_VER);
    ADD_U64("MZD_HAL_HDR_SIZE", MZD_HAL_HDR_SIZE);
    ADD_U64("MZD_TLV_HDR_SIZE", MZD_TLV_HDR_SIZE);
    ADD_U64("MZD_HAL_FLAG_CMD", MZD_HAL_FLAG_CMD);
    ADD_U64("MZD_HAL_FLAG_EVENT", MZD_HAL_FLAG_EVENT);
    ADD_U64("MZD_HAL_FLAG_ACK", MZD_HAL_FLAG_ACK);
    ADD_U64("MZD_HAL_FLAG_WANT_ACK", MZD_HAL_FLAG_WANT_ACK);
    ADD_U64("MZD_HAL_FLAG_PERSISTED", MZD_HAL_FLAG_PERSISTED);
    ADD_U64("MZD_STATUS_OK", MZD_STATUS_OK);
    ADD_U64("MZD_STATUS_UNSUPPORTED", MZD_STATUS_UNSUPPORTED);
    ADD_U64("MZD_STATUS_DISABLED_BY_POLICY", MZD_STATUS_DISABLED_BY_POLICY);
    ADD_U64("MZD_STATUS_INHIBITED_BY_REVERSE", MZD_STATUS_INHIBITED_BY_REVERSE);
    ADD_U64("MZD_STATUS_INHIBITED_BY_TBT", MZD_STATUS_INHIBITED_BY_TBT);
    ADD_U64("MZD_STATUS_BLOCKED_BY_INTERLOCK", MZD_STATUS_BLOCKED_BY_INTERLOCK);
    ADD_U64("MZD_STATUS_INVALID_VALUE", MZD_STATUS_INVALID_VALUE);
    ADD_U64("MZD_STATUS_BAD_REQUEST", MZD_STATUS_BAD_REQUEST);
    ADD_U64("MZD_STATUS_UNKNOWN_OPCODE", MZD_STATUS_UNKNOWN_OPCODE);

    /* All 20 Event/Ack opcodes */
    ADD_U64("MZD_OP_EVT_HELLO", MZD_OP_EVT_HELLO);
    ADD_U64("MZD_OP_EVT_REVERSE", MZD_OP_EVT_REVERSE);
    ADD_U64("MZD_OP_EVT_CAMERA", MZD_OP_EVT_CAMERA);
    ADD_U64("MZD_OP_EVT_AUDIO", MZD_OP_EVT_AUDIO);
    ADD_U64("MZD_OP_EVT_DISPLAY", MZD_OP_EVT_DISPLAY);
    ADD_U64("MZD_OP_EVT_POWER", MZD_OP_EVT_POWER);
    ADD_U64("MZD_OP_EVT_DOOR_UNLOCK_WAKE", MZD_OP_EVT_DOOR_UNLOCK_WAKE);
    ADD_U64("MZD_OP_EVT_SHUTDOWN_REQUESTED", MZD_OP_EVT_SHUTDOWN_REQUESTED);
    ADD_U64("MZD_OP_EVT_WATCHDOG_HEARTBEAT", MZD_OP_EVT_WATCHDOG_HEARTBEAT);
    ADD_U64("MZD_OP_EVT_VEHICLE", MZD_OP_EVT_VEHICLE);
    ADD_U64("MZD_OP_EVT_TUNER", MZD_OP_EVT_TUNER);
    ADD_U64("MZD_OP_EVT_BLUETOOTH", MZD_OP_EVT_BLUETOOTH);
    ADD_U64("MZD_OP_EVT_BT_SSP_REQUEST", MZD_OP_EVT_BT_SSP_REQUEST);
    ADD_U64("MZD_OP_EVT_BT_SSP_CLEARED", MZD_OP_EVT_BT_SSP_CLEARED);
    ADD_U64("MZD_OP_EVT_VEHICLE_SETTING", MZD_OP_EVT_VEHICLE_SETTING);
    ADD_U64("MZD_OP_EVT_LIFECYCLE", MZD_OP_EVT_LIFECYCLE);
    ADD_U64("MZD_OP_EVT_VOLUME_UI", MZD_OP_EVT_VOLUME_UI);
    ADD_U64("MZD_OP_EVT_YIELD_DRM_MASTER", MZD_OP_EVT_YIELD_DRM_MASTER);
    ADD_U64("MZD_OP_EVT_FLIGHT_RECORDER", MZD_OP_EVT_FLIGHT_RECORDER);
    ADD_U64("MZD_OP_EVT_TIME_OBSERVATION", MZD_OP_EVT_TIME_OBSERVATION);
    ADD_U64("MZD_OP_EVT_USB_BUNDLE_READY", MZD_OP_EVT_USB_BUNDLE_READY);
    ADD_U64("MZD_OP_EVT_POWERTRAIN", MZD_OP_EVT_POWERTRAIN);
    ADD_U64("MZD_OP_EVT_GNSS_FIX", MZD_OP_EVT_GNSS_FIX);
    ADD_U64("MZD_OP_ACK", MZD_OP_ACK);

    /* All 39 Command opcodes */
    ADD_U64("MZD_OP_CMD_SET_VOLUME", MZD_OP_CMD_SET_VOLUME);
    ADD_U64("MZD_OP_CMD_ADJUST_VOLUME", MZD_OP_CMD_ADJUST_VOLUME);
    ADD_U64("MZD_OP_CMD_SET_MUTE", MZD_OP_CMD_SET_MUTE);
    ADD_U64("MZD_OP_CMD_SET_AUDIO_FOCUS", MZD_OP_CMD_SET_AUDIO_FOCUS);
    ADD_U64("MZD_OP_CMD_SET_VOLUME_HOLD", MZD_OP_CMD_SET_VOLUME_HOLD);
    ADD_U64("MZD_OP_CMD_SET_EQ", MZD_OP_CMD_SET_EQ);
    ADD_U64("MZD_OP_CMD_SET_BRIGHTNESS", MZD_OP_CMD_SET_BRIGHTNESS);
    ADD_U64("MZD_OP_CMD_SET_BRIGHT_STEP", MZD_OP_CMD_SET_BRIGHT_STEP);
    ADD_U64("MZD_OP_CMD_SET_NIGHT_MODE", MZD_OP_CMD_SET_NIGHT_MODE);
    ADD_U64("MZD_OP_CMD_SET_SCREEN_OFF", MZD_OP_CMD_SET_SCREEN_OFF);
    ADD_U64("MZD_OP_CMD_SET_SCREEN_TIMEOUT", MZD_OP_CMD_SET_SCREEN_TIMEOUT);
    ADD_U64("MZD_OP_CMD_CLAIM_DRM_MASTER", MZD_OP_CMD_CLAIM_DRM_MASTER);
    ADD_U64("MZD_OP_CMD_SET_NIGHT_TRIM", MZD_OP_CMD_SET_NIGHT_TRIM);
    ADD_U64("MZD_OP_CMD_DRM_YIELDED", MZD_OP_CMD_DRM_YIELDED);
    ADD_U64("MZD_OP_CMD_SET_BACKLIGHT_SCALE", MZD_OP_CMD_SET_BACKLIGHT_SCALE);
    ADD_U64("MZD_BACKLIGHT_SCALE_MAX_RAMP_MS", MZD_BACKLIGHT_SCALE_MAX_RAMP_MS);
    ADD_U64("MZD_OP_CMD_TUNE_RADIO", MZD_OP_CMD_TUNE_RADIO);
    ADD_U64("MZD_OP_CMD_SEEK_RADIO", MZD_OP_CMD_SEEK_RADIO);
    ADD_U64("MZD_OP_CMD_SET_HUD_NAV", MZD_OP_CMD_SET_HUD_NAV);
    ADD_U64("MZD_OP_CMD_SET_HUD_BRIGHTNESS", MZD_OP_CMD_SET_HUD_BRIGHTNESS);
    ADD_U64("MZD_OP_CMD_CLEAR_HUD", MZD_OP_CMD_CLEAR_HUD);
    ADD_U64("MZD_OP_CMD_SET_VEH_SETTING", MZD_OP_CMD_SET_VEH_SETTING);
    ADD_U64("MZD_OP_CMD_BT_START_PAIRING", MZD_OP_CMD_BT_START_PAIRING);
    ADD_U64("MZD_OP_CMD_BT_CANCEL_PAIRING", MZD_OP_CMD_BT_CANCEL_PAIRING);
    ADD_U64("MZD_OP_CMD_BT_RESPOND_SSP", MZD_OP_CMD_BT_RESPOND_SSP);
    ADD_U64("MZD_OP_CMD_BT_CONNECT", MZD_OP_CMD_BT_CONNECT);
    ADD_U64("MZD_OP_CMD_BT_DISCONNECT", MZD_OP_CMD_BT_DISCONNECT);
    ADD_U64("MZD_OP_CMD_BT_FORGET", MZD_OP_CMD_BT_FORGET);
    ADD_U64("MZD_OP_CMD_BT_CLEAR_ALL", MZD_OP_CMD_BT_CLEAR_ALL);
    ADD_U64("MZD_OP_CMD_SET_RADIO_COEX", MZD_OP_CMD_SET_RADIO_COEX);
    ADD_U64("MZD_OP_CMD_POWER_HOLD", MZD_OP_CMD_POWER_HOLD);
    ADD_U64("MZD_OP_CMD_GUEST_READY", MZD_OP_CMD_GUEST_READY);
    ADD_U64("MZD_OP_CMD_POWERDOWN_READY", MZD_OP_CMD_POWERDOWN_READY);
    ADD_U64("MZD_OP_CMD_GUEST_HEARTBEAT", MZD_OP_CMD_GUEST_HEARTBEAT);
    ADD_U64("MZD_OP_CMD_SYNC_GUEST_STORAGE", MZD_OP_CMD_SYNC_GUEST_STORAGE);
    ADD_U64("MZD_OP_CMD_REBOOT_STOCK", MZD_OP_CMD_REBOOT_STOCK);
    ADD_U64("MZD_OP_CMD_UNINSTALL", MZD_OP_CMD_UNINSTALL);
    ADD_U64("MZD_OP_CMD_USB_UPDATE", MZD_OP_CMD_USB_UPDATE);
    ADD_U64("MZD_OP_CMD_DUMP_FLIGHT_REC", MZD_OP_CMD_DUMP_FLIGHT_REC);
    ADD_U64("MZD_OP_CMD_ENTER_BOOT_MENU", MZD_OP_CMD_ENTER_BOOT_MENU);
    ADD_U64("MZD_OP_CMD_CAM_TEST_PATTERN", MZD_OP_CMD_CAM_TEST_PATTERN);
    ADD_U64("MZD_OP_CMD_SIM_INJECT", MZD_OP_CMD_SIM_INJECT);

    /* All 19 TLV tags */
    ADD_U64("MZD_TLV_DETAIL_TEXT", MZD_TLV_DETAIL_TEXT);
    ADD_U64("MZD_TLV_BOARD_ID", MZD_TLV_BOARD_ID);
    ADD_U64("MZD_TLV_GUEST_STORAGE_PATH", MZD_TLV_GUEST_STORAGE_PATH);
    ADD_U64("MZD_TLV_AUDIO_EQ_DESC", MZD_TLV_AUDIO_EQ_DESC);
    ADD_U64("MZD_TLV_VEH_SETTING_DESC", MZD_TLV_VEH_SETTING_DESC);
    ADD_U64("MZD_TLV_LAST_WAKE", MZD_TLV_LAST_WAKE);
    ADD_U64("MZD_TLV_STATION_NAME", MZD_TLV_STATION_NAME);
    ADD_U64("MZD_TLV_RADIO_TEXT", MZD_TLV_RADIO_TEXT);
    ADD_U64("MZD_TLV_PTY_TEXT", MZD_TLV_PTY_TEXT);
    ADD_U64("MZD_TLV_BT_ADAPTER_NAME", MZD_TLV_BT_ADAPTER_NAME);
    ADD_U64("MZD_TLV_BT_DEVICE", MZD_TLV_BT_DEVICE);
    ADD_U64("MZD_TLV_BT_FAULT", MZD_TLV_BT_FAULT);
    ADD_U64("MZD_TLV_BT_ADDRESS", MZD_TLV_BT_ADDRESS);
    ADD_U64("MZD_TLV_BT_NAME", MZD_TLV_BT_NAME);
    ADD_U64("MZD_TLV_SETTING_KEY", MZD_TLV_SETTING_KEY);
    ADD_U64("MZD_TLV_HUD_MANEUVER", MZD_TLV_HUD_MANEUVER);
    ADD_U64("MZD_TLV_HUD_ROAD", MZD_TLV_HUD_ROAD);
    ADD_U64("MZD_TLV_EQ_ENTRY", MZD_TLV_EQ_ENTRY);
    ADD_U64("MZD_TLV_FLIGHT_LOG", MZD_TLV_FLIGHT_LOG);
    ADD_U64("MZD_TLV_BUNDLE_NAME", MZD_TLV_BUNDLE_NAME);
    ADD_U64("MZD_TLV_BUNDLE_BOARD", MZD_TLV_BUNDLE_BOARD);
    ADD_U64("MZD_TLV_BUNDLE_SHA256", MZD_TLV_BUNDLE_SHA256);
    ADD_U64("MZD_TLV_BUNDLE_PATH", MZD_TLV_BUNDLE_PATH);
    ADD_U64("MZD_TLV_BUNDLE_VERSION", MZD_TLV_BUNDLE_VERSION);
    ADD_U64("MZD_TLV_NMEA_SENTENCE", MZD_TLV_NMEA_SENTENCE);

    /* Enums, vehicle setting keys, regions, caps, origins, DRM yield reasons */
    ADD_U64("MZD_VEH_SETTING_CUSTOM", MZD_VEH_SETTING_CUSTOM);
    ADD_U64("MZD_VEH_SETTING_WALK_AWAY_LOCK", MZD_VEH_SETTING_WALK_AWAY_LOCK);
    ADD_U64("MZD_VEH_SETTING_THREE_BLINK_TURN_SIGNAL", MZD_VEH_SETTING_THREE_BLINK_TURN_SIGNAL);
    ADD_U64("MZD_VEH_SETTING_AUTO_HEADLIGHT_SENS", MZD_VEH_SETTING_AUTO_HEADLIGHT_SENS);
    ADD_U64("MZD_VEH_SETTING_HUD_HEIGHT", MZD_VEH_SETTING_HUD_HEIGHT);
    ADD_U64("MZD_VEH_SETTING_INTERIOR_LIGHT_TIMEOUT_S", MZD_VEH_SETTING_INTERIOR_LIGHT_TIMEOUT_S);
    ADD_U64("MZD_VEH_SETTING_AUTO_RELOCK_TIME_S", MZD_VEH_SETTING_AUTO_RELOCK_TIME_S);
    ADD_U64("MZD_VEH_SETTING_RAIN_SENSING_WIPERS", MZD_VEH_SETTING_RAIN_SENSING_WIPERS);
    ADD_U64("MZD_VEH_SETTING_DOOR_LOCK_MODE", MZD_VEH_SETTING_DOOR_LOCK_MODE);
    ADD_U64("MZD_VEH_SETTING_HUD_BRIGHTNESS", MZD_VEH_SETTING_HUD_BRIGHTNESS);
    ADD_U64("MZD_VEH_SETTING_HUD_TILT", MZD_VEH_SETTING_HUD_TILT);

    ADD_U64("MZD_REGION_UNKNOWN", MZD_REGION_UNKNOWN);
    ADD_U64("MZD_REGION_NORTH_AMERICA", MZD_REGION_NORTH_AMERICA);
    ADD_U64("MZD_REGION_EUROPE", MZD_REGION_EUROPE);
    ADD_U64("MZD_REGION_JAPAN", MZD_REGION_JAPAN);

    ADD_U64("MZD_GUEST_CAP_REVERSE_RENDER", MZD_GUEST_CAP_REVERSE_RENDER);
    ADD_U64("MZD_GUEST_CAP_BOOT_UI", MZD_GUEST_CAP_BOOT_UI);
    ADD_U64("MZD_DRM_YIELD_REVERSE", MZD_DRM_YIELD_REVERSE);
    ADD_U64("MZD_DRM_YIELD_RECOVERY", MZD_DRM_YIELD_RECOVERY);
    ADD_U64("MZD_DRM_YIELD_BOOT_PROMPT", MZD_DRM_YIELD_BOOT_PROMPT);
    ADD_U64("MZD_BT_FLAG_DISCOVERABLE", MZD_BT_FLAG_DISCOVERABLE);
    ADD_U64("MZD_BT_FLAG_PAIRABLE", MZD_BT_FLAG_PAIRABLE);
    ADD_U64("MZD_BT_FLAG_READY", MZD_BT_FLAG_READY);
    ADD_U64("MZD_USB_BUNDLE_FLAG_PRESENT", MZD_USB_BUNDLE_FLAG_PRESENT);
    ADD_U64("MZD_USB_BUNDLE_FLAG_CAN_INSTALL", MZD_USB_BUNDLE_FLAG_CAN_INSTALL);
    ADD_U64("MZD_USB_BUNDLE_FLAG_HAS_INITRAMFS", MZD_USB_BUNDLE_FLAG_HAS_INITRAMFS);
    ADD_U64("MZD_USB_UPDATE_INSTALL", MZD_USB_UPDATE_INSTALL);
    ADD_U64("MZD_USB_UPDATE_TRY", MZD_USB_UPDATE_TRY);
    ADD_U64("MZD_SIM_INJECT_USB_BUNDLE", MZD_SIM_INJECT_USB_BUNDLE);
    ADD_U64("MZD_VOL_ORIGIN_USER_KNOB", MZD_VOL_ORIGIN_USER_KNOB);
    ADD_U64("MZD_VOL_ORIGIN_USER_SWC", MZD_VOL_ORIGIN_USER_SWC);
    ADD_U64("MZD_VOL_ORIGIN_USER_MUTE", MZD_VOL_ORIGIN_USER_MUTE);
    ADD_U64("MZD_VOL_ORIGIN_HW_SYNC", MZD_VOL_ORIGIN_HW_SYNC);
    ADD_U64("MZD_TIME_SRC_UNKNOWN", MZD_TIME_SRC_UNKNOWN);
    ADD_U64("MZD_TIME_SRC_GNSS", MZD_TIME_SRC_GNSS);
    ADD_U64("MZD_TIME_SRC_RTC", MZD_TIME_SRC_RTC);
    ADD_U64("MZD_TIME_SRC_VEHICLE_BUS", MZD_TIME_SRC_VEHICLE_BUS);
    ADD_U64("MZD_TIME_SRC_SIM", MZD_TIME_SRC_SIM);
    ADD_U64("MZD_TIME_FLAG_VALID", MZD_TIME_FLAG_VALID);
    ADD_U64("MZD_TIME_FLAG_HAS_UTC_OFFSET", MZD_TIME_FLAG_HAS_UTC_OFFSET);
    ADD_U64("MZD_TIME_FLAG_HAS_DST_OFFSET", MZD_TIME_FLAG_HAS_DST_OFFSET);
    ADD_U64("MZD_TIME_FLAG_HAS_UNCERTAINTY", MZD_TIME_FLAG_HAS_UNCERTAINTY);
    ADD_U64("MZD_SIM_INJECT_TIME_OBSERVATION", MZD_SIM_INJECT_TIME_OBSERVATION);
    ADD_U64("MZD_SIM_INJECT_POWERTRAIN", MZD_SIM_INJECT_POWERTRAIN);
    ADD_U64("MZD_PT_VALID_RPM", MZD_PT_VALID_RPM);
    ADD_U64("MZD_PT_VALID_PCM_SPEED", MZD_PT_VALID_PCM_SPEED);
    ADD_U64("MZD_PT_VALID_ACCEL_PEDAL", MZD_PT_VALID_ACCEL_PEDAL);
    ADD_U64("MZD_PT_VALID_COOLANT_TEMP", MZD_PT_VALID_COOLANT_TEMP);
    ADD_U64("MZD_PT_VALID_BARO_KPA", MZD_PT_VALID_BARO_KPA);
    ADD_U64("MZD_PT_VALID_ODOMETER_KM", MZD_PT_VALID_ODOMETER_KM);
    ADD_U64("MZD_PT_VALID_AMBIENT_TEMP", MZD_PT_VALID_AMBIENT_TEMP);
    ADD_U64("MZD_PT_VALID_CAN_BATTERY_MV", MZD_PT_VALID_CAN_BATTERY_MV);
    ADD_U64("MZD_PT_VALID_FUEL_LEVEL", MZD_PT_VALID_FUEL_LEVEL);
    ADD_U64("MZD_PT_VALID_STEERING_TORQUE", MZD_PT_VALID_STEERING_TORQUE);
    ADD_U64("MZD_PT_VALID_EPAS_POWER", MZD_PT_VALID_EPAS_POWER);
    ADD_U64("MZD_SIM_INJECT_GNSS_FIX", MZD_SIM_INJECT_GNSS_FIX);
    ADD_U64("MZD_GNSS_FIX_INVALID", MZD_GNSS_FIX_INVALID);
    ADD_U64("MZD_GNSS_FIX_GPS", MZD_GNSS_FIX_GPS);
    ADD_U64("MZD_GNSS_FIX_DGPS", MZD_GNSS_FIX_DGPS);
    ADD_U64("MZD_GNSS_FIX_DEAD_RECKONING", MZD_GNSS_FIX_DEAD_RECKONING);
    ADD_U64("MZD_GNSS_VALID_POS", MZD_GNSS_VALID_POS);
    ADD_U64("MZD_GNSS_VALID_ALT", MZD_GNSS_VALID_ALT);
    ADD_U64("MZD_GNSS_VALID_GEOID", MZD_GNSS_VALID_GEOID);
    ADD_U64("MZD_GNSS_VALID_SPEED", MZD_GNSS_VALID_SPEED);
    ADD_U64("MZD_GNSS_VALID_HEADING", MZD_GNSS_VALID_HEADING);
    ADD_U64("MZD_GNSS_VALID_HDOP", MZD_GNSS_VALID_HDOP);
    ADD_U64("MZD_GNSS_VALID_UTC", MZD_GNSS_VALID_UTC);
    ADD_U64("MZD_GNSS_MAX_NMEA_SENTENCES", MZD_GNSS_MAX_NMEA_SENTENCES);
    ADD_U64("MZD_GNSS_MAX_NMEA_BYTES", MZD_GNSS_MAX_NMEA_BYTES);

    ADD_U64("MZD_HELLO_CAP_BACKUP_CAMERA", MZD_HELLO_CAP_BACKUP_CAMERA);
    ADD_U64("MZD_HELLO_CAP_CARPLAY", MZD_HELLO_CAP_CARPLAY);
    ADD_U64("MZD_HELLO_CAP_TUNER", MZD_HELLO_CAP_TUNER);
    ADD_U64("MZD_HELLO_CAP_HUD_LIVE_TX", MZD_HELLO_CAP_HUD_LIVE_TX);
    ADD_U64("MZD_HELLO_CAP_BOSE_AMP", MZD_HELLO_CAP_BOSE_AMP);
    ADD_U64("MZD_HELLO_CAP_HUD", MZD_HELLO_CAP_HUD);

    /* camera.shm & DMABUF constants */
    ADD_U64("MZD_CAM_SHM_MAGIC", MZD_CAM_SHM_MAGIC);
    ADD_U64("MZD_CAM_SHM_HEADER_SIZE", MZD_CAM_SHM_HEADER_SIZE);
    ADD_U64("MZD_CAM_SHM_PROVIDER_MZD_CAM", MZD_CAM_SHM_PROVIDER_MZD_CAM);
    ADD_U64("MZD_CAM_PIXFMT_RGB565_PINGPONG", MZD_CAM_PIXFMT_RGB565_PINGPONG);
    ADD_U64("MZD_CAM_SHM_SIG_UNKNOWN", MZD_CAM_SHM_SIG_UNKNOWN);
    ADD_U64("MZD_CAM_SHM_SIG_WARMING", MZD_CAM_SHM_SIG_WARMING);
    ADD_U64("MZD_CAM_SHM_SIG_LOCKED", MZD_CAM_SHM_SIG_LOCKED);
    ADD_U64("MZD_CAM_SHM_SLOT0_OFFSET", MZD_CAM_SHM_SLOT0_OFFSET);
    ADD_U64("MZD_CAM_SHM_SLOT_STRIDE_BYTES", MZD_CAM_SHM_SLOT_STRIDE_BYTES);
    ADD_U64("MZD_CAM_SHM_TOTAL_BYTES", MZD_CAM_SHM_TOTAL_BYTES);
    ADD_U64("MZD_FOURCC_RG16", MZD_FOURCC_RG16);
    ADD_U64("MZD_FOURCC_NV12", MZD_FOURCC_NV12);
    ADD_U64("MZD_FOURCC_YU12", MZD_FOURCC_YU12);
    ADD_U64("MZD_PRESENT_FLAG_RIGHT_EDGE_LUMA", MZD_PRESENT_FLAG_RIGHT_EDGE_LUMA);
    ADD_U64("MZD_PRESENT_FLAG_CAM_SIGNAL", MZD_PRESENT_FLAG_CAM_SIGNAL);

    /* simulator-only display.shm constants */
    ADD_U64("MZD_DISPLAY_SHM_MAGIC", MZD_DISPLAY_SHM_MAGIC);
    ADD_U64("MZD_DISPLAY_SHM_VERSION", MZD_DISPLAY_SHM_VERSION);
    ADD_U64("MZD_DISPLAY_SHM_HEADER_SIZE", MZD_DISPLAY_SHM_HEADER_SIZE);
    ADD_U64("MZD_DISPLAY_SHM_WIDTH", MZD_DISPLAY_SHM_WIDTH);
    ADD_U64("MZD_DISPLAY_SHM_HEIGHT", MZD_DISPLAY_SHM_HEIGHT);
    ADD_U64("MZD_DISPLAY_SHM_STRIDE_BYTES", MZD_DISPLAY_SHM_STRIDE_BYTES);
    ADD_U64("MZD_DISPLAY_PIXFMT_XRGB8888", MZD_DISPLAY_PIXFMT_XRGB8888);
    ADD_U64("MZD_DISPLAY_PIXFMT_RGBA8888", MZD_DISPLAY_PIXFMT_RGBA8888);
    ADD_U64("MZD_DISPLAY_SHM_SLOT0_OFFSET", MZD_DISPLAY_SHM_SLOT0_OFFSET);
    ADD_U64("MZD_DISPLAY_SHM_SLOT_STRIDE_BYTES", MZD_DISPLAY_SHM_SLOT_STRIDE_BYTES);
    ADD_U64("MZD_DISPLAY_SHM_TOTAL_BYTES", MZD_DISPLAY_SHM_TOTAL_BYTES);

    /* Struct sizes, alignments & key offsets */
    ADD_U64("sizeof_state_shm", sizeof(struct mzd_state_shm));
    ADD_U64("alignof_state_shm", MZD_ALIGNOF(struct mzd_state_shm));
    ADD_U64("off_state_seq", offsetof(struct mzd_state_shm, seq));
    ADD_U64("off_state_flags", offsetof(struct mzd_state_shm, flags));
    ADD_U64("off_state_mono_ms", offsetof(struct mzd_state_shm, mono_ms));
    ADD_U64("off_state_battery_mv", offsetof(struct mzd_state_shm, battery_mv));
    ADD_U64("off_state_steering", offsetof(struct mzd_state_shm, steering_deg_x10));
    ADD_U64("off_state_volume", offsetof(struct mzd_state_shm, volume));
    ADD_U64("off_state_boot_phase", offsetof(struct mzd_state_shm, boot_phase));
    ADD_U64("off_state_power_phase", offsetof(struct mzd_state_shm, power_phase));
    ADD_U64("off_state_reserved", offsetof(struct mzd_state_shm, _reserved));

    ADD_U64("sizeof_input_event", sizeof(struct mzd_input_event));
    ADD_U64("off_input_kind", offsetof(struct mzd_input_event, kind));
    ADD_U64("off_input_flags", offsetof(struct mzd_input_event, flags));
    ADD_U64("off_input_x", offsetof(struct mzd_input_event, x));
    ADD_U64("off_input_seq", offsetof(struct mzd_input_event, seq));

    ADD_U64("sizeof_hal_hdr", sizeof(struct mzd_hal_hdr));
    ADD_U64("off_hal_op", offsetof(struct mzd_hal_hdr, op));
    ADD_U64("off_hal_flags", offsetof(struct mzd_hal_hdr, flags));
    ADD_U64("off_hal_status", offsetof(struct mzd_hal_hdr, status));
    ADD_U64("off_hal_id", offsetof(struct mzd_hal_hdr, id));
    ADD_U64("off_hal_payload_len", offsetof(struct mzd_hal_hdr, payload_len));

    ADD_U64("sizeof_cam_shm_hdr", sizeof(struct mzd_cam_shm_hdr));
    ADD_U64("off_cam_provider_kind", offsetof(struct mzd_cam_shm_hdr, provider_kind));
    ADD_U64("off_cam_demand", offsetof(struct mzd_cam_shm_hdr, demand));
    ADD_U64("off_cam_signal_state", offsetof(struct mzd_cam_shm_hdr, camera_signal_state));
    ADD_U64("off_cam_active_slot", offsetof(struct mzd_cam_shm_hdr, active_slot));
    ADD_U64("off_cam_pixel_format", offsetof(struct mzd_cam_shm_hdr, pixel_format));
    ADD_U64("off_cam_slot_stride", offsetof(struct mzd_cam_shm_hdr, slot_stride_bytes));

    ADD_U64("sizeof_evt_hello", sizeof(struct mzd_evt_hello));
    ADD_U64("sizeof_evt_volume_ui", sizeof(struct mzd_evt_volume_ui));
    ADD_U64("sizeof_evt_yield_drm", sizeof(struct mzd_evt_yield_drm));
    ADD_U64("sizeof_evt_flight_recorder", sizeof(struct mzd_evt_flight_recorder));
    ADD_U64("sizeof_evt_time_observation", sizeof(struct mzd_evt_time_observation));
    ADD_U64("sizeof_evt_usb_bundle_ready", sizeof(struct mzd_evt_usb_bundle_ready));
    ADD_U64("sizeof_evt_powertrain", sizeof(struct mzd_evt_powertrain));
    ADD_U64("sizeof_evt_gnss_fix", sizeof(struct mzd_evt_gnss_fix));
    ADD_U64("sizeof_cmd_usb_update", sizeof(struct mzd_cmd_usb_update));
    ADD_U64("sizeof_cmd_night_trim", sizeof(struct mzd_cmd_night_trim));
    ADD_U64("sizeof_cmd_set_backlight_scale", sizeof(mzd_cmd_set_backlight_scale_t));
    ADD_U64("off_cmd_backlight_scale_pct", offsetof(mzd_cmd_set_backlight_scale_t, scale_pct));
    ADD_U64("off_cmd_backlight_ramp_ms", offsetof(mzd_cmd_set_backlight_scale_t, ramp_ms));
    ADD_U64("sizeof_cmd_radio_coex", sizeof(struct mzd_cmd_radio_coex));
    ADD_U64("sizeof_cmd_guest_ready", sizeof(struct mzd_cmd_guest_ready));
    ADD_U64("sizeof_setting_payload", sizeof(struct mzd_setting_payload));
    ADD_U64("sizeof_dmabuf_reg_v1", sizeof(struct mzd_dmabuf_reg_v1));
    ADD_U64("sizeof_dmabuf_reg_v2", sizeof(struct mzd_dmabuf_reg_v2));
    ADD_U64("sizeof_dmabuf_present", sizeof(struct mzd_dmabuf_present));
    ADD_U64("sizeof_dmabuf_stop", sizeof(struct mzd_dmabuf_stop));
    ADD_U64("sizeof_dmabuf_release", sizeof(struct mzd_dmabuf_release));

    ADD_U64("sizeof_display_shm_hdr", sizeof(struct mzd_display_shm_hdr));
    ADD_U64("alignof_display_shm_hdr", MZD_ALIGNOF(struct mzd_display_shm_hdr));
    ADD_U64("off_display_seq", offsetof(struct mzd_display_shm_hdr, seq));
    ADD_U64("off_display_width", offsetof(struct mzd_display_shm_hdr, width));
    ADD_U64("off_display_height", offsetof(struct mzd_display_shm_hdr, height));
    ADD_U64("off_display_stride", offsetof(struct mzd_display_shm_hdr, stride_bytes));
    ADD_U64("off_display_pixfmt", offsetof(struct mzd_display_shm_hdr, pixel_format));
    ADD_U64("off_display_active_slot", offsetof(struct mzd_display_shm_hdr, active_slot));
    ADD_U64("off_display_slot_stride", offsetof(struct mzd_display_shm_hdr, slot_stride_bytes));
    ADD_U64("off_display_reserved", offsetof(struct mzd_display_shm_hdr, _reserved));

#undef ADD_U64
    emit_record("constants", text, pos);
}

static void emit_raw_structs(const char *live_shm_path, const char *live_disp_path) {
    /* 1. struct mzd_state_shm + C11 inline mzd_state_shm_read() seqlock verification */
    struct mzd_state_shm shm;
    memset(&shm, 0, sizeof(shm));
    shm.magic[0] = 'M';
    shm.magic[1] = 'Z';
    shm.magic[2] = 'D';
    shm.magic[3] = 'S';
    shm.version = MZD_STATE_VERSION;
    shm.size_bytes = MZD_STATE_SIZE_BYTES;
    shm.seq = 42u;
    shm.flags = MZD_FLAG_REVERSE_ACTIVE | MZD_FLAG_ACC_ON | MZD_FLAG_BOSE_AMP
              | MZD_FLAG_HAL_READY | MZD_FLAG_GUEST_READY | MZD_FLAG_BT_PAIRING_ACTIVE
              | MZD_FLAG_CRASH_RECOVERY | MZD_FLAG_POWER_HOLD_ACTIVE | MZD_FLAG_BATTERY_FRESH
              | MZD_FLAG_LIVE_USB;
    shm.mono_ms = UINT64_C(0x0102030405060708);
    shm.battery_mv = 14125u;
    shm.speed_kph_x10 = 645u;
    shm.steering_deg_x10 = (int16_t)-245;
    shm.backlight_pct = 72u;
    shm.scrim_alpha = 18u;
    shm.volume = 23u;
    shm.max_volume = 63u;
    shm.active_stream = MZD_STREAM_NAV;
    shm.gear = MZD_GEAR_REVERSE;
    shm.ignition = MZD_IGN_RUN;
    shm.camera_sig_state = MZD_CAM_SIG_LOCKED;
    shm.boot_phase = MZD_BOOT_NORMAL_MODE;
    shm.power_phase = MZD_POWER_PHASE_POWER_HOLD;

    struct mzd_state_shm copy;
    memset(&copy, 0xAA, sizeof(copy));
    if (!mzd_state_shm_read(&shm, &copy)) {
        fprintf(stderr, "mzd_state_shm_read failed on local struct\n");
        exit(5);
    }
    emit_record("state_shm", &copy, sizeof(copy));

    /* Live mmap read of a Rust-written StateShmWriter file via C11 mzd_state_shm_read() */
    if (live_shm_path != NULL && live_shm_path[0] != '\0') {
        int fd = open(live_shm_path, O_RDONLY | O_NOFOLLOW);
        if (fd < 0) {
            perror("open(live_shm_path)");
            exit(6);
        }
        const struct mzd_state_shm *mapped = (const struct mzd_state_shm *)mmap(
            NULL, sizeof(struct mzd_state_shm), PROT_READ, MAP_SHARED, fd, 0);
        close(fd);
        if (mapped == MAP_FAILED) {
            perror("mmap(live_shm_path)");
            exit(7);
        }
        struct mzd_state_shm live_copy;
        memset(&live_copy, 0, sizeof(live_copy));
        if (!mzd_state_shm_read(mapped, &live_copy)) {
            fprintf(stderr, "mzd_state_shm_read failed on Rust-written shm file\n");
            exit(8);
        }
        munmap((void *)(uintptr_t)mapped, sizeof(struct mzd_state_shm));
        emit_record("live_state_shm", &live_copy, sizeof(live_copy));
    }

    /* 2. struct mzd_input_event (commander rotary + touch) */
    struct mzd_input_event rot;
    memset(&rot, 0, sizeof(rot));
    rot.ts_ms = 987654u;
    rot.kind = MZD_INPUT_KIND_ROTARY;
    rot.code = MZD_ROTARY_COMMANDER;
    rot.phase = 0u;
    rot.flags = MZD_INPUT_FLAG_REVERSE_ACTIVE | MZD_INPUT_FLAG_SIM;
    rot.x = (int16_t)-3;
    rot.y = 0;
    rot.seq = 12345u;
    emit_record("input_rotary", &rot, sizeof(rot));

    struct mzd_input_event touch;
    memset(&touch, 0, sizeof(touch));
    touch.ts_ms = 112233u;
    touch.kind = MZD_INPUT_KIND_TOUCH;
    touch.code = 2u;
    touch.phase = MZD_PHASE_MOVE;
    touch.flags = MZD_INPUT_FLAG_WAKE_CONSUMED;
    touch.x = 612;
    touch.y = 319;
    touch.seq = 77u;
    emit_record("input_touch", &touch, sizeof(touch));

    /* 3. struct mzd_cam_shm_hdr */
    struct mzd_cam_shm_hdr cam;
    memset(&cam, 0, sizeof(cam));
    cam.magic = MZD_CAM_SHM_MAGIC;
    cam.active = 1u;
    cam.frame_seq = 88u;
    cam.width = 720u;
    cam.height = 480u;
    cam.fps_x10 = 600u;
    cam.provider_kind = MZD_CAM_SHM_PROVIDER_MZD_CAM;
    cam.demand = 1u;
    cam.direct_fb = 0u;
    cam.camera_signal_state = MZD_CAM_SHM_SIG_LOCKED;
    cam.active_slot = 1u;
    cam.pixel_format = MZD_CAM_PIXFMT_RGB565_PINGPONG;
    cam.slot_stride_bytes = MZD_CAM_SHM_SLOT_STRIDE_BYTES;
    emit_record("cam_shm_hdr", &cam, sizeof(cam));

    /* 4. All 5 DMABUF wire structs */
    struct mzd_dmabuf_reg_v1 reg1 = {
        MZD_DMABUF_CMD_REGISTER_V1, 6u, 800u, 480u, 800u, 384000u, 0u, 800u, 576000u
    };
    struct mzd_dmabuf_reg_v2 reg2 = {
        MZD_DMABUF_CMD_REGISTER_V2, 4u, 800u, 480u, 1600u, 0u, 0u, 0u, 768000u, MZD_FOURCC_RG16
    };
    struct mzd_dmabuf_present pres = {
        MZD_DMABUF_CMD_PRESENT, 2u, 4096u, 600u, MZD_PRESENT_FLAG_CAM_SIGNAL | MZD_CAM_SIG_LOCKED
    };
    struct mzd_dmabuf_stop stop = { MZD_DMABUF_CMD_STOP };
    struct mzd_dmabuf_release rel = { MZD_DMABUF_CMD_RELEASE, 3u };
    emit_record("dmabuf_reg_v1", &reg1, sizeof(reg1));
    emit_record("dmabuf_reg_v2", &reg2, sizeof(reg2));
    emit_record("dmabuf_present", &pres, sizeof(pres));
    emit_record("dmabuf_stop", &stop, sizeof(stop));
    emit_record("dmabuf_release", &rel, sizeof(rel));

    /* 5. struct mzd_display_shm_hdr + live C11 present -> Rust read_latest_xrgb verification */
    struct mzd_display_shm_hdr disp;
    memset(&disp, 0, sizeof(disp));
    disp.magic = MZD_DISPLAY_SHM_MAGIC;
    disp.version = MZD_DISPLAY_SHM_VERSION;
    disp.size_bytes = MZD_DISPLAY_SHM_HEADER_SIZE;
    disp.seq = 6u;
    disp.flags = 0u;
    disp.width = MZD_DISPLAY_SHM_WIDTH;
    disp.height = MZD_DISPLAY_SHM_HEIGHT;
    disp.stride_bytes = MZD_DISPLAY_SHM_STRIDE_BYTES;
    disp.pixel_format = MZD_DISPLAY_PIXFMT_RGBA8888;
    disp.active_slot = 1u;
    disp.slot_stride_bytes = MZD_DISPLAY_SHM_SLOT_STRIDE_BYTES;
    emit_record("display_shm_hdr", &disp, sizeof(disp));

    if (live_disp_path != NULL && live_disp_path[0] != '\0') {
        int dfd = open(live_disp_path, O_RDWR | O_NOFOLLOW);
        if (dfd < 0) {
            perror("open(live_disp_path)");
            exit(9);
        }
        struct mzd_display_shm_hdr *dh = (struct mzd_display_shm_hdr *)mmap(
            NULL, MZD_DISPLAY_SHM_TOTAL_BYTES, PROT_READ | PROT_WRITE, MAP_SHARED, dfd, 0);
        close(dfd);
        if (dh == MAP_FAILED) {
            perror("mmap(live_disp_path)");
            exit(10);
        }
        uint32_t slot = mzd_display_shm_back_slot(dh);
        uint8_t *px = (uint8_t *)mzd_display_shm_slot_ptr(dh, slot);
        /* Write RGBA8888 pixels: pixel 0 = (0x11, 0x22, 0x33, 0xFF), last = (0xCA, 0xFE, 0x42, 0xFF) */
        px[0] = 0x11u; px[1] = 0x22u; px[2] = 0x33u; px[3] = 0xFFu;
        size_t last = (size_t)MZD_DISPLAY_SHM_SLOT_STRIDE_BYTES - 4u;
        px[last + 0u] = 0xCAu; px[last + 1u] = 0xFEu; px[last + 2u] = 0x42u; px[last + 3u] = 0xFFu;
        (void)mzd_display_shm_present(dh, slot, MZD_DISPLAY_PIXFMT_RGBA8888);
        munmap(dh, MZD_DISPLAY_SHM_TOTAL_BYTES);
    }
}

static void emit_hal_events(void) {
    uint8_t p[1024];
    size_t pos;

    /* 0x0001 EvtHello (40 B fixed + TLVs) */
    pos = 0u;
    struct mzd_evt_hello hello;
    memset(&hello, 0, sizeof(hello));
    hello.display_w = 800u;
    hello.display_h = 480u;
    hello.caps_flags = MZD_HELLO_CAP_BACKUP_CAMERA | MZD_HELLO_CAP_TUNER
                     | MZD_HELLO_CAP_BOSE_AMP | MZD_HELLO_CAP_HUD;
    hello.hud_support = MZD_CAP_OPT_IN_EXPERIMENTAL;
    hello.max_volume = 63u;
    hello.storage_backing = MZD_STORAGE_BOOT1;
    hello.region = MZD_REGION_NORTH_AMERICA;
    hello.verified_eq_mask = (1u << MZD_EQ_BASS) | (1u << MZD_EQ_TREBLE);
    hello.quota_bytes = UINT64_C(33554432);
    hello.boot1_bytes = UINT64_C(16777216);
    hello.verified_bcm_mask = (1u << MZD_VEH_SETTING_WALK_AWAY_LOCK)
                            | (1u << MZD_VEH_SETTING_HUD_TILT);
    buf_append(p, sizeof(p), &pos, &hello, sizeof(hello));
    buf_push_tlv_str(p, sizeof(p), &pos, MZD_TLV_BOARD_ID, "mazda3-gen1");
    buf_push_tlv_str(p, sizeof(p), &pos, MZD_TLV_GUEST_STORAGE_PATH, "/var/lib/mzd/guest/demo");

    struct mzd_tlv_eq_desc eqd;
    memset(&eqd, 0, sizeof(eqd));
    eqd.param = MZD_EQ_BASS;
    eqd.support = MZD_CAP_VERIFIED;
    eqd.min = (int8_t)-6;
    eqd.max = (int8_t)6;
    eqd.def_val = 0;
    eqd.live_tx = 1u;
    buf_push_tlv(p, sizeof(p), &pos, MZD_TLV_AUDIO_EQ_DESC, &eqd, sizeof(eqd));

    uint8_t vsbuf[64];
    size_t vpos = 0u;
    struct mzd_tlv_veh_setting_desc_hdr vsh;
    memset(&vsh, 0, sizeof(vsh));
    vsh.support = MZD_CAP_VERIFIED;
    vsh.value_kind = MZD_SETTING_KIND_BOOL;
    vsh.live_tx = 1u;
    vsh.key_id = MZD_VEH_SETTING_WALK_AWAY_LOCK;
    buf_append(vsbuf, sizeof(vsbuf), &vpos, &vsh, sizeof(vsh));
    const char *wal_key = "walk_away_lock";
    buf_append(vsbuf, sizeof(vsbuf), &vpos, wal_key, strlen(wal_key));
    buf_push_tlv(p, sizeof(p), &pos, MZD_TLV_VEH_SETTING_DESC, vsbuf, vpos);
    emit_hal_frame("evt_hello", MZD_OP_EVT_HELLO, MZD_HAL_FLAG_EVENT, 0u, 0u, p, pos);

    /* 0x0002 EvtReverse */
    struct mzd_evt_reverse rev = { 1u, MZD_REV_SRC_GPIO, { 0u, 0u } };
    emit_hal_frame("evt_reverse", MZD_OP_EVT_REVERSE, MZD_HAL_FLAG_EVENT, 0u, 0u,
                   (const uint8_t *)&rev, sizeof(rev));

    /* 0x0003 EvtCamera */
    struct mzd_evt_camera cam = { MZD_CAM_SIG_LOCKED, MZD_VID_STD_NTSC, 1u, 0u };
    emit_hal_frame("evt_camera", MZD_OP_EVT_CAMERA, MZD_HAL_FLAG_EVENT, 0u, 0u,
                   (const uint8_t *)&cam, sizeof(cam));

    /* 0x0004 EvtAudio + EQ_ENTRY TLV */
    pos = 0u;
    struct mzd_evt_audio aud;
    memset(&aud, 0, sizeof(aud));
    aud.active_stream = MZD_STREAM_NAV;
    aud.latched_stream = MZD_STREAM_NAV;
    aud.volume = 28u;
    aud.media_volume = 22u;
    aud.nav_volume = 28u;
    aud.call_volume = 35u;
    aud.max_volume = 63u;
    aud.flags = (1u << 0) | (1u << 1) | (1u << 3); /* muted | ducked | bose */
    buf_append(p, sizeof(p), &pos, &aud, sizeof(aud));
    uint8_t eq_entry[4] = { MZD_EQ_BASS, (uint8_t)(int8_t)-3, 0u, 0u };
    buf_push_tlv(p, sizeof(p), &pos, MZD_TLV_EQ_ENTRY, eq_entry, sizeof(eq_entry));
    emit_hal_frame("evt_audio", MZD_OP_EVT_AUDIO, MZD_HAL_FLAG_EVENT, 0u, 0u, p, pos);

    /* 0x0005 EvtDisplay + LAST_WAKE TLV */
    pos = 0u;
    struct mzd_evt_display disp;
    memset(&disp, 0, sizeof(disp));
    disp.backlight_pct = 45u;
    disp.scrim_alpha = 120u;
    disp.flags = (1u << 0) | (1u << 2); /* night | drm_failover */
    buf_append(p, sizeof(p), &pos, &disp, sizeof(disp));
    buf_push_tlv_str(p, sizeof(p), &pos, MZD_TLV_LAST_WAKE, "commander");
    emit_hal_frame("evt_display", MZD_OP_EVT_DISPLAY, MZD_HAL_FLAG_EVENT, 0u, 0u, p, pos);

    /* 0x0006 EvtPower */
    struct mzd_evt_power pwr;
    memset(&pwr, 0, sizeof(pwr));
    pwr.ignition = MZD_IGN_RUN;
    pwr.flags = (1u << 0) | (1u << 3) | (1u << 4) | (1u << 5); /* acc_on | quiescing | power_hold | battery_fresh */
    pwr.battery_mv = 13950u;
    pwr.power_phase = MZD_POWER_PHASE_QUIESCING;
    emit_hal_frame("evt_power", MZD_OP_EVT_POWER, MZD_HAL_FLAG_EVENT, 0u, 0u,
                   (const uint8_t *)&pwr, sizeof(pwr));

    /* 0x0007 EvtDoorUnlockWake */
    emit_hal_frame("evt_door_unlock", MZD_OP_EVT_DOOR_UNLOCK_WAKE, MZD_HAL_FLAG_EVENT, 0u, 0u,
                   NULL, 0u);

    /* 0x0008 EvtShutdownRequested */
    struct mzd_evt_shutdown sd;
    memset(&sd, 0, sizeof(sd));
    sd.reason = MZD_SHUTDOWN_ACC_OFF;
    sd.deadline_ms = MZD_GUEST_QUIESCE_BUDGET_MS;
    emit_hal_frame("evt_shutdown", MZD_OP_EVT_SHUTDOWN_REQUESTED, MZD_HAL_FLAG_EVENT, 0u, 0u,
                   (const uint8_t *)&sd, sizeof(sd));

    /* 0x0009 EvtWatchdogHeartbeat */
    struct mzd_evt_watchdog wdi;
    memset(&wdi, 0, sizeof(wdi));
    wdi.seq = 9001u;
    wdi.uptime_ms = UINT64_C(1234567890);
    emit_hal_frame("evt_watchdog", MZD_OP_EVT_WATCHDOG_HEARTBEAT, MZD_HAL_FLAG_EVENT, 0u, 0u,
                   (const uint8_t *)&wdi, sizeof(wdi));

    /* 0x000A EvtVehicle */
    struct mzd_evt_vehicle veh;
    memset(&veh, 0, sizeof(veh));
    veh.speed_kph_x10 = 1042u;
    veh.steering_deg_x10 = (int16_t)-135;
    veh.gear = MZD_GEAR_DRIVE;
    veh.dimmer_level = 6u;
    veh.flags = (1u << 1); /* night_mode */
    emit_hal_frame("evt_vehicle", MZD_OP_EVT_VEHICLE, MZD_HAL_FLAG_EVENT, 0u, 0u,
                   (const uint8_t *)&veh, sizeof(veh));

    /* 0x000B EvtTuner + STATION_NAME / RADIO_TEXT / PTY_TEXT */
    pos = 0u;
    struct mzd_evt_tuner tun;
    memset(&tun, 0, sizeof(tun));
    tun.freq_khz = 89900u;
    tun.band = MZD_BAND_FM;
    tun.signal = 84u;
    tun.hd_subchannel = 2u;
    tun.flags = 1u; /* stereo */
    buf_append(p, sizeof(p), &pos, &tun, sizeof(tun));
    buf_push_tlv_str(p, sizeof(p), &pos, MZD_TLV_STATION_NAME, "WORT");
    buf_push_tlv_str(p, sizeof(p), &pos, MZD_TLV_RADIO_TEXT, "Jazz Evening");
    buf_push_tlv_str(p, sizeof(p), &pos, MZD_TLV_PTY_TEXT, "Public");
    emit_hal_frame("evt_tuner", MZD_OP_EVT_TUNER, MZD_HAL_FLAG_EVENT, 0u, 0u, p, pos);

    /* 0x000C EvtBluetooth + BT_ADAPTER_NAME / BT_DEVICE / BT_FAULT */
    pos = 0u;
    struct mzd_evt_bluetooth bt;
    memset(&bt, 0, sizeof(bt));
    bt.remaining_s = 120u;
    bt.flags = (uint8_t)(MZD_BT_FLAG_DISCOVERABLE | MZD_BT_FLAG_PAIRABLE | MZD_BT_FLAG_READY);
    buf_append(p, sizeof(p), &pos, &bt, sizeof(bt));
    buf_push_tlv_str(p, sizeof(p), &pos, MZD_TLV_BT_ADAPTER_NAME, "Mazda");
    const char *addr = "AA:BB:CC:DD:EE:FF";
    const char *dname = "Phone";
    uint8_t drec[64];
    size_t dpos = 0u;
    drec[dpos++] = 1u; /* connected */
    drec[dpos++] = (uint8_t)strlen(addr);
    uint16_t dname_len = (uint16_t)strlen(dname);
    drec[dpos++] = (uint8_t)(dname_len & 0xFFu);
    drec[dpos++] = (uint8_t)((dname_len >> 8) & 0xFFu);
    memcpy(drec + dpos, addr, strlen(addr));
    dpos += strlen(addr);
    memcpy(drec + dpos, dname, strlen(dname));
    dpos += strlen(dname);
    buf_push_tlv(p, sizeof(p), &pos, MZD_TLV_BT_DEVICE, drec, dpos);
    buf_push_tlv_str(p, sizeof(p), &pos, MZD_TLV_BT_FAULT, "none");
    emit_hal_frame("evt_bluetooth", MZD_OP_EVT_BLUETOOTH, MZD_HAL_FLAG_EVENT, 0u, 0u, p, pos);

    /* 0x000D EvtBtSspRequest */
    pos = 0u;
    struct mzd_evt_bt_ssp ssp = { 654321u };
    buf_append(p, sizeof(p), &pos, &ssp, sizeof(ssp));
    buf_push_tlv_str(p, sizeof(p), &pos, MZD_TLV_BT_ADDRESS, "11:22:33:44:55:66");
    buf_push_tlv_str(p, sizeof(p), &pos, MZD_TLV_BT_NAME, "DriverPhone");
    emit_hal_frame("evt_bt_ssp_req", MZD_OP_EVT_BT_SSP_REQUEST, MZD_HAL_FLAG_EVENT, 0u, 0u, p, pos);

    /* 0x000E EvtBtSspCleared */
    emit_hal_frame("evt_bt_ssp_cleared", MZD_OP_EVT_BT_SSP_CLEARED, MZD_HAL_FLAG_EVENT, 0u, 0u,
                   NULL, 0u);

    /* 0x000F EvtVehicleSetting (typed HudTilt = 10, negative i32) */
    pos = 0u;
    struct mzd_setting_payload vs;
    memset(&vs, 0, sizeof(vs));
    vs.value_kind = MZD_SETTING_KIND_INT;
    vs.key_id = MZD_VEH_SETTING_HUD_TILT;
    vs.value_i32 = -2;
    buf_append(p, sizeof(p), &pos, &vs, sizeof(vs));
    buf_push_tlv_str(p, sizeof(p), &pos, MZD_TLV_SETTING_KEY, "hud_tilt");
    emit_hal_frame("evt_vehicle_setting", MZD_OP_EVT_VEHICLE_SETTING, MZD_HAL_FLAG_EVENT, 0u, 0u,
                   p, pos);

    /* 0x0010 EvtLifecycle */
    struct mzd_evt_lifecycle lc;
    memset(&lc, 0, sizeof(lc));
    lc.storage = MZD_STORAGE_REMOVABLE;
    lc.interlock_block = MZD_INTERLOCK_NOT_PARKED;
    lc.flags = (1u << 0) | (1u << 2);
    emit_hal_frame("evt_lifecycle", MZD_OP_EVT_LIFECYCLE, MZD_HAL_FLAG_EVENT, 0u, 0u,
                   (const uint8_t *)&lc, sizeof(lc));

    /* 0x0011 EvtVolumeUi (8 B) */
    struct mzd_evt_volume_ui vui;
    memset(&vui, 0, sizeof(vui));
    vui.display_stream = MZD_STREAM_MEDIA;
    vui.latched_stream = MZD_STREAM_NAV;
    vui.level = 19u;
    vui.max_level = 63u;
    vui.music_muted = 1u;
    vui.user_initiated = 1u;
    vui.event_origin = MZD_VOL_ORIGIN_USER_MUTE;
    emit_hal_frame("evt_volume_ui", MZD_OP_EVT_VOLUME_UI, MZD_HAL_FLAG_EVENT, 0u, 0u,
                   (const uint8_t *)&vui, sizeof(vui));

    /* 0x0012 EvtYieldDrmMaster (4 B) */
    struct mzd_evt_yield_drm yd;
    memset(&yd, 0, sizeof(yd));
    yd.reason = MZD_DRM_YIELD_REVERSE;
    yd.deadline_ms = 150u;
    emit_hal_frame("evt_yield_drm", MZD_OP_EVT_YIELD_DRM_MASTER, MZD_HAL_FLAG_EVENT, 0u, 0u,
                   (const uint8_t *)&yd, sizeof(yd));

    /* 0x0013 EvtFlightRecorder (12 B + FLIGHT_LOG TLV) */
    pos = 0u;
    struct mzd_evt_flight_recorder fr;
    memset(&fr, 0, sizeof(fr));
    fr.chunk_index = 0u;
    fr.total_chunks = 2u;
    fr.total_entries = 128u;
    fr.dropped_entries = 4u;
    buf_append(p, sizeof(p), &pos, &fr, sizeof(fr));
    buf_push_tlv_str(p, sizeof(p), &pos, MZD_TLV_FLIGHT_LOG, "100ms rev=1\n104ms drm_failover=1\n");
    emit_hal_frame("evt_flight_recorder", MZD_OP_EVT_FLIGHT_RECORDER, MZD_HAL_FLAG_EVENT, 0u, 0u,
                   p, pos);

    /* 0x0014 EvtTimeObservation (32 B, valid with offset + DST + uncertainty) */
    struct mzd_evt_time_observation tobs;
    memset(&tobs, 0, sizeof(tobs));
    tobs.utc_ms = INT64_C(1765315200000);
    tobs.observed_mono_ms = UINT64_C(12340);
    tobs.uncertainty_ms = 250u;
    tobs.utc_offset_min = (int16_t)-360;
    tobs.dst_offset_min = (int16_t)60;
    tobs.source = MZD_TIME_SRC_GNSS;
    tobs.flags = MZD_TIME_FLAG_VALID | MZD_TIME_FLAG_HAS_UTC_OFFSET
               | MZD_TIME_FLAG_HAS_DST_OFFSET | MZD_TIME_FLAG_HAS_UNCERTAINTY;
    emit_hal_frame("evt_time_observation", MZD_OP_EVT_TIME_OBSERVATION, MZD_HAL_FLAG_EVENT, 0u, 0u,
                   (const uint8_t *)&tobs, sizeof(tobs));

    /* 0x0012 EvtYieldDrmMaster (BootPrompt, 500 ms) */
    struct mzd_evt_yield_drm yd_bp = { MZD_DRM_YIELD_BOOT_PROMPT, 0u, MZD_BOOT_PROMPT_YIELD_TIMEOUT_MS };
    emit_hal_frame("evt_yield_drm_boot_prompt", MZD_OP_EVT_YIELD_DRM_MASTER, MZD_HAL_FLAG_EVENT, 0u, 0u,
                   (const uint8_t *)&yd_bp, sizeof(yd_bp));

    /* 0x0015 EvtUsbBundleReady (present with TLVs + absent 16 B) */
    pos = 0u;
    struct mzd_evt_usb_bundle_ready ub;
    memset(&ub, 0, sizeof(ub));
    ub.flags = MZD_USB_BUNDLE_FLAG_PRESENT | MZD_USB_BUNDLE_FLAG_CAN_INSTALL | MZD_USB_BUNDLE_FLAG_HAS_INITRAMFS;
    ub.schema = 1u;
    ub.kernel_bytes = 4123456u;
    ub.initramfs_bytes = 5123456u;
    ub.total_bytes = 9292590u;
    buf_append(p, sizeof(p), &pos, &ub, sizeof(ub));
    buf_push_tlv_str(p, sizeof(p), &pos, MZD_TLV_BUNDLE_NAME, "Greenlight");
    buf_push_tlv_str(p, sizeof(p), &pos, MZD_TLV_BUNDLE_VERSION, "0.5.0");
    buf_push_tlv_str(p, sizeof(p), &pos, MZD_TLV_BUNDLE_BOARD, "mazda-gen1-imx6q");
    buf_push_tlv_str(p, sizeof(p), &pos, MZD_TLV_BUNDLE_SHA256,
                     "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef");
    buf_push_tlv_str(p, sizeof(p), &pos, MZD_TLV_BUNDLE_PATH, "/run/mzd/usb-bundle/sda1");
    emit_hal_frame("evt_usb_bundle_ready", MZD_OP_EVT_USB_BUNDLE_READY, MZD_HAL_FLAG_EVENT, 0u, 0u, p, pos);

    struct mzd_evt_usb_bundle_ready ub_absent;
    memset(&ub_absent, 0, sizeof(ub_absent));
    emit_hal_frame("evt_usb_bundle_removed", MZD_OP_EVT_USB_BUNDLE_READY, MZD_HAL_FLAG_EVENT, 0u, 0u,
                   (const uint8_t *)&ub_absent, sizeof(ub_absent));

    /* 0x0016 EvtPowertrain (32 B fixed C-ABI with valid_mask) */
    struct mzd_evt_powertrain pt;
    memset(&pt, 0, sizeof(pt));
    pt.valid_mask = MZD_PT_VALID_RPM | MZD_PT_VALID_PCM_SPEED | MZD_PT_VALID_ACCEL_PEDAL
                  | MZD_PT_VALID_COOLANT_TEMP | MZD_PT_VALID_BARO_KPA
                  | MZD_PT_VALID_ODOMETER_KM | MZD_PT_VALID_AMBIENT_TEMP
                  | MZD_PT_VALID_CAN_BATTERY_MV | MZD_PT_VALID_FUEL_LEVEL
                  | MZD_PT_VALID_STEERING_TORQUE | MZD_PT_VALID_EPAS_POWER;
    pt.odometer_km = 123456u;
    pt.engine_rpm = 1478u;
    pt.pcm_speed_kph_x100 = 2506u;
    pt.accel_pedal_raw = 145u;
    pt.baro_kpa = 98u;
    pt.can_battery_mv = 14500u;
    pt.coolant_temp_c = (int16_t)85;
    pt.ambient_temp_c = (int16_t)-2;
    pt.fuel_level_raw = 60u;
    pt.steering_torque = (int8_t)-30;
    pt.epas_assist_power = 15u;
    emit_hal_frame("evt_powertrain", MZD_OP_EVT_POWERTRAIN, MZD_HAL_FLAG_EVENT, 0u, 0u,
                   (const uint8_t *)&pt, sizeof(pt));

    /* 0x0017 EvtGnssFix (48 B fixed C-ABI + verified NMEA_SENTENCE TLVs) */
    pos = 0u;
    struct mzd_evt_gnss_fix gf;
    memset(&gf, 0, sizeof(gf));
    gf.observed_mono_ms = 42500ull;
    gf.utc_ms = 1775845797000ll;
    gf.valid_mask = MZD_GNSS_VALID_POS | MZD_GNSS_VALID_ALT | MZD_GNSS_VALID_GEOID
                  | MZD_GNSS_VALID_SPEED | MZD_GNSS_VALID_HEADING | MZD_GNSS_VALID_HDOP
                  | MZD_GNSS_VALID_UTC;
    gf.lat_e7 = 342402940;
    gf.lon_e7 = -778816837;
    gf.alt_mm = 12340;
    gf.geoid_sep_mm = -33800;
    gf.speed_cm_s = 643u;
    gf.heading_mdeg = 180250u;
    gf.hdop_e2 = 125u;
    gf.fix_quality = MZD_GNSS_FIX_GPS;
    gf.satellites = 9u;
    buf_append(p, sizeof(p), &pos, &gf, sizeof(gf));
    buf_push_tlv_str(p, sizeof(p), &pos, MZD_TLV_NMEA_SENTENCE,
                     "$GPGGA,182957.000,3414.41764,N,07752.90102,W,1,09,1.25,12.34,M,-33.80,M,,*6F");
    buf_push_tlv_str(p, sizeof(p), &pos, MZD_TLV_NMEA_SENTENCE,
                     "$GPRMC,182957.000,A,3414.41764,N,07752.90102,W,12.50,180.25,100426,,,A*4A");
    buf_push_tlv_str(p, sizeof(p), &pos, MZD_TLV_NMEA_SENTENCE,
                     "$GPVTG,180.25,T,,M,12.50,N,23.15,K,A*30");
    emit_hal_frame("evt_gnss_fix", MZD_OP_EVT_GNSS_FIX, MZD_HAL_FLAG_EVENT, 0u, 0u, p, pos);

    /* 0x00FF Ack (PERSISTED + DETAIL_TEXT TLV) */
    pos = 0u;
    buf_push_tlv_str(p, sizeof(p), &pos, MZD_TLV_DETAIL_TEXT, "reverse active");
    emit_hal_frame("evt_ack", MZD_OP_ACK, MZD_HAL_FLAG_ACK | MZD_HAL_FLAG_PERSISTED,
                   MZD_STATUS_INHIBITED_BY_REVERSE, 77u, p, pos);
}

static void emit_hal_commands(void) {
    uint8_t p[1024];
    size_t pos;
    const uint16_t cack = MZD_HAL_FLAG_CMD | MZD_HAL_FLAG_WANT_ACK;

    /* 0x0100 CmdSetVolume */
    struct mzd_cmd_set_volume sv = { 24u, MZD_STREAM_MEDIA, { 0u, 0u } };
    emit_hal_frame("cmd_set_volume", MZD_OP_CMD_SET_VOLUME, cack, 0u, 1u,
                   (const uint8_t *)&sv, sizeof(sv));

    /* 0x0101 CmdAdjustVolume */
    int32_t adj = -3;
    emit_hal_frame("cmd_adjust_volume", MZD_OP_CMD_ADJUST_VOLUME, MZD_HAL_FLAG_CMD, 0u, 2u,
                   (const uint8_t *)&adj, sizeof(adj));

    /* 0x0102 CmdSetMute */
    uint8_t b1[4] = { 1u, 0u, 0u, 0u };
    emit_hal_frame("cmd_set_mute", MZD_OP_CMD_SET_MUTE, cack, 0u, 3u, b1, 4u);

    /* 0x0103 CmdSetAudioFocus */
    uint8_t af[4] = { MZD_STREAM_NAV, 1u, 0u, 0u };
    emit_hal_frame("cmd_set_audio_focus", MZD_OP_CMD_SET_AUDIO_FOCUS, cack, 0u, 4u, af, 4u);

    /* 0x0104 CmdSetVolumeHudHold */
    emit_hal_frame("cmd_set_volume_hold", MZD_OP_CMD_SET_VOLUME_HOLD, cack, 0u, 5u, b1, 4u);

    /* 0x0105 CmdSetEq */
    uint8_t eq[4] = { MZD_EQ_TREBLE, (uint8_t)(int8_t)-4, 0u, 0u };
    emit_hal_frame("cmd_set_eq", MZD_OP_CMD_SET_EQ, cack, 0u, 6u, eq, 4u);

    /* 0x0110..0x0118 Display & DRM commands */
    uint8_t br[4] = { 75u, 0u, 0u, 0u };
    emit_hal_frame("cmd_set_brightness", MZD_OP_CMD_SET_BRIGHTNESS, cack, 0u, 7u, br, 4u);

    uint8_t bs[4] = { (uint8_t)(int8_t)-2, 0u, 0u, 0u };
    emit_hal_frame("cmd_set_bright_step", MZD_OP_CMD_SET_BRIGHT_STEP, cack, 0u, 8u, bs, 4u);

    uint8_t nm[4] = { MZD_NIGHT_NIGHT, 0u, 0u, 0u };
    emit_hal_frame("cmd_set_night_mode", MZD_OP_CMD_SET_NIGHT_MODE, cack, 0u, 9u, nm, 4u);

    emit_hal_frame("cmd_set_screen_off", MZD_OP_CMD_SET_SCREEN_OFF, cack, 0u, 10u, b1, 4u);

    struct mzd_cmd_screen_off_timeout to = { 60u, 1u, 0u };
    emit_hal_frame("cmd_set_screen_timeout", MZD_OP_CMD_SET_SCREEN_TIMEOUT, cack, 0u, 11u,
                   (const uint8_t *)&to, sizeof(to));

    emit_hal_frame("cmd_claim_drm", MZD_OP_CMD_CLAIM_DRM_MASTER, cack, 0u, 12u, NULL, 0u);

    struct mzd_cmd_night_trim nt = { (int8_t)-5, { 0u, 0u, 0u } };
    emit_hal_frame("cmd_set_night_trim", MZD_OP_CMD_SET_NIGHT_TRIM, cack, 0u, 13u,
                   (const uint8_t *)&nt, sizeof(nt));

    emit_hal_frame("cmd_drm_yielded", MZD_OP_CMD_DRM_YIELDED, MZD_HAL_FLAG_CMD, 0u, 14u, NULL, 0u);

    mzd_cmd_set_backlight_scale_t bls = { 28u, 0u, 380u };
    emit_hal_frame("cmd_set_backlight_scale", MZD_OP_CMD_SET_BACKLIGHT_SCALE, cack, 0u, 15u,
                   (const uint8_t *)&bls, sizeof(bls));

    /* 0x0120..0x0121 Radio */
    struct mzd_cmd_tune_radio tr = { 101500u, MZD_BAND_FM, { 0u, 0u, 0u } };
    emit_hal_frame("cmd_tune_radio", MZD_OP_CMD_TUNE_RADIO, cack, 0u, 16u,
                   (const uint8_t *)&tr, sizeof(tr));
    emit_hal_frame("cmd_seek_radio", MZD_OP_CMD_SEEK_RADIO, cack, 0u, 17u, b1, 4u);

    /* 0x0130..0x0132 HUD */
    pos = 0u;
    struct mzd_cmd_hud_nav hn = { 250u, 55u, MZD_HUD_SRC_GUEST, 0u };
    buf_append(p, sizeof(p), &pos, &hn, sizeof(hn));
    buf_push_tlv_str(p, sizeof(p), &pos, MZD_TLV_HUD_MANEUVER, "turn_left");
    buf_push_tlv_str(p, sizeof(p), &pos, MZD_TLV_HUD_ROAD, "Main St");
    emit_hal_frame("cmd_set_hud_nav", MZD_OP_CMD_SET_HUD_NAV, cack, 0u, 18u, p, pos);

    uint8_t hb[4] = { 80u, 0u, 0u, 0u };
    emit_hal_frame("cmd_set_hud_brightness", MZD_OP_CMD_SET_HUD_BRIGHTNESS, cack, 0u, 19u, hb, 4u);
    uint8_t hc[4] = { MZD_HUD_SRC_GUEST, 0u, 0u, 0u };
    emit_hal_frame("cmd_clear_hud", MZD_OP_CMD_CLEAR_HUD, cack, 0u, 20u, hc, 4u);

    /* 0x0140 CmdSetVehicleSetting */
    pos = 0u;
    struct mzd_setting_payload svs;
    memset(&svs, 0, sizeof(svs));
    svs.value_kind = MZD_SETTING_KIND_BOOL;
    svs.key_id = MZD_VEH_SETTING_WALK_AWAY_LOCK;
    svs.value_i32 = 1;
    buf_append(p, sizeof(p), &pos, &svs, sizeof(svs));
    buf_push_tlv_str(p, sizeof(p), &pos, MZD_TLV_SETTING_KEY, "walk_away_lock");
    emit_hal_frame("cmd_set_veh_setting", MZD_OP_CMD_SET_VEH_SETTING, cack, 0u, 21u, p, pos);

    /* 0x0150..0x0157 Bluetooth & Radio Coex */
    emit_hal_frame("cmd_bt_pair", MZD_OP_CMD_BT_START_PAIRING, cack, 0u, 22u, NULL, 0u);
    emit_hal_frame("cmd_bt_cancel", MZD_OP_CMD_BT_CANCEL_PAIRING, cack, 0u, 23u, NULL, 0u);

    pos = 0u;
    buf_append(p, sizeof(p), &pos, b1, 4u);
    buf_push_tlv_str(p, sizeof(p), &pos, MZD_TLV_BT_ADDRESS, "AA:BB:CC:DD:EE:FF");
    emit_hal_frame("cmd_bt_respond_ssp", MZD_OP_CMD_BT_RESPOND_SSP, cack, 0u, 24u, p, pos);

    pos = 0u;
    buf_push_tlv_str(p, sizeof(p), &pos, MZD_TLV_BT_ADDRESS, "AA:BB:CC:DD:EE:FF");
    emit_hal_frame("cmd_bt_connect", MZD_OP_CMD_BT_CONNECT, cack, 0u, 25u, p, pos);
    emit_hal_frame("cmd_bt_disconnect", MZD_OP_CMD_BT_DISCONNECT, cack, 0u, 26u, p, pos);
    emit_hal_frame("cmd_bt_forget", MZD_OP_CMD_BT_FORGET, cack, 0u, 27u, p, pos);
    emit_hal_frame("cmd_bt_clear_all", MZD_OP_CMD_BT_CLEAR_ALL, cack, 0u, 28u, NULL, 0u);

    struct mzd_cmd_radio_coex rc = { 1u, { 0u, 0u, 0u } };
    emit_hal_frame("cmd_set_radio_coex", MZD_OP_CMD_SET_RADIO_COEX, cack, 0u, 29u,
                   (const uint8_t *)&rc, sizeof(rc));

    /* 0x0160..0x0168 Power, Lifecycle, GuestReady & Flight Recorder */
    emit_hal_frame("cmd_power_hold", MZD_OP_CMD_POWER_HOLD, cack, 0u, 30u, b1, 4u);

    struct mzd_cmd_guest_ready gr_default = { 0u };
    emit_hal_frame("cmd_guest_ready_default", MZD_OP_CMD_GUEST_READY, cack, 0u, 31u,
                   (const uint8_t *)&gr_default, sizeof(gr_default));

    struct mzd_cmd_guest_ready gr_rev = { MZD_GUEST_CAP_REVERSE_RENDER };
    emit_hal_frame("cmd_guest_ready_rev", MZD_OP_CMD_GUEST_READY, cack, 0u, 32u,
                   (const uint8_t *)&gr_rev, sizeof(gr_rev));

    struct mzd_cmd_guest_ready gr_boot = { MZD_GUEST_CAP_BOOT_UI };
    emit_hal_frame("cmd_guest_ready_boot_ui", MZD_OP_CMD_GUEST_READY, cack, 0u, 43u,
                   (const uint8_t *)&gr_boot, sizeof(gr_boot));

    /* Truncated 0-byte CmdGuestReady MUST be rejected fail-closed by Rust decoder! */
    emit_hal_frame("cmd_guest_ready_truncated_0b", MZD_OP_CMD_GUEST_READY, cack, 0u, 32u, NULL, 0u);

    emit_hal_frame("cmd_powerdown_ready", MZD_OP_CMD_POWERDOWN_READY, cack, 0u, 33u, NULL, 0u);

    uint32_t hb_seq = 42u;
    emit_hal_frame("cmd_guest_heartbeat", MZD_OP_CMD_GUEST_HEARTBEAT, MZD_HAL_FLAG_CMD, 0u, 34u,
                   (const uint8_t *)&hb_seq, sizeof(hb_seq));

    emit_hal_frame("cmd_sync_storage", MZD_OP_CMD_SYNC_GUEST_STORAGE, cack, 0u, 35u, NULL, 0u);
    emit_hal_frame("cmd_reboot_stock", MZD_OP_CMD_REBOOT_STOCK, cack, 0u, 36u, NULL, 0u);
    emit_hal_frame("cmd_uninstall", MZD_OP_CMD_UNINSTALL, cack, 0u, 37u, NULL, 0u);
    struct mzd_cmd_usb_update u_inst = { MZD_USB_UPDATE_INSTALL };
    emit_hal_frame("cmd_usb_update_install", MZD_OP_CMD_USB_UPDATE, cack, 0u, 38u,
                   (const uint8_t *)&u_inst, sizeof(u_inst));
    struct mzd_cmd_usb_update u_try = { MZD_USB_UPDATE_TRY };
    emit_hal_frame("cmd_usb_update_try", MZD_OP_CMD_USB_UPDATE, cack, 0u, 44u,
                   (const uint8_t *)&u_try, sizeof(u_try));
    emit_hal_frame("cmd_usb_update_legacy_0b", MZD_OP_CMD_USB_UPDATE, cack, 0u, 45u, NULL, 0u);
    emit_hal_frame("cmd_dump_flight_rec", MZD_OP_CMD_DUMP_FLIGHT_REC, cack, 0u, 39u, NULL, 0u);
    emit_hal_frame("cmd_enter_boot_menu", MZD_OP_CMD_ENTER_BOOT_MENU, cack, 0u, 46u, NULL, 0u);

    /* 0x0170 CameraTestPattern */
    emit_hal_frame("cmd_cam_test_pattern", MZD_OP_CMD_CAM_TEST_PATTERN, cack, 0u, 40u, b1, 4u);

    /* 0x0F00 CmdSimInject (Input variant embedding 16 B mzd_input_event) */
    pos = 0u;
    struct mzd_sim_inject_hdr sh = { MZD_SIM_INJECT_INPUT, { 0u, 0u, 0u } };
    struct mzd_input_event sev;
    memset(&sev, 0, sizeof(sev));
    sev.ts_ms = 555u;
    sev.kind = MZD_INPUT_KIND_BUTTON;
    sev.code = MZD_KEY_SWC_MUTE;
    sev.phase = MZD_PHASE_DOWN;
    sev.flags = MZD_INPUT_FLAG_SIM;
    sev.seq = 9u;
    buf_append(p, sizeof(p), &pos, &sh, sizeof(sh));
    buf_append(p, sizeof(p), &pos, &sev, sizeof(sev));
    emit_hal_frame("cmd_sim_inject_input", MZD_OP_CMD_SIM_INJECT, cack, 0u, 41u, p, pos);

    /* 0x0F00 CmdSimInject (TimeObservation variant, 1975-06-15 UTC) */
    pos = 0u;
    struct mzd_sim_inject_hdr sht = { MZD_SIM_INJECT_TIME_OBSERVATION, { 0u, 0u, 0u } };
    struct mzd_evt_time_observation stobs;
    memset(&stobs, 0, sizeof(stobs));
    stobs.utc_ms = INT64_C(172065600000);
    stobs.observed_mono_ms = UINT64_C(5500);
    stobs.uncertainty_ms = 1000u;
    stobs.source = MZD_TIME_SRC_RTC;
    stobs.flags = MZD_TIME_FLAG_VALID | MZD_TIME_FLAG_HAS_UNCERTAINTY;
    buf_append(p, sizeof(p), &pos, &sht, sizeof(sht));
    buf_append(p, sizeof(p), &pos, &stobs, sizeof(stobs));
    emit_hal_frame("cmd_sim_inject_time", MZD_OP_CMD_SIM_INJECT, cack, 0u, 42u, p, pos);

    /* 0x0F00 CmdSimInject (UsbBundle variant) */
    pos = 0u;
    struct mzd_sim_inject_hdr shu = { MZD_SIM_INJECT_USB_BUNDLE, { 0u, 0u, 0u } };
    struct mzd_evt_usb_bundle_ready sub;
    memset(&sub, 0, sizeof(sub));
    sub.flags = MZD_USB_BUNDLE_FLAG_PRESENT | MZD_USB_BUNDLE_FLAG_CAN_INSTALL;
    sub.schema = 1u;
    sub.kernel_bytes = 3000000u;
    sub.total_bytes = 3050000u;
    buf_append(p, sizeof(p), &pos, &shu, sizeof(shu));
    buf_append(p, sizeof(p), &pos, &sub, sizeof(sub));
    buf_push_tlv_str(p, sizeof(p), &pos, MZD_TLV_BUNDLE_NAME, "Demo OS");
    buf_push_tlv_str(p, sizeof(p), &pos, MZD_TLV_BUNDLE_VERSION, "1.2.3");
    buf_push_tlv_str(p, sizeof(p), &pos, MZD_TLV_BUNDLE_BOARD, "mazda-gen1-imx6q");
    emit_hal_frame("cmd_sim_inject_usb_bundle", MZD_OP_CMD_SIM_INJECT, cack, 0u, 46u, p, pos);

    /* 0x0F00 CmdSimInject (Powertrain variant) */
    pos = 0u;
    struct mzd_sim_inject_hdr shp = { MZD_SIM_INJECT_POWERTRAIN, { 0u, 0u, 0u } };
    struct mzd_evt_powertrain spt;
    memset(&spt, 0, sizeof(spt));
    spt.valid_mask = MZD_PT_VALID_RPM | MZD_PT_VALID_COOLANT_TEMP | MZD_PT_VALID_FUEL_LEVEL;
    spt.engine_rpm = 1020u;
    spt.coolant_temp_c = (int16_t)33;
    spt.fuel_level_raw = 59u;
    buf_append(p, sizeof(p), &pos, &shp, sizeof(shp));
    buf_append(p, sizeof(p), &pos, &spt, sizeof(spt));
    emit_hal_frame("cmd_sim_inject_powertrain", MZD_OP_CMD_SIM_INJECT, cack, 0u, 47u, p, pos);

    /* 0x0F00 CmdSimInject (GnssFix variant) */
    pos = 0u;
    struct mzd_sim_inject_hdr shg = { MZD_SIM_INJECT_GNSS_FIX, { 0u, 0u, 0u } };
    struct mzd_evt_gnss_fix sgf;
    memset(&sgf, 0, sizeof(sgf));
    sgf.observed_mono_ms = 55000ull;
    sgf.utc_ms = 1775845798000ll;
    sgf.valid_mask = MZD_GNSS_VALID_POS | MZD_GNSS_VALID_UTC | MZD_GNSS_VALID_HDOP;
    sgf.lat_e7 = 342402940;
    sgf.lon_e7 = -778816837;
    sgf.hdop_e2 = 95u;
    sgf.fix_quality = MZD_GNSS_FIX_DGPS;
    sgf.satellites = 11u;
    buf_append(p, sizeof(p), &pos, &shg, sizeof(shg));
    buf_append(p, sizeof(p), &pos, &sgf, sizeof(sgf));
    buf_push_tlv_str(p, sizeof(p), &pos, MZD_TLV_NMEA_SENTENCE, "$GPHDT,180.2,T*3E");
    emit_hal_frame("cmd_sim_inject_gnss_fix", MZD_OP_CMD_SIM_INJECT, cack, 0u, 48u, p, pos);
}

int main(int argc, char **argv) {
    const char *live_shm = (argc > 1) ? argv[1] : NULL;
    const char *live_disp = (argc > 2) ? argv[2] : NULL;
    emit_constants_and_layouts();
    emit_raw_structs(live_shm, live_disp);
    emit_hal_events();
    emit_hal_commands();
    return 0;
}
"#;

const CPP17_CHECK_SRC: &str = r#"
/* SPDX-License-Identifier: GPL-3.0-or-later */
#include "mzd.h"
int main() {
    mzd_state_shm s{};
    mzd_cam_shm_hdr c{};
    mzd_display_shm_hdr d{};
    mzd_evt_hello h{};
    mzd_evt_volume_ui v{};
    mzd_evt_yield_drm y{};
    mzd_evt_flight_recorder f{};
    mzd_evt_time_observation t{};
    mzd_evt_usb_bundle_ready u{};
    mzd_evt_powertrain pt{};
    mzd_evt_gnss_fix gf{};
    mzd_cmd_usb_update cu{MZD_USB_UPDATE_TRY};
    mzd_cmd_guest_ready g{MZD_GUEST_CAP_REVERSE_RENDER | MZD_GUEST_CAP_BOOT_UI};
    return (sizeof(s) == 64 && sizeof(c) == 64 && sizeof(d) == 64 &&
            sizeof(h) == 40 && sizeof(v) == 8 && sizeof(y) == 4 &&
            sizeof(f) == 12 && sizeof(t) == 32 && sizeof(u) == 16 &&
            sizeof(pt) == 32 && sizeof(gf) == 48 && sizeof(cu) == 1 && cu.mode == 1u && g.caps == 3u) ? 0 : 1;
}
"#;

fn assert_frame_parity(records: &mut HashMap<String, Vec<u8>>, name: &str, expected: HalFrame) {
    let c_bytes = records
        .remove(name)
        .unwrap_or_else(|| panic!("missing C11 golden record '{name}'"));
    let rust_bytes = expected
        .encode()
        .unwrap_or_else(|e| panic!("Rust encode failed for '{name}': {e}"));
    assert_eq!(
        c_bytes.as_slice(),
        rust_bytes.as_slice(),
        "C11 <-> Rust wire mismatch for frame '{name}' (c_len={}, rust_len={})",
        c_bytes.len(),
        rust_bytes.len()
    );
    let decoded = HalFrame::decode(&c_bytes)
        .unwrap_or_else(|e| panic!("Rust decode of C11 wire frame '{name}' failed: {e}"));
    assert_eq!(
        decoded, expected,
        "Rust decode equality mismatch for C11 frame '{name}'"
    );
}

#[test]
fn c11_and_rust_v1_wire_abi_golden_parity() {
    let Some(include_dir) = resolve_c_include_dir() else {
        return;
    };

    let tmp = TempDirGuard::new("c11-golden");
    let c_src = tmp.path().join("golden_c11.c");
    let c_bin = tmp.path().join("golden_c11");
    fs::write(&c_src, C11_HARNESS_SRC).expect("write C11 golden harness");

    // 1. Compile strict C11 harness against sdk/include/mzd.h.
    let cc = c_compiler();
    let compile = Command::new(&cc)
        .args([
            "-std=c11",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-Wpedantic",
            "-I",
        ])
        .arg(&include_dir)
        .arg(&c_src)
        .arg("-o")
        .arg(&c_bin)
        .output()
        .unwrap_or_else(|e| panic!("failed to invoke C11 compiler '{cc}': {e}"));
    assert!(
        compile.status.success(),
        "C11 compilation of sdk/include/mzd.h failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&compile.stdout),
        String::from_utf8_lossy(&compile.stderr)
    );

    // 2. Also verify C++17 header compilation when a C++ compiler is available.
    let cxx = cxx_compiler();
    let cpp_src = tmp.path().join("check_cpp17.cpp");
    fs::write(&cpp_src, CPP17_CHECK_SRC).expect("write C++17 header check");
    if let Ok(cpp_out) = Command::new(&cxx)
        .args([
            "-std=c++17",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-Wpedantic",
            "-fsyntax-only",
            "-I",
        ])
        .arg(&include_dir)
        .arg(&cpp_src)
        .output()
    {
        assert!(
            cpp_out.status.success(),
            "C++17 syntax check of sdk/include/mzd.h failed:\nstderr:\n{}",
            String::from_utf8_lossy(&cpp_out.stderr)
        );
    }

    // 3. Publish a live state.shm via Rust StateShmWriter so C11 mzd_state_shm_read() reads it.
    let live_shm_path = tmp.path().join("live_state.shm");
    let expected_live_shm = MzdStateShm {
        flags: MzdFlags::REVERSE_ACTIVE
            | MzdFlags::ACC_ON
            | MzdFlags::GUEST_READY
            | MzdFlags::BT_PAIRING_ACTIVE
            | MzdFlags::CRASH_RECOVERY,
        mono_ms: 0x0A0B_0C0D_0E0F_1011,
        battery_mv: 13_890,
        speed_kph_x10: 512,
        steering_deg_x10: -180,
        backlight_pct: 64,
        scrim_alpha: 12,
        volume: 17,
        max_volume: 63,
        active_stream: AudioStream::Media as u8,
        gear: VehicleGear::Reverse as u8,
        ignition: IgnitionState::Run as u8,
        camera_sig_state: CameraSignalState::Locked as u8,
        boot_phase: 2,
        ..MzdStateShm::default()
    };
    let _writer = StateShmWriter::create(&live_shm_path, &expected_live_shm)
        .expect("create live StateShmWriter");

    // 3b. Create a live simulator display.shm via Rust DisplayShmHost so C11 presents into it.
    let live_disp_path = tmp.path().join("live_display.shm");
    let live_disp_host = DisplayShmHost::create(&live_disp_path).expect("create DisplayShmHost");

    // 4. Run compiled C11 binary and parse binary golden records.
    let run = Command::new(&c_bin)
        .arg(&live_shm_path)
        .arg(&live_disp_path)
        .output()
        .expect("execute C11 golden harness");
    assert!(
        run.status.success(),
        "C11 golden harness exited non-zero ({}):\nstderr:\n{}",
        run.status,
        String::from_utf8_lossy(&run.stderr)
    );
    let mut records = parse_binary_records(&run.stdout);

    // 5. Assert every constant, opcode, flag, TLV tag, enum, size, alignment, and offset.
    let c = parse_u64_table(&records.remove("constants").expect("constants record"));
    let expected_constants: &[(&str, u64)] = &[
        ("MZD_PROTOCOL_VERSION", u64::from(PROTOCOL_VERSION)),
        ("MZD_MAX_HAL_PAYLOAD_BYTES", MAX_HAL_PAYLOAD_BYTES as u64),
        ("MZD_MAX_VPU_FRAME_BYTES", MAX_VPU_FRAME_BYTES as u64),
        ("MZD_MAX_DMABUF_FDS", MAX_DMABUF_FDS as u64),
        (
            "MZD_MIN_PLAUSIBLE_BATT_MV",
            u64::from(MIN_PLAUSIBLE_BATTERY_MV),
        ),
        (
            "MZD_MAX_PLAUSIBLE_BATT_MV",
            u64::from(MAX_PLAUSIBLE_BATTERY_MV),
        ),
        ("MZD_MIN_SAFE_BATTERY_MV", u64::from(MIN_SAFE_BATTERY_MV)),
        ("MZD_CRITICAL_BATTERY_MV", u64::from(CRITICAL_BATTERY_MV)),
        (
            "MZD_LOW_BATTERY_CUTOFF_MV",
            u64::from(LOW_BATTERY_CUTOFF_MV),
        ),
        (
            "MZD_LOW_BATTERY_HYSTERESIS_MV",
            u64::from(LOW_BATTERY_HYSTERESIS_MV),
        ),
        (
            "MZD_UNCALIBRATED_POWER_HOLD_MS",
            u64::from(UNCALIBRATED_POWER_HOLD_MS),
        ),
        ("MZD_BATTERY_FRESH_TTL_MS", u64::from(BATTERY_FRESH_TTL_MS)),
        ("MZD_ACC_OFF_POWER_CUT_MS", u64::from(ACC_OFF_POWER_CUT_MS)),
        (
            "MZD_GUEST_QUIESCE_BUDGET_MS",
            u64::from(GUEST_QUIESCE_BUDGET_MS),
        ),
        ("MZD_MAX_POWER_HOLD_MS", u64::from(MAX_POWER_HOLD_MS)),
        (
            "MZD_VIP_POWER_CUT_CEILING_MS",
            u64::from(VIP_POWER_CUT_CEILING_MS),
        ),
        ("MZD_WDI_PERIOD_MS", u64::from(WDI_PERIOD_MS)),
        ("MZD_NAV_SILENCE_HOLD_MS", u64::from(NAV_SILENCE_HOLD_MS)),
        ("MZD_ESCAPE_HATCH_HOLD_MS", u64::from(ESCAPE_HATCH_HOLD_MS)),
        ("MZD_DRM_YIELD_TIMEOUT_MS", u64::from(DRM_YIELD_TIMEOUT_MS)),
        (
            "MZD_BOOT_PROMPT_YIELD_TIMEOUT_MS",
            u64::from(BOOT_PROMPT_YIELD_TIMEOUT_MS),
        ),
        (
            "MZD_CRASH_LOOP_BANNER_THRESHOLD",
            u64::from(CRASH_LOOP_BANNER_THRESHOLD),
        ),
        ("MZD_AMP_MAX_VOLUME_BOSE", u64::from(AMP_MAX_VOLUME_BOSE)),
        (
            "MZD_AMP_MAX_VOLUME_STANDARD",
            u64::from(AMP_MAX_VOLUME_STANDARD),
        ),
        ("MZD_PROMPT_MIN_VOLUME", u64::from(PROMPT_MIN_VOLUME)),
        ("MZD_STICKY_LATCH_MS", u64::from(STICKY_LATCH_MS)),
        (
            "MZD_BRIGHTNESS_STEP_MIN_U8",
            u64::from(BRIGHTNESS_STEP_MIN as u8),
        ),
        (
            "MZD_BRIGHTNESS_STEP_MAX_U8",
            u64::from(BRIGHTNESS_STEP_MAX as u8),
        ),
        (
            "MZD_EQ_BASS_MIN_U8",
            u64::from(AudioEqParam::Bass.bounds().0 as u8),
        ),
        (
            "MZD_EQ_BASS_MAX_U8",
            u64::from(AudioEqParam::Bass.bounds().1 as u8),
        ),
        (
            "MZD_EQ_TREBLE_MIN_U8",
            u64::from(AudioEqParam::Treble.bounds().0 as u8),
        ),
        (
            "MZD_EQ_TREBLE_MAX_U8",
            u64::from(AudioEqParam::Treble.bounds().1 as u8),
        ),
        (
            "MZD_EQ_FADE_MIN_U8",
            u64::from(AudioEqParam::Fade.bounds().0 as u8),
        ),
        (
            "MZD_EQ_FADE_MAX_U8",
            u64::from(AudioEqParam::Fade.bounds().1 as u8),
        ),
        (
            "MZD_EQ_BALANCE_MIN_U8",
            u64::from(AudioEqParam::Balance.bounds().0 as u8),
        ),
        (
            "MZD_EQ_BALANCE_MAX_U8",
            u64::from(AudioEqParam::Balance.bounds().1 as u8),
        ),
        (
            "MZD_EQ_SPEED_VOL_MIN_U8",
            u64::from(AudioEqParam::SpeedVolume.bounds().0 as u8),
        ),
        (
            "MZD_EQ_SPEED_VOL_MAX_U8",
            u64::from(AudioEqParam::SpeedVolume.bounds().1 as u8),
        ),
        (
            "MZD_EQ_CENTERPOINT_MIN_U8",
            u64::from(AudioEqParam::Centerpoint.bounds().0 as u8),
        ),
        (
            "MZD_EQ_CENTERPOINT_MAX_U8",
            u64::from(AudioEqParam::Centerpoint.bounds().1 as u8),
        ),
        (
            "MZD_EQ_AUDIOPILOT_MIN_U8",
            u64::from(AudioEqParam::Audiopilot.bounds().0 as u8),
        ),
        (
            "MZD_EQ_AUDIOPILOT_MAX_U8",
            u64::from(AudioEqParam::Audiopilot.bounds().1 as u8),
        ),
        ("MZD_FM_NA_MIN_KHZ", u64::from(FM_NA_MIN_KHZ)),
        ("MZD_FM_NA_MAX_KHZ", u64::from(FM_NA_MAX_KHZ)),
        ("MZD_FM_NA_STEP_KHZ", u64::from(FM_NA_STEP_KHZ)),
        ("MZD_AM_NA_MIN_KHZ", u64::from(AM_NA_MIN_KHZ)),
        ("MZD_AM_NA_MAX_KHZ", u64::from(AM_NA_MAX_KHZ)),
        ("MZD_AM_NA_STEP_KHZ", u64::from(AM_NA_STEP_KHZ)),
        ("MZD_FM_EU_MIN_KHZ", u64::from(FM_EU_MIN_KHZ)),
        ("MZD_FM_EU_MAX_KHZ", u64::from(FM_EU_MAX_KHZ)),
        ("MZD_FM_EU_STEP_KHZ", u64::from(FM_EU_STEP_KHZ)),
        ("MZD_AM_EU_MIN_KHZ", u64::from(AM_EU_MIN_KHZ)),
        ("MZD_AM_EU_MAX_KHZ", u64::from(AM_EU_MAX_KHZ)),
        ("MZD_AM_EU_STEP_KHZ", u64::from(AM_EU_STEP_KHZ)),
        ("MZD_FM_JP_MIN_KHZ", u64::from(FM_JP_MIN_KHZ)),
        ("MZD_FM_JP_MAX_KHZ", u64::from(FM_JP_MAX_KHZ)),
        ("MZD_FM_JP_STEP_KHZ", u64::from(FM_JP_STEP_KHZ)),
        ("MZD_AM_JP_MIN_KHZ", u64::from(AM_JP_MIN_KHZ)),
        ("MZD_AM_JP_MAX_KHZ", u64::from(AM_JP_MAX_KHZ)),
        ("MZD_AM_JP_STEP_KHZ", u64::from(AM_JP_STEP_KHZ)),
        (
            "MZD_STATE_MAGIC_LE",
            u64::from(u32::from_le_bytes(MZD_STATE_MAGIC)),
        ),
        ("MZD_STATE_VERSION", u64::from(MZD_STATE_VERSION)),
        ("MZD_STATE_SIZE_BYTES", u64::from(MZD_STATE_SIZE)),
        ("MZD_FLAG_REVERSE_GPIO", u64::from(MzdFlags::REVERSE_GPIO)),
        ("MZD_FLAG_REVERSE_VIP", u64::from(MzdFlags::REVERSE_VIP)),
        (
            "MZD_FLAG_REVERSE_ACTIVE",
            u64::from(MzdFlags::REVERSE_ACTIVE),
        ),
        ("MZD_FLAG_ACC_ON", u64::from(MzdFlags::ACC_ON)),
        ("MZD_FLAG_STEALTH_DARK", u64::from(MzdFlags::STEALTH_DARK)),
        ("MZD_FLAG_NIGHT_MODE", u64::from(MzdFlags::NIGHT_MODE)),
        ("MZD_FLAG_SCREEN_OFF", u64::from(MzdFlags::SCREEN_OFF)),
        ("MZD_FLAG_MUTED", u64::from(MzdFlags::MUTED)),
        ("MZD_FLAG_BOSE_AMP", u64::from(MzdFlags::BOSE_AMP)),
        ("MZD_FLAG_DRM_FAILOVER", u64::from(MzdFlags::DRM_FAILOVER)),
        (
            "MZD_FLAG_PREWAKE_ACTIVE",
            u64::from(MzdFlags::PREWAKE_ACTIVE),
        ),
        ("MZD_FLAG_QUIESCING", u64::from(MzdFlags::QUIESCING)),
        ("MZD_FLAG_HAL_READY", u64::from(MzdFlags::HAL_READY)),
        ("MZD_FLAG_PARKING_BRAKE", u64::from(MzdFlags::PARKING_BRAKE)),
        ("MZD_FLAG_DUCKED", u64::from(MzdFlags::DUCKED)),
        ("MZD_FLAG_CAMERA_LOCKED", u64::from(MzdFlags::CAMERA_LOCKED)),
        ("MZD_FLAG_GUEST_READY", u64::from(MzdFlags::GUEST_READY)),
        (
            "MZD_FLAG_BT_PAIRING_ACTIVE",
            u64::from(MzdFlags::BT_PAIRING_ACTIVE),
        ),
        (
            "MZD_FLAG_CRASH_RECOVERY",
            u64::from(MzdFlags::CRASH_RECOVERY),
        ),
        (
            "MZD_FLAG_POWER_HOLD_ACTIVE",
            u64::from(MzdFlags::POWER_HOLD_ACTIVE),
        ),
        ("MZD_FLAG_BATTERY_FRESH", u64::from(MzdFlags::BATTERY_FRESH)),
        ("MZD_FLAG_LIVE_USB", u64::from(MzdFlags::LIVE_USB)),
        ("MZD_POWER_PHASE_RUNNING", PowerPhase::Running as u64),
        ("MZD_POWER_PHASE_PREWAKE", PowerPhase::PreWake as u64),
        (
            "MZD_POWER_PHASE_ACC_OFF_DEBOUNCE",
            PowerPhase::AccOffDebounce as u64,
        ),
        ("MZD_POWER_PHASE_POWER_HOLD", PowerPhase::PowerHold as u64),
        ("MZD_POWER_PHASE_QUIESCING", PowerPhase::Quiescing as u64),
        (
            "MZD_POWER_PHASE_POWERING_DOWN",
            PowerPhase::PoweringDown as u64,
        ),
        ("MZD_INPUT_KIND_ROTARY", InputKind::Rotary as u64),
        ("MZD_INPUT_KIND_BUTTON", InputKind::Button as u64),
        ("MZD_INPUT_KIND_TOUCH", InputKind::Touch as u64),
        ("MZD_ROTARY_COMMANDER", RotaryId::Commander as u64),
        ("MZD_ROTARY_VOLUME", RotaryId::Volume as u64),
        ("MZD_KEY_NAV", mzd_protocol::CarKey::Nav as u64),
        ("MZD_KEY_HOME", mzd_protocol::CarKey::Home as u64),
        ("MZD_KEY_MUSIC", mzd_protocol::CarKey::Music as u64),
        ("MZD_KEY_BACK", mzd_protocol::CarKey::Back as u64),
        ("MZD_KEY_FAVORITES", mzd_protocol::CarKey::Favorites as u64),
        (
            "MZD_KEY_COMMANDER_PUSH",
            mzd_protocol::CarKey::CommanderPush as u64,
        ),
        (
            "MZD_KEY_COMMANDER_UP",
            mzd_protocol::CarKey::CommanderUp as u64,
        ),
        (
            "MZD_KEY_COMMANDER_DOWN",
            mzd_protocol::CarKey::CommanderDown as u64,
        ),
        (
            "MZD_KEY_COMMANDER_LEFT",
            mzd_protocol::CarKey::CommanderLeft as u64,
        ),
        (
            "MZD_KEY_COMMANDER_RIGHT",
            mzd_protocol::CarKey::CommanderRight as u64,
        ),
        ("MZD_KEY_SWC_VOL_UP", mzd_protocol::CarKey::SwcVolUp as u64),
        (
            "MZD_KEY_SWC_VOL_DOWN",
            mzd_protocol::CarKey::SwcVolDown as u64,
        ),
        ("MZD_KEY_SWC_MUTE", mzd_protocol::CarKey::SwcMute as u64),
        (
            "MZD_KEY_SWC_TRACK_NEXT",
            mzd_protocol::CarKey::SwcTrackNext as u64,
        ),
        (
            "MZD_KEY_SWC_TRACK_PREV",
            mzd_protocol::CarKey::SwcTrackPrev as u64,
        ),
        ("MZD_KEY_SWC_VOICE", mzd_protocol::CarKey::SwcVoice as u64),
        (
            "MZD_KEY_SWC_CALL_ANSWER",
            mzd_protocol::CarKey::SwcCallAnswer as u64,
        ),
        (
            "MZD_KEY_SWC_CALL_HANGUP",
            mzd_protocol::CarKey::SwcCallHangup as u64,
        ),
        ("MZD_PHASE_UP", InputPhase::Up as u64),
        ("MZD_PHASE_DOWN", InputPhase::Down as u64),
        ("MZD_PHASE_MOVE", InputPhase::Move as u64),
        ("MZD_PHASE_CANCEL", InputPhase::Cancel as u64),
        ("MZD_INPUT_FLAG_SIM", u64::from(INPUT_FLAG_SIM)),
        ("MZD_INPUT_FLAG_REPEAT", u64::from(INPUT_FLAG_REPEAT)),
        (
            "MZD_INPUT_FLAG_WAKE_CONSUMED",
            u64::from(INPUT_FLAG_WAKE_CONSUMED),
        ),
        (
            "MZD_INPUT_FLAG_REVERSE_ACTIVE",
            u64::from(INPUT_FLAG_REVERSE_ACTIVE),
        ),
        (
            "MZD_INPUT_FLAG_STEALTH_DARK",
            u64::from(INPUT_FLAG_STEALTH_DARK),
        ),
        ("MZD_HAL_MAGIC_VER", u64::from(MZD_HAL_MAGIC_VER)),
        ("MZD_HAL_HDR_SIZE", MZD_HAL_HDR_SIZE as u64),
        ("MZD_TLV_HDR_SIZE", TLV_HDR_LEN as u64),
        ("MZD_HAL_FLAG_CMD", u64::from(HalFlags::CMD)),
        ("MZD_HAL_FLAG_EVENT", u64::from(HalFlags::EVENT)),
        ("MZD_HAL_FLAG_ACK", u64::from(HalFlags::ACK)),
        ("MZD_HAL_FLAG_WANT_ACK", u64::from(HalFlags::WANT_ACK)),
        ("MZD_HAL_FLAG_PERSISTED", u64::from(HalFlags::PERSISTED)),
        ("MZD_STATUS_OK", AckStatus::Ok as u64),
        ("MZD_STATUS_UNSUPPORTED", AckStatus::Unsupported as u64),
        (
            "MZD_STATUS_DISABLED_BY_POLICY",
            AckStatus::DisabledByPolicy as u64,
        ),
        (
            "MZD_STATUS_INHIBITED_BY_REVERSE",
            AckStatus::InhibitedByReverse as u64,
        ),
        (
            "MZD_STATUS_INHIBITED_BY_TBT",
            AckStatus::InhibitedByTbtOwner as u64,
        ),
        (
            "MZD_STATUS_BLOCKED_BY_INTERLOCK",
            AckStatus::BlockedByInterlock as u64,
        ),
        ("MZD_STATUS_INVALID_VALUE", AckStatus::InvalidValue as u64),
        ("MZD_STATUS_BAD_REQUEST", AckStatus::BadRequest as u64),
        ("MZD_STATUS_UNKNOWN_OPCODE", AckStatus::UnknownOpcode as u64),
        ("MZD_OP_EVT_HELLO", HalOpcode::EvtHello as u64),
        ("MZD_OP_EVT_REVERSE", HalOpcode::EvtReverse as u64),
        ("MZD_OP_EVT_CAMERA", HalOpcode::EvtCamera as u64),
        ("MZD_OP_EVT_AUDIO", HalOpcode::EvtAudio as u64),
        ("MZD_OP_EVT_DISPLAY", HalOpcode::EvtDisplay as u64),
        ("MZD_OP_EVT_POWER", HalOpcode::EvtPower as u64),
        (
            "MZD_OP_EVT_DOOR_UNLOCK_WAKE",
            HalOpcode::EvtDoorUnlockWake as u64,
        ),
        (
            "MZD_OP_EVT_SHUTDOWN_REQUESTED",
            HalOpcode::EvtShutdownRequested as u64,
        ),
        (
            "MZD_OP_EVT_WATCHDOG_HEARTBEAT",
            HalOpcode::EvtWatchdogHeartbeat as u64,
        ),
        ("MZD_OP_EVT_VEHICLE", HalOpcode::EvtVehicle as u64),
        ("MZD_OP_EVT_TUNER", HalOpcode::EvtTuner as u64),
        ("MZD_OP_EVT_BLUETOOTH", HalOpcode::EvtBluetooth as u64),
        (
            "MZD_OP_EVT_BT_SSP_REQUEST",
            HalOpcode::EvtBtSspRequest as u64,
        ),
        (
            "MZD_OP_EVT_BT_SSP_CLEARED",
            HalOpcode::EvtBtSspCleared as u64,
        ),
        (
            "MZD_OP_EVT_VEHICLE_SETTING",
            HalOpcode::EvtVehicleSetting as u64,
        ),
        ("MZD_OP_EVT_LIFECYCLE", HalOpcode::EvtLifecycle as u64),
        ("MZD_OP_EVT_VOLUME_UI", HalOpcode::EvtVolumeUi as u64),
        (
            "MZD_OP_EVT_YIELD_DRM_MASTER",
            HalOpcode::EvtYieldDrmMaster as u64,
        ),
        (
            "MZD_OP_EVT_FLIGHT_RECORDER",
            HalOpcode::EvtFlightRecorder as u64,
        ),
        (
            "MZD_OP_EVT_TIME_OBSERVATION",
            HalOpcode::EvtTimeObservation as u64,
        ),
        (
            "MZD_OP_EVT_USB_BUNDLE_READY",
            HalOpcode::EvtUsbBundleReady as u64,
        ),
        ("MZD_OP_EVT_POWERTRAIN", HalOpcode::EvtPowertrain as u64),
        ("MZD_OP_EVT_GNSS_FIX", HalOpcode::EvtGnssFix as u64),
        ("MZD_OP_ACK", HalOpcode::Ack as u64),
        ("MZD_OP_CMD_SET_VOLUME", HalOpcode::CmdSetVolume as u64),
        (
            "MZD_OP_CMD_ADJUST_VOLUME",
            HalOpcode::CmdAdjustVolume as u64,
        ),
        ("MZD_OP_CMD_SET_MUTE", HalOpcode::CmdSetMute as u64),
        (
            "MZD_OP_CMD_SET_AUDIO_FOCUS",
            HalOpcode::CmdSetAudioFocus as u64,
        ),
        (
            "MZD_OP_CMD_SET_VOLUME_HOLD",
            HalOpcode::CmdSetVolumeHudHold as u64,
        ),
        ("MZD_OP_CMD_SET_EQ", HalOpcode::CmdSetEq as u64),
        (
            "MZD_OP_CMD_SET_BRIGHTNESS",
            HalOpcode::CmdSetBrightness as u64,
        ),
        (
            "MZD_OP_CMD_SET_BRIGHT_STEP",
            HalOpcode::CmdSetBrightnessStep as u64,
        ),
        (
            "MZD_OP_CMD_SET_NIGHT_MODE",
            HalOpcode::CmdSetNightMode as u64,
        ),
        (
            "MZD_OP_CMD_SET_SCREEN_OFF",
            HalOpcode::CmdSetScreenOff as u64,
        ),
        (
            "MZD_OP_CMD_SET_SCREEN_TIMEOUT",
            HalOpcode::CmdSetScreenOffTimeout as u64,
        ),
        (
            "MZD_OP_CMD_CLAIM_DRM_MASTER",
            HalOpcode::CmdClaimDrmMaster as u64,
        ),
        (
            "MZD_OP_CMD_SET_NIGHT_TRIM",
            HalOpcode::CmdSetNightTrimStep as u64,
        ),
        ("MZD_OP_CMD_DRM_YIELDED", HalOpcode::CmdDrmYielded as u64),
        (
            "MZD_OP_CMD_SET_BACKLIGHT_SCALE",
            HalOpcode::CmdSetBacklightScale as u64,
        ),
        (
            "MZD_BACKLIGHT_SCALE_MAX_RAMP_MS",
            u64::from(BACKLIGHT_SCALE_MAX_RAMP_MS),
        ),
        ("MZD_OP_CMD_TUNE_RADIO", HalOpcode::CmdTuneRadio as u64),
        ("MZD_OP_CMD_SEEK_RADIO", HalOpcode::CmdSeekRadio as u64),
        ("MZD_OP_CMD_SET_HUD_NAV", HalOpcode::CmdSetHudNav as u64),
        (
            "MZD_OP_CMD_SET_HUD_BRIGHTNESS",
            HalOpcode::CmdSetHudBrightness as u64,
        ),
        ("MZD_OP_CMD_CLEAR_HUD", HalOpcode::CmdClearHud as u64),
        (
            "MZD_OP_CMD_SET_VEH_SETTING",
            HalOpcode::CmdSetVehicleSetting as u64,
        ),
        (
            "MZD_OP_CMD_BT_START_PAIRING",
            HalOpcode::CmdBtStartPairing as u64,
        ),
        (
            "MZD_OP_CMD_BT_CANCEL_PAIRING",
            HalOpcode::CmdBtCancelPairing as u64,
        ),
        (
            "MZD_OP_CMD_BT_RESPOND_SSP",
            HalOpcode::CmdBtRespondSsp as u64,
        ),
        ("MZD_OP_CMD_BT_CONNECT", HalOpcode::CmdBtConnect as u64),
        (
            "MZD_OP_CMD_BT_DISCONNECT",
            HalOpcode::CmdBtDisconnect as u64,
        ),
        ("MZD_OP_CMD_BT_FORGET", HalOpcode::CmdBtForget as u64),
        ("MZD_OP_CMD_BT_CLEAR_ALL", HalOpcode::CmdBtClearAll as u64),
        (
            "MZD_OP_CMD_SET_RADIO_COEX",
            HalOpcode::CmdSetRadioCoex as u64,
        ),
        ("MZD_OP_CMD_POWER_HOLD", HalOpcode::CmdPowerHold as u64),
        ("MZD_OP_CMD_GUEST_READY", HalOpcode::CmdGuestReady as u64),
        (
            "MZD_OP_CMD_POWERDOWN_READY",
            HalOpcode::CmdPowerdownReady as u64,
        ),
        (
            "MZD_OP_CMD_GUEST_HEARTBEAT",
            HalOpcode::CmdGuestHeartbeat as u64,
        ),
        (
            "MZD_OP_CMD_SYNC_GUEST_STORAGE",
            HalOpcode::CmdSyncGuestStorage as u64,
        ),
        ("MZD_OP_CMD_REBOOT_STOCK", HalOpcode::CmdRebootStock as u64),
        ("MZD_OP_CMD_UNINSTALL", HalOpcode::CmdUninstall as u64),
        ("MZD_OP_CMD_USB_UPDATE", HalOpcode::CmdUsbUpdate as u64),
        (
            "MZD_OP_CMD_DUMP_FLIGHT_REC",
            HalOpcode::CmdDumpFlightRecorder as u64,
        ),
        (
            "MZD_OP_CMD_ENTER_BOOT_MENU",
            HalOpcode::CmdEnterBootMenu as u64,
        ),
        (
            "MZD_OP_CMD_CAM_TEST_PATTERN",
            HalOpcode::CmdCameraTestPattern as u64,
        ),
        ("MZD_OP_CMD_SIM_INJECT", HalOpcode::CmdSimInject as u64),
        ("MZD_TLV_DETAIL_TEXT", u64::from(tlv_tags::DETAIL_TEXT)),
        ("MZD_TLV_BOARD_ID", u64::from(tlv_tags::BOARD_ID)),
        (
            "MZD_TLV_GUEST_STORAGE_PATH",
            u64::from(tlv_tags::GUEST_STORAGE_PATH),
        ),
        ("MZD_TLV_AUDIO_EQ_DESC", u64::from(tlv_tags::AUDIO_EQ_DESC)),
        (
            "MZD_TLV_VEH_SETTING_DESC",
            u64::from(tlv_tags::VEH_SETTING_DESC),
        ),
        ("MZD_TLV_LAST_WAKE", u64::from(tlv_tags::LAST_WAKE)),
        ("MZD_TLV_STATION_NAME", u64::from(tlv_tags::STATION_NAME)),
        ("MZD_TLV_RADIO_TEXT", u64::from(tlv_tags::RADIO_TEXT)),
        ("MZD_TLV_PTY_TEXT", u64::from(tlv_tags::PTY_TEXT)),
        (
            "MZD_TLV_BT_ADAPTER_NAME",
            u64::from(tlv_tags::BT_ADAPTER_NAME),
        ),
        ("MZD_TLV_BT_DEVICE", u64::from(tlv_tags::BT_DEVICE)),
        ("MZD_TLV_BT_FAULT", u64::from(tlv_tags::BT_FAULT)),
        ("MZD_TLV_BT_ADDRESS", u64::from(tlv_tags::BT_ADDRESS)),
        ("MZD_TLV_BT_NAME", u64::from(tlv_tags::BT_NAME)),
        ("MZD_TLV_SETTING_KEY", u64::from(tlv_tags::SETTING_KEY)),
        ("MZD_TLV_HUD_MANEUVER", u64::from(tlv_tags::HUD_MANEUVER)),
        ("MZD_TLV_HUD_ROAD", u64::from(tlv_tags::HUD_ROAD)),
        ("MZD_TLV_EQ_ENTRY", u64::from(tlv_tags::EQ_ENTRY)),
        ("MZD_TLV_FLIGHT_LOG", u64::from(tlv_tags::FLIGHT_LOG)),
        ("MZD_TLV_BUNDLE_NAME", u64::from(tlv_tags::BUNDLE_NAME)),
        ("MZD_TLV_BUNDLE_BOARD", u64::from(tlv_tags::BUNDLE_BOARD)),
        ("MZD_TLV_BUNDLE_SHA256", u64::from(tlv_tags::BUNDLE_SHA256)),
        ("MZD_TLV_BUNDLE_PATH", u64::from(tlv_tags::BUNDLE_PATH)),
        (
            "MZD_TLV_BUNDLE_VERSION",
            u64::from(tlv_tags::BUNDLE_VERSION),
        ),
        ("MZD_TLV_NMEA_SENTENCE", u64::from(tlv_tags::NMEA_SENTENCE)),
        ("MZD_VEH_SETTING_CUSTOM", VehicleSettingKey::Custom as u64),
        (
            "MZD_VEH_SETTING_WALK_AWAY_LOCK",
            VehicleSettingKey::WalkAwayLock as u64,
        ),
        (
            "MZD_VEH_SETTING_THREE_BLINK_TURN_SIGNAL",
            VehicleSettingKey::ThreeBlinkTurnSignal as u64,
        ),
        (
            "MZD_VEH_SETTING_AUTO_HEADLIGHT_SENS",
            VehicleSettingKey::AutoHeadlightSensitivity as u64,
        ),
        (
            "MZD_VEH_SETTING_HUD_HEIGHT",
            VehicleSettingKey::HudHeight as u64,
        ),
        (
            "MZD_VEH_SETTING_INTERIOR_LIGHT_TIMEOUT_S",
            VehicleSettingKey::InteriorLightTimeoutSec as u64,
        ),
        (
            "MZD_VEH_SETTING_AUTO_RELOCK_TIME_S",
            VehicleSettingKey::AutoRelockTimeSec as u64,
        ),
        (
            "MZD_VEH_SETTING_RAIN_SENSING_WIPERS",
            VehicleSettingKey::RainSensingWipers as u64,
        ),
        (
            "MZD_VEH_SETTING_DOOR_LOCK_MODE",
            VehicleSettingKey::DoorLockMode as u64,
        ),
        (
            "MZD_VEH_SETTING_HUD_BRIGHTNESS",
            VehicleSettingKey::HudBrightness as u64,
        ),
        (
            "MZD_VEH_SETTING_HUD_TILT",
            VehicleSettingKey::HudTilt as u64,
        ),
        ("MZD_REGION_UNKNOWN", VehicleRegion::Unknown as u64),
        (
            "MZD_REGION_NORTH_AMERICA",
            VehicleRegion::NorthAmerica as u64,
        ),
        ("MZD_REGION_EUROPE", VehicleRegion::Europe as u64),
        ("MZD_REGION_JAPAN", VehicleRegion::Japan as u64),
        (
            "MZD_GUEST_CAP_REVERSE_RENDER",
            u64::from(GUEST_CAP_REVERSE_RENDER),
        ),
        ("MZD_GUEST_CAP_BOOT_UI", u64::from(GUEST_CAP_BOOT_UI)),
        ("MZD_DRM_YIELD_REVERSE", DrmYieldReason::Reverse as u64),
        ("MZD_DRM_YIELD_RECOVERY", DrmYieldReason::Recovery as u64),
        (
            "MZD_DRM_YIELD_BOOT_PROMPT",
            DrmYieldReason::BootPrompt as u64,
        ),
        ("MZD_BT_FLAG_DISCOVERABLE", u64::from(BT_FLAG_DISCOVERABLE)),
        ("MZD_BT_FLAG_PAIRABLE", u64::from(BT_FLAG_PAIRABLE)),
        ("MZD_BT_FLAG_READY", u64::from(BT_FLAG_READY)),
        (
            "MZD_USB_BUNDLE_FLAG_PRESENT",
            u64::from(USB_BUNDLE_FLAG_PRESENT),
        ),
        (
            "MZD_USB_BUNDLE_FLAG_CAN_INSTALL",
            u64::from(USB_BUNDLE_FLAG_CAN_INSTALL),
        ),
        (
            "MZD_USB_BUNDLE_FLAG_HAS_INITRAMFS",
            u64::from(USB_BUNDLE_FLAG_HAS_INITRAMFS),
        ),
        ("MZD_USB_UPDATE_INSTALL", UsbUpdateMode::Install as u64),
        ("MZD_USB_UPDATE_TRY", UsbUpdateMode::Try as u64),
        ("MZD_SIM_INJECT_USB_BUNDLE", 12),
        (
            "MZD_VOL_ORIGIN_USER_KNOB",
            VolumeEventOrigin::UserKnob as u64,
        ),
        ("MZD_VOL_ORIGIN_USER_SWC", VolumeEventOrigin::UserSwc as u64),
        (
            "MZD_VOL_ORIGIN_USER_MUTE",
            VolumeEventOrigin::UserMute as u64,
        ),
        (
            "MZD_VOL_ORIGIN_HW_SYNC",
            VolumeEventOrigin::HardwareSync as u64,
        ),
        ("MZD_TIME_SRC_UNKNOWN", TimeSource::Unknown as u64),
        ("MZD_TIME_SRC_GNSS", TimeSource::Gnss as u64),
        ("MZD_TIME_SRC_RTC", TimeSource::Rtc as u64),
        ("MZD_TIME_SRC_VEHICLE_BUS", TimeSource::VehicleBus as u64),
        ("MZD_TIME_SRC_SIM", TimeSource::Sim as u64),
        ("MZD_TIME_FLAG_VALID", u64::from(TIME_FLAG_VALID)),
        (
            "MZD_TIME_FLAG_HAS_UTC_OFFSET",
            u64::from(TIME_FLAG_HAS_UTC_OFFSET),
        ),
        (
            "MZD_TIME_FLAG_HAS_DST_OFFSET",
            u64::from(TIME_FLAG_HAS_DST_OFFSET),
        ),
        (
            "MZD_TIME_FLAG_HAS_UNCERTAINTY",
            u64::from(TIME_FLAG_HAS_UNCERTAINTY),
        ),
        ("MZD_SIM_INJECT_TIME_OBSERVATION", 11),
        ("MZD_SIM_INJECT_POWERTRAIN", 13),
        ("MZD_PT_VALID_RPM", u64::from(PT_VALID_RPM)),
        ("MZD_PT_VALID_PCM_SPEED", u64::from(PT_VALID_PCM_SPEED)),
        ("MZD_PT_VALID_ACCEL_PEDAL", u64::from(PT_VALID_ACCEL_PEDAL)),
        (
            "MZD_PT_VALID_COOLANT_TEMP",
            u64::from(PT_VALID_COOLANT_TEMP),
        ),
        ("MZD_PT_VALID_BARO_KPA", u64::from(PT_VALID_BARO_KPA)),
        ("MZD_PT_VALID_ODOMETER_KM", u64::from(PT_VALID_ODOMETER_KM)),
        (
            "MZD_PT_VALID_AMBIENT_TEMP",
            u64::from(PT_VALID_AMBIENT_TEMP),
        ),
        (
            "MZD_PT_VALID_CAN_BATTERY_MV",
            u64::from(PT_VALID_CAN_BATTERY_MV),
        ),
        ("MZD_PT_VALID_FUEL_LEVEL", u64::from(PT_VALID_FUEL_LEVEL)),
        (
            "MZD_PT_VALID_STEERING_TORQUE",
            u64::from(PT_VALID_STEERING_TORQUE),
        ),
        ("MZD_PT_VALID_EPAS_POWER", u64::from(PT_VALID_EPAS_POWER)),
        ("MZD_SIM_INJECT_GNSS_FIX", 14),
        ("MZD_GNSS_FIX_INVALID", GnssFixQuality::Invalid as u64),
        ("MZD_GNSS_FIX_GPS", GnssFixQuality::Gps as u64),
        ("MZD_GNSS_FIX_DGPS", GnssFixQuality::Dgps as u64),
        (
            "MZD_GNSS_FIX_DEAD_RECKONING",
            GnssFixQuality::DeadReckoning as u64,
        ),
        ("MZD_GNSS_VALID_POS", u64::from(GNSS_VALID_POS)),
        ("MZD_GNSS_VALID_ALT", u64::from(GNSS_VALID_ALT)),
        ("MZD_GNSS_VALID_GEOID", u64::from(GNSS_VALID_GEOID)),
        ("MZD_GNSS_VALID_SPEED", u64::from(GNSS_VALID_SPEED)),
        ("MZD_GNSS_VALID_HEADING", u64::from(GNSS_VALID_HEADING)),
        ("MZD_GNSS_VALID_HDOP", u64::from(GNSS_VALID_HDOP)),
        ("MZD_GNSS_VALID_UTC", u64::from(GNSS_VALID_UTC)),
        (
            "MZD_GNSS_MAX_NMEA_SENTENCES",
            MAX_GNSS_NMEA_SENTENCES as u64,
        ),
        (
            "MZD_GNSS_MAX_NMEA_BYTES",
            MAX_GNSS_NMEA_SENTENCE_BYTES as u64,
        ),
        ("MZD_HELLO_CAP_BACKUP_CAMERA", 1 << 0),
        ("MZD_HELLO_CAP_CARPLAY", 1 << 1),
        ("MZD_HELLO_CAP_TUNER", 1 << 2),
        ("MZD_HELLO_CAP_HUD_LIVE_TX", 1 << 3),
        ("MZD_HELLO_CAP_BOSE_AMP", 1 << 4),
        ("MZD_HELLO_CAP_HUD", 1 << 5),
        ("MZD_CAM_SHM_MAGIC", u64::from(CAM_SHM_MAGIC)),
        ("MZD_CAM_SHM_HEADER_SIZE", CAM_SHM_HEADER_SIZE as u64),
        (
            "MZD_CAM_SHM_PROVIDER_MZD_CAM",
            u64::from(CAM_SHM_PROVIDER_MZD_CAM),
        ),
        (
            "MZD_CAM_PIXFMT_RGB565_PINGPONG",
            u64::from(CAM_PIXFMT_RGB565_PINGPONG),
        ),
        ("MZD_CAM_SHM_SIG_UNKNOWN", u64::from(CAM_SHM_SIGNAL_UNKNOWN)),
        ("MZD_CAM_SHM_SIG_WARMING", u64::from(CAM_SHM_SIGNAL_WARMING)),
        ("MZD_CAM_SHM_SIG_LOCKED", u64::from(CAM_SHM_SIGNAL_LOCKED)),
        ("MZD_CAM_SHM_SLOT0_OFFSET", CAM_SHM_SLOT0_OFFSET as u64),
        (
            "MZD_CAM_SHM_SLOT_STRIDE_BYTES",
            CAM_SHM_SLOT_STRIDE_BYTES as u64,
        ),
        ("MZD_CAM_SHM_TOTAL_BYTES", CAM_SHM_TOTAL_BYTES as u64),
        ("MZD_FOURCC_RG16", u64::from(FOURCC_RG16)),
        ("MZD_FOURCC_NV12", u64::from(FOURCC_NV12)),
        ("MZD_FOURCC_YU12", u64::from(FOURCC_YU12)),
        (
            "MZD_PRESENT_FLAG_RIGHT_EDGE_LUMA",
            u64::from(PRESENT_FLAG_RIGHT_EDGE_LUMA),
        ),
        (
            "MZD_PRESENT_FLAG_CAM_SIGNAL",
            u64::from(PRESENT_FLAG_CAM_SIGNAL),
        ),
        ("MZD_DISPLAY_SHM_MAGIC", u64::from(DISPLAY_SHM_MAGIC)),
        ("MZD_DISPLAY_SHM_VERSION", u64::from(DISPLAY_SHM_VERSION)),
        (
            "MZD_DISPLAY_SHM_HEADER_SIZE",
            u64::from(DISPLAY_SHM_HEADER_SIZE),
        ),
        ("MZD_DISPLAY_SHM_WIDTH", u64::from(DISPLAY_SHM_WIDTH)),
        ("MZD_DISPLAY_SHM_HEIGHT", u64::from(DISPLAY_SHM_HEIGHT)),
        (
            "MZD_DISPLAY_SHM_STRIDE_BYTES",
            u64::from(DISPLAY_SHM_STRIDE_BYTES),
        ),
        (
            "MZD_DISPLAY_PIXFMT_XRGB8888",
            u64::from(DISPLAY_PIXFMT_XRGB8888),
        ),
        (
            "MZD_DISPLAY_PIXFMT_RGBA8888",
            u64::from(DISPLAY_PIXFMT_RGBA8888),
        ),
        (
            "MZD_DISPLAY_SHM_SLOT0_OFFSET",
            DISPLAY_SHM_SLOT0_OFFSET as u64,
        ),
        (
            "MZD_DISPLAY_SHM_SLOT_STRIDE_BYTES",
            DISPLAY_SHM_SLOT_STRIDE_BYTES as u64,
        ),
        (
            "MZD_DISPLAY_SHM_TOTAL_BYTES",
            DISPLAY_SHM_TOTAL_BYTES as u64,
        ),
        ("sizeof_state_shm", size_of::<MzdStateShm>() as u64),
        ("alignof_state_shm", align_of::<MzdStateShm>() as u64),
        ("off_state_seq", offset_of!(MzdStateShm, seq) as u64),
        ("off_state_flags", offset_of!(MzdStateShm, flags) as u64),
        ("off_state_mono_ms", offset_of!(MzdStateShm, mono_ms) as u64),
        (
            "off_state_battery_mv",
            offset_of!(MzdStateShm, battery_mv) as u64,
        ),
        (
            "off_state_steering",
            offset_of!(MzdStateShm, steering_deg_x10) as u64,
        ),
        ("off_state_volume", offset_of!(MzdStateShm, volume) as u64),
        (
            "off_state_boot_phase",
            offset_of!(MzdStateShm, boot_phase) as u64,
        ),
        (
            "off_state_power_phase",
            offset_of!(MzdStateShm, power_phase) as u64,
        ),
        (
            "off_state_reserved",
            offset_of!(MzdStateShm, _reserved) as u64,
        ),
        ("sizeof_input_event", size_of::<MzdInputEvent>() as u64),
        ("off_input_kind", offset_of!(MzdInputEvent, kind) as u64),
        ("off_input_flags", offset_of!(MzdInputEvent, flags) as u64),
        ("off_input_x", offset_of!(MzdInputEvent, x) as u64),
        ("off_input_seq", offset_of!(MzdInputEvent, seq) as u64),
        ("sizeof_hal_hdr", size_of::<MzdHalHdr>() as u64),
        ("off_hal_op", offset_of!(MzdHalHdr, op) as u64),
        ("off_hal_flags", offset_of!(MzdHalHdr, flags) as u64),
        ("off_hal_status", offset_of!(MzdHalHdr, status) as u64),
        ("off_hal_id", offset_of!(MzdHalHdr, id) as u64),
        (
            "off_hal_payload_len",
            offset_of!(MzdHalHdr, payload_len) as u64,
        ),
        ("sizeof_cam_shm_hdr", size_of::<CamShmHeader>() as u64),
        (
            "off_cam_provider_kind",
            offset_of!(CamShmHeader, provider_kind) as u64,
        ),
        ("off_cam_demand", offset_of!(CamShmHeader, demand) as u64),
        (
            "off_cam_signal_state",
            offset_of!(CamShmHeader, camera_signal_state) as u64,
        ),
        (
            "off_cam_active_slot",
            offset_of!(CamShmHeader, active_slot) as u64,
        ),
        (
            "off_cam_pixel_format",
            offset_of!(CamShmHeader, pixel_format) as u64,
        ),
        (
            "off_cam_slot_stride",
            offset_of!(CamShmHeader, slot_stride_bytes) as u64,
        ),
        ("sizeof_evt_hello", 40),
        ("sizeof_evt_volume_ui", 8),
        ("sizeof_evt_yield_drm", 4),
        ("sizeof_evt_flight_recorder", 12),
        ("sizeof_evt_time_observation", 32),
        ("sizeof_evt_usb_bundle_ready", 16),
        ("sizeof_evt_powertrain", 32),
        ("sizeof_evt_gnss_fix", 48),
        ("sizeof_cmd_usb_update", 1),
        ("sizeof_cmd_night_trim", 4),
        ("sizeof_cmd_set_backlight_scale", 4),
        ("off_cmd_backlight_scale_pct", 0),
        ("off_cmd_backlight_ramp_ms", 2),
        ("sizeof_cmd_radio_coex", 4),
        ("sizeof_cmd_guest_ready", 4),
        ("sizeof_setting_payload", 8),
        ("sizeof_dmabuf_reg_v1", size_of::<DmabufRegV1>() as u64),
        ("sizeof_dmabuf_reg_v2", size_of::<DmabufRegV2>() as u64),
        ("sizeof_dmabuf_present", size_of::<DmabufPresent>() as u64),
        ("sizeof_dmabuf_stop", size_of::<DmabufStop>() as u64),
        ("sizeof_dmabuf_release", size_of::<DmabufRelease>() as u64),
        (
            "sizeof_display_shm_hdr",
            size_of::<DisplayShmHeader>() as u64,
        ),
        (
            "alignof_display_shm_hdr",
            align_of::<DisplayShmHeader>() as u64,
        ),
        ("off_display_seq", offset_of!(DisplayShmHeader, seq) as u64),
        (
            "off_display_width",
            offset_of!(DisplayShmHeader, width) as u64,
        ),
        (
            "off_display_height",
            offset_of!(DisplayShmHeader, height) as u64,
        ),
        (
            "off_display_stride",
            offset_of!(DisplayShmHeader, stride_bytes) as u64,
        ),
        (
            "off_display_pixfmt",
            offset_of!(DisplayShmHeader, pixel_format) as u64,
        ),
        (
            "off_display_active_slot",
            offset_of!(DisplayShmHeader, active_slot) as u64,
        ),
        (
            "off_display_slot_stride",
            offset_of!(DisplayShmHeader, slot_stride_bytes) as u64,
        ),
        (
            "off_display_reserved",
            offset_of!(DisplayShmHeader, _reserved) as u64,
        ),
    ];
    for &(key, expected_val) in expected_constants {
        let actual = *c
            .get(key)
            .unwrap_or_else(|| panic!("missing C11 constant '{key}'"));
        assert_eq!(
            actual, expected_val,
            "C11 <-> Rust constant mismatch for '{key}'"
        );
    }

    // 6. Assert raw struct byte-for-byte parity (state.shm, live seqlock, input.sock, camera.shm, DMABUF).
    let expected_state = MzdStateShm {
        magic: MZD_STATE_MAGIC,
        version: MZD_STATE_VERSION,
        size_bytes: MZD_STATE_SIZE,
        seq: 42,
        flags: MzdFlags::REVERSE_ACTIVE
            | MzdFlags::ACC_ON
            | MzdFlags::BOSE_AMP
            | MzdFlags::HAL_READY
            | MzdFlags::GUEST_READY
            | MzdFlags::BT_PAIRING_ACTIVE
            | MzdFlags::CRASH_RECOVERY
            | MzdFlags::POWER_HOLD_ACTIVE
            | MzdFlags::BATTERY_FRESH
            | MzdFlags::LIVE_USB,
        mono_ms: 0x0102_0304_0506_0708,
        battery_mv: 14_125,
        speed_kph_x10: 645,
        steering_deg_x10: -245,
        backlight_pct: 72,
        scrim_alpha: 18,
        volume: 23,
        max_volume: 63,
        active_stream: AudioStream::Nav as u8,
        gear: VehicleGear::Reverse as u8,
        ignition: IgnitionState::Run as u8,
        camera_sig_state: CameraSignalState::Locked as u8,
        boot_phase: 2,
        power_phase: PowerPhase::PowerHold as u8,
        _reserved: [0; 24],
    };
    assert_eq!(
        records.remove("state_shm").expect("state_shm").as_slice(),
        raw_bytes_of(&expected_state),
        "mzd_state_shm raw 64-byte mismatch"
    );

    let live_raw = records.remove("live_state_shm").expect("live_state_shm");
    assert_eq!(live_raw.len(), 64);
    let mut live_words = [0u32; 16];
    for (dst, chunk) in live_words.iter_mut().zip(live_raw.chunks_exact(4)) {
        *dst = u32::from_ne_bytes(chunk.try_into().unwrap());
    }
    let decoded_live = MzdStateShm::from_words(&live_words);
    assert!(decoded_live.is_valid_header());
    assert_eq!(decoded_live.seq, 2);
    assert_eq!(decoded_live.flags, expected_live_shm.flags);
    assert_eq!(decoded_live.mono_ms, expected_live_shm.mono_ms);
    assert_eq!(decoded_live.battery_mv, expected_live_shm.battery_mv);
    assert_eq!(decoded_live.speed_kph_x10, expected_live_shm.speed_kph_x10);
    assert_eq!(
        decoded_live.steering_deg_x10,
        expected_live_shm.steering_deg_x10
    );
    assert_eq!(decoded_live.volume, expected_live_shm.volume);
    assert!(decoded_live.is_guest_ready());
    assert!(decoded_live.is_bt_pairing_active());
    assert!(decoded_live.is_crash_recovery());

    let expected_rot = MzdInputEvent {
        ts_ms: 987_654,
        kind: InputKind::Rotary as u8,
        code: RotaryId::Commander as u8,
        phase: 0,
        flags: INPUT_FLAG_REVERSE_ACTIVE | INPUT_FLAG_SIM,
        x: -3,
        y: 0,
        seq: 12_345,
    };
    let rot_bytes = records.remove("input_rotary").expect("input_rotary");
    assert_eq!(rot_bytes.as_slice(), expected_rot.to_le_bytes());
    let rot_arr: [u8; 16] = rot_bytes.as_slice().try_into().unwrap();
    assert_eq!(MzdInputEvent::from_le_bytes(&rot_arr), expected_rot);

    let expected_touch = MzdInputEvent {
        ts_ms: 112_233,
        kind: InputKind::Touch as u8,
        code: 2,
        phase: InputPhase::Move as u8,
        flags: INPUT_FLAG_WAKE_CONSUMED,
        x: 612,
        y: 319,
        seq: 77,
    };
    assert_eq!(
        records
            .remove("input_touch")
            .expect("input_touch")
            .as_slice(),
        expected_touch.to_le_bytes()
    );

    let expected_cam_shm = CamShmHeader {
        magic: CAM_SHM_MAGIC,
        active: 1,
        frame_seq: 88,
        width: 720,
        height: 480,
        fps_x10: 600,
        provider_kind: CAM_SHM_PROVIDER_MZD_CAM,
        demand: 1,
        direct_fb: 0,
        camera_signal_state: CAM_SHM_SIGNAL_LOCKED,
        active_slot: 1,
        pixel_format: CAM_PIXFMT_RGB565_PINGPONG,
        slot_stride_bytes: CAM_SHM_SLOT_STRIDE_BYTES as u32,
        reserved_tail: [0; 3],
    };
    assert_eq!(
        records
            .remove("cam_shm_hdr")
            .expect("cam_shm_hdr")
            .as_slice(),
        raw_bytes_of(&expected_cam_shm),
        "mzd_cam_shm_hdr raw 64-byte mismatch"
    );

    let expected_disp_shm = DisplayShmHeader {
        magic: DISPLAY_SHM_MAGIC,
        version: DISPLAY_SHM_VERSION,
        size_bytes: DISPLAY_SHM_HEADER_SIZE,
        seq: 6,
        flags: 0,
        width: DISPLAY_SHM_WIDTH,
        height: DISPLAY_SHM_HEIGHT,
        stride_bytes: DISPLAY_SHM_STRIDE_BYTES,
        pixel_format: DISPLAY_PIXFMT_RGBA8888,
        active_slot: 1,
        slot_stride_bytes: DISPLAY_SHM_SLOT_STRIDE_BYTES as u32,
        _reserved: [0; 24],
    };
    assert_eq!(
        records
            .remove("display_shm_hdr")
            .expect("display_shm_hdr")
            .as_slice(),
        raw_bytes_of(&expected_disp_shm),
        "mzd_display_shm_hdr raw 64-byte mismatch"
    );
    let mut disp_px = vec![0u32; DISPLAY_SHM_PIXEL_COUNT];
    assert_eq!(
        live_disp_host.read_latest_xrgb(&mut disp_px),
        Some(2),
        "Rust DisplayShmHost must read C11 mzd_display_shm_present() frame cleanly"
    );
    assert_eq!(disp_px[0], 0x0011_2233);
    assert_eq!(disp_px[DISPLAY_SHM_PIXEL_COUNT - 1], 0x00CA_FE42);

    let expected_reg1 = DmabufRegV1 {
        cmd: 1,
        count: 6,
        width: 800,
        height: 480,
        y_stride: 800,
        u_offset: 384_000,
        v_offset: 0,
        uv_stride: 800,
        buf_size: 576_000,
    };
    let expected_reg2 = DmabufRegV2 {
        cmd: 4,
        count: 4,
        width: 800,
        height: 480,
        y_stride: 1600,
        u_offset: 0,
        v_offset: 0,
        uv_stride: 0,
        buf_size: 768_000,
        fourcc: FOURCC_RG16,
    };
    let expected_pres = DmabufPresent {
        cmd: 2,
        buf_idx: 2,
        seq: 4096,
        fps_x10: 600,
        meta_word: DmabufPresent::encode_camera_signal(CameraSignalState::Locked),
    };
    let expected_stop = DmabufStop { cmd: 3 };
    let expected_rel = DmabufRelease::new(3);
    assert_eq!(
        records
            .remove("dmabuf_reg_v1")
            .expect("dmabuf_reg_v1")
            .as_slice(),
        raw_bytes_of(&expected_reg1)
    );
    assert_eq!(
        records
            .remove("dmabuf_reg_v2")
            .expect("dmabuf_reg_v2")
            .as_slice(),
        raw_bytes_of(&expected_reg2)
    );
    assert_eq!(
        records
            .remove("dmabuf_present")
            .expect("dmabuf_present")
            .as_slice(),
        raw_bytes_of(&expected_pres)
    );
    assert_eq!(
        records
            .remove("dmabuf_stop")
            .expect("dmabuf_stop")
            .as_slice(),
        raw_bytes_of(&expected_stop)
    );
    assert_eq!(
        records
            .remove("dmabuf_release")
            .expect("dmabuf_release")
            .as_slice(),
        raw_bytes_of(&expected_rel)
    );

    // 7. Assert byte-for-byte parity across ALL 20 HAL Event/Ack wire frames.
    assert_frame_parity(
        &mut records,
        "evt_hello",
        HalFrame::Hello(Box::new(HalHello {
            board_id: "mazda3-gen1".to_owned(),
            display: [800, 480],
            has_backup_camera: true,
            has_carplay: false,
            has_tuner: true,
            has_hud: true,
            hud_support: CapabilitySupport::OptInExperimental,
            hud_live_tx_enabled: false,
            bose_amp: true,
            max_volume: 63,
            region: VehicleRegion::NorthAmerica,
            boot1_bytes: 16_777_216,
            verified_eq_mask: AudioEqParam::Bass.mask_bit() | AudioEqParam::Treble.mask_bit(),
            verified_bcm_mask: VehicleSettingKey::WalkAwayLock.mask_bit()
                | VehicleSettingKey::HudTilt.mask_bit(),
            audio_eq: vec![AudioEqDescriptor {
                param: AudioEqParam::Bass,
                support: CapabilitySupport::Verified,
                min: -6,
                max: 6,
                default: 0,
                live_tx: true,
            }],
            vehicle_settings: vec![VehicleSettingDescriptor {
                key_id: VehicleSettingKey::WalkAwayLock,
                key: "walk_away_lock".to_owned(),
                support: CapabilitySupport::Verified,
                value_kind: 0,
                live_tx: true,
            }],
            guest_storage: GuestStorageInfo {
                path: "/var/lib/mzd/guest/demo".to_owned(),
                backing: GuestStorageBacking::Boot1,
                quota_bytes: 33_554_432,
            },
        })),
    );
    assert_frame_parity(
        &mut records,
        "evt_reverse",
        HalFrame::Event(HalEvent::Reverse {
            engaged: true,
            source: ReverseSource::Gpio,
        }),
    );
    assert_frame_parity(
        &mut records,
        "evt_camera",
        HalFrame::Event(HalEvent::Camera {
            signal: CameraSignalState::Locked,
            standard: VideoStandard::Ntsc,
            power_good: true,
        }),
    );
    let mut eq_map = BTreeMap::new();
    eq_map.insert(AudioEqParam::Bass, -3);
    assert_frame_parity(
        &mut records,
        "evt_audio",
        HalFrame::Event(HalEvent::Audio {
            active_stream: AudioStream::Nav,
            latched_stream: AudioStream::Nav,
            volume: 28,
            media_volume: 22,
            nav_volume: 28,
            call_volume: 35,
            max_volume: 63,
            muted: true,
            ducked: true,
            mic_enabled: false,
            bose_amp: true,
            eq: eq_map,
        }),
    );
    assert_frame_parity(
        &mut records,
        "evt_display",
        HalFrame::Event(HalEvent::Display {
            backlight_pct: 45,
            scrim_alpha: 120,
            night_mode: true,
            screen_off: false,
            drm_failover: true,
            reverse_override: false,
            last_wake: Some("commander".to_owned()),
        }),
    );
    assert_frame_parity(
        &mut records,
        "evt_power",
        HalFrame::Event(HalEvent::Power {
            acc_on: true,
            ignition: IgnitionState::Run,
            battery_mv: Some(13_950),
            prewake_active: false,
            stealth_dark: false,
            quiescing: true,
            power_hold_active: true,
            battery_fresh: true,
            power_phase: PowerPhase::Quiescing,
        }),
    );
    assert_frame_parity(
        &mut records,
        "evt_door_unlock",
        HalFrame::Event(HalEvent::DoorUnlockWake),
    );
    assert_frame_parity(
        &mut records,
        "evt_shutdown",
        HalFrame::Event(HalEvent::ShutdownRequested {
            reason: ShutdownReason::AccOff,
            deadline_ms: GUEST_QUIESCE_BUDGET_MS,
        }),
    );
    assert_frame_parity(
        &mut records,
        "evt_watchdog",
        HalFrame::Event(HalEvent::WatchdogHeartbeat {
            seq: 9001,
            uptime_ms: 1_234_567_890,
        }),
    );
    assert_frame_parity(
        &mut records,
        "evt_vehicle",
        HalFrame::Event(HalEvent::Vehicle {
            speed_kph_x10: 1042,
            gear: VehicleGear::Drive,
            parking_brake: false,
            steering_deg_x10: -135,
            night_mode: true,
            dimmer_level: 6,
        }),
    );
    assert_frame_parity(
        &mut records,
        "evt_tuner",
        HalFrame::Event(HalEvent::Tuner {
            band: RadioBand::Fm,
            freq_khz: 89_900,
            station: Some("WORT".to_owned()),
            radio_text: Some("Jazz Evening".to_owned()),
            pty: Some("Public".to_owned()),
            stereo: true,
            signal: 84,
            hd_subchannel: Some(2),
        }),
    );
    assert_frame_parity(
        &mut records,
        "evt_bluetooth",
        HalFrame::Event(HalEvent::Bluetooth {
            adapter_name: "Mazda".to_owned(),
            discoverable: true,
            remaining_s: 120,
            pairable: true,
            bt_ready: true,
            devices: vec![BluetoothDevice {
                address: "AA:BB:CC:DD:EE:FF".to_owned(),
                name: "Phone".to_owned(),
                connected: true,
                connecting: false,
            }],
            fault: Some("none".to_owned()),
        }),
    );
    assert_frame_parity(
        &mut records,
        "evt_bt_ssp_req",
        HalFrame::Event(HalEvent::BtSspRequest {
            address: "11:22:33:44:55:66".to_owned(),
            name: "DriverPhone".to_owned(),
            passkey: 654_321,
        }),
    );
    assert_frame_parity(
        &mut records,
        "evt_bt_ssp_cleared",
        HalFrame::Event(HalEvent::BtSspCleared),
    );
    assert_frame_parity(
        &mut records,
        "evt_vehicle_setting",
        HalFrame::Event(HalEvent::VehicleSetting {
            key_id: VehicleSettingKey::HudTilt,
            key: "hud_tilt".to_owned(),
            value: VehicleSettingValue::Int(-2),
        }),
    );
    assert_frame_parity(
        &mut records,
        "evt_lifecycle",
        HalFrame::Event(HalEvent::Lifecycle {
            storage: GuestStorageBacking::Removable,
            can_reboot_stock: true,
            can_uninstall: false,
            usb_update_ready: true,
            first_boot_notice: false,
            interlock_block: InterlockBlock::NotParked,
        }),
    );
    assert_frame_parity(
        &mut records,
        "evt_volume_ui",
        HalFrame::Event(HalEvent::VolumeUi(VolumeUiEvent {
            display_stream: AudioStream::Media,
            latched_stream: AudioStream::Nav,
            level: 19,
            max_level: 63,
            music_muted: true,
            user_initiated: true,
            event_origin: VolumeEventOrigin::UserMute,
        })),
    );
    assert_frame_parity(
        &mut records,
        "evt_yield_drm",
        HalFrame::Event(HalEvent::YieldDrmMaster {
            reason: DrmYieldReason::Reverse,
            deadline_ms: 150,
        }),
    );
    assert_frame_parity(
        &mut records,
        "evt_yield_drm_boot_prompt",
        HalFrame::Event(HalEvent::YieldDrmMaster {
            reason: DrmYieldReason::BootPrompt,
            deadline_ms: BOOT_PROMPT_YIELD_TIMEOUT_MS as u16,
        }),
    );
    assert_frame_parity(
        &mut records,
        "evt_usb_bundle_ready",
        HalFrame::Event(HalEvent::UsbBundleReady(UsbBundleInfo {
            present: true,
            can_install: true,
            has_initramfs: true,
            schema: 1,
            kernel_bytes: 4_123_456,
            initramfs_bytes: 5_123_456,
            total_bytes: 9_292_590,
            name: "Greenlight".to_owned(),
            version: "0.5.0".to_owned(),
            board: "mazda-gen1-imx6q".to_owned(),
            sha256: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_owned(),
            bundle_dir: "/run/mzd/usb-bundle/sda1".to_owned(),
        })),
    );
    assert_frame_parity(
        &mut records,
        "evt_usb_bundle_removed",
        HalFrame::Event(HalEvent::UsbBundleReady(UsbBundleInfo::absent())),
    );
    assert_frame_parity(
        &mut records,
        "evt_powertrain",
        HalFrame::Event(HalEvent::Powertrain(PowertrainTelemetry {
            engine_rpm: Some(1_478),
            pcm_speed_kph_x100: Some(2_506),
            accel_pedal_raw: Some(145),
            coolant_temp_c: Some(85),
            baro_kpa: Some(98),
            odometer_km: Some(123_456),
            ambient_temp_c: Some(-2),
            can_battery_mv: Some(14_500),
            fuel_level_raw: Some(60),
            steering_torque: Some(-30),
            epas_assist_power: Some(15),
        })),
    );
    assert_frame_parity(
        &mut records,
        "evt_gnss_fix",
        HalFrame::Event(HalEvent::GnssFix(GnssFixObservation {
            observed_mono_ms: 42_500,
            utc_ms: Some(1_775_845_797_000),
            fix_quality: GnssFixQuality::Gps,
            satellites: 9,
            lat_e7: Some(342_402_940),
            lon_e7: Some(-778_816_837),
            alt_mm: Some(12_340),
            geoid_sep_mm: Some(-33_800),
            speed_cm_s: Some(643),
            heading_mdeg: Some(180_250),
            hdop_e2: Some(125),
            nmea_sentences: vec![
                "$GPGGA,182957.000,3414.41764,N,07752.90102,W,1,09,1.25,12.34,M,-33.80,M,,*6F"
                    .to_owned(),
                "$GPRMC,182957.000,A,3414.41764,N,07752.90102,W,12.50,180.25,100426,,,A*4A"
                    .to_owned(),
                "$GPVTG,180.25,T,,M,12.50,N,23.15,K,A*30".to_owned(),
            ],
        })),
    );
    assert_frame_parity(
        &mut records,
        "evt_flight_recorder",
        HalFrame::Event(HalEvent::FlightRecorder {
            chunk_index: 0,
            total_chunks: 2,
            total_entries: 128,
            dropped_entries: 4,
            text: "100ms rev=1\n104ms drm_failover=1\n".to_owned(),
        }),
    );
    assert_frame_parity(
        &mut records,
        "evt_time_observation",
        HalFrame::Event(HalEvent::TimeObservation(TimeObservation {
            source: TimeSource::Gnss,
            valid: true,
            observed_mono_ms: 12_340,
            utc_ms: Some(1_765_315_200_000),
            utc_offset_min: Some(-360),
            dst_offset_min: Some(60),
            uncertainty_ms: Some(250),
        })),
    );
    assert_frame_parity(
        &mut records,
        "evt_ack",
        HalFrame::Ack {
            id: 77,
            ack: HalAck {
                status: AckStatus::InhibitedByReverse,
                detail: "reverse active".to_owned(),
                persisted: true,
            },
        },
    );

    // 8. Assert byte-for-byte parity across ALL 39 HAL Command wire frames (+ both GuestReady caps).
    let cmd_cases: Vec<(&str, u32, bool, HalCommand)> = vec![
        (
            "cmd_set_volume",
            1,
            true,
            HalCommand::SetVolume {
                level: 24,
                stream: Some(AudioStream::Media),
            },
        ),
        (
            "cmd_adjust_volume",
            2,
            false,
            HalCommand::AdjustVolume { delta: -3 },
        ),
        ("cmd_set_mute", 3, true, HalCommand::SetMute { muted: true }),
        (
            "cmd_set_audio_focus",
            4,
            true,
            HalCommand::SetAudioFocus {
                stream: AudioStream::Nav,
                active: true,
            },
        ),
        (
            "cmd_set_volume_hold",
            5,
            true,
            HalCommand::SetVolumeHudHold { active: true },
        ),
        (
            "cmd_set_eq",
            6,
            true,
            HalCommand::SetEq {
                param: AudioEqParam::Treble,
                value: -4,
            },
        ),
        (
            "cmd_set_brightness",
            7,
            true,
            HalCommand::SetBrightness { percent: 75 },
        ),
        (
            "cmd_set_bright_step",
            8,
            true,
            HalCommand::SetBrightnessStep { step: -2 },
        ),
        (
            "cmd_set_night_mode",
            9,
            true,
            HalCommand::SetNightMode {
                mode: NightModePolicy::Night,
            },
        ),
        (
            "cmd_set_screen_off",
            10,
            true,
            HalCommand::SetScreenOff { off: true },
        ),
        (
            "cmd_set_screen_timeout",
            11,
            true,
            HalCommand::SetScreenOffTimeout {
                seconds: 60,
                wake_for_nav: Some(true),
            },
        ),
        ("cmd_claim_drm", 12, true, HalCommand::ClaimDrmMaster),
        (
            "cmd_set_night_trim",
            13,
            true,
            HalCommand::SetNightTrimStep { step: -5 },
        ),
        ("cmd_drm_yielded", 14, false, HalCommand::DrmYielded),
        (
            "cmd_set_backlight_scale",
            15,
            true,
            HalCommand::SetBacklightScale {
                scale_pct: 28,
                ramp_ms: 380,
            },
        ),
        (
            "cmd_tune_radio",
            16,
            true,
            HalCommand::TuneRadio {
                band: RadioBand::Fm,
                freq_khz: 101_500,
            },
        ),
        (
            "cmd_seek_radio",
            17,
            true,
            HalCommand::SeekRadio { up: true },
        ),
        (
            "cmd_set_hud_nav",
            18,
            true,
            HalCommand::SetHudNav {
                source: HudGuidanceSource::Guest,
                maneuver: "turn_left".to_owned(),
                distance_m: 250,
                road: Some("Main St".to_owned()),
                speed_limit_kph: Some(55),
            },
        ),
        (
            "cmd_set_hud_brightness",
            19,
            true,
            HalCommand::SetHudBrightness { percent: 80 },
        ),
        (
            "cmd_clear_hud",
            20,
            true,
            HalCommand::ClearHud {
                source: HudGuidanceSource::Guest,
            },
        ),
        (
            "cmd_set_veh_setting",
            21,
            true,
            HalCommand::SetVehicleSetting {
                key_id: VehicleSettingKey::WalkAwayLock,
                key: "walk_away_lock".to_owned(),
                value: VehicleSettingValue::Bool(true),
            },
        ),
        ("cmd_bt_pair", 22, true, HalCommand::BtStartPairing),
        ("cmd_bt_cancel", 23, true, HalCommand::BtCancelPairing),
        (
            "cmd_bt_respond_ssp",
            24,
            true,
            HalCommand::BtRespondSsp {
                address: "AA:BB:CC:DD:EE:FF".to_owned(),
                accepted: true,
            },
        ),
        (
            "cmd_bt_connect",
            25,
            true,
            HalCommand::BtConnect {
                address: "AA:BB:CC:DD:EE:FF".to_owned(),
            },
        ),
        (
            "cmd_bt_disconnect",
            26,
            true,
            HalCommand::BtDisconnect {
                address: "AA:BB:CC:DD:EE:FF".to_owned(),
            },
        ),
        (
            "cmd_bt_forget",
            27,
            true,
            HalCommand::BtForget {
                address: "AA:BB:CC:DD:EE:FF".to_owned(),
            },
        ),
        ("cmd_bt_clear_all", 28, true, HalCommand::BtClearAll),
        (
            "cmd_set_radio_coex",
            29,
            true,
            HalCommand::SetRadioCoex {
                wifi_priority: true,
            },
        ),
        (
            "cmd_power_hold",
            30,
            true,
            HalCommand::PowerHold { hold: true },
        ),
        (
            "cmd_guest_ready_default",
            31,
            true,
            HalCommand::GuestReady { caps: 0 },
        ),
        (
            "cmd_guest_ready_rev",
            32,
            true,
            HalCommand::GuestReady {
                caps: GUEST_CAP_REVERSE_RENDER,
            },
        ),
        (
            "cmd_guest_ready_boot_ui",
            43,
            true,
            HalCommand::GuestReady {
                caps: GUEST_CAP_BOOT_UI,
            },
        ),
        ("cmd_powerdown_ready", 33, true, HalCommand::PowerdownReady),
        (
            "cmd_guest_heartbeat",
            34,
            false,
            HalCommand::GuestHeartbeat { seq: 42 },
        ),
        ("cmd_sync_storage", 35, true, HalCommand::SyncGuestStorage),
        ("cmd_reboot_stock", 36, true, HalCommand::RebootStock),
        ("cmd_uninstall", 37, true, HalCommand::Uninstall),
        (
            "cmd_usb_update_install",
            38,
            true,
            HalCommand::UsbUpdate {
                mode: UsbUpdateMode::Install,
            },
        ),
        (
            "cmd_usb_update_try",
            44,
            true,
            HalCommand::UsbUpdate {
                mode: UsbUpdateMode::Try,
            },
        ),
        (
            "cmd_dump_flight_rec",
            39,
            true,
            HalCommand::DumpFlightRecorder,
        ),
        ("cmd_enter_boot_menu", 46, true, HalCommand::EnterBootMenu),
        (
            "cmd_cam_test_pattern",
            40,
            true,
            HalCommand::CameraTestPattern { enabled: true },
        ),
        (
            "cmd_sim_inject_input",
            41,
            true,
            HalCommand::SimInject(SimInject::Input(MzdInputEvent {
                ts_ms: 555,
                kind: InputKind::Button as u8,
                code: mzd_protocol::CarKey::SwcMute as u8,
                phase: InputPhase::Down as u8,
                flags: INPUT_FLAG_SIM,
                x: 0,
                y: 0,
                seq: 9,
            })),
        ),
        (
            "cmd_sim_inject_time",
            42,
            true,
            HalCommand::SimInject(SimInject::TimeObservation(TimeObservation {
                source: TimeSource::Rtc,
                valid: true,
                observed_mono_ms: 5_500,
                utc_ms: Some(172_065_600_000),
                utc_offset_min: None,
                dst_offset_min: None,
                uncertainty_ms: Some(1_000),
            })),
        ),
        (
            "cmd_sim_inject_usb_bundle",
            46,
            true,
            HalCommand::SimInject(SimInject::UsbBundle(UsbBundleInfo {
                present: true,
                can_install: true,
                has_initramfs: false,
                schema: 1,
                kernel_bytes: 3_000_000,
                initramfs_bytes: 0,
                total_bytes: 3_050_000,
                name: "Demo OS".to_owned(),
                version: "1.2.3".to_owned(),
                board: "mazda-gen1-imx6q".to_owned(),
                sha256: String::new(),
                bundle_dir: String::new(),
            })),
        ),
        (
            "cmd_sim_inject_powertrain",
            47,
            true,
            HalCommand::SimInject(SimInject::Powertrain(PowertrainTelemetry {
                engine_rpm: Some(1_020),
                coolant_temp_c: Some(33),
                fuel_level_raw: Some(59),
                ..PowertrainTelemetry::default()
            })),
        ),
        (
            "cmd_sim_inject_gnss_fix",
            48,
            true,
            HalCommand::SimInject(SimInject::GnssFix(GnssFixObservation {
                observed_mono_ms: 55_000,
                utc_ms: Some(1_775_845_798_000),
                fix_quality: GnssFixQuality::Dgps,
                satellites: 11,
                lat_e7: Some(342_402_940),
                lon_e7: Some(-778_816_837),
                alt_mm: None,
                geoid_sep_mm: None,
                speed_cm_s: None,
                heading_mdeg: None,
                hdop_e2: Some(95),
                nmea_sentences: vec!["$GPHDT,180.2,T*3E".to_owned()],
            })),
        ),
    ];

    for (name, id, want_ack, cmd) in cmd_cases {
        assert_frame_parity(&mut records, name, HalFrame::Command { id, want_ack, cmd });
    }

    // 8b. Legacy 0-byte CmdUsbUpdate from C11 MUST decode cleanly as UsbUpdateMode::Install.
    let legacy_usb_update = records
        .remove("cmd_usb_update_legacy_0b")
        .expect("missing C11 golden record: cmd_usb_update_legacy_0b");
    assert_eq!(legacy_usb_update.len(), MZD_HAL_HDR_SIZE);
    assert_eq!(
        HalFrame::decode(&legacy_usb_update).expect("decode legacy 0-byte CmdUsbUpdate"),
        HalFrame::Command {
            id: 45,
            want_ack: true,
            cmd: HalCommand::UsbUpdate {
                mode: UsbUpdateMode::Install,
            },
        }
    );

    // 9. Canonical v1 CmdGuestReady is strictly 4 bytes: 0-byte frame emitted by C MUST fail closed!
    let trunc_guest_ready = records
        .remove("cmd_guest_ready_truncated_0b")
        .expect("missing C11 golden record: cmd_guest_ready_truncated_0b");
    assert_eq!(trunc_guest_ready.len(), MZD_HAL_HDR_SIZE);
    assert!(
        matches!(
            HalFrame::decode(&trunc_guest_ready),
            Err(mzd_protocol::ProtocolError::Truncated)
        ),
        "0-byte CmdGuestReady must be rejected fail-closed"
    );

    assert!(
        records.is_empty(),
        "unchecked C11 golden records remained: {:?}",
        records.keys().collect::<Vec<_>>()
    );
}
