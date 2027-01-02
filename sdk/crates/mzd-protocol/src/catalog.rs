// SPDX-License-Identifier: GPL-3.0-or-later
//! Single-source-of-truth capability & wire metadata catalog for `mzd-kit` (`PROTOCOL_V1`).
//!
//! Pure `const` `&'static str` + `Copy` enum tables (zero `serde`, zero extra dependencies,
//! zero `unsafe`) used by `cargo xtask docs` to generate and drift-check:
//! - `docs/CAPABILITIES.md` (human-scannable capability catalog organized by domain)
//! - `docs/PROTOCOL_V1.md` (exact `state.shm` fields/flags, `hal.sock` events/commands, EQ, & BCM tables)
//! - `docs/site/index.html` (`Capabilities` tab & `API Reference` generated tables)
//!
//! Completeness is enforced at compile time via exhaustive `match`es over `HalOpcode`, `HalEvent`,
//! `HalCommand`, `InputKind`, `RotaryId`, `CarKey`, `AudioEqParam`, `VehicleSettingKey`,
//! `StateShmField`, `StateShmFlag`, and `CapabilityId`, plus struct destructuring and `offset_of!`
//! proofs against [`MzdStateShm`].

use crate::hal::{AudioEqParam, HalCommand, HalEvent, HalOpcode, VehicleSettingKey};
use crate::input::{CarKey, InputKind, RotaryId};
use crate::shm::{MzdFlags, MzdStateShm};
use std::mem::{offset_of, size_of};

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
    pub const ALL: &'static [Self] = &[
        Self::ScreenAndCamera,
        Self::ControlsAndTouch,
        Self::AudioAndRadio,
        Self::CarDataAndSettings,
        Self::PowerAndStorage,
        Self::WirelessAndCarPlay,
        Self::StillDecodingAndLimits,
    ];

    pub const fn chapter_num(self) -> &'static str {
        match self {
            Self::ScreenAndCamera => "01",
            Self::ControlsAndTouch => "02",
            Self::AudioAndRadio => "03",
            Self::CarDataAndSettings => "04",
            Self::PowerAndStorage => "05",
            Self::WirelessAndCarPlay => "06",
            Self::StillDecodingAndLimits => "07",
        }
    }

    pub const fn title(self) -> &'static str {
        match self {
            Self::ScreenAndCamera => "Screen & Camera",
            Self::ControlsAndTouch => "Controls & Touch",
            Self::AudioAndRadio => "Audio & Radio",
            Self::CarDataAndSettings => "Car Data & Settings",
            Self::PowerAndStorage => "Power & Storage",
            Self::WirelessAndCarPlay => "Wireless & CarPlay",
            Self::StillDecodingAndLimits => "Still Decoding & Limits",
        }
    }

    pub const fn slug(self) -> &'static str {
        match self {
            Self::ScreenAndCamera => "screen-and-camera",
            Self::ControlsAndTouch => "controls-and-touch",
            Self::AudioAndRadio => "audio-and-radio",
            Self::CarDataAndSettings => "car-data-and-settings",
            Self::PowerAndStorage => "power-and-storage",
            Self::WirelessAndCarPlay => "wireless-and-carplay",
            Self::StillDecodingAndLimits => "still-decoding-and-limits",
        }
    }

    pub const fn summary(self) -> &'static str {
        match self {
            Self::ScreenAndCamera => {
                "The 7-inch dashboard display, automatic backup camera, and day/night screen brightness."
            }
            Self::ControlsAndTouch => {
                "Everything the driver touches, turns, or presses in the cabin."
            }
            Self::AudioAndRadio => {
                "Bose and standard speakers, independent volume streams, and the built-in FM/AM tuner."
            }
            Self::CarDataAndSettings => {
                "Live vehicle telemetry, headlights, customizable car preferences, and the windshield head-up display."
            }
            Self::PowerAndStorage => {
                "Ignition awareness, 12 V battery protection, crash-safe settings, and safe Stock recovery."
            }
            Self::WirelessAndCarPlay => {
                "Hardware video acceleration, optional open-source Wireless CarPlay, and Wi-Fi / Bluetooth harmony."
            }
            Self::StillDecodingAndLimits => {
                "Honest boundaries: features Mazda's factory software has that we haven't decoded yet, plus permanent Gen-1 hardware and safety limits."
            }
        }
    }
}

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
    pub const fn markdown_label(self) -> &'static str {
        match self {
            Self::CarToOsRead => "Car → OS (read)",
            Self::CarToOsEvent => "Car → OS (event)",
            Self::OsToCarWrite => "OS → Car (write)",
            Self::Bidirectional => "Bidirectional",
        }
    }

    pub const fn human_arrow(self) -> &'static str {
        match self {
            Self::CarToOsRead | Self::CarToOsEvent => "Car → OS",
            Self::OsToCarWrite => "OS → Car",
            Self::Bidirectional => "Car ↔ OS",
        }
    }

    pub const fn direction_tooltip(self) -> &'static str {
        match self {
            Self::CarToOsRead => "Read live from the car",
            Self::CarToOsEvent => "Event sent from the car to your OS",
            Self::OsToCarWrite => "Control or output sent from your OS to the car",
            Self::Bidirectional => "Two-way: read state and send controls",
        }
    }

    pub const fn site_chip(self) -> &'static str {
        self.human_arrow()
    }
}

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
    pub const ALL: &'static [Self] = &[
        Self::VerifiedOnCar,
        Self::VerifiedOnBench,
        Self::SimulatorOnly,
        Self::KnownInStockNotDecoded,
        Self::NotPossibleOnGen1,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::VerifiedOnCar => "Verified on car",
            Self::VerifiedOnBench => "Verified on bench",
            Self::SimulatorOnly => "Simulator only",
            Self::KnownInStockNotDecoded => "Known in stock, not yet decoded",
            Self::NotPossibleOnGen1 => "Not possible on Gen-1",
        }
    }

    pub const fn short_label(self) -> &'static str {
        match self {
            Self::VerifiedOnCar => "Verified on car",
            Self::VerifiedOnBench => "Verified on bench",
            Self::SimulatorOnly => "Simulator only",
            Self::KnownInStockNotDecoded => "Still decoding",
            Self::NotPossibleOnGen1 => "Gen-1 limit",
        }
    }

    pub const fn filter_key(self) -> &'static str {
        match self {
            Self::VerifiedOnCar => "car",
            Self::VerifiedOnBench => "bench",
            Self::SimulatorOnly => "sim",
            Self::KnownInStockNotDecoded => "stock-gap",
            Self::NotPossibleOnGen1 => "not-possible",
        }
    }

    pub const fn requires_evidence(self) -> bool {
        matches!(self, Self::VerifiedOnCar | Self::VerifiedOnBench)
    }

    pub const fn is_gap(self) -> bool {
        matches!(self, Self::KnownInStockNotDecoded | Self::NotPossibleOnGen1)
    }
}

/// In-repo trace replay, unit test, or hardware driver receipt backing a verified status claim.
///
/// Checked against real repository files and verbatim symbol existence by `xtask` tests and
/// `cargo xtask docs --check`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct VerificationEvidence {
    /// Path relative to the repository root (e.g. `"mzdd/crates/mzd-hal-mazda-gen1/src/vip.rs"`).
    pub file: &'static str,
    /// Exact symbol or test function signature present in `file`.
    pub symbol: &'static str,
}

/// Typed link from a human capability row down to the wire spec, companion guide, or issue.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WireRef {
    /// Anchor inside `docs/PROTOCOL_V1.md` and the `#view-api` tab of `docs/site/index.html`.
    Protocol {
        label: &'static str,
        protocol_anchor: &'static str,
        site_anchor: &'static str,
    },
    /// Companion guide relative to `docs/` (with optional site anchor).
    Doc {
        label: &'static str,
        doc_rel_path: &'static str,
        site_anchor: Option<&'static str>,
    },
    /// GitHub tracking issue in `OpenMZD/mzd-kit`.
    Issue { label: &'static str, number: u32 },
}

/// Stable identifier for every human-readable row in [`ALL_CAPABILITIES`].
#[repr(usize)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CapabilityId {
    // 1. Display & Backlight
    DisplayDirectDrm,
    DisplayBacklightControl,
    DisplayDrmFailoverHandover,
    DisplaySimFramebuffer,
    DisplayHeavyMultiPassCompositing,
    // 2. Driver Input
    InputLvdsTouch,
    InputCommanderAndButtons,
    InputVolumeKnobAndSwc,
    InputEscapeHatchChord,
    // 3. Audio & Bose EQ
    AudioVolumeAndMute,
    AudioFocusAndMicBias,
    AudioBoseEq,
    // 4. FM/AM Radio
    RadioTuneAndSeek,
    RadioTunerAndRdsStatus,
    // 5. Backup Camera
    CameraReverseInterlock,
    CameraLiveVideoStreams,
    CameraBenchTestPattern,
    // 6. Vehicle Telemetry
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
    // 7. Vehicle Settings & ADD HUD
    VehicleSettingsBcm,
    ActiveDrivingDisplayHud,
    // 8. Power, Ignition & Battery
    PowerBatteryVoltage,
    PowerAccIgnitionAndQuiesce,
    PowerWatchdogAndReadiness,
    PowerDoorUnlockPrewake,
    // 9. Bluetooth & Wi-Fi Coex
    RadioCoexSingleWriter,
    BluetoothPairingAndDevices,
    // 10. Optional CarPlay Sidecar
    VideoCoda960Decode,
    CarPlaySidecarCprxd,
    // 11. Storage & Diagnostics
    ProtocolHandshakeAndAcks,
    StorageGuestPersistence,
    LifecycleStockRevertAndUpdate,
    DiagnosticsFlightRecorder,
    DiagnosticsSimInject,
    StorageProtectedInternalFlash,
}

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
    /// indexed for search, and paired with `wire_ref`).
    pub tech_note: &'static str,
    pub wire_ref: WireRef,
    pub evidence: Option<VerificationEvidence>,
    /// Optional executable `/run/mzd/*` scenario symbol in
    /// `sdk/crates/mzd-conformance/tests/contract_conformance.rs` verified by `xtask`.
    pub conformance_scenario: Option<&'static str>,
}

/// Ordered list of every human capability row (100% exhaustive against [`CapabilityId`]).
pub const ALL_CAPABILITIES: &[CapabilityId] = &[
    // Display & Backlight
    CapabilityId::DisplayDirectDrm,
    CapabilityId::DisplayBacklightControl,
    CapabilityId::DisplayDrmFailoverHandover,
    CapabilityId::DisplaySimFramebuffer,
    CapabilityId::DisplayHeavyMultiPassCompositing,
    // Driver Input
    CapabilityId::InputLvdsTouch,
    CapabilityId::InputCommanderAndButtons,
    CapabilityId::InputVolumeKnobAndSwc,
    CapabilityId::InputEscapeHatchChord,
    // Audio & Bose EQ
    CapabilityId::AudioVolumeAndMute,
    CapabilityId::AudioFocusAndMicBias,
    CapabilityId::AudioBoseEq,
    // FM/AM Radio
    CapabilityId::RadioTuneAndSeek,
    CapabilityId::RadioTunerAndRdsStatus,
    // Backup Camera
    CapabilityId::CameraReverseInterlock,
    CapabilityId::CameraLiveVideoStreams,
    CapabilityId::CameraBenchTestPattern,
    // Vehicle Telemetry
    CapabilityId::TelemetryVehicleSpeed,
    CapabilityId::TelemetryIlluminationDimmer,
    CapabilityId::TelemetrySteeringAngle,
    CapabilityId::TelemetryGearAndParkingBrake,
    CapabilityId::TelemetryPowertrainAndOdometer,
    CapabilityId::TelemetryVehicleCapabilities,
    CapabilityId::TelemetryDriverKeyIdentity,
    CapabilityId::TelemetryBodyLightingWipers,
    CapabilityId::TelemetrySafetyAndAdas,
    CapabilityId::TelemetryParkingSensors,
    CapabilityId::TelemetryVehicleDynamics,
    CapabilityId::TelemetryVehicleWarnings,
    CapabilityId::TelemetryUnmappedVipFrames,
    CapabilityId::TelemetryWallClockAndGpsUtc,
    CapabilityId::TelemetryCanMaintenanceReset,
    // Vehicle Settings & ADD HUD
    CapabilityId::VehicleSettingsBcm,
    CapabilityId::ActiveDrivingDisplayHud,
    // Power, Ignition & Battery
    CapabilityId::PowerBatteryVoltage,
    CapabilityId::PowerAccIgnitionAndQuiesce,
    CapabilityId::PowerWatchdogAndReadiness,
    CapabilityId::PowerDoorUnlockPrewake,
    // Bluetooth & Wi-Fi Coex
    CapabilityId::RadioCoexSingleWriter,
    CapabilityId::BluetoothPairingAndDevices,
    // Optional CarPlay Sidecar
    CapabilityId::VideoCoda960Decode,
    CapabilityId::CarPlaySidecarCprxd,
    // Storage & Diagnostics
    CapabilityId::ProtocolHandshakeAndAcks,
    CapabilityId::StorageGuestPersistence,
    CapabilityId::LifecycleStockRevertAndUpdate,
    CapabilityId::DiagnosticsFlightRecorder,
    CapabilityId::DiagnosticsSimInject,
    CapabilityId::StorageProtectedInternalFlash,
];

const EV_GOLDEN_CAR_TRACE: VerificationEvidence = VerificationEvidence {
    file: "mzdd/crates/mzd-hal-mazda-gen1/src/vip/tests/core_and_traces.rs",
    symbol: "fn replay_sanitized_mazda3_gen1_golden_silicon_trace",
};

const EV_COLD_BOOT_TRACE: VerificationEvidence = VerificationEvidence {
    file: "mzdd/crates/mzd-hal-mazda-gen1/src/vip/tests/core_and_traces.rs",
    symbol: "fn replay_cold_boot_handshake_acc_only_0x00e2_and_bose_0x019b_boot_burst_deglitching",
};

const EV_VIP_CODEC_MAP: VerificationEvidence = VerificationEvidence {
    file: "mzdd/crates/mzd-hal-mazda-gen1/src/vip/tests/core_and_traces.rs",
    symbol: "fn vip_frame_codec_command_encoder_and_switch_map",
};

const EV_LVDS_TOUCH: VerificationEvidence = VerificationEvidence {
    file: "mzdd/crates/mzd-hal-mazda-gen1/src/lvds_uart/tests.rs",
    symbol: "fn touch_frame_decodes_zero_alloc_batch",
};

const EV_BACKLIGHT_CURVES: VerificationEvidence = VerificationEvidence {
    file: "mzdd/crates/mzdd-core/src/backlight.rs",
    symbol: "fn stock_74_00_324a_curves_map_normalized_percent_verbatim",
};

const EV_AUDIO_EQ: VerificationEvidence = VerificationEvidence {
    file: "mzdd/crates/mzdd-core/src/audio/tests.rs",
    symbol: "fn audio_controller_enforces_bose_eq_music_mute_and_mic_bias",
};

const EV_COEX_WL12XX: VerificationEvidence = VerificationEvidence {
    file: "mzdd/crates/mzd-hal-mazda-gen1/src/linux_hw/wifi_coex.rs",
    symbol: "pub fn write_wl12xx_bt_coex",
};

const EV_ESCAPE_INTERLOCKS: VerificationEvidence = VerificationEvidence {
    file: "mzdd/crates/mzdd-core/src/power/tests.rs",
    symbol: "fn interlocks_and_early_boot_back_and_camera_power_policy",
};

const EV_FLIGHT_REC: VerificationEvidence = VerificationEvidence {
    file: "mzdd/crates/mzdd-core/src/flight.rs",
    symbol: "fn flight_recorder_enforces_64k_cap_and_chunks_cleanly",
};

const EV_CAM_DMABUF: VerificationEvidence = VerificationEvidence {
    file: "bsp/daemons/mzd-cam/tests/cam_tests.rs",
    symbol: "fn test_dmabuf_ring_vsync_headroom",
};

const EV_VPU_DMABUF: VerificationEvidence = VerificationEvidence {
    file: "sdk/crates/mzd-dmabuf-egl/src/lib.rs",
    symbol: "fn e2e_stream_connects_registers_presents_releases_and_restarts_cleanly",
};

const EV_PERSIST_STORAGE: VerificationEvidence = VerificationEvidence {
    file: "mzdd/crates/mzdd-core/src/server/tests.rs",
    symbol: "fn sync_guest_storage_command_flushes_before_ack_fails_loudly_on_symlink_and_honors_volatile_memory",
};

const EV_LIFECYCLE_REVERT: VerificationEvidence = VerificationEvidence {
    file: "boot/crates/mzd-option-a2-ffx00/tests/option_a2_tests.rs",
    symbol: "fn phase2b_pid1_flash_helper_uninstall_and_backup_stock_round_trip",
};

const EV_CPRXD_LAYER: VerificationEvidence = VerificationEvidence {
    file: "bsp/mazda-gen1/layers/cprxd/etc/mzd/services.d/cprxd.toml",
    symbol: "CPRX_RUN_DIR",
};

const EV_VIP_TELEMETRY_RX: VerificationEvidence = VerificationEvidence {
    file: "mzdd/crates/mzd-hal-mazda-gen1/src/vip/tests/core_and_traces.rs",
    symbol: "fn vip_0x0100_wheel_speed_decodes_real_car_standstill_moving_and_rejects_sna",
};

const EV_VIP_ILLUM_RX: VerificationEvidence = VerificationEvidence {
    file: "mzdd/crates/mzd-hal-mazda-gen1/src/vip/tests/core_and_traces.rs",
    symbol:
        "fn vip_0x0118_hec_illumination_never_emits_reverse_and_decodes_parking_brake_and_dimmer",
};

const EV_VIP_GEAR_RX: VerificationEvidence = VerificationEvidence {
    file: "mzdd/crates/mzd-hal-mazda-gen1/src/vip/tests/core_and_traces.rs",
    symbol: "fn vip_0x011a_trans_gear_decodes_at_lever_and_combined_pid_mask",
};

const EV_VIP_POWERTRAIN_RX: VerificationEvidence = VerificationEvidence {
    file: "mzdd/crates/mzd-hal-mazda-gen1/src/vip/tests/core_and_traces.rs",
    symbol: "fn decode_real_car_tier1_powertrain_telemetry_frames",
};

const EV_CAM_TEST_PATTERN: VerificationEvidence = VerificationEvidence {
    file: "mzdd/crates/mzdd-core/src/engine/commands.rs",
    symbol: "fn handle_camera_test_pattern",
};

/// Return the canonical [`CapabilityEntry`] for any [`CapabilityId`] (exhaustive match).
#[allow(clippy::too_many_lines)]
pub const fn capability_entry(id: CapabilityId) -> CapabilityEntry {
    match id {
        // 01. Screen & Camera
        CapabilityId::DisplayDirectDrm => CapabilityEntry {
            id,
            domain: CapabilityDomain::ScreenAndCamera,
            title: "Full-screen 60 fps display",
            direction: CapabilityDirection::OsToCarWrite,
            status: VerificationStatus::VerifiedOnCar,
            notes: "Draw your own interface directly onto the 7-inch dashboard screen at a smooth 60 frames per second, in Rust, C, C++, or any language.",
            tech_note: "Direct 800x480 @ 60 Hz DRM/GBM/GLES2 via `$MZD_DRM_DEVICE` or `mzd-display`; never hardcode `/dev/dri/card0` (`etnaviv` probes `card0` before `imx-drm` claims `card1`).",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §1",
                protocol_anchor: "1-what-lives-in-runmzd-daemon-bound-convention-not-a-sandbox",
                site_anchor: "endpoints",
            },
            evidence: Some(EV_GOLDEN_CAR_TRACE),
            conformance_scenario: None,
        },
        CapabilityId::DisplayBacklightControl => CapabilityEntry {
            id,
            domain: CapabilityDomain::ScreenAndCamera,
            title: "Day & night brightness",
            direction: CapabilityDirection::Bidirectional,
            status: VerificationStatus::VerifiedOnCar,
            notes: "Set screen brightness from 0 to 100%, match Mazda's factory day and night curves, fine-tune night dimness, or smoothly fade the screen off while keeping the backup camera bright.",
            tech_note: "Maps `0..=100%` and night trim `-5..=+5` onto Stock `74.00.324A` 11-step LVDS PWM curves (`0x0110..0x0116`), `380 ms` perceptual gamma-2.0 screen-off fade, `340 ms` perceptual gamma-2.0 wake ramp, `180 ms` + `30 ms` power-sleep fade-out (`0 ms` Reverse bypass), unbounded `u16` auto-dim timeout, and Reverse brightness floors.",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §6.3 (0x0110..0x0116)",
                protocol_anchor: "63-commands-guest--mzdd-0x01000x0170--0x0f00",
                site_anchor: "hal-sock",
            },
            evidence: Some(EV_BACKLIGHT_CURVES),
            conformance_scenario: Some(
                "fn scenario_display_brightness_steps_night_trim_auto_mode_and_unbounded_timeout",
            ),
        },
        CapabilityId::DisplayDrmFailoverHandover => CapabilityEntry {
            id,
            domain: CapabilityDomain::ScreenAndCamera,
            title: "Automatic backup camera",
            direction: CapabilityDirection::Bidirectional,
            status: VerificationStatus::VerifiedOnCar,
            notes: "Even a minimal OS with zero camera code gets a working backup camera automatically in Reverse, and smoothly gets the screen back the moment you shift out.",
            tech_note: "Default Guests (`CAP_REVERSE_RENDER=0`) yield DRM within `150 ms` on `EvtYieldDrmMaster` (`0x0012`) so optional `mzdd` renders `camera.shm` directly; `CmdClaimDrmMaster` (`0x0115`) returns DRM ownership cleanly.",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §3 & §6.2 (0x0012, 0x0115/17)",
                protocol_anchor: "3-hard-timing-ceilings--safe-by-default-fmvss-111-model",
                site_anchor: "timing",
            },
            evidence: Some(EV_GOLDEN_CAR_TRACE),
            conformance_scenario: Some(
                "fn scenario_reverse_drm_handover_default_guest_cooperative_yield_and_150ms_timeout",
            ),
        },
        CapabilityId::DisplaySimFramebuffer => CapabilityEntry {
            id,
            domain: CapabilityDomain::ScreenAndCamera,
            title: "Laptop simulator screen",
            direction: CapabilityDirection::OsToCarWrite,
            status: VerificationStatus::SimulatorOnly,
            notes: "Render your OS directly into the laptop simulator window and capture pixel-exact screenshots without spare dashboard hardware. Exists only in the simulator.",
            tech_note: "Simulator-only `$MZD_SIM_DISPLAY_SHM` (`800x480` 2-slot `XRGB8888`/`RGBA8888` seqlock ring); never created on real car hardware.",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §7.4",
                protocol_anchor: "74-simulator-only-display-shared-memory-mzd_sim_display_shm",
                site_anchor: "endpoints",
            },
            evidence: None,
            conformance_scenario: None,
        },
        CapabilityId::DisplayHeavyMultiPassCompositing => CapabilityEntry {
            id,
            domain: CapabilityDomain::StillDecodingAndLimits,
            title: "Heavy desktop compositing",
            direction: CapabilityDirection::OsToCarWrite,
            status: VerificationStatus::NotPossibleOnGen1,
            notes: "Direct 60 fps apps run fast with plenty of headroom, but heavy multi-pass full-screen blur or a double-compositing desktop server will strain the 2012-era graphics chip. An opt-in direct-scanout Wayland shim is planned for Phase 4.",
            tech_note: "Single-pass DRM/GBM/GLES2 locks 60.0 fps at ~5 ms GPU (~11 ms headroom inside `16.67 ms`); avoid multi-pass full-screen blended blur (`fullscreen_passes <= 1`, `fullscreen_blended_passes == 0`). Opt-in direct-scanout Wayland / `IPU1 DP-FG` hardware overlay is feasible Phase 4 work.",
            wire_ref: WireRef::Doc {
                label: "HARDWARE_GUIDANCE §3",
                doc_rel_path: "HARDWARE_GUIDANCE.md#3-enclosed-dashboard-thermal-cpu--1-gib-ram-discipline",
                site_anchor: Some("ux-invariants"),
            },
            evidence: None,
            conformance_scenario: None,
        },

        // 02. Controls & Touch
        CapabilityId::InputLvdsTouch => CapabilityEntry {
            id,
            domain: CapabilityDomain::ControlsAndTouch,
            title: "Multi-touch screen",
            direction: CapabilityDirection::CarToOsEvent,
            status: VerificationStatus::VerifiedOnCar,
            notes: "Responsive 100 Hz capacitive multi-touch across the full 7-inch display, supporting up to four simultaneous fingers for taps, drags, and gestures.",
            tech_note: "16-byte binary `/run/mzd/input.sock` packets decoded from `/dev/ttymxc0` checksummed touch frames (`Down`, `Move`, `Up`, `Cancel`, 4 slots at `800x480`).",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §5",
                protocol_anchor: "5-runmzdinputsock-16-byte-binary-input-stream--5-µs",
                site_anchor: "input-sock",
            },
            evidence: Some(EV_LVDS_TOUCH),
            conformance_scenario: None,
        },
        CapabilityId::InputCommanderAndButtons => CapabilityEntry {
            id,
            domain: CapabilityDomain::ControlsAndTouch,
            title: "Commander knob & buttons",
            direction: CapabilityDirection::CarToOsEvent,
            status: VerificationStatus::VerifiedOnCar,
            notes: "Receive every click of the center-console rotary dial, 4-way nudge and press, plus the Nav, Home, Music, Back, and Favorites console buttons.",
            tech_note: "Decoded from Renesas VIP switch/rotary frames into 16-byte `/run/mzd/input.sock` events (`RotaryId::Commander` detent `delta` + `CarKey` console buttons).",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §5",
                protocol_anchor: "5-runmzdinputsock-16-byte-binary-input-stream--5-µs",
                site_anchor: "input-sock",
            },
            evidence: Some(EV_VIP_CODEC_MAP),
            conformance_scenario: None,
        },
        CapabilityId::InputVolumeKnobAndSwc => CapabilityEntry {
            id,
            domain: CapabilityDomain::ControlsAndTouch,
            title: "Volume & steering buttons",
            direction: CapabilityDirection::CarToOsEvent,
            status: VerificationStatus::VerifiedOnCar,
            notes: "Receive steering-wheel Track, Voice, and Call buttons directly, while hardware volume twists and Mute presses are handled smoothly below the API so volume never double-steps.",
            tech_note: "Volume knob & SWC Vol±/Mute are consumed strictly below the API into `state.shm` + `EvtAudio` + `EvtVolumeUi` (never emitted raw on `input.sock`); Track/Voice/Call stream on `input.sock`.",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §5 & §6.6",
                protocol_anchor: "5-runmzdinputsock-16-byte-binary-input-stream--5-µs",
                site_anchor: "input-sock",
            },
            evidence: Some(EV_COLD_BOOT_TRACE),
            conformance_scenario: Some(
                "fn scenario_volume_up_3_via_knob_updates_shm_and_volume_ui_without_raw_input",
            ),
        },
        CapabilityId::InputEscapeHatchChord => CapabilityEntry {
            id,
            domain: CapabilityDomain::ControlsAndTouch,
            title: "Bootloader menu & Stock recovery",
            direction: CapabilityDirection::CarToOsEvent,
            status: VerificationStatus::VerifiedOnBench,
            notes: "Hold Back while the head unit boots to open the bootloader menu, switch operating systems, or return to factory Mazda Connect even if an app freezes. Unplugging a Live-USB also returns to Stock anytime.",
            tech_note: "Single universal Hold Back while booting shortcut (`EarlyBootBackTrigger` in optional `mzdd` + early-boot `mzd-boot menu` with `0 ms` idle overhead), retiring legacy `Back + Nav` 5 s hold; USB/boot recovery stays unbrickable even if `mzdd` is disabled.",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §3",
                protocol_anchor: "3-hard-timing-ceilings--safe-by-default-fmvss-111-model",
                site_anchor: "timing",
            },
            evidence: Some(EV_ESCAPE_INTERLOCKS),
            conformance_scenario: None,
        },

        // 03. Audio & Radio
        CapabilityId::AudioVolumeAndMute => CapabilityEntry {
            id,
            domain: CapabilityDomain::AudioAndRadio,
            title: "Volume & music-only mute",
            direction: CapabilityDirection::Bidirectional,
            status: VerificationStatus::VerifiedOnCar,
            notes: "Control music, navigation, voice, and phone call volumes independently, and mute music without silencing directions or calls. Noisy amp startup bursts are filtered out automatically.",
            tech_note: "`0..=63` (Mazda Gen-1 Bose & Standard TAU); `mzdd` filters `500 ms` `0x019b` boot bursts & stream-switch echoes (`EvtVolumeUi.user_initiated == false`).",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §6.6",
                protocol_anchor: "66-audio-bose-eq-evtvolumeui-and-night-trim-ranges",
                site_anchor: "hal-sock",
            },
            evidence: Some(EV_GOLDEN_CAR_TRACE),
            conformance_scenario: Some(
                "fn scenario_swc_volume_and_music_only_mute_preserve_nav_latch_without_raw_input",
            ),
        },
        CapabilityId::AudioFocusAndMicBias => CapabilityEntry {
            id,
            domain: CapabilityDomain::AudioAndRadio,
            title: "Nav, voice & call audio",
            direction: CapabilityDirection::Bidirectional,
            status: VerificationStatus::VerifiedOnCar,
            notes: "Switch cleanly between music, navigation prompts, voice assistants, and phone calls, automatically powering the cabin microphone whenever a call or voice session starts.",
            tech_note: "`CmdSetAudioFocus` (`0x0103`), priority `Call > Voice > Nav|Chime > Media`; `Call`/`Voice` enables `MSG_MIC_PWR_EN` (`0x004a`) automatically with a `180 ms` post-nav silence hold.",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §6.3 (0x0103) & §6.6",
                protocol_anchor: "66-audio-bose-eq-evtvolumeui-and-night-trim-ranges",
                site_anchor: "hal-sock",
            },
            evidence: Some(EV_AUDIO_EQ),
            conformance_scenario: None,
        },
        CapabilityId::AudioBoseEq => CapabilityEntry {
            id,
            domain: CapabilityDomain::AudioAndRadio,
            title: "Bose & tone equalizer",
            direction: CapabilityDirection::Bidirectional,
            status: VerificationStatus::VerifiedOnCar,
            notes: "Adjust Bass, Treble, Fade, Balance, and speed-compensated volume, plus Bose Centerpoint and AudioPilot on Bose-equipped cars. Unsupported controls hide automatically on standard trims.",
            tech_note: "Canonical bounds in `mzd-protocol` (`CmdSetEq` `0x0105`): Bass/Treble `-6..=+6`, Fade/Balance `-8..=+8`, Standard-only SpeedVolume/ALC `0..=7`, Bose-only Centerpoint/AudioPilot `0..=1`; inspect `EvtHello.verified_eq_mask`.",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §6.6",
                protocol_anchor: "66-audio-bose-eq-evtvolumeui-and-night-trim-ranges",
                site_anchor: "hal-sock",
            },
            evidence: Some(EV_AUDIO_EQ),
            conformance_scenario: Some(
                "fn scenario_audio_eq_canonical_ranges_bose_gating_and_reverse_inhibit",
            ),
        },
        CapabilityId::RadioTuneAndSeek => CapabilityEntry {
            id,
            domain: CapabilityDomain::AudioAndRadio,
            title: "FM & AM radio tuning",
            direction: CapabilityDirection::OsToCarWrite,
            status: VerificationStatus::VerifiedOnBench,
            notes: "The simulator supports regional FM and AM grids. Experimental hardware tuning requires a confirmed Bose amplifier and an opt-in North American FM Live USB Try session. In-car station reception still needs verification.",
            tech_note: "VIP `0x01A1`/`0x0192` codecs are bench-verified. Check `EvtHello.has_tuner` and the opt-in `EvtTunerState` replay before requesting a station. Use `CmdReleaseTuner` to return to CMU. Hardware confirmation requires both source and channel feedback. See PROTOCOL_V1 §6.5.",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §6.5",
                protocol_anchor: "65-fmam-radio-units-band-bounds-and-commands",
                site_anchor: "hal-sock",
            },
            evidence: Some(EV_VIP_CODEC_MAP),
            conformance_scenario: Some("fn scenario_tuner_na_bounds_and_seek"),
        },
        CapabilityId::RadioTunerAndRdsStatus => CapabilityEntry {
            id,
            domain: CapabilityDomain::AudioAndRadio,
            title: "Station name & song info",
            direction: CapabilityDirection::CarToOsEvent,
            status: VerificationStatus::SimulatorOnly,
            notes: "Read the current FM/AM frequency, signal strength, stereo lock, and live radio station and song text. Works in the simulator today with a clean-room decoder; awaiting live in-car verification against a real Mazda tuner unit.",
            tech_note: "`EvtTuner` (`0x000B`) reports band, kHz, signal, stereo, and RDS/HD metadata (`docs/UART5_SDLP_RDS.md`, `docs/VIP_SPI_MAP.md` §11.2). Clean-room `/dev/ttymxc4` UART5 SDLP (`0x7E`/`0x7D` literal escape, BE CRC-16/KERMIT) + IEC 62106 4-block RDS decoder implemented (carrying RDS-TMC, Group `4A` CT, HD LOT/SIS/AAS, VICS, & DSQM). Analog FM/AM status travels over VIP SPI Private CAN (`0x0195` TAU config, `0x0196` stereo/AntB, `0x0198` mode/band/step/8-char PSN, `0x0197` 12-PID PTY/PI/`RDS_MESSAGE`, `0x01BB`->`0x01BC` 64 B RadioText; SiriusXM-HB uses USB CDC-ACM `460800 8N1`, DAB uses Private CAN); stays simulator-only until live-car TAU verification (`#26`).",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §6.2 (0x000B) & §6.5",
                protocol_anchor: "65-fmam-radio-units-band-bounds-and-commands",
                site_anchor: "hal-sock",
            },
            evidence: None,
            conformance_scenario: None,
        },

        // 01. Screen & Camera (Backup Camera items)
        CapabilityId::CameraReverseInterlock => CapabilityEntry {
            id,
            domain: CapabilityDomain::ScreenAndCamera,
            title: "Reverse gear detection",
            direction: CapabilityDirection::Bidirectional,
            status: VerificationStatus::VerifiedOnCar,
            notes: "Know the instant the car shifts into Reverse, with dual-sensor reliability and automatic camera warm-up. Apps that opt out to draw their own Reverse screen get full control with zero interference, even if the app crashes.",
            tech_note: "Fuses `GPIO43` (`0 ms`) + VIP Reverse (`180 ms` debounce) into `< 50 ns` `state.shm` `REVERSE_ACTIVE` and manages `0x004b` camera keep-warm; opting out (`CAP_REVERSE_RENDER=1`) gives true zero-interference control even across crashes until explicitly re-enabled (`caps=0`).",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §3 & §4",
                protocol_anchor: "3-hard-timing-ceilings--safe-by-default-fmvss-111-model",
                site_anchor: "timing",
            },
            evidence: Some(EV_GOLDEN_CAR_TRACE),
            conformance_scenario: Some(
                "fn scenario_reverse_drm_opt_out_zero_interference_across_crash_and_re_enable",
            ),
        },
        CapabilityId::CameraLiveVideoStreams => CapabilityEntry {
            id,
            domain: CapabilityDomain::ScreenAndCamera,
            title: "Live backup camera feed",
            direction: CapabilityDirection::CarToOsEvent,
            status: VerificationStatus::VerifiedOnCar,
            notes: "Stream live progressive video straight from the rear bumper camera into your own UI if you want custom guidelines or overlays, plus live signal-lock status so you never display static. The Stock-matching CSI→RAM→mem2mem VDIC (MED_MOTION, ~29.97p) pipeline is proven on live car hardware for NTSC; PAL is untested.",
            tech_note: "Zero-copy ADV7182/IPU2 CSI->MEM + mem2mem VDIC (MED_MOTION, 3-field temporal ~29.97p; proven on live car hardware for NTSC, PAL untested) progressive `800x480` `RG16` DMABUF frames on `/run/mzd/camera.sock`, `EvtCamera` lock status, and `/run/mzd/camera.shm` failover ring.",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §7.1 & §7.2",
                protocol_anchor: "7-zero-copy-media-endpoints-camerasock-camerashm-videosock-vpu-streamsock",
                site_anchor: "dmabuf",
            },
            evidence: Some(EV_CAM_DMABUF),
            conformance_scenario: None,
        },
        CapabilityId::CameraBenchTestPattern => CapabilityEntry {
            id,
            domain: CapabilityDomain::ScreenAndCamera,
            title: "Camera test pattern",
            direction: CapabilityDirection::OsToCarWrite,
            status: VerificationStatus::VerifiedOnBench,
            notes: "Turn on a built-in diagnostic test card on the workbench when no physical camera is plugged in. Automatically blocked while driving or in Reverse.",
            tech_note: "`CmdCameraTestPattern` (`0x0170`); rejected with `InhibitedByReverse` or `BlockedByInterlock` in Reverse or while moving.",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §6.3 (0x0170)",
                protocol_anchor: "63-commands-guest--mzdd-0x01000x0170--0x0f00",
                site_anchor: "hal-sock",
            },
            evidence: Some(EV_CAM_TEST_PATTERN),
            conformance_scenario: None,
        },

        // 04. Car Data & Settings
        CapabilityId::TelemetryVehicleSpeed => CapabilityEntry {
            id,
            domain: CapabilityDomain::CarDataAndSettings,
            title: "Vehicle speed",
            direction: CapabilityDirection::CarToOsRead,
            status: VerificationStatus::VerifiedOnCar,
            notes: "Read live driving speed from the car at 0.1 km/h precision for speed-aware displays, trip meters, or parked-only safety checks.",
            tech_note: "Decoded from car-verified 4-wheel VIP `0x0100` (`(raw - 10000) * 0.01 km/h`, SNA `0xFFFF` fail-closed) into `state.shm.speed_kph_x10` and `EvtVehicle`; treat `0` as stationary only alongside ACC and battery checks.",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §4 (26..28) & §6.2 (0x000A)",
                protocol_anchor: "4-runmzdstateshm-64-byte-mzds-atomic-seqlock--50-ns",
                site_anchor: "state-shm",
            },
            evidence: Some(EV_VIP_TELEMETRY_RX),
            conformance_scenario: None,
        },
        CapabilityId::TelemetryIlluminationDimmer => CapabilityEntry {
            id,
            domain: CapabilityDomain::CarDataAndSettings,
            title: "Headlights & dash dimmer",
            direction: CapabilityDirection::CarToOsEvent,
            status: VerificationStatus::VerifiedOnCar,
            notes: "Know when the car's headlights switch to night mode and read the dashboard dimmer dial so your OS switches cleanly between day and night themes automatically.",
            tech_note: "Decoded from car-verified VIP `0x00e0` (day/night bit) + `0x0118` (HEC dimmer `28..=100%`) into `EvtVehicle.night_mode` / `dimmer_level` and `state.shm` `NIGHT_MODE` when night policy is `Auto`.",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §6.2 (0x000A)",
                protocol_anchor: "62-events-mzdd--guest-0x00010x0025--0x00ff",
                site_anchor: "hal-sock",
            },
            evidence: Some(EV_VIP_ILLUM_RX),
            conformance_scenario: None,
        },
        CapabilityId::TelemetrySteeringAngle => CapabilityEntry {
            id,
            domain: CapabilityDomain::CarDataAndSettings,
            title: "Steering wheel angle",
            direction: CapabilityDirection::CarToOsRead,
            status: VerificationStatus::SimulatorOnly,
            notes: "Read how far the steering wheel is turned for curved backup camera guidelines. Works in the laptop simulator; Gen-1 VIP firmware does not broadcast steering wheel angle on the car bus (only steering torque).",
            tech_note: "`state.shm.steering_deg_x10` (`0.1°`) + `EvtVehicle` decodes `0x0119` bit 0 (`0xD904`, `(raw - 16000) * 0.1°`, fault `>= 0x7FFE`); Gen-1 VIP hardcodes `0x0119 mask=0x7E` (HS-CAN `0x086`/`0x082` are absent from the Gen-1 VIP RX table, and trailing `0x0119[7..=9]` leaks `0x0116` brake pressure), so steering angle stays simulator-only (`docs/VIP_SPI_MAP.md` §4).",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §4 (28..30)",
                protocol_anchor: "4-runmzdstateshm-64-byte-mzds-atomic-seqlock--50-ns",
                site_anchor: "state-shm",
            },
            evidence: None,
            conformance_scenario: Some("fn scenario_powertrain_telemetry_merge_replay_and_steering_angle"),
        },
        CapabilityId::TelemetryGearAndParkingBrake => CapabilityEntry {
            id,
            domain: CapabilityDomain::CarDataAndSettings,
            title: "Gear & parking brake",
            direction: CapabilityDirection::CarToOsRead,
            status: VerificationStatus::VerifiedOnCar,
            notes: "Read automatic shifter position (P/R/N/D/L) and parking brake state live from the car. Always use dedicated reverse-gear detection rather than shifter telemetry for backup camera safety.",
            tech_note: "Decoded from car-verified VIP `0x0118` (`payload[2]` parking brake; never mixed into `ReverseRaw`) and `0x011a` (`TransGearFrame` AT lever P/R/N/D/L) into `state.shm.gear` and `PARKING_BRAKE` (bit 13); manual trims omit AT lever detents.",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §4 (35, bit 13)",
                protocol_anchor: "4-runmzdstateshm-64-byte-mzds-atomic-seqlock--50-ns",
                site_anchor: "state-shm",
            },
            evidence: Some(EV_VIP_GEAR_RX),
            conformance_scenario: None,
        },
        CapabilityId::TelemetryPowertrainAndOdometer => CapabilityEntry {
            id,
            domain: CapabilityDomain::CarDataAndSettings,
            title: "Engine RPM, coolant, fuel & odometer",
            direction: CapabilityDirection::CarToOsEvent,
            status: VerificationStatus::VerifiedOnCar,
            notes: "Read live engine RPM, PCM speed, accelerator pedal, coolant and outside ambient temperatures, barometric pressure, fuel tank gauge level, total odometer, CAN supply voltage, and EPAS steering torque/assist power.",
            tech_note: "Additive `EvtPowertrain` (`0x0016`, fixed `32 B` C-ABI with `valid_mask`) decoded from car-verified VIP `0x015b` (PCM speed/RPM/pedal), `0x0107` (coolant/baro), `0x0123` (LE `0xC001` odometer/ambient, `0xC000` CAN supply rail), `0x011b` (`mask=0x04` fuel), and `0x0119` (`mask=0x7E` EPAS power & signed torque); replayed on connect once observed.",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §6.2 (0x0016) & §6.10",
                protocol_anchor: "610-powertrain-environmental-fuel--epas-telemetry-evtpowertrain-0x0016",
                site_anchor: "hal-sock",
            },
            evidence: Some(EV_VIP_POWERTRAIN_RX),
            conformance_scenario: Some("fn scenario_powertrain_telemetry_merge_replay_and_steering_angle"),
        },
        CapabilityId::TelemetryVehicleCapabilities => CapabilityEntry {
            id,
            domain: CapabilityDomain::CarDataAndSettings,
            title: "As-built trim & vehicle config",
            direction: CapabilityDirection::CarToOsEvent,
            status: VerificationStatus::SimulatorOnly,
            notes: "Read factory Mazda as-built trim data (including model code, body style, gearbox, left- or right-hand drive, tire circumference, Bose amp, BSM, i-ELOOP, HUD, and safety equipment) with block-level presence tracking.",
            tech_note: "Opt-in `GUEST_CAP_EXTENDED_TELEMETRY` (`1 << 2`): `EvtVehicleCapabilities` (`0x0018`, 32 B) decodes `0x0123` (`BF01..=BF11`, `C103`, `C104`), `0x0134` (`HUD_ACTIVE_B`, `HUD_TYPE`), and `0x0101 p[9]` (`auto_light_off`) with per-block `observed_blocks_mask` (`MZD_VEH_CAP_BLK_*`), emitted on change and replayed on `CmdGuestReady`.",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §6.14 (0x0018)",
                protocol_anchor: "614-extended-vehicle-capabilities-parking-sensors--dynamics-0x0018-0x001c-0x001d",
                site_anchor: "hal-sock",
            },
            evidence: None,
            conformance_scenario: Some("fn scenario_extended_capabilities_parking_dynamics_gating_and_replay"),
        },
        CapabilityId::TelemetryDriverKeyIdentity => CapabilityEntry {
            id,
            domain: CapabilityDomain::CarDataAndSettings,
            title: "Driver & key-fob identity",
            direction: CapabilityDirection::CarToOsEvent,
            status: VerificationStatus::SimulatorOnly,
            notes: "Read SmartKey readiness, low-battery alerts, key-absent status, steering-lock state, and driver fob identity when broadcast by the car so your OS can react to key state or switch driver profiles.",
            tech_note: "Opt-in `GUEST_CAP_EXTENDED_TELEMETRY` (`1 << 2`): `EvtKeylessAndDriver` (`0x0019`, 20 B) decodes car-observed `0x0105` (`Key_Green_Cntrl`, `Key_Battery_Low`, `Key_Not_Found`, `ESCL_Display`, `DrLockStat_D_Actl`, raw `TransmitterNo`) and statically decoded `0x0176` (`Eng_StartKey` `0..=5`, `>5 -> 0`, `0xFFFF` unseen; `0` live hits in 31-drive corpus; live two-fob capture tracked in `#7`).",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §6.13 (0x0019)",
                protocol_anchor: "613-extended-keyless-body-lighting--safetyadas-telemetry-0x00190x001b",
                site_anchor: "hal-sock",
            },
            evidence: None,
            conformance_scenario: Some("fn scenario_extended_keyless_body_safety_gating_and_latched_replay"),
        },
        CapabilityId::TelemetryBodyLightingWipers => CapabilityEntry {
            id,
            domain: CapabilityDomain::CarDataAndSettings,
            title: "Doors, lights & wipers",
            direction: CapabilityDirection::CarToOsEvent,
            status: VerificationStatus::SimulatorOnly,
            notes: "Read all four cabin doors ajar, turn signals, hazards, headlights, fog lamps, brake stop lamp, front and rear wipers, washer and brake fluid levels, and oil pressure warnings. Gen-1 cars expose only the four cabin doors, not trunk or hood ajar.",
            tech_note: "Opt-in `GUEST_CAP_EXTENDED_TELEMETRY` (`1 << 2`): `EvtBodyLightingWipers` (`0x001A`, 24 B) decodes car-observed VIP `0x0122` (4 cabin doors + rear fog; no trunk/hood ajar on Gen-1), `0x0101` (turn/ESS/high-beam/headlight/fogs/park/wipers/RLS/fluids), `0x0120` (hazard + stop lamp), and `0x0162` (rear wiper, oil pressure warning, headlight fault).",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §6.13 (0x001A)",
                protocol_anchor: "613-extended-keyless-body-lighting--safetyadas-telemetry-0x00190x001b",
                site_anchor: "hal-sock",
            },
            evidence: None,
            conformance_scenario: Some("fn scenario_extended_keyless_body_safety_gating_and_latched_replay"),
        },
        CapabilityId::TelemetrySafetyAndAdas => CapabilityEntry {
            id,
            domain: CapabilityDomain::CarDataAndSettings,
            title: "Safety, seatbelts, TPMS & BSM",
            direction: CapabilityDirection::CarToOsEvent,
            status: VerificationStatus::SimulatorOnly,
            notes: "Read front seatbelt buckles, airbag and crash fuel-cutoff state, blind-spot and rear cross-traffic alerts, indirect tire pressure warnings, stability control activity, and forward safety camera status. Gen-1 cars report tire warnings only, not per-wheel PSI.",
            tech_note: "Opt-in `GUEST_CAP_EXTENDED_TELEMETRY` (`1 << 2`): `EvtSafetyAndAdas` (`0x001B`, 32 B) decodes car-observed VIP `0x010D` (seatbelts, airbag/RIL/OCS/PAD, crash fuel cutoff `0x0A`), `0x0110` (BSM/RCTA), `0x0120` (indirect ABS TPMS lamp/display/buzzer; zero per-wheel PSI), `0x0104` (ABS/DSC/TCS), `0x010C` (SCBS, with Stock VWM corroboration gating `ADAS_FAULT_CAM_OVERTEMP` to suppress 5 Hz Gen-1 laser-SCBS `p[10]` chatter), `0x010E` (ACC/LDW/HBC/PCS), and `0x0151` (radar blocked, DRSS fail).",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §6.13 (0x001B)",
                protocol_anchor: "613-extended-keyless-body-lighting--safetyadas-telemetry-0x00190x001b",
                site_anchor: "hal-sock",
            },
            evidence: None,
            conformance_scenario: Some("fn scenario_extended_keyless_body_safety_gating_and_latched_replay"),
        },
        CapabilityId::TelemetryParkingSensors => CapabilityEntry {
            id,
            domain: CapabilityDomain::CarDataAndSettings,
            title: "Six-zone parking sonar & camera view",
            direction: CapabilityDirection::CarToOsEvent,
            status: VerificationStatus::SimulatorOnly,
            notes: "Read front and rear ultrasonic parking sensor proximity zones, system active or error status, and factory parking camera view state on equipped trims.",
            tech_note: "Opt-in `GUEST_CAP_EXTENDED_TELEMETRY` (`1 << 2`): `EvtParkingSensors` (`0x001C`, 16 B) decodes `0x0114` 6-zone sonar normalized to `[front_l, front_c, front_r, rear_l, rear_c, rear_r]` (`0..=7`) + `0x0102` (`p[7]` `view_system_status`, `p[9]` `camera_view_status`) with explicit `valid_mask` (`PARKING_VALID_SONAR_0114`, `PARKING_VALID_VIEW_0102`).",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §6.14 (0x001C)",
                protocol_anchor: "614-extended-vehicle-capabilities-parking-sensors--dynamics-0x0018-0x001c-0x001d",
                site_anchor: "hal-sock",
            },
            evidence: None,
            conformance_scenario: Some("fn scenario_extended_capabilities_parking_dynamics_gating_and_replay"),
        },
        CapabilityId::TelemetryVehicleDynamics => CapabilityEntry {
            id,
            domain: CapabilityDomain::CarDataAndSettings,
            title: "Yaw rate, G-forces & brake pressure",
            direction: CapabilityDirection::CarToOsEvent,
            status: VerificationStatus::SimulatorOnly,
            notes: "Read factory-calibrated yaw rate, longitudinal and lateral acceleration, and hydraulic brake line pressure at up to 20 Hz for performance gauges, G-meters, and drive logging.",
            tech_note: "Opt-in `GUEST_CAP_EXTENDED_TELEMETRY` (`1 << 2`): `EvtVehicleDynamics` (`0x001D`, 24 B, rate-limited `<= 20 Hz`) decodes car-observed VIP `0x0116` (yaw sum/count, longitudinal accel, brake line pressure) and `0x0169` (`0xD902` lateral accel), exposing both raw counts/QF and exact factory-calibrated `i16` values (`i16::MIN` = invalid/SNA).",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §6.14 (0x001D)",
                protocol_anchor: "614-extended-vehicle-capabilities-parking-sensors--dynamics-0x0018-0x001c-0x001d",
                site_anchor: "hal-sock",
            },
            evidence: None,
            conformance_scenario: Some("fn scenario_extended_capabilities_parking_dynamics_gating_and_replay"),
        },
        CapabilityId::TelemetryVehicleWarnings => CapabilityEntry {
            id,
            domain: CapabilityDomain::CarDataAndSettings,
            title: "Dashboard warning telltales",
            direction: CapabilityDirection::CarToOsEvent,
            status: VerificationStatus::SimulatorOnly,
            notes: "Read live engine, oil pressure, battery charging, coolant overheat and cold-engine indicators, low fuel, TPMS, electric parking brake, and powertrain fault telltales directly from the vehicle bus.",
            tech_note: "Opt-in `GUEST_CAP_EXTENDED_TELEMETRY` (`1 << 2`): `EvtVehicleWarnings` (`0x0022`, 24 B) aggregates 29 pairwise-disjoint warning bits across car-observed VIP `0x0157` (`WARN_SRC_0157`), `0x0106` (`WARN_SRC_0106`), `0x0143` (`WARN_SRC_0143`, incl. `coolant_warn_raw` separating red overheat `1`/`2` from cold blue lamp `3`, and `tpms_state_raw`), `0x0102` (`WARN_SRC_0102`, incl. `epb_disp_raw`), and `0x0158` (`WARN_SRC_0158`).",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §6.15 (0x0022)",
                protocol_anchor: "615-extended-hud-status--vehicle-warnings-0x0020-0x0022",
                site_anchor: "hal-sock",
            },
            evidence: None,
            conformance_scenario: Some("fn scenario_extended_hud_status_and_vehicle_warnings_gating_and_replay"),
        },
        CapabilityId::TelemetryUnmappedVipFrames => CapabilityEntry {
            id,
            domain: CapabilityDomain::StillDecodingAndLimits,
            title: "Forward laser range & niche frames",
            direction: CapabilityDirection::CarToOsRead,
            status: VerificationStatus::KnownInStockNotDecoded,
            notes: "Short-range forward city-safety laser target distance and closing rate, plus niche diagnostic and regional bus frames, are wire-documented in the atlas and queued for future IPC promotion.",
            tech_note: "Vehicle capabilities (`0x0018`), keyless (`0x0019`), body/lighting/wipers (`0x001A`), safety/BSM/TPMS (`0x001B`), 6-zone parking sonar (`0x001C`), calibrated IMU/brake dynamics (`0x001D`), HUD/TSR status (`0x0020`), and warning telltales (`0x0022`) are promoted in `PROTOCOL_V1 §6.13–§6.15`. Remaining car-mapped atlas entries in `vip_catalog.rs` (`310` entries, `0` unknown IDs), such as SCBS NIR laser target range (`0x010B`), remain queued (`#8`).",
            wire_ref: WireRef::Issue {
                label: "Issue #8",
                number: 8,
            },
            evidence: None,
            conformance_scenario: None,
        },
        CapabilityId::TelemetryWallClockAndGpsUtc => CapabilityEntry {
            id,
            domain: CapabilityDomain::CarDataAndSettings,
            title: "Clock, GPS time & GNSS fix",
            direction: CapabilityDirection::CarToOsEvent,
            status: VerificationStatus::SimulatorOnly,
            notes: "Receive normalized GPS fixes, bounded NMEA sentences, and separate time readings from GPS, the hardware clock, and the car, and set the Linux system clock directly as root. Strap-aware T=0 GNSS GPIO init (Legacy Teseo II and WCP u-blox NEO-M8L) and read-only UART3 NMEA wiring are active; live sky-antenna fix, WCP silicon verification, and RTC retention await car confirmation.",
            tech_note: "Normalized `EvtTimeObservation` (`0x0014`) + `EvtGnssFix` (`0x0017`, 48 B + opt `TLV_NMEA_SENTENCE` `0x0019`) from `/dev/ttymxc2` (`&uart3`, `115200 8N1`, strictly `O_RDONLY`) + `CONFIG_RTC_DRV_SNVS=y` + opt-in `EvtVehicleClock` (`0x0025`, 16 B, `GUEST_CAP_EXTENDED_TELEMETRY`) exposing BCM `0x0123 0xC000` `GlobalRealTime` (`0.1 s/LSB` deciseconds) + `pwMdeExtern_D_Actl` and `0x0123 0xBF00` `ig_OnTimer` (`1 s/LSB`) with optional Guest-side `GlobalRealTimeAnchor` offline UTC reconstruction (Gen-1 has no cluster wall-clock protocol). Runtime `T=0` strap-aware init (`bsp/mazda-gen1/init/lib-boot-fast.sh`) reads `gpio-115`/`gpio-135` to drive `gpio-83`/`gpio-161` for both Legacy ST Teseo II and WCP u-blox `NEO-M8L` without static DTS hogs (`docs/BOARD_BUS_MAP.md` §2; live WCP silicon confirmation pending; VIP `0x005B`/`0x005A` intentionally not transmitted).",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §6.2 & §6.8 (0x0014/0x0017/0x0025)",
                protocol_anchor: "68-time-sources--plain-linux-system-clock",
                site_anchor: "hal-sock",
            },
            evidence: None,
            conformance_scenario: Some(
                "fn scenario_time_observations_multi_source_replay_invalidation_and_1975_bounds",
            ),
        },
        CapabilityId::TelemetryCanMaintenanceReset => CapabilityEntry {
            id,
            domain: CapabilityDomain::CarDataAndSettings,
            title: "i-ELOOP, i-stop & maintenance",
            direction: CapabilityDirection::Bidirectional,
            status: VerificationStatus::SimulatorOnly,
            notes: "Read live i-ELOOP capacitor power, fuel economy pulses, i-stop readiness flags, oil life percentage, and maintenance wrench state, and send interlock-guarded maintenance reset commands when parked.",
            tech_note: "Opt-in `GUEST_CAP_EXTENDED_TELEMETRY` (`1 << 2`): `EvtEnergyEconomy` (`0x001E`, 48 B, incl. `0x0153` DC-DC / bypass relay, `0x015E`/`0x0123 BF00` 12 V `battery_soc_pct_x10`, `regen_ctl_stat`, & race-free `EEM_VALID_REGEN_EQUIP`/`FUEL_EQUIP` with `hw-prefs.cfg` passive i-ELOOP auto-detect), `EvtMaintenance` (`0x0021`, 24 B), and `CmdMaintenanceAction` (`0x0142`, 8 B, parked IG-ON non-Reverse interlock). Decoded from 31-drive car corpus (`0x0107`/`0x0108`/`0x0112`/`0x011E`/`0x0121`/`0x0123`/`0x0124`/`0x0134`/`0x0139`/`0x0143`/`0x0147`/`0x0149`/`0x0153`/`0x0157`/`0x0159`/`0x015E`/`0x0175`/`0x0179`); live TX awaiting in-car verification (`#25`).",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §6.12 (0x001E/0x0021/0x0142)",
                protocol_anchor: "612-extended-energy-economy--maintenance-telemetry-0x001e-0x0021-0x0142",
                site_anchor: "hal-sock",
            },
            evidence: None,
            conformance_scenario: None,
        },
        CapabilityId::VehicleSettingsBcm => CapabilityEntry {
            id,
            domain: CapabilityDomain::CarDataAndSettings,
            title: "Car customization settings",
            direction: CapabilityDirection::Bidirectional,
            status: VerificationStatus::SimulatorOnly,
            notes: "Read and toggle factory Mazda door locks, interior and exterior lighting, turn signals, blind-spot monitoring, lane warnings, wipers, cluster units, and windshield HUD settings automatically detected for your car's trim.",
            tech_note: "Typed schema `VehicleSettingKey` (`key_id 1..=39`); dynamically discovered from live RBCM (`0x013A`), SSU (`0x013B`), HEC (`0x0139`/`0x016E`/`0x0118`), FSC1/FSC2 (`0x013E`/`0x013F`), CCM (`0x0142`), and cluster (`0x0124`/`0x0134`) frames gated by as-built `0x0123` trim/region blocks (`BF01`/`BF05`/`BF06`/`BF09`), with fail-closed bench behavior (`verified_bcm_mask = 0` -> `Unsupported`), `MZD_BCM_LIVE_TX=0` kill switch, parked/ignition/Reverse interlocks, live-confirmed persisted `0x0133` HUD boot sync, and `450 ms` per-key TX echo guard.",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §6.7",
                protocol_anchor: "67-vehicle-settings-schema-and-maintenance-reminders",
                site_anchor: "hal-sock",
            },
            evidence: None,
            conformance_scenario: None,
        },
        CapabilityId::ActiveDrivingDisplayHud => CapabilityEntry {
            id,
            domain: CapabilityDomain::CarDataAndSettings,
            title: "Windshield HUD (ADD)",
            direction: CapabilityDirection::Bidirectional,
            status: VerificationStatus::SimulatorOnly,
            notes: "Read live windshield HUD equipment, active state, hardware type, traffic-sign recognition status, and guidance ownership, and send turn-by-turn navigation arrows, speed limits, and height or brightness adjustments on equipped trims.",
            tech_note: "Opt-in `GUEST_CAP_EXTENDED_TELEMETRY` (`1 << 2`): `EvtHudStatus` (`0x0020`, 12 B) publishes `0x0124 p[9]` (`equipped`), `0x0134 p[10..=11]` (`active` & `hud_type`), `0x014F p[1..=2]` (`tsr_mode`/`tsr_status`), and live guidance `owner`. `CmdSetHudNav`, `CmdSetHudBrightness` (`0x0133 [DD 60]`), `CmdClearHud` (`0x0130..0x0132`), and `Hud*` vehicle settings (`0x0133`) fail closed (`Unsupported`) when ADD HUD is absent (`HudTilt` strictly gated on WHUD `hud_type == 2`).",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §6.15 (0x0020) & §6.3 (0x0130..0x0132)",
                protocol_anchor: "615-extended-hud-status--vehicle-warnings-0x0020-0x0022",
                site_anchor: "hal-sock",
            },
            evidence: None,
            conformance_scenario: Some("fn scenario_extended_hud_status_and_vehicle_warnings_gating_and_replay"),
        },

        // 05. Power & Storage
        CapabilityId::PowerBatteryVoltage => CapabilityEntry {
            id,
            domain: CapabilityDomain::PowerAndStorage,
            title: "12 V battery health",
            direction: CapabilityDirection::CarToOsRead,
            status: VerificationStatus::VerifiedOnCar,
            notes: "Monitor the car's live 12 V battery voltage with built-in freshness checks so your OS can guard updates and never drain the battery while parked.",
            tech_note: "Polled every `5 s` on VIP ATOD ch 3 (`0x0080`/`0x0081`), plausibility-checked `5.0..=20.0 V` with `BATTERY_FRESH` (`15 s` TTL) in `state.shm.battery_mv`.",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §4 (24..26) & §6.2 (0x0006)",
                protocol_anchor: "4-runmzdstateshm-64-byte-mzds-atomic-seqlock--50-ns",
                site_anchor: "state-shm",
            },
            evidence: Some(EV_GOLDEN_CAR_TRACE),
            conformance_scenario: None,
        },
        CapabilityId::PowerAccIgnitionAndQuiesce => CapabilityEntry {
            id,
            domain: CapabilityDomain::PowerAndStorage,
            title: "Ignition & clean shutdown",
            direction: CapabilityDirection::Bidirectional,
            status: VerificationStatus::VerifiedOnCar,
            notes: "Track accessory power, engine-run, and shutdown states without false drops during engine cranking, get warned to save before USB power cuts on key-off, or hold power up to 50 seconds after parking.",
            tech_note: "Distinguishes ACC-only (`0x00e2=[0x00]`) from ACC-OFF (`0x0041=[0x02]` + 6 s debounce), reports `power_phase` (`0..=5`) & `POWER_HOLD_ACTIVE`, enforces `250 ms` flush inside `410 ms` USB cut and `CmdPowerHold <= 50 s`.",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §3 & §6.2 (0x0006, 0x0008)",
                protocol_anchor: "3-hard-timing-ceilings--safe-by-default-fmvss-111-model",
                site_anchor: "timing",
            },
            evidence: Some(EV_GOLDEN_CAR_TRACE),
            conformance_scenario: Some(
                "fn scenario_acc_off_shutdown_request_powerdown_ready_and_reverse_power_inhibit",
            ),
        },
        CapabilityId::PowerWatchdogAndReadiness => CapabilityEntry {
            id,
            domain: CapabilityDomain::PowerAndStorage,
            title: "Watchdog & boot health",
            direction: CapabilityDirection::Bidirectional,
            status: VerificationStatus::VerifiedOnCar,
            notes: "By default, the system daemon keeps the dashboard's hardware watchdog fed automatically so the car never randomly resets your OS, and records when your OS finishes booting cleanly. Power users who disable the daemon can feed it directly.",
            tech_note: "Default optional `mzdd` feeds `400 ms` `DO_WDI` + VIP `0x0030` heartbeat and writes `/run/mzd/healthy` on `CmdGuestReady` (`0x0161`); power users disabling `mzdd` (`[runtime] mzdd = false` or `mzd.mzdd=0`) can drive hardware directly via `libmzd` (`mzd-hal-mazda-gen1` / `mzdd-core`).",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §3 & §6.3 (0x0161, 0x0163)",
                protocol_anchor: "63-commands-guest--mzdd-0x01000x0170--0x0f00",
                site_anchor: "hal-sock",
            },
            evidence: Some(EV_GOLDEN_CAR_TRACE),
            conformance_scenario: None,
        },
        CapabilityId::PowerDoorUnlockPrewake => CapabilityEntry {
            id,
            domain: CapabilityDomain::PowerAndStorage,
            title: "Door-unlock pre-wake",
            direction: CapabilityDirection::CarToOsEvent,
            status: VerificationStatus::SimulatorOnly,
            notes: "Wake the OS silently in the background when you open the doors so it's ready the instant you start the car. Stealth pre-wake is detected via hardware accessory sense at boot; dedicated event semantics remain simulator-only pending full lifecycle validation.",
            tech_note: "`EvtDoorUnlockWake` (`0x0007`) + `PREWAKE_ACTIVE`/`STEALTH_DARK` state machine in `mzdd-core`; Gen-1 VIP has no wake-reason opcode (`0x0002` is `0 B`), so pre-wake is detected strictly via physical `GPIO106` (`DI_ACC_SENSE` `ACC OFF` at boot) + `GPIO43` (Reverse), with `0x0041` (`Public CAN Sleep`) anchoring the `~60 s` hard VIP PMIC cut (`docs/VIP_SPI_MAP.md` §2.1, `#10`).",
            wire_ref: WireRef::Issue {
                label: "Issue #10",
                number: 10,
            },
            evidence: None,
            conformance_scenario: None,
        },

        // 06. Wireless & CarPlay
        CapabilityId::RadioCoexSingleWriter => CapabilityEntry {
            id,
            domain: CapabilityDomain::WirelessAndCarPlay,
            title: "Wi-Fi & Bluetooth harmony",
            direction: CapabilityDirection::Bidirectional,
            status: VerificationStatus::VerifiedOnBench,
            notes: "Coordinates the shared Wi-Fi and Bluetooth antenna chip automatically so pairing a new phone never fights with active Wi-Fi streaming.",
            tech_note: "`mzdd` is sole writer of `wl12xx/bt_coex_state` via `CmdSetRadioCoex` (`0x0157`); `CmdBtStartPairing` forces `bt_coex_state = 1` and sets `BT_PAIRING_ACTIVE`.",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §6.3 (0x0157) & §8",
                protocol_anchor: "63-commands-guest--mzdd-0x01000x0170--0x0f00",
                site_anchor: "hal-sock",
            },
            evidence: Some(EV_COEX_WL12XX),
            conformance_scenario: Some(
                "fn scenario_bluetooth_pairing_coex_override_and_unicast_flight_recorder",
            ),
        },
        CapabilityId::BluetoothPairingAndDevices => CapabilityEntry {
            id,
            domain: CapabilityDomain::WirelessAndCarPlay,
            title: "Bluetooth phone pairing",
            direction: CapabilityDirection::Bidirectional,
            status: VerificationStatus::SimulatorOnly,
            notes: "Open pairing windows, confirm 6-digit passkeys, and switch or forget paired phones. Works in the simulator today; live car Bluetooth adapter wiring is still in progress.",
            tech_note: "Protocol opcodes `0x000C..0x000E` and `0x0150..0x0156` work in `mzdd-core`/`mzd-vm`; live BlueZ D-Bus adapter hookup in `mzdd` pending.",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §6.2 (0x000C..0E) & §6.3 (0x0150..56)",
                protocol_anchor: "63-commands-guest--mzdd-0x01000x0170--0x0f00",
                site_anchor: "hal-sock",
            },
            evidence: None,
            conformance_scenario: None,
        },
        CapabilityId::VideoCoda960Decode => CapabilityEntry {
            id,
            domain: CapabilityDomain::WirelessAndCarPlay,
            title: "Hardware H.264 video decode",
            direction: CapabilityDirection::Bidirectional,
            status: VerificationStatus::VerifiedOnCar,
            notes: "Decode 60 fps H.264 video streams (like Wireless CarPlay) directly in dedicated hardware so the CPU stays cool and your interface stays silky smooth.",
            tech_note: "Write `[u32 len][H.264 Annex-B]` to `/run/mzd/vpu-stream.sock` and bind zero-copy CODA960 `NV12`/`YU12` DMABUF frames from `/run/mzd/video.sock` via `mzd-dmabuf-egl`.",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §7.1 & §7.3",
                protocol_anchor: "7-zero-copy-media-endpoints-camerasock-camerashm-videosock-vpu-streamsock",
                site_anchor: "dmabuf",
            },
            evidence: Some(EV_VPU_DMABUF),
            conformance_scenario: None,
        },
        CapabilityId::CarPlaySidecarCprxd => CapabilityEntry {
            id,
            domain: CapabilityDomain::WirelessAndCarPlay,
            title: "Wireless CarPlay receiver",
            direction: CapabilityDirection::Bidirectional,
            status: VerificationStatus::VerifiedOnCar,
            notes: "Add open-source Wireless CarPlay as an optional plug-in layer alongside your OS, with touch, Commander knob, night mode, phone calls, and audio routing.",
            tech_note: "Optional pinned `OpenMZD/cprxd` sidecar quarantined in `/run/cprxd/{control,hid}.sock` (zero JSON in `/run/mzd/*`); streams H.264 to `/run/mzd/vpu-stream.sock`.",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §8",
                protocol_anchor: "8-optional-external-carplay-sidecar-runcprxd-quarantined-outside-mzd-kit",
                site_anchor: "endpoints",
            },
            evidence: Some(EV_CPRXD_LAYER),
            conformance_scenario: None,
        },

        // 05. Power & Storage (Storage & Diagnostics items)
        CapabilityId::ProtocolHandshakeAndAcks => CapabilityEntry {
            id,
            domain: CapabilityDomain::PowerAndStorage,
            title: "Startup capability discovery",
            direction: CapabilityDirection::Bidirectional,
            status: VerificationStatus::VerifiedOnCar,
            notes: "On startup, your OS learns exactly what the car supports (screen size, region, Bose amp, verified controls, and storage limit) and reads live car state with practically zero delay.",
            tech_note: "`EvtHello` (`0x0001`) + fail-closed `Ack` (`0x00FF`) on `/run/mzd/hal.sock`, paired with `< 50 ns` lock-free 64-byte `MZDS` seqlock `/run/mzd/state.shm`.",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §4 & §6.1",
                protocol_anchor: "61-frame-header-mzdhalhdr--struct-mzd_hal_hdr-16-b-le--tlv-framing",
                site_anchor: "hal-sock",
            },
            evidence: Some(EV_GOLDEN_CAR_TRACE),
            conformance_scenario: Some(
                "fn scenario_connect_burst_hello_capabilities_and_unknown_opcode",
            ),
        },
        CapabilityId::StorageGuestPersistence => CapabilityEntry {
            id,
            domain: CapabilityDomain::PowerAndStorage,
            title: "Crash-safe user settings",
            direction: CapabilityDirection::Bidirectional,
            status: VerificationStatus::VerifiedOnCar,
            notes: "Save small preferences like themes and radio presets into a dedicated folder that survives sudden key-offs cleanly. Keep bulky logs, maps, and caches on a removable SD card or USB drive to protect internal flash.",
            tech_note: "Installed Two-Stage cars persist `$MZD_GUEST_DIR` directly on `mmcblk0p4` ext4 (`p4:/mzd-boot/persist/mzd`, flushed by `mzdd` via `CmdSyncGuestStorage` `0x0164` and quiesced read-only on ACC-OFF), while Live-USB Try-Once is intentionally volatile/zero-write; see `docs/HARDWARE_GUIDANCE.md`.",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §9",
                protocol_anchor: "9-guest-storage-varlibmzdguestid--migration-map",
                site_anchor: "endpoints",
            },
            evidence: Some(EV_PERSIST_STORAGE),
            conformance_scenario: None,
        },
        CapabilityId::LifecycleStockRevertAndUpdate => CapabilityEntry {
            id,
            domain: CapabilityDomain::PowerAndStorage,
            title: "Safe Stock revert & USB OS install",
            direction: CapabilityDirection::Bidirectional,
            status: VerificationStatus::VerifiedOnBench,
            notes: "Reboot back to Stock Mazda Connect, try or install a verified OS bundle from a USB drive, or uninstall back to factory, automatically gated so it only runs when parked, powered, and backed up.",
            tech_note: "`EvtLifecycle` (`0x0010`), `EvtUsbBundleReady` (`0x0015`), and `CmdRebootStock`/`CmdUninstall`/`CmdUsbUpdate`/`CmdEnterBootMenu` (`0x0165..0x0167`, `0x0169`; `CmdUsbUpdate` `0`=Install / `1`=Try / `2`=ApplyStaged) enforce parked, `ACC_ON`, `>= 11.0 V` (flash), non-Reverse, and backup interlocks; default Guests (`GUEST_CAP_BOOT_UI=0`) yield non-lethally (`500 ms`) for hosted `mzd-boot usb-prompt`, while `GUEST_CAP_BOOT_UI=1` opts out with zero DRM interference.",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §6.9 & §6.3 (0x0165..69)",
                protocol_anchor: "69-usb-os-bundle-prompt--boot-ui",
                site_anchor: "hal-sock",
            },
            evidence: Some(EV_LIFECYCLE_REVERT),
            conformance_scenario: Some(
                "fn scenario_usb_bundle_default_non_lethal_yield_cooperative_prompt_and_preemption",
            ),
        },
        CapabilityId::DiagnosticsFlightRecorder => CapabilityEntry {
            id,
            domain: CapabilityDomain::PowerAndStorage,
            title: "Drive flight recorder",
            direction: CapabilityDirection::Bidirectional,
            status: VerificationStatus::VerifiedOnBench,
            notes: "Capture compact drive diagnostics and hardware logs onto a plain FAT32 USB stick so you can debug issues after a drive without cables or laptops in the car.",
            tech_note: "Streams bounded `64 KiB` Layer-1 ring via chunked `EvtFlightRecorder` (`CmdDumpFlightRecorder` `0x0168` / `mzdctl diag`) and sweeps `$MZD_GUEST_LOG_DIR` when `MZD_DRIVE_DIAG` is present.",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §6.2 (0x0013) & §6.3 (0x0168)",
                protocol_anchor: "62-events-mzdd--guest-0x00010x0025--0x00ff",
                site_anchor: "hal-sock",
            },
            evidence: Some(EV_FLIGHT_REC),
            conformance_scenario: Some(
                "fn scenario_bluetooth_pairing_coex_override_and_unicast_flight_recorder",
            ),
        },
        CapabilityId::DiagnosticsSimInject => CapabilityEntry {
            id,
            domain: CapabilityDomain::PowerAndStorage,
            title: "Simulator test triggers",
            direction: CapabilityDirection::OsToCarWrite,
            status: VerificationStatus::SimulatorOnly,
            notes: "Script fake Reverse shifts, knob twists, low-battery events, and radio stations inside the laptop simulator for automated testing. Permanently disabled on real cars.",
            tech_note: "`CmdSimInject` (`0x0F00`) works only in `mzd-vm`; real hardware `mzdd` always fails closed with `AckStatus::Unsupported`.",
            wire_ref: WireRef::Protocol {
                label: "PROTOCOL_V1 §6.3 (0x0F00)",
                protocol_anchor: "63-commands-guest--mzdd-0x01000x0170--0x0f00",
                site_anchor: "hal-sock",
            },
            evidence: None,
            conformance_scenario: None,
        },
        CapabilityId::StorageProtectedInternalFlash => CapabilityEntry {
            id,
            domain: CapabilityDomain::StillDecodingAndLimits,
            title: "Protected factory flash",
            direction: CapabilityDirection::OsToCarWrite,
            status: VerificationStatus::NotPossibleOnGen1,
            notes: "The factory bootloader, hardware security fuses, and stock Mazda data partitions are permanently locked read-only at the boot and kernel boundary so your car stays unbrickable, while giving you full Linux root freedom everywhere above it.",
            tech_note: "Unbrickable boot/USB & kernel boundary: `&ecspi1` (SPI-NOR `mtd0..mtd8`), `&ocotp` (eFuses), `mmcblk0boot0`/`rpmb`, and Stock `mmcblk0p2` stay permanently disabled in DTS, Kconfig (`CONFIG_MTD`/`CONFIG_NVMEM` off), and CI gates; full Linux root freedom (zero Guest sandbox) everywhere above it.",
            wire_ref: WireRef::Doc {
                label: "AGENTS.md §1",
                doc_rel_path: "../AGENTS.md#1-zero-brick-hardware-invariants-non-negotiable",
                site_anchor: Some("zero-brick"),
            },
            evidence: None,
            conformance_scenario: None,
        },
    }
}

// ── 1. Exhaustive `state.shm` Field & Flag Metadata ──────────────────────────

// Compile-time completeness guard: adding or renaming ANY field on `MzdStateShm`
// without updating `StateShmField` and `state_shm_field_meta` fails to compile.
const _: fn(&MzdStateShm) = |s| {
    let MzdStateShm {
        magic: _,
        version: _,
        size_bytes: _,
        seq: _,
        flags: _,
        mono_ms: _,
        battery_mv: _,
        speed_kph_x10: _,
        steering_deg_x10: _,
        backlight_pct: _,
        scrim_alpha: _,
        volume: _,
        max_volume: _,
        active_stream: _,
        gear: _,
        ignition: _,
        camera_sig_state: _,
        boot_phase: _,
        power_phase: _,
        display_power_mode: _,
        _reserved: _,
    } = s;
};

/// Every byte-exact field of `MzdStateShm` (`struct mzd_state_shm`, 64 bytes).
#[repr(usize)]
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

pub const ALL_STATE_SHM_FIELDS: &[StateShmField] = &[
    StateShmField::Magic,
    StateShmField::Version,
    StateShmField::SizeBytes,
    StateShmField::Seq,
    StateShmField::Flags,
    StateShmField::MonoMs,
    StateShmField::BatteryMv,
    StateShmField::SpeedKphX10,
    StateShmField::SteeringDegX10,
    StateShmField::BacklightPct,
    StateShmField::ScrimAlpha,
    StateShmField::Volume,
    StateShmField::MaxVolume,
    StateShmField::ActiveStream,
    StateShmField::Gear,
    StateShmField::Ignition,
    StateShmField::CameraSigState,
    StateShmField::BootPhase,
    StateShmField::PowerPhase,
    StateShmField::DisplayPowerMode,
    StateShmField::Reserved,
];

#[allow(clippy::too_many_lines)]
pub const fn state_shm_field_meta(field: StateShmField) -> StateShmFieldMeta {
    match field {
        StateShmField::Magic => StateShmFieldMeta {
            field,
            name: "magic",
            offset: offset_of!(MzdStateShm, magic),
            size: size_of::<[u8; 4]>(),
            wire_type: "[u8; 4]",
            meaning: "`*b\"MZDS\"` (`0x5344_5A4D` LE)",
            capability: Some(CapabilityId::ProtocolHandshakeAndAcks),
        },
        StateShmField::Version => StateShmFieldMeta {
            field,
            name: "version",
            offset: offset_of!(MzdStateShm, version),
            size: size_of::<u16>(),
            wire_type: "u16",
            meaning: "`1`",
            capability: Some(CapabilityId::ProtocolHandshakeAndAcks),
        },
        StateShmField::SizeBytes => StateShmFieldMeta {
            field,
            name: "size_bytes",
            offset: offset_of!(MzdStateShm, size_bytes),
            size: size_of::<u16>(),
            wire_type: "u16",
            meaning: "`64`",
            capability: Some(CapabilityId::ProtocolHandshakeAndAcks),
        },
        StateShmField::Seq => StateShmFieldMeta {
            field,
            name: "seq",
            offset: offset_of!(MzdStateShm, seq),
            size: size_of::<u32>(),
            wire_type: "AtomicU32",
            meaning: "Seqlock: **odd** = writer active, **even** = stable snapshot",
            capability: Some(CapabilityId::ProtocolHandshakeAndAcks),
        },
        StateShmField::Flags => StateShmFieldMeta {
            field,
            name: "flags",
            offset: offset_of!(MzdStateShm, flags),
            size: size_of::<u32>(),
            wire_type: "u32",
            meaning: "`MZD_FLAG_*` bitmask (below)",
            capability: Some(CapabilityId::ProtocolHandshakeAndAcks),
        },
        StateShmField::MonoMs => StateShmFieldMeta {
            field,
            name: "mono_ms",
            offset: offset_of!(MzdStateShm, mono_ms),
            size: size_of::<u64>(),
            wire_type: "u64",
            meaning: "`CLOCK_MONOTONIC` ms of last write (8-byte aligned)",
            capability: Some(CapabilityId::ProtocolHandshakeAndAcks),
        },
        StateShmField::BatteryMv => StateShmFieldMeta {
            field,
            name: "battery_mv",
            offset: offset_of!(MzdStateShm, battery_mv),
            size: size_of::<u16>(),
            wire_type: "u16",
            meaning: "Plausibility-checked 12 V rail mV (`0` = unknown/invalid; `<= 20000`)",
            capability: Some(CapabilityId::PowerBatteryVoltage),
        },
        StateShmField::SpeedKphX10 => StateShmFieldMeta {
            field,
            name: "speed_kph_x10",
            offset: offset_of!(MzdStateShm, speed_kph_x10),
            size: size_of::<u16>(),
            wire_type: "u16",
            meaning: "Vehicle speed (`0.1 km/h`, e.g. `540` = `54.0 km/h`)",
            capability: Some(CapabilityId::TelemetryVehicleSpeed),
        },
        StateShmField::SteeringDegX10 => StateShmFieldMeta {
            field,
            name: "steering_deg_x10",
            offset: offset_of!(MzdStateShm, steering_deg_x10),
            size: size_of::<i16>(),
            wire_type: "i16",
            meaning:
                "Signed steering wheel angle (`0.1 deg`; simulator-only: Gen-1 VIP `0x0119` never populates bit 0)",
            capability: Some(CapabilityId::TelemetrySteeringAngle),
        },
        StateShmField::BacklightPct => StateShmFieldMeta {
            field,
            name: "backlight_pct",
            offset: offset_of!(MzdStateShm, backlight_pct),
            size: size_of::<u8>(),
            wire_type: "u8",
            meaning: "Normalized display brightness `0..=100` (`0` = off)",
            capability: Some(CapabilityId::DisplayBacklightControl),
        },
        StateShmField::ScrimAlpha => StateShmFieldMeta {
            field,
            name: "scrim_alpha",
            offset: offset_of!(MzdStateShm, scrim_alpha),
            size: size_of::<u8>(),
            wire_type: "u8",
            meaning: "Smooth 380 ms dim-to-black compositor scrim (`0..=255`)",
            capability: Some(CapabilityId::DisplayBacklightControl),
        },
        StateShmField::Volume => StateShmFieldMeta {
            field,
            name: "volume",
            offset: offset_of!(MzdStateShm, volume),
            size: size_of::<u8>(),
            wire_type: "u8",
            meaning: "Active stream hardware step (`0..=max_volume`)",
            capability: Some(CapabilityId::AudioVolumeAndMute),
        },
        StateShmField::MaxVolume => StateShmFieldMeta {
            field,
            name: "max_volume",
            offset: offset_of!(MzdStateShm, max_volume),
            size: size_of::<u8>(),
            wire_type: "u8",
            meaning: "Exact hardware volume ceiling (`63` on both Bose and Standard Gen-1 TAU)",
            capability: Some(CapabilityId::AudioVolumeAndMute),
        },
        StateShmField::ActiveStream => StateShmFieldMeta {
            field,
            name: "active_stream",
            offset: offset_of!(MzdStateShm, active_stream),
            size: size_of::<u8>(),
            wire_type: "u8",
            meaning: "`0`=media, `1`=nav, `2`=voice, `3`=call, `4`=chime",
            capability: Some(CapabilityId::AudioVolumeAndMute),
        },
        StateShmField::Gear => StateShmFieldMeta {
            field,
            name: "gear",
            offset: offset_of!(MzdStateShm, gear),
            size: size_of::<u8>(),
            wire_type: "u8",
            meaning: "`0`=unknown, `1`=park, `2`=reverse, `3`=neutral, `4`=drive, `5`=low",
            capability: Some(CapabilityId::TelemetryGearAndParkingBrake),
        },
        StateShmField::Ignition => StateShmFieldMeta {
            field,
            name: "ignition",
            offset: offset_of!(MzdStateShm, ignition),
            size: size_of::<u8>(),
            wire_type: "u8",
            meaning: "`0`=off, `1`=acc, `2`=run, `3`=start",
            capability: Some(CapabilityId::PowerAccIgnitionAndQuiesce),
        },
        StateShmField::CameraSigState => StateShmFieldMeta {
            field,
            name: "camera_sig_state",
            offset: offset_of!(MzdStateShm, camera_sig_state),
            size: size_of::<u8>(),
            wire_type: "u8",
            meaning: "`0`=unknown, `1`=no_signal, `2`=locked",
            capability: Some(CapabilityId::CameraLiveVideoStreams),
        },
        StateShmField::BootPhase => StateShmFieldMeta {
            field,
            name: "boot_phase",
            offset: offset_of!(MzdStateShm, boot_phase),
            size: size_of::<u8>(),
            wire_type: "u8",
            meaning: "`0`=early_sock (`< 20 ms`), `1`=hal_ready, `2`=normal_mode",
            capability: Some(CapabilityId::PowerWatchdogAndReadiness),
        },
        StateShmField::PowerPhase => StateShmFieldMeta {
            field,
            name: "power_phase",
            offset: offset_of!(MzdStateShm, power_phase),
            size: size_of::<u8>(),
            wire_type: "u8",
            meaning:
                "`0`=running, `1`=prewake, `2`=acc_off_debounce, `3`=power_hold, `4`=quiescing, `5`=powering_down",
            capability: Some(CapabilityId::PowerAccIgnitionAndQuiesce),
        },
        StateShmField::DisplayPowerMode => StateShmFieldMeta {
            field,
            name: "display_power_mode",
            offset: offset_of!(MzdStateShm, display_power_mode),
            size: size_of::<u8>(),
            wire_type: "u8",
            meaning:
                "`0`=awake (incl. crank ride-through), `1`=stealth_dark, `2`=quiescing (authoritative iff `HAS_DISPLAY_POWER_MODE`)",
            capability: Some(CapabilityId::PowerAccIgnitionAndQuiesce),
        },
        StateShmField::Reserved => StateShmFieldMeta {
            field,
            name: "_reserved",
            offset: offset_of!(MzdStateShm, _reserved),
            size: size_of::<[u8; 23]>(),
            wire_type: "[u8; 23]",
            meaning: "Zero-filled for additive v1 fields",
            capability: None,
        },
    }
}

/// Every defined bit in `MzdStateShm::flags` (`MzdFlags::*`).
#[repr(usize)]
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StateShmFlagMeta {
    pub flag: StateShmFlag,
    pub bit: u8,
    pub name: &'static str,
    pub note: Option<&'static str>,
    pub capability: CapabilityId,
}

pub const ALL_STATE_SHM_FLAGS: &[StateShmFlag] = &[
    StateShmFlag::ReverseGpio,
    StateShmFlag::ReverseVip,
    StateShmFlag::ReverseActive,
    StateShmFlag::AccOn,
    StateShmFlag::StealthDark,
    StateShmFlag::NightMode,
    StateShmFlag::ScreenOff,
    StateShmFlag::Muted,
    StateShmFlag::BoseAmp,
    StateShmFlag::DrmFailover,
    StateShmFlag::PrewakeActive,
    StateShmFlag::Quiescing,
    StateShmFlag::HalReady,
    StateShmFlag::ParkingBrake,
    StateShmFlag::Ducked,
    StateShmFlag::CameraLocked,
    StateShmFlag::GuestReady,
    StateShmFlag::BtPairingActive,
    StateShmFlag::CrashRecovery,
    StateShmFlag::PowerHoldActive,
    StateShmFlag::BatteryFresh,
    StateShmFlag::LiveUsb,
    StateShmFlag::HasDisplayPowerMode,
    StateShmFlag::HasAudioOutputReady,
    StateShmFlag::AudioOutputReady,
];

#[allow(clippy::too_many_lines)]
pub const fn state_shm_flag_meta(flag: StateShmFlag) -> StateShmFlagMeta {
    match flag {
        StateShmFlag::ReverseGpio => StateShmFlagMeta {
            flag,
            bit: 0,
            name: "REVERSE_GPIO",
            note: None,
            capability: CapabilityId::CameraReverseInterlock,
        },
        StateShmFlag::ReverseVip => StateShmFlagMeta {
            flag,
            bit: 1,
            name: "REVERSE_VIP",
            note: None,
            capability: CapabilityId::CameraReverseInterlock,
        },
        StateShmFlag::ReverseActive => StateShmFlagMeta {
            flag,
            bit: 2,
            name: "REVERSE_ACTIVE",
            note: Some("fused FMVSS 111"),
            capability: CapabilityId::CameraReverseInterlock,
        },
        StateShmFlag::AccOn => StateShmFlagMeta {
            flag,
            bit: 3,
            name: "ACC_ON",
            note: None,
            capability: CapabilityId::PowerAccIgnitionAndQuiesce,
        },
        StateShmFlag::StealthDark => StateShmFlagMeta {
            flag,
            bit: 4,
            name: "STEALTH_DARK",
            note: None,
            capability: CapabilityId::PowerDoorUnlockPrewake,
        },
        StateShmFlag::NightMode => StateShmFlagMeta {
            flag,
            bit: 5,
            name: "NIGHT_MODE",
            note: None,
            capability: CapabilityId::DisplayBacklightControl,
        },
        StateShmFlag::ScreenOff => StateShmFlagMeta {
            flag,
            bit: 6,
            name: "SCREEN_OFF",
            note: None,
            capability: CapabilityId::DisplayBacklightControl,
        },
        StateShmFlag::Muted => StateShmFlagMeta {
            flag,
            bit: 7,
            name: "MUTED",
            note: None,
            capability: CapabilityId::AudioVolumeAndMute,
        },
        StateShmFlag::BoseAmp => StateShmFlagMeta {
            flag,
            bit: 8,
            name: "BOSE_AMP",
            note: None,
            capability: CapabilityId::AudioVolumeAndMute,
        },
        StateShmFlag::DrmFailover => StateShmFlagMeta {
            flag,
            bit: 9,
            name: "DRM_FAILOVER",
            note: None,
            capability: CapabilityId::DisplayDrmFailoverHandover,
        },
        StateShmFlag::PrewakeActive => StateShmFlagMeta {
            flag,
            bit: 10,
            name: "PREWAKE_ACTIVE",
            note: None,
            capability: CapabilityId::PowerDoorUnlockPrewake,
        },
        StateShmFlag::Quiescing => StateShmFlagMeta {
            flag,
            bit: 11,
            name: "QUIESCING",
            note: None,
            capability: CapabilityId::PowerAccIgnitionAndQuiesce,
        },
        StateShmFlag::HalReady => StateShmFlagMeta {
            flag,
            bit: 12,
            name: "HAL_READY",
            note: None,
            capability: CapabilityId::PowerWatchdogAndReadiness,
        },
        StateShmFlag::ParkingBrake => StateShmFlagMeta {
            flag,
            bit: 13,
            name: "PARKING_BRAKE",
            note: None,
            capability: CapabilityId::TelemetryGearAndParkingBrake,
        },
        StateShmFlag::Ducked => StateShmFlagMeta {
            flag,
            bit: 14,
            name: "DUCKED",
            note: None,
            capability: CapabilityId::AudioFocusAndMicBias,
        },
        StateShmFlag::CameraLocked => StateShmFlagMeta {
            flag,
            bit: 15,
            name: "CAMERA_LOCKED",
            note: None,
            capability: CapabilityId::CameraLiveVideoStreams,
        },
        StateShmFlag::GuestReady => StateShmFlagMeta {
            flag,
            bit: 16,
            name: "GUEST_READY",
            note: None,
            capability: CapabilityId::PowerWatchdogAndReadiness,
        },
        StateShmFlag::BtPairingActive => StateShmFlagMeta {
            flag,
            bit: 17,
            name: "BT_PAIRING_ACTIVE",
            note: None,
            capability: CapabilityId::RadioCoexSingleWriter,
        },
        StateShmFlag::CrashRecovery => StateShmFlagMeta {
            flag,
            bit: 18,
            name: "CRASH_RECOVERY",
            note: None,
            capability: CapabilityId::DisplayDrmFailoverHandover,
        },
        StateShmFlag::PowerHoldActive => StateShmFlagMeta {
            flag,
            bit: 19,
            name: "POWER_HOLD_ACTIVE",
            note: None,
            capability: CapabilityId::PowerAccIgnitionAndQuiesce,
        },
        StateShmFlag::BatteryFresh => StateShmFlagMeta {
            flag,
            bit: 20,
            name: "BATTERY_FRESH",
            note: None,
            capability: CapabilityId::PowerBatteryVoltage,
        },
        StateShmFlag::LiveUsb => StateShmFlagMeta {
            flag,
            bit: 21,
            name: "LIVE_USB",
            note: Some("Live-USB Try mode"),
            capability: CapabilityId::LifecycleStockRevertAndUpdate,
        },
        StateShmFlag::HasDisplayPowerMode => StateShmFlagMeta {
            flag,
            bit: 22,
            name: "HAS_DISPLAY_POWER_MODE",
            note: Some("byte 40 display_power_mode valid"),
            capability: CapabilityId::PowerAccIgnitionAndQuiesce,
        },
        StateShmFlag::HasAudioOutputReady => StateShmFlagMeta {
            flag,
            bit: 23,
            name: "HAS_AUDIO_OUTPUT_READY",
            note: Some("bit 24 audio_output_ready valid"),
            capability: CapabilityId::AudioVolumeAndMute,
        },
        StateShmFlag::AudioOutputReady => StateShmFlagMeta {
            flag,
            bit: 24,
            name: "AUDIO_OUTPUT_READY",
            note: Some("external TAU/speakers online"),
            capability: CapabilityId::AudioVolumeAndMute,
        },
    }
}

// Compile-time bit-position proofs matching `MzdFlags` verbatim.
const _: () = {
    assert!((1u32 << state_shm_flag_meta(StateShmFlag::ReverseGpio).bit) == MzdFlags::REVERSE_GPIO);
    assert!((1u32 << state_shm_flag_meta(StateShmFlag::ReverseVip).bit) == MzdFlags::REVERSE_VIP);
    assert!(
        (1u32 << state_shm_flag_meta(StateShmFlag::ReverseActive).bit) == MzdFlags::REVERSE_ACTIVE
    );
    assert!((1u32 << state_shm_flag_meta(StateShmFlag::AccOn).bit) == MzdFlags::ACC_ON);
    assert!((1u32 << state_shm_flag_meta(StateShmFlag::StealthDark).bit) == MzdFlags::STEALTH_DARK);
    assert!((1u32 << state_shm_flag_meta(StateShmFlag::NightMode).bit) == MzdFlags::NIGHT_MODE);
    assert!((1u32 << state_shm_flag_meta(StateShmFlag::ScreenOff).bit) == MzdFlags::SCREEN_OFF);
    assert!((1u32 << state_shm_flag_meta(StateShmFlag::Muted).bit) == MzdFlags::MUTED);
    assert!((1u32 << state_shm_flag_meta(StateShmFlag::BoseAmp).bit) == MzdFlags::BOSE_AMP);
    assert!((1u32 << state_shm_flag_meta(StateShmFlag::DrmFailover).bit) == MzdFlags::DRM_FAILOVER);
    assert!(
        (1u32 << state_shm_flag_meta(StateShmFlag::PrewakeActive).bit) == MzdFlags::PREWAKE_ACTIVE
    );
    assert!((1u32 << state_shm_flag_meta(StateShmFlag::Quiescing).bit) == MzdFlags::QUIESCING);
    assert!((1u32 << state_shm_flag_meta(StateShmFlag::HalReady).bit) == MzdFlags::HAL_READY);
    assert!(
        (1u32 << state_shm_flag_meta(StateShmFlag::ParkingBrake).bit) == MzdFlags::PARKING_BRAKE
    );
    assert!((1u32 << state_shm_flag_meta(StateShmFlag::Ducked).bit) == MzdFlags::DUCKED);
    assert!(
        (1u32 << state_shm_flag_meta(StateShmFlag::CameraLocked).bit) == MzdFlags::CAMERA_LOCKED
    );
    assert!((1u32 << state_shm_flag_meta(StateShmFlag::GuestReady).bit) == MzdFlags::GUEST_READY);
    assert!(
        (1u32 << state_shm_flag_meta(StateShmFlag::BtPairingActive).bit)
            == MzdFlags::BT_PAIRING_ACTIVE
    );
    assert!(
        (1u32 << state_shm_flag_meta(StateShmFlag::CrashRecovery).bit) == MzdFlags::CRASH_RECOVERY
    );
    assert!(
        (1u32 << state_shm_flag_meta(StateShmFlag::PowerHoldActive).bit)
            == MzdFlags::POWER_HOLD_ACTIVE
    );
    assert!(
        (1u32 << state_shm_flag_meta(StateShmFlag::BatteryFresh).bit) == MzdFlags::BATTERY_FRESH
    );
    assert!((1u32 << state_shm_flag_meta(StateShmFlag::LiveUsb).bit) == MzdFlags::LIVE_USB);
    assert!(
        (1u32 << state_shm_flag_meta(StateShmFlag::HasDisplayPowerMode).bit)
            == MzdFlags::HAS_DISPLAY_POWER_MODE
    );
    assert!(
        (1u32 << state_shm_flag_meta(StateShmFlag::HasAudioOutputReady).bit)
            == MzdFlags::HAS_AUDIO_OUTPUT_READY
    );
    assert!(
        (1u32 << state_shm_flag_meta(StateShmFlag::AudioOutputReady).bit)
            == MzdFlags::AUDIO_OUTPUT_READY
    );
};

// ── 2. Exhaustive `input.sock` Mapping ───────────────────────────────────────

pub const fn input_kind_capability(kind: InputKind) -> CapabilityId {
    match kind {
        InputKind::Rotary => CapabilityId::InputCommanderAndButtons,
        InputKind::Button => CapabilityId::InputCommanderAndButtons,
        InputKind::Touch => CapabilityId::InputLvdsTouch,
    }
}

pub const fn rotary_id_capability(id: RotaryId) -> CapabilityId {
    match id {
        RotaryId::Commander => CapabilityId::InputCommanderAndButtons,
        RotaryId::Volume => CapabilityId::InputVolumeKnobAndSwc,
    }
}

pub const fn car_key_capability(key: CarKey) -> CapabilityId {
    match key {
        CarKey::Nav
        | CarKey::Home
        | CarKey::Music
        | CarKey::Back
        | CarKey::Favorites
        | CarKey::CommanderPush
        | CarKey::CommanderUp
        | CarKey::CommanderDown
        | CarKey::CommanderLeft
        | CarKey::CommanderRight => CapabilityId::InputCommanderAndButtons,
        CarKey::SwcVolUp
        | CarKey::SwcVolDown
        | CarKey::SwcMute
        | CarKey::SwcTrackNext
        | CarKey::SwcTrackPrev
        | CarKey::SwcVoice
        | CarKey::SwcCallAnswer
        | CarKey::SwcCallHangup => CapabilityId::InputVolumeKnobAndSwc,
    }
}

// ── 3. Exhaustive `hal.sock` Opcode / Event / Command Metadata ───────────────

/// Exhaustive compile-time map from every [`HalEvent`] variant to its [`HalOpcode`].
pub const fn hal_event_opcode(ev: &HalEvent) -> HalOpcode {
    match ev {
        HalEvent::Reverse { .. } => HalOpcode::EvtReverse,
        HalEvent::Camera { .. } => HalOpcode::EvtCamera,
        HalEvent::Audio { .. } => HalOpcode::EvtAudio,
        HalEvent::Display { .. } => HalOpcode::EvtDisplay,
        HalEvent::Power { .. } => HalOpcode::EvtPower,
        HalEvent::DoorUnlockWake => HalOpcode::EvtDoorUnlockWake,
        HalEvent::ShutdownRequested { .. } => HalOpcode::EvtShutdownRequested,
        HalEvent::WatchdogHeartbeat { .. } => HalOpcode::EvtWatchdogHeartbeat,
        HalEvent::Vehicle { .. } => HalOpcode::EvtVehicle,
        HalEvent::TunerState { .. } => HalOpcode::EvtTunerState,
        HalEvent::Tuner { .. } => HalOpcode::EvtTuner,
        HalEvent::Bluetooth { .. } => HalOpcode::EvtBluetooth,
        HalEvent::BtSspRequest { .. } => HalOpcode::EvtBtSspRequest,
        HalEvent::BtSspCleared => HalOpcode::EvtBtSspCleared,
        HalEvent::VehicleSetting { .. } => HalOpcode::EvtVehicleSetting,
        HalEvent::Lifecycle { .. } => HalOpcode::EvtLifecycle,
        HalEvent::VolumeUi(_) => HalOpcode::EvtVolumeUi,
        HalEvent::YieldDrmMaster { .. } => HalOpcode::EvtYieldDrmMaster,
        HalEvent::FlightRecorder { .. } => HalOpcode::EvtFlightRecorder,
        HalEvent::TimeObservation(_) => HalOpcode::EvtTimeObservation,
        HalEvent::UsbBundleReady(_) => HalOpcode::EvtUsbBundleReady,
        HalEvent::Powertrain(_) => HalOpcode::EvtPowertrain,
        HalEvent::GnssFix(_) => HalOpcode::EvtGnssFix,
        HalEvent::VehicleCapabilities(_) => HalOpcode::EvtVehicleCapabilities,
        HalEvent::KeylessAndDriver(_) => HalOpcode::EvtKeylessAndDriver,
        HalEvent::BodyLightingWipers(_) => HalOpcode::EvtBodyLightingWipers,
        HalEvent::SafetyAndAdas(_) => HalOpcode::EvtSafetyAndAdas,
        HalEvent::ParkingSensors(_) => HalOpcode::EvtParkingSensors,
        HalEvent::VehicleDynamics(_) => HalOpcode::EvtVehicleDynamics,
        HalEvent::EnergyEconomy(_) => HalOpcode::EvtEnergyEconomy,
        HalEvent::HudStatus(_) => HalOpcode::EvtHudStatus,
        HalEvent::Maintenance(_) => HalOpcode::EvtMaintenance,
        HalEvent::VehicleWarnings(_) => HalOpcode::EvtVehicleWarnings,
        HalEvent::BtDeviceBonded { .. } => HalOpcode::EvtBtDeviceBonded,
        HalEvent::BtPairingEnded { .. } => HalOpcode::EvtBtPairingEnded,
        HalEvent::VehicleClock(_) => HalOpcode::EvtVehicleClock,
    }
}

/// Exhaustive compile-time map from every [`HalCommand`] variant to its [`HalOpcode`].
pub const fn hal_command_opcode(cmd: &HalCommand) -> HalOpcode {
    match cmd {
        HalCommand::SetVolume { .. } => HalOpcode::CmdSetVolume,
        HalCommand::AdjustVolume { .. } => HalOpcode::CmdAdjustVolume,
        HalCommand::SetMute { .. } => HalOpcode::CmdSetMute,
        HalCommand::SetAudioFocus { .. } => HalOpcode::CmdSetAudioFocus,
        HalCommand::SetVolumeHudHold { .. } => HalOpcode::CmdSetVolumeHudHold,
        HalCommand::SetEq { .. } => HalOpcode::CmdSetEq,
        HalCommand::SetBrightness { .. } => HalOpcode::CmdSetBrightness,
        HalCommand::SetBrightnessStep { .. } => HalOpcode::CmdSetBrightnessStep,
        HalCommand::SetNightMode { .. } => HalOpcode::CmdSetNightMode,
        HalCommand::SetScreenOff { .. } => HalOpcode::CmdSetScreenOff,
        HalCommand::SetScreenOffTimeout { .. } => HalOpcode::CmdSetScreenOffTimeout,
        HalCommand::ClaimDrmMaster => HalOpcode::CmdClaimDrmMaster,
        HalCommand::SetNightTrimStep { .. } => HalOpcode::CmdSetNightTrimStep,
        HalCommand::DrmYielded => HalOpcode::CmdDrmYielded,
        HalCommand::SetBacklightScale { .. } => HalOpcode::CmdSetBacklightScale,
        HalCommand::TuneRadio { .. } => HalOpcode::CmdTuneRadio,
        HalCommand::ReleaseTuner => HalOpcode::CmdReleaseTuner,
        HalCommand::SeekRadio { .. } => HalOpcode::CmdSeekRadio,
        HalCommand::SetHudNav { .. } => HalOpcode::CmdSetHudNav,
        HalCommand::SetHudBrightness { .. } => HalOpcode::CmdSetHudBrightness,
        HalCommand::ClearHud { .. } => HalOpcode::CmdClearHud,
        HalCommand::SetVehicleSetting { .. } => HalOpcode::CmdSetVehicleSetting,
        HalCommand::MaintenanceAction(_) => HalOpcode::CmdMaintenanceAction,
        HalCommand::BtStartPairing => HalOpcode::CmdBtStartPairing,
        HalCommand::BtCancelPairing => HalOpcode::CmdBtCancelPairing,
        HalCommand::BtRespondSsp { .. } => HalOpcode::CmdBtRespondSsp,
        HalCommand::BtConnect { .. } => HalOpcode::CmdBtConnect,
        HalCommand::BtDisconnect { .. } => HalOpcode::CmdBtDisconnect,
        HalCommand::BtForget { .. } => HalOpcode::CmdBtForget,
        HalCommand::BtClearAll => HalOpcode::CmdBtClearAll,
        HalCommand::SetRadioCoex { .. } => HalOpcode::CmdSetRadioCoex,
        HalCommand::EvictWifiSta { .. } => HalOpcode::CmdEvictWifiSta,
        HalCommand::PowerHold { .. } => HalOpcode::CmdPowerHold,
        HalCommand::GuestReady { .. } => HalOpcode::CmdGuestReady,
        HalCommand::PowerdownReady => HalOpcode::CmdPowerdownReady,
        HalCommand::GuestHeartbeat { .. } => HalOpcode::CmdGuestHeartbeat,
        HalCommand::SyncGuestStorage => HalOpcode::CmdSyncGuestStorage,
        HalCommand::RebootStock => HalOpcode::CmdRebootStock,
        HalCommand::Uninstall => HalOpcode::CmdUninstall,
        HalCommand::UsbUpdate { .. } => HalOpcode::CmdUsbUpdate,
        HalCommand::DumpFlightRecorder => HalOpcode::CmdDumpFlightRecorder,
        HalCommand::EnterBootMenu => HalOpcode::CmdEnterBootMenu,
        HalCommand::Ping => HalOpcode::CmdPing,
        HalCommand::CameraTestPattern { .. } => HalOpcode::CmdCameraTestPattern,
        HalCommand::SimInject(_) => HalOpcode::CmdSimInject,
    }
}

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

/// Every [`HalOpcode`] in ascending wire-opcode order (verified against `0..=0xFFFF` in unit tests).
pub const ALL_HAL_OPCODES: &[HalOpcode] = &[
    // Events (`mzdd` -> Guest)
    HalOpcode::EvtHello,
    HalOpcode::EvtReverse,
    HalOpcode::EvtCamera,
    HalOpcode::EvtAudio,
    HalOpcode::EvtDisplay,
    HalOpcode::EvtPower,
    HalOpcode::EvtDoorUnlockWake,
    HalOpcode::EvtShutdownRequested,
    HalOpcode::EvtWatchdogHeartbeat,
    HalOpcode::EvtVehicle,
    HalOpcode::EvtTuner,
    HalOpcode::EvtBluetooth,
    HalOpcode::EvtBtSspRequest,
    HalOpcode::EvtBtSspCleared,
    HalOpcode::EvtVehicleSetting,
    HalOpcode::EvtLifecycle,
    HalOpcode::EvtVolumeUi,
    HalOpcode::EvtYieldDrmMaster,
    HalOpcode::EvtFlightRecorder,
    HalOpcode::EvtTimeObservation,
    HalOpcode::EvtUsbBundleReady,
    HalOpcode::EvtPowertrain,
    HalOpcode::EvtGnssFix,
    HalOpcode::EvtVehicleCapabilities,
    HalOpcode::EvtKeylessAndDriver,
    HalOpcode::EvtBodyLightingWipers,
    HalOpcode::EvtSafetyAndAdas,
    HalOpcode::EvtParkingSensors,
    HalOpcode::EvtVehicleDynamics,
    HalOpcode::EvtEnergyEconomy,
    HalOpcode::EvtHudStatus,
    HalOpcode::EvtMaintenance,
    HalOpcode::EvtVehicleWarnings,
    HalOpcode::EvtBtDeviceBonded,
    HalOpcode::EvtBtPairingEnded,
    HalOpcode::EvtVehicleClock,
    HalOpcode::EvtTunerState,
    HalOpcode::Ack,
    // Commands (Guest -> `mzdd`)
    HalOpcode::CmdSetVolume,
    HalOpcode::CmdAdjustVolume,
    HalOpcode::CmdSetMute,
    HalOpcode::CmdSetAudioFocus,
    HalOpcode::CmdSetVolumeHudHold,
    HalOpcode::CmdSetEq,
    HalOpcode::CmdSetBrightness,
    HalOpcode::CmdSetBrightnessStep,
    HalOpcode::CmdSetNightMode,
    HalOpcode::CmdSetScreenOff,
    HalOpcode::CmdSetScreenOffTimeout,
    HalOpcode::CmdClaimDrmMaster,
    HalOpcode::CmdSetNightTrimStep,
    HalOpcode::CmdDrmYielded,
    HalOpcode::CmdSetBacklightScale,
    HalOpcode::CmdTuneRadio,
    HalOpcode::CmdSeekRadio,
    HalOpcode::CmdReleaseTuner,
    HalOpcode::CmdSetHudNav,
    HalOpcode::CmdSetHudBrightness,
    HalOpcode::CmdClearHud,
    HalOpcode::CmdSetVehicleSetting,
    HalOpcode::CmdMaintenanceAction,
    HalOpcode::CmdBtStartPairing,
    HalOpcode::CmdBtCancelPairing,
    HalOpcode::CmdBtRespondSsp,
    HalOpcode::CmdBtConnect,
    HalOpcode::CmdBtDisconnect,
    HalOpcode::CmdBtForget,
    HalOpcode::CmdBtClearAll,
    HalOpcode::CmdSetRadioCoex,
    HalOpcode::CmdEvictWifiSta,
    HalOpcode::CmdPowerHold,
    HalOpcode::CmdGuestReady,
    HalOpcode::CmdPowerdownReady,
    HalOpcode::CmdGuestHeartbeat,
    HalOpcode::CmdSyncGuestStorage,
    HalOpcode::CmdRebootStock,
    HalOpcode::CmdUninstall,
    HalOpcode::CmdUsbUpdate,
    HalOpcode::CmdDumpFlightRecorder,
    HalOpcode::CmdEnterBootMenu,
    HalOpcode::CmdPing,
    HalOpcode::CmdCameraTestPattern,
    HalOpcode::CmdSimInject,
];

/// Exhaustive metadata lookup for every [`HalOpcode`] (compile error if any variant is missing).
#[allow(clippy::too_many_lines)]
pub const fn hal_opcode_meta(op: HalOpcode) -> HalOpcodeMeta {
    match op {
        // ── Events (`0x0001..=0x0013` + `0x00FF`) ────────────────────────
        HalOpcode::EvtHello => HalOpcodeMeta {
            opcode: op,
            wire_name: "EvtHello",
            is_command: false,
            payload_spec: "`40 B`",
            wire_details: "`display[2]`, `caps_flags` (+`bit 5` `HUD`), `hud_support`, `max_volume`, `storage_backing`, `region` (`0`=unk,`1`=NA,`2`=EU,`3`=JP), `verified_eq_mask:u32`, `quota_bytes:u64`, `boot1_bytes:u64`, `verified_bcm_mask:u32` + TLVs: `BOARD_ID`, `GUEST_STORAGE_PATH`, `AUDIO_EQ_DESC`*, `VEH_SETTING_DESC`* (`8 B` hdr w/ typed `key_id:u16`, `flags` `HAS_BOUNDS`, signed `min_val`/`max_val`)",
            site_brief: "caps (+HUD), region, verified EQ/BCM masks, quota & TLVs",
            capability: CapabilityId::ProtocolHandshakeAndAcks,
        },
        HalOpcode::EvtReverse => HalOpcodeMeta {
            opcode: op,
            wire_name: "EvtReverse",
            is_command: false,
            payload_spec: "`4 B`",
            wire_details: "`engaged:u8`, `source:u8` (`0`=gpio, `1`=vip, `2`=sim); mirrored `< 50 ns` in `state.shm`",
            site_brief: "engaged + source (gpio/vip/sim)",
            capability: CapabilityId::CameraReverseInterlock,
        },
        HalOpcode::EvtCamera => HalOpcodeMeta {
            opcode: op,
            wire_name: "EvtCamera",
            is_command: false,
            payload_spec: "`4 B`",
            wire_details: "`signal:u8`, `standard:u8` (`0`=unk, `1`=ntsc, `2`=pal), `power_good:u8` (`0x004b` keep-warm owned by `mzdd`)",
            site_brief: "signal lock, NTSC/PAL standard, power_good",
            capability: CapabilityId::CameraLiveVideoStreams,
        },
        HalOpcode::EvtAudio => HalOpcodeMeta {
            opcode: op,
            wire_name: "EvtAudio",
            is_command: false,
            payload_spec: "`12 B`",
            wire_details: "`active_stream`, `latched_stream`, `volume`, `media/nav/call_volume`, `max_volume`, `flags` (`muted/ducked/mic/bose/has_output_ready/output_ready`) + `EQ_ENTRY`* (`[param, val, 0, 0]`)",
            site_brief: "streams, latch, volumes, flags, output_ready & EQ_ENTRY TLVs",
            capability: CapabilityId::AudioVolumeAndMute,
        },
        HalOpcode::EvtDisplay => HalOpcodeMeta {
            opcode: op,
            wire_name: "EvtDisplay",
            is_command: false,
            payload_spec: "`8 B`",
            wire_details: "`backlight_pct`, `scrim_alpha`, `flags` (`night/screen_off/drm_failover/reverse_override`) + opt `LAST_WAKE`",
            site_brief: "backlight %, scrim, night/screen_off/failover flags",
            capability: CapabilityId::DisplayBacklightControl,
        },
        HalOpcode::EvtPower => HalOpcodeMeta {
            opcode: op,
            wire_name: "EvtPower",
            is_command: false,
            payload_spec: "`8 B`",
            wire_details: "`ignition`, `flags` (`acc_on/prewake/stealth_dark/quiescing/power_hold_active/battery_fresh/has_display_mode`), `battery_mv:u16` (`0`=unknown, `<= 20000`), `power_phase:u8` (`0..=5`), `display_power_mode:u8` (`0`=awake, `1`=stealth_dark, `2`=quiescing)",
            site_brief: "ACC, ignition, battery_mv, power_phase & display_power_mode",
            capability: CapabilityId::PowerAccIgnitionAndQuiesce,
        },
        HalOpcode::EvtDoorUnlockWake => HalOpcodeMeta {
            opcode: op,
            wire_name: "EvtDoorUnlockWake",
            is_command: false,
            payload_spec: "`0 B`",
            wire_details: "Stealth pre-wake trigger (detected on Gen-1 via `GPIO106` `ACC OFF` at boot; `0x0002` carries no wake-reason byte; simulator-only event until `#10` validation)",
            site_brief: "key-fob pre-wake trigger (sim-only)",
            capability: CapabilityId::PowerDoorUnlockPrewake,
        },
        HalOpcode::EvtShutdownRequested => HalOpcodeMeta {
            opcode: op,
            wire_name: "EvtShutdownRequested",
            is_command: false,
            payload_spec: "`8 B`",
            wire_details: "`reason:u8` (`0`=acc_off, `1`=low_v, `2`=thermal, `3`=user), `deadline_ms:u32` (`250 ms`)",
            site_brief: "reason + 250 ms Guest flush deadline",
            capability: CapabilityId::PowerAccIgnitionAndQuiesce,
        },
        HalOpcode::EvtWatchdogHeartbeat => HalOpcodeMeta {
            opcode: op,
            wire_name: "EvtWatchdogHeartbeat",
            is_command: false,
            payload_spec: "`16 B`",
            wire_details: "`seq:u32`, `uptime_ms:u64` (offset 8)",
            site_brief: "DO_WDI / VIP heartbeat seq + uptime_ms",
            capability: CapabilityId::PowerWatchdogAndReadiness,
        },
        HalOpcode::EvtVehicle => HalOpcodeMeta {
            opcode: op,
            wire_name: "EvtVehicle",
            is_command: false,
            payload_spec: "`12 B`",
            wire_details: "`speed_kph_x10:u16`, `steering_deg_x10:i16`, `gear`, `dimmer_level`, `flags` (`parking_brake/night_mode`)",
            site_brief: "speed, gear, parking brake, dimmer/night (steering angle sim-only)",
            capability: CapabilityId::TelemetryVehicleSpeed,
        },
        HalOpcode::EvtTunerState => HalOpcodeMeta {
            opcode: op,
            wire_name: "EvtTunerState",
            is_command: false,
            payload_spec: "`8 B`",
            wire_details: "Opt-in (`GUEST_CAP_TUNER_STATE`) `freq_khz:u32` (nonzero only when tuned), `state:u8` (0 unavailable, 1 released, 2 tuning, 3 tuned, 4 releasing, 5 lost), 3 reserved bytes",
            site_brief: "native FM ownership and confirmed station",
            capability: CapabilityId::RadioTuneAndSeek,
        },
        HalOpcode::EvtTuner => HalOpcodeMeta {
            opcode: op,
            wire_name: "EvtTuner",
            is_command: false,
            payload_spec: "`12 B`",
            wire_details: "`freq_khz:u32`, `band`, `signal:0..=100`, `hd_subchannel` (`0xFF`=none), `flags` (`stereo`) + opt `STATION_NAME`, `RADIO_TEXT`, `PTY_TEXT`",
            site_brief: "FM/AM frequency, signal, stereo & RDS TLVs",
            capability: CapabilityId::RadioTunerAndRdsStatus,
        },
        HalOpcode::EvtBluetooth => HalOpcodeMeta {
            opcode: op,
            wire_name: "EvtBluetooth",
            is_command: false,
            payload_spec: "`8 B`",
            wire_details: "`remaining_s:u16`, `flags` (`discoverable/pairable/bt_ready`) + `BT_ADAPTER_NAME`, `BT_DEVICE`*, opt `BT_FAULT`",
            site_brief: "adapter state, bonded devices & fault TLV",
            capability: CapabilityId::BluetoothPairingAndDevices,
        },
        HalOpcode::EvtBtSspRequest => HalOpcodeMeta {
            opcode: op,
            wire_name: "EvtBtSspRequest",
            is_command: false,
            payload_spec: "`4 B`",
            wire_details: "`passkey:u32` (`0..=999999`) + `BT_ADDRESS`, `BT_NAME`",
            site_brief: "6-digit Bluetooth SSP passkey confirmation",
            capability: CapabilityId::BluetoothPairingAndDevices,
        },
        HalOpcode::EvtBtSspCleared => HalOpcodeMeta {
            opcode: op,
            wire_name: "EvtBtSspCleared",
            is_command: false,
            payload_spec: "`0 B`",
            wire_details: "Dismiss SSP confirmation",
            site_brief: "dismiss active SSP prompt",
            capability: CapabilityId::BluetoothPairingAndDevices,
        },
        HalOpcode::EvtVehicleSetting => HalOpcodeMeta {
            opcode: op,
            wire_name: "EvtVehicleSetting",
            is_command: false,
            payload_spec: "`8 B`",
            wire_details: "`value_kind:u8` (`0`=bool, `1`=i32), `key_id:u16` (`MZD_VEH_SETTING_*`, `0`=custom TLV), `value_i32:i32` + opt `SETTING_KEY`",
            site_brief: "typed BCM vehicle setting update (key_id 0..=39)",
            capability: CapabilityId::VehicleSettingsBcm,
        },
        HalOpcode::EvtLifecycle => HalOpcodeMeta {
            opcode: op,
            wire_name: "EvtLifecycle",
            is_command: false,
            payload_spec: "`8 B`",
            wire_details: "`storage`, `interlock_block` (`0`=none, `1`=rev, `2`=not_parked, `3`=acc_off, `4`=low_batt, `5`=stale_vip, `6`=unverified_backup), `flags`",
            site_brief: "storage backing & revert/update interlocks",
            capability: CapabilityId::LifecycleStockRevertAndUpdate,
        },
        HalOpcode::EvtVolumeUi => HalOpcodeMeta {
            opcode: op,
            wire_name: "EvtVolumeUi",
            is_command: false,
            payload_spec: "`8 B`",
            wire_details: "`display_stream`, `latched_stream`, `level`, `max_level`, `music_muted`, `user_initiated` (`1`=driver action, `0`=silent HW sync), `event_origin` (`0`=UserKnob, `1`=UserSwc, `2`=UserMute, `3`=HwSync)",
            site_brief: "normalized volume event (origin 0..=3, user_initiated)",
            capability: CapabilityId::AudioVolumeAndMute,
        },
        HalOpcode::EvtYieldDrmMaster => HalOpcodeMeta {
            opcode: op,
            wire_name: "EvtYieldDrmMaster",
            is_command: false,
            payload_spec: "`4 B`",
            wire_details: "`reason:u8` (`1`=Reverse, `2`=Recovery, `3`=BootPrompt), `deadline_ms:u16` (`150 ms` FMVSS 111 Reverse; `500 ms` non-lethal BootPrompt)",
            site_brief: "cooperative DRM drop request (Reverse 150 ms / BootPrompt 500 ms)",
            capability: CapabilityId::DisplayDrmFailoverHandover,
        },
        HalOpcode::EvtFlightRecorder => HalOpcodeMeta {
            opcode: op,
            wire_name: "EvtFlightRecorder",
            is_command: false,
            payload_spec: "`12 B`",
            wire_details: "`chunk_index:u16`, `total_chunks:u16`, `total_entries:u32`, `dropped_entries:u32` + `FLIGHT_LOG` TLV",
            site_brief: "chunked 64 KiB diagnostic ring + FLIGHT_LOG TLV",
            capability: CapabilityId::DiagnosticsFlightRecorder,
        },
        HalOpcode::EvtTimeObservation => HalOpcodeMeta {
            opcode: op,
            wire_name: "EvtTimeObservation",
            is_command: false,
            payload_spec: "`32 B`",
            wire_details: "`utc_ms:i64`, `observed_mono_ms:u64`, `uncertainty_ms:u32`, `utc_offset_min:i16`, `dst_offset_min:i16`, `source:u8` (`0..=4`), `flags:u8` (`valid/has_offset/has_dst/has_uncertainty`)",
            site_brief: "normalized per-source time observation (GNSS/RTC/bus/sim)",
            capability: CapabilityId::TelemetryWallClockAndGpsUtc,
        },
        HalOpcode::EvtUsbBundleReady => HalOpcodeMeta {
            opcode: op,
            wire_name: "EvtUsbBundleReady",
            is_command: false,
            payload_spec: "`16 B` + TLVs",
            wire_details: "`flags` (`present/can_install/has_initramfs`), `schema:u8`, `kernel_bytes:u32`, `initramfs_bytes:u32`, `total_bytes:u32` + opt `BUNDLE_NAME`, `BUNDLE_VERSION`, `BUNDLE_BOARD`, `BUNDLE_SHA256`, `BUNDLE_PATH`",
            site_brief: "verified removable USB OS bundle insert/remove notification",
            capability: CapabilityId::LifecycleStockRevertAndUpdate,
        },
        HalOpcode::EvtPowertrain => HalOpcodeMeta {
            opcode: op,
            wire_name: "EvtPowertrain",
            is_command: false,
            payload_spec: "`32 B`",
            wire_details: "`valid_mask:u32` (`MZD_PT_VALID_*`), `odometer_km:u32`, `engine_rpm:u16`, `pcm_speed_kph_x100:u16`, `accel_pedal_raw:u16`, `baro_kpa:u16`, `can_battery_mv:u16`, `coolant_temp_c:i16`, `ambient_temp_c:i16`, `fuel_level_raw:u8`, `steering_torque:i8`, `epas_assist_power:u8`",
            site_brief: "merged powertrain, coolant, ambient, fuel, odometer & EPAS telemetry",
            capability: CapabilityId::TelemetryPowertrainAndOdometer,
        },
        HalOpcode::EvtGnssFix => HalOpcodeMeta {
            opcode: op,
            wire_name: "EvtGnssFix",
            is_command: false,
            payload_spec: "`48 B` + TLVs",
            wire_details: "`observed_mono_ms:u64`, `utc_ms:i64` (rollover-normalized), `valid_mask:u32` (`MZD_GNSS_VALID_*`), `lat_e7:i32`, `lon_e7:i32`, `alt_mm:i32`, `geoid_sep_mm:i32`, `speed_cm_s:u32`, `heading_mdeg:u32`, `hdop_e2:u16`, `fix_quality:u8` (`0..=3`), `satellites:u8` + `0..=4` `NMEA_SENTENCE` (`0x0019`, `<= 120 B` checksum-verified ASCII)",
            site_brief: "normalized onboard GNSS fix + bounded verified NMEA TLVs",
            capability: CapabilityId::TelemetryWallClockAndGpsUtc,
        },
        HalOpcode::EvtVehicleCapabilities => HalOpcodeMeta {
            opcode: op,
            wire_name: "EvtVehicleCapabilities",
            is_command: false,
            payload_spec: "`32 B`",
            wire_details: "Opt-in (`GUEST_CAP_EXTENDED_TELEMETRY`): `observed_blocks_mask:u32` (`MZD_VEH_CAP_BLK_*`), `feature_flags:u32` (`MZD_VEH_CAP_FEAT_*`), `vehicle_type:u16`, `tire_circumference_mm:u16`, `brand`/`body_style`/`fuel_capability`/`gearbox_type` (`0x0123 C103`), `amp_type`/`regen_type` (`BF10`), `bsm_type` (`BF07`), `pcs_mrcc_type` (`BF05`), `psm_type` (`BF04`), `hud_type` (`0x0134`), `destination_region`/`drive_type` (`BF01`/`BF11`)",
            site_brief: "opt-in Mazda as-built trim, hardware config & equipment flags",
            capability: CapabilityId::TelemetryVehicleCapabilities,
        },
        HalOpcode::EvtKeylessAndDriver => HalOpcodeMeta {
            opcode: op,
            wire_name: "EvtKeylessAndDriver",
            is_command: false,
            payload_spec: "`20 B`",
            wire_details: "Opt-in (`GUEST_CAP_EXTENDED_TELEMETRY`): `valid_mask:u32` (`MZD_KEYLESS_VALID_*`), `engine_start_key:u16` (`0x0176` `0..=5`, `0xFFFF` unseen), `transmitter_no` (`0x0105 p[11]`), `door_lock_state`, `key_flags` (`MZD_KEY_FLAG_*`), `lamp_key_red`, `escl_display`",
            site_brief: "opt-in SmartKey status, fob alerts & Eng_StartKey driver ID",
            capability: CapabilityId::TelemetryDriverKeyIdentity,
        },
        HalOpcode::EvtBodyLightingWipers => HalOpcodeMeta {
            opcode: op,
            wire_name: "EvtBodyLightingWipers",
            is_command: false,
            payload_spec: "`24 B`",
            wire_details: "Opt-in (`GUEST_CAP_EXTENDED_TELEMETRY`): `valid_mask:u32` (`MZD_BODY_VALID_*`), `doors_ajar_mask` (4 cabin doors `0x0122`), `turn_hazard_mask`, `exterior_lamp_mask`, `headlight_mode`, `rls_*`, `front_wiper_state`, `rear_wiper_active`, `washer_fluid_level`, `brake_fluid_level`, `oil_pressure_warn`",
            site_brief: "opt-in 4 cabin doors, exterior lamps, turn/hazard & wipers",
            capability: CapabilityId::TelemetryBodyLightingWipers,
        },
        HalOpcode::EvtSafetyAndAdas => HalOpcodeMeta {
            opcode: op,
            wire_name: "EvtSafetyAndAdas",
            is_command: false,
            payload_spec: "`32 B`",
            wire_details: "Opt-in (`GUEST_CAP_EXTENDED_TELEMETRY`): `valid_mask:u32` (`MZD_SAFETY_VALID_*`), `occupant_flags` (`0x010D` belts/airbag/crash `0x0A`), `rcm_ril_req`/`ocs_status`/`pad_ind`, `bsm_*`/`rcta_*` (`0x0110`), indirect `tpms_*` (`0x0120`), `dsc_active_flags`/`abs_lamp`/`slip_lamp` (`0x0104`), `scbs_status` (`0x010C`), `adas_lamps_acc_ldw_hbc` (`0x010E`), `adas_fault_flags` (`0x010C`/`0x010E`/`0x0151`)",
            site_brief: "opt-in seatbelts, airbags, BSM/RCTA, indirect TPMS & ADAS",
            capability: CapabilityId::TelemetrySafetyAndAdas,
        },
        HalOpcode::EvtParkingSensors => HalOpcodeMeta {
            opcode: op,
            wire_name: "EvtParkingSensors",
            is_command: false,
            payload_spec: "`16 B`",
            wire_details: "Opt-in (`GUEST_CAP_EXTENDED_TELEMETRY`): `valid_mask:u8` (`MZD_PARKING_VALID_*`), `status_flags:u8` (`MZD_PARKING_STATUS_*`), `sys_variation` (`0x0114 p[9]`), `zones[6]` (`[fl, fc, fr, rl, rc, rr]` `0..=7`), `camera_view_status` (`0x0102 p[9]`), `view_system_status` (`0x0102 p[7]`)",
            site_brief: "opt-in 6-zone parking sonar & camera view status",
            capability: CapabilityId::TelemetryParkingSensors,
        },
        HalOpcode::EvtVehicleDynamics => HalOpcodeMeta {
            opcode: op,
            wire_name: "EvtVehicleDynamics",
            is_command: false,
            payload_spec: "`24 B`",
            wire_details: "Opt-in (`GUEST_CAP_EXTENDED_TELEMETRY`, rate-limited `<= 20 Hz`): `valid_mask:u32` (`MZD_DYNAMICS_VALID_*`), raw counts + QF (`0x0116` yaw/long/brake, `0x0169 0xD902` lat), and calibrated `yaw_rate_deg_s_x10:i16`, `lat_accel_cm_s2:i16`, `long_accel_cm_s2:i16`, `brake_pressure_kpa:i16` (`i16::MIN` = invalid/SNA)",
            site_brief: "opt-in <= 20 Hz calibrated yaw rate, G-forces & brake pressure",
            capability: CapabilityId::TelemetryVehicleDynamics,
        },
        HalOpcode::EvtEnergyEconomy => HalOpcodeMeta {
            opcode: op,
            wire_name: "EvtEnergyEconomy",
            is_command: false,
            payload_spec: "`48 B`",
            wire_details: "Opt-in (`GUEST_CAP_EXTENDED_TELEMETRY`): `valid_mask:u32` (`MZD_EEM_VALID_*`, bits `0..=15`), unwrapped mod-255 `odo_pulse_total`/`fuel_pulse_total`, `cluster_avg_fuel_raw`, i-ELOOP `svd_fuel_*`/`regen_power`/`elec_load`/bars/flow/SOC/`regen_ctl_stat`, `0x0153` DC-DC (`dcdc_flags`, `dcdc_out_u_rq`, `dcdc_soc_chrg_over_u_rq`), live 12 V `battery_soc_pct_x10` (`0x015E` `0.1%` / `0x0123 BF00` `0.5%`), `istop_flags` (`MZD_ISTOP_FLAG_*`), `siss_*`, `cyl_state`, units & race-free equipment flags",
            site_brief: "opt-in i-ELOOP, fuel economy, i-stop & cylinder telemetry",
            capability: CapabilityId::TelemetryCanMaintenanceReset,
        },
        HalOpcode::EvtHudStatus => HalOpcodeMeta {
            opcode: op,
            wire_name: "EvtHudStatus",
            is_command: false,
            payload_spec: "`12 B`",
            wire_details: "Opt-in (`GUEST_CAP_EXTENDED_TELEMETRY`): `valid_mask:u32` (`MZD_HUD_VALID_*`), `equipped` (`0x0124 p[9]`), `active` (`0x0134 p[10]`), `hud_type` (`0`=None,`1`=Mono,`2`=Color,`3`=J78), `owner` (`MZD_HUD_SRC_*` or `0xFF`), `tsr_status` (`0x014F p[2]`), `tsr_mode` (`0x014F p[1]`)",
            site_brief: "opt-in ADD HUD equipment, type, active, owner & TSR status",
            capability: CapabilityId::ActiveDrivingDisplayHud,
        },
        HalOpcode::EvtMaintenance => HalOpcodeMeta {
            opcode: op,
            wire_name: "EvtMaintenance",
            is_command: false,
            payload_spec: "`24 B`",
            wire_details: "Opt-in (`GUEST_CAP_EXTENDED_TELEMETRY`): `valid_mask:u32` (`MZD_MAINT_VALID_*`), `oil_deterioration_pct` (`0..=100` in 10% steps or `0xFF` SNA), oil warn/active/reset_echo (`0x0157`), `oil_level_monitor`/`sens_warn` (`0x011E`), `maint_wrench_active` (`0x0143` slot 1 `MntSwtch_B_Actl`: HEC fixed-schedule / Canada flexible-oil inhibit, NOT a live dash wrench telltale; `MAINT_VALID_FIXED_SCHED_INHIBIT`), `fuel_type`/`ols_variant` (`0x0121`)",
            site_brief: "opt-in oil life %, oil level, schedule inhibit & engine config",
            capability: CapabilityId::TelemetryCanMaintenanceReset,
        },
        HalOpcode::EvtVehicleWarnings => HalOpcodeMeta {
            opcode: op,
            wire_name: "EvtVehicleWarnings",
            is_command: false,
            payload_spec: "`24 B`",
            wire_details: "Opt-in (`GUEST_CAP_EXTENDED_TELEMETRY`): `warning_bits_lo:u64` (29 pairwise-disjoint `MZD_WARN_*` telltales across `0x0157`/`0x0106`/`0x0143`/`0x0102`/`0x0158`), `valid_mask:u32` (`MZD_WARN_SRC_*`), `tpms_state_raw` (`0x0143 p[8]`), `coolant_warn_raw` (`0x0143 p[4]`: `1`/`2`=overheat, `3`=cold blue), `epb_disp_raw` (`0x0102 p[2]`)",
            site_brief: "opt-in read-only vehicle warning telltales across 5 VIP sources",
            capability: CapabilityId::TelemetryVehicleWarnings,
        },
        HalOpcode::EvtBtDeviceBonded => HalOpcodeMeta {
            opcode: op,
            wire_name: "EvtBtDeviceBonded",
            is_command: false,
            payload_spec: "`4 B` + TLVs",
            wire_details: "Opt-in (`GUEST_CAP_BT_PAIRING_EVENTS`): `flags:u8` (`bit0`=connected, `bit1`=repaired) + `BT_ADDRESS`, opt `BT_NAME`; authoritative edge event for newly bonded or same-phone re-paired device",
            site_brief: "opt-in authoritative Bluetooth bond / re-pair edge event",
            capability: CapabilityId::BluetoothPairingAndDevices,
        },
        HalOpcode::EvtBtPairingEnded => HalOpcodeMeta {
            opcode: op,
            wire_name: "EvtBtPairingEnded",
            is_command: false,
            payload_spec: "`4 B`",
            wire_details: "Opt-in (`GUEST_CAP_BT_PAIRING_EVENTS`): `reason:u8` (`0`=bonded, `1`=cancelled, `2`=timed_out, `3`=fault); authoritative edge event when a Layer-1 pairing window closes",
            site_brief: "opt-in authoritative Bluetooth pairing-window end reason",
            capability: CapabilityId::BluetoothPairingAndDevices,
        },
        HalOpcode::EvtVehicleClock => HalOpcodeMeta {
            opcode: op,
            wire_name: "EvtVehicleClock",
            is_command: false,
            payload_spec: "`16 B`",
            wire_details: "Opt-in (`GUEST_CAP_EXTENDED_TELEMETRY`): `observed_mono_ms:u64`, `global_real_time_ds:u32` (`0x0123 0xC000`, `0.1 s/LSB`, `u32::MAX` SNA), `ig_on_timer_s:u16` (`0x0123 0xBF00`, `1 s/LSB`, `u16::MAX` SNA), `flags:u8` (`MZD_VEHICLE_CLOCK_FLAG_*`), `power_mode_raw:u8` (`0x0123 0xC000 p[6]` `pwMdeExtern_D_Actl`); emitted immediately on first observation, power-mode change, or discontinuity, and rate-limited (`>= 10 s`) during steady monotonic ticking",
            site_brief: "opt-in BCM GlobalRealTime clock, IG-on timer & power mode",
            capability: CapabilityId::TelemetryWallClockAndGpsUtc,
        },
        HalOpcode::Ack => HalOpcodeMeta {
            opcode: op,
            wire_name: "Ack",
            is_command: false,
            payload_spec: "`0 B`",
            wire_details: "Header carries `status`, `id`, and `PERSISTED` flag + opt `DETAIL_TEXT` TLV",
            site_brief: "status, correlation id, PERSISTED & opt DETAIL_TEXT",
            capability: CapabilityId::ProtocolHandshakeAndAcks,
        },

        // ── Commands (`0x0100..=0x0170` + `0x0F00`) ──────────────────────
        HalOpcode::CmdSetVolume => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdSetVolume",
            is_command: true,
            payload_spec: "`4 B`: `[level:u8, stream:u8]`",
            wire_details: "Clamped `0..=max_volume` (`stream=0xFF` active latched, else `0..=4`)",
            site_brief: "set absolute volume (0..=max_volume)",
            capability: CapabilityId::AudioVolumeAndMute,
        },
        HalOpcode::CmdAdjustVolume => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdAdjustVolume",
            is_command: true,
            payload_spec: "`4 B`: `[delta:i32]`",
            wire_details: "Scale-agnostic relative step on active latched stream",
            site_brief: "relative volume step on active latched stream",
            capability: CapabilityId::AudioVolumeAndMute,
        },
        HalOpcode::CmdSetMute => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdSetMute",
            is_command: true,
            payload_spec: "`4 B`: `[muted:u8]`",
            wire_details: "Music-only mute invariant (`media` only; preserves `latched_stream`)",
            site_brief: "music-only mute (preserves active Nav/Call latch)",
            capability: CapabilityId::AudioVolumeAndMute,
        },
        HalOpcode::CmdSetAudioFocus => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdSetAudioFocus",
            is_command: true,
            payload_spec: "`4 B`: `[stream:u8, active:u8]`",
            wire_details: "Priority `call > voice > nav|chime > media`; `voice`/`call` auto-enables `MSG_MIC_PWR_EN`",
            site_brief: "claim/release stream focus (auto mic bias)",
            capability: CapabilityId::AudioFocusAndMicBias,
        },
        HalOpcode::CmdSetVolumeHudHold => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdSetVolumeHudHold",
            is_command: true,
            payload_spec: "`4 B`: `[active:u8]`",
            wire_details: "Keeps `nav`/`voice`/`call` latched during ~3 s Volume HUD hold",
            site_brief: "hold active prompt stream latch for HUD",
            capability: CapabilityId::AudioVolumeAndMute,
        },
        HalOpcode::CmdSetEq => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdSetEq",
            is_command: true,
            payload_spec: "`4 B`: `[param:u8, value:i8]`",
            wire_details: "`0`=bass/`1`=treble (`-6..=6`), `2`=fade/`3`=bal (`-8..=8`), `4`=speed_vol (`0..=7`), `5`=centerpoint/`6`=audiopilot (`0..=1`, Bose); blocked in Reverse",
            site_brief: "set Bose/Std EQ param (0..=6)",
            capability: CapabilityId::AudioBoseEq,
        },
        HalOpcode::CmdSetBrightness => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdSetBrightness",
            is_command: true,
            payload_spec: "`4 B`: `[percent:u8]`",
            wire_details: "`0..=100`, mapped through Stock `74.00.324A` Day / Night / Reverse-floor curves",
            site_brief: "set backlight 0..=100% (Stock PWM curves)",
            capability: CapabilityId::DisplayBacklightControl,
        },
        HalOpcode::CmdSetBrightnessStep => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdSetBrightnessStep",
            is_command: true,
            payload_spec: "`4 B`: `[step:i8]`",
            wire_details: "Direct Stock 11-step Day trim index (`-5..=5`)",
            site_brief: "set Stock 11-step Day trim (-5..=+5)",
            capability: CapabilityId::DisplayBacklightControl,
        },
        HalOpcode::CmdSetNightMode => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdSetNightMode",
            is_command: true,
            payload_spec: "`4 B`: `[mode:u8]`",
            wire_details: "`0`=auto, `1`=day, `2`=night",
            site_brief: "set day/night policy (auto/day/night)",
            capability: CapabilityId::DisplayBacklightControl,
        },
        HalOpcode::CmdSetScreenOff => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdSetScreenOff",
            is_command: true,
            payload_spec: "`4 B`: `[off:u8]`",
            wire_details: "Smooth 380 ms dim-to-black; Layer 1 auto-wakes smoothly on input (`0 ms` Reverse bypass)",
            site_brief: "smooth 380 ms dim-to-black (auto-wakes)",
            capability: CapabilityId::DisplayBacklightControl,
        },
        HalOpcode::CmdSetScreenOffTimeout => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdSetScreenOffTimeout",
            is_command: true,
            payload_spec: "`4 B`: `[secs:u16, wake_nav:u8]`",
            wire_details: "Any `u16` (`0`=off, `1..=65535` s night auto-dim); `wake_nav`: `0`/`1`/`0xFF`=unchanged",
            site_brief: "auto-dim timeout (u16 s) + wake-on-nav option",
            capability: CapabilityId::DisplayBacklightControl,
        },
        HalOpcode::CmdClaimDrmMaster => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdClaimDrmMaster",
            is_command: true,
            payload_spec: "`0 B`",
            wire_details: "Atomically yields `mzdd` DRM Reverse failover (`DRM_FAILOVER -> 0`) before Guest `drmSetMaster`",
            site_brief: "atomically yield mzdd DRM failover to Guest",
            capability: CapabilityId::DisplayDrmFailoverHandover,
        },
        HalOpcode::CmdSetNightTrimStep => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdSetNightTrimStep",
            is_command: true,
            payload_spec: "`4 B`: `[step:i8]`",
            wire_details: "Direct Stock `74.00.324A` Night curve trim step (`-5..=+5`)",
            site_brief: "set Stock Night curve trim (-5..=+5)",
            capability: CapabilityId::DisplayBacklightControl,
        },
        HalOpcode::CmdDrmYielded => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdDrmYielded",
            is_command: true,
            payload_spec: "`0 B`",
            wire_details: "Default (`caps=0`) Guest confirms DRM master dropped after `EvtYieldDrmMaster` (`SO_PEERCRED` verified)",
            site_brief: "confirm DRM master dropped (SO_PEERCRED)",
            capability: CapabilityId::DisplayDrmFailoverHandover,
        },
        HalOpcode::CmdSetBacklightScale => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdSetBacklightScale",
            is_command: true,
            payload_spec: "`4 B`: `[scale_pct:u8, rsv:u8, ramp_ms:u16]`",
            wire_details: "Transient LVDS PWM multiplier (`0..=100%`, `0..=3000 ms` perceptual gamma-2.0, `0`=LED off; never persists, `0 ms` Reverse bypass & auto-reset on Guest disconnect)",
            site_brief: "transient LVDS backlight scale & ramp (0..=100%, 0..=3000 ms)",
            capability: CapabilityId::DisplayBacklightControl,
        },
        HalOpcode::CmdTuneRadio => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdTuneRadio",
            is_command: true,
            payload_spec: "`8 B`: `[freq_khz:u32, band:u8]`",
            wire_details: "NA FM `87700..=107900` (200 kHz), AM `530..=1710` (10 kHz)",
            site_brief: "direct tune FM/AM frequency in kHz",
            capability: CapabilityId::RadioTuneAndSeek,
        },
        HalOpcode::CmdReleaseTuner => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdReleaseTuner",
            is_command: true,
            payload_spec: "`0 B`",
            wire_details: "Return native FM to CMU media. Await `EvtTunerState` with state `Released` before handing over playback.",
            site_brief: "release the native tuner and confirm CMU media",
            capability: CapabilityId::RadioTuneAndSeek,
        },
        HalOpcode::CmdSeekRadio => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdSeekRadio",
            is_command: true,
            payload_spec: "`4 B`: `[up:u8]`",
            wire_details: "Hardware TAU seek up/down",
            site_brief: "hardware TAU seek up or down",
            capability: CapabilityId::RadioTuneAndSeek,
        },
        HalOpcode::CmdSetHudNav => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdSetHudNav",
            is_command: true,
            payload_spec: "`8 B` + TLVs",
            wire_details: "`[dist_m:u32, speed_lim:u16, src:u8]` + `HUD_MANEUVER`, opt `HUD_ROAD`; enforces TBT exclusivity & verified-HUD gate",
            site_brief: "ADD HUD turn-by-turn guidance (fail-closed)",
            capability: CapabilityId::ActiveDrivingDisplayHud,
        },
        HalOpcode::CmdSetHudBrightness => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdSetHudBrightness",
            is_command: true,
            payload_spec: "`4 B`: `[percent:u8]`",
            wire_details: "Fails closed (`Unsupported`/`DisabledByPolicy`) if ADD HUD absent",
            site_brief: "ADD HUD brightness 0..=100% (fail-closed)",
            capability: CapabilityId::ActiveDrivingDisplayHud,
        },
        HalOpcode::CmdClearHud => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdClearHud",
            is_command: true,
            payload_spec: "`4 B`: `[source:u8]`",
            wire_details: "Clears active ADD HUD owned by `source`",
            site_brief: "clear active ADD HUD guidance",
            capability: CapabilityId::ActiveDrivingDisplayHud,
        },
        HalOpcode::CmdSetVehicleSetting => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdSetVehicleSetting",
            is_command: true,
            payload_spec: "`8 B` + opt `SETTING_KEY`",
            wire_details: "`[kind:u8, _, key_id:u16, val:i32]` (`MZD_VEH_SETTING_*`, `0`=custom TLV); range-checked, blocked in Reverse",
            site_brief: "write typed BCM vehicle setting (fail-closed)",
            capability: CapabilityId::VehicleSettingsBcm,
        },
        HalOpcode::CmdMaintenanceAction => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdMaintenanceAction",
            is_command: true,
            payload_spec: "`8 B`: `[action:u8, val:u8, _, _, dist:u32]`",
            wire_details: "`0`=PollEngineConf (read-only), `1`=ResetOilDeterioration (`0x0131 [DD 4A 03]` + 2 s `0x00` release), `2..=8`=sched dist/period/resets (`DD 4F 01` + 1 s `0x00` release)/oil-mode (`DD 4A 01|02` + 2 s `0x00` release); writes require parked + IG-ON (`IgnitionState::Run`) + non-Reverse",
            site_brief: "interlock-guarded oil/maintenance/fuel reset & poll",
            capability: CapabilityId::TelemetryCanMaintenanceReset,
        },
        HalOpcode::CmdBtStartPairing => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdBtStartPairing",
            is_command: true,
            payload_spec: "`0 B`",
            wire_details: "CarPlay-blind: forces `bt_coex_state=1`, sets `BT_PAIRING_ACTIVE` in `state.shm`, opens 120 s BlueZ pairing",
            site_brief: "open 120 s BT pairing + force bt_coex_state=1",
            capability: CapabilityId::RadioCoexSingleWriter,
        },
        HalOpcode::CmdBtCancelPairing => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdBtCancelPairing",
            is_command: true,
            payload_spec: "`0 B`",
            wire_details: "Immediately disables BlueZ `Discoverable` + `Pairable` & clears `BT_PAIRING_ACTIVE`",
            site_brief: "cancel BT pairing & clear BT_PAIRING_ACTIVE",
            capability: CapabilityId::RadioCoexSingleWriter,
        },
        HalOpcode::CmdBtRespondSsp => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdBtRespondSsp",
            is_command: true,
            payload_spec: "`4 B`: `[accepted:u8]` + `BT_ADDRESS`",
            wire_details: "Confirms/cancels 6-digit SSP request",
            site_brief: "accept/reject 6-digit Bluetooth SSP prompt",
            capability: CapabilityId::BluetoothPairingAndDevices,
        },
        HalOpcode::CmdBtConnect => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdBtConnect",
            is_command: true,
            payload_spec: "`0 B` + `BT_ADDRESS`",
            wire_details: "1-step phone switch / connect bonded Bluetooth device",
            site_brief: "connect bonded Bluetooth device",
            capability: CapabilityId::BluetoothPairingAndDevices,
        },
        HalOpcode::CmdBtDisconnect => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdBtDisconnect",
            is_command: true,
            payload_spec: "`0 B` + `BT_ADDRESS`",
            wire_details: "Non-destructive disconnect of active Bluetooth device",
            site_brief: "disconnect Bluetooth device",
            capability: CapabilityId::BluetoothPairingAndDevices,
        },
        HalOpcode::CmdBtForget => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdBtForget",
            is_command: true,
            payload_spec: "`0 B` + `BT_ADDRESS`",
            wire_details: "Remove single Bluetooth bond",
            site_brief: "remove Bluetooth bond",
            capability: CapabilityId::BluetoothPairingAndDevices,
        },
        HalOpcode::CmdBtClearAll => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdBtClearAll",
            is_command: true,
            payload_spec: "`0 B`",
            wire_details: "Clears all BT bonds on `hci0`",
            site_brief: "clear all Bluetooth bonds on hci0",
            capability: CapabilityId::BluetoothPairingAndDevices,
        },
        HalOpcode::CmdSetRadioCoex => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdSetRadioCoex",
            is_command: true,
            payload_spec: "`4 B`: `[wifi_priority:u8]`",
            wire_details: "Sole-writer `wl12xx/bt_coex_state` (`1`=`coex=0`, `0`=`coex=1`); unconditionally forced to `coex=1` while `CmdBtStartPairing` is active",
            site_brief: "single-writer wl12xx/bt_coex_state control",
            capability: CapabilityId::RadioCoexSingleWriter,
        },
        HalOpcode::CmdEvictWifiSta => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdEvictWifiSta",
            is_command: true,
            payload_spec: "`4 B`: `[ipv4:u8; 4]`",
            wire_details: "Async local AP (`wlan0`) STA eviction via live `hostapd` `DEAUTHENTICATE`: targeted client IPv4 in `192.168.100.100..=200`, or `0.0.0.0` to evict all non-service STAs while preserving protected `192.168.100.1:80` / `:22` TCP peers (other IPs return `BadRequest`)",
            site_brief: "evict local AP wlan0 Wi-Fi STA (targeted IPv4 or non-service all)",
            capability: CapabilityId::RadioCoexSingleWriter,
        },
        HalOpcode::CmdPowerHold => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdPowerHold",
            is_command: true,
            payload_spec: "`4 B`: `[hold:u8]`",
            wire_details: "Bounded `<= 50 s` inside `mzdd` (`53 s` safety ceiling inside VIP's `~60 s` post-CAN-sleep / `~63.8 s` post-ACC-OFF HW cut); `hold=0` returns `InhibitedByReverse` in Reverse",
            site_brief: "request bounded post-ACC power hold (<= 50 s)",
            capability: CapabilityId::PowerAccIgnitionAndQuiesce,
        },
        HalOpcode::CmdGuestReady => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdGuestReady",
            is_command: true,
            payload_spec: "`4 B`: `[caps:u32]`",
            wire_details: "`MZD_GUEST_CAP_REVERSE_RENDER` (`1 << 0` zero-interference Reverse opt-out) | `MZD_GUEST_CAP_BOOT_UI` (`1 << 1` zero-interference USB prompt opt-out) | `MZD_GUEST_CAP_EXTENDED_TELEMETRY` (`1 << 2` opt-in for `0x0018`..=`0x001E`/`0x0020`/`0x0021`/`0x0022`/`0x0025`) | `MZD_GUEST_CAP_BT_PAIRING_EVENTS` (`1 << 3` opt-in for `0x0023`/`0x0024`) | `MZD_GUEST_CAP_TUNER_STATE` (`1 << 4` opt-in for `0x0026`); `mzdd` writes `/run/mzd/healthy`, sets `GUEST_READY`, enters `boot_phase=2`",
            site_brief: "declare Guest ready (caps); mzdd writes healthy",
            capability: CapabilityId::PowerWatchdogAndReadiness,
        },
        HalOpcode::CmdPowerdownReady => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdPowerdownReady",
            is_command: true,
            payload_spec: "`0 B`",
            wire_details: "Guest finished flushing `$MZD_GUEST_DIR` after `EvtShutdownRequested`; returns `InhibitedByReverse` in Reverse",
            site_brief: "confirm Guest flushed storage within 250 ms",
            capability: CapabilityId::PowerAccIgnitionAndQuiesce,
        },
        HalOpcode::CmdGuestHeartbeat => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdGuestHeartbeat",
            is_command: true,
            payload_spec: "`4 B`: `[seq:u32]`",
            wire_details: "Optional 1 Hz Guest liveness signal",
            site_brief: "optional 1 Hz Guest liveness ping",
            capability: CapabilityId::PowerWatchdogAndReadiness,
        },
        HalOpcode::CmdSyncGuestStorage => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdSyncGuestStorage",
            is_command: true,
            payload_spec: "`0 B`",
            wire_details: "Requests immediate crash-safe flush of `$MZD_GUEST_DIR`",
            site_brief: "flush $MZD_GUEST_DIR to backing store",
            capability: CapabilityId::StorageGuestPersistence,
        },
        HalOpcode::CmdRebootStock => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdRebootStock",
            is_command: true,
            payload_spec: "`0 B`",
            wire_details: "Interlock-guarded reboot to Stock OS (stationary `0 km/h`, `ACC ON`, `>= 11.0 V`, not Reverse)",
            site_brief: "interlock-guarded reboot to Stock OS",
            capability: CapabilityId::LifecycleStockRevertAndUpdate,
        },
        HalOpcode::CmdUninstall => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdUninstall",
            is_command: true,
            payload_spec: "`0 B`",
            wire_details: "Interlock-guarded bit-exact uninstall back to Stock (requires verified backup)",
            site_brief: "interlock-guarded bit-exact factory uninstall",
            capability: CapabilityId::LifecycleStockRevertAndUpdate,
        },
        HalOpcode::CmdUsbUpdate => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdUsbUpdate",
            is_command: true,
            payload_spec: "`0..=1 B`: `[mode:u8]`",
            wire_details: "`0`=Install Fast-Boot (default on empty `0 B` payload; requires full flash interlock), `1`=Try Live (stationary, `ACC ON`, non-Reverse), `2`=Apply Staged OTA from `p4` (requires full flash interlock; no USB required)",
            site_brief: "interlock-guarded USB OS install (0), try-live (1), or staged OTA apply (2)",
            capability: CapabilityId::LifecycleStockRevertAndUpdate,
        },
        HalOpcode::CmdDumpFlightRecorder => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdDumpFlightRecorder",
            is_command: true,
            payload_spec: "`0 B`",
            wire_details: "Streams bounded `64 KiB` flight-recorder ring via `EvtFlightRecorder` (`0x0013`)",
            site_brief: "stream 64 KiB flight-recorder ring (0x0013)",
            capability: CapabilityId::DiagnosticsFlightRecorder,
        },
        HalOpcode::CmdEnterBootMenu => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdEnterBootMenu",
            is_command: true,
            payload_spec: "`0 B`",
            wire_details: "Interlock-guarded reboot/handover into standalone `mzd-boot` menu (stationary `0 km/h`, `ACC ON`, not Reverse)",
            site_brief: "interlock-guarded entry into standalone mzd-boot menu",
            capability: CapabilityId::LifecycleStockRevertAndUpdate,
        },
        HalOpcode::CmdPing => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdPing",
            is_command: true,
            payload_spec: "`0 B`",
            wire_details: "Zero-side-effect utility ping; identifies read-only CLI peers (`mzdctl bt info`, `mzdctl watch`) so disconnect never increments Guest crash-loop failover",
            site_brief: "zero-side-effect read-only utility peer handshake",
            capability: CapabilityId::DiagnosticsFlightRecorder,
        },
        HalOpcode::CmdCameraTestPattern => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdCameraTestPattern",
            is_command: true,
            payload_spec: "`4 B`: `[enabled:u8]`",
            wire_details: "Bench diagnostic only; rejected while moving or in Reverse",
            site_brief: "bench diagnostic camera test pattern",
            capability: CapabilityId::CameraBenchTestPattern,
        },
        HalOpcode::CmdSimInject => HalOpcodeMeta {
            opcode: op,
            wire_name: "CmdSimInject",
            is_command: true,
            payload_spec: "`4 B` `[sim_kind:u8]` + body",
            wire_details: "**Simulator only (`mzd-vm`)**; real `mzdd` ALWAYS fails closed with `Unsupported`",
            site_brief: "simulator-only inject (real mzdd -> Unsupported)",
            capability: CapabilityId::DiagnosticsSimInject,
        },
    }
}

// ── 4. Exhaustive `AudioEqParam` & `VehicleSettingKey` Tables ────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioEqParamMeta {
    pub param: AudioEqParam,
    pub name: &'static str,
    pub range_str: &'static str,
    pub default_val: i8,
    pub hardware_scope: &'static str,
    pub vip_pid: &'static str,
}

pub const ALL_AUDIO_EQ_PARAMS: &[AudioEqParam] = &[
    AudioEqParam::Bass,
    AudioEqParam::Treble,
    AudioEqParam::Fade,
    AudioEqParam::Balance,
    AudioEqParam::SpeedVolume,
    AudioEqParam::Centerpoint,
    AudioEqParam::Audiopilot,
];

pub const fn audio_eq_param_meta(param: AudioEqParam) -> AudioEqParamMeta {
    match param {
        AudioEqParam::Bass => AudioEqParamMeta {
            param,
            name: "Bass",
            range_str: "`-6..=+6`",
            default_val: 0,
            hardware_scope: "Bose & Standard (`Verified`)",
            vip_pid: "`0x2C` (signed `i8` `-6..=+6`)",
        },
        AudioEqParam::Treble => AudioEqParamMeta {
            param,
            name: "Treble",
            range_str: "`-6..=+6`",
            default_val: 0,
            hardware_scope: "Bose & Standard (`Verified`)",
            vip_pid: "`0x2E` (signed `i8` `-6..=+6`)",
        },
        AudioEqParam::Fade => AudioEqParamMeta {
            param,
            name: "Fade",
            range_str: "`-8..=+8`",
            default_val: 0,
            hardware_scope: "Bose & Standard (`Verified`)",
            vip_pid: "`0x30` (signed `i8` `-8..=+8`)",
        },
        AudioEqParam::Balance => AudioEqParamMeta {
            param,
            name: "Balance",
            range_str: "`-8..=+8`",
            default_val: 0,
            hardware_scope: "Bose & Standard (`Verified`)",
            vip_pid: "`0x32` (signed `i8` `-8..=+8`)",
        },
        AudioEqParam::SpeedVolume => AudioEqParamMeta {
            param,
            name: "SpeedVolume (ALC)",
            range_str: "`0..=7`",
            default_val: 0,
            hardware_scope: "**Standard only** (`Unsupported` if `bose_amp`)",
            vip_pid: "`0x34` (`0..=7`)",
        },
        AudioEqParam::Centerpoint => AudioEqParamMeta {
            param,
            name: "Centerpoint",
            range_str: "`0..=1` *(bool)*",
            default_val: 0,
            hardware_scope: "**Bose only** (`Unsupported` if `!bose_amp`)",
            vip_pid: "`0x83` (TX `1`=off/`2`=on; RX `0`/`1`)",
        },
        AudioEqParam::Audiopilot => AudioEqParamMeta {
            param,
            name: "Audiopilot",
            range_str: "`0..=1` *(bool)*",
            default_val: 0,
            hardware_scope: "**Bose only** (`Unsupported` if `!bose_amp`)",
            vip_pid: "`0x84` (TX `1`=off/`2`=on; RX `0`/`1`)",
        },
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VehicleSettingKeyMeta {
    pub key: VehicleSettingKey,
    pub enum_and_key: &'static str,
    pub value_kind_str: &'static str,
    pub meaning: &'static str,
}

pub const ALL_VEHICLE_SETTING_KEYS: &[VehicleSettingKey] = &[
    VehicleSettingKey::Custom,
    VehicleSettingKey::WalkAwayLock,
    VehicleSettingKey::ThreeBlinkTurnSignal,
    VehicleSettingKey::AutoHeadlightSensitivity,
    VehicleSettingKey::HudHeight,
    VehicleSettingKey::InteriorLightTimeoutSec,
    VehicleSettingKey::AutoRelockTimeSec,
    VehicleSettingKey::RainSensingWipers,
    VehicleSettingKey::DoorLockMode,
    VehicleSettingKey::HudBrightness,
    VehicleSettingKey::HudTilt,
    VehicleSettingKey::InteriorLightDoorOpenMin,
    VehicleSettingKey::HeadlightOffTimerSec,
    VehicleSettingKey::KeylessUnlockMode,
    VehicleSettingKey::KeylessBeepVolume,
    VehicleSettingKey::TurnSignalVolume,
    VehicleSettingKey::HeadlightOnWarningVol,
    VehicleSettingKey::BsmVolume,
    VehicleSettingKey::BsmEnabled,
    VehicleSettingKey::FuelTripASync,
    VehicleSettingKey::HighBeamControl,
    VehicleSettingKey::LdwsAlertSound,
    VehicleSettingKey::LdwsVolume,
    VehicleSettingKey::HudActive,
    VehicleSettingKey::HudAutoBrightness,
    VehicleSettingKey::HudCalibration,
    VehicleSettingKey::DistanceUnitMiles,
    VehicleSettingKey::TempUnitFahrenheit,
    VehicleSettingKey::DrlEnabled,
    VehicleSettingKey::ComingHomeLightSec,
    VehicleSettingKey::LeavingHomeLight,
    VehicleSettingKey::AfsEnabled,
    VehicleSettingKey::SbsEnabled,
    VehicleSettingKey::SbsWarningDistance,
    VehicleSettingKey::DrssEnabled,
    VehicleSettingKey::DrssWarningDistance,
    VehicleSettingKey::SbsVolume,
    VehicleSettingKey::ScbsEnabled,
    VehicleSettingKey::LdwsTiming,
    VehicleSettingKey::LdwsWarningSensitivity,
];

#[allow(clippy::too_many_lines)]
pub const fn vehicle_setting_key_meta(key: VehicleSettingKey) -> VehicleSettingKeyMeta {
    match key {
        VehicleSettingKey::Custom => VehicleSettingKeyMeta {
            key,
            enum_and_key: "`Custom` (`\"\"`)",
            value_kind_str: "`0` or `1`",
            meaning:
                "Custom string key carried in `MZD_TLV_SETTING_KEY` (`0x000F`); `mask_bit() == 0`",
        },
        VehicleSettingKey::WalkAwayLock => VehicleSettingKeyMeta {
            key,
            enum_and_key: "`WalkAwayLock` (`walk_away_lock`)",
            value_kind_str: "`0` (`Bool`)",
            meaning: "`0`=off, `1`=on: SSU `0x013B p[1]` / `0x0135 [DD 84]` Auto-lock doors on walk-away",
        },
        VehicleSettingKey::ThreeBlinkTurnSignal => VehicleSettingKeyMeta {
            key,
            enum_and_key: "`ThreeBlinkTurnSignal` (`three_blink_turn_signal`)",
            value_kind_str: "`0` (`Bool`)",
            meaning: "`0`=off, `1`=on: RBCM `0x013A p[5]` / `0x0129 [DD 16]` 3-flash lane-change turn signal",
        },
        VehicleSettingKey::AutoHeadlightSensitivity => VehicleSettingKeyMeta {
            key,
            enum_and_key: "`AutoHeadlightSensitivity` (`auto_headlight_sensitivity`)",
            value_kind_str: "`1` (`Int`)",
            meaning: "`1..=5` (`1`=Dark..`5`=Light): RBCM `0x013A p[7]` / `0x0129 [DD 18]` auto headlamp sensitivity",
        },
        VehicleSettingKey::HudHeight => VehicleSettingKeyMeta {
            key,
            enum_and_key: "`HudHeight` (`hud_height`)",
            value_kind_str: "`1` (`Int`)",
            meaning: "`-13..=+13`: ADD HUD `0x0124 b6`/`0x0115` (`14 - wire`) / `0x0133 [DD 5C]` vertical height",
        },
        VehicleSettingKey::InteriorLightTimeoutSec => VehicleSettingKeyMeta {
            key,
            enum_and_key: "`InteriorLightTimeoutSec` (`interior_light_timeout_sec`)",
            value_kind_str: "`1` (`Int`)",
            meaning: "`7|15|30|60` s (`7`=7.5 s): RBCM `0x013A p[2]` / `0x0129 [DD 13]` door-closed fade timeout (LUT `1↔15,2↔7,3↔30,4↔60`)",
        },
        VehicleSettingKey::AutoRelockTimeSec => VehicleSettingKeyMeta {
            key,
            enum_and_key: "`AutoRelockTimeSec` (`auto_relock_time_sec`, alias `auto_relock_s`)",
            value_kind_str: "`1` (`Int`)",
            meaning: "`30|60|90` s: SSU `0x013B p[2]` / `0x0135 [DD 85]` auto-relock delay if no door opens",
        },
        VehicleSettingKey::RainSensingWipers => VehicleSettingKeyMeta {
            key,
            enum_and_key: "`RainSensingWipers` (`rain_sensing_wipers`)",
            value_kind_str: "`0` (`Bool`)",
            meaning: "`0`=off, `1`=on: RBCM `0x013A p[6]` / `0x0129 [DD 17]` automatic rain-sensing wipers",
        },
        VehicleSettingKey::DoorLockMode => VehicleSettingKeyMeta {
            key,
            enum_and_key: "`DoorLockMode` (`door_lock_mode`)",
            value_kind_str: "`1` (`Int`)",
            meaning: "`0..=5` (AT6 `DA 24` `5↔0x0A`), `0..=4` (AT5 `DD 12`), or `0..=2` (MT `DD 1A`): RBCM `0x013A` auto door-lock mode",
        },
        VehicleSettingKey::HudBrightness => VehicleSettingKeyMeta {
            key,
            enum_and_key: "`HudBrightness` (`hud_brightness`)",
            value_kind_str: "`1` (`Int`)",
            meaning: "`-20..=+20`: ADD HUD `0x0161` / `0x0133 [DD 60]` (`wire = b + 20`) manual brightness offset",
        },
        VehicleSettingKey::HudTilt => VehicleSettingKeyMeta {
            key,
            enum_and_key: "`HudTilt` (`hud_tilt`)",
            value_kind_str: "`1` (`Int`)",
            meaning: "`-3..=+3`: WHUD/J78 (`hud_type == 2`) `0x0124 b12` / `0x0133 [D9 1C]` (`wire = r + 3`) horizon tilt",
        },
        VehicleSettingKey::InteriorLightDoorOpenMin => VehicleSettingKeyMeta {
            key,
            enum_and_key: "`InteriorLightDoorOpenMin` (`interior_light_door_open_min`)",
            value_kind_str: "`1` (`Int`)",
            meaning: "`10|30|60` min: RBCM `0x013A p[3]` / `0x0129 [DD 14]` door-open interior light timeout (LUT `1↔30,2↔60,3↔10`)",
        },
        VehicleSettingKey::HeadlightOffTimerSec => VehicleSettingKeyMeta {
            key,
            enum_and_key: "`HeadlightOffTimerSec` (`headlight_off_timer_sec`)",
            value_kind_str: "`1` (`Int`)",
            meaning: "`0|30|60|90|120` s: RBCM `0x013A p[4]` / `0x0129 [DD 15]` headlight auto-off timer",
        },
        VehicleSettingKey::KeylessUnlockMode => VehicleSettingKeyMeta {
            key,
            enum_and_key: "`KeylessUnlockMode` (`keyless_unlock_mode`)",
            value_kind_str: "`1` (`Int`)",
            meaning: "`0`=All Doors, `1`=Driver Once / All Twice: SSU `0x013B p[3]` / `0x0135 [DD 86]`",
        },
        VehicleSettingKey::KeylessBeepVolume => VehicleSettingKeyMeta {
            key,
            enum_and_key: "`KeylessBeepVolume` (`keyless_beep_volume`)",
            value_kind_str: "`1` (`Int`)",
            meaning: "`0..=3` (`0`=Off, `1`=Low, `2`=Medium, `3`=High): SSU `0x013B p[4]` / `0x0135 [DD 87]`",
        },
        VehicleSettingKey::TurnSignalVolume => VehicleSettingKeyMeta {
            key,
            enum_and_key: "`TurnSignalVolume` (`turn_signal_volume`)",
            value_kind_str: "`1` (`Int`)",
            meaning: "`0`=Low, `1`=High: HEC `0x0139 p[5]` / `0x012F [DD 7A]` turn signal click volume",
        },
        VehicleSettingKey::HeadlightOnWarningVol => VehicleSettingKeyMeta {
            key,
            enum_and_key: "`HeadlightOnWarningVol` (`headlight_on_warning_vol`)",
            value_kind_str: "`1` (`Int`)",
            meaning: "`0..=2` (`0`=Off, `1`=Low, `2`=High): HEC `0x0139 p[3]` / `0x012F [DD 78]` lights-on chime volume",
        },
        VehicleSettingKey::BsmVolume => VehicleSettingKeyMeta {
            key,
            enum_and_key: "`BsmVolume` (`bsm_volume`)",
            value_kind_str: "`1` (`Int`)",
            meaning: "`0..=2` (`0`=Off, `1`=Low, `2`=High): HEC `0x0139 p[9]` / `0x012F [DD 7E]` blind-spot monitor alert volume",
        },
        VehicleSettingKey::BsmEnabled => VehicleSettingKeyMeta {
            key,
            enum_and_key: "`BsmEnabled` (`bsm_enabled`)",
            value_kind_str: "`0` (`Bool`)",
            meaning: "`0`=off, `1`=on: HEC2 `0x016E p[6]` / `0x012F [D9 36]` blind-spot monitoring master enable",
        },
        VehicleSettingKey::FuelTripASync => VehicleSettingKeyMeta {
            key,
            enum_and_key: "`FuelTripASync` (`fuel_trip_a_sync`)",
            value_kind_str: "`0` (`Bool`)",
            meaning: "`0`=off, `1`=on: HEC `0x0139 p[11]` / `0x012F [DD 80]` sync avg fuel economy reset with Trip A",
        },
        VehicleSettingKey::HighBeamControl => VehicleSettingKeyMeta {
            key,
            enum_and_key: "`HighBeamControl` (`high_beam_control`)",
            value_kind_str: "`0` (`Bool`)",
            meaning: "`0`=off, `1`=on: FSC2 `0x013F p[1]` / `0x0127 [DD 0B]` automatic high-beam control (HBC)",
        },
        VehicleSettingKey::LdwsAlertSound => VehicleSettingKeyMeta {
            key,
            enum_and_key: "`LdwsAlertSound` (`ldws_alert_sound`)",
            value_kind_str: "`1` (`Int`)",
            meaning: "`0`=Beep, `1`=Rumble, `2`=Vibration: HEC `0x0139 p[4]` / `0x012F [DD 79]` LDWS alert sound",
        },
        VehicleSettingKey::LdwsVolume => VehicleSettingKeyMeta {
            key,
            enum_and_key: "`LdwsVolume` (`ldws_volume`)",
            value_kind_str: "`1` (`Int`)",
            meaning: "`0`=Low, `1`=Medium, `2`=High: HEC `0x0139 p[8]` / `0x012F [DD 7D]` LDWS alert volume",
        },
        VehicleSettingKey::HudActive => VehicleSettingKeyMeta {
            key,
            enum_and_key: "`HudActive` (`hud_active`)",
            value_kind_str: "`0` (`Bool`)",
            meaning: "`0`=off, `1`=on: ADD HUD `0x0134 b8` / `0x0133 [DD 5D]` display active enable",
        },
        VehicleSettingKey::HudAutoBrightness => VehicleSettingKeyMeta {
            key,
            enum_and_key: "`HudAutoBrightness` (`hud_auto_brightness`)",
            value_kind_str: "`0` (`Bool`)",
            meaning: "`1`=Auto (`wire 0`), `0`=Manual (`wire 1`): ADD HUD `0x0178` / `0x0133 [DD 5F]` auto brightness control",
        },
        VehicleSettingKey::HudCalibration => VehicleSettingKeyMeta {
            key,
            enum_and_key: "`HudCalibration` (`hud_calibration`)",
            value_kind_str: "`1` (`Int`)",
            meaning: "`-2..=+2`: ADD HUD `0x0177` / `0x0133 [DD 5E]` (`wire = c + 2`) auto-brightness calibration trim",
        },
        VehicleSettingKey::DistanceUnitMiles => VehicleSettingKeyMeta {
            key,
            enum_and_key: "`DistanceUnitMiles` (`distance_unit_miles`)",
            value_kind_str: "`0` (`Bool`)",
            meaning: "`0`=km (`wire 1`), `1`=mi (`wire 2`): Cluster `0x0124 b1/b2` / `0x0131 [DD 4C]` distance unit",
        },
        VehicleSettingKey::TempUnitFahrenheit => VehicleSettingKeyMeta {
            key,
            enum_and_key: "`TempUnitFahrenheit` (`temp_unit_fahrenheit`)",
            value_kind_str: "`0` (`Bool`)",
            meaning: "`0`=°C (`wire 1`), `1`=°F (`wire 2`): Cluster `0x0124 b3/b4` / `0x0131 [DD 4E]` temperature unit",
        },
        VehicleSettingKey::DrlEnabled => VehicleSettingKeyMeta {
            key,
            enum_and_key: "`DrlEnabled` (`drl_enabled`)",
            value_kind_str: "`0` (`Bool`)",
            meaning: "`0`=off, `1`=on: RBCM `0x013A p[8]` / `0x0129 [DD 19]` daytime running lights (trim-dependent)",
        },
        VehicleSettingKey::ComingHomeLightSec => VehicleSettingKeyMeta {
            key,
            enum_and_key: "`ComingHomeLightSec` (`coming_home_light_sec`)",
            value_kind_str: "`1` (`Int`)",
            meaning: "`0|30|60|90|120` s: RBCM `0x013A p[11]` / `0x0129 [DA 22]` coming-home light timer (trim-dependent)",
        },
        VehicleSettingKey::LeavingHomeLight => VehicleSettingKeyMeta {
            key,
            enum_and_key: "`LeavingHomeLight` (`leaving_home_light`)",
            value_kind_str: "`0` (`Bool`)",
            meaning: "`0`=off, `1`=on: RBCM `0x013A p[12]` / `0x0129 [DA 23]` leaving-home light enable (trim-dependent)",
        },
        VehicleSettingKey::AfsEnabled => VehicleSettingKeyMeta {
            key,
            enum_and_key: "`AfsEnabled` (`afs_enabled`)",
            value_kind_str: "`0` (`Bool`)",
            meaning: "`0`=off, `1`=on: HEC `0x0139 p[14]` / `0x012F [DF 51]` adaptive front-lighting system (AFS, trim-dependent)",
        },
        VehicleSettingKey::SbsEnabled => VehicleSettingKeyMeta {
            key,
            enum_and_key: "`SbsEnabled` (`sbs_enabled`)",
            value_kind_str: "`0` (`Bool`)",
            meaning: "`0`=off (`wire 1`), `1`=on (`wire 2`): CCM `0x0142 p[1]` / `0x012D [DD 30 01 DD 31]` Smart Brake Support (SBS) enable (gated on `0x0123 BF05` SBS trim; unified under `ScbsEnabled` on camera SCBS trims)",
        },
        VehicleSettingKey::SbsWarningDistance => VehicleSettingKeyMeta {
            key,
            enum_and_key: "`SbsWarningDistance` (`sbs_warning_distance`)",
            value_kind_str: "`1` (`Int`)",
            meaning: "`0`=Far, `1`=Near (`0..=1`, CCM `0x0142 p[2]` / `0x012D [DD 32]`, hidden in EU/UK `BF01=3|4`) or `0`=Far, `1`=Medium, `2`=Near (`0..=2`, camera FSC1 `0x013E p[8]` / `0x0125 [DA 27]`, active on camera SCBS trims `BF09=4|5`); exact trim bounds in `VEH_SETTING_DESC`",
        },
        VehicleSettingKey::DrssEnabled => VehicleSettingKeyMeta {
            key,
            enum_and_key: "`DrssEnabled` (`drss_enabled`)",
            value_kind_str: "`0` (`Bool`)",
            meaning: "`0`=off (`wire 1`), `1`=on (`wire 2`): CCM `0x0142 p[3]` / `0x012D [DD 30 01 DD 33]` Distance Recognition Support System (DRSS) enable (gated on `0x0123 BF05`)",
        },
        VehicleSettingKey::DrssWarningDistance => VehicleSettingKeyMeta {
            key,
            enum_and_key: "`DrssWarningDistance` (`drss_warning_distance`)",
            value_kind_str: "`1` (`Int`)",
            meaning: "`0`=Far (`wire 1`), `1`=Medium (`wire 2`), `2`=Near (`wire 3`): CCM `0x0142 p[4]` / `0x012D [DD 30 01 DD 34]` DRSS alert distance (gated on `0x0123 BF05`)",
        },
        VehicleSettingKey::SbsVolume => VehicleSettingKeyMeta {
            key,
            enum_and_key: "`SbsVolume` (`sbs_volume`)",
            value_kind_str: "`1` (`Int`)",
            meaning: "`0`=Off (`wire 1`), `1`=Low (`wire 2`), `2`=High (`wire 3`): HEC `0x0139 p[6]` / `0x012F [DD 76 01 DD 7B]` SBS/SCBS buzzer volume (gated on `0x0123 BF05` SBS or `BF09=4|5` camera SCBS)",
        },
        VehicleSettingKey::ScbsEnabled => VehicleSettingKeyMeta {
            key,
            enum_and_key: "`ScbsEnabled` (`scbs_enabled`)",
            value_kind_str: "`0` (`Bool`)",
            meaning: "`0`=off, `1`=on: Smart City Brake Support (SCBS) enable gated on `0x0123 BF09`: laser trims (`2|3`) use HEC `0x0118 p[6]` / `0x0131 [DD 51 0|1]`; camera trims (`4|5`) use FSC1 `0x013E p[7]` / `0x0125 [DD 01 01 DA 26 1|2]`",
        },
        VehicleSettingKey::LdwsTiming => VehicleSettingKeyMeta {
            key,
            enum_and_key: "`LdwsTiming` (`ldws_timing`)",
            value_kind_str: "`1` (`Int`)",
            meaning: "`0`=Adaptive (`wire 1`), `1`=Before Line (`wire 2`), `2`=At Line (`wire 3`), `3`=After Line (`wire 4`): FSC1 `0x013E p[1]` / `0x0125 [DD 01 01 DD 02]` (gated on `0x0123 BF06` LDW trim; NA advertises `1..=2`, non-NA `0..=3`)",
        },
        VehicleSettingKey::LdwsWarningSensitivity => VehicleSettingKeyMeta {
            key,
            enum_and_key: "`LdwsWarningSensitivity` (`ldws_warning_sensitivity`)",
            value_kind_str: "`1` (`Int`)",
            meaning: "`0`=Often (`wire 1`), `1`=Medium (`wire 3`, non-NA only), `2`=Rare (`wire 4`): FSC1 `0x013E p[2]` / `0x0125 [DD 01 01 DD 03]` LDWS warning sensitivity (sparse LUT, gated on `0x0123 BF06` LDW trim)",
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn all_hal_opcodes_list_is_complete_sorted_and_unique() {
        let mut discovered = Vec::new();
        for raw in 0u16..=u16::MAX {
            if let Ok(op) = HalOpcode::try_from(raw) {
                discovered.push(op);
            }
        }
        assert_eq!(
            ALL_HAL_OPCODES,
            discovered.as_slice(),
            "ALL_HAL_OPCODES must contain every HalOpcode in ascending numeric order"
        );
        let mut seen = HashSet::new();
        for &op in ALL_HAL_OPCODES {
            let meta = hal_opcode_meta(op);
            assert_eq!(meta.opcode, op);
            assert!(
                seen.insert(op as u16),
                "duplicate HalOpcode 0x{:04X}",
                op as u16
            );
            assert!(!meta.wire_name.is_empty());
            assert!(!meta.payload_spec.is_empty());
            assert!(!meta.wire_details.is_empty());
            assert!(!meta.site_brief.is_empty());
            assert!(
                ALL_CAPABILITIES.contains(&meta.capability),
                "HalOpcode {:?} references capability {:?} missing from ALL_CAPABILITIES",
                op,
                meta.capability
            );
        }
    }

    #[test]
    fn state_shm_fields_cover_exact_64_bytes_with_no_gaps_or_overlaps() {
        let mut cursor = 0usize;
        for &f in ALL_STATE_SHM_FIELDS {
            let m = state_shm_field_meta(f);
            assert_eq!(m.field, f);
            assert_eq!(
                m.offset, cursor,
                "state.shm field {} starts at {} (expected {})",
                m.name, m.offset, cursor
            );
            assert!(m.size > 0);
            if let Some(cap) = m.capability {
                assert!(ALL_CAPABILITIES.contains(&cap));
            }
            cursor += m.size;
        }
        assert_eq!(cursor, size_of::<MzdStateShm>());
    }

    #[test]
    fn state_shm_flags_are_contiguous_and_mapped() {
        for (idx, &flag) in ALL_STATE_SHM_FLAGS.iter().enumerate() {
            let m = state_shm_flag_meta(flag);
            assert_eq!(m.flag, flag);
            assert_eq!(usize::from(m.bit), idx);
            assert!(!m.name.is_empty());
            assert!(ALL_CAPABILITIES.contains(&m.capability));
        }
    }

    #[test]
    fn audio_eq_and_vehicle_setting_tables_cover_all_enum_values() {
        let mut eq_discovered = Vec::new();
        for raw in 0u8..=u8::MAX {
            if let Ok(p) = AudioEqParam::try_from(raw) {
                eq_discovered.push(p);
            }
        }
        assert_eq!(ALL_AUDIO_EQ_PARAMS, eq_discovered.as_slice());

        let mut bcm_discovered = Vec::new();
        for raw in 0u16..=u16::MAX {
            if let Ok(k) = VehicleSettingKey::try_from(raw) {
                bcm_discovered.push(k);
            }
        }
        assert_eq!(ALL_VEHICLE_SETTING_KEYS, bcm_discovered.as_slice());
    }

    #[test]
    fn all_capabilities_have_unique_ids_and_verified_claims_carry_evidence() {
        let mut seen = HashSet::new();
        for (idx, &id) in ALL_CAPABILITIES.iter().enumerate() {
            assert_eq!(
                id as usize, idx,
                "ALL_CAPABILITIES must list every CapabilityId in exact enum declaration order"
            );
            assert!(seen.insert(id), "duplicate CapabilityId {:?}", id);
            let e = capability_entry(id);
            assert_eq!(e.id, id);
            assert!(!e.title.is_empty());
            assert!(!e.notes.is_empty());
            assert!(!e.tech_note.is_empty());
            // Keep human-facing titles & summaries free of raw hex opcodes, env vars, and inline code jargon.
            assert!(
                !e.title.contains("0x") && !e.title.contains('$') && !e.title.contains('`'),
                "human title for {:?} should stay plain English (move wire jargon to tech_note): {:?}",
                id,
                e.title
            );
            assert!(
                !e.notes.contains("0x") && !e.notes.contains('$') && !e.notes.contains('`'),
                "human notes for {:?} should stay plain English (move wire jargon to tech_note): {:?}",
                id,
                e.notes
            );
            if e.status.requires_evidence() {
                let ev = e.evidence.unwrap_or_else(|| {
                    panic!(
                        "capability {:?} ({:?}) MUST carry VerificationEvidence",
                        id, e.status
                    )
                });
                assert!(!ev.file.is_empty());
                assert!(!ev.symbol.is_empty());
            } else {
                assert!(
                    e.evidence.is_none(),
                    "non-verified capability {:?} ({:?}) should not carry verified hardware evidence",
                    id,
                    e.status
                );
            }
        }

        // Every domain must have at least one capability entry.
        for &domain in CapabilityDomain::ALL {
            let count = ALL_CAPABILITIES
                .iter()
                .filter(|&&id| capability_entry(id).domain == domain)
                .count();
            assert!(count > 0, "domain {:?} has zero capability entries", domain);
        }

        // Exercise input/rotary/key exhaustive mappers.
        for raw in 0u8..=u8::MAX {
            if let Ok(k) = InputKind::try_from(raw) {
                assert!(ALL_CAPABILITIES.contains(&input_kind_capability(k)));
            }
            if let Ok(r) = RotaryId::try_from(raw) {
                assert!(ALL_CAPABILITIES.contains(&rotary_id_capability(r)));
            }
            if let Ok(key) = CarKey::try_from(raw) {
                assert!(ALL_CAPABILITIES.contains(&car_key_capability(key)));
            }
        }
    }
}
