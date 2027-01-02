/* SPDX-License-Identifier: GPL-3.0-or-later */
/*
 * mzd.h — Zero-dependency C11/C++17 binary C-ABI + TLV header for mzd-kit (/run/mzd/).
 *
 * Pure zero-JSON binary protocol across every /run/mzd/ endpoint:
 *   - /run/mzd/state.shm  : 64-byte MZDS atomic seqlock snapshot (< 50 ns)
 *   - /run/mzd/input.sock : 16-byte binary touch / rotary / button events (< 5 us)
 *   - /run/mzd/hal.sock   : 16-byte header + fixed LE payloads + 4-byte-aligned TLVs
 *   - /run/mzd/camera.sock & /run/mzd/video.sock : zero-copy SCM_RIGHTS DMABUF IPC
 *   - /run/mzd/vpu-stream.sock : length-prefixed H.264 Annex-B framing
 *
 * Byte-for-byte identical to Rust crate `mzd-protocol` on ARMv7, ARM64, and x86_64.
 */

#ifndef MZD_KIT_PROTOCOL_V1_H
#define MZD_KIT_PROTOCOL_V1_H

#include <stdint.h>
#include <stddef.h>
#include <stdbool.h>

#ifdef __cplusplus
extern "C" {
#endif

/* ── Compiler Portability Helpers (C11 & C++11/17) ───────────────────────── */

#if defined(__cplusplus) && __cplusplus >= 201103L
#define MZD_ALIGN64 alignas(64)
#define MZD_ALIGNOF(T) alignof(T)
#define MZD_STATIC_ASSERT(cond, msg) static_assert((cond), msg)
#elif defined(__STDC_VERSION__) && __STDC_VERSION__ >= 201112L
#define MZD_ALIGN64 _Alignas(64)
#define MZD_ALIGNOF(T) _Alignof(T)
#define MZD_STATIC_ASSERT(cond, msg) _Static_assert((cond), msg)
#else
#define MZD_ALIGN64 __attribute__((aligned(64)))
#define MZD_ALIGNOF(T) __alignof__(T)
#define MZD_STATIC_ASSERT(cond, msg)
#endif

#if defined(__cplusplus) && __cplusplus >= 201703L
#define MZD_UNUSED [[maybe_unused]]
#elif defined(__GNUC__) || defined(__clang__)
#define MZD_UNUSED __attribute__((unused))
#else
#define MZD_UNUSED
#endif

MZD_UNUSED static inline size_t mzd_align4(size_t len) {
    return (len + 3u) & ~(size_t)3u;
}

/* ── Runtime Paths & Hard Timing Ceilings ─────────────────────────────────── */

#define MZD_DEFAULT_RUN_DIR       "/run/mzd"
#define MZD_STATE_SHM_PATH        "/run/mzd/state.shm"
#define MZD_CAMERA_SHM_PATH       "/run/mzd/camera.shm"
#define MZD_INPUT_SOCK_PATH       "/run/mzd/input.sock"
#define MZD_HAL_SOCK_PATH         "/run/mzd/hal.sock"
#define MZD_CAMERA_SOCK_PATH      "/run/mzd/camera.sock"
#define MZD_VIDEO_SOCK_PATH       "/run/mzd/video.sock"
#define MZD_VPU_STREAM_SOCK_PATH  "/run/mzd/vpu-stream.sock"
#define MZD_HEALTHY_PATH          "/run/mzd/healthy" /* owned & written by mzdd on CmdGuestReady */
#define MZD_GUEST_ROOT_DIR        "/var/lib/mzd/guest"
#define MZD_ENV_SIM_DISPLAY_SHM   "MZD_SIM_DISPLAY_SHM" /* simulator-only (mzd-vm), never on car */

#define MZD_PROTOCOL_VERSION           1u
#define MZD_MAX_HAL_PAYLOAD_BYTES      16384u
#define MZD_MAX_VPU_FRAME_BYTES        4194304u /* 4 MiB */
#define MZD_MAX_DMABUF_FDS             16u
#define MZD_MIN_PLAUSIBLE_BATT_MV      5000u
#define MZD_MAX_PLAUSIBLE_BATT_MV      20000u
#define MZD_MIN_SAFE_BATTERY_MV        11000u
#define MZD_CRITICAL_BATTERY_MV        11500u
#define MZD_LOW_BATTERY_CUTOFF_MV      11900u
#define MZD_LOW_BATTERY_HYSTERESIS_MV  150u
#define MZD_UNCALIBRATED_POWER_HOLD_MS 45000u
#define MZD_BATTERY_FRESH_TTL_MS       15000u

#define MZD_ACC_OFF_POWER_CUT_MS       410u
#define MZD_GUEST_QUIESCE_BUDGET_MS    250u
#define MZD_MAX_POWER_HOLD_MS          50000u
#define MZD_VIP_POWER_CUT_CEILING_MS   53000u
#define MZD_WDI_PERIOD_MS              400u
#define MZD_NAV_SILENCE_HOLD_MS          180u
#define MZD_ESCAPE_HATCH_HOLD_MS         5000u /* retired legacy constant; use Hold Back while booting */
#define MZD_DRM_YIELD_TIMEOUT_MS         150u
#define MZD_BOOT_PROMPT_YIELD_TIMEOUT_MS 500u
#define MZD_CRASH_LOOP_BANNER_THRESHOLD  3u

#define MZD_AMP_MAX_VOLUME_BOSE        63u
#define MZD_AMP_MAX_VOLUME_STANDARD    63u
#define MZD_PROMPT_MIN_VOLUME          4u
#define MZD_STICKY_LATCH_MS            2500u

#define MZD_BRIGHTNESS_STEP_MIN        (-5)
#define MZD_BRIGHTNESS_STEP_MAX        5

#define MZD_HUD_BRIGHTNESS_STEP_MIN    (-20)
#define MZD_HUD_BRIGHTNESS_STEP_MAX    20
#define MZD_HUD_BRIGHTNESS_WIRE_MAX    40u

#define MZD_FM_NA_MIN_KHZ              87700u
#define MZD_FM_NA_MAX_KHZ              107900u
#define MZD_FM_NA_STEP_KHZ             200u
#define MZD_AM_NA_MIN_KHZ              530u
#define MZD_AM_NA_MAX_KHZ              1710u
#define MZD_AM_NA_STEP_KHZ             10u
#define MZD_FM_EU_MIN_KHZ              87500u
#define MZD_FM_EU_MAX_KHZ              108000u
#define MZD_FM_EU_STEP_KHZ             100u
#define MZD_AM_EU_MIN_KHZ              531u
#define MZD_AM_EU_MAX_KHZ              1602u
#define MZD_AM_EU_STEP_KHZ             9u
#define MZD_FM_JP_MIN_KHZ              76000u
#define MZD_FM_JP_MAX_KHZ              95000u
#define MZD_FM_JP_STEP_KHZ             100u
#define MZD_AM_JP_MIN_KHZ              522u
#define MZD_AM_JP_MAX_KHZ              1629u
#define MZD_AM_JP_STEP_KHZ             9u

/* ── 1. /run/mzd/state.shm (64-byte MZDS Atomic Seqlock) ─────────────────── */

#define MZD_STATE_MAGIC_LE   0x53445A4Du /* "MZDS" little-endian */
#define MZD_STATE_VERSION    1u
#define MZD_STATE_SIZE_BYTES 64u

#define MZD_FLAG_REVERSE_GPIO   (1u << 0)
#define MZD_FLAG_REVERSE_VIP    (1u << 1)
#define MZD_FLAG_REVERSE_ACTIVE (1u << 2)
#define MZD_FLAG_ACC_ON         (1u << 3)
#define MZD_FLAG_STEALTH_DARK   (1u << 4)
#define MZD_FLAG_NIGHT_MODE     (1u << 5)
#define MZD_FLAG_SCREEN_OFF     (1u << 6)
#define MZD_FLAG_MUTED          (1u << 7)
#define MZD_FLAG_BOSE_AMP       (1u << 8)
#define MZD_FLAG_DRM_FAILOVER   (1u << 9)
#define MZD_FLAG_PREWAKE_ACTIVE (1u << 10)
#define MZD_FLAG_QUIESCING      (1u << 11)
#define MZD_FLAG_HAL_READY      (1u << 12)
#define MZD_FLAG_PARKING_BRAKE  (1u << 13)
#define MZD_FLAG_DUCKED            (1u << 14)
#define MZD_FLAG_CAMERA_LOCKED     (1u << 15)
#define MZD_FLAG_GUEST_READY       (1u << 16)
#define MZD_FLAG_BT_PAIRING_ACTIVE (1u << 17)
#define MZD_FLAG_CRASH_RECOVERY    (1u << 18)
#define MZD_FLAG_POWER_HOLD_ACTIVE (1u << 19)
#define MZD_FLAG_BATTERY_FRESH          (1u << 20)
#define MZD_FLAG_LIVE_USB               (1u << 21)
#define MZD_FLAG_HAS_DISPLAY_POWER_MODE (1u << 22)
#define MZD_FLAG_HAS_AUDIO_OUTPUT_READY (1u << 23)
#define MZD_FLAG_AUDIO_OUTPUT_READY     (1u << 24)

#define MZD_STREAM_MEDIA     0u
#define MZD_STREAM_NAV       1u
#define MZD_STREAM_VOICE     2u
#define MZD_STREAM_CALL      3u
#define MZD_STREAM_CHIME     4u

#define MZD_GEAR_UNKNOWN     0u
#define MZD_GEAR_PARK        1u
#define MZD_GEAR_REVERSE     2u
#define MZD_GEAR_NEUTRAL     3u
#define MZD_GEAR_DRIVE       4u
#define MZD_GEAR_LOW         5u

#define MZD_IGN_OFF          0u
#define MZD_IGN_ACC          1u
#define MZD_IGN_RUN          2u
#define MZD_IGN_START        3u

#define MZD_CAM_SIG_UNKNOWN   0u
#define MZD_CAM_SIG_NO_SIGNAL 1u
#define MZD_CAM_SIG_LOCKED    2u

#define MZD_BOOT_EARLY_SOCK   0u
#define MZD_BOOT_VIP_READY    1u
#define MZD_BOOT_NORMAL_MODE  2u

#define MZD_POWER_PHASE_RUNNING          0u
#define MZD_POWER_PHASE_PREWAKE          1u
#define MZD_POWER_PHASE_ACC_OFF_DEBOUNCE 2u
#define MZD_POWER_PHASE_POWER_HOLD       3u
#define MZD_POWER_PHASE_QUIESCING        4u
#define MZD_POWER_PHASE_POWERING_DOWN    5u

#define MZD_DISPLAY_POWER_AWAKE          0u
#define MZD_DISPLAY_POWER_STEALTH_DARK   1u
#define MZD_DISPLAY_POWER_QUIESCING      2u

struct mzd_state_shm {
    MZD_ALIGN64 uint8_t magic[4]; /* 0..4   "MZDS" (64-byte struct alignment) */
    uint16_t version;             /* 4..6   1 */
    uint16_t size_bytes;          /* 6..8   64 */
    uint32_t seq;                 /* 8..12  seqlock: odd=writer active, even=stable */
    uint32_t flags;               /* 12..16 MZD_FLAG_* bitmask */
    uint64_t mono_ms;             /* 16..24 CLOCK_MONOTONIC ms */
    uint16_t battery_mv;          /* 24..26 0=unknown/invalid, else <= 20000 */
    uint16_t speed_kph_x10;       /* 26..28 0.1 km/h */
    int16_t  steering_deg_x10;    /* 28..30 signed 0.1 deg */
    uint8_t  backlight_pct;       /* 30     0..=100 normalized % */
    uint8_t  scrim_alpha;         /* 31     0..=255 smooth 380 ms dim-to-black scrim */
    uint8_t  volume;              /* 32     active stream hardware step */
    uint8_t  max_volume;          /* 33     63 (Mazda Gen-1 Bose & Standard TAU) */
    uint8_t  active_stream;       /* 34     MZD_STREAM_* */
    uint8_t  gear;                /* 35     MZD_GEAR_* */
    uint8_t  ignition;            /* 36     MZD_IGN_* */
    uint8_t  camera_sig_state;    /* 37     MZD_CAM_SIG_* */
    uint8_t  boot_phase;          /* 38     MZD_BOOT_* */
    uint8_t  power_phase;         /* 39     MZD_POWER_PHASE_* */
    uint8_t  display_power_mode;  /* 40     MZD_DISPLAY_POWER_* (valid iff MZD_FLAG_HAS_DISPLAY_POWER_MODE) */
    uint8_t  _reserved[23];       /* 41..64 zero-filled */
};

/* ── 2. /run/mzd/input.sock (16-byte Binary Input Event) ─────────────────── */

#define MZD_INPUT_KIND_ROTARY 1u
#define MZD_INPUT_KIND_BUTTON 2u
#define MZD_INPUT_KIND_TOUCH  3u

#define MZD_ROTARY_COMMANDER  0u
#define MZD_ROTARY_VOLUME     1u

#define MZD_KEY_NAV             0u
#define MZD_KEY_HOME            1u
#define MZD_KEY_MUSIC           2u
#define MZD_KEY_BACK            3u
#define MZD_KEY_FAVORITES       4u
#define MZD_KEY_COMMANDER_PUSH  5u
#define MZD_KEY_COMMANDER_UP    6u
#define MZD_KEY_COMMANDER_DOWN  7u
#define MZD_KEY_COMMANDER_LEFT  8u
#define MZD_KEY_COMMANDER_RIGHT 9u
#define MZD_KEY_SWC_VOL_UP      10u
#define MZD_KEY_SWC_VOL_DOWN    11u
#define MZD_KEY_SWC_MUTE        12u
#define MZD_KEY_SWC_TRACK_NEXT  13u
#define MZD_KEY_SWC_TRACK_PREV  14u
#define MZD_KEY_SWC_VOICE       15u
#define MZD_KEY_SWC_CALL_ANSWER 16u
#define MZD_KEY_SWC_CALL_HANGUP 17u

#define MZD_PHASE_UP     0u
#define MZD_PHASE_DOWN   1u
#define MZD_PHASE_MOVE   2u
#define MZD_PHASE_CANCEL 3u

#define MZD_INPUT_FLAG_SIM            (1u << 0)
#define MZD_INPUT_FLAG_REPEAT         (1u << 1)
#define MZD_INPUT_FLAG_WAKE_CONSUMED  (1u << 2) /* factual: L1 woke dimmed/off display on this input */
#define MZD_INPUT_FLAG_REVERSE_ACTIVE (1u << 3)
#define MZD_INPUT_FLAG_STEALTH_DARK   (1u << 4)
/* bit 5 reserved (retired MZD_INPUT_FLAG_L1_CONSUMED: L1 never forwards volume/mute on input.sock) */

struct mzd_input_event {
    uint32_t ts_ms;  /* 0..4   CLOCK_MONOTONIC ms (wrapping u32) */
    uint8_t  kind;   /* 4      MZD_INPUT_KIND_* */
    uint8_t  code;   /* 5      rotary 0..=1, button 0..=17, touch slot 0..=3 */
    uint8_t  phase;  /* 6      MZD_PHASE_* */
    uint8_t  flags;  /* 7      MZD_INPUT_FLAG_* */
    int16_t  x;      /* 8..10  touch x (0..=800) or rotary delta */
    int16_t  y;      /* 10..12 touch y (0..=480) or 0 */
    uint32_t seq;    /* 12..16 monotonic per-event sequence number */
};

/* ── 3. /run/mzd/hal.sock (16-byte Binary C-ABI + 4-byte-Aligned TLVs) ───── */

#define MZD_HAL_MAGIC_VER 0x4D01u /* 'M' (0x4D) << 8 | proto_ver (0x01) */
#define MZD_HAL_HDR_SIZE  16u
#define MZD_TLV_HDR_SIZE  4u

#define MZD_HAL_FLAG_CMD       (1u << 0)
#define MZD_HAL_FLAG_EVENT     (1u << 1)
#define MZD_HAL_FLAG_ACK       (1u << 2)
#define MZD_HAL_FLAG_WANT_ACK  (1u << 3)
#define MZD_HAL_FLAG_PERSISTED (1u << 4)

#define MZD_STATUS_OK                   0u
#define MZD_STATUS_UNSUPPORTED          1u
#define MZD_STATUS_DISABLED_BY_POLICY   2u
#define MZD_STATUS_INHIBITED_BY_REVERSE 3u
#define MZD_STATUS_INHIBITED_BY_TBT     4u
#define MZD_STATUS_BLOCKED_BY_INTERLOCK 5u
#define MZD_STATUS_INVALID_VALUE        6u
#define MZD_STATUS_BAD_REQUEST          7u
#define MZD_STATUS_UNKNOWN_OPCODE       8u

/* Events (mzdd -> Guest) */
#define MZD_OP_EVT_HELLO              0x0001u
#define MZD_OP_EVT_REVERSE            0x0002u
#define MZD_OP_EVT_CAMERA             0x0003u
#define MZD_OP_EVT_AUDIO              0x0004u
#define MZD_OP_EVT_DISPLAY            0x0005u
#define MZD_OP_EVT_POWER              0x0006u
#define MZD_OP_EVT_DOOR_UNLOCK_WAKE   0x0007u
#define MZD_OP_EVT_SHUTDOWN_REQUESTED 0x0008u
#define MZD_OP_EVT_WATCHDOG_HEARTBEAT 0x0009u
#define MZD_OP_EVT_VEHICLE            0x000Au
#define MZD_OP_EVT_TUNER              0x000Bu
#define MZD_OP_EVT_BLUETOOTH          0x000Cu
#define MZD_OP_EVT_BT_SSP_REQUEST     0x000Du
#define MZD_OP_EVT_BT_SSP_CLEARED     0x000Eu
#define MZD_OP_EVT_VEHICLE_SETTING    0x000Fu
#define MZD_OP_EVT_LIFECYCLE          0x0010u
#define MZD_OP_EVT_VOLUME_UI          0x0011u
#define MZD_OP_EVT_YIELD_DRM_MASTER   0x0012u
#define MZD_OP_EVT_FLIGHT_RECORDER    0x0013u
#define MZD_OP_EVT_TIME_OBSERVATION   0x0014u
#define MZD_OP_EVT_USB_BUNDLE_READY   0x0015u
#define MZD_OP_EVT_POWERTRAIN           0x0016u
#define MZD_OP_EVT_GNSS_FIX             0x0017u
#define MZD_OP_EVT_VEHICLE_CAPABILITIES 0x0018u
#define MZD_OP_EVT_KEYLESS_AND_DRIVER   0x0019u
#define MZD_OP_EVT_BODY_LIGHTING_WIPERS 0x001Au
#define MZD_OP_EVT_SAFETY_AND_ADAS      0x001Bu
#define MZD_OP_EVT_PARKING_SENSORS      0x001Cu
#define MZD_OP_EVT_VEHICLE_DYNAMICS     0x001Du
#define MZD_OP_EVT_ENERGY_ECONOMY       0x001Eu
#define MZD_OP_EVT_HUD_STATUS           0x0020u
#define MZD_OP_EVT_MAINTENANCE          0x0021u
#define MZD_OP_EVT_VEHICLE_WARNINGS     0x0022u
#define MZD_OP_EVT_BT_DEVICE_BONDED     0x0023u
#define MZD_OP_EVT_BT_PAIRING_ENDED     0x0024u
#define MZD_OP_EVT_VEHICLE_CLOCK        0x0025u
#define MZD_OP_EVT_TUNER_STATE          0x0026u
#define MZD_OP_ACK                    0x00FFu

/* Commands (Guest -> mzdd) */
#define MZD_OP_CMD_SET_VOLUME         0x0100u
#define MZD_OP_CMD_ADJUST_VOLUME      0x0101u
#define MZD_OP_CMD_SET_MUTE           0x0102u
#define MZD_OP_CMD_SET_AUDIO_FOCUS    0x0103u
#define MZD_OP_CMD_SET_VOLUME_HOLD    0x0104u
#define MZD_OP_CMD_SET_EQ             0x0105u
#define MZD_OP_CMD_SET_BRIGHTNESS     0x0110u
#define MZD_OP_CMD_SET_BRIGHT_STEP    0x0111u
#define MZD_OP_CMD_SET_NIGHT_MODE     0x0112u
#define MZD_OP_CMD_SET_SCREEN_OFF     0x0113u
#define MZD_OP_CMD_SET_SCREEN_TIMEOUT 0x0114u
#define MZD_OP_CMD_CLAIM_DRM_MASTER   0x0115u
#define MZD_OP_CMD_SET_NIGHT_TRIM     0x0116u
#define MZD_OP_CMD_DRM_YIELDED        0x0117u
/* 0x0118 reserved (retired MZD_OP_CMD_REVERSE_PRESENTED in v0.4.0) */
#define MZD_OP_CMD_SET_BACKLIGHT_SCALE 0x0119u
#define MZD_OP_CMD_TUNE_RADIO         0x0120u
#define MZD_OP_CMD_SEEK_RADIO         0x0121u
#define MZD_OP_CMD_RELEASE_TUNER      0x0122u /* no payload */
#define MZD_OP_CMD_SET_HUD_NAV        0x0130u
#define MZD_OP_CMD_SET_HUD_BRIGHTNESS 0x0131u
#define MZD_OP_CMD_CLEAR_HUD          0x0132u
#define MZD_OP_CMD_SET_VEH_SETTING    0x0140u
#define MZD_OP_CMD_MAINTENANCE_ACTION 0x0142u
#define MZD_OP_CMD_BT_START_PAIRING   0x0150u
#define MZD_OP_CMD_BT_CANCEL_PAIRING  0x0151u
#define MZD_OP_CMD_BT_RESPOND_SSP     0x0152u
#define MZD_OP_CMD_BT_CONNECT         0x0153u
#define MZD_OP_CMD_BT_DISCONNECT      0x0154u
#define MZD_OP_CMD_BT_FORGET          0x0155u
#define MZD_OP_CMD_BT_CLEAR_ALL       0x0156u
#define MZD_OP_CMD_SET_RADIO_COEX     0x0157u
#define MZD_OP_CMD_EVICT_WIFI_STA     0x0158u
#define MZD_OP_CMD_POWER_HOLD         0x0160u
#define MZD_OP_CMD_GUEST_READY        0x0161u
#define MZD_OP_CMD_POWERDOWN_READY    0x0162u
#define MZD_OP_CMD_GUEST_HEARTBEAT    0x0163u
#define MZD_OP_CMD_SYNC_GUEST_STORAGE 0x0164u
#define MZD_OP_CMD_REBOOT_STOCK       0x0165u
#define MZD_OP_CMD_UNINSTALL          0x0166u
#define MZD_OP_CMD_USB_UPDATE         0x0167u
#define MZD_OP_CMD_DUMP_FLIGHT_REC    0x0168u
#define MZD_OP_CMD_ENTER_BOOT_MENU    0x0169u
#define MZD_OP_CMD_PING               0x016Au
#define MZD_OP_CMD_CAM_TEST_PATTERN   0x0170u
/* Simulator-only inject (real mzdd ALWAYS replies MZD_STATUS_UNSUPPORTED) */
#define MZD_OP_CMD_SIM_INJECT         0x0F00u

#define MZD_SIM_INJECT_REVERSE        1u
#define MZD_SIM_INJECT_ACC            2u
#define MZD_SIM_INJECT_DOOR_UNLOCK    3u
#define MZD_SIM_INJECT_BATTERY_MV     4u
#define MZD_SIM_INJECT_VEHICLE        5u
#define MZD_SIM_INJECT_ILLUMINATION   6u
#define MZD_SIM_INJECT_INPUT          7u
#define MZD_SIM_INJECT_TUNER          8u
#define MZD_SIM_INJECT_AMP_PROFILE    9u
#define MZD_SIM_INJECT_CAMERA_SIGNAL  10u
#define MZD_SIM_INJECT_TIME_OBSERVATION 11u
#define MZD_SIM_INJECT_USB_BUNDLE     12u
#define MZD_SIM_INJECT_POWERTRAIN     13u
#define MZD_SIM_INJECT_GNSS_FIX       14u
#define MZD_SIM_INJECT_ENERGY_ECONOMY 15u
#define MZD_SIM_INJECT_MAINTENANCE    16u
#define MZD_SIM_INJECT_BT_SSP               17u
#define MZD_SIM_INJECT_BT_DEVICES           18u
#define MZD_SIM_INJECT_KEYLESS_AND_DRIVER   19u
#define MZD_SIM_INJECT_BODY_LIGHTING_WIPERS 20u
#define MZD_SIM_INJECT_SAFETY_AND_ADAS      21u
#define MZD_SIM_INJECT_VEHICLE_CLOCK        22u
#define MZD_SIM_INJECT_VEHICLE_CAPABILITIES 23u
#define MZD_SIM_INJECT_PARKING_SENSORS      24u
#define MZD_SIM_INJECT_VEHICLE_DYNAMICS     25u
#define MZD_SIM_INJECT_HUD_STATUS           26u
#define MZD_SIM_INJECT_VEHICLE_WARNINGS     27u
#define MZD_SIM_INJECT_AUDIO_OUTPUT_READY   28u

/* 4-byte-aligned Netlink-style TLV tags */
#define MZD_TLV_DETAIL_TEXT        0x0001u
#define MZD_TLV_BOARD_ID           0x0002u
#define MZD_TLV_GUEST_STORAGE_PATH 0x0003u
#define MZD_TLV_AUDIO_EQ_DESC      0x0004u
#define MZD_TLV_VEH_SETTING_DESC   0x0005u
#define MZD_TLV_LAST_WAKE          0x0006u
#define MZD_TLV_STATION_NAME       0x0007u
#define MZD_TLV_RADIO_TEXT         0x0008u
#define MZD_TLV_PTY_TEXT           0x0009u
#define MZD_TLV_BT_ADAPTER_NAME    0x000Au
#define MZD_TLV_BT_DEVICE          0x000Bu
#define MZD_TLV_BT_FAULT           0x000Cu
#define MZD_TLV_BT_ADDRESS         0x000Du
#define MZD_TLV_BT_NAME            0x000Eu
#define MZD_TLV_SETTING_KEY        0x000Fu
#define MZD_TLV_HUD_MANEUVER       0x0010u
#define MZD_TLV_HUD_ROAD           0x0011u
#define MZD_TLV_EQ_ENTRY           0x0012u
#define MZD_TLV_FLIGHT_LOG         0x0013u
#define MZD_TLV_BUNDLE_NAME        0x0014u
#define MZD_TLV_BUNDLE_BOARD       0x0015u
#define MZD_TLV_BUNDLE_SHA256      0x0016u
#define MZD_TLV_BUNDLE_PATH        0x0017u
#define MZD_TLV_BUNDLE_VERSION     0x0018u
#define MZD_TLV_NMEA_SENTENCE      0x0019u

/* HAL Enumeration Constants */
#define MZD_CAP_UNSUPPORTED         0u
#define MZD_CAP_VERIFIED            1u
#define MZD_CAP_OPT_IN_EXPERIMENTAL 2u

#define MZD_EQ_BASS         0u
#define MZD_EQ_TREBLE       1u
#define MZD_EQ_FADE         2u
#define MZD_EQ_BALANCE      3u
#define MZD_EQ_SPEED_VOLUME 4u
#define MZD_EQ_CENTERPOINT  5u
#define MZD_EQ_AUDIOPILOT   6u

/* Canonical Audio EQ inclusive wire bounds (single source of truth) */
#define MZD_EQ_BASS_MIN        (-6)
#define MZD_EQ_BASS_MAX        6
#define MZD_EQ_TREBLE_MIN      (-6)
#define MZD_EQ_TREBLE_MAX      6
#define MZD_EQ_FADE_MIN        (-8)
#define MZD_EQ_FADE_MAX        8
#define MZD_EQ_BALANCE_MIN     (-8)
#define MZD_EQ_BALANCE_MAX     8
#define MZD_EQ_SPEED_VOL_MIN   0
#define MZD_EQ_SPEED_VOL_MAX   7
#define MZD_EQ_CENTERPOINT_MIN 0
#define MZD_EQ_CENTERPOINT_MAX 1
#define MZD_EQ_AUDIOPILOT_MIN  0
#define MZD_EQ_AUDIOPILOT_MAX  1

#define MZD_STORAGE_MEMORY    0u
#define MZD_STORAGE_BOOT1     1u
#define MZD_STORAGE_REMOVABLE 2u

#define MZD_REV_SRC_GPIO 0u
#define MZD_REV_SRC_VIP  1u
#define MZD_REV_SRC_SIM  2u

#define MZD_VID_STD_UNKNOWN 0u
#define MZD_VID_STD_NTSC    1u
#define MZD_VID_STD_PAL     2u

#define MZD_SHUTDOWN_ACC_OFF     0u
#define MZD_SHUTDOWN_LOW_VOLTAGE 1u
#define MZD_SHUTDOWN_THERMAL     2u
#define MZD_SHUTDOWN_USER        3u

#define MZD_BAND_FM 0u
#define MZD_BAND_AM 1u

#define MZD_NIGHT_AUTO  0u
#define MZD_NIGHT_DAY   1u
#define MZD_NIGHT_NIGHT 2u

#define MZD_HUD_SRC_CARPLAY     0u
#define MZD_HUD_SRC_NATIVE_MAPS 1u
#define MZD_HUD_SRC_GUEST       2u

#define MZD_INTERLOCK_NONE              0u
#define MZD_INTERLOCK_REVERSE           1u
#define MZD_INTERLOCK_NOT_PARKED        2u
#define MZD_INTERLOCK_ACC_OFF           3u
#define MZD_INTERLOCK_LOW_BATTERY       4u
#define MZD_INTERLOCK_STALE_VIP         5u
#define MZD_INTERLOCK_UNVERIFIED_BACKUP 6u

#define MZD_SETTING_KIND_BOOL 0u
#define MZD_SETTING_KIND_INT  1u

/* Typed u16 VehicleSettingKey IDs */
#define MZD_VEH_SETTING_CUSTOM                    0u
#define MZD_VEH_SETTING_WALK_AWAY_LOCK            1u
#define MZD_VEH_SETTING_THREE_BLINK_TURN_SIGNAL   2u
#define MZD_VEH_SETTING_AUTO_HEADLIGHT_SENS       3u
#define MZD_VEH_SETTING_HUD_HEIGHT                4u
#define MZD_VEH_SETTING_INTERIOR_LIGHT_TIMEOUT_S  5u
#define MZD_VEH_SETTING_AUTO_RELOCK_TIME_S        6u
#define MZD_VEH_SETTING_RAIN_SENSING_WIPERS       7u
#define MZD_VEH_SETTING_DOOR_LOCK_MODE            8u
#define MZD_VEH_SETTING_HUD_BRIGHTNESS            9u
#define MZD_VEH_SETTING_HUD_TILT                  10u
#define MZD_VEH_SETTING_INTERIOR_LIGHT_DOOR_OPEN_MIN 11u
#define MZD_VEH_SETTING_HEADLIGHT_OFF_TIMER_S     12u
#define MZD_VEH_SETTING_KEYLESS_UNLOCK_MODE       13u
#define MZD_VEH_SETTING_KEYLESS_BEEP_VOL          14u
#define MZD_VEH_SETTING_TURN_SIGNAL_VOL           15u
#define MZD_VEH_SETTING_HEADLIGHT_ON_WARN_VOL     16u
#define MZD_VEH_SETTING_BSM_VOL                   17u
#define MZD_VEH_SETTING_BSM_ENABLED               18u
#define MZD_VEH_SETTING_FUEL_TRIP_A_SYNC          19u
#define MZD_VEH_SETTING_HIGH_BEAM_CONTROL         20u
#define MZD_VEH_SETTING_LDWS_ALERT_SOUND          21u
#define MZD_VEH_SETTING_LDWS_VOL                  22u
#define MZD_VEH_SETTING_HUD_ACTIVE                23u
#define MZD_VEH_SETTING_HUD_AUTO_BRIGHTNESS       24u
#define MZD_VEH_SETTING_HUD_CALIBRATION           25u
#define MZD_VEH_SETTING_DISTANCE_UNIT_MILES       26u
#define MZD_VEH_SETTING_TEMP_UNIT_FAHRENHEIT      27u
#define MZD_VEH_SETTING_DRL_ENABLED               28u
#define MZD_VEH_SETTING_COMING_HOME_LIGHT_S       29u
#define MZD_VEH_SETTING_LEAVING_HOME_LIGHT        30u
#define MZD_VEH_SETTING_AFS_ENABLED               31u
#define MZD_VEH_SETTING_SBS_ENABLED               32u
#define MZD_VEH_SETTING_SBS_WARNING_DISTANCE      33u
#define MZD_VEH_SETTING_DRSS_ENABLED              34u
#define MZD_VEH_SETTING_DRSS_WARNING_DISTANCE     35u
#define MZD_VEH_SETTING_SBS_VOL                   36u
#define MZD_VEH_SETTING_SCBS_ENABLED              37u
#define MZD_VEH_SETTING_LDWS_TIMING               38u
#define MZD_VEH_SETTING_LDWS_WARNING_SENS         39u

/* Vehicle Market Region (EvtHello::region) */
#define MZD_REGION_UNKNOWN       0u
#define MZD_REGION_NORTH_AMERICA 1u
#define MZD_REGION_EUROPE        2u
#define MZD_REGION_JAPAN         3u

/* GuestReady capability bitmask (fail-safe default: 0) */
#define MZD_GUEST_CAP_REVERSE_RENDER     (1u << 0) /* Guest owns Reverse rendering (zero interference) */
#define MZD_GUEST_CAP_BOOT_UI            (1u << 1) /* Guest owns USB OS bundle prompt (zero interference) */
#define MZD_GUEST_CAP_EXTENDED_TELEMETRY (1u << 2) /* Guest opts in to EvtVehicleCapabilities (0x0018), EvtKeylessAndDriver (0x0019), EvtBodyLightingWipers (0x001A), EvtSafetyAndAdas (0x001B), EvtParkingSensors (0x001C), EvtVehicleDynamics (0x001D), EvtEnergyEconomy (0x001E), EvtHudStatus (0x0020), EvtMaintenance (0x0021), EvtVehicleWarnings (0x0022), & EvtVehicleClock (0x0025) */
#define MZD_GUEST_CAP_BT_PAIRING_EVENTS  (1u << 3) /* Guest opts in to EvtBtDeviceBonded (0x0023) & EvtBtPairingEnded (0x0024) */
#define MZD_GUEST_CAP_TUNER_STATE        (1u << 4) /* Tuner ownership replay and updates */

/* EvtYieldDrmMaster reasons */
#define MZD_DRM_YIELD_REVERSE     1u
#define MZD_DRM_YIELD_RECOVERY    2u
#define MZD_DRM_YIELD_BOOT_PROMPT 3u

/* EvtUsbBundleReady flags & CmdUsbUpdate modes */
#define MZD_USB_BUNDLE_FLAG_PRESENT       (1u << 0)
#define MZD_USB_BUNDLE_FLAG_CAN_INSTALL   (1u << 1)
#define MZD_USB_BUNDLE_FLAG_HAS_INITRAMFS (1u << 2)

#define MZD_USB_UPDATE_INSTALL      0u
#define MZD_USB_UPDATE_TRY          1u
#define MZD_USB_UPDATE_APPLY_STAGED 2u

/* EvtVolumeUi origins */
#define MZD_VOL_ORIGIN_USER_KNOB 0u
#define MZD_VOL_ORIGIN_USER_SWC  1u
#define MZD_VOL_ORIGIN_USER_MUTE 2u
#define MZD_VOL_ORIGIN_HW_SYNC   3u

/* EvtTimeObservation sources & flags */
#define MZD_TIME_SRC_UNKNOWN     0u
#define MZD_TIME_SRC_GNSS        1u
#define MZD_TIME_SRC_RTC         2u
#define MZD_TIME_SRC_VEHICLE_BUS 3u
#define MZD_TIME_SRC_SIM         4u

#define MZD_TIME_FLAG_VALID           (1u << 0)
#define MZD_TIME_FLAG_HAS_UTC_OFFSET  (1u << 1)
#define MZD_TIME_FLAG_HAS_DST_OFFSET  (1u << 2)
#define MZD_TIME_FLAG_HAS_UNCERTAINTY (1u << 3)

/* EvtVehicleClock (0x0025) presence flags & SNA sentinels */
#define MZD_VEHICLE_CLOCK_FLAG_HAS_GRT        (1u << 0) /* 0x0123 0xC000 p[2..=5] GlobalRealTime (0.1 s/LSB) */
#define MZD_VEHICLE_CLOCK_FLAG_HAS_IG_TIMER   (1u << 1) /* 0x0123 0xBF00 p[4..=5] ig_OnTimer (1 s/LSB) */
#define MZD_VEHICLE_CLOCK_FLAG_HAS_POWER_MODE (1u << 2) /* 0x0123 0xC000 p[6] pwMdeExtern_D_Actl */
#define MZD_VEHICLE_CLOCK_GRT_SNA             0xFFFFFFFFu
#define MZD_VEHICLE_CLOCK_IG_TIMER_SNA        0xFFFFu
#define MZD_VEHICLE_CLOCK_POWER_MODE_SNA      0xFFu

/* EvtPowertrain (0x0016) presence bitmask (`valid_mask`) */
#define MZD_PT_VALID_RPM             (1u << 0)
#define MZD_PT_VALID_PCM_SPEED       (1u << 1)
#define MZD_PT_VALID_ACCEL_PEDAL     (1u << 2)
#define MZD_PT_VALID_COOLANT_TEMP    (1u << 3)
#define MZD_PT_VALID_BARO_KPA        (1u << 4)
#define MZD_PT_VALID_ODOMETER_KM     (1u << 5)
#define MZD_PT_VALID_AMBIENT_TEMP    (1u << 6)
#define MZD_PT_VALID_CAN_BATTERY_MV  (1u << 7)
#define MZD_PT_VALID_FUEL_LEVEL      (1u << 8)
#define MZD_PT_VALID_STEERING_TORQUE (1u << 9)
#define MZD_PT_VALID_EPAS_POWER      (1u << 10)

/* EvtGnssFix (0x0017) fix quality (`fix_quality`) & presence bitmask (`valid_mask`) */
#define MZD_GNSS_FIX_INVALID         0u
#define MZD_GNSS_FIX_GPS             1u
#define MZD_GNSS_FIX_DGPS            2u
#define MZD_GNSS_FIX_DEAD_RECKONING  3u

#define MZD_GNSS_VALID_POS           (1u << 0)
#define MZD_GNSS_VALID_ALT           (1u << 1)
#define MZD_GNSS_VALID_GEOID         (1u << 2)
#define MZD_GNSS_VALID_SPEED         (1u << 3)
#define MZD_GNSS_VALID_HEADING       (1u << 4)
#define MZD_GNSS_VALID_HDOP          (1u << 5)
#define MZD_GNSS_VALID_UTC           (1u << 6)

#define MZD_GNSS_MAX_NMEA_SENTENCES  4u
#define MZD_GNSS_MAX_NMEA_BYTES      120u

/* EvtVehicleCapabilities (0x0018) observed block bitmask & feature flags */
#define MZD_VEH_CAP_BLK_BF01             (1u << 0)  /* 0x0123 0xBF01 destination_region, drive_type */
#define MZD_VEH_CAP_BLK_BF02             (1u << 1)  /* 0x0123 0xBF02 observed */
#define MZD_VEH_CAP_BLK_BF03             (1u << 2)  /* 0x0123 0xBF03 observed */
#define MZD_VEH_CAP_BLK_BF04             (1u << 3)  /* 0x0123 0xBF04 psm_type */
#define MZD_VEH_CAP_BLK_BF05             (1u << 4)  /* 0x0123 0xBF05 pcs_mrcc_type */
#define MZD_VEH_CAP_BLK_BF06             (1u << 5)  /* 0x0123 0xBF06 FSC/RVM/LKA */
#define MZD_VEH_CAP_BLK_BF07             (1u << 6)  /* 0x0123 0xBF07 bsm_type */
#define MZD_VEH_CAP_BLK_BF08             (1u << 7)  /* 0x0123 0xBF08 observed */
#define MZD_VEH_CAP_BLK_BF09             (1u << 8)  /* 0x0123 0xBF09 observed */
#define MZD_VEH_CAP_BLK_BF10             (1u << 9)  /* 0x0123 0xBF10 regen_type, amp_type, bisg_type */
#define MZD_VEH_CAP_BLK_BF11_P1          (1u << 10) /* 0x0123 0xBF11 page 0x01 */
#define MZD_VEH_CAP_BLK_BF11_P2          (1u << 11) /* 0x0123 0xBF11 page 0x11 */
#define MZD_VEH_CAP_BLK_C103             (1u << 12) /* 0x0123 0xC103 vehicle identity & LHD */
#define MZD_VEH_CAP_BLK_C104             (1u << 13) /* 0x0123 0xC104 tire_circumference_mm */
#define MZD_VEH_CAP_BLK_HEC_0134         (1u << 14) /* 0x0134 HUD_ACTIVE_B, HUD_TYPE */
#define MZD_VEH_CAP_BLK_WIPER_0101       (1u << 15) /* 0x0101 p[9] auto_light_off */

#define MZD_VEH_CAP_FEAT_BOSE            (1u << 0)  /* BF10 p[7] == 2 */
#define MZD_VEH_CAP_FEAT_BSM             (1u << 1)  /* BF07 p[6] != 0 && != 0xFF */
#define MZD_VEH_CAP_FEAT_IELOOP          (1u << 2)  /* BF10 p[2] == 2 */
#define MZD_VEH_CAP_FEAT_BISG            (1u << 3)  /* BF10 p[13] != 0 && != 0xFF */
#define MZD_VEH_CAP_FEAT_HUD_ACTIVE      (1u << 4)  /* 0x0134 p[10] != 0 */
#define MZD_VEH_CAP_FEAT_DRIVER_ID_UI    (1u << 5)  /* BF11 p1[12] != 0 && != 0xFF */
#define MZD_VEH_CAP_FEAT_PSM             (1u << 6)  /* BF04 p[7] != 0 && != 0xFF */
#define MZD_VEH_CAP_FEAT_MRCC_PCS        (1u << 7)  /* BF05 p[2] != 0 && != 0xFF */
#define MZD_VEH_CAP_FEAT_FSC_LKA         (1u << 8)  /* BF06 p[2] FSC_Types or p[8] LKA_Types != 0 && != 0xFF */
#define MZD_VEH_CAP_FEAT_AUTO_LIGHT_OFF  (1u << 9)  /* 0x0101 p[9] != 0 */
#define MZD_VEH_CAP_FEAT_CARPLAY_OEM     (1u << 10) /* BF11 p1[15] != 0 && != 0xFF */
#define MZD_VEH_CAP_FEAT_AA_OEM          (1u << 11) /* BF11 p2[4] != 0 && != 0xFF */
#define MZD_VEH_CAP_FEAT_TOP_VIEW        (1u << 12) /* BF11 p1[5] != 0 && != 0xFF */
#define MZD_VEH_CAP_FEAT_REAR_WIDE_VIEW  (1u << 13) /* BF11 p1[6] != 0 && != 0xFF */
#define MZD_VEH_CAP_FEAT_LHD             (1u << 14) /* C103 p[8] == 0x01 */

/* EvtKeylessAndDriver (0x0019) presence bitmask, key flags & sentinel */
#define MZD_KEYLESS_VALID_STATUS         (1u << 0) /* 0x0105 KeyLessControl_Status seen */
#define MZD_KEYLESS_VALID_START_KEY      (1u << 1) /* 0x0176 Eng_StartKey seen */
#define MZD_KEYLESS_VALID_DSM_MEMORY     (1u << 2) /* reserved: 0x0136 0xD91B DSM recall */

#define MZD_KEY_FLAG_GREEN               (1u << 0) /* 0x0105 p[4] Key_Green_Cntrl */
#define MZD_KEY_FLAG_BATTERY_LOW         (1u << 1) /* 0x0105 p[9] Key_Battery_Low */
#define MZD_KEY_FLAG_NOT_FOUND           (1u << 2) /* 0x0105 p[10] Key_Not_Found */
#define MZD_KEY_FLAG_POWER_NOT_OFF       (1u << 3) /* 0x0105 p[8] Power_Not_Off */
#define MZD_KEY_FLAG_BUZZER              (1u << 4) /* 0x0105 p[3] Buzzer_Cntrl */
#define MZD_KEY_FLAG_SYSTEM_CHECK        (1u << 5) /* 0x0105 p[13] System_Check */
#define MZD_KEYLESS_START_KEY_UNSEEN     0xFFFFu

/* EvtBodyLightingWipers (0x001A) presence bitmask & flag bits */
#define MZD_BODY_VALID_DOORS             (1u << 0) /* 0x0122 4 cabin doors + rear fog */
#define MZD_BODY_VALID_LIGHTS_WIPERS     (1u << 1) /* 0x0101 turn/lamps/wipers/fluids */
#define MZD_BODY_VALID_STOP_HAZARD       (1u << 2) /* 0x0120 p[5..6] hazard + stop lamp */
#define MZD_BODY_VALID_FBCM              (1u << 3) /* 0x0162 p[1,7,8] rear wiper/oil/headlight fault */

#define MZD_DOOR_AJAR_DRIVER             (1u << 0) /* 0x0122 p[4] DrStatDrv_B_Actl */
#define MZD_DOOR_AJAR_PASSENGER          (1u << 1) /* 0x0122 p[3] DrStatPsngr_B_Actl */
#define MZD_DOOR_AJAR_REAR_LEFT          (1u << 2) /* 0x0122 p[2] DrStatRl_B_Actl */
#define MZD_DOOR_AJAR_REAR_RIGHT         (1u << 3) /* 0x0122 p[1] DrStatRr_B_Actl */

#define MZD_TURN_HAZARD_LEFT             (1u << 0) /* 0x0101 p[2] Warn_Turn_Ind_Cmd_Left */
#define MZD_TURN_HAZARD_RIGHT            (1u << 1) /* 0x0101 p[1] Warn_Turn_Ind_Cmd_Right */
#define MZD_TURN_HAZARD_HAZARD           (1u << 2) /* 0x0120 p[5] Warn_SCHazard_D_Rq */
#define MZD_TURN_HAZARD_ESS              (1u << 3) /* 0x0101 p[3] Warn_ESS_Active */

#define MZD_EXT_LAMP_PARK                (1u << 0) /* 0x0101 p[8] Warn_TNS_LampStatus */
#define MZD_EXT_LAMP_HIGH_BEAM           (1u << 1) /* 0x0101 p[4] Warn_HiBeamIpcDsply_B_Rq */
#define MZD_EXT_LAMP_FRONT_FOG           (1u << 2) /* 0x0101 p[6] Warn_FrntFogLght_B_Actl */
#define MZD_EXT_LAMP_REAR_FOG            (1u << 3) /* 0x0101 p[7] | 0x0122 p[5] rear fog */
#define MZD_EXT_LAMP_STOP                (1u << 4) /* 0x0120 p[6] Warn_StopLamp_D_RqArb */
#define MZD_EXT_LAMP_HEADLIGHT_FAULT     (1u << 5) /* 0x0162 p[8] Warn_HeadLghtWarn_B_Rq */

/* EvtSafetyAndAdas (0x001B) presence bitmask & flag bits */
#define MZD_SAFETY_VALID_RCM             (1u << 0) /* 0x010D seatbelts/airbags/crash cutoff */
#define MZD_SAFETY_VALID_BSM             (1u << 1) /* 0x0110 BSM/RCTA */
#define MZD_SAFETY_VALID_TPMS            (1u << 2) /* 0x0120 p[1..3] indirect ABS TPMS */
#define MZD_SAFETY_VALID_DSC             (1u << 3) /* 0x0104 ABS/DSC/TCS */
#define MZD_SAFETY_VALID_SCBS            (1u << 4) /* 0x010C SCBS status/faults */
#define MZD_SAFETY_VALID_SMARTBRAKE      (1u << 5) /* 0x010E ACC/LDW/HBC lamps & fails */
#define MZD_SAFETY_VALID_CCM             (1u << 6) /* 0x0151 radar blocked & DRSS fail */

#define MZD_OCCUPANT_BUCKLE_DRIVER       (1u << 0) /* 0x010D p[9] != 0 (0=unbuckled, 1=buckled) */
#define MZD_OCCUPANT_BUCKLE_PASSENGER    (1u << 1) /* 0x010D p[10] != 0 (0=unbuckled, 1=buckled) */
#define MZD_OCCUPANT_AIRBAG_WARN         (1u << 2) /* 0x010D p[6] Airbag_Warning */
#define MZD_OCCUPANT_CRASH_FUEL_CUTOFF   (1u << 3) /* 0x010D p[1] == 0x0A Fuel_Cutof_Rq */
#define MZD_OCCUPANT_DEPLOY_FRONT        (1u << 4) /* 0x010D p[3] Deply_Front */
#define MZD_OCCUPANT_DEPLOY_REAR         (1u << 5) /* 0x010D p[4] Deply_Rear */

#define MZD_BSM_RCTA_BSM_BUZZER          (1u << 0) /* 0x0110 p[1] Warn_BSM_BuzzerRequest */
#define MZD_BSM_RCTA_BSM_OFF             (1u << 1) /* 0x0110 p[2] Warn_BSM_OffIndicator */
#define MZD_BSM_RCTA_LEFT                (1u << 2) /* 0x0110 p[8] | p[9] RCTA left */
#define MZD_BSM_RCTA_RIGHT               (1u << 3) /* 0x0110 p[6] | p[7] RCTA right */
#define MZD_BSM_RCTA_BUZZER              (1u << 4) /* 0x0110 p[10] Warn_RCTA_BuzzerRequest */
#define MZD_BSM_RCTA_OFF                 (1u << 5) /* 0x0110 p[11] Warn_RCTA_OffIndicator */

#define MZD_DSC_ACTIVE_ABS               (1u << 0) /* 0x0104 p[1] ABS_Active */
#define MZD_DSC_ACTIVE_BRAKE_ASSIST      (1u << 1) /* 0x0104 p[2] BRK_Asst */
#define MZD_DSC_ACTIVE_DSC               (1u << 2) /* 0x0104 p[3] StabCtlBrk_Actv */
#define MZD_DSC_ACTIVE_TCS               (1u << 3) /* 0x0104 p[5] TracCtl_Actv */
#define MZD_DSC_ACTIVE_BRAKE_LAMP_REQ    (1u << 4) /* 0x0104 p[11] BrkLamp_B_Rq */

#define MZD_ADAS_FAULT_SCBS_UNAVAIL      (1u << 0) /* 0x010C p[3] SCBSUnavailableFlg */
#define MZD_ADAS_FAULT_SCBS_BLOCKED      (1u << 1) /* 0x010C p[2] SensorBlkgMsg */
#define MZD_ADAS_FAULT_CAM_OVERTEMP      (1u << 2) /* 0x010C p[10] Camera_high_temperature (Stock VWM corroborated) */
#define MZD_ADAS_FAULT_RADAR_BLOCKED     (1u << 3) /* 0x0151 p[5] Radar_Blocked */
#define MZD_ADAS_FAULT_DRSS_FAIL         (1u << 4) /* 0x0151 p[2] DRSS_Failed */
#define MZD_ADAS_FAULT_ACC_FAIL          (1u << 5) /* 0x010E p[13] ACC_Failed */
#define MZD_ADAS_FAULT_PCS_FAIL          (1u << 6) /* 0x010E p[14] PCS_Failed */

/* EvtParkingSensors (0x001C) presence bitmask & status flags */
#define MZD_PARKING_VALID_SONAR_0114     (1u << 0) /* 0x0114 6-zone sonar + status + variation */
#define MZD_PARKING_VALID_VIEW_0102      (1u << 1) /* 0x0102 p[7] view_system + p[9] camera_view */

#define MZD_PARKING_STATUS_ACTIVE        (1u << 0) /* 0x0114 p[1] cstm_stat != 0 */
#define MZD_PARKING_STATUS_ERROR         (1u << 1) /* 0x0114 p[2] cstm_errstat != 0 */
#define MZD_PARKING_STATUS_DISP_REQ      (1u << 2) /* 0x0114 p[10] dispReqFlag != 0 */

/* EvtVehicleDynamics (0x001D) presence bitmask & invalid sentinel */
#define MZD_DYNAMICS_VALID_YAW           (1u << 0) /* 0x0116 p[1..=3] yaw rate sum/count */
#define MZD_DYNAMICS_VALID_LONG_ACCEL    (1u << 1) /* 0x0116 p[4..=6] longitudinal accel */
#define MZD_DYNAMICS_VALID_BRAKE_PRESSURE (1u << 2)/* 0x0116 p[7..=9] hydraulic brake pressure */
#define MZD_DYNAMICS_VALID_LAT_ACCEL     (1u << 3) /* 0x0169 0xD902 p[1..=3] lateral accel */
#define MZD_DYNAMICS_INVALID_I16         ((int16_t)(-32768))

/* EvtEnergyEconomy (0x001E) presence bitmask (`valid_mask`) */
#define MZD_EEM_VALID_PULSES          (1u << 0)  /* 0x0107 payload[2..4] odo_roll_count + fuel_pulse */
#define MZD_EEM_VALID_CLUSTER_AVG     (1u << 1)  /* 0x0124 payload[11..13] cmlt_avg_fuel_raw */
#define MZD_EEM_VALID_UNITS           (1u << 2)  /* 0x0124 payload[3] dist_unit + 0x0134 payload[13] fuel_unit */
#define MZD_EEM_VALID_IELOOP_BARS     (1u << 3)  /* 0x0147 payload[1..4] regen_lvl, cap_lvl, cap_to_elec */
#define MZD_EEM_VALID_IELOOP_TOTALS   (1u << 4)  /* 0x0149 payload[1..9] svd_fuel_rate, svd_iel, rgn_pwr, pwr_cons */
#define MZD_EEM_VALID_IELOOP_FLOW     (1u << 5)  /* 0x0179 payload[1..3] energy_flow_state, cap_soc_level */
#define MZD_EEM_VALID_IELOOP_WARN     (1u << 6)  /* 0x0112 (mask=0x02) payload[1..3] regen_ctl_stat, capa_soc_pct */
#define MZD_EEM_VALID_ISTOP_STATE     (1u << 7)  /* 0x0108 (mask=0x01) payload[1..6] siss_status, engine_state, lamps */
#define MZD_EEM_VALID_ISTOP_READINESS (1u << 8)  /* 0x0159 + 0x0108 (mask=0x01) readiness/inhibit bitmask */
#define MZD_EEM_VALID_CYL_DEACT       (1u << 9)  /* 0x0175 b1:0xD802 cyl_state */
#define MZD_EEM_VALID_EQUIP_FLAGS     (1u << 10) /* Legacy union: set whenever REGEN_EQUIP or FUEL_EQUIP is set */
#define MZD_EEM_VALID_OIL_DETERIOR    (1u << 11) /* 0x011E (mask=0x02) payload[6] oil_deteriorate_lvl */
#define MZD_EEM_VALID_DCDC            (1u << 12) /* 0x0153 (CAN 0x20A) DC-DC converter / bypass relay / 12V cap */
#define MZD_EEM_VALID_REGEN_EQUIP     (1u << 13) /* regen_type known (0x0123 BF10, hw-prefs, or passive i-ELOOP proof) */
#define MZD_EEM_VALID_FUEL_EQUIP      (1u << 14) /* fuel_type known (0x0121 or 0x0123 C103; Stock svcjcieem i-stop gating) */
#define MZD_EEM_VALID_BATT_SOC        (1u << 15) /* 0x015E p[5..=6] (0.1%/LSB) or 0x0123 BF00 p[6] (0.5%/LSB * 5) 12 V battery SOC */

/* EvtEnergyEconomy::dcdc_flags bitmask (uint8_t, 0x0153 CAN 0x20A) */
#define MZD_DCDC_FLAG_FORCED_TERM     (1u << 0)  /* 0x0153 b0 p[2] DcdcForcedTermination_B_Rq */
#define MZD_DCDC_FLAG_CTL_START       (1u << 1)  /* 0x0153 b1 p[3] DcdcCtlStrt_B_Rq (0=standby/off, 1=active) */
#define MZD_DCDC_FLAG_DIR_CNNCT_RLY   (1u << 2)  /* 0x0153 b2 p[4] DirCnnctRlyCtl_B_Rq (1=bypass closed, 0=EDLC/DC-DC) */
#define MZD_DCDC_FLAG_RSTRT_SWTCH     (1u << 3)  /* 0x0153 b3 p[5] RstrtSwtchCtl_B_Rq */
#define MZD_DCDC_FLAG_CAPA_DCHRG      (1u << 4)  /* 0x0153 b5 p[7] CapaDchrg_B_RqSoc */

/* EvtEnergyEconomy::istop_flags bitmask (uint16_t) */
#define MZD_ISTOP_FLAG_READY          (1u << 0)  /* 0x0159 b11 iStpReady_Rq */
#define MZD_ISTOP_FLAG_PT_READY       (1u << 1)  /* 0x0159 b8  PTiStp_Rdy_B_Actl */
#define MZD_ISTOP_FLAG_DENY_BATT      (1u << 2)  /* 0x0159 b2  iStp_Deny_Batt_B_Actl */
#define MZD_ISTOP_FLAG_DENY_AC        (1u << 3)  /* 0x0159 b4  iStp_Deny_AC_B_Actl */
#define MZD_ISTOP_FLAG_DENY_KEY_CABIN (1u << 4)  /* 0x0159 b5  iStp_KeySta_B_Actl */
#define MZD_ISTOP_FLAG_DENY_STEER     (1u << 5)  /* 0x0159 b6  iStp_DenyPwStr_B_Actl */
#define MZD_ISTOP_FLAG_DENY_BRAKE     (1u << 6)  /* 0x0159 b7  iStp_DenyBrk_B_Actl */
#define MZD_ISTOP_FLAG_DENY_DPF       (1u << 7)  /* 0x0108 (mask=0x01) payload[6] iStp_Deny_DPF_B_Actl */
#define MZD_ISTOP_FLAG_DENY_NRANGE    (1u << 8)  /* 0x0108 (mask=0x01) payload[7] iStp_Deny_Nrange_B_Actl */
#define MZD_ISTOP_FLAG_LAMP_GREEN     (1u << 9)  /* 0x0108 (mask=0x01) payload[3] SISS_WarningLamp_G */
#define MZD_ISTOP_FLAG_LAMP_AMBER     (1u << 10) /* 0x0108 (mask=0x01) payload[4] SISS_WarningLamp_R */
#define MZD_ISTOP_FLAG_HEC_AVG_RESET  (1u << 11) /* 0x0124 payload[7] AvgFuelEco_Rst_HEC edge */

/* EvtHudStatus (0x0020) presence bitmask, hardware type & owner sentinel */
#define MZD_HUD_VALID_EQUIPPED        (1u << 0) /* 0x0124 p[9] HUD_Equip_B_Status */
#define MZD_HUD_VALID_ACTIVE          (1u << 1) /* 0x0134 p[10] HUD_ACTIVE_B */
#define MZD_HUD_VALID_TYPE            (1u << 2) /* 0x0134 p[11] MULTIDISPLD_HUD_TYPE (+ equipped) */
#define MZD_HUD_VALID_TSR             (1u << 3) /* 0x014F p[1..=2] TSR_Feature_Mode / Status */
#define MZD_HUD_VALID_OWNER           (1u << 4) /* mzdd-core arbitrated guidance owner */

#define MZD_HUD_TYPE_NONE             0u        /* unequipped */
#define MZD_HUD_TYPE_MONO_COMBINER    1u        /* 0x0134 p[11] == 0 (monochrome pop-up combiner) */
#define MZD_HUD_TYPE_COLOR_COMBINER   2u        /* 0x0134 p[11] == 1 (color pop-up combiner) */
#define MZD_HUD_TYPE_J78_WINDSHIELD   3u        /* 0x0134 p[11] == 2 (windshield WHUD) */
#define MZD_HUD_OWNER_NONE            0xFFu     /* no active guidance owner */

/* EvtVehicleWarnings (0x0022) source freshness bitmask & disjoint telltale bits */
#define MZD_WARN_SRC_0157             (1u << 0) /* 0x0157 PCM warning status 2 (bits 0..=11) */
#define MZD_WARN_SRC_0106             (1u << 1) /* 0x0106 PCM warning status 1 (bits 12..=16) */
#define MZD_WARN_SRC_0143             (1u << 2) /* 0x0143 cluster warnings (bits 17..=21, coolant/TPMS raw) */
#define MZD_WARN_SRC_0102             (1u << 3) /* 0x0102 EPB/bonnet/runflat (bits 22..=26, epb_disp_raw) */
#define MZD_WARN_SRC_0158             (1u << 4) /* 0x0158 powertrain warnings (bits 27..=28) */

#define MZD_WARN_MIL                  ((uint64_t)1u << 0)  /* 0x0157 p[1] == 1 || 2 */
#define MZD_WARN_GLOWPLUG             ((uint64_t)1u << 1)  /* 0x0157 p[2] == 1 */
#define MZD_WARN_BATTERY_CHARGING     ((uint64_t)1u << 2)  /* 0x0157 p[3] == 1 */
#define MZD_WARN_FUEL_CAP_OFF         ((uint64_t)1u << 3)  /* 0x0157 p[4] == 1 */
#define MZD_WARN_OIL_PRESSURE         ((uint64_t)1u << 4)  /* 0x0157 p[5] == 1 */
#define MZD_WARN_FUEL_FILTER          ((uint64_t)1u << 5)  /* 0x0157 p[6] == 1 */
#define MZD_WARN_OIL_DETERIORATE      ((uint64_t)1u << 6)  /* 0x0157 p[7] == 1 */
#define MZD_WARN_DPF                  ((uint64_t)1u << 7)  /* 0x0157 p[9] == 1 */
#define MZD_WARN_SEDIMENT             ((uint64_t)1u << 8)  /* 0x0157 p[10] == 1 */
#define MZD_WARN_OIL_LEVEL            ((uint64_t)1u << 9)  /* 0x0157 p[12] == 1 || 2 */
#define MZD_WARN_ETC                  ((uint64_t)1u << 10) /* 0x0157 p[13] == 1 || 2 */
#define MZD_WARN_AFTER_RUN_COOL       ((uint64_t)1u << 11) /* 0x0157 p[14] == 1 */
#define MZD_WARN_GLOBAL_CONFIG        ((uint64_t)1u << 12) /* 0x0106 p[4] == 1 */
#define MZD_WARN_OIL_PSOL             ((uint64_t)1u << 13) /* 0x0106 p[5] == 1 */
#define MZD_WARN_BRAKE_SW_FAIL        ((uint64_t)1u << 14) /* 0x0106 p[8] == 1 */
#define MZD_WARN_BMS                  ((uint64_t)1u << 15) /* 0x0106 p[10] == 1 */
#define MZD_WARN_REGEN_BRK_FAIL       ((uint64_t)1u << 16) /* 0x0106 p[11] == 1 */
#define MZD_WARN_COOLANT_TEMP_HIGH    ((uint64_t)1u << 17) /* 0x0143 p[4] == 1 || 2 (3=cold blue lamp) */
#define MZD_WARN_FREEZE_ICE           ((uint64_t)1u << 18) /* 0x0143 p[5] == 1 */
#define MZD_WARN_LOW_FUEL             ((uint64_t)1u << 19) /* 0x0143 p[6] == 1 */
#define MZD_WARN_TPMS                 ((uint64_t)1u << 20) /* 0x0143 p[8] in 1..=5 */
#define MZD_WARN_AWD_4X4              ((uint64_t)1u << 21) /* 0x0143 p[10] != 0 && != 0xFF */
#define MZD_WARN_EPB_RED              ((uint64_t)1u << 22) /* 0x0102 p[1] == 2 */
#define MZD_WARN_EPB_MALFUNCTION      ((uint64_t)1u << 23) /* 0x0102 p[2] == 1 */
#define MZD_WARN_ACTIVE_BONNET        ((uint64_t)1u << 24) /* 0x0102 p[3] == 3 */
#define MZD_WARN_EVP_MALFUNCTION      ((uint64_t)1u << 25) /* 0x0102 p[4] == 1 || p[5] == 1 */
#define MZD_WARN_RUNFLAT              ((uint64_t)1u << 26) /* 0x0102 p[6] == 1 */
#define MZD_WARN_OIL_LEVEL_PT         ((uint64_t)1u << 27) /* 0x0158 p[1] == 1 */
#define MZD_WARN_OVER_REV             ((uint64_t)1u << 28) /* 0x0158 p[3] == 1 */

/* EvtMaintenance (0x0021) presence bitmask (`valid_mask`) */
#define MZD_MAINT_VALID_OIL_DTR_PCT         (1u << 0)
#define MZD_MAINT_VALID_OIL_DTR_WARN        (1u << 1)
#define MZD_MAINT_VALID_OIL_DTR_ACTIVE      (1u << 2)
#define MZD_MAINT_VALID_OIL_DTR_RESET_ECHO  (1u << 3)
#define MZD_MAINT_VALID_OIL_LEVEL_MONITOR   (1u << 4)
#define MZD_MAINT_VALID_OIL_LEVEL_SENS_WARN (1u << 5)
#define MZD_MAINT_VALID_MAINT_WRENCH        (1u << 6) /* Legacy v0.6.0 alias for MZD_MAINT_VALID_FIXED_SCHED_INHIBIT */
#define MZD_MAINT_VALID_FIXED_SCHED_INHIBIT MZD_MAINT_VALID_MAINT_WRENCH /* 0x0143 slot 1 MntSwtch_B_Actl (fixed-schedule / Canada inhibit) */
#define MZD_MAINT_VALID_FUEL_TYPE           (1u << 7)
#define MZD_MAINT_VALID_OLS_VARIANT         (1u << 8)

/* CmdMaintenanceAction (0x0142) action codes (`action: uint8_t`) */
#define MZD_MAINT_ACTION_POLL_ENGINE_CONF        0u /* 0x01D5 [21 01] (read-only poll) */
#define MZD_MAINT_ACTION_RESET_OIL_DETERIORATION 1u /* 0x0131 [DD 4A 03] + 2000 ms release [DD 4A 00] (NEVER 0x01!) */
#define MZD_MAINT_ACTION_SET_SCHEDULED_DIST      2u /* 0x0145 [D9 30 u32 LE] (0x0001FFFF sentinel) */
#define MZD_MAINT_ACTION_SET_SCHEDULED_PERIOD    3u /* 0x0145 [D9 31 u8] (<= 67 && != 31) */
#define MZD_MAINT_ACTION_RESET_SCHEDULED_MAINT   4u /* 0x0131 [DD 52 value_u8] */
#define MZD_MAINT_ACTION_RESET_TIRE_ROTATION     5u /* 0x0131 [DD 53 value_u8] */
#define MZD_MAINT_ACTION_RESET_OIL_CHANGE        6u /* 0x0131 [DD 54 value_u8] */
#define MZD_MAINT_ACTION_RESET_AVG_FUEL          7u /* 0x0131 [DD 4F value_u8] (+ 1000 ms release [DD 4F 00] when 1) */
#define MZD_MAINT_ACTION_SET_OIL_MONITOR_MODE    8u /* 0x0131 [DD 4A 01=Fixed | 02=Flexible] + 2000 ms release [DD 4A 00] */
#define MZD_MAINT_SCHED_DIST_MAX                 0x0001FFFFu /* max 17-bit distance / inactive sentinel */
#define MZD_MAINT_SCHED_PERIOD_INACTIVE          67u         /* inactive sentinel for SetScheduledPeriod */

#define MZD_HELLO_CAP_BACKUP_CAMERA (1u << 0)
#define MZD_HELLO_CAP_CARPLAY       (1u << 1)
#define MZD_HELLO_CAP_TUNER         (1u << 2)
#define MZD_HELLO_CAP_HUD_LIVE_TX   (1u << 3)
#define MZD_HELLO_CAP_BOSE_AMP      (1u << 4)
#define MZD_HELLO_CAP_HUD           (1u << 5)

struct mzd_hal_hdr {
    uint16_t magic_ver;   /* 0..2   MZD_HAL_MAGIC_VER (0x4D01) */
    uint16_t op;          /* 2..4   MZD_OP_* */
    uint16_t flags;       /* 4..6   MZD_HAL_FLAG_* */
    uint16_t status;      /* 6..8   MZD_STATUS_* (on ACK frames; 0 otherwise) */
    uint32_t id;          /* 8..12  correlation ID (0 = unsolicited) */
    uint32_t payload_len; /* 12..16 payload length in bytes (<= 16384) */
};

struct mzd_tlv_hdr {
    uint16_t tag;         /* 0..2   MZD_TLV_* */
    uint16_t len;         /* 2..4   unpadded value length; next TLV at +align4(len) */
};

/* Fixed LE payloads matching Rust `mzd-protocol::hal` 1:1 (zero implicit padding) */

struct mzd_evt_hello {
    uint16_t display_w;         /*  0..2  */
    uint16_t display_h;         /*  2..4  */
    uint32_t caps_flags;        /*  4..8  MZD_HELLO_CAP_* */
    uint8_t  hud_support;       /*  8     MZD_CAP_* */
    uint8_t  max_volume;        /*  9     63 (Mazda Gen-1 Bose & Standard TAU) */
    uint8_t  storage_backing;   /* 10     MZD_STORAGE_* */
    uint8_t  region;            /* 11     MZD_REGION_* */
    uint32_t verified_eq_mask;  /* 12..16 bit (MZD_EQ_*) verified */
    uint64_t quota_bytes;       /* 16..24 Guest storage quota */
    uint64_t boot1_bytes;       /* 24..32 Detected eMMC boot1 size (0 if unknown) */
    uint32_t verified_bcm_mask; /* 32..36 bit (MZD_VEH_SETTING_*) verified */
    uint32_t _reserved;         /* 36..40 0 */
};

#define MZD_VEH_SETTING_DESC_FLAG_HAS_BOUNDS (1u << 0) /* min_val/max_val bytes valid */

struct mzd_tlv_veh_setting_desc_hdr {
    uint8_t  support;    /* 0     MZD_CAP_* */
    uint8_t  value_kind; /* 1     MZD_SETTING_KIND_* */
    uint8_t  live_tx;    /* 2     0 or 1 */
    uint8_t  flags;      /* 3     MZD_VEH_SETTING_DESC_FLAG_* */
    uint16_t key_id;     /* 4..6  MZD_VEH_SETTING_* */
    int8_t   min_val;    /* 6     signed inclusive min bound (valid iff HAS_BOUNDS) */
    int8_t   max_val;    /* 7     signed inclusive max bound (valid iff HAS_BOUNDS; UTF-8 key follows) */
};

struct mzd_tlv_eq_desc {
    uint8_t  param;   /* 0 MZD_EQ_* */
    uint8_t  support; /* 1 MZD_CAP_* */
    int8_t   min;     /* 2 */
    int8_t   max;     /* 3 */
    int8_t   def_val; /* 4 */
    uint8_t  live_tx; /* 5 0 or 1 */
    uint16_t _pad;    /* 6..8 0 */
};

struct mzd_evt_reverse {
    uint8_t engaged; /* 0 0 or 1 */
    uint8_t source;  /* 1 MZD_REV_SRC_* */
    uint8_t _pad[2]; /* 2..4 0 */
};

struct mzd_evt_camera {
    uint8_t signal;     /* 0 MZD_CAM_SIG_* */
    uint8_t standard;   /* 1 MZD_VID_STD_* */
    uint8_t power_good; /* 2 0 or 1 */
    uint8_t _pad;       /* 3 0 */
};

#define MZD_AUDIO_FLAG_HAS_OUTPUT_READY (1u << 4) /* bit 5 output_ready valid */
#define MZD_AUDIO_FLAG_OUTPUT_READY     (1u << 5) /* external TAU/speakers online */

struct mzd_evt_audio {
    uint8_t active_stream;  /* 0 MZD_STREAM_* */
    uint8_t latched_stream; /* 1 MZD_STREAM_* */
    uint8_t volume;         /* 2 */
    uint8_t media_volume;   /* 3 */
    uint8_t nav_volume;     /* 4 */
    uint8_t call_volume;    /* 5 */
    uint8_t max_volume;     /* 6 */
    uint8_t flags;          /* 7 bit0=muted, bit1=ducked, bit2=mic_en, bit3=bose, bit4=has_output_ready, bit5=output_ready */
    uint8_t _reserved[4];   /* 8..12 0 */
};

struct mzd_evt_display {
    uint8_t backlight_pct; /* 0 0..=100 */
    uint8_t scrim_alpha;   /* 1 0..=255 */
    uint8_t flags;         /* 2 bit0=night, bit1=screen_off, bit2=drm_failover, bit3=rev_ovr */
    uint8_t _pad;          /* 3 0 */
    uint8_t _reserved[4];  /* 4..8 0 */
};

#define MZD_POWER_FLAG_HAS_DISPLAY_MODE (1u << 6) /* display_power_mode byte valid */

struct mzd_evt_power {
    uint8_t  ignition;           /* 0 MZD_IGN_* */
    uint8_t  flags;              /* 1 bit0=acc_on, bit1=prewake, bit2=stealth_dark, bit3=quiescing, bit4=power_hold_active, bit5=battery_fresh, bit6=has_display_mode */
    uint16_t battery_mv;         /* 2..4 0=unknown/invalid, else <= 20000 */
    uint8_t  power_phase;        /* 4 MZD_POWER_PHASE_* */
    uint8_t  display_power_mode; /* 5 MZD_DISPLAY_POWER_* (valid iff MZD_POWER_FLAG_HAS_DISPLAY_MODE) */
    uint8_t  _reserved[2];       /* 6..8 0 */
};

struct mzd_evt_shutdown {
    uint8_t  reason;      /* 0 MZD_SHUTDOWN_* */
    uint8_t  _pad[3];     /* 1..4 0 */
    uint32_t deadline_ms; /* 4..8 Guest flush budget (250 ms) */
};

struct mzd_evt_watchdog {
    uint32_t seq;       /* 0..4 */
    uint32_t _pad;      /* 4..8 0 */
    uint64_t uptime_ms; /* 8..16 */
};

struct mzd_evt_vehicle {
    uint16_t speed_kph_x10;    /* 0..2 */
    int16_t  steering_deg_x10; /* 2..4 */
    uint8_t  gear;             /* 4 MZD_GEAR_* */
    uint8_t  dimmer_level;     /* 5 */
    uint8_t  flags;            /* 6 bit0=parking_brake, bit1=night_mode */
    uint8_t  _pad;             /* 7 0 */
    uint8_t  _reserved[4];     /* 8..12 0 */
};

#define MZD_TUNER_STATE_UNAVAILABLE   0u
#define MZD_TUNER_STATE_RELEASED      1u
#define MZD_TUNER_STATE_TUNING        2u
#define MZD_TUNER_STATE_TUNED         3u
#define MZD_TUNER_STATE_RELEASING     4u
#define MZD_TUNER_STATE_LOST          5u

struct mzd_evt_tuner_state {
    uint32_t freq_khz; /* nonzero only while Tuned */
    uint8_t  state;
    uint8_t  reserved[3];
};
struct mzd_evt_tuner {
    uint32_t freq_khz;      /* 0..4 */
    uint8_t  band;          /* 4 MZD_BAND_* */
    uint8_t  signal;        /* 5 0..=100 */
    uint8_t  hd_subchannel; /* 6 0xFF=none */
    uint8_t  flags;         /* 7 bit0=stereo */
    uint8_t  _reserved[4];  /* 8..12 0 */
};

#define MZD_BT_FLAG_DISCOVERABLE (1u << 0)
#define MZD_BT_FLAG_PAIRABLE     (1u << 1)
#define MZD_BT_FLAG_READY        (1u << 2) /* 1 once bluetoothd is online, bootstrapped, and fault-free */

struct mzd_evt_bluetooth {
    uint16_t remaining_s;  /* 0..2 */
    uint8_t  flags;        /* 2 MZD_BT_FLAG_* (bit0=discoverable, bit1=pairable, bit2=bt_ready) */
    uint8_t  _pad;         /* 3 0 */
    uint8_t  _reserved[4]; /* 4..8 0 */
};

struct mzd_evt_bt_ssp {
    uint32_t passkey; /* 0..4 0..=999999 */
};

#define MZD_BT_BOND_FLAG_CONNECTED (1u << 0)
#define MZD_BT_BOND_FLAG_REPAIRED  (1u << 1)

/* Followed by TLVs: MZD_TLV_BT_ADDRESS (required), opt MZD_TLV_BT_NAME */
struct mzd_evt_bt_device_bonded {
    uint8_t flags;        /* 0 MZD_BT_BOND_FLAG_* */
    uint8_t _reserved[3]; /* 1..4 0 */
};

#define MZD_BT_PAIR_END_BONDED    0u
#define MZD_BT_PAIR_END_CANCELLED 1u
#define MZD_BT_PAIR_END_TIMED_OUT 2u
#define MZD_BT_PAIR_END_FAULT     3u

struct mzd_evt_bt_pairing_ended {
    uint8_t reason;       /* 0 MZD_BT_PAIR_END_* */
    uint8_t _reserved[3]; /* 1..4 0 */
};

struct mzd_setting_payload {
    uint8_t  value_kind; /* 0    MZD_SETTING_KIND_* */
    uint8_t  _pad0;      /* 1    0 */
    uint16_t key_id;     /* 2..4 MZD_VEH_SETTING_* (0 = custom TLV key) */
    int32_t  value_i32;  /* 4..8 bool: 0/1; int: signed i32 */
};

struct mzd_evt_lifecycle {
    uint8_t storage;         /* 0 MZD_STORAGE_* */
    uint8_t interlock_block; /* 1 MZD_INTERLOCK_* */
    uint8_t flags;           /* 2 bit0=reboot_stock, bit1=uninstall, bit2=usb_upd, bit3=notice */
    uint8_t _pad;            /* 3 0 */
    uint8_t _reserved[4];    /* 4..8 0 */
};

struct mzd_evt_volume_ui {
    uint8_t display_stream; /* 0 MZD_STREAM_* */
    uint8_t latched_stream; /* 1 MZD_STREAM_* */
    uint8_t level;          /* 2 0..=max_level */
    uint8_t max_level;      /* 3 63 (Mazda Gen-1 Bose & Standard TAU) */
    uint8_t music_muted;    /* 4 0 or 1 */
    uint8_t user_initiated; /* 5 1=driver-initiated change, 0=silent HW/amp sync */
    uint8_t event_origin;   /* 6 MZD_VOL_ORIGIN_* */
    uint8_t _pad0;          /* 7 0 */
};

struct mzd_evt_yield_drm {
    uint8_t  reason;      /* 0    MZD_DRM_YIELD_* */
    uint8_t  _pad0;       /* 1    0 */
    uint16_t deadline_ms; /* 2..4 Cooperative drop budget (e.g. 150 ms) */
};

struct mzd_evt_flight_recorder {
    uint16_t chunk_index;     /* 0..2  0-based chunk index */
    uint16_t total_chunks;    /* 2..4  total chunks (>= 1) */
    uint32_t total_entries;   /* 4..8  total recorded events */
    uint32_t dropped_entries; /* 8..12 dropped due to 64 KiB cap */
};

struct mzd_evt_time_observation {
    int64_t  utc_ms;           /*  0..8  signed Unix epoch ms (valid iff MZD_TIME_FLAG_VALID) */
    uint64_t observed_mono_ms; /*  8..16 CLOCK_MONOTONIC ms at RX */
    uint32_t uncertainty_ms;   /* 16..20 +/- half-width ms (valid iff MZD_TIME_FLAG_HAS_UNCERTAINTY) */
    int16_t  utc_offset_min;   /* 20..22 total local-UTC offset min incl. DST (valid iff HAS_UTC_OFFSET) */
    int16_t  dst_offset_min;   /* 22..24 DST offset component min (valid iff HAS_DST_OFFSET) */
    uint8_t  source;           /* 24     MZD_TIME_SRC_* */
    uint8_t  flags;            /* 25     MZD_TIME_FLAG_* */
    uint8_t  _reserved[6];     /* 26..32 0 */
};

/* Followed by optional TLVs: BUNDLE_NAME, BUNDLE_VERSION, BUNDLE_BOARD, BUNDLE_SHA256, BUNDLE_PATH */
struct mzd_evt_usb_bundle_ready {
    uint8_t  flags;           /*  0     MZD_USB_BUNDLE_FLAG_* */
    uint8_t  schema;          /*  1     .mzd manifest.toml schema version (2; 0 when absent) */
    uint16_t _reserved;       /*  2..4  0 */
    uint32_t kernel_bytes;    /*  4..8  verified kernel size in bytes */
    uint32_t initramfs_bytes; /*  8..12 verified initramfs size in bytes (0 if absent) */
    uint32_t total_bytes;     /* 12..16 total verified payload bytes */
};

struct mzd_evt_powertrain {
    uint32_t valid_mask;         /*  0..4  MZD_PT_VALID_* presence bitmask */
    uint32_t odometer_km;        /*  4..8  total vehicle odometer (km) */
    uint16_t engine_rpm;         /*  8..10 engine speed (RPM) */
    uint16_t pcm_speed_kph_x100; /* 10..12 PCM vehicle speed (0.01 km/h) */
    uint16_t accel_pedal_raw;    /* 12..14 raw accelerator pedal position */
    uint16_t baro_kpa;           /* 14..16 barometric pressure (kPa) */
    uint16_t can_battery_mv;     /* 16..18 CAN GCC supply rail (mV, 250 mV steps) */
    int16_t  coolant_temp_c;     /* 18..20 engine coolant temperature (deg C) */
    int16_t  ambient_temp_c;     /* 20..22 outside ambient temperature (deg C) */
    uint8_t  fuel_level_raw;     /* 22     indicated fuel tank gauge level units */
    int8_t   steering_torque;    /* 23     signed EPAS steering column torque */
    uint8_t  epas_assist_power;  /* 24     EPAS assist power */
    uint8_t  _reserved[7];       /* 25..32 zero-filled */
};

struct mzd_evt_gnss_fix {
    uint64_t observed_mono_ms;   /*  0..8  CLOCK_MONOTONIC ms at epoch RX */
    int64_t  utc_ms;             /*  8..16 signed Unix epoch ms (1024-week rollover normalized) */
    uint32_t valid_mask;         /* 16..20 MZD_GNSS_VALID_* presence bitmask */
    int32_t  lat_e7;             /* 20..24 latitude in 1e-7 degrees (-900000000..=900000000) */
    int32_t  lon_e7;             /* 24..28 longitude in 1e-7 degrees (-1800000000..=1800000000) */
    int32_t  alt_mm;             /* 28..32 altitude MSL in millimeters */
    int32_t  geoid_sep_mm;       /* 32..36 geoid separation in millimeters */
    uint32_t speed_cm_s;         /* 36..40 ground speed in cm/s */
    uint32_t heading_mdeg;       /* 40..44 true heading/course in millidegrees (0..=360000) */
    uint16_t hdop_e2;            /* 44..46 HDOP * 100 (e.g. 125 = 1.25) */
    uint8_t  fix_quality;        /* 46     MZD_GNSS_FIX_* (0..=3) */
    uint8_t  satellites;         /* 47     satellites in use (0..=255) */
};
/* Optional trailing TLVs (0..=4): MZD_TLV_NMEA_SENTENCE (<= 120 B verified ASCII NMEA each) */

struct mzd_evt_energy_economy {
    uint32_t valid_mask;            /*  0..4  MZD_EEM_VALID_* */
    uint32_t odo_pulse_total;       /*  4..8  unwrapped monotonic 0x0107 payload[2] OdoCount (mod 255, 0xFF=SNA, 0.20 m/pulse) */
    uint32_t fuel_pulse_total;      /*  8..12 unwrapped monotonic 0x0107 payload[3] FuelPulse (mod 255, 0xFF=SNA, 200 uL/pulse) */
    uint16_t cluster_avg_fuel_raw;  /* 12..14 0x0124 payload[11..13] CmltAvlFuelE_D_HEC (0.01 L/100km, 0xFFFD over, 0xFFFF SNA) */
    uint16_t svd_fuel_rate_raw;     /* 14..16 0x0149 payload[1..3] SvdFuelRate_D_Actl (8 nL/s per LSB, 0xFFFF SNA) */
    uint16_t svd_fuel_ieloop_raw;   /* 16..18 0x0149 payload[3..5] SvdFuelByIEL_D_Actl */
    uint16_t regen_power_iel_raw;   /* 18..20 0x0149 payload[5..7] RgnGrtPwr_IEL_D_Actl (1 W/LSB) */
    uint16_t elec_load_iel_raw;     /* 20..22 0x0149 payload[7..9] PwrCons_IEL_D_Actl (1 W/LSB) */
    uint16_t istop_flags;           /* 22..24 MZD_ISTOP_FLAG_* */
    uint8_t  regen_bar_lvl;         /* 24     0x0147 payload[1] RgnPwr_Lvl_D_Actl (transport 0..=15; UI valid 0..=10) */
    uint8_t  cap_charge_bar_lvl;    /* 25     0x0147 payload[2] CpctCrg_Lvl_D_Actl (transport 0..=15; UI valid 0..=6) */
    uint8_t  cap_to_elec_active;    /* 26     0x0147 payload[3] CapToElc_B_Actl (0..=1) */
    uint8_t  energy_flow_state;     /* 27     0x0179 payload[1] EnergyFlowState_Req (0..=15) */
    uint8_t  cap_soc_level;         /* 28     0x0179 payload[2] CAP_SocLevel (0..=8; 8=keep-prior sentinel) */
    uint8_t  cap_soc_pct_warn;      /* 29     0x0112 (mask=0x02) payload[2] Warn_CapaSOC_Pc_Actl (1 %/LSB) */
    uint8_t  siss_status;           /* 30     0x0108 (mask=0x01) payload[1] SISSStatus */
    uint8_t  siss_engine_state;     /* 31     0x0108 (mask=0x01) payload[5] / 0x0175 b1+1 SISS_EngineState */
    uint8_t  cyl_state;             /* 32     0x0175 b1+2 CylState (0=NONE,1=0_4,2=2_4,3=4_4) */
    uint8_t  dist_unit_cfg;         /* 33     0x0124 payload[3] DistncUnitCnfg_D_Init (0..=2) */
    uint8_t  fuel_unit_cfg;         /* 34     0x0134 payload[13] (b11) AVGFUELUNITCNFG_D_INIT */
    uint8_t  regen_type;            /* 35     0x0123 BF10 payload[2] REGEN_Types (0=none, 2=i-ELOOP per Stock svcjcieem) */
    uint8_t  bisg_type;             /* 36     0x0123 BF10 payload[13] BISG_Types */
    uint8_t  fuel_type;             /* 37     0x0121 payload[1] / 0x0123 C103 payload[5] FuelType_Delivery (10|11=i-stop) */
    uint8_t  oil_deteriorate_lvl;   /* 38     0x011E (mask=0x02) payload[6] EEM_OIL_DETERIORATE_LEVEL */
    uint8_t  trip_reset_sync_mode;  /* 39     0x0139 payload[11] CstmzStat_Trip_Rst_Mde (0..=2) */
    uint8_t  dcdc_flags;            /* 40     MZD_DCDC_FLAG_* (0x0153 bits 0..3, 5) */
    uint8_t  dcdc_out_u_rq;         /* 41     0x0153 b4 p[6] DcdcOut_U_Rq (100..=180 live; 0xFF SNA; 0 unset) */
    uint8_t  dcdc_soc_chrg_over_u_rq;/* 42    0x0153 b10 p[12] DcdcSocChrgOver_U_Rq (17=12V recovery cap, 31=25V regen) */
    uint8_t  regen_ctl_stat;        /* 43     0x0112 (mask=0x02) p[1] RegenCtlStat_D_Actl (0=off, 1=standby, 2=active regen) */
    uint16_t battery_soc_pct_x10;   /* 44..46 12 V battery SOC in 0.1% units (0..=1000; 0x015E preferred, 0x0123 BF00 fallback) */
    uint8_t  _reserved[2];          /* 46..48 zero-filled */
};

struct mzd_evt_vehicle_capabilities {
    uint32_t observed_blocks_mask;  /*  0..4  MZD_VEH_CAP_BLK_* */
    uint32_t feature_flags;         /*  4..8  MZD_VEH_CAP_FEAT_* */
    uint16_t vehicle_type;          /*  8..10 0x0123 0xC103 p[3..=4] u16 LE */
    uint16_t tire_circumference_mm; /* 10..12 0x0123 0xC104 p[2..=3] u16 LE (0=unknown/SNA) */
    uint8_t  brand;                 /* 12     0x0123 0xC103 p[2] */
    uint8_t  body_style;            /* 13     0x0123 0xC103 p[6] */
    uint8_t  fuel_capability;       /* 14     0x0123 0xC103 p[5] */
    uint8_t  gearbox_type;          /* 15     0x0123 0xC103 p[7] */
    uint8_t  amp_type;              /* 16     0x0123 0xBF10 p[7] (2=Bose) */
    uint8_t  bsm_type;              /* 17     0x0123 0xBF07 p[6] */
    uint8_t  regen_type;            /* 18     0x0123 0xBF10 p[2] (2=i-ELOOP) */
    uint8_t  pcs_mrcc_type;         /* 19     0x0123 0xBF05 p[2] */
    uint8_t  psm_type;              /* 20     0x0123 0xBF04 p[7] */
    uint8_t  hud_type;              /* 21     0x0134 p[11] HUD_TYPE */
    uint8_t  destination_region;    /* 22     0x0123 0xBF01 p[2] (fallback BF11 p1[7]) */
    uint8_t  drive_type;            /* 23     0x0123 0xBF01 p[3] */
    uint8_t  _reserved[8];          /* 24..32 zero-filled */
};

struct mzd_evt_keyless_driver {
    uint32_t valid_mask;       /*  0..4  MZD_KEYLESS_VALID_* */
    uint16_t engine_start_key; /*  4..6  0x0176 p[1] (0=Unknown, 1..=5=Driver 1..=5, >5->0; 0xFFFF=unseen) */
    uint8_t  transmitter_no;   /*  6     0x0105 p[11] raw TransmitterNo (distinct from 0x0176) */
    uint8_t  door_lock_state;  /*  7     0x0105 p[12] DrLockStat_D_Actl */
    uint8_t  key_flags;        /*  8     MZD_KEY_FLAG_* */
    uint8_t  lamp_key_red;     /*  9     0x0105 p[5] Lamp_Key_Red_Cntrl (0..=3) */
    uint8_t  escl_display;     /* 10     0x0105 p[6] ESCL_Display */
    uint8_t  _pad;             /* 11     0 */
    uint8_t  _reserved[8];     /* 12..20 zero-filled (future DSM summary) */
};

struct mzd_evt_body_lighting_wipers {
    uint32_t valid_mask;         /*  0..4  MZD_BODY_VALID_* */
    uint8_t  doors_ajar_mask;    /*  4     MZD_DOOR_AJAR_* (4 cabin doors only; no trunk/hood on Gen-1) */
    uint8_t  turn_hazard_mask;   /*  5     MZD_TURN_HAZARD_* */
    uint8_t  exterior_lamp_mask; /*  6     MZD_EXT_LAMP_* */
    uint8_t  headlight_mode;     /*  7     0x0101 p[5] Warn_HeadLght_D_Actl */
    uint8_t  rls_headlight_req;  /*  8     0x0101 p[10] Warn_RLS_HeadReq_D_Actl */
    uint8_t  front_wiper_state;  /*  9     0x0101 p[12] Warn_FrntWipr_D_Actl */
    uint8_t  rls_wiper_req;      /* 10     0x0101 p[13] Warn_RLS_WiperReq_D_Actl */
    uint8_t  rear_wiper_active;  /* 11     0x0162 p[1] Warn_RearWiprLo_B_Rq */
    uint8_t  washer_fluid_level; /* 12     0x0101 p[11] Warn_WshrLvl_D_Actl (0..=3) */
    uint8_t  brake_fluid_level;  /* 13     0x0101 p[14] Warn_BrkFluidLvl_D_Actl (0..=3) */
    uint8_t  oil_pressure_warn;  /* 14     0x0162 p[7] Warn_OilPrss_D_Actl */
    uint8_t  _pad;               /* 15     0 */
    uint8_t  _reserved[8];       /* 16..24 zero-filled */
};

struct mzd_evt_safety_adas {
    uint32_t valid_mask;                /*  0..4  MZD_SAFETY_VALID_* */
    uint8_t  occupant_flags;            /*  4     MZD_OCCUPANT_* */
    uint8_t  rcm_ril_req;               /*  5     0x010D p[5] RIL_Req (0..=3) */
    uint8_t  ocs_status;                /*  6     0x010D p[8] OCS_Status */
    uint8_t  pad_ind;                   /*  7     0x010D p[7] PAD_Ind */
    uint8_t  bsm_warn_left;             /*  8     0x0110 p[4] Warn_BSM_Warn_L */
    uint8_t  bsm_warn_right;            /*  9     0x0110 p[3] Warn_BSM_Warn_R */
    uint8_t  bsm_status;                /* 10     0x0110 p[5] Warn_BSM_Status (0..=3) */
    uint8_t  rcta_status;               /* 11     0x0110 p[12] Warn_RCTA_Status (0..=3) */
    uint8_t  bsm_rcta_flags;            /* 12     MZD_BSM_RCTA_* */
    uint8_t  tpms_lamp;                 /* 13     0x0120 p[3] Warn_TPMSCtlLamp_D_Rq (0..=3; indirect ABS TPMS) */
    uint8_t  tpms_display;              /* 14     0x0120 p[2] Warn_TPMSDis_D_Rq */
    uint8_t  tpms_buzzer;               /* 15     0x0120 p[1] != 0 Warn_TPMSWarnBuzzer_B_Rq */
    uint8_t  dsc_active_flags;          /* 16     MZD_DSC_ACTIVE_* */
    uint8_t  abs_lamp;                  /* 17     0x0104 p[10] DrvAntiLckLamp_D_Rq (0..=7) */
    uint8_t  slip_lamp;                 /* 18     0x0104 p[13] DrvSlipCtlLamp_D_Rq (0..=3) */
    uint8_t  scbs_status;               /* 19     0x010C p[11] SCBS_Status */
    uint8_t  adas_lamps_acc_ldw_hbc[3]; /* 20..23 0x010E p[1], p[2], p[3] */
    uint8_t  adas_fault_flags;          /* 23     MZD_ADAS_FAULT_* */
    uint8_t  _reserved[8];              /* 24..32 zero-filled */
};

struct mzd_evt_parking_sensors {
    uint8_t valid_mask;         /*  0     MZD_PARKING_VALID_* */
    uint8_t status_flags;       /*  1     MZD_PARKING_STATUS_* (0x0114 p[1,2,10]) */
    uint8_t sys_variation;      /*  2     0x0114 p[9] PSM_SysVariation (0..=3) */
    uint8_t zones[6];           /*  3..9  [front_l, front_c, front_r, rear_l, rear_c, rear_r] (0..=7) */
    uint8_t camera_view_status; /*  9     0x0102 p[9] Camera_View_Status */
    uint8_t view_system_status; /* 10     0x0102 p[7] ViewSystem_Status */
    uint8_t _reserved[5];       /* 11..16 zero-filled */
};

struct mzd_evt_vehicle_dynamics {
    uint32_t valid_mask;         /*  0..4  MZD_DYNAMICS_VALID_* */
    uint16_t yaw_rate_sum_raw;   /*  4..6  0x0116 p[1..=2] LE sum of yaw_sample_count 12-bit samples */
    uint16_t long_accel_raw;     /*  6..8  0x0116 p[5..=6] LE 13-bit 0..=8191 */
    uint16_t brake_pressure_raw; /*  8..10 0x0116 p[7..=8] LE 13-bit 0..=762 */
    uint16_t lat_accel_raw;      /* 10..12 0x0169 p[2..=3] LE 13-bit 0..=8191 */
    int16_t  yaw_rate_deg_s_x10; /* 12..14 round((sum/cnt - 2047) * 10 / 26.5), +CCW/Left, INT16_MIN=invalid */
    int16_t  lat_accel_cm_s2;    /* 14..16 (raw - 4000) in 0.01 m/s^2, +Left, INT16_MIN=invalid */
    int16_t  long_accel_cm_s2;   /* 16..18 (raw - 4000) in 0.01 m/s^2, +Fwd, INT16_MIN=invalid */
    int16_t  brake_pressure_kpa; /* 18..20 round(raw * 32.768 - 5000.0) in kPa, INT16_MIN=invalid */
    uint8_t  yaw_sample_count;   /* 20     0x0116 p[3] accumulated CAN sample count (0=invalid) */
    uint8_t  long_accel_qf;      /* 21     0x0116 p[4] QF (3=valid) */
    uint8_t  brake_pressure_qf;  /* 22     0x0116 p[9] QF (3=valid) */
    uint8_t  lat_accel_qf;       /* 23     0x0169 p[1] QF (3=valid) */
};

struct mzd_evt_hud_status {
    uint32_t valid_mask;   /*  0..4  MZD_HUD_VALID_* */
    uint8_t  equipped;     /*  4     0 or 1 (0x0124 p[9] HUD_Equip_B_Status) */
    uint8_t  active;       /*  5     0 or 1 (0x0134 p[10] HUD_ACTIVE_B) */
    uint8_t  hud_type;     /*  6     MZD_HUD_TYPE_* (0=None, 1=Mono, 2=Color, 3=J78) */
    uint8_t  owner;        /*  7     MZD_HUD_SRC_* (0..=2) or MZD_HUD_OWNER_NONE (0xFF) */
    uint8_t  tsr_status;   /*  8     0x014F p[2] TSR_Feature_Status */
    uint8_t  tsr_mode;     /*  9     0x014F p[1] TSR_Feature_Mode */
    uint8_t  _reserved[2]; /* 10..12 zero-filled */
};

struct mzd_evt_maintenance {
    uint32_t valid_mask;                  /*  0..4  MZD_MAINT_VALID_* */
    uint8_t  oil_deterioration_pct;       /*  4     oil life remaining 0..=100 (100=fresh, 0=due; 10*(raw-1) for raw 1..=11), 0xFF SNA */
    uint8_t  oil_deterioration_warn;      /*  5     0x0157 payload[7] Oil_deteriorate_warning */
    uint8_t  oil_deterioration_active;    /*  6     0x0157 payload[11] OilDtrWrn_Stat_B_Actl */
    uint8_t  oil_deterioration_reset_echo;/*  7     0x0157 payload[8] OilDtrWrn_Init_B_Eco */
    uint8_t  oil_level_monitor;           /*  8     0x011E b1+8 OilLevelStatusMonitor */
    uint8_t  oil_level_sens_warn;         /*  9     0x011E b1+9 OilLevelSensWarn_B_Rq */
    uint8_t  maint_wrench_active;         /* 10     0x0143 slot 1 MntSwtch_B_Actl (HEC fixed-schedule / Canada flexible-oil inhibit; NOT a dash wrench telltale; wire name preserved for v0.6.0 ABI) */
    uint8_t  fuel_type;                   /* 11     0x0121 b0 FuelType_Delivery */
    uint8_t  ols_variant;                 /* 12     0x0121 b1 OLS_Monitor_Variants */
    uint8_t  _reserved[11];               /* 13..24 zero-filled */
};

struct mzd_evt_vehicle_warnings {
    uint64_t warning_bits_lo;  /*  0..8  MZD_WARN_* bitmask (disjoint per MZD_WARN_SRC_*) */
    uint32_t valid_mask;       /*  8..12 MZD_WARN_SRC_* source frame freshness bitmask */
    uint8_t  tpms_state_raw;   /* 12     0x0143 p[8] TPMS_State (valid iff WARN_SRC_0143) */
    uint8_t  coolant_warn_raw; /* 13     0x0143 p[4] EngCInt_Wrn_D_Rq (1=red, 2=flash, 3=cold blue) */
    uint8_t  epb_disp_raw;     /* 14     0x0102 p[2] EPB_Disp_Sts (valid iff WARN_SRC_0102) */
    uint8_t  _reserved[9];     /* 15..24 zero-filled */
};

struct mzd_evt_vehicle_clock {
    uint64_t observed_mono_ms;    /*  0..8  monotonic ms (state.shm.monotonic_ms domain) */
    uint32_t global_real_time_ds; /*  8..12 0x0123 0xC000 GlobalRealTime (0.1 s/LSB; valid iff HAS_GRT) */
    uint16_t ig_on_timer_s;       /* 12..14 0x0123 0xBF00 ig_OnTimer (1 s/LSB; valid iff HAS_IG_TIMER) */
    uint8_t  flags;               /* 14     MZD_VEHICLE_CLOCK_FLAG_* */
    uint8_t  power_mode_raw;      /* 15     0x0123 0xC000 p[6] pwMdeExtern_D_Actl (valid iff HAS_POWER_MODE) */
};

struct mzd_cmd_maintenance_action {
    uint8_t  action;       /* 0    MZD_MAINT_ACTION_* (0..=8) */
    uint8_t  value_u8;     /* 1    action-specific value byte */
    uint8_t  _reserved[2]; /* 2..4 zero-filled */
    uint32_t distance_u32; /* 4..8 SetScheduledDist distance (0x0001FFFF inactive sentinel) */
};

struct mzd_cmd_usb_update {
    uint8_t mode; /* 0 = MZD_USB_UPDATE_INSTALL, 1 = MZD_USB_UPDATE_TRY, 2 = MZD_USB_UPDATE_APPLY_STAGED (0 B payload -> Install) */
};

struct mzd_cmd_set_volume {
    uint8_t level;   /* 0   0..=max_volume */
    uint8_t stream;  /* 1   MZD_STREAM_* or 0xFF for active latched stream */
    uint8_t _pad[2]; /* 2..4 0 */
};

struct mzd_cmd_screen_off_timeout {
    uint16_t seconds;      /* 0..2 0=off, 15|30|60|120 */
    uint8_t  wake_for_nav; /* 2    0=false, 1=true, 0xFF=unchanged */
    uint8_t  _pad;         /* 3    0 */
};

#define MZD_BACKLIGHT_SCALE_MAX_RAMP_MS 3000u

struct mzd_cmd_night_trim {
    int8_t  step;    /* 0    -5..=+5 Stock 74.00.324A night curve */
    uint8_t _pad[3]; /* 1..4 0 */
};

struct mzd_cmd_set_backlight_scale {
    uint8_t  scale_pct; /* 0    0..=100 (clamped to 100; 100=normal, 0=LED off) */
    uint8_t  _reserved; /* 1    0 (ignored on RX) */
    uint16_t ramp_ms;   /* 2..4 0..=3000 ms easeOutCubic ramp (clamped to 3000; 0=immediate) */
};
typedef struct mzd_cmd_set_backlight_scale mzd_cmd_set_backlight_scale_t;

struct mzd_cmd_radio_coex {
    uint8_t wifi_priority; /* 0    1=bt_coex_state=0, 0=bt_coex_state=1 */
    uint8_t _pad[3];       /* 1..4 0 */
};

struct mzd_cmd_evict_wifi_sta {
    uint8_t ipv4[4]; /* 0..4 AP client IPv4 (192.168.100.100..=200), or 0.0.0.0 for all non-service STAs */
};

struct mzd_cmd_guest_ready {
    uint32_t caps; /* 0..4 MZD_GUEST_CAP_* (fail-safe default: 0) */
};

struct mzd_cmd_tune_radio {
    uint32_t freq_khz; /* 0..4 */
    uint8_t  band;     /* 4    MZD_BAND_* */
    uint8_t  _pad[3];  /* 5..8 0 */
};

struct mzd_cmd_hud_nav {
    uint32_t distance_m;      /* 0..4 */
    uint16_t speed_limit_kph; /* 4..6 0=none */
    uint8_t  source;          /* 6    MZD_HUD_SRC_* */
    uint8_t  _pad;            /* 7    0 */
};

struct mzd_sim_inject_hdr {
    uint8_t kind;    /* 0    MZD_SIM_INJECT_* */
    uint8_t _pad[3]; /* 1..4 0 */
};

/* Followed by optional TLVs: MZD_TLV_BT_ADDRESS, MZD_TLV_BT_NAME (when clear == 0) */
struct mzd_sim_inject_bt_ssp {
    uint32_t passkey; /* 0..4 6-digit SSP numeric comparison passkey */
    uint8_t  clear;   /* 4    0=emit EvtBtSspRequest, 1=emit EvtBtSspCleared */
    uint8_t  _pad[3]; /* 5..8 0 */
};

/* ── 4. /run/mzd/camera.shm & /run/mzd/{camera,video}.sock (DMABUF C-ABI) ── */

#define MZD_CAM_SHM_MAGIC             0x474C5052u /* "GLPR" little-endian */
#define MZD_CAM_SHM_HEADER_SIZE       64u
#define MZD_CAM_SHM_PROVIDER_MZD_CAM  3u
#define MZD_CAM_PIXFMT_RGB565_PINGPONG 1u
#define MZD_CAM_SHM_SIG_UNKNOWN       0u
#define MZD_CAM_SHM_SIG_WARMING       1u
#define MZD_CAM_SHM_SIG_LOCKED        2u
#define MZD_CAM_SHM_SLOT0_OFFSET      4096u
#define MZD_CAM_SHM_SLOT_STRIDE_BYTES 692224u     /* 0xA9000 */
#define MZD_CAM_SHM_TOTAL_BYTES       1388544u    /* 4096 + 2 * 692224 */

struct mzd_cam_shm_hdr {
    uint32_t magic;               /*  0..4  MZD_CAM_SHM_MAGIC (0x474C5052) */
    uint32_t active;              /*  4..8  1 when live frames published */
    uint32_t frame_seq;           /*  8..12 monotonic frame counter (>0) */
    uint32_t width;               /* 12..16 active frame width (e.g. 720) */
    uint32_t height;              /* 16..20 active frame height (e.g. 480) */
    uint32_t fps_x10;             /* 20..24 measured fps * 10 (e.g. 600) */
    uint32_t provider_kind;       /* 24..28 3 = MZD_CAM_SHM_PROVIDER_MZD_CAM */
    uint32_t demand;              /* 28..32 1 while failover/consumer needs SHM frames */
    uint32_t direct_fb;           /* 32..36 reserved (0) */
    uint32_t camera_signal_state; /* 36..40 MZD_CAM_SHM_SIG_* */
    uint32_t active_slot;         /* 40..44 ping-pong slot index (0 or 1) */
    uint32_t pixel_format;        /* 44..48 1 = MZD_CAM_PIXFMT_RGB565_PINGPONG */
    uint32_t slot_stride_bytes;   /* 48..52 692224 (0xA9000) */
    uint32_t reserved_tail[3];    /* 52..64 reserved (0) */
};

#define MZD_DMABUF_CMD_REGISTER_V1 1u
#define MZD_DMABUF_CMD_PRESENT     2u
#define MZD_DMABUF_CMD_STOP        3u
#define MZD_DMABUF_CMD_REGISTER_V2 4u
#define MZD_DMABUF_CMD_RELEASE     10u

#define MZD_FOURCC_RG16 0x36314752u /* 'RG16' DRM_FORMAT_RGB565 */
#define MZD_FOURCC_NV12 0x3231564Eu /* 'NV12' DRM_FORMAT_NV12 */
#define MZD_FOURCC_YU12 0x32315559u /* 'YU12' DRM_FORMAT_YUV420 */

#define MZD_PRESENT_FLAG_RIGHT_EDGE_LUMA 0x100u
#define MZD_PRESENT_FLAG_CAM_SIGNAL      0x200u

struct mzd_dmabuf_reg_v1 {
    uint32_t cmd;       /* MZD_DMABUF_CMD_REGISTER_V1 (1) */
    uint32_t count;     /* 1..=16 (matching SCM_RIGHTS FD count) */
    uint32_t width;
    uint32_t height;
    uint32_t y_stride;
    uint32_t u_offset;
    uint32_t v_offset;
    uint32_t uv_stride;
    uint32_t buf_size;
};

struct mzd_dmabuf_reg_v2 {
    uint32_t cmd;       /* MZD_DMABUF_CMD_REGISTER_V2 (4) */
    uint32_t count;     /* 1..=16 (matching SCM_RIGHTS FD count) */
    uint32_t width;
    uint32_t height;
    uint32_t y_stride;
    uint32_t u_offset;
    uint32_t v_offset;
    uint32_t uv_stride;
    uint32_t buf_size;
    uint32_t fourcc;    /* MZD_FOURCC_* */
};

struct mzd_dmabuf_present {
    uint32_t cmd;       /* MZD_DMABUF_CMD_PRESENT (2) */
    uint32_t buf_idx;
    uint32_t seq;
    uint32_t fps_x10;
    uint32_t meta_word; /* 0x100|avg_y or 0x200|sig_state or 0 */
};

struct mzd_dmabuf_stop {
    uint32_t cmd;       /* MZD_DMABUF_CMD_STOP (3) */
};

struct mzd_dmabuf_release {
    uint32_t cmd;       /* MZD_DMABUF_CMD_RELEASE (10) */
    uint32_t buf_idx;
};

/* ── 4b. Simulator-Only Display Shared Memory ($MZD_SIM_DISPLAY_SHM) ─────── */

#define MZD_DISPLAY_SHM_MAGIC             0x46445A4Du /* "MZDF" little-endian */
#define MZD_DISPLAY_SHM_VERSION           1u
#define MZD_DISPLAY_SHM_HEADER_SIZE       64u
#define MZD_DISPLAY_SHM_WIDTH             800u
#define MZD_DISPLAY_SHM_HEIGHT            480u
#define MZD_DISPLAY_SHM_STRIDE_BYTES      3200u
#define MZD_DISPLAY_PIXFMT_XRGB8888       1u          /* 0x00RRGGBB LE */
#define MZD_DISPLAY_PIXFMT_RGBA8888       2u          /* [R, G, B, A] bytes */
#define MZD_DISPLAY_SHM_SLOT0_OFFSET      4096u
#define MZD_DISPLAY_SHM_SLOT_STRIDE_BYTES 1536000u    /* 800 * 480 * 4 */
#define MZD_DISPLAY_SHM_TOTAL_BYTES       3076096u    /* 4096 + 2 * 1536000 */

struct mzd_display_shm_hdr {
    MZD_ALIGN64 uint32_t magic;   /*  0..4  MZD_DISPLAY_SHM_MAGIC (0x46445A4D) */
    uint16_t version;             /*  4..6  1 */
    uint16_t size_bytes;          /*  6..8  64 */
    uint32_t seq;                 /*  8..12 seqlock: 0=none, odd=flipping, even>=2=published */
    uint32_t flags;               /* 12..16 reserved (0) */
    uint32_t width;               /* 16..20 800 */
    uint32_t height;              /* 20..24 480 */
    uint32_t stride_bytes;        /* 24..28 3200 */
    uint32_t pixel_format;        /* 28..32 MZD_DISPLAY_PIXFMT_* */
    uint32_t active_slot;         /* 32..36 ping-pong slot index (0 or 1) */
    uint32_t slot_stride_bytes;   /* 36..40 1536000 */
    uint8_t  _reserved[24];       /* 40..64 zero-filled */
};

/* ── 5. Compile-Time ABI Layout Proofs (C11 + C++11/17) ──────────────────── */

MZD_STATIC_ASSERT(sizeof(struct mzd_state_shm) == 64, "mzd_state_shm must be 64 bytes");
MZD_STATIC_ASSERT(MZD_ALIGNOF(struct mzd_state_shm) == 64, "mzd_state_shm must be 64-byte aligned");
MZD_STATIC_ASSERT(offsetof(struct mzd_state_shm, seq) == 8, "seq offset must be 8");
MZD_STATIC_ASSERT(offsetof(struct mzd_state_shm, flags) == 12, "flags offset must be 12");
MZD_STATIC_ASSERT(offsetof(struct mzd_state_shm, mono_ms) == 16, "mono_ms offset must be 16");
MZD_STATIC_ASSERT(offsetof(struct mzd_state_shm, battery_mv) == 24, "battery_mv offset must be 24");
MZD_STATIC_ASSERT(offsetof(struct mzd_state_shm, backlight_pct) == 30, "backlight_pct offset must be 30");
MZD_STATIC_ASSERT(offsetof(struct mzd_state_shm, scrim_alpha) == 31, "scrim_alpha offset must be 31");
MZD_STATIC_ASSERT(offsetof(struct mzd_state_shm, volume) == 32, "volume offset must be 32");
MZD_STATIC_ASSERT(offsetof(struct mzd_state_shm, boot_phase) == 38, "boot_phase offset must be 38");
MZD_STATIC_ASSERT(offsetof(struct mzd_state_shm, power_phase) == 39, "power_phase offset must be 39");
MZD_STATIC_ASSERT(offsetof(struct mzd_state_shm, display_power_mode) == 40, "display_power_mode offset must be 40");
MZD_STATIC_ASSERT(offsetof(struct mzd_state_shm, _reserved) == 41, "_reserved offset must be 41");

MZD_STATIC_ASSERT(sizeof(struct mzd_input_event) == 16, "mzd_input_event must be 16 bytes");
MZD_STATIC_ASSERT(offsetof(struct mzd_input_event, kind) == 4, "kind offset must be 4");
MZD_STATIC_ASSERT(offsetof(struct mzd_input_event, x) == 8, "x offset must be 8");
MZD_STATIC_ASSERT(offsetof(struct mzd_input_event, seq) == 12, "seq offset must be 12");

MZD_STATIC_ASSERT(sizeof(struct mzd_hal_hdr) == 16, "mzd_hal_hdr must be 16 bytes");
MZD_STATIC_ASSERT(offsetof(struct mzd_hal_hdr, op) == 2, "op offset must be 2");
MZD_STATIC_ASSERT(offsetof(struct mzd_hal_hdr, flags) == 4, "flags offset must be 4");
MZD_STATIC_ASSERT(offsetof(struct mzd_hal_hdr, status) == 6, "status offset must be 6");
MZD_STATIC_ASSERT(offsetof(struct mzd_hal_hdr, id) == 8, "id offset must be 8");
MZD_STATIC_ASSERT(offsetof(struct mzd_hal_hdr, payload_len) == 12, "payload_len offset must be 12");
MZD_STATIC_ASSERT(sizeof(struct mzd_tlv_hdr) == 4, "mzd_tlv_hdr must be 4 bytes");

MZD_STATIC_ASSERT(sizeof(struct mzd_evt_hello) == 40, "mzd_evt_hello must be 40 bytes");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_hello, region) == 11, "region offset must be 11");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_hello, verified_eq_mask) == 12, "verified_eq_mask offset must be 12");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_hello, quota_bytes) == 16, "quota_bytes offset must be 16");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_hello, boot1_bytes) == 24, "boot1_bytes offset must be 24");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_hello, verified_bcm_mask) == 32, "verified_bcm_mask offset must be 32");
MZD_STATIC_ASSERT(sizeof(struct mzd_tlv_veh_setting_desc_hdr) == 8, "mzd_tlv_veh_setting_desc_hdr must be 8 bytes");
MZD_STATIC_ASSERT(offsetof(struct mzd_tlv_veh_setting_desc_hdr, flags) == 3, "veh_setting_desc flags offset must be 3");
MZD_STATIC_ASSERT(offsetof(struct mzd_tlv_veh_setting_desc_hdr, key_id) == 4, "veh_setting_desc key_id offset must be 4");
MZD_STATIC_ASSERT(offsetof(struct mzd_tlv_veh_setting_desc_hdr, min_val) == 6, "veh_setting_desc min_val offset must be 6");
MZD_STATIC_ASSERT(offsetof(struct mzd_tlv_veh_setting_desc_hdr, max_val) == 7, "veh_setting_desc max_val offset must be 7");
MZD_STATIC_ASSERT(sizeof(struct mzd_tlv_eq_desc) == 8, "mzd_tlv_eq_desc must be 8 bytes");
MZD_STATIC_ASSERT(sizeof(struct mzd_evt_reverse) == 4, "mzd_evt_reverse must be 4 bytes");
MZD_STATIC_ASSERT(sizeof(struct mzd_evt_camera) == 4, "mzd_evt_camera must be 4 bytes");
MZD_STATIC_ASSERT(sizeof(struct mzd_evt_audio) == 12, "mzd_evt_audio must be 12 bytes");
MZD_STATIC_ASSERT(sizeof(struct mzd_evt_display) == 8, "mzd_evt_display must be 8 bytes");
MZD_STATIC_ASSERT(sizeof(struct mzd_evt_power) == 8, "mzd_evt_power must be 8 bytes");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_power, power_phase) == 4, "evt_power power_phase offset must be 4");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_power, display_power_mode) == 5, "evt_power display_power_mode offset must be 5");
MZD_STATIC_ASSERT(sizeof(struct mzd_evt_shutdown) == 8, "mzd_evt_shutdown must be 8 bytes");
MZD_STATIC_ASSERT(sizeof(struct mzd_evt_watchdog) == 16, "mzd_evt_watchdog must be 16 bytes");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_watchdog, uptime_ms) == 8, "uptime_ms offset must be 8");
MZD_STATIC_ASSERT(sizeof(struct mzd_evt_vehicle) == 12, "mzd_evt_vehicle must be 12 bytes");
MZD_STATIC_ASSERT(sizeof(struct mzd_evt_tuner_state) == 8, "mzd_evt_tuner_state must be 8 bytes");
MZD_STATIC_ASSERT(sizeof(struct mzd_evt_tuner) == 12, "mzd_evt_tuner must be 12 bytes");
MZD_STATIC_ASSERT(sizeof(struct mzd_evt_bluetooth) == 8, "mzd_evt_bluetooth must be 8 bytes");
MZD_STATIC_ASSERT(sizeof(struct mzd_evt_bt_ssp) == 4, "mzd_evt_bt_ssp must be 4 bytes");
MZD_STATIC_ASSERT(sizeof(struct mzd_evt_bt_device_bonded) == 4, "mzd_evt_bt_device_bonded must be 4 bytes");
MZD_STATIC_ASSERT(sizeof(struct mzd_evt_bt_pairing_ended) == 4, "mzd_evt_bt_pairing_ended must be 4 bytes");
MZD_STATIC_ASSERT(sizeof(struct mzd_setting_payload) == 8, "mzd_setting_payload must be 8 bytes");
MZD_STATIC_ASSERT(offsetof(struct mzd_setting_payload, key_id) == 2, "setting key_id offset must be 2");
MZD_STATIC_ASSERT(sizeof(struct mzd_evt_lifecycle) == 8, "mzd_evt_lifecycle must be 8 bytes");
MZD_STATIC_ASSERT(sizeof(struct mzd_evt_volume_ui) == 8, "mzd_evt_volume_ui must be 8 bytes");
MZD_STATIC_ASSERT(sizeof(struct mzd_evt_yield_drm) == 4, "mzd_evt_yield_drm must be 4 bytes");
MZD_STATIC_ASSERT(sizeof(struct mzd_evt_flight_recorder) == 12, "mzd_evt_flight_recorder must be 12 bytes");
MZD_STATIC_ASSERT(sizeof(struct mzd_evt_time_observation) == 32, "mzd_evt_time_observation must be 32 bytes");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_time_observation, observed_mono_ms) == 8, "time_obs observed_mono_ms offset must be 8");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_time_observation, uncertainty_ms) == 16, "time_obs uncertainty_ms offset must be 16");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_time_observation, utc_offset_min) == 20, "time_obs utc_offset_min offset must be 20");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_time_observation, dst_offset_min) == 22, "time_obs dst_offset_min offset must be 22");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_time_observation, source) == 24, "time_obs source offset must be 24");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_time_observation, flags) == 25, "time_obs flags offset must be 25");
MZD_STATIC_ASSERT(sizeof(struct mzd_evt_usb_bundle_ready) == 16, "mzd_evt_usb_bundle_ready must be 16 bytes");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_usb_bundle_ready, kernel_bytes) == 4, "usb_bundle kernel_bytes offset must be 4");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_usb_bundle_ready, initramfs_bytes) == 8, "usb_bundle initramfs_bytes offset must be 8");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_usb_bundle_ready, total_bytes) == 12, "usb_bundle total_bytes offset must be 12");
MZD_STATIC_ASSERT(sizeof(struct mzd_evt_powertrain) == 32, "mzd_evt_powertrain must be 32 bytes");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_powertrain, odometer_km) == 4, "powertrain odometer_km offset must be 4");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_powertrain, engine_rpm) == 8, "powertrain engine_rpm offset must be 8");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_powertrain, pcm_speed_kph_x100) == 10, "powertrain pcm_speed_kph_x100 offset must be 10");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_powertrain, accel_pedal_raw) == 12, "powertrain accel_pedal_raw offset must be 12");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_powertrain, baro_kpa) == 14, "powertrain baro_kpa offset must be 14");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_powertrain, can_battery_mv) == 16, "powertrain can_battery_mv offset must be 16");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_powertrain, coolant_temp_c) == 18, "powertrain coolant_temp_c offset must be 18");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_powertrain, ambient_temp_c) == 20, "powertrain ambient_temp_c offset must be 20");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_powertrain, fuel_level_raw) == 22, "powertrain fuel_level_raw offset must be 22");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_powertrain, steering_torque) == 23, "powertrain steering_torque offset must be 23");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_powertrain, epas_assist_power) == 24, "powertrain epas_assist_power offset must be 24");
MZD_STATIC_ASSERT(sizeof(struct mzd_evt_gnss_fix) == 48, "mzd_evt_gnss_fix must be 48 bytes");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_gnss_fix, observed_mono_ms) == 0, "gnss observed_mono_ms offset must be 0");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_gnss_fix, utc_ms) == 8, "gnss utc_ms offset must be 8");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_gnss_fix, valid_mask) == 16, "gnss valid_mask offset must be 16");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_gnss_fix, lat_e7) == 20, "gnss lat_e7 offset must be 20");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_gnss_fix, lon_e7) == 24, "gnss lon_e7 offset must be 24");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_gnss_fix, alt_mm) == 28, "gnss alt_mm offset must be 28");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_gnss_fix, geoid_sep_mm) == 32, "gnss geoid_sep_mm offset must be 32");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_gnss_fix, speed_cm_s) == 36, "gnss speed_cm_s offset must be 36");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_gnss_fix, heading_mdeg) == 40, "gnss heading_mdeg offset must be 40");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_gnss_fix, hdop_e2) == 44, "gnss hdop_e2 offset must be 44");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_gnss_fix, fix_quality) == 46, "gnss fix_quality offset must be 46");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_gnss_fix, satellites) == 47, "gnss satellites offset must be 47");
MZD_STATIC_ASSERT(sizeof(struct mzd_evt_vehicle_capabilities) == 32, "mzd_evt_vehicle_capabilities must be 32 bytes");
MZD_STATIC_ASSERT(MZD_ALIGNOF(struct mzd_evt_vehicle_capabilities) == 4, "mzd_evt_vehicle_capabilities align must be 4");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_vehicle_capabilities, feature_flags) == 4, "veh_cap feature_flags offset must be 4");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_vehicle_capabilities, vehicle_type) == 8, "veh_cap vehicle_type offset must be 8");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_vehicle_capabilities, tire_circumference_mm) == 10, "veh_cap tire_circumference_mm offset must be 10");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_vehicle_capabilities, brand) == 12, "veh_cap brand offset must be 12");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_vehicle_capabilities, gearbox_type) == 15, "veh_cap gearbox_type offset must be 15");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_vehicle_capabilities, amp_type) == 16, "veh_cap amp_type offset must be 16");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_vehicle_capabilities, hud_type) == 21, "veh_cap hud_type offset must be 21");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_vehicle_capabilities, drive_type) == 23, "veh_cap drive_type offset must be 23");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_vehicle_capabilities, _reserved) == 24, "veh_cap _reserved offset must be 24");
MZD_STATIC_ASSERT(sizeof(struct mzd_evt_keyless_driver) == 20, "mzd_evt_keyless_driver must be 20 bytes");
MZD_STATIC_ASSERT(MZD_ALIGNOF(struct mzd_evt_keyless_driver) == 4, "mzd_evt_keyless_driver align must be 4");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_keyless_driver, engine_start_key) == 4, "keyless engine_start_key offset must be 4");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_keyless_driver, transmitter_no) == 6, "keyless transmitter_no offset must be 6");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_keyless_driver, key_flags) == 8, "keyless key_flags offset must be 8");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_keyless_driver, escl_display) == 10, "keyless escl_display offset must be 10");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_keyless_driver, _reserved) == 12, "keyless _reserved offset must be 12");
MZD_STATIC_ASSERT(sizeof(struct mzd_evt_body_lighting_wipers) == 24, "mzd_evt_body_lighting_wipers must be 24 bytes");
MZD_STATIC_ASSERT(MZD_ALIGNOF(struct mzd_evt_body_lighting_wipers) == 4, "mzd_evt_body_lighting_wipers align must be 4");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_body_lighting_wipers, doors_ajar_mask) == 4, "body doors_ajar_mask offset must be 4");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_body_lighting_wipers, headlight_mode) == 7, "body headlight_mode offset must be 7");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_body_lighting_wipers, oil_pressure_warn) == 14, "body oil_pressure_warn offset must be 14");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_body_lighting_wipers, _reserved) == 16, "body _reserved offset must be 16");
MZD_STATIC_ASSERT(sizeof(struct mzd_evt_safety_adas) == 32, "mzd_evt_safety_adas must be 32 bytes");
MZD_STATIC_ASSERT(MZD_ALIGNOF(struct mzd_evt_safety_adas) == 4, "mzd_evt_safety_adas align must be 4");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_safety_adas, occupant_flags) == 4, "safety occupant_flags offset must be 4");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_safety_adas, bsm_warn_left) == 8, "safety bsm_warn_left offset must be 8");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_safety_adas, tpms_lamp) == 13, "safety tpms_lamp offset must be 13");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_safety_adas, dsc_active_flags) == 16, "safety dsc_active_flags offset must be 16");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_safety_adas, adas_lamps_acc_ldw_hbc) == 20, "safety adas_lamps offset must be 20");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_safety_adas, adas_fault_flags) == 23, "safety adas_fault_flags offset must be 23");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_safety_adas, _reserved) == 24, "safety _reserved offset must be 24");
MZD_STATIC_ASSERT(sizeof(struct mzd_evt_parking_sensors) == 16, "mzd_evt_parking_sensors must be 16 bytes");
MZD_STATIC_ASSERT(MZD_ALIGNOF(struct mzd_evt_parking_sensors) == 1, "mzd_evt_parking_sensors align must be 1");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_parking_sensors, valid_mask) == 0, "parking valid_mask offset must be 0");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_parking_sensors, status_flags) == 1, "parking status_flags offset must be 1");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_parking_sensors, zones) == 3, "parking zones offset must be 3");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_parking_sensors, camera_view_status) == 9, "parking camera_view_status offset must be 9");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_parking_sensors, view_system_status) == 10, "parking view_system_status offset must be 10");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_parking_sensors, _reserved) == 11, "parking _reserved offset must be 11");
MZD_STATIC_ASSERT(sizeof(struct mzd_evt_vehicle_dynamics) == 24, "mzd_evt_vehicle_dynamics must be 24 bytes");
MZD_STATIC_ASSERT(MZD_ALIGNOF(struct mzd_evt_vehicle_dynamics) == 4, "mzd_evt_vehicle_dynamics align must be 4");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_vehicle_dynamics, yaw_rate_sum_raw) == 4, "dynamics yaw_rate_sum_raw offset must be 4");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_vehicle_dynamics, lat_accel_raw) == 10, "dynamics lat_accel_raw offset must be 10");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_vehicle_dynamics, yaw_rate_deg_s_x10) == 12, "dynamics yaw_rate_deg_s_x10 offset must be 12");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_vehicle_dynamics, brake_pressure_kpa) == 18, "dynamics brake_pressure_kpa offset must be 18");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_vehicle_dynamics, yaw_sample_count) == 20, "dynamics yaw_sample_count offset must be 20");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_vehicle_dynamics, lat_accel_qf) == 23, "dynamics lat_accel_qf offset must be 23");
MZD_STATIC_ASSERT(sizeof(struct mzd_evt_energy_economy) == 48, "mzd_evt_energy_economy must be 48 bytes");
MZD_STATIC_ASSERT(MZD_ALIGNOF(struct mzd_evt_energy_economy) == 4, "mzd_evt_energy_economy align must be 4");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_energy_economy, odo_pulse_total) == 4, "eem odo_pulse_total offset must be 4");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_energy_economy, fuel_pulse_total) == 8, "eem fuel_pulse_total offset must be 8");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_energy_economy, cluster_avg_fuel_raw) == 12, "eem cluster_avg_fuel_raw offset must be 12");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_energy_economy, istop_flags) == 22, "eem istop_flags offset must be 22");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_energy_economy, regen_bar_lvl) == 24, "eem regen_bar_lvl offset must be 24");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_energy_economy, trip_reset_sync_mode) == 39, "eem trip_reset_sync_mode offset must be 39");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_energy_economy, dcdc_flags) == 40, "eem dcdc_flags offset must be 40");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_energy_economy, dcdc_out_u_rq) == 41, "eem dcdc_out_u_rq offset must be 41");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_energy_economy, dcdc_soc_chrg_over_u_rq) == 42, "eem dcdc_soc_chrg_over_u_rq offset must be 42");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_energy_economy, regen_ctl_stat) == 43, "eem regen_ctl_stat offset must be 43");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_energy_economy, battery_soc_pct_x10) == 44, "eem battery_soc_pct_x10 offset must be 44");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_energy_economy, _reserved) == 46, "eem _reserved offset must be 46");
MZD_STATIC_ASSERT(sizeof(struct mzd_evt_hud_status) == 12, "mzd_evt_hud_status must be 12 bytes");
MZD_STATIC_ASSERT(MZD_ALIGNOF(struct mzd_evt_hud_status) == 4, "mzd_evt_hud_status align must be 4");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_hud_status, equipped) == 4, "hud equipped offset must be 4");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_hud_status, active) == 5, "hud active offset must be 5");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_hud_status, hud_type) == 6, "hud hud_type offset must be 6");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_hud_status, owner) == 7, "hud owner offset must be 7");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_hud_status, tsr_status) == 8, "hud tsr_status offset must be 8");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_hud_status, tsr_mode) == 9, "hud tsr_mode offset must be 9");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_hud_status, _reserved) == 10, "hud _reserved offset must be 10");
MZD_STATIC_ASSERT(sizeof(struct mzd_evt_maintenance) == 24, "mzd_evt_maintenance must be 24 bytes");
MZD_STATIC_ASSERT(MZD_ALIGNOF(struct mzd_evt_maintenance) == 4, "mzd_evt_maintenance align must be 4");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_maintenance, oil_deterioration_pct) == 4, "maint oil_deterioration_pct offset must be 4");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_maintenance, ols_variant) == 12, "maint ols_variant offset must be 12");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_maintenance, _reserved) == 13, "maint _reserved offset must be 13");
MZD_STATIC_ASSERT(sizeof(struct mzd_evt_vehicle_warnings) == 24, "mzd_evt_vehicle_warnings must be 24 bytes");
MZD_STATIC_ASSERT(MZD_ALIGNOF(struct mzd_evt_vehicle_warnings) == 8, "mzd_evt_vehicle_warnings align must be 8");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_vehicle_warnings, warning_bits_lo) == 0, "warn warning_bits_lo offset must be 0");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_vehicle_warnings, valid_mask) == 8, "warn valid_mask offset must be 8");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_vehicle_warnings, tpms_state_raw) == 12, "warn tpms_state_raw offset must be 12");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_vehicle_warnings, coolant_warn_raw) == 13, "warn coolant_warn_raw offset must be 13");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_vehicle_warnings, epb_disp_raw) == 14, "warn epb_disp_raw offset must be 14");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_vehicle_warnings, _reserved) == 15, "warn _reserved offset must be 15");
MZD_STATIC_ASSERT(sizeof(struct mzd_evt_vehicle_clock) == 16, "mzd_evt_vehicle_clock must be 16 bytes");
MZD_STATIC_ASSERT(MZD_ALIGNOF(struct mzd_evt_vehicle_clock) == 8, "mzd_evt_vehicle_clock align must be 8");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_vehicle_clock, observed_mono_ms) == 0, "vc observed_mono_ms offset must be 0");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_vehicle_clock, global_real_time_ds) == 8, "vc global_real_time_ds offset must be 8");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_vehicle_clock, ig_on_timer_s) == 12, "vc ig_on_timer_s offset must be 12");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_vehicle_clock, flags) == 14, "vc flags offset must be 14");
MZD_STATIC_ASSERT(offsetof(struct mzd_evt_vehicle_clock, power_mode_raw) == 15, "vc power_mode_raw offset must be 15");
MZD_STATIC_ASSERT(sizeof(struct mzd_cmd_maintenance_action) == 8, "mzd_cmd_maintenance_action must be 8 bytes");
MZD_STATIC_ASSERT(MZD_ALIGNOF(struct mzd_cmd_maintenance_action) == 4, "mzd_cmd_maintenance_action align must be 4");
MZD_STATIC_ASSERT(offsetof(struct mzd_cmd_maintenance_action, distance_u32) == 4, "maint_action distance_u32 offset must be 4");
MZD_STATIC_ASSERT(sizeof(struct mzd_cmd_usb_update) == 1, "mzd_cmd_usb_update must be 1 byte");
MZD_STATIC_ASSERT(sizeof(struct mzd_cmd_set_volume) == 4, "mzd_cmd_set_volume must be 4 bytes");
MZD_STATIC_ASSERT(sizeof(struct mzd_cmd_screen_off_timeout) == 4, "mzd_cmd_screen_off_timeout must be 4 bytes");
MZD_STATIC_ASSERT(sizeof(struct mzd_cmd_night_trim) == 4, "mzd_cmd_night_trim must be 4 bytes");
MZD_STATIC_ASSERT(sizeof(struct mzd_cmd_set_backlight_scale) == 4, "mzd_cmd_set_backlight_scale must be 4 bytes");
MZD_STATIC_ASSERT(offsetof(struct mzd_cmd_set_backlight_scale, scale_pct) == 0, "scale_pct offset must be 0");
MZD_STATIC_ASSERT(offsetof(struct mzd_cmd_set_backlight_scale, ramp_ms) == 2, "ramp_ms offset must be 2");
MZD_STATIC_ASSERT(sizeof(struct mzd_cmd_radio_coex) == 4, "mzd_cmd_radio_coex must be 4 bytes");
MZD_STATIC_ASSERT(sizeof(struct mzd_cmd_evict_wifi_sta) == 4, "mzd_cmd_evict_wifi_sta must be 4 bytes");
MZD_STATIC_ASSERT(sizeof(struct mzd_cmd_guest_ready) == 4, "mzd_cmd_guest_ready must be 4 bytes");
MZD_STATIC_ASSERT(sizeof(struct mzd_cmd_tune_radio) == 8, "mzd_cmd_tune_radio must be 8 bytes");
MZD_STATIC_ASSERT(sizeof(struct mzd_cmd_hud_nav) == 8, "mzd_cmd_hud_nav must be 8 bytes");
MZD_STATIC_ASSERT(sizeof(struct mzd_sim_inject_hdr) == 4, "mzd_sim_inject_hdr must be 4 bytes");
MZD_STATIC_ASSERT(sizeof(struct mzd_sim_inject_bt_ssp) == 8, "mzd_sim_inject_bt_ssp must be 8 bytes");
MZD_STATIC_ASSERT(offsetof(struct mzd_sim_inject_bt_ssp, clear) == 4, "sim_inject_bt_ssp clear offset must be 4");

MZD_STATIC_ASSERT(sizeof(struct mzd_cam_shm_hdr) == 64, "mzd_cam_shm_hdr must be 64 bytes");
MZD_STATIC_ASSERT(offsetof(struct mzd_cam_shm_hdr, provider_kind) == 24, "cam_shm provider_kind offset must be 24");
MZD_STATIC_ASSERT(offsetof(struct mzd_cam_shm_hdr, demand) == 28, "cam_shm demand offset must be 28");
MZD_STATIC_ASSERT(offsetof(struct mzd_cam_shm_hdr, camera_signal_state) == 36, "cam_shm signal_state offset must be 36");
MZD_STATIC_ASSERT(offsetof(struct mzd_cam_shm_hdr, active_slot) == 40, "cam_shm active_slot offset must be 40");
MZD_STATIC_ASSERT(offsetof(struct mzd_cam_shm_hdr, pixel_format) == 44, "cam_shm pixel_format offset must be 44");
MZD_STATIC_ASSERT(offsetof(struct mzd_cam_shm_hdr, slot_stride_bytes) == 48, "cam_shm slot_stride_bytes offset must be 48");

MZD_STATIC_ASSERT(sizeof(struct mzd_dmabuf_reg_v1) == 36, "mzd_dmabuf_reg_v1 must be 36 bytes");
MZD_STATIC_ASSERT(sizeof(struct mzd_dmabuf_reg_v2) == 40, "mzd_dmabuf_reg_v2 must be 40 bytes");
MZD_STATIC_ASSERT(sizeof(struct mzd_dmabuf_present) == 20, "mzd_dmabuf_present must be 20 bytes");
MZD_STATIC_ASSERT(sizeof(struct mzd_dmabuf_stop) == 4, "mzd_dmabuf_stop must be 4 bytes");
MZD_STATIC_ASSERT(sizeof(struct mzd_dmabuf_release) == 8, "mzd_dmabuf_release must be 8 bytes");

MZD_STATIC_ASSERT(sizeof(struct mzd_display_shm_hdr) == 64, "mzd_display_shm_hdr must be 64 bytes");
MZD_STATIC_ASSERT(MZD_ALIGNOF(struct mzd_display_shm_hdr) == 64, "mzd_display_shm_hdr must be 64-byte aligned");
MZD_STATIC_ASSERT(offsetof(struct mzd_display_shm_hdr, seq) == 8, "display_shm seq offset must be 8");
MZD_STATIC_ASSERT(offsetof(struct mzd_display_shm_hdr, width) == 16, "display_shm width offset must be 16");
MZD_STATIC_ASSERT(offsetof(struct mzd_display_shm_hdr, height) == 20, "display_shm height offset must be 20");
MZD_STATIC_ASSERT(offsetof(struct mzd_display_shm_hdr, stride_bytes) == 24, "display_shm stride_bytes offset must be 24");
MZD_STATIC_ASSERT(offsetof(struct mzd_display_shm_hdr, pixel_format) == 28, "display_shm pixel_format offset must be 28");
MZD_STATIC_ASSERT(offsetof(struct mzd_display_shm_hdr, active_slot) == 32, "display_shm active_slot offset must be 32");
MZD_STATIC_ASSERT(offsetof(struct mzd_display_shm_hdr, slot_stride_bytes) == 36, "display_shm slot_stride_bytes offset must be 36");
MZD_STATIC_ASSERT(offsetof(struct mzd_display_shm_hdr, _reserved) == 40, "display_shm _reserved offset must be 40");

/* ── 5b. Canonical ADD HUD Brightness & DisplayPowerMode Helpers ─────────── */

MZD_UNUSED static inline int32_t mzd_hud_brightness_pct_to_step(uint8_t percent) {
    uint32_t pct = (percent > 100u) ? 100u : (uint32_t)percent;
    return (int32_t)((pct * 40u + 50u) / 100u) - 20;
}

MZD_UNUSED static inline uint8_t mzd_hud_brightness_step_to_pct(int32_t step) {
    int32_t s = step;
    if (s < MZD_HUD_BRIGHTNESS_STEP_MIN) {
        s = MZD_HUD_BRIGHTNESS_STEP_MIN;
    } else if (s > MZD_HUD_BRIGHTNESS_STEP_MAX) {
        s = MZD_HUD_BRIGHTNESS_STEP_MAX;
    }
    return (uint8_t)(((s + 20) * 100 + 20) / 40);
}

MZD_UNUSED static inline uint8_t mzd_derive_display_power_mode(bool stealth_dark,
                                                               bool quiescing,
                                                               uint8_t power_phase) {
    if (quiescing ||
        power_phase == MZD_POWER_PHASE_POWER_HOLD ||
        power_phase == MZD_POWER_PHASE_QUIESCING ||
        power_phase == MZD_POWER_PHASE_POWERING_DOWN) {
        return (uint8_t)MZD_DISPLAY_POWER_QUIESCING;
    }
    if (stealth_dark || power_phase == MZD_POWER_PHASE_PREWAKE) {
        return (uint8_t)MZD_DISPLAY_POWER_STEALTH_DARK;
    }
    return (uint8_t)MZD_DISPLAY_POWER_AWAKE;
}

MZD_UNUSED static inline uint8_t mzd_state_shm_display_power_mode(const struct mzd_state_shm *s) {
    if ((s->flags & MZD_FLAG_HAS_DISPLAY_POWER_MODE) != 0u &&
        s->display_power_mode <= (uint8_t)MZD_DISPLAY_POWER_QUIESCING) {
        return s->display_power_mode;
    }
    return mzd_derive_display_power_mode((s->flags & MZD_FLAG_STEALTH_DARK) != 0u,
                                         (s->flags & MZD_FLAG_QUIESCING) != 0u,
                                         s->power_phase);
}

MZD_UNUSED static inline uint8_t mzd_evt_power_display_power_mode(const struct mzd_evt_power *e) {
    if ((e->flags & MZD_POWER_FLAG_HAS_DISPLAY_MODE) != 0u &&
        e->display_power_mode <= (uint8_t)MZD_DISPLAY_POWER_QUIESCING) {
        return e->display_power_mode;
    }
    return mzd_derive_display_power_mode((e->flags & (1u << 2)) != 0u,
                                         (e->flags & (1u << 3)) != 0u,
                                         e->power_phase);
}

MZD_UNUSED static inline bool mzd_state_shm_audio_output_ready(const struct mzd_state_shm *s) {
    if ((s->flags & MZD_FLAG_HAS_AUDIO_OUTPUT_READY) != 0u) {
        return (s->flags & MZD_FLAG_AUDIO_OUTPUT_READY) != 0u;
    }
    return mzd_state_shm_display_power_mode(s) == (uint8_t)MZD_DISPLAY_POWER_AWAKE;
}

MZD_UNUSED static inline bool mzd_evt_audio_output_ready(const struct mzd_evt_audio *e,
                                                         bool display_awake) {
    if ((e->flags & MZD_AUDIO_FLAG_HAS_OUTPUT_READY) != 0u) {
        return (e->flags & MZD_AUDIO_FLAG_OUTPUT_READY) != 0u;
    }
    return display_awake;
}

/* ── 6. Inline Lock-Free Seqlock Reader (C11, < 50 ns) ───────────────────── */

#if defined(__STDC_VERSION__) && __STDC_VERSION__ >= 201112L && !defined(__STDC_NO_ATOMICS__)
#include <stdatomic.h>

MZD_UNUSED static inline bool mzd_state_shm_read(const struct mzd_state_shm *shm,
                                                 struct mzd_state_shm *out) {
    const _Atomic uint32_t *words = (const _Atomic uint32_t *)(const void *)shm;
    uint32_t dst[16];
    for (unsigned attempt = 0; attempt < 64u; ++attempt) {
        uint32_t s1 = atomic_load_explicit(&words[2], memory_order_acquire);
        if (s1 & 1u) {
            continue;
        }
        for (size_t i = 0; i < 16u; ++i) {
            dst[i] = atomic_load_explicit(&words[i], memory_order_relaxed);
        }
        atomic_thread_fence(memory_order_acquire);
        uint32_t s2 = atomic_load_explicit(&words[2], memory_order_relaxed);
        if (s1 == s2) {
            uint8_t *raw_out = (uint8_t *)(void *)out;
            const uint8_t *raw_src = (const uint8_t *)(const void *)dst;
            for (size_t b = 0; b < sizeof(*out); ++b) {
                raw_out[b] = raw_src[b];
            }
            return (out->magic[0] == 'M' && out->magic[1] == 'Z' &&
                    out->magic[2] == 'D' && out->magic[3] == 'S' &&
                    out->version == MZD_STATE_VERSION &&
                    out->size_bytes == MZD_STATE_SIZE_BYTES);
        }
    }
    return false;
}

/* Simulator-only ($MZD_SIM_DISPLAY_SHM) ping-pong back-buffer pointer & atomic flip helpers. */
MZD_UNUSED static inline uint32_t mzd_display_shm_back_slot(const struct mzd_display_shm_hdr *hdr) {
    const _Atomic uint32_t *words = (const _Atomic uint32_t *)(const void *)hdr;
    return (atomic_load_explicit(&words[8], memory_order_acquire) & 1u) ^ 1u;
}

MZD_UNUSED static inline void *mzd_display_shm_slot_ptr(struct mzd_display_shm_hdr *hdr,
                                                        uint32_t slot) {
    uint8_t *base = (uint8_t *)(void *)hdr;
    size_t off = (size_t)MZD_DISPLAY_SHM_SLOT0_OFFSET
               + (size_t)(slot & 1u) * (size_t)MZD_DISPLAY_SHM_SLOT_STRIDE_BYTES;
    return (void *)(base + off);
}

MZD_UNUSED static inline uint32_t mzd_display_shm_present(struct mzd_display_shm_hdr *hdr,
                                                          uint32_t next_slot,
                                                          uint32_t pixel_format) {
    _Atomic uint32_t *words = (_Atomic uint32_t *)(void *)hdr;
    uint32_t cur = atomic_load_explicit(&words[2], memory_order_relaxed);
    uint32_t odd = (cur + 1u) | 1u;
    uint32_t even = odd + 1u;
    if (even == 0u) {
        even = 2u;
    }
    atomic_thread_fence(memory_order_release);
    atomic_store_explicit(&words[2], odd, memory_order_relaxed);
    atomic_thread_fence(memory_order_release);
    atomic_store_explicit(&words[7], pixel_format, memory_order_relaxed);
    atomic_store_explicit(&words[8], next_slot & 1u, memory_order_relaxed);
    atomic_store_explicit(&words[2], even, memory_order_release);
    return even;
}
#endif

#ifdef __cplusplus
}
#endif

#endif /* MZD_KIT_PROTOCOL_V1_H */
