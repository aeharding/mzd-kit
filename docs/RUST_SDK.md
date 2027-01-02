# `mzd-kit` Rust SDK API Reference (`RUST_SDK.md`)

**License:** `GPL-3.0-or-later` · **Wire Contract:** [`docs/PROTOCOL_V1.md`](PROTOCOL_V1.md) · **Onboarding:** [`docs/BUILD_AN_OS.md`](BUILD_AN_OS.md)

Every API signature below the cookbook is **mechanically extracted from Rust source by `cargo xtask docs`** and drift-checked in CI (`cargo xtask docs --check`): zero manual transcription, zero guesswork.

---

## 1. Compact Cookbook

### 1.1 C `sdk/include/mzd.h` → Rust Naming Convention

- `MZD_OP_EVT_*` / `MZD_OP_CMD_*` → `HalEvent::*` / `HalCommand::*` (inside `HalFrame::Event` / `HalFrame::Command`)
- `MZD_FLAG_*` → `MzdFlags::*` (plus typed helpers on `MzdStateShm`: `is_reverse()`, `is_drm_failover()`, `is_night_mode()`, `is_muted()`, `is_bose_amp()`, `is_acc_on()`, `is_guest_ready()`, etc.)
- `MZD_EEM_VALID_*`, `MZD_DCDC_FLAG_*`, `MZD_ISTOP_FLAG_*`, `MZD_MAINT_VALID_*`, `MZD_MAINT_ACTION_*`, `MZD_PT_VALID_*`, `MZD_GNSS_VALID_*`, `MZD_VEH_CAP_*`, `MZD_KEYLESS_*`, `MZD_KEY_FLAG_*`, `MZD_BODY_VALID_*`, `MZD_DOOR_AJAR_*`, `MZD_SAFETY_VALID_*`, `MZD_PARKING_*`, `MZD_DYNAMICS_*`, `MZD_HUD_*`, `MZD_WARN_*`, `MZD_VEHICLE_CLOCK_*`, `MZD_GUEST_CAP_*` → identical names without the `MZD_` prefix, re-exported at the `mzd_protocol` crate root.
- `MZD_VEH_SETTING_*` → `VehicleSettingKey::*` (use `discrete_values()` & `step_value()` so rotary/button stepping always stays within Mazda's valid LUT/bounds).
- **Important maintenance semantics:** `MaintenanceEvent::oil_deterioration_pct` reports **oil life remaining** (`100` = fresh oil after reset, `0` = oil change due, `0xFF` = SNA). Always prefer `oil_life_pct()`, `is_oil_warning_active()`, and `is_wrench_active()`.
- Both `HalClient` and `InputClient` implement `std::os::unix::io::AsRawFd` and `.set_nonblocking(bool)` for unified `poll(2)` / `epoll(7)` event loops alongside `GlDisplay::drm_fd()`.

### 1.2 Anchoring `TimePolicyTracker` to `state.shm.mono_ms`

Never pass `std::time::Instant` deltas directly into `TimePolicyTracker::select_best(now_mono_ms)`; `EvtTimeObservation::observed_mono_ms` uses Layer 1's `CLOCK_MONOTONIC` milliseconds (identical to `MzdStateShm::mono_ms` on both real hardware and `mzd-vm`!):

```rust
use mzd_protocol::time_helper::{GlobalRealTimeAnchor, TimePolicyTracker};
use mzd_protocol::{HalEvent, MzdStateShm};

let mut clock = TimePolicyTracker::default();
let mut saved_anchor: Option<GlobalRealTimeAnchor> = None; // persisted in $MZD_GUEST_DIR
// On HalEvent::TimeObservation(obs):
clock.update(obs);
// On HalEvent::VehicleClock(ev) (opt-in GUEST_CAP_EXTENDED_TELEMETRY):
if let Some(anchor) = saved_anchor {
    if let Some(obs) = anchor.reconstruct_time_observation(&ev, 500) {
        clock.update(obs); // feeds TimeSource::VehicleBus offline across cold boots
    }
}
// When rendering / syncing Linux CLOCK_REALTIME:
if let Some(best) = clock.select_best(snap.mono_ms) {
    let local_ms = best.projected_utc_ms
        + i64::from(best.utc_offset_min.unwrap_or(0)) * 60_000;
    let _ = local_ms;
}
```

### 1.3 Cooperative FMVSS 111 Reverse / BootPrompt DRM Handover (10 Lines)

Use `mzd_display::CooperativeDrmYield::for_startup(&snap, &display)` with either `Display` or `GlDisplay` (both implement `DrmMasterControl` and truthfully probe kernel DRM master on open; automatically handling cold-boot Reverse, startup `BootPrompt`/`CrashLoopBanner`, and mid-run yields!):

```rust
use mzd_display::{CooperativeDrmYield, DrmMasterControl};
use mzd_protocol::{HalClient, HalEvent, HalFrame, MzdStateShm};

let mut drm_yield = CooperativeDrmYield::for_startup(&snap, &display);
let mut cmd_id = 1u32;

while let Some(frame) = hal.try_recv()? {
    match frame {
        HalFrame::Event(HalEvent::YieldDrmMaster { .. }) => {
            drm_yield.on_yield_requested(&mut display, &hal, cmd_id)?;
            cmd_id = cmd_id.wrapping_add(1).max(1);
        }
        HalFrame::Ack { id, ack } => {
            let _reclaimed = drm_yield.on_ack(id, &ack, &mut display)?;
        }
        _ => {}
    }
}
if drm_yield.poll_reclaim(&snap, &mut display, &hal, cmd_id)? {
    cmd_id = cmd_id.wrapping_add(1).max(1);
}
if !drm_yield.is_yielded() {
    // Safe to render and present (`present_xrgb8888` / `begin_flip` / `swap_buffers`)
}
```

### 1.4 Cross-Platform GLSL (`macOS CGL` vs `GC2000 GLES 2.0`) & Zero-Copy DMABUF

Inside `mzd-vm` on macOS, `GlDisplay::open()` creates an offscreen **OpenGL 2.1 CGL** context (`display.is_gles() == false`, offscreen FBO via `display.default_framebuffer()`). On real Mazda i.MX6Q Vivante GC2000 (and Linux surfaceless EGL), `display.is_gles() == true` (**OpenGL ES 2.0 / GLSL ES 1.00**):

- Guard `precision` qualifiers with `#ifdef GL_ES` so the **same** shader compiles on macOS CGL, passes `mzd-check glsl`, and runs at 60 fps on GC2000:
  ```glsl
  #ifdef GL_ES
  precision mediump float;
  #endif
  varying vec2 vUv;
  void main() { gl_FragColor = vec4(vUv, 0.25, 1.0); }
  ```
- Gate zero-copy `mzd-dmabuf-egl` EGL/DMABUF video binding under `#[cfg(target_os = "linux")]` (use `display.egl_display()` -> `EglDmabufImporter::for_display(egl_dpy)` -> `DmabufTextureStream::new_disconnected(resolve_video_sock_path(), importer, tex_id)` so your OS starts cleanly even before `mzd-vpu` binds `/run/mzd/video.sock`!).
- **DMABUF orientation & macroblock crop:** CODA960/IPU2 DMABUF frames are top-down (`v = 0` at top). For standard bottom-up OpenGL quads (`aUv.y = 1` at screen top), pass `frame.uv_crop_bottom_up()` as `uUvCrop` with `uFlipY = 0.0` (instead of `uFlipY = 1.0`, which shifts macroblock-padded NV12 crops onto padding rows!).
- **Strict GL drop order:** Always drop `DmabufTextureStream` / `EglDmabufImporter` (and delete GL programs/textures) **strictly before** dropping `GlDisplay` so `eglDestroyImageKHR` runs while the `EGLDisplay` is still alive. See [`sdk/templates/hello-gles2/src/renderer.rs`](../sdk/templates/hello-gles2/src/renderer.rs) for a complete, runnable starter.

---

## 2. `mzd-protocol` API Reference

<!-- generated:rust-sdk-mzd-protocol:start -->
> Extracted directly from `sdk/crates/mzd-protocol/src/` by `cargo xtask docs`. All primary types and constants are re-exported at the `mzd_protocol` crate root unless nested under a submodule.

### `mzd_protocol (crate root)` (`sdk/crates/mzd-protocol/src/lib.rs`)

```rust
/// Protocol major version (`v1`).
pub const PROTOCOL_VERSION: u16 = 1;
/// Default runtime directory owned by Layer 1 (`mzd-kit`).
pub const DEFAULT_RUN_DIR: &str = "/run/mzd";
/// Environment variable overriding [`DEFAULT_RUN_DIR`] (used by `mzd-vm`).
pub const ENV_RUN_DIR: &str = "MZD_RUN_DIR";
/// Environment variable specifying the discovered `imx-drm` KMS node.
pub const ENV_DRM_DEVICE: &str = "MZD_DRM_DEVICE";
/// Environment variable specifying the active Guest identifier.
pub const ENV_GUEST_ID: &str = "MZD_GUEST_ID";
/// Environment variable specifying the Guest's crash-safe persistent directory.
pub const ENV_GUEST_DIR: &str = "MZD_GUEST_DIR";
/// Simulator-only display framebuffer SHM path exported exclusively by `mzd-vm`
pub const ENV_SIM_DISPLAY_SHM: &str = "MZD_SIM_DISPLAY_SHM";
pub const STATE_SHM_FILE: &str = "state.shm";
pub const CAM_SHM_FILE: &str = "camera.shm";
pub const DISPLAY_SHM_FILE: &str = "display.shm";
pub const INPUT_SOCK_FILE: &str = "input.sock";
pub const HAL_SOCK_FILE: &str = "hal.sock";
pub const CAMERA_SOCK_FILE: &str = "camera.sock";
pub const VIDEO_SOCK_FILE: &str = "video.sock";
pub const VPU_STREAM_SOCK_FILE: &str = "vpu-stream.sock";
pub const HEALTHY_FILE: &str = "healthy";
/// Hard upper bound on a single `hal.sock` frame payload (`16 KiB`).
pub const MAX_HAL_PAYLOAD_BYTES: usize = 16 * 1024;
/// Hard upper bound on a single H.264 Annex-B frame on `vpu-stream.sock` (`4 MiB`).
pub const MAX_VPU_FRAME_BYTES: usize = 4 * 1024 * 1024;
/// Lower & upper bounds of plausible 12 V automotive rail readings (`5.0 V ..= 20.0 V`).
pub const MIN_PLAUSIBLE_BATTERY_MV: u16 = 5_000;
pub const MAX_PLAUSIBLE_BATTERY_MV: u16 = 20_000;
/// Battery protection thresholds & freshness TTL (mV / ms).
pub const MIN_SAFE_BATTERY_MV: u16 = 11_000;
pub const CRITICAL_BATTERY_MV: u16 = 11_500;
pub const LOW_BATTERY_CUTOFF_MV: u16 = 11_900;
pub const LOW_BATTERY_HYSTERESIS_MV: u16 = 150;
pub const UNCALIBRATED_POWER_HOLD_MS: u32 = 45_000;
pub const BATTERY_FRESH_TTL_MS: u32 = 15_000;
/// Hardware timing ceilings encapsulated by `mzd-kit` (milliseconds).
pub const ACC_OFF_POWER_CUT_MS: u32 = 410;
pub const GUEST_QUIESCE_BUDGET_MS: u32 = 250;
pub const MAX_POWER_HOLD_MS: u32 = 50_000;
pub const VIP_POWER_CUT_CEILING_MS: u32 = 53_000;
pub const WDI_PERIOD_MS: u32 = 400;
pub const NAV_SILENCE_HOLD_MS: u32 = 180;
/// Retired legacy constant (`Back + Nav` 5 s hold replaced by `Hold Back while booting`); kept in v1 ABI.
pub const ESCAPE_HATCH_HOLD_MS: u32 = 5_000;
/// Reverse / DRM master handover & recovery budgets (milliseconds).
pub const DRM_YIELD_TIMEOUT_MS: u32 = 150;
/// Non-lethal cooperative DRM yield budget for Layer-1 hosted USB OS prompt (milliseconds).
pub const BOOT_PROMPT_YIELD_TIMEOUT_MS: u32 = 500;
/// Consecutive crashes before `CmdGuestReady` that arm the Layer-1 recovery banner.
pub const CRASH_LOOP_BANNER_THRESHOLD: u8 = 3;
/// Canonical Layer-1 audio stream ceilings and latch timing.
pub const AMP_MAX_VOLUME_BOSE: u8 = 63;
pub const AMP_MAX_VOLUME_STANDARD: u8 = 63;
pub const PROMPT_MIN_VOLUME: u8 = 4;
pub const STICKY_LATCH_MS: u32 = 2_500;
/// Canonical Mazda Stock `74.00.324A` 11-step brightness/night-trim range (`-5..=+5`).
pub const BRIGHTNESS_STEP_MIN: i8 = -5;
pub const BRIGHTNESS_STEP_MAX: i8 = 5;
/// Canonical regional FM/AM radio frequency grids (kHz).
pub const FM_NA_MIN_KHZ: u32 = 87_700;
pub const FM_NA_MAX_KHZ: u32 = 107_900;
pub const FM_NA_STEP_KHZ: u32 = 200;
pub const AM_NA_MIN_KHZ: u32 = 530;
pub const AM_NA_MAX_KHZ: u32 = 1_710;
pub const AM_NA_STEP_KHZ: u32 = 10;
pub const FM_EU_MIN_KHZ: u32 = 87_500;
pub const FM_EU_MAX_KHZ: u32 = 108_000;
pub const FM_EU_STEP_KHZ: u32 = 100;
pub const AM_EU_MIN_KHZ: u32 = 531;
pub const AM_EU_MAX_KHZ: u32 = 1_602;
pub const AM_EU_STEP_KHZ: u32 = 9;
pub const FM_JP_MIN_KHZ: u32 = 76_000;
pub const FM_JP_MAX_KHZ: u32 = 95_000;
pub const FM_JP_STEP_KHZ: u32 = 100;
pub const AM_JP_MIN_KHZ: u32 = 522;
pub const AM_JP_MAX_KHZ: u32 = 1_629;
pub const AM_JP_STEP_KHZ: u32 = 9;
```

#### Free Functions

```rust
/// Convert a signed Stock `-5..=+5` display trim step to a normalized `0..=100` percentage
pub const fn brightness_step_to_percent(step: i8) -> u8;
/// Resolve the active `/run/mzd` runtime directory (`$MZD_RUN_DIR` or `/run/mzd`).
pub fn runtime_dir() -> PathBuf;
pub fn endpoint_path(base: &Path, name: &str) -> PathBuf;
pub fn default_state_shm_path() -> PathBuf;
pub fn default_camera_shm_path() -> PathBuf;
pub fn default_input_sock_path() -> PathBuf;
pub fn default_hal_sock_path() -> PathBuf;
pub fn default_camera_sock_path() -> PathBuf;
pub fn default_video_sock_path() -> PathBuf;
pub fn default_vpu_stream_sock_path() -> PathBuf;
```


### `mzd_protocol::shm` (`sdk/crates/mzd-protocol/src/shm/`)

```rust
pub const MZD_STATE_MAGIC: [u8; 4] = *b"MZDS";
pub const MZD_STATE_VERSION: u16 = 1;
pub const MZD_STATE_SIZE: u16 = 64;
/// Safe owned snapshot read atomically from `/run/mzd/state.shm`.
pub type StateSnapshot = MzdStateShm;
```

#### `MzdFlags` (struct)

```rust
/// Bitmask constants for [`StateSnapshot::flags`].
pub struct MzdFlags;

impl MzdFlags {
    pub const REVERSE_GPIO: u32 = 1 << 0;
    pub const REVERSE_VIP: u32 = 1 << 1;
    pub const REVERSE_ACTIVE: u32 = 1 << 2;
    pub const ACC_ON: u32 = 1 << 3;
    pub const STEALTH_DARK: u32 = 1 << 4;
    pub const NIGHT_MODE: u32 = 1 << 5;
    pub const SCREEN_OFF: u32 = 1 << 6;
    pub const MUTED: u32 = 1 << 7;
    pub const BOSE_AMP: u32 = 1 << 8;
    pub const DRM_FAILOVER: u32 = 1 << 9;
    pub const PREWAKE_ACTIVE: u32 = 1 << 10;
    pub const QUIESCING: u32 = 1 << 11;
    pub const HAL_READY: u32 = 1 << 12;
    pub const PARKING_BRAKE: u32 = 1 << 13;
    pub const DUCKED: u32 = 1 << 14;
    pub const CAMERA_LOCKED: u32 = 1 << 15;
    /// Active Guest sent `CmdGuestReady` and `/run/mzd/healthy` is armed.
    pub const GUEST_READY: u32 = 1 << 16;
    /// Bluetooth pairing window is active (radio coex forced to `bt_coex_state=1`).
    pub const BT_PAIRING_ACTIVE: u32 = 1 << 17;
    /// Crash-loop recovery banner is displayed via `mzdd` DRM failover.
    pub const CRASH_RECOVERY: u32 = 1 << 18;
    /// Layer 1 is currently asserting hardware `POWER_HOLD` (`0x0043`).
    pub const POWER_HOLD_ACTIVE: u32 = 1 << 19;
    /// `battery_mv` was observed within `BATTERY_FRESH_TTL_MS` (valid & fresh).
    pub const BATTERY_FRESH: u32 = 1 << 20;
    /// Booted in Live-USB `Try` mode (`mzd_boot.live_usb=1` in `/proc/cmdline`).
    pub const LIVE_USB: u32 = 1 << 21;
    /// `display_power_mode` (byte `40`) carries an authoritative Layer-1 [`crate::DisplayPowerMode`].
    pub const HAS_DISPLAY_POWER_MODE: u32 = 1 << 22;
    /// `AUDIO_OUTPUT_READY` (bit `24`) carries an authoritative Layer-1 external TAU/speaker readiness signal.
    pub const HAS_AUDIO_OUTPUT_READY: u32 = 1 << 23;
    /// External vehicle audio output (TAU/speakers) is online and ready for playback
    pub const AUDIO_OUTPUT_READY: u32 = 1 << 24;
}
```

#### `MzdStateShm` (struct)

```rust
/// Exact 64-byte shared-memory C-ABI layout (`struct mzd_state_shm`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MzdStateShm {
    pub magic: [u8; 4],
    pub version: u16,
    pub size_bytes: u16,
    pub seq: u32,
    pub flags: u32,
    pub mono_ms: u64,
    pub battery_mv: u16,
    pub speed_kph_x10: u16,
    pub steering_deg_x10: i16,
    pub backlight_pct: u8,
    pub scrim_alpha: u8,
    pub volume: u8,
    pub max_volume: u8,
    pub active_stream: u8,
    pub gear: u8,
    pub ignition: u8,
    pub camera_sig_state: u8,
    pub boot_phase: u8,
    pub power_phase: u8,
    pub display_power_mode: u8,
    pub _reserved: [u8; 23],
}
// impl Default for MzdStateShm

impl MzdStateShm {
    pub fn is_valid_header(&self) -> bool;
    pub fn has_flag(&self, bit: u32) -> bool;
    pub fn is_reverse(&self) -> bool;
    pub fn is_drm_failover(&self) -> bool;
    pub fn is_hal_ready(&self) -> bool;
    pub fn is_acc_on(&self) -> bool;
    pub fn is_night_mode(&self) -> bool;
    pub fn is_muted(&self) -> bool;
    pub fn is_bose_amp(&self) -> bool;
    pub fn is_guest_ready(&self) -> bool;
    pub fn is_bt_pairing_active(&self) -> bool;
    pub fn is_crash_recovery(&self) -> bool;
    pub fn is_power_hold_active(&self) -> bool;
    pub fn is_battery_fresh(&self) -> bool;
    pub fn is_live_usb(&self) -> bool;
    /// Authoritative normalized Layer-1 [`crate::DisplayPowerMode`], automatically falling back to
    pub fn display_power_mode(&self) -> crate::DisplayPowerMode;
    pub fn is_display_awake(&self) -> bool;
    /// Returns `true` when external vehicle audio output (TAU / speakers) is online and ready.
    pub fn is_audio_output_ready(&self) -> bool;
    pub fn speed_kph(&self) -> f32;
    pub fn steering_deg(&self) -> f32;
    pub fn battery_mv_opt(&self) -> Option<u16>;
    /// Encode this snapshot into 16 native-endian `u32` words for UB-free atomic transport.
    pub fn to_words(&self) -> [u32; 16];
    /// Decode 16 native-endian `u32` words copied from shared memory with zero stack copies.
    pub fn from_words(words: &[u32; 16]) -> Self;
}
```

#### `StateShmReader` (struct)

```rust
/// Lock-free read-only seqlock reader for `/run/mzd/state.shm` (`< 50 ns` per read).
pub struct StateShmReader {
    /* private fields */
}

impl StateShmReader {
    /// Open `$MZD_RUN_DIR/state.shm` (default `/run/mzd/state.shm`) read-only.
    pub fn open_default() -> io::Result<Self>;
    /// Open a specific `state.shm` path read-only (`O_NOFOLLOW`) and map the 64-byte seqlock page.
    pub fn open(path: &Path) -> io::Result<Self>;
    /// Read a consistent 64-byte snapshot with zero syscalls in the uncontended fast path
    pub fn try_read(&self) -> Option<StateSnapshot>;
    /// Read a consistent snapshot, falling back to `MzdStateShm::default()` if uninitialized
    pub fn read(&self) -> StateSnapshot;
}
```

#### `StateShmWriter` (struct)

```rust
/// Single-writer seqlock publisher used by `mzdd` and `mzd-vm`.
pub struct StateShmWriter {
    /* private fields */
}

impl StateShmWriter {
    /// Create or reuse `path` (64 bytes, `O_NOFOLLOW`, `0640`, never `O_TRUNC`), initialize the
    pub fn create(path: &Path, initial: &StateSnapshot) -> io::Result<Self>;
    /// Atomically publish a new 64-byte snapshot via the seqlock protocol.
    pub fn publish(&mut self, state: &StateSnapshot);
}
```


### `mzd_protocol::input` (`sdk/crates/mzd-protocol/src/input/`)

```rust
pub const INPUT_FLAG_SIM: u8 = 1 << 0;
pub const INPUT_FLAG_REPEAT: u8 = 1 << 1;
/// Factual observation bit: Layer 1 woke a dimmed/off display on this input event.
pub const INPUT_FLAG_WAKE_CONSUMED: u8 = 1 << 2;
pub const INPUT_FLAG_REVERSE_ACTIVE: u8 = 1 << 3;
pub const INPUT_FLAG_STEALTH_DARK: u8 = 1 << 4;
```

#### `InputKind` (enum)

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InputKind {
    Rotary = 1,
    Button = 2,
    Touch = 3,
}
// impl TryFrom<u8> for InputKind
```

#### `RotaryId` (enum)

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RotaryId {
    Commander = 0,
    /// Hardware volume knob (used internally by Layer-1 hardware adapters & `SimInject::Input`;
    Volume = 1,
}
// impl TryFrom<u8> for RotaryId
```

#### `CarKey` (enum)

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CarKey {
    Nav = 0,
    Home = 1,
    Music = 2,
    Back = 3,
    Favorites = 4,
    CommanderPush = 5,
    CommanderUp = 6,
    CommanderDown = 7,
    CommanderLeft = 8,
    CommanderRight = 9,
    /// Steering-wheel Vol+ (Layer-1 consumed into `state.shm` + `EvtVolumeUi`; internal / `SimInject` only, never emitted on `input.sock`).
    SwcVolUp = 10,
    /// Steering-wheel Vol- (Layer-1 consumed into `state.shm` + `EvtVolumeUi`; internal / `SimInject` only, never emitted on `input.sock`).
    SwcVolDown = 11,
    /// Steering-wheel / console volume-knob Mute (Layer-1 consumed into `state.shm` + `EvtVolumeUi`; internal / `SimInject` only, never emitted on `input.sock`).
    SwcMute = 12,
    SwcTrackNext = 13,
    SwcTrackPrev = 14,
    SwcVoice = 15,
    SwcCallAnswer = 16,
    SwcCallHangup = 17,
}
// impl TryFrom<u8> for CarKey
```

#### `InputPhase` (enum)

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InputPhase {
    Up = 0,
    Down = 1,
    Move = 2,
    Cancel = 3,
}
// impl TryFrom<u8> for InputPhase
```

#### `MzdInputEvent` (struct)

```rust
/// Exact 16-byte binary input event (`struct mzd_input_event` in `sdk/include/mzd.h`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MzdInputEvent {
    pub ts_ms: u32,
    pub kind: u8,
    pub code: u8,
    pub phase: u8,
    pub flags: u8,
    pub x: i16,
    pub y: i16,
    pub seq: u32,
}

impl MzdInputEvent {
    pub const WIRE_LEN: usize = 16;
    pub fn rotary(ts_ms: u32, id: RotaryId, delta: i16, seq: u32) -> Self;
    pub fn button(ts_ms: u32, key: CarKey, pressed: bool, seq: u32) -> Self;
    pub fn touch(ts_ms: u32, slot: u8, phase: InputPhase, x: i16, y: i16, seq: u32) -> Self;
    /// Returns `true` if this event represents a hardware volume/mute control (`RotaryId::Volume`,
    pub const fn is_l1_volume_control(&self) -> bool;
    pub fn to_le_bytes(self) -> [u8; 16];
    pub fn from_le_bytes(raw: &[u8; 16]) -> Self;
}
```

#### `InputServer` (struct)

```rust
/// Non-blocking Layer-1 input publisher (`mzdd` / `mzd-vm`) broadcasting 16-byte events.
pub struct InputServer {
    /* private fields */
}

impl InputServer {
    pub fn bind(path: &Path) -> io::Result<Self>;
    /// Accept any waiting client connections (bounded to 4 concurrent clients).
    pub fn accept_ready(&mut self) -> usize;
    /// Non-blocking broadcast of a 16-byte event to all connected clients (drops dead peers).
    pub fn broadcast(&mut self, ev: &MzdInputEvent);
    pub fn client_count(&self) -> usize;
}
```

#### `InputClient` (struct)

```rust
/// Zero-allocation non-blocking Guest reader for `/run/mzd/input.sock`.
pub struct InputClient {
    /* private fields */
}
// #[cfg(unix)] impl AsRawFd for InputClient

impl InputClient {
    pub fn connect_default() -> io::Result<Self>;
    pub fn connect(path: &Path) -> io::Result<Self>;
    pub fn raw_fd(&self) -> RawFd;
    /// Toggle `O_NONBLOCK` on the underlying `input.sock` file descriptor (symmetric with
    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()>;
    /// Non-blocking read of one 16-byte [`MzdInputEvent`].
    #[cfg(target_os = "linux")]
    pub fn try_recv(&mut self) -> io::Result<Option<MzdInputEvent>>;
    /// Non-blocking read of one 16-byte [`MzdInputEvent`].
    #[cfg(not(target_os = "linux"))]
    pub fn try_recv(&mut self) -> io::Result<Option<MzdInputEvent>>;
}
```


### `mzd_protocol::hal` (`sdk/crates/mzd-protocol/src/hal/`)

```rust
/// Magic + protocol version word: `'M' (0x4D) << 8 | 0x01`.
pub const MZD_HAL_MAGIC_VER: u16 = 0x4D01;
/// Fixed header size in bytes (`struct mzd_hal_hdr`).
pub const MZD_HAL_HDR_SIZE: usize = 16;
/// Guest capability flag (`CmdGuestReady::caps`): Guest explicitly opts in to owning Reverse
pub const GUEST_CAP_REVERSE_RENDER: u32 = 1 << 0;
/// Guest capability flag (`CmdGuestReady::caps`): Guest explicitly opts in to owning the USB OS
pub const GUEST_CAP_BOOT_UI: u32 = 1 << 1;
/// Guest capability flag (`CmdGuestReady::caps`): Guest explicitly opts in to receiving additive
pub const GUEST_CAP_EXTENDED_TELEMETRY: u32 = 1 << 2;
/// Guest capability flag (`CmdGuestReady::caps`): Guest opts in to authoritative Bluetooth pairing
pub const GUEST_CAP_BT_PAIRING_EVENTS: u32 = 1 << 3;
/// Opt in per connection to tuner ownership replay and transitions (EvtTunerState).
pub const GUEST_CAP_TUNER_STATE: u32 = 1 << 4;
/// Maximum transient backlight PWM ramp duration (`MZD_BACKLIGHT_SCALE_MAX_RAMP_MS` in `sdk/include/mzd.h`).
pub const BACKLIGHT_SCALE_MAX_RAMP_MS: u16 = 3_000;
/// Flag bits for [`HalEvent::Bluetooth`] (`MZD_BT_FLAG_*` in `sdk/include/mzd.h`).
pub const BT_FLAG_DISCOVERABLE: u8 = 1 << 0;
pub const BT_FLAG_PAIRABLE: u8 = 1 << 1;
/// Set once `bluetoothd` is online, initial `GetManagedObjects` bootstrap succeeded, and no fault is active.
pub const BT_FLAG_READY: u8 = 1 << 2;
/// Flag bits for [`TimeObservation`] (`MZD_TIME_FLAG_*` in `sdk/include/mzd.h`).
pub const TIME_FLAG_VALID: u8 = 1 << 0;
pub const TIME_FLAG_HAS_UTC_OFFSET: u8 = 1 << 1;
pub const TIME_FLAG_HAS_DST_OFFSET: u8 = 1 << 2;
pub const TIME_FLAG_HAS_UNCERTAINTY: u8 = 1 << 3;
/// Flag bits for [`UsbBundleInfo`] (`MZD_USB_BUNDLE_FLAG_*` in `sdk/include/mzd.h`).
pub const USB_BUNDLE_FLAG_PRESENT: u8 = 1 << 0;
pub const USB_BUNDLE_FLAG_CAN_INSTALL: u8 = 1 << 1;
pub const USB_BUNDLE_FLAG_HAS_INITRAMFS: u8 = 1 << 2;
/// Presence bitmask bits for [`PowertrainTelemetry`] (`MZD_PT_VALID_*` in `sdk/include/mzd.h`).
pub const PT_VALID_RPM: u32 = 1 << 0;
pub const PT_VALID_PCM_SPEED: u32 = 1 << 1;
pub const PT_VALID_ACCEL_PEDAL: u32 = 1 << 2;
pub const PT_VALID_COOLANT_TEMP: u32 = 1 << 3;
pub const PT_VALID_BARO_KPA: u32 = 1 << 4;
pub const PT_VALID_ODOMETER_KM: u32 = 1 << 5;
pub const PT_VALID_AMBIENT_TEMP: u32 = 1 << 6;
pub const PT_VALID_CAN_BATTERY_MV: u32 = 1 << 7;
pub const PT_VALID_FUEL_LEVEL: u32 = 1 << 8;
pub const PT_VALID_STEERING_TORQUE: u32 = 1 << 9;
pub const PT_VALID_EPAS_POWER: u32 = 1 << 10;
/// Presence bitmask bits for [`GnssFixObservation`] (`MZD_GNSS_VALID_*` in `sdk/include/mzd.h`).
pub const GNSS_VALID_POS: u32 = 1 << 0;
pub const GNSS_VALID_ALT: u32 = 1 << 1;
pub const GNSS_VALID_GEOID: u32 = 1 << 2;
pub const GNSS_VALID_SPEED: u32 = 1 << 3;
pub const GNSS_VALID_HEADING: u32 = 1 << 4;
pub const GNSS_VALID_HDOP: u32 = 1 << 5;
pub const GNSS_VALID_UTC: u32 = 1 << 6;
/// Maximum number of `MZD_TLV_NMEA_SENTENCE` (`0x0019`) TLVs attached to one `EvtGnssFix`.
pub const MAX_GNSS_NMEA_SENTENCES: usize = 4;
/// Maximum ASCII byte length of a single validated `MZD_TLV_NMEA_SENTENCE` (`0x0019`).
pub const MAX_GNSS_NMEA_SENTENCE_BYTES: usize = 120;
/// Presence bitmask bits for [`EnergyEconomyEvent`] (`MZD_EEM_VALID_*` in `sdk/include/mzd.h`).
pub const EEM_VALID_PULSES: u32 = 1 << 0;
pub const EEM_VALID_CLUSTER_AVG: u32 = 1 << 1;
pub const EEM_VALID_UNITS: u32 = 1 << 2;
pub const EEM_VALID_IELOOP_BARS: u32 = 1 << 3;
pub const EEM_VALID_IELOOP_TOTALS: u32 = 1 << 4;
pub const EEM_VALID_IELOOP_FLOW: u32 = 1 << 5;
pub const EEM_VALID_IELOOP_WARN: u32 = 1 << 6;
pub const EEM_VALID_ISTOP_STATE: u32 = 1 << 7;
pub const EEM_VALID_ISTOP_READINESS: u32 = 1 << 8;
pub const EEM_VALID_CYL_DEACT: u32 = 1 << 9;
pub const EEM_VALID_EQUIP_FLAGS: u32 = 1 << 10;
pub const EEM_VALID_OIL_DETERIOR: u32 = 1 << 11;
pub const EEM_VALID_DCDC: u32 = 1 << 12;
pub const EEM_VALID_REGEN_EQUIP: u32 = 1 << 13;
pub const EEM_VALID_FUEL_EQUIP: u32 = 1 << 14;
pub const EEM_VALID_BATT_SOC: u32 = 1 << 15;
/// Bitmask flags for [`EnergyEconomyEvent::dcdc_flags`] (`MZD_DCDC_FLAG_*` in `sdk/include/mzd.h`,
pub const DCDC_FLAG_FORCED_TERM: u8 = 1 << 0;
pub const DCDC_FLAG_CTL_START: u8 = 1 << 1;
pub const DCDC_FLAG_DIR_CNNCT_RLY: u8 = 1 << 2;
pub const DCDC_FLAG_RSTRT_SWTCH: u8 = 1 << 3;
pub const DCDC_FLAG_CAPA_DCHRG: u8 = 1 << 4;
/// Bitmask flags for [`EnergyEconomyEvent::istop_flags`] (`MZD_ISTOP_FLAG_*` in `sdk/include/mzd.h`).
pub const ISTOP_FLAG_READY: u16 = 1 << 0;
pub const ISTOP_FLAG_PT_READY: u16 = 1 << 1;
pub const ISTOP_FLAG_DENY_BATT: u16 = 1 << 2;
pub const ISTOP_FLAG_DENY_AC: u16 = 1 << 3;
pub const ISTOP_FLAG_DENY_KEY_CABIN: u16 = 1 << 4;
pub const ISTOP_FLAG_DENY_STEER: u16 = 1 << 5;
pub const ISTOP_FLAG_DENY_BRAKE: u16 = 1 << 6;
pub const ISTOP_FLAG_DENY_DPF: u16 = 1 << 7;
pub const ISTOP_FLAG_DENY_NRANGE: u16 = 1 << 8;
pub const ISTOP_FLAG_LAMP_GREEN: u16 = 1 << 9;
pub const ISTOP_FLAG_LAMP_AMBER: u16 = 1 << 10;
pub const ISTOP_FLAG_HEC_AVG_RESET: u16 = 1 << 11;
/// Presence bitmask bits for [`KeylessDriverEvent`] (`MZD_KEYLESS_VALID_*` in `sdk/include/mzd.h`).
pub const KEYLESS_VALID_STATUS: u32 = 1 << 0;
pub const KEYLESS_VALID_START_KEY: u32 = 1 << 1;
pub const KEYLESS_VALID_DSM_MEMORY: u32 = 1 << 2;
/// Keyless status flag bits for [`KeylessDriverEvent::key_flags`] (`MZD_KEY_FLAG_*`).
pub const KEY_FLAG_GREEN: u8 = 1 << 0;
pub const KEY_FLAG_BATTERY_LOW: u8 = 1 << 1;
pub const KEY_FLAG_NOT_FOUND: u8 = 1 << 2;
pub const KEY_FLAG_POWER_NOT_OFF: u8 = 1 << 3;
pub const KEY_FLAG_BUZZER: u8 = 1 << 4;
pub const KEY_FLAG_SYSTEM_CHECK: u8 = 1 << 5;
/// Sentinel for [`KeylessDriverEvent::engine_start_key`] before any `0x0176` frame is received.
pub const KEYLESS_START_KEY_UNSEEN: u16 = 0xFFFF;
/// Presence bitmask bits for [`BodyLightingWipersEvent`] (`MZD_BODY_VALID_*` in `sdk/include/mzd.h`).
pub const BODY_VALID_DOORS: u32 = 1 << 0;
pub const BODY_VALID_LIGHTS_WIPERS: u32 = 1 << 1;
pub const BODY_VALID_STOP_HAZARD: u32 = 1 << 2;
pub const BODY_VALID_FBCM: u32 = 1 << 3;
/// Four cabin door ajar bits for [`BodyLightingWipersEvent::doors_ajar_mask`] (`MZD_DOOR_AJAR_*`).
pub const DOOR_AJAR_DRIVER: u8 = 1 << 0;
pub const DOOR_AJAR_PASSENGER: u8 = 1 << 1;
pub const DOOR_AJAR_REAR_LEFT: u8 = 1 << 2;
pub const DOOR_AJAR_REAR_RIGHT: u8 = 1 << 3;
/// Turn signal, hazard, and ESS bits for [`BodyLightingWipersEvent::turn_hazard_mask`].
pub const TURN_HAZARD_LEFT: u8 = 1 << 0;
pub const TURN_HAZARD_RIGHT: u8 = 1 << 1;
pub const TURN_HAZARD_HAZARD: u8 = 1 << 2;
pub const TURN_HAZARD_ESS: u8 = 1 << 3;
/// Exterior lamp bits for [`BodyLightingWipersEvent::exterior_lamp_mask`].
pub const EXT_LAMP_PARK: u8 = 1 << 0;
pub const EXT_LAMP_HIGH_BEAM: u8 = 1 << 1;
pub const EXT_LAMP_FRONT_FOG: u8 = 1 << 2;
pub const EXT_LAMP_REAR_FOG: u8 = 1 << 3;
pub const EXT_LAMP_STOP: u8 = 1 << 4;
pub const EXT_LAMP_HEADLIGHT_FAULT: u8 = 1 << 5;
/// Presence flag bits for [`VehicleClockEvent::flags`] (`MZD_VEHICLE_CLOCK_FLAG_*` in `sdk/include/mzd.h`).
pub const VEHICLE_CLOCK_FLAG_HAS_GRT: u8 = 1 << 0;
pub const VEHICLE_CLOCK_FLAG_HAS_IG_TIMER: u8 = 1 << 1;
pub const VEHICLE_CLOCK_FLAG_HAS_POWER_MODE: u8 = 1 << 2;
/// Signal-Not-Available (SNA) wire sentinels for [`VehicleClockEvent`] fields.
pub const VEHICLE_CLOCK_GRT_SNA: u32 = u32::MAX;
pub const VEHICLE_CLOCK_IG_TIMER_SNA: u16 = u16::MAX;
pub const VEHICLE_CLOCK_POWER_MODE_SNA: u8 = u8::MAX;
/// Presence bitmask bits for [`SafetyAdasEvent`] (`MZD_SAFETY_VALID_*` in `sdk/include/mzd.h`).
pub const SAFETY_VALID_RCM: u32 = 1 << 0;
pub const SAFETY_VALID_BSM: u32 = 1 << 1;
pub const SAFETY_VALID_TPMS: u32 = 1 << 2;
pub const SAFETY_VALID_DSC: u32 = 1 << 3;
pub const SAFETY_VALID_SCBS: u32 = 1 << 4;
pub const SAFETY_VALID_SMARTBRAKE: u32 = 1 << 5;
pub const SAFETY_VALID_CCM: u32 = 1 << 6;
/// Occupant/restraint flag bits for [`SafetyAdasEvent::occupant_flags`] (`MZD_OCCUPANT_*`).
pub const OCCUPANT_BUCKLE_DRIVER: u8 = 1 << 0;
pub const OCCUPANT_BUCKLE_PASSENGER: u8 = 1 << 1;
pub const OCCUPANT_AIRBAG_WARN: u8 = 1 << 2;
pub const OCCUPANT_CRASH_FUEL_CUTOFF: u8 = 1 << 3;
pub const OCCUPANT_DEPLOY_FRONT: u8 = 1 << 4;
pub const OCCUPANT_DEPLOY_REAR: u8 = 1 << 5;
/// BSM / RCTA flag bits for [`SafetyAdasEvent::bsm_rcta_flags`] (`MZD_BSM_RCTA_*`).
pub const BSM_RCTA_BSM_BUZZER: u8 = 1 << 0;
pub const BSM_RCTA_BSM_OFF: u8 = 1 << 1;
pub const BSM_RCTA_LEFT: u8 = 1 << 2;
pub const BSM_RCTA_RIGHT: u8 = 1 << 3;
pub const BSM_RCTA_BUZZER: u8 = 1 << 4;
pub const BSM_RCTA_OFF: u8 = 1 << 5;
/// ABS / DSC / TCS intervention bits for [`SafetyAdasEvent::dsc_active_flags`] (`MZD_DSC_ACTIVE_*`).
pub const DSC_ACTIVE_ABS: u8 = 1 << 0;
pub const DSC_ACTIVE_BRAKE_ASSIST: u8 = 1 << 1;
pub const DSC_ACTIVE_DSC: u8 = 1 << 2;
pub const DSC_ACTIVE_TCS: u8 = 1 << 3;
pub const DSC_ACTIVE_BRAKE_LAMP_REQ: u8 = 1 << 4;
/// ADAS fault/blockage bits for [`SafetyAdasEvent::adas_fault_flags`] (`MZD_ADAS_FAULT_*`).
pub const ADAS_FAULT_SCBS_UNAVAIL: u8 = 1 << 0;
pub const ADAS_FAULT_SCBS_BLOCKED: u8 = 1 << 1;
pub const ADAS_FAULT_CAM_OVERTEMP: u8 = 1 << 2;
pub const ADAS_FAULT_RADAR_BLOCKED: u8 = 1 << 3;
pub const ADAS_FAULT_DRSS_FAIL: u8 = 1 << 4;
pub const ADAS_FAULT_ACC_FAIL: u8 = 1 << 5;
pub const ADAS_FAULT_PCS_FAIL: u8 = 1 << 6;
/// Observed GCC/HEC block presence bits for [`VehicleCapabilitiesEvent::observed_blocks_mask`]
pub const VEH_CAP_BLK_BF01: u32 = 1 << 0;
pub const VEH_CAP_BLK_BF02: u32 = 1 << 1;
pub const VEH_CAP_BLK_BF03: u32 = 1 << 2;
pub const VEH_CAP_BLK_BF04: u32 = 1 << 3;
pub const VEH_CAP_BLK_BF05: u32 = 1 << 4;
pub const VEH_CAP_BLK_BF06: u32 = 1 << 5;
pub const VEH_CAP_BLK_BF07: u32 = 1 << 6;
pub const VEH_CAP_BLK_BF08: u32 = 1 << 7;
pub const VEH_CAP_BLK_BF09: u32 = 1 << 8;
pub const VEH_CAP_BLK_BF10: u32 = 1 << 9;
pub const VEH_CAP_BLK_BF11_P1: u32 = 1 << 10;
pub const VEH_CAP_BLK_BF11_P2: u32 = 1 << 11;
pub const VEH_CAP_BLK_C103: u32 = 1 << 12;
pub const VEH_CAP_BLK_C104: u32 = 1 << 13;
pub const VEH_CAP_BLK_HEC_0134: u32 = 1 << 14;
pub const VEH_CAP_BLK_WIPER_0101: u32 = 1 << 15;
/// As-built feature capability bits for [`VehicleCapabilitiesEvent::feature_flags`]
pub const VEH_CAP_FEAT_BOSE: u32 = 1 << 0;
pub const VEH_CAP_FEAT_BSM: u32 = 1 << 1;
pub const VEH_CAP_FEAT_IELOOP: u32 = 1 << 2;
pub const VEH_CAP_FEAT_BISG: u32 = 1 << 3;
pub const VEH_CAP_FEAT_HUD_ACTIVE: u32 = 1 << 4;
pub const VEH_CAP_FEAT_DRIVER_ID_UI: u32 = 1 << 5;
pub const VEH_CAP_FEAT_PSM: u32 = 1 << 6;
pub const VEH_CAP_FEAT_MRCC_PCS: u32 = 1 << 7;
pub const VEH_CAP_FEAT_FSC_LKA: u32 = 1 << 8;
pub const VEH_CAP_FEAT_AUTO_LIGHT_OFF: u32 = 1 << 9;
pub const VEH_CAP_FEAT_CARPLAY_OEM: u32 = 1 << 10;
pub const VEH_CAP_FEAT_AA_OEM: u32 = 1 << 11;
pub const VEH_CAP_FEAT_TOP_VIEW: u32 = 1 << 12;
pub const VEH_CAP_FEAT_REAR_WIDE_VIEW: u32 = 1 << 13;
pub const VEH_CAP_FEAT_LHD: u32 = 1 << 14;
/// Source presence bits for [`ParkingSensorsEvent::valid_mask`] (`MZD_PARKING_VALID_*`).
pub const PARKING_VALID_SONAR_0114: u8 = 1 << 0;
pub const PARKING_VALID_VIEW_0102: u8 = 1 << 1;
/// Status flag bits for [`ParkingSensorsEvent::status_flags`] (`MZD_PARKING_STATUS_*`).
pub const PARKING_STATUS_ACTIVE: u8 = 1 << 0;
pub const PARKING_STATUS_ERROR: u8 = 1 << 1;
pub const PARKING_STATUS_DISP_REQ: u8 = 1 << 2;
/// Sensor presence bits for [`VehicleDynamicsEvent::valid_mask`] (`MZD_DYNAMICS_VALID_*`).
pub const DYNAMICS_VALID_YAW: u32 = 1 << 0;
pub const DYNAMICS_VALID_LONG_ACCEL: u32 = 1 << 1;
pub const DYNAMICS_VALID_BRAKE_PRESSURE: u32 = 1 << 2;
pub const DYNAMICS_VALID_LAT_ACCEL: u32 = 1 << 3;
/// Sentinel value (`i16::MIN == -32768`) used in calibrated [`VehicleDynamicsEvent`] fields
pub const DYNAMICS_INVALID_I16: i16 = i16::MIN;
/// Presence bitmask bits for [`HudStatusEvent::valid_mask`] (`MZD_HUD_VALID_*` in `sdk/include/mzd.h`).
pub const HUD_VALID_EQUIPPED: u32 = 1 << 0;
pub const HUD_VALID_ACTIVE: u32 = 1 << 1;
pub const HUD_VALID_TYPE: u32 = 1 << 2;
pub const HUD_VALID_TSR: u32 = 1 << 3;
pub const HUD_VALID_OWNER: u32 = 1 << 4;
/// Normalized Active Driving Display (HUD) hardware type values for [`HudStatusEvent::hud_type`]
pub const HUD_TYPE_NONE: u8 = 0;
pub const HUD_TYPE_MONO_COMBINER: u8 = 1;
pub const HUD_TYPE_COLOR_COMBINER: u8 = 2;
pub const HUD_TYPE_J78_WINDSHIELD: u8 = 3;
/// Sentinel value for [`HudStatusEvent::owner`] when no guidance source holds HUD ownership.
pub const HUD_OWNER_NONE: u8 = 0xFF;
/// Source frame freshness bits for [`VehicleWarningsEvent::valid_mask`] (`MZD_WARN_SRC_*`).
pub const WARN_SRC_0157: u32 = 1 << 0;
pub const WARN_SRC_0106: u32 = 1 << 1;
pub const WARN_SRC_0143: u32 = 1 << 2;
pub const WARN_SRC_0102: u32 = 1 << 3;
pub const WARN_SRC_0158: u32 = 1 << 4;
/// Verified read-only telltale bits for [`VehicleWarningsEvent::warning_bits_lo`] (`MZD_WARN_*`).
pub const WARN_MIL: u64 = 1 << 0;
pub const WARN_GLOWPLUG: u64 = 1 << 1;
pub const WARN_BATTERY_CHARGING: u64 = 1 << 2;
pub const WARN_FUEL_CAP_OFF: u64 = 1 << 3;
pub const WARN_OIL_PRESSURE: u64 = 1 << 4;
pub const WARN_FUEL_FILTER: u64 = 1 << 5;
pub const WARN_OIL_DETERIORATE: u64 = 1 << 6;
pub const WARN_DPF: u64 = 1 << 7;
pub const WARN_SEDIMENT: u64 = 1 << 8;
pub const WARN_OIL_LEVEL: u64 = 1 << 9;
pub const WARN_ETC: u64 = 1 << 10;
pub const WARN_AFTER_RUN_COOL: u64 = 1 << 11;
pub const WARN_GLOBAL_CONFIG: u64 = 1 << 12;
pub const WARN_OIL_PSOL: u64 = 1 << 13;
pub const WARN_BRAKE_SW_FAIL: u64 = 1 << 14;
pub const WARN_BMS: u64 = 1 << 15;
pub const WARN_REGEN_BRK_FAIL: u64 = 1 << 16;
pub const WARN_COOLANT_TEMP_HIGH: u64 = 1 << 17;
pub const WARN_FREEZE_ICE: u64 = 1 << 18;
pub const WARN_LOW_FUEL: u64 = 1 << 19;
pub const WARN_TPMS: u64 = 1 << 20;
pub const WARN_AWD_4X4: u64 = 1 << 21;
pub const WARN_EPB_RED: u64 = 1 << 22;
pub const WARN_EPB_MALFUNCTION: u64 = 1 << 23;
pub const WARN_ACTIVE_BONNET: u64 = 1 << 24;
pub const WARN_EVP_MALFUNCTION: u64 = 1 << 25;
pub const WARN_RUNFLAT: u64 = 1 << 26;
pub const WARN_OIL_LEVEL_PT: u64 = 1 << 27;
pub const WARN_OVER_REV: u64 = 1 << 28;
/// Pairwise-disjoint warning bit masks owned by each VIP source frame (`WARN_SRC_*`).
pub const WARN_BITS_MASK_0157: u64;
pub const WARN_BITS_MASK_0106: u64;
pub const WARN_BITS_MASK_0143: u64;
pub const WARN_BITS_MASK_0102: u64;
pub const WARN_BITS_MASK_0158: u64 = WARN_OIL_LEVEL_PT | WARN_OVER_REV;
/// Presence bitmask bits for [`MaintenanceEvent`] (`MZD_MAINT_VALID_*` in `sdk/include/mzd.h`).
pub const MAINT_VALID_OIL_DTR_PCT: u32 = 1 << 0;
pub const MAINT_VALID_OIL_DTR_WARN: u32 = 1 << 1;
pub const MAINT_VALID_OIL_DTR_ACTIVE: u32 = 1 << 2;
pub const MAINT_VALID_OIL_DTR_RESET_ECHO: u32 = 1 << 3;
pub const MAINT_VALID_OIL_LEVEL_MONITOR: u32 = 1 << 4;
pub const MAINT_VALID_OIL_LEVEL_SENS_WARN: u32 = 1 << 5;
/// Legacy v0.6.0 bitmask name for `0x0143` slot 1 (`MntSwtch_B_Actl`): HEC fixed-schedule /
pub const MAINT_VALID_MAINT_WRENCH: u32 = 1 << 6;
/// Accurate alias for [`MAINT_VALID_MAINT_WRENCH`] (`1 << 6`, wire-compatible with v0.6.0):
pub const MAINT_VALID_FIXED_SCHED_INHIBIT: u32 = MAINT_VALID_MAINT_WRENCH;
pub const MAINT_VALID_FUEL_TYPE: u32 = 1 << 7;
pub const MAINT_VALID_OLS_VARIANT: u32 = 1 << 8;
/// Action codes for [`MaintenanceAction`] (`MZD_MAINT_ACTION_*` in `sdk/include/mzd.h`).
pub const MAINT_ACTION_POLL_ENGINE_CONF: u8 = 0;
pub const MAINT_ACTION_RESET_OIL_DETERIORATION: u8 = 1;
pub const MAINT_ACTION_SET_SCHEDULED_DIST: u8 = 2;
pub const MAINT_ACTION_SET_SCHEDULED_PERIOD: u8 = 3;
pub const MAINT_ACTION_RESET_SCHEDULED_MAINT: u8 = 4;
pub const MAINT_ACTION_RESET_TIRE_ROTATION: u8 = 5;
pub const MAINT_ACTION_RESET_OIL_CHANGE: u8 = 6;
pub const MAINT_ACTION_RESET_AVG_FUEL: u8 = 7;
pub const MAINT_ACTION_SET_OIL_MONITOR_MODE: u8 = 8;
/// Maximum valid 17-bit scheduled maintenance distance / inactive sentinel for
pub const MAINT_SCHED_DIST_MAX: u32 = 0x0001_FFFF;
/// Inactive sentinel for `MAINT_ACTION_SET_SCHEDULED_PERIOD` (`0x0145 [D9 31 u8]`).
pub const MAINT_SCHED_PERIOD_INACTIVE: u8 = 67;
```

#### `HalFlags` (struct)

```rust
/// Bitmask flags for [`MzdHalHdr::flags`].
pub struct HalFlags;

impl HalFlags {
    pub const CMD: u16 = 1 << 0;
    pub const EVENT: u16 = 1 << 1;
    pub const ACK: u16 = 1 << 2;
    pub const WANT_ACK: u16 = 1 << 3;
    pub const PERSISTED: u16 = 1 << 4;
}
```

#### `MzdHalHdr` (struct)

```rust
/// Exact 16-byte binary frame header (`struct mzd_hal_hdr` in `sdk/include/mzd.h`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MzdHalHdr {
    pub magic_ver: u16,
    pub op: u16,
    pub flags: u16,
    pub status: u16,
    pub id: u32,
    pub payload_len: u32,
}

impl MzdHalHdr {
    pub const fn new(op: u16, flags: u16, status: u16, id: u32, payload_len: u32) -> Self;
    pub fn to_le_bytes(self) -> [u8; MZD_HAL_HDR_SIZE];
    pub fn from_le_bytes(raw: &[u8; MZD_HAL_HDR_SIZE]) -> Self;
}
```

#### `HalOpcode` (enum)

```rust
/// Wire opcodes for `/run/mzd/hal.sock` (`MZD_OP_*` in `sdk/include/mzd.h`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HalOpcode {
    EvtHello = 0x0001,
    EvtReverse = 0x0002,
    EvtCamera = 0x0003,
    EvtAudio = 0x0004,
    EvtDisplay = 0x0005,
    EvtPower = 0x0006,
    EvtDoorUnlockWake = 0x0007,
    EvtShutdownRequested = 0x0008,
    EvtWatchdogHeartbeat = 0x0009,
    EvtVehicle = 0x000A,
    EvtTuner = 0x000B,
    EvtBluetooth = 0x000C,
    EvtBtSspRequest = 0x000D,
    EvtBtSspCleared = 0x000E,
    EvtVehicleSetting = 0x000F,
    EvtLifecycle = 0x0010,
    EvtVolumeUi = 0x0011,
    EvtYieldDrmMaster = 0x0012,
    EvtFlightRecorder = 0x0013,
    EvtTimeObservation = 0x0014,
    EvtUsbBundleReady = 0x0015,
    EvtPowertrain = 0x0016,
    EvtGnssFix = 0x0017,
    EvtVehicleCapabilities = 0x0018,
    EvtKeylessAndDriver = 0x0019,
    EvtBodyLightingWipers = 0x001A,
    EvtSafetyAndAdas = 0x001B,
    EvtParkingSensors = 0x001C,
    EvtVehicleDynamics = 0x001D,
    EvtEnergyEconomy = 0x001E,
    EvtHudStatus = 0x0020,
    EvtMaintenance = 0x0021,
    EvtVehicleWarnings = 0x0022,
    EvtBtDeviceBonded = 0x0023,
    EvtBtPairingEnded = 0x0024,
    EvtVehicleClock = 0x0025,
    EvtTunerState = 0x0026,
    Ack = 0x00FF,
    CmdSetVolume = 0x0100,
    CmdAdjustVolume = 0x0101,
    CmdSetMute = 0x0102,
    CmdSetAudioFocus = 0x0103,
    CmdSetVolumeHudHold = 0x0104,
    CmdSetEq = 0x0105,
    CmdSetBrightness = 0x0110,
    CmdSetBrightnessStep = 0x0111,
    CmdSetNightMode = 0x0112,
    CmdSetScreenOff = 0x0113,
    CmdSetScreenOffTimeout = 0x0114,
    CmdClaimDrmMaster = 0x0115,
    CmdSetNightTrimStep = 0x0116,
    CmdDrmYielded = 0x0117,
    CmdSetBacklightScale = 0x0119,
    CmdTuneRadio = 0x0120,
    CmdSeekRadio = 0x0121,
    CmdReleaseTuner = 0x0122,
    CmdSetHudNav = 0x0130,
    CmdSetHudBrightness = 0x0131,
    CmdClearHud = 0x0132,
    CmdSetVehicleSetting = 0x0140,
    CmdMaintenanceAction = 0x0142,
    CmdBtStartPairing = 0x0150,
    CmdBtCancelPairing = 0x0151,
    CmdBtRespondSsp = 0x0152,
    CmdBtConnect = 0x0153,
    CmdBtDisconnect = 0x0154,
    CmdBtForget = 0x0155,
    CmdBtClearAll = 0x0156,
    CmdSetRadioCoex = 0x0157,
    CmdEvictWifiSta = 0x0158,
    CmdPowerHold = 0x0160,
    CmdGuestReady = 0x0161,
    CmdPowerdownReady = 0x0162,
    CmdGuestHeartbeat = 0x0163,
    CmdSyncGuestStorage = 0x0164,
    CmdRebootStock = 0x0165,
    CmdUninstall = 0x0166,
    CmdUsbUpdate = 0x0167,
    CmdDumpFlightRecorder = 0x0168,
    CmdEnterBootMenu = 0x0169,
    CmdPing = 0x016A,
    CmdCameraTestPattern = 0x0170,
    CmdSimInject = 0x0F00,
}
// impl TryFrom<u16> for HalOpcode
```

#### `ProtocolError` (enum)

```rust
/// Fail-closed protocol errors returned by the binary codec and socket transport.
#[derive(Debug, thiserror::Error)]
pub enum ProtocolError {
    Io(#[from] io::Error),
    Tlv(#[from] TlvError),
    BadMagic { expected: u16, actual: u16 },
    PayloadTooLarge { max: usize, actual: usize },
    Truncated,
    UnknownOpcode(u16),
    InvalidField(&'static str),
}
```

#### `CapabilitySupport` (enum)

```rust
/// Fail-closed capability readiness tier (`0 = Unsupported` by default).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum CapabilitySupport {
    Unsupported = 0,
    Verified = 1,
    OptInExperimental = 2,
}
// impl TryFrom<u8> for CapabilitySupport
```

#### `AudioStream` (enum)

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AudioStream {
    Media = 0,
    Nav = 1,
    Voice = 2,
    Call = 3,
    Chime = 4,
}
// impl TryFrom<u8> for AudioStream
```

#### `AudioEqParam` (enum)

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum AudioEqParam {
    Bass = 0,
    Treble = 1,
    Fade = 2,
    Balance = 3,
    SpeedVolume = 4,
    Centerpoint = 5,
    Audiopilot = 6,
}
// impl TryFrom<u8> for AudioEqParam

impl AudioEqParam {
    /// All 7 canonical Mazda Connect Gen-1 EQ parameters in wire-ID order (`0..=6`).
    pub const ALL: [Self; 7];
    pub const fn mask_bit(self) -> u32;
    /// Canonical `(min, max)` inclusive wire range for this EQ parameter (single source of truth).
    pub const fn bounds(self) -> (i8, i8);
    /// Canonical neutral/default value (`0` for all parameters).
    pub const fn default_value(self) -> i8;
    /// Returns `true` for Bose-only parameters (`Centerpoint`, `Audiopilot`).
    pub const fn is_bose_only(self) -> bool;
    /// Returns `true` for non-Bose (standard) only parameters (`SpeedVolume` / ALC `0x34`).
    pub const fn is_non_bose_only(self) -> bool;
    /// Returns `true` if this EQ parameter is supported on the given amp trim.
    pub const fn is_supported_on(self, bose_amp: bool) -> bool;
    /// Returns `true` if `value` lies within [`Self::bounds()`].
    pub const fn is_valid(self, value: i8) -> bool;
    /// Clamp `value` into [`Self::bounds()`].
    pub const fn clamp(self, value: i8) -> i8;
    /// Canonical [`AudioEqDescriptor`] list advertised in `EvtHello` for the given amp trim.
    pub fn canonical_descriptors(bose_amp: bool, live_tx: bool) -> Vec<AudioEqDescriptor>;
    /// Canonical `EvtHello::verified_eq_mask` bitmask for the given amp trim.
    pub const fn verified_mask(bose_amp: bool) -> u32;
}
```

#### `VehicleRegion` (enum)

```rust
/// Multi-Mazda vehicle market region (`MZD_REGION_*` in `sdk/include/mzd.h`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum VehicleRegion {
    Unknown = 0,
    NorthAmerica = 1,
    Europe = 2,
    Japan = 3,
}
// impl TryFrom<u8> for VehicleRegion
```

#### `DrmYieldReason` (enum)

```rust
/// Reason `mzdd` requests the active Guest to release DRM Master (`EvtYieldDrmMaster`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DrmYieldReason {
    Reverse = 1,
    Recovery = 2,
    BootPrompt = 3,
}
// impl TryFrom<u8> for DrmYieldReason
```

#### `VolumeEventOrigin` (enum)

```rust
/// Origin of a [`VolumeUiEvent`] (`MZD_VOL_ORIGIN_*` in `sdk/include/mzd.h`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VolumeEventOrigin {
    UserKnob = 0,
    UserSwc = 1,
    UserMute = 2,
    HardwareSync = 3,
}
// impl TryFrom<u8> for VolumeEventOrigin
```

#### `VolumeUiEvent` (struct)

```rust
/// Normalized volume-change notification emitted by Layer 1 (`EvtVolumeUi`, `0x0011`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VolumeUiEvent {
    pub display_stream: AudioStream,
    pub latched_stream: AudioStream,
    pub level: u8,
    pub max_level: u8,
    pub music_muted: bool,
    pub user_initiated: bool,
    pub event_origin: VolumeEventOrigin,
}
```

#### `AudioEqDescriptor` (struct)

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioEqDescriptor {
    pub param: AudioEqParam,
    pub support: CapabilitySupport,
    pub min: i8,
    pub max: i8,
    pub default: i8,
    pub live_tx: bool,
}
```

#### `GuestStorageBacking` (enum)

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GuestStorageBacking {
    Memory = 0,
    Boot1 = 1,
    Removable = 2,
}
// impl TryFrom<u8> for GuestStorageBacking
```

#### `GuestStorageInfo` (struct)

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestStorageInfo {
    pub path: String,
    pub backing: GuestStorageBacking,
    pub quota_bytes: u64,
}
```

#### `VehicleSettingKey` (enum)

```rust
/// Typed `u16` vehicle/BCM setting key IDs (`MZD_VEH_SETTING_*` in `sdk/include/mzd.h`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum VehicleSettingKey {
    Custom = 0,
    WalkAwayLock = 1,
    ThreeBlinkTurnSignal = 2,
    AutoHeadlightSensitivity = 3,
    HudHeight = 4,
    InteriorLightTimeoutSec = 5,
    AutoRelockTimeSec = 6,
    RainSensingWipers = 7,
    DoorLockMode = 8,
    HudBrightness = 9,
    HudTilt = 10,
    InteriorLightDoorOpenMin = 11,
    HeadlightOffTimerSec = 12,
    KeylessUnlockMode = 13,
    KeylessBeepVolume = 14,
    TurnSignalVolume = 15,
    HeadlightOnWarningVol = 16,
    BsmVolume = 17,
    BsmEnabled = 18,
    FuelTripASync = 19,
    HighBeamControl = 20,
    LdwsAlertSound = 21,
    LdwsVolume = 22,
    HudActive = 23,
    HudAutoBrightness = 24,
    HudCalibration = 25,
    DistanceUnitMiles = 26,
    TempUnitFahrenheit = 27,
    DrlEnabled = 28,
    ComingHomeLightSec = 29,
    LeavingHomeLight = 30,
    AfsEnabled = 31,
    SbsEnabled = 32,
    SbsWarningDistance = 33,
    DrssEnabled = 34,
    DrssWarningDistance = 35,
    SbsVolume = 36,
    ScbsEnabled = 37,
    LdwsTiming = 38,
    LdwsWarningSensitivity = 39,
}
// impl TryFrom<u16> for VehicleSettingKey

impl VehicleSettingKey {
    pub const fn as_str(self) -> &'static str;
    pub fn from_key_str(s: &str) -> Self;
    /// True when this typed key carries a [`super::messages::VehicleSettingValue::Bool`] payload.
    pub const fn is_bool(self) -> bool;
    /// True when this key belongs to Mazda Active Driving Display (ADD HUD, VIP `0x0133`).
    pub const fn is_hud(self) -> bool;
    /// True when this key belongs to cluster display units (VIP `0x0131`).
    pub const fn is_unit(self) -> bool;
    /// True when writing this key requires the vehicle to be parked (`speed == 0`, not `D`/`L`/`R`).
    pub const fn requires_parked(self) -> bool;
    /// Legacy 32-bit `HalHello::verified_bcm_mask` bit for keys `1..=31` (`0` for `Custom` and
    pub const fn mask_bit(self) -> u32;
}
```

#### `VehicleSettingDescriptor` (struct)

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VehicleSettingDescriptor {
    pub key_id: VehicleSettingKey,
    pub key: String,
    pub support: CapabilitySupport,
    /// `0` = boolean (`VehicleSettingValue::Bool`), `1` = signed 32-bit int (`VehicleSettingValue::Int`).
    pub value_kind: u8,
    pub live_tx: bool,
    /// Optional authoritative trim-specific inclusive minimum (`Some` when advertised by Layer 1).
    pub min_value: Option<i8>,
    /// Optional authoritative trim-specific inclusive maximum (`Some` when advertised by Layer 1).
    pub max_value: Option<i8>,
}

impl VehicleSettingDescriptor {
    /// Effective `(min, max)` inclusive bounds, preferring Layer-1 trim-advertised bounds when
    pub const fn effective_bounds(&self) -> (i32, i32);
}
```

#### `HalHello` (struct)

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HalHello {
    pub board_id: String,
    pub display: [u16; 2],
    pub has_backup_camera: bool,
    pub has_carplay: bool,
    pub has_tuner: bool,
    pub has_hud: bool,
    pub hud_support: CapabilitySupport,
    pub hud_live_tx_enabled: bool,
    pub bose_amp: bool,
    pub max_volume: u8,
    pub region: VehicleRegion,
    pub boot1_bytes: u64,
    pub verified_eq_mask: u32,
    pub verified_bcm_mask: u32,
    pub audio_eq: Vec<AudioEqDescriptor>,
    pub vehicle_settings: Vec<VehicleSettingDescriptor>,
    pub guest_storage: GuestStorageInfo,
}

impl HalHello {
    pub const fn has_bose(&self) -> bool;
    pub const fn has_camera(&self) -> bool;
    /// Look up the [`AudioEqDescriptor`] advertised for `param`, if present.
    pub fn eq_descriptor(&self, param: AudioEqParam) -> Option<&AudioEqDescriptor>;
    /// Returns `true` if `param` is verified and accepts live TX writes on this vehicle.
    pub fn is_eq_live(&self, param: AudioEqParam) -> bool;
    /// Look up the [`VehicleSettingDescriptor`] advertised for a typed [`VehicleSettingKey`]
    pub fn setting_descriptor(&self, key: VehicleSettingKey) -> Option<&VehicleSettingDescriptor>;
    /// Returns `true` if a typed [`VehicleSettingKey`] (`1..=39`) is verified and accepts live TX
    pub fn is_setting_live(&self, key: VehicleSettingKey) -> bool;
    /// Return authoritative `(min, max)` bounds for a verified [`VehicleSettingKey`], if present.
    pub fn setting_bounds(&self, key: VehicleSettingKey) -> Option<(i32, i32)>;
    /// Return authoritative inclusive maximum for a verified [`VehicleSettingKey`], if present.
    pub fn setting_max_value(&self, key: VehicleSettingKey) -> Option<i32>;
}
```

#### `AckStatus` (enum)

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AckStatus {
    Ok = 0,
    Unsupported = 1,
    DisabledByPolicy = 2,
    InhibitedByReverse = 3,
    InhibitedByTbtOwner = 4,
    BlockedByInterlock = 5,
    InvalidValue = 6,
    BadRequest = 7,
    UnknownOpcode = 8,
}
// impl TryFrom<u16> for AckStatus
```

#### `HalAck` (struct)

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HalAck {
    pub status: AckStatus,
    pub detail: String,
    pub persisted: bool,
}
```

#### `ReverseSource` (enum)

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReverseSource {
    Gpio = 0,
    Vip = 1,
    Sim = 2,
}
// impl TryFrom<u8> for ReverseSource
```

#### `VideoStandard` (enum)

```rust
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum VideoStandard {
    Unknown = 0,
    Ntsc = 1,
    Pal = 2,
}
// impl TryFrom<u8> for VideoStandard
```

#### `IgnitionState` (enum)

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IgnitionState {
    Off = 0,
    Acc = 1,
    Run = 2,
    Start = 3,
}
// impl TryFrom<u8> for IgnitionState
```

#### `PowerPhase` (enum)

```rust
/// Normalized Layer-1 vehicle power-management phase (`MZD_POWER_PHASE_*` in `sdk/include/mzd.h`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum PowerPhase {
    Running = 0,
    PreWake = 1,
    AccOffDebounce = 2,
    PowerHold = 3,
    Quiescing = 4,
    PoweringDown = 5,
}
// impl TryFrom<u8> for PowerPhase
```

#### `ShutdownReason` (enum)

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShutdownReason {
    AccOff = 0,
    LowVoltage = 1,
    Thermal = 2,
    User = 3,
}
// impl TryFrom<u8> for ShutdownReason
```

#### `VehicleGear` (enum)

```rust
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum VehicleGear {
    Unknown = 0,
    Park = 1,
    Reverse = 2,
    Neutral = 3,
    Drive = 4,
    Low = 5,
}
// impl TryFrom<u8> for VehicleGear
```

#### `TunerState` (enum)

```rust
/// Ownership of the native FM tuner, independent of temporary voice/call focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TunerState {
    /// This session cannot control a native tuner.
    Unavailable = 0,
    /// CMU media is selected or no switch out of CMU was needed.
    Released = 1,
    /// Awaiting source and station feedback.
    Tuning = 2,
    Tuned = 3,
    /// Explicit release queued, awaiting the end of interruptions and/or CMU confirmation.
    Releasing = 4,
    /// Involuntary loss of the station or an unconfirmed transition.
    Lost = 5,
}
// impl TryFrom<u8> for TunerState
```

#### `RadioBand` (enum)

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RadioBand {
    Fm = 0,
    Am = 1,
}
// impl TryFrom<u8> for RadioBand

impl RadioBand {
    /// Canonical `(min_khz, max_khz, step_khz)` grid for this band and market region
    pub const fn region_grid(self, region: VehicleRegion) -> (u32, u32, u32);
    /// Returns `true` if `freq_khz` is within range and aligned to the regional step grid.
    pub const fn is_valid_frequency(self, region: VehicleRegion, freq_khz: u32) -> bool;
    /// Step one channel up or down within the regional band grid (wrapping cleanly at bounds).
    pub const fn step_frequency(self, region: VehicleRegion, freq_khz: u32, up: bool) -> u32;
}
```

#### `NightModePolicy` (enum)

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NightModePolicy {
    Auto = 0,
    Day = 1,
    Night = 2,
}
// impl TryFrom<u8> for NightModePolicy
```

#### `HudGuidanceSource` (enum)

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HudGuidanceSource {
    Carplay = 0,
    NativeMaps = 1,
    Guest = 2,
}
// impl TryFrom<u8> for HudGuidanceSource
```

#### `InterlockBlock` (enum)

```rust
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum InterlockBlock {
    None = 0,
    Reverse = 1,
    NotParked = 2,
    AccOff = 3,
    LowBattery = 4,
    StaleVip = 5,
    UnverifiedBackup = 6,
}
// impl TryFrom<u8> for InterlockBlock
```

#### `VehicleSettingValue` (enum)

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VehicleSettingValue {
    Bool(bool),
    Int(i32),
}
```

#### `TimeSource` (enum)

```rust
/// Independent hardware/car time source (`MZD_TIME_SRC_*` in `sdk/include/mzd.h`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TimeSource {
    Unknown = 0,
    Gnss = 1,
    Rtc = 2,
    VehicleBus = 3,
    Sim = 4,
}
// impl TryFrom<u8> for TimeSource
```

#### `TimeObservation` (struct)

```rust
/// Normalized time observation (`EvtTimeObservation`, `0x0014`, 32 B C-ABI).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeObservation {
    pub source: TimeSource,
    pub valid: bool,
    pub observed_mono_ms: u64,
    pub utc_ms: Option<i64>,
    pub utc_offset_min: Option<i16>,
    pub dst_offset_min: Option<i16>,
    pub uncertainty_ms: Option<u32>,
}

impl TimeObservation {
    /// Construct an explicit invalidation observation (e.g. GNSS fix lost or RTC absent).
    pub const fn invalid(source: TimeSource, observed_mono_ms: u64) -> Self;
    /// Monotonic age in milliseconds relative to `now_mono_ms`.
    pub const fn age_ms(&self, now_mono_ms: u64) -> u64;
    /// Project `utc_ms` forward to `now_mono_ms` via monotonic elapsed time (`None` if invalid).
    pub fn projected_utc_ms(&self, now_mono_ms: u64) -> Option<i64>;
}
```

#### `UsbBundleInfo` (struct)

```rust
/// Verified removable USB OS bundle descriptor (`EvtUsbBundleReady`, `0x0015`, 16 B C-ABI + TLVs).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsbBundleInfo {
    pub present: bool,
    pub can_install: bool,
    pub has_initramfs: bool,
    pub schema: u8,
    pub kernel_bytes: u32,
    pub initramfs_bytes: u32,
    pub total_bytes: u32,
    pub name: String,
    pub version: String,
    pub board: String,
    pub sha256: String,
    pub bundle_dir: String,
}

impl UsbBundleInfo {
    /// Construct an absent/unplugged USB OS bundle notification (`present == false`).
    pub const fn absent() -> Self;
    /// Human-readable display label (`"<name> <version>"`, `"<name>"`, or `"<unnamed>"`).
    pub fn display_label(&self) -> String;
}
```

#### `UsbUpdateMode` (enum)

```rust
/// Execution mode for `CmdUsbUpdate` (`0x0167`, `MZD_USB_UPDATE_*` in `sdk/include/mzd.h`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum UsbUpdateMode {
    Install = 0,
    Try = 1,
    ApplyStaged = 2,
}
// impl TryFrom<u8> for UsbUpdateMode
```

#### `PowertrainTelemetry` (struct)

```rust
/// Normalized vehicle powertrain, environmental, fuel, odometer, and EPAS telemetry snapshot
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PowertrainTelemetry {
    /// Engine speed in RPM (`0x015B` `u16@3 * 2`).
    pub engine_rpm: Option<u16>,
    /// PCM vehicle speed in `0.01 km/h` (`0x015B` `u16@1`).
    pub pcm_speed_kph_x100: Option<u16>,
    /// Raw accelerator pedal position (`0x015B` `u16@5`).
    pub accel_pedal_raw: Option<u16>,
    /// Engine coolant temperature in °C (`0x0107` `b1 - 40`).
    pub coolant_temp_c: Option<i16>,
    /// Barometric pressure in kPa (`0x0107` `b4 * 2`).
    pub baro_kpa: Option<u16>,
    /// Total vehicle odometer in km (`0x0123` sub-opcode `0xC001` `u32@2`).
    pub odometer_km: Option<u32>,
    /// Outside ambient temperature in °C (`0x0123` sub-opcode `0xC001` `b6 - 40`).
    pub ambient_temp_c: Option<i16>,
    /// CAN GCC supply rail in mV (`0x0123` sub-opcode `0xC000` `b7 * 250`; coarse 250 mV steps,
    pub can_battery_mv: Option<u16>,
    /// Indicated fuel tank gauge level units (`0x011B` `mask=0x04` `b1`).
    pub fuel_level_raw: Option<u8>,
    /// Signed EPAS steering column torque (`0x0119` `b2 - 128`, `0` = centered).
    pub steering_torque: Option<i8>,
    /// EPAS assist power level (`0x0119` `b1`).
    pub epas_assist_power: Option<u8>,
}

impl PowertrainTelemetry {
    /// Compute the wire `valid_mask` (`MZD_PT_VALID_*`) for all present fields.
    pub const fn valid_mask(&self) -> u32;
    /// Returns `true` when no telemetry field has been observed yet.
    pub const fn is_empty(&self) -> bool;
    /// Merge all present (`Some`) fields from `delta` into `self`.
    pub fn merge_from(&mut self, delta: &Self) -> bool;
}
```

#### `GnssFixQuality` (enum)

```rust
/// Normalized GNSS fix quality (`MZD_GNSS_FIX_*` in `sdk/include/mzd.h`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum GnssFixQuality {
    Invalid = 0,
    Gps = 1,
    Dgps = 2,
    DeadReckoning = 3,
}
// impl TryFrom<u8> for GnssFixQuality
```

#### `GnssFixObservation` (struct)

```rust
/// Normalized onboard vehicle GNSS fix observation (`EvtGnssFix`, `0x0017`,
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GnssFixObservation {
    /// `CLOCK_MONOTONIC` milliseconds when this epoch completed on the host.
    pub observed_mono_ms: u64,
    /// Signed Unix epoch milliseconds (`1970-01-01T00:00:00Z`, 1024-week GPS rollover normalized).
    pub utc_ms: Option<i64>,
    /// Fix quality (`Invalid`, `Gps`, `Dgps`, `DeadReckoning`).
    pub fix_quality: GnssFixQuality,
    /// Number of satellites used in the fix (`0..=255`).
    pub satellites: u8,
    /// Latitude in `1e-7` degrees (`-900_000_000..=900_000_000`; North positive, South negative).
    pub lat_e7: Option<i32>,
    /// Longitude in `1e-7` degrees (`-1_800_000_000..=1_800_000_000`; East positive, West negative).
    pub lon_e7: Option<i32>,
    /// Altitude above mean sea level in millimeters.
    pub alt_mm: Option<i32>,
    /// Geoid separation in millimeters.
    pub geoid_sep_mm: Option<i32>,
    /// Ground speed in centimeters per second (`0.01 m/s`).
    pub speed_cm_s: Option<u32>,
    /// True course / heading over ground in millidegrees (`0..=360_000`).
    pub heading_mdeg: Option<u32>,
    /// Horizontal dilution of precision × 100 (e.g. `125` = `1.25`).
    pub hdop_e2: Option<u16>,
    /// Optional bounded (`<= 4`), checksum-verified ASCII NMEA-0183 sentences for this epoch
    pub nmea_sentences: Vec<String>,
}

impl GnssFixObservation {
    /// Compute the wire `valid_mask` (`MZD_GNSS_VALID_*`) for all present fields.
    pub const fn valid_mask(&self) -> u32;
    /// Returns `true` when this observation represents a usable position fix.
    pub const fn has_valid_fix(&self) -> bool;
}
```

#### `BluetoothDevice` (struct)

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BluetoothDevice {
    pub address: String,
    pub name: String,
    pub connected: bool,
    pub connecting: bool,
}
```

#### `FuelEconomyUnit` (enum)

```rust
/// Display fuel economy unit derived from cluster distance & fuel-unit configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FuelEconomyUnit {
    MpgUs = 0,
    LPer100Km = 1,
    KmPerL = 2,
}
```

#### `EnergyEconomyEvent` (struct)

```rust
/// Normalized i-ELOOP, fuel economy, i-stop (SISS), and cylinder deactivation telemetry snapshot
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EnergyEconomyEvent {
    pub valid_mask: u32,
    pub odo_pulse_total: u32,
    pub fuel_pulse_total: u32,
    pub cluster_avg_fuel_raw: u16,
    pub svd_fuel_rate_raw: u16,
    pub svd_fuel_ieloop_raw: u16,
    pub regen_power_iel_raw: u16,
    pub elec_load_iel_raw: u16,
    pub istop_flags: u16,
    pub regen_bar_lvl: u8,
    pub cap_charge_bar_lvl: u8,
    pub cap_to_elec_active: u8,
    pub energy_flow_state: u8,
    pub cap_soc_level: u8,
    pub cap_soc_pct_warn: u8,
    pub siss_status: u8,
    pub siss_engine_state: u8,
    pub cyl_state: u8,
    pub dist_unit_cfg: u8,
    pub fuel_unit_cfg: u8,
    pub regen_type: u8,
    pub bisg_type: u8,
    pub fuel_type: u8,
    pub oil_deteriorate_lvl: u8,
    pub trip_reset_sync_mode: u8,
    /// `0x0153` (`CAN 0x20A`) DC-DC converter & bypass relay flags (`DCDC_FLAG_*`, valid when
    pub dcdc_flags: u8,
    /// `0x0153` bit 4 `p[6]` `DcdcOut_U_Rq` (`100..=180` observed on live car; `0xFF` = SNA;
    pub dcdc_out_u_rq: u8,
    /// `0x0153` bit 10 `p[12]` `DcdcSocChrgOver_U_Rq` (`17` = 12 V battery recovery cap,
    pub dcdc_soc_chrg_over_u_rq: u8,
    /// `0x0112 (mask=0x02)` `p[1]` `RegenCtlStat_D_Actl` (`0` = off/unknown, `1` = standby,
    pub regen_ctl_stat: u8,
    /// Live 12 V battery state-of-charge in `0.1%` units (`0..=1000` -> `0.0%..100.0%`;
    pub battery_soc_pct_x10: u16,
}

impl EnergyEconomyEvent {
    pub const fn is_empty(&self) -> bool;
    /// `true` once a real `0x0153` (`CAN 0x20A`) DC-DC converter status frame has been decoded.
    pub const fn dcdc_valid(&self) -> bool;
    /// `0x0153` `DcdcCtlStrt_B_Rq`: `Some(false)` = DC-DC standby/off, `Some(true)` = active,
    pub const fn dcdc_ctl_start(&self) -> Option<bool>;
    /// `0x0153` `DirCnnctRlyCtl_B_Rq`: `Some(true)` = Direct-Connect Bypass Relay closed
    pub const fn dcdc_direct_connect_relay(&self) -> Option<bool>;
    /// `0x0153` `DcdcForcedTermination_B_Rq`: `Some(true)` if forced termination is requested.
    pub const fn dcdc_forced_termination(&self) -> Option<bool>;
    /// `true` when `0x0153` reports `DcdcSocChrgOver_U_Rq == 17` (12 V battery recovery cap mode,
    pub const fn dcdc_charging_12v_recovery(&self) -> bool;
    /// Whether the vehicle is equipped with Mazda i-ELOOP (`REGEN_Types == 2`, matching Stock
    pub const fn ieloop_equipped(&self) -> Option<bool>;
    /// Whether the vehicle is equipped with Mazda i-stop (`FuelType ∈ {10, 11}`, matching Stock
    pub const fn istop_equipped(&self) -> Option<bool>;
    /// Resolve the active display [`FuelEconomyUnit`] from cluster unit configuration.
    pub const fn fuel_unit(&self, imperial_distance_override: Option<bool>) -> FuelEconomyUnit;
    /// Validated cluster cumulative average fuel consumption in `0.01 L/100km` units (`0..=16_100`).
    pub const fn cluster_avg_fuel_l_per_100km_x100(&self) -> Option<u16>;
    /// Validated cluster cumulative average fuel economy in **`0.1 US MPG`** (tenths of US MPG).
    pub const fn cluster_avg_fuel_us_mpg_x10(&self) -> Option<u16>;
    /// Validated cluster cumulative average fuel economy in **`0.1 km/L`** (tenths of km/L).
    pub const fn cluster_avg_fuel_km_per_l_x10(&self) -> Option<u16>;
    /// Merge all fields covered by `delta.valid_mask` into `self` without wiping unrelated
    pub fn merge_from(&mut self, delta: &Self);
    /// Capacitor charge bar count (`0..=6`), preferring authoritative `0x0147` (`EEM_VALID_IELOOP_BARS`,
    pub const fn cap_charge_bars(&self) -> Option<u8>;
    /// Validated 12 V battery state-of-charge in `0.1%` units (`0..=1000` -> `0.0%..100.0%`),
    pub const fn battery_soc_pct_x10(&self) -> Option<u16>;
    /// Validated raw capacitor state-of-charge percentage (`0..=100%`) from `0x0112`, rejecting
    pub const fn cap_soc_pct(&self) -> Option<u8>;
    /// Live i-ELOOP regenerative generation power in Watts (`1 W/LSB`), rejecting `0xFFFF` SNA.
    pub const fn regen_watts(&self) -> Option<u16>;
    /// Live i-ELOOP electrical load power in Watts (`1 W/LSB`), rejecting `0xFFFF` SNA.
    pub const fn elec_load_watts(&self) -> Option<u16>;
    /// Whether deceleration regeneration is currently active.
    pub const fn is_regen_active(&self) -> bool;
}
```

#### `KeylessDriverEvent` (struct)

```rust
/// Normalized SmartKey / keyless entry and driver start-key identity snapshot
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeylessDriverEvent {
    pub valid_mask: u32,
    pub engine_start_key: u16,
    pub transmitter_no: u8,
    pub door_lock_state: u8,
    pub key_flags: u8,
    pub lamp_key_red: u8,
    pub escl_display: u8,
}
// impl Default for KeylessDriverEvent

impl KeylessDriverEvent {
    pub const fn is_empty(&self) -> bool;
    /// Validated driver slot (`1..=5`) from `0x0176` (`Eng_StartKey`), returning `None` when
    pub const fn driver_id(&self) -> Option<u8>;
    /// True when `0x0105` (`Key_Green_Cntrl`) indicates the SmartKey is ready to start.
    pub const fn is_key_green(&self) -> bool;
    /// True when `0x0105` (`Key_Battery_Low`) indicates low key-fob battery.
    pub const fn is_key_battery_low(&self) -> bool;
    /// True when `0x0105` (`Key_Not_Found`) indicates the SmartKey fob is absent from the cabin.
    pub const fn is_key_not_found(&self) -> bool;
    /// Merge all fields covered by `delta.valid_mask` into `self` without wiping unrelated fields.
    pub fn merge_from(&mut self, delta: &Self);
}
```

#### `BodyLightingWipersEvent` (struct)

```rust
/// Normalized cabin doors, exterior lighting, wipers, fluids, and oil-pressure snapshot
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BodyLightingWipersEvent {
    pub valid_mask: u32,
    pub doors_ajar_mask: u8,
    pub turn_hazard_mask: u8,
    pub exterior_lamp_mask: u8,
    pub headlight_mode: u8,
    pub rls_headlight_req: u8,
    pub front_wiper_state: u8,
    pub rls_wiper_req: u8,
    pub rear_wiper_active: u8,
    pub washer_fluid_level: u8,
    pub brake_fluid_level: u8,
    pub oil_pressure_warn: u8,
}

impl BodyLightingWipersEvent {
    pub const fn is_empty(&self) -> bool;
    pub const fn any_door_ajar(&self) -> bool;
    pub const fn driver_door_ajar(&self) -> bool;
    pub const fn passenger_door_ajar(&self) -> bool;
    pub const fn rear_left_door_ajar(&self) -> bool;
    pub const fn rear_right_door_ajar(&self) -> bool;
    pub const fn is_high_beam(&self) -> bool;
    pub const fn is_hazard_active(&self) -> bool;
    pub const fn is_brake_lamp_on(&self) -> bool;
    pub const fn is_front_wiper_active(&self) -> bool;
    /// Merge all fields covered by `delta.valid_mask` into `self` without clobbering unrelated
    pub fn merge_from(&mut self, delta: &Self);
}
```

#### `VehicleClockEvent` (struct)

```rust
/// Normalized Mazda BCM continuous clock and ignition-on runtime snapshot (`EvtVehicleClock`,
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VehicleClockEvent {
    /// Monotonic milliseconds (`mzdd` / `state.shm.monotonic_ms` clock domain) when the anchored
    pub observed_mono_ms: u64,
    /// `0x0123 0xC000` BCM `GlobalRealTime` counter in `0.1 s` deciseconds (`u32`, ~13.619-year
    pub global_real_time_ds: u32,
    /// `0x0123 0xBF00` ignition-on runtime timer in `1 s` ticks (`u16`). Valid strictly when
    pub ig_on_timer_s: u16,
    /// Presence bitmask (`VEHICLE_CLOCK_FLAG_*`).
    pub flags: u8,
    /// `0x0123 0xC000 p[6]` `pwMdeExtern_D_Actl` raw BCM power mode (e.g. `6` = IG-ON/engine off,
    pub power_mode_raw: u8,
}

impl VehicleClockEvent {
    /// Returns `true` when no known presence flags are set.
    pub const fn is_empty(&self) -> bool;
    /// Validated `0x0123 0xC000` `GlobalRealTime` in `0.1 s` deciseconds (rejects `u32::MAX` SNA).
    pub const fn global_real_time_ds(&self) -> Option<u32>;
    /// Validated `0x0123 0xBF00` ignition-on timer in whole seconds (rejects `u16::MAX` SNA).
    pub const fn ig_on_timer_s(&self) -> Option<u16>;
    /// Validated `0x0123 0xC000 p[6]` `pwMdeExtern_D_Actl` power-mode byte (rejects `0xFF` SNA).
    pub const fn power_mode_raw(&self) -> Option<u8>;
    /// Merge a partial vehicle-clock delta (`0xC000` or `0xBF00`), rejecting SNA sentinels.
    pub fn merge_from(&mut self, delta: &Self);
}
```

#### `SafetyAdasEvent` (struct)

```rust
/// Normalized restraint, BSM/RCTA, indirect ABS TPMS, DSC/ABS, and ADAS status snapshot
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SafetyAdasEvent {
    pub valid_mask: u32,
    pub occupant_flags: u8,
    pub rcm_ril_req: u8,
    pub ocs_status: u8,
    pub pad_ind: u8,
    pub bsm_warn_left: u8,
    pub bsm_warn_right: u8,
    pub bsm_status: u8,
    pub rcta_status: u8,
    pub bsm_rcta_flags: u8,
    pub tpms_lamp: u8,
    pub tpms_display: u8,
    pub tpms_buzzer: u8,
    pub dsc_active_flags: u8,
    pub abs_lamp: u8,
    pub slip_lamp: u8,
    pub scbs_status: u8,
    pub adas_lamps_acc_ldw_hbc: [u8; 3],
    pub adas_fault_flags: u8,
}

impl SafetyAdasEvent {
    pub const fn is_empty(&self) -> bool;
    /// True when indirect ABS TPMS (`0x0120`) reports an active lamp, display warning, or buzzer.
    pub const fn is_tpms_warning(&self) -> bool;
    pub const fn is_bsm_left_alert(&self) -> bool;
    pub const fn is_bsm_right_alert(&self) -> bool;
    pub const fn is_airbag_warning(&self) -> bool;
    /// Driver seatbelt buckle state (`Some(true)` = buckled, `Some(false)` = unbuckled, `None` =
    pub const fn driver_seatbelt_buckled(&self) -> Option<bool>;
    /// Front passenger seatbelt buckle state (`Some(true)` = buckled, `Some(false)` = unbuckled,
    pub const fn passenger_seatbelt_buckled(&self) -> Option<bool>;
    /// Merge all fields covered by `delta.valid_mask` into `self` without clobbering unrelated
    pub fn merge_from(&mut self, delta: &Self);
}
```

#### `VehicleCapabilitiesEvent` (struct)

```rust
/// Normalized Mazda Gen-1 as-built and trim capability snapshot
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VehicleCapabilitiesEvent {
    pub observed_blocks_mask: u32,
    pub feature_flags: u32,
    pub vehicle_type: u16,
    pub tire_circumference_mm: u16,
    pub brand: u8,
    pub body_style: u8,
    pub fuel_capability: u8,
    pub gearbox_type: u8,
    pub amp_type: u8,
    pub bsm_type: u8,
    pub regen_type: u8,
    pub pcs_mrcc_type: u8,
    pub psm_type: u8,
    pub hud_type: u8,
    pub destination_region: u8,
    pub drive_type: u8,
}

impl VehicleCapabilitiesEvent {
    pub const fn is_empty(&self) -> bool;
    pub const fn has_block(&self, block_bit: u32) -> bool;
    pub const fn has_feature(&self, feat_bit: u32) -> bool;
    /// Bose external amplifier presence (`0x0123 BF10 p[7] == 2`), `None` if `BF10` unobserved.
    pub const fn has_bose_amp(&self) -> Option<bool>;
    /// Blind-Spot Monitoring presence (`0x0123 BF07 p[6]`), `None` if `BF07` unobserved.
    pub const fn has_bsm(&self) -> Option<bool>;
    /// i-ELOOP capacitor regen presence (`0x0123 BF10 p[2] == 2`), `None` if `BF10` unobserved.
    pub const fn has_ieloop(&self) -> Option<bool>;
    /// Active Driving Display (HUD) active state (`0x0134 p[10]`), `None` if `0x0134` unobserved.
    pub const fn has_hud_active(&self) -> Option<bool>;
    /// Parking Sensor Module (PSM) presence (`0x0123 BF04 p[7]`), `None` if `BF04` unobserved.
    pub const fn has_psm(&self) -> Option<bool>;
    /// Left-hand-drive steering location (`0x0123 C103 p[8] == 0x01`), `None` if `C103` unobserved.
    pub const fn is_lhd(&self) -> Option<bool>;
    /// Factory tire circumference in millimeters (`0x0123 C104`, rejecting `0` and `0xFFFF` SNA).
    pub const fn tire_circumference_mm(&self) -> Option<u16>;
    /// Merge all fields and feature bits owned by blocks present in `delta.observed_blocks_mask`
    pub fn merge_from(&mut self, delta: &Self);
}
```

#### `ParkingSensorsEvent` (struct)

```rust
/// Normalized 6-zone ultrasonic parking sensor & camera-view status snapshot
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ParkingSensorsEvent {
    pub valid_mask: u8,
    pub status_flags: u8,
    pub sys_variation: u8,
    pub zones: [u8; 6],
    pub camera_view_status: u8,
    pub view_system_status: u8,
}

impl ParkingSensorsEvent {
    pub const fn is_empty(&self) -> bool;
    pub const fn has_sonar(&self) -> bool;
    pub const fn has_view(&self) -> bool;
    pub const fn is_active(&self) -> bool;
    pub const fn is_error(&self) -> bool;
    pub const fn is_display_requested(&self) -> bool;
    /// Front three sonar zones `[front_l, front_c, front_r]` (`0..=7`), `None` if `0x0114` unseen.
    pub const fn front_zones(&self) -> Option<[u8; 3]>;
    /// Rear three sonar zones `[rear_l, rear_c, rear_r]` (`0..=7`), `None` if `0x0114` unseen.
    pub const fn rear_zones(&self) -> Option<[u8; 3]>;
    /// True when `0x0114` is valid and at least one sonar zone reports a non-zero proximity level.
    pub const fn any_zone_active(&self) -> bool;
    /// Merge all source groups covered by `delta.valid_mask` into `self` without clobbering the
    pub fn merge_from(&mut self, delta: &Self);
}
```

#### `VehicleDynamicsEvent` (struct)

```rust
/// Normalized factory-calibrated vehicle IMU & hydraulic brake pressure snapshot
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VehicleDynamicsEvent {
    pub valid_mask: u32,
    pub yaw_rate_sum_raw: u16,
    pub long_accel_raw: u16,
    pub brake_pressure_raw: u16,
    pub lat_accel_raw: u16,
    pub yaw_rate_deg_s_x10: i16,
    pub lat_accel_cm_s2: i16,
    pub long_accel_cm_s2: i16,
    pub brake_pressure_kpa: i16,
    pub yaw_sample_count: u8,
    pub long_accel_qf: u8,
    pub brake_pressure_qf: u8,
    pub lat_accel_qf: u8,
}
// impl Default for VehicleDynamicsEvent

impl VehicleDynamicsEvent {
    pub const fn is_empty(&self) -> bool;
    pub const fn yaw_rate_deg_s_x10(&self) -> Option<i16>;
    pub const fn lat_accel_cm_s2(&self) -> Option<i16>;
    pub const fn long_accel_cm_s2(&self) -> Option<i16>;
    pub const fn brake_pressure_kpa(&self) -> Option<i16>;
    /// True if at least one valid calibrated sensor field is populated.
    pub const fn has_any_valid_sensor(&self) -> bool;
    /// Merge all valid sensors present in `delta.valid_mask` into `self` without clobbering
    pub fn merge_from(&mut self, delta: &Self);
    /// Apply a live hardware frame update for all sensors owned by `source_mask` (`0x0116` owns
    pub fn apply_source_group(&mut self, delta: &Self, source_mask: u32);
}
```

#### `HudStatusEvent` (struct)

```rust
/// Normalized Active Driving Display (ADD HUD) equipment, hardware type, Traffic Sign Recognition
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HudStatusEvent {
    pub valid_mask: u32,
    pub equipped: u8,
    pub active: u8,
    pub hud_type: u8,
    pub owner: u8,
    pub tsr_status: u8,
    pub tsr_mode: u8,
}
// impl Default for HudStatusEvent

impl HudStatusEvent {
    pub const fn is_empty(&self) -> bool;
    pub const fn has_valid(&self, bit: u32) -> bool;
    /// Map a raw `0x0134 p[11]` `MULTIDISPLD_HUD_TYPE` wire byte (`0..=2`) to [`HUD_TYPE_MONO_COMBINER`]..=[`HUD_TYPE_J78_WINDSHIELD`], failing closed on SNA or unknown values.
    pub const fn map_wire_hud_type(raw: u8) -> Option<u8>;
    pub const fn is_equipped(&self) -> Option<bool>;
    pub const fn is_active(&self) -> Option<bool>;
    /// Validated normalized HUD hardware type (`HUD_TYPE_NONE..=HUD_TYPE_J78_WINDSHIELD`).
    pub const fn hud_type(&self) -> Option<u8>;
    /// Current Layer-1 arbitrated guidance owner (`None` when unowned or unobserved).
    pub fn guidance_owner(&self) -> Option<HudGuidanceSource>;
    /// Validated Traffic Sign Recognition `(tsr_mode, tsr_status)` pair from `0x014F`, rejecting `0xFF` SNA.
    pub const fn tsr(&self) -> Option<(u8, u8)>;
    /// Merge all fields covered by `delta.valid_mask` into `self` without clobbering unrelated
    pub fn merge_from(&mut self, delta: &Self);
}
```

#### `VehicleWarningsEvent` (struct)

```rust
/// Normalized read-only vehicle telltale and warning aggregation snapshot
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VehicleWarningsEvent {
    pub warning_bits_lo: u64,
    pub valid_mask: u32,
    pub tpms_state_raw: u8,
    pub coolant_warn_raw: u8,
    pub epb_disp_raw: u8,
}

impl VehicleWarningsEvent {
    pub const fn is_empty(&self) -> bool;
    pub const fn has_source(&self, src_bit: u32) -> bool;
    /// Mask of currently active warning bits gated strictly to observed sources in `valid_mask`.
    pub const fn active_warning_bits(&self) -> u64;
    /// True when every bit in `warn_bits` (non-zero) is active and its owning VIP source is valid.
    pub const fn has_warning(&self, warn_bits: u64) -> bool;
    /// True when at least one validated warning telltale is currently active.
    pub const fn any_warning_active(&self) -> bool;
    /// Count of currently active validated warning telltales.
    pub const fn active_warning_count(&self) -> u32;
    /// True when `0x0143 p[4]` (`EngCInt_Wrn_D_Rq`) reports the blue cold-coolant indicator (`3`).
    pub const fn is_coolant_cold(&self) -> bool;
    /// True when `0x0143 p[4]` reports red solid (`1`) or red flashing (`2`) coolant overheat.
    pub const fn is_coolant_overheat(&self) -> bool;
    /// Merge all source groups covered by `delta.valid_mask` into `self` without clobbering
    pub fn merge_from(&mut self, delta: &Self);
}
```

#### `MaintenanceEvent` (struct)

```rust
/// Normalized vehicle oil-life, oil-level monitor, and maintenance schedule inhibit snapshot
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MaintenanceEvent {
    pub valid_mask: u32,
    /// Oil life remaining percentage (`100` = fresh oil, `0` = oil change due, `0xFF` = SNA).
    pub oil_deterioration_pct: u8,
    pub oil_deterioration_warn: u8,
    pub oil_deterioration_active: u8,
    pub oil_deterioration_reset_echo: u8,
    pub oil_level_monitor: u8,
    pub oil_level_sens_warn: u8,
    /// Raw `0x0143` slot 1 (`MntSwtch_B_Actl`): HEC fixed-schedule / Canada flexible-oil inhibit
    pub maint_wrench_active: u8,
    pub fuel_type: u8,
    pub ols_variant: u8,
}

impl MaintenanceEvent {
    pub const fn is_empty(&self) -> bool;
    /// Validated oil life remaining percentage (`0..=100`, where `100` is fresh oil and `0` is
    pub const fn oil_life_pct(&self) -> Option<u8>;
    /// True when the flexible oil-life warning (`MAINT_VALID_OIL_DTR_WARN`) is valid and active.
    pub const fn is_oil_warning_active(&self) -> bool;
    /// True when `0x0143` slot 1 (`MntSwtch_B_Actl`, [`MAINT_VALID_FIXED_SCHED_INHIBIT`]) is valid
    pub const fn is_fixed_schedule_inhibit(&self) -> bool;
    /// Wire-compatible `v0.6.0` alias for [`Self::is_fixed_schedule_inhibit`].
    pub const fn is_wrench_active(&self) -> bool;
    /// Merge all fields covered by `delta.valid_mask` into `self` without wiping unrelated fields.
    pub fn merge_from(&mut self, delta: &Self);
}
```

#### `MaintenanceActionKind` (enum)

```rust
/// Typed maintenance action enum (`0..=8`) matching `MZD_MAINT_ACTION_*` in `sdk/include/mzd.h`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MaintenanceActionKind {
    PollEngineConf = 0,
    ResetOilDeterioration = 1,
    SetScheduledDist = 2,
    SetScheduledPeriod = 3,
    ResetScheduledMaint = 4,
    ResetTireRotation = 5,
    ResetOilChange = 6,
    ResetAvgFuel = 7,
    SetOilMonitorMode = 8,
}
// impl TryFrom<u8> for MaintenanceActionKind
```

#### `MaintenanceAction` (struct)

```rust
/// Maintenance / fuel-reset command payload (`CmdMaintenanceAction`, `0x0142`, fixed 8 B C-ABI
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MaintenanceAction {
    pub action: u8,
    pub value_u8: u8,
    pub distance_u32: u32,
}

impl MaintenanceAction {
    pub fn kind(&self) -> Result<MaintenanceActionKind, u8>;
    /// Validate `action` discriminant and wire parameter bounds against Stock `vip.bin` /
    pub fn validate(&self) -> Result<MaintenanceActionKind, &'static str>;
    pub const fn poll_engine_conf() -> Self;
    pub const fn reset_oil_deterioration() -> Self;
    pub const fn set_scheduled_dist(distance_u32: u32) -> Self;
    pub const fn set_scheduled_period(period_u8: u8) -> Self;
    /// Encode remaining days until scheduled maintenance into Mazda's `0x0145 [D9 31]` wire byte.
    pub const fn encode_scheduled_period_days(remaining_days: Option<i32>) -> u8;
    /// Set scheduled maintenance period from remaining days (never emits invalid wire value `31`).
    pub const fn set_scheduled_period_days(remaining_days: Option<i32>) -> Self;
    /// Clear / disable the cluster scheduled maintenance distance reminder (`MAINT_SCHED_DIST_MAX`).
    pub const fn clear_scheduled_dist() -> Self;
    /// Clear / disable the cluster scheduled maintenance time reminder (`MAINT_SCHED_PERIOD_INACTIVE`).
    pub const fn clear_scheduled_period() -> Self;
    /// Clear the cluster scheduled-maintenance due flag (`0x0131 [DD 52 00]`).
    pub const fn clear_scheduled_maint() -> Self;
    /// Mark the cluster scheduled-maintenance flag due (`0x0131 [DD 52 01]`).
    pub const fn set_scheduled_maint_due() -> Self;
    /// Clear the cluster tire-rotation due flag (`0x0131 [DD 53 00]`).
    pub const fn clear_tire_rotation() -> Self;
    /// Mark the cluster tire-rotation flag due (`0x0131 [DD 53 01]`).
    pub const fn set_tire_rotation_due() -> Self;
    /// Clear the cluster oil-change due flag (`0x0131 [DD 54 00]`).
    pub const fn clear_oil_change() -> Self;
    /// Mark the cluster oil-change flag due (`0x0131 [DD 54 01]`).
    pub const fn set_oil_change_due() -> Self;
    /// Reset cluster average fuel economy (`0x0131 [DD 4F 01]`).
    pub const fn reset_avg_fuel() -> Self;
    /// Set PCM oil monitor mode to Fixed (`0x0131 [DD 4A 01]`, disabling Flexible oil life).
    pub const fn set_oil_monitor_fixed() -> Self;
    /// Set PCM oil monitor mode to Flexible (`0x0131 [DD 4A 02]`).
    pub const fn set_oil_monitor_flexible() -> Self;
    pub const fn set_oil_monitor_mode(mode: u8) -> Self;
}
```

#### `HalEvent` (enum)

```rust
/// Low-rate events emitted by `mzdd` on `/run/mzd/hal.sock`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HalEvent {
    Reverse { engaged: bool, source: ReverseSource },
    Camera { signal: CameraSignalState, standard: VideoStandard, power_good: bool },
    Audio { active_stream: AudioStream, latched_stream: AudioStream, volume: u8, media_volume: u8, nav_volume: u8, call_volume: u8, max_volume: u8, muted: bool, ducked: bool, mic_enabled: bool, bose_amp: bool, audio_output_ready: bool, eq: BTreeMap<AudioEqParam, i8> },
    Display { backlight_pct: u8, scrim_alpha: u8, night_mode: bool, screen_off: bool, drm_failover: bool, reverse_override: bool, last_wake: Option<String> },
    Power { acc_on: bool, ignition: IgnitionState, battery_mv: Option<u16>, prewake_active: bool, stealth_dark: bool, quiescing: bool, power_hold_active: bool, battery_fresh: bool, power_phase: PowerPhase, display_power_mode: DisplayPowerMode },
    DoorUnlockWake,
    ShutdownRequested { reason: ShutdownReason, deadline_ms: u32 },
    WatchdogHeartbeat { seq: u32, uptime_ms: u64 },
    Vehicle { speed_kph_x10: u16, gear: VehicleGear, parking_brake: bool, steering_deg_x10: i16, night_mode: bool, dimmer_level: u8 },
    TunerState { state: TunerState, freq_khz: u32 },
    Tuner { band: RadioBand, freq_khz: u32, station: Option<String>, radio_text: Option<String>, pty: Option<String>, stereo: bool, signal: u8, hd_subchannel: Option<u8> },
    Bluetooth { adapter_name: String, discoverable: bool, remaining_s: u16, pairable: bool, bt_ready: bool, devices: Vec<BluetoothDevice>, fault: Option<String> },
    BtSspRequest { address: String, name: String, passkey: u32 },
    BtSspCleared,
    BtDeviceBonded { mac: String, name: String, connected: bool, repaired: bool },
    BtPairingEnded { reason: BtPairingEndReason },
    VehicleSetting { key_id: VehicleSettingKey, key: String, value: VehicleSettingValue },
    Lifecycle { storage: GuestStorageBacking, can_reboot_stock: bool, can_uninstall: bool, usb_update_ready: bool, first_boot_notice: bool, interlock_block: InterlockBlock },
    VolumeUi(VolumeUiEvent),
    YieldDrmMaster { reason: DrmYieldReason, deadline_ms: u16 },
    FlightRecorder { chunk_index: u16, total_chunks: u16, total_entries: u32, dropped_entries: u32, text: String },
    TimeObservation(TimeObservation),
    UsbBundleReady(UsbBundleInfo),
    Powertrain(PowertrainTelemetry),
    GnssFix(GnssFixObservation),
    VehicleCapabilities(VehicleCapabilitiesEvent),
    KeylessAndDriver(KeylessDriverEvent),
    BodyLightingWipers(BodyLightingWipersEvent),
    SafetyAndAdas(SafetyAdasEvent),
    ParkingSensors(ParkingSensorsEvent),
    VehicleDynamics(VehicleDynamicsEvent),
    EnergyEconomy(EnergyEconomyEvent),
    HudStatus(HudStatusEvent),
    Maintenance(MaintenanceEvent),
    VehicleWarnings(VehicleWarningsEvent),
    VehicleClock(VehicleClockEvent),
}

impl HalEvent {
    /// Returns `true` for additive extended telemetry events (`EvtVehicleCapabilities` `0x0018`,
    pub const fn requires_extended_telemetry(&self) -> bool;
    /// Required `CmdGuestReady { caps }` bitmask for delivering this event (`0` for base events).
    pub const fn required_guest_cap(&self) -> u32;
}
```

#### `SimInject` (enum)

```rust
/// Simulator-only hardware injection event (`0x0F00`, honored ONLY by `mzd-vm`;
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SimInject {
    Reverse { engaged: bool, source: ReverseSource },
    Acc { on: bool, ignition: IgnitionState },
    DoorUnlockWake,
    BatteryMv { mv: u16 },
    Vehicle { speed_kph_x10: u16, steering_deg_x10: i16, gear: VehicleGear, parking_brake: bool },
    Illumination { night_mode: bool, dimmer_level: u8 },
    Input(MzdInputEvent),
    Tuner { band: RadioBand, freq_khz: u32, signal: u8, stereo: bool, station: Option<String>, radio_text: Option<String> },
    AmpProfile { bose_amp: bool },
    CameraSignal { signal: CameraSignalState, standard: VideoStandard, power_good: bool },
    TimeObservation(TimeObservation),
    UsbBundle(UsbBundleInfo),
    Powertrain(PowertrainTelemetry),
    GnssFix(GnssFixObservation),
    EnergyEconomy(EnergyEconomyEvent),
    Maintenance(MaintenanceEvent),
    BtSsp { address: String, name: String, passkey: u32, clear: bool },
    BtDevices(Vec<BluetoothDevice>),
    KeylessAndDriver(KeylessDriverEvent),
    BodyLightingWipers(BodyLightingWipersEvent),
    SafetyAndAdas(SafetyAdasEvent),
    VehicleClock(VehicleClockEvent),
    VehicleCapabilities(VehicleCapabilitiesEvent),
    ParkingSensors(ParkingSensorsEvent),
    VehicleDynamics(VehicleDynamicsEvent),
    HudStatus(HudStatusEvent),
    VehicleWarnings(VehicleWarningsEvent),
    AudioOutputReady { ready: bool },
}
```

#### `HalCommand` (enum)

```rust
/// Low-rate commands sent by Guest UI / `mzdctl` to `mzdd` on `/run/mzd/hal.sock`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HalCommand {
    SetVolume { level: u8, stream: Option<AudioStream> },
    AdjustVolume { delta: i32 },
    SetMute { muted: bool },
    SetAudioFocus { stream: AudioStream, active: bool },
    SetVolumeHudHold { active: bool },
    SetEq { param: AudioEqParam, value: i8 },
    SetBrightness { percent: u8 },
    SetBrightnessStep { step: i8 },
    SetNightMode { mode: NightModePolicy },
    SetScreenOff { off: bool },
    SetScreenOffTimeout { seconds: u16, wake_for_nav: Option<bool> },
    ClaimDrmMaster,
    SetNightTrimStep { step: i8 },
    DrmYielded,
    /// Transient hardware LVDS backlight PWM multiplier (`0..=100%`) with optional perceptual gamma-2.0
    SetBacklightScale { scale_pct: u8, ramp_ms: u16 },
    TuneRadio { band: RadioBand, freq_khz: u32 },
    /// Return from native tuning to CMU media. Await EvtTunerState::Released.
    ReleaseTuner,
    SeekRadio { up: bool },
    SetHudNav { source: HudGuidanceSource, maneuver: String, distance_m: u32, road: Option<String>, speed_limit_kph: Option<u16> },
    SetHudBrightness { percent: u8 },
    ClearHud { source: HudGuidanceSource },
    SetVehicleSetting { key_id: VehicleSettingKey, key: String, value: VehicleSettingValue },
    MaintenanceAction(MaintenanceAction),
    BtStartPairing,
    BtCancelPairing,
    BtRespondSsp { address: String, accepted: bool },
    BtConnect { address: String },
    BtDisconnect { address: String },
    BtForget { address: String },
    BtClearAll,
    SetRadioCoex { wifi_priority: bool },
    /// Local AP (`wlan0`) STA eviction (`0x0158`): client IPv4 `192.168.100.100..=200`, or `0.0.0.0` for all non-service STAs.
    EvictWifiSta { ipv4: [u8; 4] },
    PowerHold { hold: bool },
    GuestReady { caps: u32 },
    PowerdownReady,
    GuestHeartbeat { seq: u32 },
    SyncGuestStorage,
    RebootStock,
    Uninstall,
    UsbUpdate { mode: UsbUpdateMode },
    DumpFlightRecorder,
    EnterBootMenu,
    /// Zero-side-effect utility ping (`0x016A`) identifying read-only CLI peers.
    Ping,
    CameraTestPattern { enabled: bool },
    /// Simulator-only signal injection (`0x0F00`); real `mzdd` ALWAYS replies `Unsupported`.
    SimInject(SimInject),
}
```

#### `HalFrame` (enum)

```rust
/// Decoded binary frame exchanged over `/run/mzd/hal.sock`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HalFrame {
    Hello(Box<HalHello>),
    Event(HalEvent),
    Command { id: u32, want_ack: bool, cmd: HalCommand },
    Ack { id: u32, ack: HalAck },
}

impl HalFrame {
    /// Encode this frame into exact wire bytes: `[MzdHalHdr (16 B) || payload]`.
    pub fn encode(&self) -> Result<Vec<u8>, ProtocolError>;
    /// Decode a complete binary wire frame (`[MzdHalHdr (16 B) || payload]`).
    pub fn decode(bytes: &[u8]) -> Result<Self, ProtocolError>;
    /// Decode using an already-validated header and exact payload slice.
    pub fn decode_parts(hdr: MzdHalHdr, payload: &[u8]) -> Result<Self, ProtocolError>;
}
```

#### `HalConn` (struct)

```rust
/// Shared non-blocking / blocking binary frame connection (used by both [`HalConn`] and [`HalClient`]).
pub struct HalConn {
    /* private fields */
}
// #[cfg(unix)] impl AsRawFd for HalConn

impl HalConn {
    pub fn raw_fd(&self) -> RawFd;
    /// Query the connected peer's kernel-verified PID (`SO_PEERCRED` on Linux, `LOCAL_PEERPID` on macOS).
    pub fn peer_pid(&self) -> Option<libc::pid_t>;
    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()>;
    pub fn send_frame(&self, frame: &HalFrame) -> Result<(), ProtocolError>;
    pub fn send_hello(&self, hello: HalHello) -> Result<(), ProtocolError>;
    pub fn send_event(&self, event: HalEvent) -> Result<(), ProtocolError>;
    pub fn send_ack(&self, id: u32, ack: HalAck) -> Result<(), ProtocolError>;
    pub fn send_cmd(&self, id: u32, want_ack: bool, cmd: HalCommand) -> Result<(), ProtocolError>;
    pub fn set_backlight_scale(&self, id: u32, want_ack: bool, scale_pct: u8, ramp_ms: u16) -> Result<(), ProtocolError>;
    /// Non-blocking receive of one binary [`HalFrame`]. Returns `Ok(None)` when no complete frame
    pub fn try_recv(&mut self) -> Result<Option<HalFrame>, ProtocolError>;
    /// Blocking receive of one binary [`HalFrame`] (convenient for CLI tools like `mzdctl`).
    pub fn recv(&mut self) -> Result<HalFrame, ProtocolError>;
}
```

#### `HalClient` (struct)

```rust
/// Guest / CLI binary client for `/run/mzd/hal.sock`.
pub struct HalClient {
    /* private fields */
}
// #[cfg(unix)] impl AsRawFd for HalClient

impl HalClient {
    pub fn connect_default() -> io::Result<Self>;
    pub fn connect(path: &Path) -> io::Result<Self>;
    pub fn raw_fd(&self) -> RawFd;
    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()>;
    pub fn send_cmd(&self, id: u32, want_ack: bool, cmd: HalCommand) -> Result<(), ProtocolError>;
    /// Request a transient hardware LVDS backlight PWM scale (`0..=100%`) with optional
    pub fn set_backlight_scale(&self, id: u32, want_ack: bool, scale_pct: u8, ramp_ms: u16) -> Result<(), ProtocolError>;
    pub fn send_frame(&self, frame: &HalFrame) -> Result<(), ProtocolError>;
    pub fn try_recv(&mut self) -> Result<Option<HalFrame>, ProtocolError>;
    pub fn recv(&mut self) -> Result<HalFrame, ProtocolError>;
}
```

#### `HalServer` (struct)

```rust
/// Non-blocking Layer-1 binary server for `/run/mzd/hal.sock` (`mzdd` / `mzd-vm`).
pub struct HalServer {
    /* private fields */
}

impl HalServer {
    pub fn bind(path: &Path) -> io::Result<Self>;
    pub fn raw_fd(&self) -> RawFd;
    pub fn accept_nonblocking(&self) -> io::Result<Option<HalConn>>;
}
```

#### Free Functions

```rust
/// Validate a single bounded, checksum-verified NMEA-0183 sentence (`$xxGGA`/`$xxRMC`/`$xxVTG`/`$xxHDT`).
pub fn is_valid_gnss_nmea_sentence(s: &str) -> bool;
/// Factory-calibrated yaw rate in `0.1 deg/s` (`+CCW / Left`) from `0x0116`:
pub const fn calibrate_yaw_rate_deg_s_x10(sum_raw: u16, sample_count: u8) -> Option<i16>;
/// Factory-calibrated longitudinal or lateral acceleration in `0.01 m/s^2` (`cm/s^2`) from
pub const fn calibrate_accel_cm_s2(raw: u16, qf: u8) -> Option<i16>;
/// Factory-calibrated hydraulic brake line pressure in `kPa` from `0x0116`:
pub const fn calibrate_brake_pressure_kpa(raw: u16, qf: u8) -> Option<i16>;
```

#### Submodule `pub mod tlv_tags`

```rust
pub const DETAIL_TEXT: u16 = 0x0001;
pub const BOARD_ID: u16 = 0x0002;
pub const GUEST_STORAGE_PATH: u16 = 0x0003;
pub const AUDIO_EQ_DESC: u16 = 0x0004;
pub const VEH_SETTING_DESC: u16 = 0x0005;
pub const LAST_WAKE: u16 = 0x0006;
pub const STATION_NAME: u16 = 0x0007;
pub const RADIO_TEXT: u16 = 0x0008;
pub const PTY_TEXT: u16 = 0x0009;
pub const BT_ADAPTER_NAME: u16 = 0x000A;
pub const BT_DEVICE: u16 = 0x000B;
pub const BT_FAULT: u16 = 0x000C;
pub const BT_ADDRESS: u16 = 0x000D;
pub const BT_NAME: u16 = 0x000E;
pub const SETTING_KEY: u16 = 0x000F;
pub const HUD_MANEUVER: u16 = 0x0010;
pub const HUD_ROAD: u16 = 0x0011;
pub const EQ_ENTRY: u16 = 0x0012;
pub const FLIGHT_LOG: u16 = 0x0013;
pub const BUNDLE_NAME: u16 = 0x0014;
pub const BUNDLE_BOARD: u16 = 0x0015;
pub const BUNDLE_SHA256: u16 = 0x0016;
pub const BUNDLE_PATH: u16 = 0x0017;
pub const BUNDLE_VERSION: u16 = 0x0018;
pub const NMEA_SENTENCE: u16 = 0x0019;
```


### `mzd_protocol::layer1_ext` (`sdk/crates/mzd-protocol/src/layer1_ext.rs`)

```rust
/// Flag bit on `struct mzd_evt_power::flags` (`MZD_POWER_FLAG_HAS_DISPLAY_MODE` in `mzd.h`)
pub const POWER_FLAG_HAS_DISPLAY_MODE: u8 = 1 << 6;
/// Flag bit on `struct mzd_evt_audio::flags` (`MZD_AUDIO_FLAG_HAS_OUTPUT_READY` in `mzd.h`)
pub const AUDIO_FLAG_HAS_OUTPUT_READY: u8 = 1 << 4;
/// Flag bit on `struct mzd_evt_audio::flags` (`MZD_AUDIO_FLAG_OUTPUT_READY` in `mzd.h`)
pub const AUDIO_FLAG_OUTPUT_READY: u8 = 1 << 5;
/// Flag bit on `struct mzd_tlv_veh_setting_desc_hdr::flags`
pub const VEH_SETTING_DESC_FLAG_HAS_BOUNDS: u8 = 1 << 0;
/// Flag bits on `struct mzd_evt_bt_device_bonded::flags` (`MZD_BT_BOND_FLAG_*` in `mzd.h`).
pub const BT_BOND_FLAG_CONNECTED: u8 = 1 << 0;
pub const BT_BOND_FLAG_REPAIRED: u8 = 1 << 1;
/// Minimum signed Mazda ADD HUD manual brightness step (`-20`, `0%`, wire byte `0`).
pub const HUD_BRIGHTNESS_STEP_MIN: i32 = -20;
/// Maximum signed Mazda ADD HUD manual brightness step (`+20`, `100%`, wire byte `40`).
pub const HUD_BRIGHTNESS_STEP_MAX: i32 = 20;
/// Maximum unsigned Mazda ADD HUD manual brightness wire byte (`40`, corresponding to `+20`).
pub const HUD_BRIGHTNESS_WIRE_MAX: u8 = 40;
```

#### `DisplayPowerMode` (enum)

```rust
/// Normalized Layer-1 display power mode (`MZD_DISPLAY_POWER_*` in `sdk/include/mzd.h`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum DisplayPowerMode {
    Awake = 0,
    StealthDark = 1,
    Quiescing = 2,
}
// impl TryFrom<u8> for DisplayPowerMode

impl DisplayPowerMode {
    pub const fn is_awake(self) -> bool;
    /// Derive a normalized [`DisplayPowerMode`] from legacy `EvtPower` / `MzdStateShm` fields when
    pub const fn derive_from_power_fields(stealth_dark: bool, quiescing: bool, phase: PowerPhase) -> Self;
}
```

#### `BtPairingEndReason` (enum)

```rust
/// Authoritative reason a Layer-1 Bluetooth pairing window ended (`MZD_BT_PAIR_END_*` in `mzd.h`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BtPairingEndReason {
    Bonded = 0,
    Cancelled = 1,
    TimedOut = 2,
    Fault = 3,
}
// impl TryFrom<u8> for BtPairingEndReason
```

#### Free Functions

```rust
/// Convert `0..=100%` ADD HUD brightness onto Mazda's canonical signed `-20..=+20` step range
pub const fn hud_brightness_pct_to_step(percent: u8) -> i32;
/// Checked conversion of `0..=100%` ADD HUD brightness onto Mazda's signed `-20..=+20` step range
pub const fn hud_brightness_pct_to_step_checked(percent: u8) -> Option<i32>;
/// Convert Mazda's signed `-20..=+20` ADD HUD manual brightness step onto `0..=100%`
pub const fn hud_brightness_step_to_pct(step: i32) -> u8;
/// Encode a canonical signed `-20..=+20` ADD HUD brightness step to wire byte `0..=40` (`step + 20`).
pub const fn hud_brightness_step_to_wire(step: i32) -> Option<u8>;
/// Decode an ADD HUD brightness wire byte `0..=40` (`0x0161`) to canonical signed `-20..=+20`.
pub const fn hud_brightness_wire_to_step(wire: u8) -> Option<i32>;
```


### `mzd_protocol::dmabuf` (`sdk/crates/mzd-protocol/src/dmabuf.rs`)

```rust
pub const MAX_DMABUF_FDS: usize = 16;
/// Magic word for `/run/mzd/camera.shm` (`"GLPR"` little-endian).
pub const CAM_SHM_MAGIC: u32 = 0x474C_5052;
/// Fixed header size of `/run/mzd/camera.shm` in bytes (`struct mzd_cam_shm_hdr`).
pub const CAM_SHM_HEADER_SIZE: usize = 64;
/// `CamShmHeader::provider_kind` identifying `mzd-cam`.
pub const CAM_SHM_PROVIDER_MZD_CAM: u32 = 3;
/// `CamShmHeader::pixel_format` identifying 2-slot RGB565 ping-pong buffers.
pub const CAM_PIXFMT_RGB565_PINGPONG: u32 = 1;
/// `CamShmHeader::camera_signal_state` values (`0 = unknown`, `1 = warming`, `2 = locked`).
pub const CAM_SHM_SIGNAL_UNKNOWN: u32 = 0;
pub const CAM_SHM_SIGNAL_WARMING: u32 = 1;
pub const CAM_SHM_SIGNAL_LOCKED: u32 = 2;
/// Byte offset of ping-pong slot 0 in `/run/mzd/camera.shm` (4 KiB page-aligned).
pub const CAM_SHM_SLOT0_OFFSET: usize = 4_096;
/// Byte stride between ping-pong slot 0 and slot 1 (`0xA9000`, 4 KiB-aligned `>= 720*480*2`).
pub const CAM_SHM_SLOT_STRIDE_BYTES: usize = 692_224;
/// Total size of `/run/mzd/camera.shm` (`4096 + 2 * 692224 = 1_388_544` bytes).
pub const CAM_SHM_TOTAL_BYTES: usize;
pub const DMABUF_CMD_REGISTER_V1: u32 = 1;
pub const DMABUF_CMD_PRESENT: u32 = 2;
pub const DMABUF_CMD_STOP: u32 = 3;
pub const DMABUF_CMD_REGISTER_V2: u32 = 4;
pub const DMABUF_CMD_RELEASE: u32 = 10;
pub const FOURCC_RG16: u32 = 0x3631_4752;
pub const FOURCC_NV12: u32 = 0x3231_564E;
pub const FOURCC_YU12: u32 = 0x3231_5559;
pub const PRESENT_FLAG_RIGHT_EDGE_LUMA: u32 = 0x100;
pub const PRESENT_FLAG_CAM_SIGNAL: u32 = 0x200;
```

#### `CamShmHeader` (struct)

```rust
/// Exact 64-byte header of `/run/mzd/camera.shm` (`struct mzd_cam_shm_hdr` in `sdk/include/mzd.h`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CamShmHeader {
    pub magic: u32,
    pub active: u32,
    pub frame_seq: u32,
    pub width: u32,
    pub height: u32,
    pub fps_x10: u32,
    pub provider_kind: u32,
    pub demand: u32,
    pub direct_fb: u32,
    pub camera_signal_state: u32,
    pub active_slot: u32,
    pub pixel_format: u32,
    pub slot_stride_bytes: u32,
    pub reserved_tail: [u32; 3],
}
```

#### `CameraSignalState` (enum)

```rust
/// Camera video signal lock state carried on `/run/mzd/camera.sock` (`DmabufPresent::meta_word`),
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CameraSignalState {
    Unknown = 0,
    /// `mzd-cam` `CAM_SIGNAL_WARMING` / unlocked (wire value `1`).
    NoSignal = 1,
    /// `mzd-cam` `CAM_SIGNAL_LOCKED` (wire value `2`).
    Locked = 2,
}
```

#### `DmabufRegV1` (struct)

```rust
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DmabufRegV1 {
    pub cmd: u32,
    pub count: u32,
    pub width: u32,
    pub height: u32,
    pub y_stride: u32,
    pub u_offset: u32,
    pub v_offset: u32,
    pub uv_stride: u32,
    pub buf_size: u32,
}
```

#### `DmabufRegV2` (struct)

```rust
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DmabufRegV2 {
    pub cmd: u32,
    pub count: u32,
    pub width: u32,
    pub height: u32,
    pub y_stride: u32,
    pub u_offset: u32,
    pub v_offset: u32,
    pub uv_stride: u32,
    pub buf_size: u32,
    pub fourcc: u32,
}

impl DmabufRegV2 {
    pub fn from_v1(v1: DmabufRegV1) -> Self;
}
```

#### `DmabufPresent` (struct)

```rust
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DmabufPresent {
    pub cmd: u32,
    pub buf_idx: u32,
    pub seq: u32,
    pub fps_x10: u32,
    pub meta_word: u32,
}

impl DmabufPresent {
    pub fn encode_right_edge_luma(avg_y: u8) -> u32;
    pub fn encode_camera_signal(state: CameraSignalState) -> u32;
    pub fn right_edge_luma(&self) -> Option<u8>;
    pub fn camera_signal_state(&self) -> Option<CameraSignalState>;
}
```

#### `DmabufStop` (struct)

```rust
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DmabufStop {
    pub cmd: u32,
}
```

#### `DmabufRelease` (struct)

```rust
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DmabufRelease {
    pub cmd: u32,
    pub buf_idx: u32,
}

impl DmabufRelease {
    pub const fn new(buf_idx: u32) -> Self;
}
```

#### `DmabufEvent` (enum)

```rust
/// Decoded zero-copy DMABUF IPC event from `/run/mzd/camera.sock` or `/run/mzd/video.sock`.
#[derive(Debug, PartialEq, Eq)]
pub enum DmabufEvent {
    Registered { info: DmabufRegV2, fds: Vec<RawFd> },
    Present(DmabufPresent),
    Stopped,
}
```


### `mzd_protocol::display_shm` (`sdk/crates/mzd-protocol/src/display_shm.rs`)

```rust
/// Little-endian magic `"MZDF"` (`0x4644_5A4D`).
pub const DISPLAY_SHM_MAGIC: u32 = u32::from_le_bytes(*b"MZDF");
pub const DISPLAY_SHM_VERSION: u16 = 1;
pub const DISPLAY_SHM_HEADER_SIZE: u16 = 64;
/// Fixed Mazda Connect Gen-1 display geometry (`800×480`).
pub const DISPLAY_SHM_WIDTH: u32 = 800;
pub const DISPLAY_SHM_HEIGHT: u32 = 480;
pub const DISPLAY_SHM_STRIDE_BYTES: u32 = DISPLAY_SHM_WIDTH * 4;
/// Pixel format: `0x00RRGGBB` little-endian (`[B, G, R, X]`).
pub const DISPLAY_PIXFMT_XRGB8888: u32 = 1;
/// Pixel format: packed `[R, G, B, A]` bytes.
pub const DISPLAY_PIXFMT_RGBA8888: u32 = 2;
/// Page-aligned offset of framebuffer slot 0.
pub const DISPLAY_SHM_SLOT0_OFFSET: usize = 4096;
/// Byte size of one `800×480×4` framebuffer slot (`1,536,000 B` = exact `375 × 4096 B` pages).
pub const DISPLAY_SHM_SLOT_STRIDE_BYTES: usize;
/// Total `display.shm` mapping size (`4096 + 2 * 1,536,000 = 3,076,096 B`).
pub const DISPLAY_SHM_TOTAL_BYTES: usize;
/// Pixel count of one `800×480` framebuffer (`384,000` pixels).
pub const DISPLAY_SHM_PIXEL_COUNT: usize;
```

#### `DisplayShmHeader` (struct)

```rust
/// Exact 64-byte C-ABI header at byte offset `0` of `$MZD_SIM_DISPLAY_SHM`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayShmHeader {
    pub magic: u32,
    pub version: u16,
    pub size_bytes: u16,
    /// Monotonic even/odd seqlock frame counter (`0` = no Guest frame presented yet;
    pub seq: u32,
    pub flags: u32,
    pub width: u32,
    pub height: u32,
    pub stride_bytes: u32,
    pub pixel_format: u32,
    pub active_slot: u32,
    pub slot_stride_bytes: u32,
    pub _reserved: [u8; 24],
}
// impl Default for DisplayShmHeader

impl DisplayShmHeader {
    /// Validate magic, version, header size, geometry, pixel format, and slot index.
    pub fn is_valid(&self) -> bool;
}
```

#### `DisplayShmHost` (struct)

```rust
/// Host-side (`mzd-vm`) owner / reader for `$MZD_SIM_DISPLAY_SHM`.
pub struct DisplayShmHost {
    /* private fields */
}

impl DisplayShmHost {
    /// Create and initialize `<run_dir>/display.shm` (`O_NOFOLLOW`, `0660`, zeroed slots).
    pub fn create(path: &Path) -> io::Result<Self>;
    /// Open an existing `display.shm` strictly read-only (`O_NOFOLLOW`, validated size & magic).
    pub fn open_readonly(path: &Path) -> io::Result<Self>;
    /// Read a consistent snapshot of the 64-byte [`DisplayShmHeader`].
    pub fn read_header(&self) -> Option<DisplayShmHeader>;
    /// Return the current published frame sequence number (`0` if no Guest frame presented yet).
    pub fn current_seq(&self) -> u32;
    /// Copy the latest consistent `800×480` Guest frame into `dst_xrgb` (`0x00RRGGBB` pixels).
    pub fn read_latest_xrgb(&self, dst_xrgb: &mut [u32]) -> Option<u32>;
}
```

#### `DisplayShmGuest` (struct)

```rust
/// Guest-side (`hello-cmu` / custom OS) writer for `$MZD_SIM_DISPLAY_SHM`.
pub struct DisplayShmGuest {
    /* private fields */
}

impl DisplayShmGuest {
    /// Open `$MZD_SIM_DISPLAY_SHM` if set and non-empty; returns `Ok(None)` on real car hardware.
    pub fn open_from_env() -> io::Result<Option<Self>>;
    /// Open a specific `display.shm` path read-write (`O_NOFOLLOW`, validated size & header).
    pub fn open(path: &Path) -> io::Result<Self>;
    /// Return the currently inactive back-buffer slot index (`0` or `1`).
    pub fn back_slot(&self) -> usize;
    /// Present an `800×480` `XRGB8888` (`0x00RRGGBB`) pixel slice into the back slot and flip
    pub fn present_xrgb8888(&mut self, pixels: &[u32]) -> io::Result<u32>;
    /// Present an `800×480` `RGBA8888` (`[R, G, B, A]`) byte slice into the back slot and flip
    pub fn present_rgba8888(&mut self, bytes: &[u8]) -> io::Result<u32>;
}
```


### `mzd_protocol::time_helper` (`sdk/crates/mzd-protocol/src/time_helper.rs`)

```rust
/// Default optional source priority for [`TimePolicyTracker`]:
pub const DEFAULT_TIME_PRIORITY: &[ClockSourceId];
/// Maximum forward Mazda BCM `GlobalRealTime` delta accepted by [`GlobalRealTimeAnchor`]
pub const GRT_MAX_FORWARD_DELTA_DS: u32 = i32::MAX as u32;
```

#### `ClockSourceId` (enum)

```rust
/// Source identifier for the optional Guest-side [`TimePolicyTracker`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ClockSourceId {
    Gnss,
    Phone,
    Rtc,
    VehicleBus,
    Manual,
    Sim,
    Unknown,
    Custom(u8),
}
```

#### `ClockSample` (struct)

```rust
/// Normalized time observation from any source (Layer-1 `EvtTimeObservation`, `cprxd`, or manual).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockSample {
    pub source: ClockSourceId,
    pub valid: bool,
    pub observed_mono_ms: u64,
    pub utc_ms: Option<i64>,
    pub utc_offset_min: Option<i16>,
    pub dst_offset_min: Option<i16>,
    pub uncertainty_ms: Option<u32>,
}

impl ClockSample {
    /// Age of this observation in monotonic milliseconds.
    pub const fn age_ms(&self, now_mono_ms: u64) -> u64;
    /// Project this sample's UTC timestamp forward to `now_mono_ms` using monotonic elapsed time.
    pub fn projected_utc_ms(&self, now_mono_ms: u64) -> Option<i64>;
}
```

#### `BestTimeSelection` (struct)

```rust
/// Selected best time produced by [`TimePolicyTracker::select_best`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BestTimeSelection {
    pub source: ClockSourceId,
    pub projected_utc_ms: i64,
    pub utc_offset_min: Option<i16>,
    pub dst_offset_min: Option<i16>,
    pub uncertainty_ms: Option<u32>,
    pub age_ms: u64,
}
```

#### `TimePolicyTracker` (struct)

```rust
/// Optional Guest-side convenience tracker implementing a customizable priority + freshness policy.
#[derive(Debug, Clone)]
pub struct TimePolicyTracker {
    /* private fields */
}
// impl Default for TimePolicyTracker

impl TimePolicyTracker {
    pub fn new(priority: Vec<ClockSourceId>, max_age_ms: u64) -> Self;
    /// Record or invalidate an observation from any source.
    pub fn update(&mut self, sample: impl Into<ClockSample>);
    /// Inspect the latest raw sample stored for `source`, if valid.
    pub fn get(&self, source: ClockSourceId) -> Option<&ClockSample>;
    /// Select the highest-priority valid fresh time source at `now_mono_ms`, projecting its
    pub fn select_best(&self, now_mono_ms: u64) -> Option<BestTimeSelection>;
}
```

#### `GlobalRealTimeAnchor` (struct)

```rust
/// Optional Guest-side offline clock anchor pairing a trusted UTC timestamp (`anchor_utc_ms`,
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GlobalRealTimeAnchor {
    pub anchor_utc_ms: i64,
    pub anchor_grt_ds: u32,
}

impl GlobalRealTimeAnchor {
    /// Construct a new anchor, returning `None` if `anchor_grt_ds` is the `0xFFFF_FFFF` SNA sentinel.
    pub const fn new(anchor_utc_ms: i64, anchor_grt_ds: u32) -> Option<Self>;
    /// Construct an anchor directly from an [`VehicleClockEvent`] and the UTC timestamp
    pub const fn from_clock_event(anchor_utc_ms: i64, clock: &VehicleClockEvent) -> Option<Self>;
    /// Reconstruct UTC epoch milliseconds from a live `GlobalRealTime` reading (`0.1 s/LSB`).
    pub const fn reconstruct_utc_ms(&self, current_grt_ds: u32) -> Option<i64>;
    /// Reconstruct a [`TimeObservation`] (`TimeSource::VehicleBus`) from a live
    pub const fn reconstruct_time_observation(&self, clock: &VehicleClockEvent, uncertainty_ms: u32) -> Option<TimeObservation>;
}
```

#### Free Functions

```rust
/// Convert signed Unix epoch milliseconds to POSIX `(tv_sec, tv_nsec)` with `0 <= tv_nsec < 1e9`,
pub fn utc_ms_to_timespec_parts(utc_ms: i64) -> Result<(i64, i64), io::Error>;
/// Set the Linux system wall clock (`CLOCK_REALTIME`) directly via standard `clock_settime(2)`.
#[cfg(target_os = "linux")]
pub fn set_system_clock_utc_ms(utc_ms: i64) -> io::Result<()>;
/// Non-Linux host stub (returns `Unsupported`; real `clock_settime` runs on Linux targets).
#[cfg(not(target_os = "linux"))]
pub fn set_system_clock_utc_ms(_utc_ms: i64) -> io::Result<()>;
```


### `mzd_protocol::tlv` (`sdk/crates/mzd-protocol/src/tlv.rs`)

```rust
/// Fixed 4-byte TLV header size (`tag: u16 LE` + `len: u16 LE`).
pub const TLV_HDR_LEN: usize = 4;
```

#### `TlvError` (enum)

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TlvError {
    Truncated,
    Overflow,
    InvalidUtf8,
}
```

#### `TlvIter` (struct)

```rust
/// Zero-allocation iterator over 4-byte-aligned TLV attributes.
#[derive(Clone, Copy)]
pub struct TlvIter<'a> {
    /* private fields */
}

impl TlvIter {
    pub const fn new(bytes: &'a [u8]) -> Self;
}
```

#### Free Functions

```rust
/// Round `len` up to the next 4-byte boundary (`NLA_ALIGNTO = 4`).
pub const fn align4(len: usize) -> usize;
/// Append one 4-byte-aligned TLV attribute (`[tag: u16 LE][len: u16 LE][val][0..3 zero pad]`).
pub fn push_tlv(buf: &mut Vec<u8>, tag: u16, val: &[u8]) -> Result<(), TlvError>;
/// Append a UTF-8 string TLV attribute.
pub fn push_tlv_str(buf: &mut Vec<u8>, tag: u16, s: &str) -> Result<(), TlvError>;
/// Append a `u32` little-endian TLV attribute.
pub fn push_tlv_u32(buf: &mut Vec<u8>, tag: u16, v: u32) -> Result<(), TlvError>;
/// Append a `u64` little-endian TLV attribute.
pub fn push_tlv_u64(buf: &mut Vec<u8>, tag: u16, v: u64) -> Result<(), TlvError>;
/// Decode a UTF-8 string slice from a TLV value.
pub fn tlv_as_str(val: &[u8]) -> Result<&str, TlvError>;
```


### `mzd_protocol::catalog` (`sdk/crates/mzd-protocol/src/catalog.rs`)

```rust
/// Ordered list of every human capability row (100% exhaustive against [`CapabilityId`]).
pub const ALL_CAPABILITIES: &[CapabilityId];
pub const ALL_STATE_SHM_FIELDS: &[StateShmField];
pub const ALL_STATE_SHM_FLAGS: &[StateShmFlag];
/// Every [`HalOpcode`] in ascending wire-opcode order (verified against `0..=0xFFFF` in unit tests).
pub const ALL_HAL_OPCODES: &[HalOpcode];
pub const ALL_AUDIO_EQ_PARAMS: &[AudioEqParam];
pub const ALL_VEHICLE_SETTING_KEYS: &[VehicleSettingKey];
```

#### `CapabilityDomain` (enum)

```rust
/// Human-facing capability chapter (organized by what a Mazda owner or OS builder cares about).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CapabilityDomain {
    ScreenAndCamera,
    ControlsAndTouch,
    AudioAndRadio,
    CarDataAndSettings,
    PowerAndStorage,
    WirelessAndCarPlay,
    StillDecodingAndLimits,
}

impl CapabilityDomain {
    pub const ALL: &'static [Self];
    pub const fn chapter_num(self) -> &'static str;
    pub const fn title(self) -> &'static str;
    pub const fn slug(self) -> &'static str;
    pub const fn summary(self) -> &'static str;
}
```

#### `CapabilityDirection` (enum)

```rust
/// Direction of communication between the car (Layer 1) and the Guest OS (Layer 2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CapabilityDirection {
    /// Polled snapshot readable by the Guest (`state.shm`).
    CarToOsRead,
    /// Asynchronous push event delivered to the Guest (`input.sock`, `hal.sock`, `camera.sock`).
    CarToOsEvent,
    /// Command or media payload written by the Guest (`hal.sock`, `vpu-stream.sock`, DRM).
    OsToCarWrite,
    /// Both car-to-OS observations/events and OS-to-car commands.
    Bidirectional,
}

impl CapabilityDirection {
    pub const fn markdown_label(self) -> &'static str;
    pub const fn human_arrow(self) -> &'static str;
    pub const fn direction_tooltip(self) -> &'static str;
    pub const fn site_chip(self) -> &'static str;
}
```

#### `VerificationStatus` (enum)

```rust
/// Honest 5-tier verification status (Design Principle #6: "Be explicit about what's proven").
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VerificationStatus {
    /// Proven on real Mazda Connect Gen-1 car hardware with an in-repo trace/test receipt.
    VerifiedOnCar,
    /// Proven on real Mazda Connect Gen-1 bench CMU silicon (no vehicle CAN/BCM) with in-repo evidence.
    VerifiedOnBench,
    /// Implemented in `mzd-vm` only; not yet confirmed on car or bench hardware.
    SimulatorOnly,
    /// Known to exist in Stock Mazda Connect firmware, not yet decoded or wired in `mzd-kit`.
    KnownInStockNotDecoded,
    /// Physically impossible or permanently disallowed by zero-brick invariants on Gen-1 hardware.
    NotPossibleOnGen1,
}

impl VerificationStatus {
    pub const ALL: &'static [Self];
    pub const fn label(self) -> &'static str;
    pub const fn short_label(self) -> &'static str;
    pub const fn filter_key(self) -> &'static str;
    pub const fn requires_evidence(self) -> bool;
    pub const fn is_gap(self) -> bool;
}
```

#### `VerificationEvidence` (struct)

```rust
/// In-repo trace replay, unit test, or hardware driver receipt backing a verified status claim.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct VerificationEvidence {
    /// Path relative to the repository root (e.g. `"mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs"`).
    pub file: &'static str,
    /// Exact symbol or test function signature present in `file`.
    pub symbol: &'static str,
}
```

#### `WireRef` (enum)

```rust
/// Typed link from a human capability row down to the wire spec, companion guide, or issue.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WireRef {
    /// Anchor inside `docs/PROTOCOL_V1.md` and the `#view-api` tab of `docs/site/index.html`.
    Protocol { label: &'static str, protocol_anchor: &'static str, site_anchor: &'static str },
    /// Companion guide relative to `docs/` (with optional site anchor).
    Doc { label: &'static str, doc_rel_path: &'static str, site_anchor: Option<&'static str> },
    /// GitHub tracking issue in `OpenMZD/mzd-kit`.
    Issue { label: &'static str, number: u32 },
}
```

#### `CapabilityId` (enum)

```rust
/// Stable identifier for every human-readable row in [`ALL_CAPABILITIES`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CapabilityId {
    DisplayDirectDrm,
    DisplayBacklightControl,
    DisplayDrmFailoverHandover,
    DisplaySimFramebuffer,
    DisplayHeavyMultiPassCompositing,
    InputLvdsTouch,
    InputCommanderAndButtons,
    InputVolumeKnobAndSwc,
    InputEscapeHatchChord,
    AudioVolumeAndMute,
    AudioFocusAndMicBias,
    AudioBoseEq,
    RadioTuneAndSeek,
    RadioTunerAndRdsStatus,
    CameraReverseInterlock,
    CameraLiveVideoStreams,
    CameraBenchTestPattern,
    TelemetryVehicleSpeed,
    TelemetryIlluminationDimmer,
    TelemetrySteeringAngle,
    TelemetryGearAndParkingBrake,
    TelemetryPowertrainAndOdometer,
    TelemetryVehicleCapabilities,
    TelemetryDriverKeyIdentity,
    TelemetryBodyLightingWipers,
    TelemetrySafetyAndAdas,
    TelemetryParkingSensors,
    TelemetryVehicleDynamics,
    TelemetryVehicleWarnings,
    TelemetryUnmappedVipFrames,
    TelemetryWallClockAndGpsUtc,
    TelemetryCanMaintenanceReset,
    VehicleSettingsBcm,
    ActiveDrivingDisplayHud,
    PowerBatteryVoltage,
    PowerAccIgnitionAndQuiesce,
    PowerWatchdogAndReadiness,
    PowerDoorUnlockPrewake,
    RadioCoexSingleWriter,
    BluetoothPairingAndDevices,
    VideoCoda960Decode,
    CarPlaySidecarCprxd,
    ProtocolHandshakeAndAcks,
    StorageGuestPersistence,
    LifecycleStockRevertAndUpdate,
    DiagnosticsFlightRecorder,
    DiagnosticsSimInject,
    StorageProtectedInternalFlash,
}
```

#### `CapabilityEntry` (struct)

```rust
/// Human-readable capability catalog entry rendered into `docs/CAPABILITIES.md` and the docs site.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CapabilityEntry {
    pub id: CapabilityId,
    pub domain: CapabilityDomain,
    /// Crisp 2–4 word plain-English title (zero raw hex opcodes or env-var jargon).
    pub title: &'static str,
    pub direction: CapabilityDirection,
    pub status: VerificationStatus,
    /// 1–2 short plain-English sentences understandable by any curious Mazda owner.
    pub notes: &'static str,
    /// Concise wire/hardware note for developers & AI agents (collapsed by default on the web card,
    pub tech_note: &'static str,
    pub wire_ref: WireRef,
    pub evidence: Option<VerificationEvidence>,
    /// Optional executable `/run/mzd/*` scenario symbol in
    pub conformance_scenario: Option<&'static str>,
}
```

#### `StateShmField` (enum)

```rust
/// Every byte-exact field of `MzdStateShm` (`struct mzd_state_shm`, 64 bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StateShmField {
    Magic,
    Version,
    SizeBytes,
    Seq,
    Flags,
    MonoMs,
    BatteryMv,
    SpeedKphX10,
    SteeringDegX10,
    BacklightPct,
    ScrimAlpha,
    Volume,
    MaxVolume,
    ActiveStream,
    Gear,
    Ignition,
    CameraSigState,
    BootPhase,
    PowerPhase,
    DisplayPowerMode,
    Reserved,
}
```

#### `StateShmFieldMeta` (struct)

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StateShmFieldMeta {
    pub field: StateShmField,
    pub name: &'static str,
    pub offset: usize,
    pub size: usize,
    pub wire_type: &'static str,
    pub meaning: &'static str,
    /// `None` only for `_reserved` bytes.
    pub capability: Option<CapabilityId>,
}
```

#### `StateShmFlag` (enum)

```rust
/// Every defined bit in `MzdStateShm::flags` (`MzdFlags::*`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StateShmFlag {
    ReverseGpio,
    ReverseVip,
    ReverseActive,
    AccOn,
    StealthDark,
    NightMode,
    ScreenOff,
    Muted,
    BoseAmp,
    DrmFailover,
    PrewakeActive,
    Quiescing,
    HalReady,
    ParkingBrake,
    Ducked,
    CameraLocked,
    GuestReady,
    BtPairingActive,
    CrashRecovery,
    PowerHoldActive,
    BatteryFresh,
    LiveUsb,
    HasDisplayPowerMode,
    HasAudioOutputReady,
    AudioOutputReady,
}
```

#### `StateShmFlagMeta` (struct)

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StateShmFlagMeta {
    pub flag: StateShmFlag,
    pub bit: u8,
    pub name: &'static str,
    pub note: Option<&'static str>,
    pub capability: CapabilityId,
}
```

#### `HalOpcodeMeta` (struct)

```rust
/// Wire & catalog metadata for every `/run/mzd/hal.sock` opcode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HalOpcodeMeta {
    pub opcode: HalOpcode,
    pub wire_name: &'static str,
    pub is_command: bool,
    /// Fixed size (for events) or fixed payload description (for commands) in `PROTOCOL_V1.md`.
    pub payload_spec: &'static str,
    /// Wire fields / optional TLVs (events) or semantics & safety guards (commands).
    pub wire_details: &'static str,
    /// Concise summary rendered in the docs site `#hal-sock` tables.
    pub site_brief: &'static str,
    pub capability: CapabilityId,
}
```

#### `AudioEqParamMeta` (struct)

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioEqParamMeta {
    pub param: AudioEqParam,
    pub name: &'static str,
    pub range_str: &'static str,
    pub default_val: i8,
    pub hardware_scope: &'static str,
    pub vip_pid: &'static str,
}
```

#### `VehicleSettingKeyMeta` (struct)

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VehicleSettingKeyMeta {
    pub key: VehicleSettingKey,
    pub enum_and_key: &'static str,
    pub value_kind_str: &'static str,
    pub meaning: &'static str,
}
```

#### Free Functions

```rust
/// Return the canonical [`CapabilityEntry`] for any [`CapabilityId`] (exhaustive match).
pub const fn capability_entry(id: CapabilityId) -> CapabilityEntry;
pub const fn state_shm_field_meta(field: StateShmField) -> StateShmFieldMeta;
pub const fn state_shm_flag_meta(flag: StateShmFlag) -> StateShmFlagMeta;
pub const fn input_kind_capability(kind: InputKind) -> CapabilityId;
pub const fn rotary_id_capability(id: RotaryId) -> CapabilityId;
pub const fn car_key_capability(key: CarKey) -> CapabilityId;
/// Exhaustive compile-time map from every [`HalEvent`] variant to its [`HalOpcode`].
pub const fn hal_event_opcode(ev: &HalEvent) -> HalOpcode;
/// Exhaustive compile-time map from every [`HalCommand`] variant to its [`HalOpcode`].
pub const fn hal_command_opcode(cmd: &HalCommand) -> HalOpcode;
/// Exhaustive metadata lookup for every [`HalOpcode`] (compile error if any variant is missing).
pub const fn hal_opcode_meta(op: HalOpcode) -> HalOpcodeMeta;
pub const fn audio_eq_param_meta(param: AudioEqParam) -> AudioEqParamMeta;
pub const fn vehicle_setting_key_meta(key: VehicleSettingKey) -> VehicleSettingKeyMeta;
```
<!-- generated:rust-sdk-mzd-protocol:end -->

---

## 3. `mzd-display` API Reference

<!-- generated:rust-sdk-mzd-display:start -->
> Extracted directly from `sdk/crates/mzd-display/src/` by `cargo xtask docs`. All primary types and constants are re-exported at the `mzd_display` crate root unless nested under a submodule.

### `mzd_display::display` (`sdk/crates/mzd-display/src/display/`)

#### `Display` (struct)

```rust
/// Pure 2D CPU framebuffer display surface (`800×480` on Mazda Connect Gen-1).
pub struct Display {
    /* private fields */
}
// impl DrmMasterControl for Display

impl Display {
    /// Auto-detect and open the active display surface.
    pub fn open() -> Result<Self, DisplayError>;
    /// Explicitly open a `mzd-vm` `$MZD_SIM_DISPLAY_SHM` framebuffer at `path`.
    pub fn open_sim_shm(path: &Path) -> Result<Self, DisplayError>;
    /// Explicitly open a Linux DRM/KMS device node (e.g. `/dev/dri/card1`) using pure `libc`
    #[cfg(target_os = "linux")]
    pub fn open_drm_path(path: &Path) -> Result<Self, DisplayError>;
    /// Active display width in pixels (`800` on Mazda Connect Gen-1 & `mzd-vm`).
    pub fn width(&self) -> u32;
    /// Active display height in pixels (`480` on Mazda Connect Gen-1 & `mzd-vm`).
    pub fn height(&self) -> u32;
    /// Active transport backend ([`DisplayBackendKind::SimShm`] or [`DisplayBackendKind::DrmKms`]).
    pub fn backend(&self) -> DisplayBackendKind;
    /// Underlying device or shared-memory file path.
    pub fn device_path(&self) -> &Path;
    /// Raw Linux DRM file descriptor, or `None` when running on `$MZD_SIM_DISPLAY_SHM`.
    pub fn drm_fd(&self) -> Option<RawFd>;
    /// Returns `true` while this display holds DRM master (i.e. not yielded via `drop_master()`).
    pub fn is_master(&self) -> bool;
    /// Present a `width() * height()` slice of `XRGB8888` (`0x00RRGGBB`) pixels (accepts
    pub fn present_xrgb8888(&mut self, pixels: &[u32]) -> Result<(), DisplayError>;
    /// Present a `width() * height() * 4` byte slice of packed `RGBA8888` (`[R, G, B, A]`) pixels.
    pub fn present_rgba8888(&mut self, bytes: &[u8]) -> Result<(), DisplayError>;
    /// Relinquish DRM master cleanly (e.g. upon `EvtYieldDrmMaster` before replying
    pub fn drop_master(&mut self) -> Result<(), DisplayError>;
    /// Reclaim DRM master after `mzdd` finishes Reverse failover and `CmdClaimDrmMaster`
    pub fn reclaim_master(&mut self) -> Result<(), DisplayError>;
}
```


### `mzd_display::gl` (`sdk/crates/mzd-display/src/gl/`)

> Gated by `#[cfg(feature = "gl")]`.

#### `GlConfig` (struct)

```rust
/// Configuration for [`GlDisplay::open_with_config`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GlConfig {
    /// Minimum depth buffer bits (`0`, `16`, or `24`; default `0` for 2D/UI compositors).
    pub depth_bits: u8,
    /// Minimum stencil buffer bits (`0` or `8`; default `0`).
    pub stencil_bits: u8,
}

impl GlConfig {
    /// Validate requested attachment bit depths fail-closed before touching EGL/CGL.
    pub fn validate(&self) -> Result<(), DisplayError>;
}
```

#### `GlDisplay` (struct)

```rust
/// Zero-opinion, 60 fps OpenGL ES 2.0 / GL surface for Mazda Connect Gen-1 and `mzd-vm`.
pub struct GlDisplay {
    /* private fields */
}
// impl DrmMasterControl for GlDisplay

impl GlDisplay {
    /// Auto-detect and open the active GL surface with default [`GlConfig`] (`depth_bits = 0`,
    pub fn open() -> Result<Self, DisplayError>;
    /// Auto-detect and open the active GL surface with explicit [`GlConfig`]
    pub fn open_with_config(config: GlConfig) -> Result<Self, DisplayError>;
    /// Explicitly open an offscreen GL surface presenting into a `mzd-vm` `display.shm` at `path`.
    pub fn open_sim_shm(path: &Path, config: GlConfig) -> Result<Self, DisplayError>;
    /// Explicitly open a Linux DRM/KMS + GBM + EGL/GLES 2.0 surface on `card_path`
    #[cfg(target_os = "linux")]
    pub fn open_drm_path(card_path: &Path, config: GlConfig) -> Result<Self, DisplayError>;
    /// Active surface width in pixels (`800` on Mazda Connect Gen-1 & `mzd-vm`).
    pub fn width(&self) -> u32;
    /// Active surface height in pixels (`480` on Mazda Connect Gen-1 & `mzd-vm`).
    pub fn height(&self) -> u32;
    /// Active transport backend ([`DisplayBackendKind::SimShm`] or [`DisplayBackendKind::DrmKms`]).
    pub fn backend(&self) -> DisplayBackendKind;
    /// Underlying DRM device node path or `display.shm` path.
    pub fn device_path(&self) -> &Path;
    /// Human-readable GL/EGL/CGL renderer identification string.
    pub fn renderer_info(&self) -> &str;
    /// `true` when the active context is OpenGL ES 2.0 (Linux DRM/EGL & Linux surfaceless EGL);
    pub fn is_gles(&self) -> bool;
    /// Target OpenGL framebuffer object handle for final frame output.
    pub fn default_framebuffer(&self) -> u32;
    /// Returns `true` while DRM master is held (not yielded via [`Self::drop_master`]).
    pub fn is_master(&self) -> bool;
    /// Returns `true` while an asynchronous kernel `drmModePageFlip` is in flight.
    pub fn is_flip_pending(&self) -> bool;
    /// Raw Linux DRM master file descriptor for unified `poll()` event loops (input + HAL + VSync)
    pub fn drm_fd(&self) -> Option<RawFd>;
    /// Raw initialized `EGLDisplay` handle (`*mut c_void`) for zero-copy `mzd-dmabuf-egl`
    pub fn egl_display(&self) -> Option<*mut c_void>;
    /// Raw `gbm_device*` handle (`*mut c_void`) on Linux DRM/GBM, or `None` under `mzd-vm`.
    pub fn gbm_device(&self) -> Option<*mut c_void>;
    /// Resolve an OpenGL ES 2.0 / OpenGL / EGL function pointer by name.
    pub fn get_proc_address(&self, name: &str) -> *const c_void;
    /// Make this display's GL context current on the calling thread and bind
    pub fn make_current(&mut self) -> Result<(), DisplayError>;
    /// Submit the rendered frame without blocking on hardware VSync.
    pub fn begin_flip(&mut self) -> Result<FlipSubmission, DisplayError>;
    /// Non-blocking check for completion of an in-flight [`Self::begin_flip`].
    pub fn poll_flip(&mut self) -> Result<Option<SwapTelemetry>, DisplayError>;
    /// Bounded blocking wait (up to `timeout`) for an in-flight [`Self::begin_flip`] to complete.
    pub fn wait_flip(&mut self, timeout: Duration) -> Result<Option<SwapTelemetry>, DisplayError>;
    /// Convenience synchronous frame presentation (`begin_flip()` + bounded `100 ms` VSync wait).
    pub fn swap_buffers(&mut self) -> Result<SwapTelemetry, DisplayError>;
    /// Relinquish DRM master cleanly (e.g. on `EvtYieldDrmMaster` before replying `CmdDrmYielded`
    pub fn drop_master(&mut self) -> Result<(), DisplayError>;
    /// Reclaim DRM master after `mzdd` finishes Reverse failover and `CmdClaimDrmMaster`
    pub fn reclaim_master(&mut self) -> Result<(), DisplayError>;
    /// Returns `true` iff hardware zero-GPU atomic overlay scanout (e.g. i.MX6Q IPU1 `DP-FG`
    pub fn supports_direct_overlay(&self) -> bool;
    /// Returns `true` while the hardware overlay plane (`DP-FG`) is actively scanning out (or
    pub fn is_direct_overlay_active(&self) -> bool;
    /// Import a pool of DMABUF slots ONCE (`DRM_IOCTL_PRIME_FD_TO_HANDLE` + `drmModeAddFB2`) for
    pub fn register_direct_overlay_pool(&mut self, slots: &[DirectOverlaySlotDesc]) -> Result<bool, DisplayError>;
    /// Synchronously disable any active hardware overlay plane (`FB_ID = 0, CRTC_ID = 0`) and
    pub fn clear_direct_overlay_pool(&mut self);
    /// Submit a zero-GPU asynchronous atomic flip of the hardware overlay plane (`DP-FG`) to the
    pub fn begin_direct_overlay_flip(&mut self, slot_index: usize) -> Result<FlipSubmission, DisplayError>;
}
```


### `mzd_display::yield_ctrl` (`sdk/crates/mzd-display/src/yield_ctrl/`)

#### `DrmMasterControl` (trait)

```rust
/// Common DRM master handover interface implemented by both [`crate::Display`] and
pub trait DrmMasterControl {
    /// Returns `true` while this display surface currently holds DRM master.
    fn is_master(&self) -> bool;
    /// Relinquish DRM master cleanly upon `EvtYieldDrmMaster` (idempotent if already dropped).
    fn drop_master(&mut self) -> Result<(), DisplayError>;
    /// Reclaim DRM master after Layer 1 ACKs `CmdClaimDrmMaster` `Ok` (idempotent if already held).
    fn reclaim_master(&mut self) -> Result<(), DisplayError>;
}
```

#### `CooperativeDrmYield` (struct)

```rust
/// Reusable, zero-allocation cooperative DRM yield/reclaim state machine for `CAP_REVERSE_RENDER = 0`
#[derive(Debug, Clone, Copy)]
pub struct CooperativeDrmYield {
    /* private fields */
}
// impl Default for CooperativeDrmYield

impl CooperativeDrmYield {
    /// Create a new controller starting in the DRM-master-held state (`is_yielded() == false`).
    pub const fn new() -> Self;
    /// Create a controller starting in the already-yielded state (`is_yielded() == true`),
    pub fn new_yielded() -> Self;
    /// Create a controller initialized from startup `state.shm` and `display.is_master()`.
    pub fn for_startup<D: DrmMasterControl>(snap: &MzdStateShm, display: &D) -> Self;
    /// Returns `true` while DRM master is yielded or reclaim is still in flight.
    pub const fn is_yielded(&self) -> bool;
    /// Handle an incoming `HalEvent::YieldDrmMaster`: drops DRM master on `display` and sends
    pub fn on_yield_requested<D: DrmMasterControl>(&mut self, display: &mut D, hal: &HalClient, cmd_id: u32) -> Result<(), DisplayError>;
    /// Poll `state.shm` to request `HalCommand::ClaimDrmMaster` once Layer 1 clears both
    pub fn poll_reclaim<D: DrmMasterControl>(&mut self, snap: &MzdStateShm, display: &mut D, hal: &HalClient, cmd_id: u32) -> Result<bool, DisplayError>;
    /// Process an incoming `HalFrame::Ack { id, ack }`.
    pub fn on_ack<D: DrmMasterControl>(&mut self, id: u32, ack: &HalAck, display: &mut D) -> Result<bool, DisplayError>;
}
```


### `mzd_display::drm_common` (`sdk/crates/mzd-display/src/drm_common.rs`)

```rust
/// Native Mazda Connect Gen-1 7" LVDS panel width (`800` px).
pub const DEFAULT_WIDTH: u32 = mzd_protocol::DISPLAY_SHM_WIDTH;
/// Native Mazda Connect Gen-1 7" LVDS panel height (`480` px).
pub const DEFAULT_HEIGHT: u32 = mzd_protocol::DISPLAY_SHM_HEIGHT;
/// Pixel count of one `800×480` framebuffer (`384,000` pixels).
pub const PIXEL_COUNT: usize = mzd_protocol::DISPLAY_SHM_PIXEL_COUNT;
/// FourCC code `'XR24'` (`DRM_FORMAT_XRGB8888` / `GBM_FORMAT_XRGB8888`).
pub const DRM_FORMAT_XRGB8888: u32 = 0x3432_5258;
/// FourCC code `'AR24'` (`DRM_FORMAT_ARGB8888` / `GBM_FORMAT_ARGB8888`).
pub const DRM_FORMAT_ARGB8888: u32 = 0x3432_5241;
/// FourCC code `'NV12'` (`DRM_FORMAT_NV12`, semi-planar YUV 4:2:0 linear).
pub const DRM_FORMAT_NV12: u32 = 0x3231_564e;
/// VSync miss threshold in microseconds (Mazda 7" LVDS runs at `60.011 Hz` = `16,664 us` nominal).
pub const VSYNC_MISS_THRESHOLD_US: u64 = 17_500;
```

#### `DirectOverlaySlotDesc` (struct)

```rust
/// Single-plane or multi-plane DMABUF slot descriptor for zero-GPU KMS overlay scanout
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirectOverlaySlotDesc {
    /// Borrowed DMABUF file descriptor (read strictly during registration).
    pub dmabuf_fd: RawFd,
    /// Active frame width in pixels (e.g. `800`).
    pub width: u32,
    /// Active frame height in pixels (e.g. `480`).
    pub height: u32,
    /// DRM FourCC code (e.g. [`DRM_FORMAT_NV12`]).
    pub fourcc: u32,
    /// Plane 0 (luma / packed RGB) stride in bytes (e.g. `800`).
    pub y_stride: u32,
    /// Plane 1 (interleaved UV chroma) byte offset (`0` for single-plane formats, `384_000` for `800×480` NV12).
    pub u_offset: u32,
    /// Plane 1 (chroma) stride in bytes (`0` for single-plane formats, `800` for `800×480` NV12).
    pub uv_stride: u32,
}
```

#### `PendingFlipKind` (enum)

```rust
/// Pending asynchronous KMS flip kind governing `PageFlipTracker` GBM BO release & `DP-FG` state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PendingFlipKind {
    None,
    /// Normal GLES primary-plane page flip (`overlay_active == false`).
    GlesPrimary,
    /// Zero-GPU `DP-FG` overlay-only atomic flip (Primary `front_bo` stays pinned!).
    OverlayOnly,
    /// Single atomic commit flipping Primary to a new GLES FB AND disabling `DP-FG` (`FB_ID=0`).
    GlesWithOverlayDisable,
}
```

#### `OverlayFlipState` (struct)

```rust
/// Pure-Rust state machine coordinating `DP-FG` atomic overlay activity with Primary GBM BO flips.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OverlayFlipState {
    /* private fields */
}

impl OverlayFlipState {
    pub const fn new() -> Self;
    pub const fn is_overlay_active(&self) -> bool;
    pub const fn pending_kind(&self) -> PendingFlipKind;
    pub fn on_gles_flip_submitted(&mut self);
    pub fn on_overlay_flip_submitted(&mut self);
    pub fn on_gles_exit_flip_submitted(&mut self);
    /// Complete the in-flight flip at kernel VSync.
    pub fn on_flip_completed(&mut self) -> bool;
    pub fn on_overlay_disabled_sync(&mut self);
    pub fn reset(&mut self);
}
```

#### `DisplayBackendKind` (enum)

```rust
/// Active display transport backend selected by `open()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayBackendKind {
    /// Host simulator ping-pong shared memory (`$MZD_SIM_DISPLAY_SHM`, exported by `mzd-vm`).
    SimShm,
    /// Real Linux DRM/KMS display node (`$MZD_DRM_DEVICE` or scanned `imx-drm` LVDS card).
    DrmKms,
}
```

#### `DrmCardProbe` (struct)

```rust
/// Candidate probe result for `/dev/dri/card0..=card7` KMS node selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrmCardProbe {
    pub card_index: usize,
    pub has_kms: bool,
    pub is_lvds: bool,
}
```

#### `SwapTelemetry` (struct)

```rust
/// Per-frame presentation timing telemetry returned by `poll_flip()` / `swap_buffers()`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SwapTelemetry {
    /// Elapsed microseconds between consecutive kernel VSync completions (or consecutive
    pub frame_delta_us: u64,
    /// `true` strictly when `frame_delta_us > VSYNC_MISS_THRESHOLD_US` (`17,500 us`).
    pub missed_vsync: bool,
    /// Elapsed microseconds spent submitting/waiting for GPU + VSync completion.
    pub gpu_wait_us: u64,
}
```

#### `FlipSubmission` (enum)

```rust
/// Result of a non-blocking [`crate::GlDisplay::begin_flip`] submission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlipSubmission {
    /// An asynchronous kernel `drmModePageFlip` is in flight. Poll `drm_fd()` for `POLLIN`
    Pending,
    /// Presentation completed synchronously (initial `drmModeSetCrtc`, CRTC recovery, or
    Completed(SwapTelemetry),
}
```

#### `PageFlipTracker` (struct)

```rust
/// Pure-Rust scanout BO ownership state machine for `drmModePageFlip` VSync flips.
#[derive(Debug, Clone, Copy)]
pub struct PageFlipTracker<B: Copy> {
    /* private fields */
}
// impl Default for PageFlipTracker

impl PageFlipTracker {
    pub const fn new() -> Self;
    pub const fn has_pending_flip(&self) -> bool;
    /// Record the initial `drmModeSetCrtc` scanout buffer (or first modeset after reclaim).
    pub fn on_initial_modeset(&mut self, bo: B) -> Option<B>;
    /// Record a BO submitted to `drmModePageFlip` (prior `front_bo` stays pinned until VSync).
    pub fn on_flip_submitted(&mut self, next_bo: B);
    /// Called ONLY after `drmHandleEvent` / `page_flip_handler` confirms kernel VSync latch.
    pub fn on_flip_completed(&mut self) -> Option<B>;
    /// Recovery path when `drmModePageFlip` fails immediately and `drmModeSetCrtc` takes over.
    pub fn on_set_crtc_recovery(&mut self, next_bo: B) -> Option<B>;
    /// Peek active `(front_bo, pending_bo)` handles without transferring ownership.
    pub const fn active_handles(&self) -> (Option<B>, Option<B>);
    /// Take both BOs during surface teardown so each locked GBM BO is released cleanly.
    pub fn take_all(&mut self) -> (Option<B>, Option<B>);
}
```

#### Free Functions

```rust
/// Validate a [`DirectOverlaySlotDesc`] and construct the 4-plane `(handles_mask, pitches, offsets)`
pub fn validate_direct_overlay_slot(desc: &DirectOverlaySlotDesc) -> Result<(usize, [u32; 4], [u32; 4]), &'static str>;
/// Deduplicate GEM handles imported for a direct overlay pool and exclude any handles currently
pub fn dedup_overlay_gem_handles(handles: &[u32], gbm_handles: &[u32]) -> Vec<u32>;
/// Select the best KMS `/dev/dri/cardN` index from probed cards (prefer connected LVDS,
pub fn select_kms_card(probes: &[DrmCardProbe]) -> Option<usize>;
/// Build a [`SwapTelemetry`] sample from frame delta and GPU/VSync wait microseconds.
pub fn compute_swap_telemetry(frame_delta_us: u64, gpu_wait_us: u64) -> SwapTelemetry;
```


### `mzd_display::error` (`sdk/crates/mzd-display/src/error.rs`)

#### `DisplayError` (enum)

```rust
/// Errors returned by [`crate::Display`] and [`crate::GlDisplay`] operations.
#[derive(Debug, thiserror::Error)]
pub enum DisplayError {
    /// No usable display backend was detected (`$MZD_SIM_DISPLAY_SHM` unset and no KMS DRM card).
    NoBackend(String),
    /// Invalid caller input (wrong framebuffer dimensions, invalid configuration, etc.).
    InvalidInput(String),
    /// Operating system I/O error (`open`, `ioctl`, `mmap`, `poll`).
    Io(#[from] io::Error),
    /// Display master was relinquished via `drop_master()` and has not yet been reclaimed.
    MasterDropped,
    /// A previous non-blocking VSync page flip is still pending; drain it via `poll_flip()`.
    FlipPending,
    /// Runtime dynamic library or symbol resolution failure (`libdrm`, `libgbm`, `libEGL`,
    LibraryLoad(String),
    /// DRM/KMS discovery, modesetting, dumb-buffer, or page-flip failure.
    Drm(String),
    /// GBM, EGL, CGL, or OpenGL context / framebuffer setup or presentation failure.
    Gl(String),
    /// Layer-1 `/run/mzd/hal.sock` protocol or socket error during cooperative DRM handover.
    Protocol(#[from] mzd_protocol::ProtocolError),
}
```
<!-- generated:rust-sdk-mzd-display:end -->

---

## 4. `mzd-dmabuf-egl` API Reference

<!-- generated:rust-sdk-mzd-dmabuf-egl:start -->
> Extracted directly from `sdk/crates/mzd-dmabuf-egl/src/` by `cargo xtask docs`. All primary types and constants are re-exported at the `mzd_dmabuf_egl` crate root unless nested under a submodule.

### `mzd_dmabuf_egl::stream` (`sdk/crates/mzd-dmabuf-egl/src/stream.rs`)

#### `BoundTextureFrame` (struct)

```rust
/// Metadata for a zero-copy DMABUF frame currently bound to a GLES 2.0 texture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoundTextureFrame {
    pub texture_id: u32,
    pub texture_target: TextureTarget,
    pub width: u32,
    pub height: u32,
    pub crop: CropRect,
    pub fourcc: u32,
    pub generation: u64,
    pub slot_index: u32,
    pub seq: u32,
    pub fps_x10: u32,
    pub right_edge_luma: Option<u8>,
    pub camera_signal_state: Option<CameraSignalState>,
}

impl BoundTextureFrame {
    /// Normalized crop `[u0, v0, u_scale, v_scale]` for top-down UV quads (`aUv.y = 0` at screen top).
    pub fn uv_crop_top_down(&self) -> [f32; 4];
    /// Normalized crop `[u0, v0 + v_scale, u_scale, -v_scale]` mapping top-down CODA960/IPU2
    pub fn uv_crop_bottom_up(&self) -> [f32; 4];
}
```

#### `StreamError` (enum)

```rust
/// Errors returned by [`DmabufTextureStream`].
#[derive(Debug, thiserror::Error)]
pub enum StreamError {
    Io(#[from] io::Error),
    Egl(#[from] EglImportError),
}
```

#### `DmabufTextureStream` (struct)

```rust
/// Zero-opinion DMABUF stream binding an L1 `camera.sock` or `video.sock` producer directly onto
pub struct DmabufTextureStream {
    /* private fields */
}

impl DmabufTextureStream {
    /// Connect non-blockingly to an L1-bound DMABUF socket (`video.sock` or `camera.sock`) and
    pub fn connect(sock_path: &Path, importer: EglDmabufImporter, texture_id: u32) -> Result<Self, StreamError>;
    /// Connect to `/run/mzd/video.sock` (`$MZD_VPU_VIDEO_SOCK` -> `$MZD_RUN_DIR/video.sock`).
    pub fn connect_video(importer: EglDmabufImporter, texture_id: u32) -> Result<Self, StreamError>;
    /// Connect to `/run/mzd/camera.sock` (`$MZD_CAM_SOCK` -> `$MZD_RUN_DIR/camera.sock`).
    pub fn connect_camera(importer: EglDmabufImporter, texture_id: u32) -> Result<Self, StreamError>;
    /// Create an initially disconnected stream that can call [`Self::reconnect`] when the L1
    pub fn new_disconnected(sock_path: PathBuf, importer: EglDmabufImporter, texture_id: u32) -> Result<Self, EglImportError>;
    /// Reconnect to the L1-bound socket after producer restart or initial lazy startup.
    pub fn reconnect(&mut self) -> io::Result<()>;
    /// Socket path targeted by this stream.
    pub fn sock_path(&self) -> &Path;
    /// Underlying socket FD for `poll()` / `epoll()` reactor integration.
    pub fn raw_fd(&self) -> Option<RawFd>;
    /// True while connected to the L1 producer.
    pub fn is_connected(&self) -> bool;
    /// True once at least one frame from the active pool has been bound to `texture_id`.
    pub fn has_bound_frame(&self) -> bool;
    /// Current monotonic pool generation (`0` before the first `REGISTER_BUFFERS`).
    pub fn generation(&self) -> u64;
    /// Registered plane geometry of the active DMABUF pool.
    pub fn geometry(&self) -> Option<DmabufGeometry>;
    /// Access the underlying [`EglDmabufImporter`] (e.g. to inspect modifier support or cache size).
    pub fn importer(&self) -> &EglDmabufImporter;
    /// Return the currently bound [`BoundTextureFrame`], if any.
    pub fn current_frame(&self) -> Option<BoundTextureFrame>;
    /// Non-blockingly drain queued IPC events from the L1 producer, bind the newest pending DMABUF
    pub fn poll_and_bind(&mut self) -> Result<Option<BoundTextureFrame>, StreamError>;
    /// Flush all superseded buffer indices back to the L1 producer (`DMABUF_CMD_RELEASE`).
    pub fn on_post_vsync_swap(&mut self) -> usize;
    /// Explicit generation-checked manual buffer release for custom non-double-buffered callers.
    pub fn release_frame(&mut self, generation: u64, slot_index: u32) -> bool;
    /// Destroy all EGLImages, send final `RELEASE`s, close all DMABUF FDs, and close the socket.
    pub fn detach(&mut self);
}
```


### `mzd_dmabuf_egl::egl` (`sdk/crates/mzd-dmabuf-egl/src/egl.rs`)

```rust
pub const EGL_NO_DISPLAY: EglDisplay = ptr::null_mut();
pub const EGL_NO_CONTEXT: EglContext = ptr::null_mut();
pub const EGL_NO_IMAGE_KHR: EglImageKhr = ptr::null_mut();
pub type EglDisplay = *mut c_void;
pub type EglContext = *mut c_void;
pub type EglClientBuffer = *mut c_void;
pub type EglImageKhr = *mut c_void;
pub type EglQueryStringFn = unsafe extern "C" fn(EglDisplay, i32) -> *const c_char;
pub type EglGetErrorFn = unsafe extern "C" fn() -> i32;
pub type EglCreateImageKhrFn = unsafe extern "C" fn(EglDisplay, EglContext, u32, EglClientBuffer, *const i32) -> EglImageKhr;
pub type EglDestroyImageKhrFn = unsafe extern "C" fn(EglDisplay, EglImageKhr) -> u32;
pub type GlEglImageTargetTexture2DOesFn = unsafe extern "C" fn(u32, EglImageKhr);
pub type GlGetIntegervFn = unsafe extern "C" fn(u32, *mut i32);
pub type GlActiveTextureFn = unsafe extern "C" fn(u32);
pub type GlBindTextureFn = unsafe extern "C" fn(u32, u32);
pub type GlTexParameteriFn = unsafe extern "C" fn(u32, u32, i32);
```

#### `EglGlesProcs` (struct)

```rust
/// Minimal EGL + GLES 2.0 function pointer table required for zero-copy DMABUF texture import.
#[derive(Clone, Copy)]
pub struct EglGlesProcs {
    pub egl_query_string: EglQueryStringFn,
    pub egl_get_error: EglGetErrorFn,
    pub egl_create_image_khr: EglCreateImageKhrFn,
    pub egl_destroy_image_khr: EglDestroyImageKhrFn,
    pub gl_egl_image_target_texture2d_oes: GlEglImageTargetTexture2DOesFn,
    pub gl_get_integerv: GlGetIntegervFn,
    pub gl_active_texture: GlActiveTextureFn,
    pub gl_bind_texture: GlBindTextureFn,
    pub gl_tex_parameteri: GlTexParameteriFn,
}
```

#### `EglImportError` (enum)

```rust
/// Errors produced during EGL DMABUF importer setup or frame binding.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EglImportError {
    NoDisplay,
    MissingExtension(&'static str),
    SymbolLoad(String),
    InvalidTextureId,
    InvalidAttribs(#[from] AttribError),
    CreateImageFailed { dmabuf_fd: i32, width: u32, height: u32, fourcc: u32, egl_error: i32 },
}
```

#### `EglDmabufImporter` (struct)

```rust
/// Vivante GC2000-tuned zero-copy `EGLImageKHR` cache and GLES 2.0 texture binder.
pub struct EglDmabufImporter {
    /* private fields */
}

impl EglDmabufImporter {
    /// Construct from an existing `EGLDisplay` and pre-resolved EGL/GLES2 function pointers.
    pub unsafe fn from_procs(display: EglDisplay, procs: EglGlesProcs) -> Result<Self, EglImportError>;
    /// Construct on Linux for an explicit `EGLDisplay` by dynamically loading `libEGL.so.1` and
    #[cfg(target_os = "linux")]
    pub unsafe fn for_display(display: EglDisplay) -> Result<Self, EglImportError>;
    /// Construct on Linux using the thread's current `EGLDisplay` (`eglGetCurrentDisplay()`).
    #[cfg(target_os = "linux")]
    pub unsafe fn from_current_egl() -> Result<Self, EglImportError>;
    /// True if `EGL_EXT_image_dma_buf_import_modifiers` was advertised by `display`.
    pub fn has_dmabuf_modifiers(&self) -> bool;
    /// Number of currently cached `EGLImageKHR` handles.
    pub fn cached_image_count(&self) -> usize;
    /// Bind `frame` to GLES 2.0 `texture_id` with zero CPU copies and return the [`TextureTarget`]
    pub fn bind_frame(&mut self, generation: u64, frame: &DmabufFrameDesc, texture_id: u32) -> Result<TextureTarget, EglImportError>;
    /// Destroy all cached `EGLImageKHR` handles belonging to `generation`.
    pub fn evict_generation(&mut self, generation: u64);
    /// Destroy any cached `EGLImageKHR` bound to `dmabuf_fd`.
    pub fn evict_fd(&mut self, dmabuf_fd: i32);
    /// Destroy all cached `EGLImageKHR` handles.
    pub fn clear(&mut self);
}
```


### `mzd_dmabuf_egl::ipc` (`sdk/crates/mzd-dmabuf-egl/src/ipc.rs`)

```rust
/// Environment override for `/run/mzd/video.sock`.
pub const ENV_VPU_VIDEO_SOCK: &str = "MZD_VPU_VIDEO_SOCK";
/// Environment override for `/run/mzd/camera.sock`.
pub const ENV_CAM_SOCK: &str = "MZD_CAM_SOCK";
```

#### `DmabufIpcEvent` (enum)

```rust
/// Decoded zero-copy DMABUF IPC event with leak-free [`OwnedFd`] ownership.
#[derive(Debug)]
pub enum DmabufIpcEvent {
    /// Producer registered (or re-registered) its DMABUF pool (`REGISTER_BUFFERS` v1 or v2).
    Registered { info: DmabufRegV2, fds: Vec<OwnedFd> },
    /// Producer decoded/captured a new frame into `buf_idx`.
    Present(DmabufPresent),
    /// Producer stopped the active stream (socket remains open for subsequent `Registered`).
    Stopped,
}
```

#### `DmabufIpcClient` (struct)

```rust
/// Non-blocking `AF_UNIX` `SOCK_SEQPACKET` client connecting to L1-bound `video.sock` or `camera.sock`.
pub struct DmabufIpcClient {
    /* private fields */
}

impl DmabufIpcClient {
    /// Connect non-blockingly to an L1-bound DMABUF socket (`video.sock` or `camera.sock`).
    pub fn connect(path: &Path) -> io::Result<Self>;
    /// Connect to `/run/mzd/video.sock` (honoring `$MZD_VPU_VIDEO_SOCK` / `$MZD_RUN_DIR`).
    pub fn connect_video() -> io::Result<Self>;
    /// Connect to `/run/mzd/camera.sock` (honoring `$MZD_CAM_SOCK` / `$MZD_RUN_DIR`).
    pub fn connect_camera() -> io::Result<Self>;
    /// Socket path this client connected to.
    pub fn path(&self) -> &Path;
    /// Underlying non-blocking file descriptor for `poll()` / `epoll()` integration.
    pub fn raw_fd(&self) -> Option<RawFd>;
    /// True while the peer connection has not hit EOF or a fatal socket error.
    pub fn is_connected(&self) -> bool;
    /// Close the connection explicitly.
    pub fn disconnect(&mut self);
    /// Non-blocking receive of the next [`DmabufIpcEvent`].
    pub fn try_recv(&mut self) -> io::Result<Option<DmabufIpcEvent>>;
    /// Send a non-blocking `DMABUF_CMD_RELEASE` (8 B) back to the L1 producer strictly after VSYNC.
    pub fn send_release(&self, buf_idx: u32) -> io::Result<()>;
}
```

#### Free Functions

```rust
/// Resolve the CODA960 H.264 DMABUF socket path (`$MZD_VPU_VIDEO_SOCK` -> `$MZD_RUN_DIR/video.sock`).
pub fn resolve_video_sock_path() -> PathBuf;
/// Resolve the IPU2 IC Reverse Camera DMABUF socket path (`$MZD_CAM_SOCK` -> `$MZD_RUN_DIR/camera.sock`).
pub fn resolve_camera_sock_path() -> PathBuf;
```


### `mzd_dmabuf_egl::ring` (`sdk/crates/mzd-dmabuf-egl/src/ring.rs`)

```rust
/// Fixed capacity of the zero-alloc post-VSYNC DMABUF retirement queue.
pub const MAX_RETIRING_DMABUFS: usize = MAX_DMABUF_FDS;
/// Maximum bounded FIFO depth for queued unpresented DMABUF frames (caps buffering to <= 1 VSync).
pub const MAX_PENDING_DMABUFS: usize = 2;
```

#### `PresentMeta` (struct)

```rust
/// Per-frame metadata carried alongside each `PRESENT` notification.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PresentMeta {
    pub seq: u32,
    pub fps_x10: u32,
    pub right_edge_luma: Option<u8>,
    pub camera_signal_state: Option<CameraSignalState>,
}
```

#### `RingTransition` (struct)

```rust
/// Ownership transfer returned by [`DmabufSlotRing::register`] and [`DmabufSlotRing::clear`].
#[derive(Debug)]
pub struct RingTransition {
    pub old_generation: u64,
    pub new_generation: u64,
    pub old_fds: Vec<OwnedFd>,
    pub release_indices: Vec<u32>,
}
```

#### `PendingSlot` (struct)

```rust
/// Snapshot of the next pending frame returned by [`DmabufSlotRing::peek_pending`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingSlot {
    pub generation: u64,
    pub slot_index: u32,
    pub frame: DmabufFrameDesc,
    pub meta: PresentMeta,
}
```

#### `DmabufSlotRing` (struct)

```rust
/// Pure-Rust VSYNC-paced DMABUF slot ring with strict `OwnedFd`, generation tracking, and
#[derive(Debug)]
pub struct DmabufSlotRing {
    /* private fields */
}
// impl Default for DmabufSlotRing

impl DmabufSlotRing {
    /// Create a depth-1 latest-frame-wins ring (`max_pending = 1`, zero added latency;
    pub fn new() -> Self;
    /// Create a ring with bounded FIFO pending capacity clamped to `1..=MAX_PENDING_DMABUFS`.
    pub fn with_max_pending(max_pending: usize) -> Self;
    /// Configured pending FIFO depth (`1..=MAX_PENDING_DMABUFS`), preserved across `register()`/`clear()`.
    pub fn max_pending(&self) -> usize;
    /// Number of unpresented frames currently queued (`0..=self.max_pending()`).
    pub fn pending_len(&self) -> usize;
    /// Monotonic pool generation incremented on every [`Self::register`].
    pub fn generation(&self) -> u64;
    /// Registered plane geometry (if a pool is active).
    pub fn geometry(&self) -> Option<DmabufGeometry>;
    /// Number of currently registered DMABUF slots.
    pub fn slot_count(&self) -> usize;
    /// True while a DMABUF pool is registered.
    pub fn is_live(&self) -> bool;
    /// True strictly once at least one decoded/captured frame has been bound (`displayed_idx.is_some()`),
    pub fn has_bound_frame(&self) -> bool;
    /// Currently displayed slot index and metadata (pinned until post-VSYNC retirement).
    pub fn displayed(&self) -> Option<(u32, PresentMeta)>;
    /// True if any buffer index is currently held (`pending`, `displayed`, or `retiring`).
    pub fn has_any_tracked(&self) -> bool;
    /// Replace the registered DMABUF pool and bump `generation` (preserving `max_pending`).
    pub fn register(&mut self, geometry: DmabufGeometry, fds: Vec<OwnedFd>) -> RingTransition;
    /// Clear the active pool on `Stopped` or disconnect (preserving `max_pending`).
    pub fn clear(&mut self) -> RingTransition;
    /// Release all tracked buffer indices while keeping the DMABUF FDs and geometry warm.
    pub fn release_active_buffers(&mut self) -> Vec<u32>;
    /// Enqueue a newly arrived `PRESENT` frame into the bounded FIFO (`1..=max_pending`).
    pub fn enqueue_present(&mut self, present: DmabufPresent) -> Option<u32>;
    /// Inspect the oldest pending slot (FIFO front `pending[0]`) WITHOUT mutating ring ownership.
    pub fn peek_pending(&self) -> Option<PendingSlot>;
    /// Commit a successfully bound slot, queueing the prior `displayed_idx` for post-VSYNC release.
    pub fn commit_bound(&mut self, slot_index: u32);
    /// Reject a pending slot whose EGLImage bind failed: removes it from the pending FIFO, leaves
    pub fn reject_pending(&mut self, slot_index: u32) -> Option<u32>;
    /// Call IMMEDIATELY AFTER `eglSwapBuffers()` / `drmModePageFlip` VSYNC completion.
    pub fn on_post_vsync_swap(&mut self) -> ([u32; MAX_RETIRING_DMABUFS], usize);
    /// Explicit generation-checked manual release for callers not using VSYNC-buffered retirement.
    pub fn release_slot(&mut self, generation: u64, slot_index: u32) -> Option<u32>;
}
```


### `mzd_dmabuf_egl::attribs` (`sdk/crates/mzd-dmabuf-egl/src/attribs.rs`)

```rust
/// DRM FourCC `'NV12'` (`DRM_FORMAT_NV12`: 2-plane Y + interleaved UV 4:2:0).
pub const DRM_FORMAT_NV12: u32 = FOURCC_NV12;
/// DRM FourCC `'YU12'` (`DRM_FORMAT_YUV420`: 3-plane Y + U + V 4:2:0).
pub const DRM_FORMAT_YUV420: u32 = FOURCC_YU12;
/// DRM FourCC `'RG16'` (`DRM_FORMAT_RGB565`: 1-plane packed 16-bit RGB565, linear).
pub const DRM_FORMAT_RGB565: u32 = FOURCC_RG16;
/// Linear DRM format modifier (`DRM_FORMAT_MOD_LINEAR`).
pub const DRM_FORMAT_MOD_LINEAR: u64 = 0;
pub const EGL_NONE: i32 = 0x3038;
pub const EGL_HEIGHT: i32 = 0x3056;
pub const EGL_WIDTH: i32 = 0x3057;
pub const EGL_EXTENSIONS: i32 = 0x3055;
pub const EGL_LINUX_DMA_BUF_EXT: u32 = 0x3270;
pub const EGL_LINUX_DRM_FOURCC_EXT: i32 = 0x3271;
pub const EGL_DMA_BUF_PLANE0_FD_EXT: i32 = 0x3272;
pub const EGL_DMA_BUF_PLANE0_OFFSET_EXT: i32 = 0x3273;
pub const EGL_DMA_BUF_PLANE0_PITCH_EXT: i32 = 0x3274;
pub const EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT: i32 = 0x3443;
pub const EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT: i32 = 0x3444;
pub const EGL_DMA_BUF_PLANE1_FD_EXT: i32 = 0x3275;
pub const EGL_DMA_BUF_PLANE1_OFFSET_EXT: i32 = 0x3276;
pub const EGL_DMA_BUF_PLANE1_PITCH_EXT: i32 = 0x3277;
pub const EGL_DMA_BUF_PLANE2_FD_EXT: i32 = 0x3278;
pub const EGL_DMA_BUF_PLANE2_OFFSET_EXT: i32 = 0x3279;
pub const EGL_DMA_BUF_PLANE2_PITCH_EXT: i32 = 0x327A;
pub const EGL_YUV_COLOR_SPACE_HINT_EXT: i32 = 0x327B;
pub const EGL_SAMPLE_RANGE_HINT_EXT: i32 = 0x327C;
pub const EGL_YUV_CHROMA_HORIZONTAL_SITING_HINT_EXT: i32 = 0x327D;
pub const EGL_YUV_CHROMA_VERTICAL_SITING_HINT_EXT: i32 = 0x327E;
pub const EGL_ITU_REC709_EXT: i32 = 0x3280;
pub const EGL_YUV_NARROW_RANGE_EXT: i32 = 0x3283;
pub const EGL_YUV_CHROMA_SITING_0_EXT: i32 = 0x3284;
pub const GL_TEXTURE_2D: u32 = 0x0DE1;
pub const GL_TEXTURE_EXTERNAL_OES: u32 = 0x8D65;
pub const GL_TEXTURE0: u32 = 0x84C0;
pub const GL_ACTIVE_TEXTURE: u32 = 0x84E0;
pub const GL_TEXTURE_MAG_FILTER: u32 = 0x2800;
pub const GL_TEXTURE_MIN_FILTER: u32 = 0x2801;
pub const GL_TEXTURE_WRAP_S: u32 = 0x2802;
pub const GL_TEXTURE_WRAP_T: u32 = 0x2803;
pub const GL_LINEAR: i32 = 0x2601;
pub const GL_CLAMP_TO_EDGE: i32 = 0x812F;
/// Maximum attribute array length for 3-plane `YU12` + BT.709 hints + `EGL_NONE`.
pub const MAX_DMABUF_EGL_ATTRIBS: usize = 35;
```

#### `TextureTarget` (enum)

```rust
/// Target GLES 2.0 texture binding required by Vivante GC2000 for a DMABUF pixel format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TextureTarget {
    /// `GL_TEXTURE_2D` (`0x0DE1`): used for 1-plane packed `DRM_FORMAT_RGB565` (`'RG16'`,
    Texture2d,
    /// `GL_TEXTURE_EXTERNAL_OES` (`0x8D65`): required for multi-planar `NV12` / `YU12`
    ExternalOes,
}

impl TextureTarget {
    pub const fn gl_enum(self) -> u32;
    pub const fn is_external_oes(self) -> bool;
}
```

#### `CropRect` (struct)

```rust
/// Active visible pixel rectangle within a DMABUF surface.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct CropRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl CropRect {
    pub const fn full(width: u32, height: u32) -> Self;
    /// Normalized `(u0, v0, u_scale, v_scale)` vector ready for [`crate::shaders::FULLSCREEN_QUAD_VERT`].
    pub fn normalized_uv(self, surface_w: u32, surface_h: u32) -> [f32; 4];
}
```

#### `DmabufGeometry` (struct)

```rust
/// Plane layout & format geometry for a registered zero-copy DMABUF ring (`video.sock` or `camera.sock`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct DmabufGeometry {
    pub width: u32,
    pub height: u32,
    pub y_stride: u32,
    pub u_offset: u32,
    /// Explicit V-plane byte offset for 3-plane `YU12`; `0` infers `NV12` when `fourcc == 0`.
    pub v_offset: u32,
    pub uv_stride: u32,
    pub buf_size: u32,
    /// Explicit DRM fourcc (`0` = legacy inference from `v_offset`).
    pub fourcc: u32,
    /// Active pixel crop rectangle (defaults to full `0, 0, width, height`).
    pub crop: CropRect,
}

impl DmabufGeometry {
    /// Construct a 1-plane packed `DRM_FORMAT_RGB565` (`'RG16'`) geometry (IPU2 IC camera).
    pub const fn rgb565(width: u32, height: u32, stride: u32) -> Self;
    /// Construct a 2-plane `DRM_FORMAT_NV12` geometry (CODA960 H.264 video).
    pub const fn nv12(width: u32, height: u32, y_stride: u32, uv_offset: u32, uv_stride: u32) -> Self;
    /// Resolve explicit or legacy-inferred DRM FourCC.
    pub const fn resolved_fourcc(self) -> u32;
    /// Required GLES 2.0 texture target on Vivante GC2000 (`Texture2d` for `RG16`, `ExternalOes` for `NV12`/`YU12`).
    pub const fn texture_target(self) -> TextureTarget;
    /// Human-readable short FourCC name.
    pub const fn format_name(self) -> &'static str;
}
```

#### `DmabufFrameDesc` (struct)

```rust
/// Complete single-frame descriptor passed to [`build_dmabuf_egl_attribs_with_modifier`]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DmabufFrameDesc {
    pub dmabuf_fd: i32,
    pub geometry: DmabufGeometry,
}
```

#### `AttribError` (enum)

```rust
/// Validation failure when constructing `EGL_EXT_image_dma_buf_import` attributes.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AttribError {
    InvalidFd(i32),
    InvalidDimensions { width: u32, height: u32 },
    OddSubsampledDimensions { width: u32, height: u32 },
    StrideTooSmall { stride: u32, min_required: u32 },
    StrideOverflow(u32),
    ZeroUvStride,
    UnsupportedFourcc(u32),
}
```

#### Free Functions

```rust
/// Build a zero-allocation `EGL_EXT_image_dma_buf_import` attribute array without DRM modifiers.
pub fn build_dmabuf_egl_attribs(frame: &DmabufFrameDesc) -> Result<([i32; MAX_DMABUF_EGL_ATTRIBS], usize), AttribError>;
/// Build a zero-allocation `EGL_EXT_image_dma_buf_import` attribute array for Vivante GC2000:
pub fn build_dmabuf_egl_attribs_with_modifier(frame: &DmabufFrameDesc, plane0_modifier: Option<u64>) -> Result<([i32; MAX_DMABUF_EGL_ATTRIBS], usize), AttribError>;
```


### `mzd_dmabuf_egl::shaders` (`sdk/crates/mzd-dmabuf-egl/src/shaders.rs`)

```rust
/// Minimal GLSL ES 1.00 vertex shader mapping a quad (`aPos` in clip space, `aUv` in `0..1`)
pub const FULLSCREEN_QUAD_VERT: &str;
/// GLSL ES 1.00 fragment shader for multi-planar `NV12` / `YU12` DMABUF textures bound to
pub const EXTERNAL_OES_FRAG: &str;
/// GLSL ES 1.00 fragment shader for 1-plane packed `DRM_FORMAT_RGB565` (`'RG16'`) DMABUF
pub const TEXTURE_2D_FRAG: &str;
```
<!-- generated:rust-sdk-mzd-dmabuf-egl:end -->
