// SPDX-License-Identifier: GPL-3.0-or-later
//! `mzd-carrier` — Generic Zero-Brick OS-Agnostic SD-Card Chainloader for Mazda Connect Gen-1 CMUs.
//!
//! Implements the full `docs/boot-spec.md` v1 specification:
//! - Strict `cmu-boot.toml` schema v1 parser & path-traversal validator (`manifest`)
//! - Streaming FIPS 180-4 SHA-256 verifier with symlink/containment checks (`sha256`, `verify`)
//! - Crash-safe anti-bootloop attempt counter (`state`) + healthy `settle` API
//! - Testable hardware/OS safety interlock boundary (`platform`) for Reverse GPIO (FMVSS 111),
//!   `hold-back` escape hatch, storage quiesce (`sync()` + `MS_REMOUNT | MS_RDONLY`), and
//!   `SYS_init_module(oc_kexec.ko)` compatible with stock Mazda Linux 3.0.35 ARMv7
//! - Chainload orchestrator (`engine`) and FAT32 `CMUBOOT` SD-card packer (`pack`)

pub mod bt_mgmt;
pub mod engine;
pub mod flash_helper;
pub mod kexec_stock;
pub mod manifest;
pub mod pack;
pub mod platform;
pub mod sha256;
pub mod stager;
pub mod state;
pub mod vault;
pub mod verify;
pub mod vip_keepalive;

pub use bt_mgmt::{
    AF_BLUETOOTH, BTPROTO_HCI, BdAddr, BtMgmtError, ControllerInfo, ControllerProbe,
    ControllerSettingsUpdate, DEFAULT_BT_TIMEOUT_MS, HCI_CHANNEL_CONTROL, HCI_DEV_NONE,
    MAX_BT_TIMEOUT_MS, MGMT_EV_CMD_COMPLETE, MGMT_EV_CMD_STATUS, MGMT_EV_INDEX_ADDED,
    MGMT_EV_UNCONF_INDEX_ADDED, MGMT_HDR_SIZE, MGMT_OP_READ_CONFIG_INFO, MGMT_OP_READ_INFO,
    MGMT_OP_SET_CONNECTABLE, MGMT_OP_SET_FAST_CONNECTABLE, MGMT_OP_SET_POWERED,
    MGMT_OP_SET_PUBLIC_ADDRESS, MGMT_OPTION_EXTERNAL_CONFIG, MGMT_OPTION_PUBLIC_ADDRESS,
    MGMT_SETTING_CONNECTABLE, MGMT_SETTING_FAST_CONNECTABLE, MGMT_SETTING_POWERED,
    MGMT_STATUS_INVALID_INDEX, MGMT_STATUS_INVALID_PARAMS, MGMT_STATUS_NOT_SUPPORTED,
    MGMT_STATUS_REJECTED, MGMT_STATUS_SUCCESS, MgmtFrame, MgmtTransport, MockMgmtTransport,
    SetAddrOutcome, apply_controller_settings, decode_mgmt_frame, encode_mgmt_cmd,
    ensure_public_address, open_native_mgmt, probe_controller_once, validate_mgmt_write_len,
    wait_for_controller,
};
pub use engine::{BootOutcome, DryRunOutcome, FallthroughReason, dry_run, execute_boot};
pub use flash_helper::{
    DEFAULT_EMBEDDED_STOCK_PATH, DEFAULT_OPTION_A2_BIN_PATH, FLASH_HELPER_DATA_DIR,
    FLASH_HELPER_INIT_PATH, FlashHelperAction, FlashHelperBuildInputs, FlashHelperBuildResult,
    MAX_OPTION_A2_BIN_BYTES, MAX_STAGE2_OVERLAY_BYTES, STAGE2_INIT_PATH, Stage2OverlayAction,
    Stage2OverlayBuildInputs, Stage2OverlayBuildResult, build_flash_helper_initrd,
    build_stage2_overlay_initrd, patch_cmdline_for_flash_helper, patch_cmdline_for_stage2_menu,
    validate_factory_sector0_for_helper,
};
pub use kexec_stock::{
    ARM_SHIM_BYTES, ATAG_CMDLINE, ATAG_CORE, ATAG_INITRD2, ATAG_MEM, ATAG_NONE, ATAG_RAMDISK,
    ATAG_REVISION, ATAGS_PAGE_OFFSET, DEFAULT_EMMC_USER_DEV, DEFAULT_STOCK_ATAG_REVISION,
    DEFAULT_STOCK_MACH_TYPE, DEFAULT_STOCK_MEM_SIZE_BYTES, ExtractedToobStock, KEXEC_ARCH_ARM,
    KEXEC_PAGE_SIZE, KexecSegmentSpec, KexecStockError, KexecStockPlan, KexecTransport,
    LINUX_REBOOT_CMD_KEXEC, LINUX_REBOOT_MAGIC1, LINUX_REBOOT_MAGIC2, MAX_STOCK_CMDLINE_BYTES,
    MAX_STOCK_INITRD_BYTES, MAX_STOCK_ZIMAGE_SOLO, MAX_STOCK_ZIMAGE_WITH_INITRD,
    MAX_TOOB_IMAGE_BYTES, MockKexecTransport, PHYS_ATAGS_ADDR, PHYS_ATAGS_PAGE, PHYS_DRAM_BASE,
    PHYS_SHIM_PAGE, PHYS_STOCK_INITRD, PHYS_STOCK_ZIMAGE, StockKexecInputs, align_up_page,
    build_arm_kexec_shim, build_ibc_atags_page, execute_stock_kexec, execute_stock_pid1_via_module,
    extract_stock_from_toob_bytes, extract_stock_from_toob_image, native_kexec_transport,
    plan_stock_kexec, read_regular_bounded, switch_emmc_to_user_area, validate_kexec_segments,
};
pub use manifest::{
    BootManifest, DEFAULT_MANIFEST_FILENAME, EscapeHatch, KexecMode, MANIFEST_SCHEMA_V1,
    ManifestError, PayloadKind, SafeRelPath, SafetyPolicy, Sha256Manifest,
};
pub use pack::{
    DiscoveredArtifacts, DiscoveredArtifactsOptional, PackError, PackOptions, PackResult,
    discover_artifacts, discover_artifacts_optional, pack_boot_dir, resolve_kexec_mode,
};
pub use platform::{
    ChainloadPlatform, KexecRequest, MockPlatform, PlatformConfig, PlatformError, PlatformEvent,
    read_vault_handoff_mem, write_vault_handoff_mem,
};
pub use sha256::{Digest, DigestParseError, Sha256};
pub use stager::{
    AlignedStagePayload, DTB_INPLACE_ZRELADDR_PROP, Fnv1a32Words, GLK2_HDR_XOR_MASK,
    GLK2_INITRD_HEADROOM_BYTES, GLK2_MAGIC, GLKX_DTB_R2_ABI_MARKER, GLKX_FLAG_IBC_COLD_GPIO,
    GLKX_FLAG_IBC_EMU, GLKX_FLAG_INPLACE_BOOT, GLKX_FLAG_STOCK_PID1, GLKX_FLAGS_ALLOWED,
    GLKX_IBC_EMU_ABI_MARKER, GLKX_STOCK_PID1_ABI_MARKER, GLKX_V2_ABI_MARKER, HDR_MAP_BYTES,
    IbcEmuMode, MAX_IBC_EMU_PAYLOAD_BYTES, MAX_STAGED_JUMP_MODULE_BYTES, MAX_STAGED_PAYLOAD_BYTES,
    MAX_STOCK_PID1_PAYLOAD_BYTES, MIN_STAGED_PAYLOAD_BYTES, MockStagingRegion, PHYS_LEGACY_ZIMAGE,
    PHYS_STAGING, PHYS_TRAMP, PreparedCachedPayload, SP1H_ATAGS_OFF, SP1H_HDR_XOR_MASK, SP1H_MAGIC,
    SP1H_MAX_ATAGS_BYTES, SP1H_ZIMAGE_OFF, StageError, StagedPayloadPlan, StagedSummary,
    StagingRegion, USER_VADDR_LIMIT_32, ZIMAGE_MAGIC, align_up_4096, clear_handoff_header,
    compute_glk2_header_check, compute_sp1h_header_check, dtb_has_chosen_property,
    module_supports_glk2_cached, module_supports_glk2_dtb_r2, module_supports_ibc_emu,
    module_supports_stock_pid1, plan_staged_payload, plan_staged_payload_from_slices,
    prepare_cached_stage_payload, prepare_cached_stage_payload_with_initramfs,
    prepare_stock_pid1_stage_payload, resolve_glk2_flags, validate_glk2_flags,
    write_glk2_handoff_header, write_glk2_handoff_header_with_flags,
};
pub use state::{
    AttemptPlan, BootState, BootStatus, DEFAULT_STATE_FILENAME, StateError, clear_skip_once,
    load_state, plan_next_attempt, request_skip_once, save_state_atomic, settle_boot,
    state_file_path,
};
pub use vault::{
    DEFAULT_VAULT_CACHE_FILENAME, LEGACY_VAULT_CACHE_FILENAME, MAX_VAULT_ENTRY_COUNT,
    MAX_VAULT_HANDOFF_BYTES, MAX_VAULT_PAYLOAD_BYTES, PHYS_VAULT, VAULT_HEADER_LEN, VAULT_MAGIC,
    VAULT_VERSION, VaultBundle, VaultEntry, VaultEntryKind, VaultHandoffError, VaultPackSources,
    VaultPackWriteOutcome, VaultUnpackPaths, VaultUnpackSummary, atomic_write_nofollow,
    collect_vault_bundle, crc32_ieee, load_vault_cache_file, unpack_bundle_to_roots,
    write_vault_cache_guarded, zeroize_bytes,
};
pub use verify::{
    MAX_DTB_BYTES, MAX_INITRAMFS_BYTES, MAX_KERNEL_BYTES, MAX_KEXEC_MODULE_BYTES,
    StagedBootBuffers, VerificationReport, VerifiedBootPayloads, VerifiedPayload, VerifyError,
    max_bytes_for_manifest_payload, max_bytes_for_payload, open_contained_file,
    resolve_contained_file, verify_all_streaming, verify_and_load_boot_payloads,
};
pub use vip_keepalive::{VipHeartbeatGuard, VipHeartbeatStats};
