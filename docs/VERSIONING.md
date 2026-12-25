# `mzd-kit` Versioning & Compatibility Policy

`mzd-kit` ships **four distinct versioned layers**. They intentionally advance at different cadences: a host SDK crate bump (for example `mzd-protocol 0.4.1`) does **not** require a new on-car `mzd-kit-base` Linux release (`v0.4.0`) when the binary `/run/mzd/*` wire contract (`PROTOCOL_V1`) is unchanged.

---

## 1. The Four Version Dimensions

| Dimension | Where It Appears | What It Versions | Compatibility Rule |
| --- | --- | --- | --- |
| **`PROTOCOL_V1` Wire ABI** | `mzd-guest.toml` (`[runtime] protocol_version = 1`), `MzdStateShm.version == 1`, `MzdHalHdr.magic_ver == 0x4D01`, `MZD_PROTOCOL_VERSION` | Binary `/run/mzd/*` wire format (`docs/PROTOCOL_V1.md`, `sdk/include/mzd.h`) | **Wire compatibility boundary.** Additive TLVs, capability bits (`EvtHello`), and reserved bytes stay `v1`. Breaking wire changes bump to `v2`. |
| **`mzd-kit-base` Release & `mzd-kit.lock`** | GitHub Releases (`mzd-kit-base-<X.Y.Z>.tar.zst`), tarball `manifest.json` (`"kit_version"`), and `mzd-kit.lock` (`kit_version = "<X.Y.Z>"`) | Prebuilt ARMv7 Layer-1 target image: Linux kernel, DTB, `mzdd`, `mzd-cam`, `mzd-vpu`, `mzd-persist`, `mzd-boot`, `mzdctl`, `mzd-check` | Moves only when on-car kernel/BSP/daemons change and pass live bench silicon verification. `mzd-kit.lock` `kit_version` **always tracks the `mzd-kit-base` release**, never the Rust crate version. |
| **SDK Crates** (`mzd-protocol`, `mzd-dmabuf-egl`, `mzd-display`) | crates.io & Guest `Cargo.toml` / `Cargo.lock` (`0.X.Y`) | Rust client APIs, simulator helpers (`display_shm`), and C-ABI wrappers | Follows Cargo SemVer for Rust API compatibility. While `< 1.0`, minor bumps (`0.x.0`) may change Rust APIs or add host-only features without changing `PROTOCOL_V1` wire compatibility. |
| **Host CLI Tools** (`mzd-vm`, `mzd-check`, `mzd-pack`) | `mzd-kit` workspace (`0.X.Y`) | Local virtual CMU simulator, static/live conformance checker, and Live-USB / Two-Stage Install packer | Tracks the `mzd-kit` SDK line; verifies compatibility across `mzd-guest.toml`, `mzd-kit.lock`, `mzd-kit-base`, and Guest `Cargo.lock`, emitting `MZD_COMPAT_WARN` on incompatible or drifted pairings. |

---

## 2. Compatibility Matrix

| `mzd-kit-base` (`mzd-kit.lock` `kit_version`) | Wire ABI | Compatible `mzd-protocol` / `mzd-dmabuf-egl` | Compatible `mzd-display` | Status & Notes |
| --- | --- | --- | --- | --- |
| **`< 0.2.0`** *(pre-release bootstrap)* | Pre-v1 | *(legacy / incompatible)* | *(unsupported)* | Predates finalized Fork A/B/C pure-binary `PROTOCOL_V1`. `mzd-pack` and `mzd-check` emit `BASE_PRE_PROTOCOL_V1`. Upgrade to `>= 0.2.0`. |
| **`0.2.0`** *(legacy GitHub Release)* | **`PROTOCOL_V1`** | **`0.2.x`**, **`0.3.x`** | **`0.3.x`** | **Legacy `v0.2.0` pairing.** `mzd-protocol 0.3.0` added simulator-only `display_shm` and tightened `CmdGuestReady` to strict 4-byte `{ caps: u32 }` (already emitted on wire by `0.2.0`). Zero warnings in `mzd-pack`/`mzd-check`. |
| **`0.4.0`** *(GitHub Release & crates.io)* | **`PROTOCOL_V1`** | **`0.4.x`** | **`0.4.x`** | Bundles Two-Stage `mzd-stage1.bin` (`v2.0.0`, `MZB1 v2`) + `stage2-overlay` + `slot-initramfs`, adds additive extended telemetry (`EvtEnergyEconomy`, `EvtMaintenance`, `CmdMaintenanceAction`, `VehicleSettingKey` `0..=31`), normalizes `PROTOCOL_V1` (retiring `INPUT_FLAG_L1_CONSUMED` and `CmdReversePresented`, renaming `EvtVolumeUi.show_overlay` → `user_initiated` at the same wire byte, adding `PowerPhase` + `POWER_HOLD_ACTIVE`/`BATTERY_FRESH`), and pairs with `mzd-conformance`-verified `mzd-vm`. |
| **`0.4.1`** *(GitHub Release & crates.io)* | **`PROTOCOL_V1`** | **`0.4.x`** | **`0.4.x`** | 100% additive on `PROTOCOL_V1` (zero breaking wire or Rust API changes): promotes read-only `EvtKeylessAndDriver` (`0x0019`), `EvtBodyLightingWipers` (`0x001A`), and `EvtSafetyAndAdas` (`0x001B`) behind `GUEST_CAP_EXTENDED_TELEMETRY` (`1 << 2`), adds `mzd-vm` `keyless`/`body`/`safety` injection DSL commands, and hardens DRM failover / `mzd-vm` exit handling. Guests requesting `0x0019`..=`0x001B` on car require `mzd-kit-base >= 0.4.1` (older `0.4.0` bases simply omit those events). |
| **`0.4.2`** *(GitHub Release & crates.io)* | **`PROTOCOL_V1`** | **`0.4.x`** | **`0.4.x`** | 100% additive on `PROTOCOL_V1` (zero breaking wire or Rust API changes): promotes read-only `EvtVehicleCapabilities` (`0x0018`), `EvtParkingSensors` (`0x001C`), `EvtVehicleDynamics` (`0x001D`, `<= 20 Hz`), `EvtHudStatus` (`0x0020`), `EvtVehicleWarnings` (`0x0022`), and `EvtVehicleClock` (`0x0025`, offline `GlobalRealTime` clock anchor) behind `GUEST_CAP_EXTENDED_TELEMETRY` (`1 << 2`), fixes `0x010C p[10]` IR-laser SCBS chatter via factory corroboration, and adds matching `mzd-vm` injection DSL commands. Guests requesting `0x0018`/`0x001C`/`0x001D`/`0x0020`/`0x0022`/`0x0025` on car require `mzd-kit-base >= 0.4.2` (older `0.4.x` bases simply omit those events). |
| **`0.4.3`** *(current GitHub Release & crates.io)* | **`PROTOCOL_V1`** | **`0.4.x`** | **`0.4.x`** | **Current `v0.4.3` release.** 100% wire-compatible on `PROTOCOL_V1` (zero breaking wire or Rust API changes): adds Layer-1 vehicle-warning ignition-settle (`0x0167` / `5 s` fallback), trim/equipment (`fuel_type`, `regen_type`, `drive_type`, `pcs_mrcc_type`, `0x0143` slot-5 washer sensor), non-HEV `0x0120` TPMS, and per-warning Set/Reset debounce timers (`5 s/1 s` charging, `300 ms/6 s` active bonnet, `1 s/1 s` default, `0 ms` clear on ignition/ACC/trim loss) eliminating KOEO `0x0157` false alarms and restricting `0x0101` fluid warnings to `== 1`; adds T=0 `gpio-115`/`gpio-135` strap-aware GNSS GPIO init for Legacy ST Teseo II and WCP u-blox `NEO-M8L` hardware parity; and parallelizes/caches reproducible `release.yml` builds. |

### Legacy Pairing: Why `mzd-kit-base v0.2.0` + `mzd-protocol 0.3.0` Is 100% Valid

- `mzd-kit-base-0.2.0.tar.zst` runs finalized `PROTOCOL_V1` (`state.shm` `MZDS v1`, 16-byte `input.sock`, 16-byte + TLV `hal.sock`, `SO_PEERCRED`-verified `CmdGuestReady { caps: u32 }`).
- `mzd-protocol 0.3.0` added simulator-only `$MZD_SIM_DISPLAY_SHM` support for `mzd-vm` (never used on car hardware) and purged legacy 0-byte `CmdGuestReady` decode shims — its on-car wire encoding is **100% compatible** with `mzd-kit-base v0.2.0`.
- Therefore, a Guest repo staying on `mzd-protocol = "0.3"` in `Cargo.toml` SHOULD pin `kit_version = "0.2.0"` in `mzd-kit.lock` when packing onto `mzd-kit-base-0.2.0.tar.zst` (new Guests should start on `0.4.3` across both `mzd-kit-base` and crates.io).

### Optional Sidecar Layers (`[[layers]]`, e.g., `cprxd`)

Optional sidecars live strictly outside `/run/mzd/*` (for example `cprxd` under `/run/cprxd/*`) and connect only to documented ingress endpoints (`/run/mzd/vpu-stream.sock`). Sidecars carry their own independent SemVer (e.g., `cprxd v0.4.1`, shipping `cprxd-layer-0.4.1.tar.zst` for on-car packing plus prebuilt `cprxd-sim-macos-arm64` / `cprxd-sim-linux-x86_64` host binaries for instant local `--sim` testing alongside `mzd-vm`) and are pinned by exact SHA-256 in `mzd-kit.lock` `[[layers]]`.

---

## 3. Automated Checks in `mzd-pack` and `mzd-check`

Both `mzd-pack` (`pack` and `lock`) and `mzd-check` (`package`) automatically inspect version metadata across:

1. `mzd-guest.toml` (`[runtime] protocol_version` / `schema` and `board`),
2. `mzd-kit.lock` (`kit_version`, `profile`, `base_bundle`),
3. `manifest.json` embedded inside `mzd-kit-base-*.tar.zst` (`schema_version`, `kit_version`, `profile`, `board`),
4. Rust Guest `Cargo.lock` (or fallback `Cargo.toml`) for `mzd-protocol`, `mzd-dmabuf-egl`, and `mzd-display`, and
5. The active `mzd-pack` / `mzd-check` toolchain version.

Valid `PROTOCOL_V1` pairings produce **zero warnings**. Incompatible or drifted pairings emit structured `MZD_COMPAT_WARN` diagnostics to `stderr`:

| Warning Code | Meaning & Recommended Fix |
| --- | --- |
| `LOCK_BASE_VERSION_MISMATCH` | `mzd-kit.lock` `kit_version` differs from the tarball's `manifest.json` `kit_version` (common when accidentally passing the `mzd-protocol` crate version instead of the `mzd-kit-base` release version to `mzd-pack lock --kit-version`). Re-run `mzd-pack lock` with the base bundle's exact version. |
| `LOCK_BASE_PROFILE_MISMATCH` | `mzd-kit.lock` `profile` (`sd-only` vs `fastboot-emmc-boot1`) differs from `manifest.json` inside the tarball. Pass matching `--profile` to `mzd-pack lock`. |
| `BASE_BOARD_MISMATCH` | `mzd-guest.toml` `board` differs from the base bundle's target board. |
| `BASE_SCHEMA_MISMATCH` | `mzd-guest.toml` `protocol_version` / `schema` differs from the base bundle's `schema_version`. |
| `BASE_PRE_PROTOCOL_V1` | `mzd-kit-base` `< 0.2.0` predates finalized `PROTOCOL_V1`. Upgrade `mzd-kit-base` to `>= 0.2.0`. |
| `BASE_NEWER_THAN_TOOL` | `mzd-kit-base` is newer than the active `mzd-pack`/`mzd-check` toolchain. Upgrade host SDK tools and check this matrix. |
| `CRATE_PRE_PROTOCOL_V1` | Guest depends on `mzd-protocol` or `mzd-dmabuf-egl` `< 0.2.0`. Upgrade to `0.3.x` / `0.4.x`. |
| `CRATE_BASE_MINOR_DRIFT` | Guest depends on `mzd-protocol >= 0.4.0` while `mzd-kit-base` is `< 0.4.0` (for example `0.2.0`). Core `PROTOCOL_V1` stays wire-compatible, but additive `0.4.0` extended telemetry (`EvtEnergyEconomy`, `EvtMaintenance`, `CmdMaintenanceAction`, and expanded `VehicleSettingKey` `11..=31`) requires `mzd-kit-base >= 0.4.0` on the car. |
| `CRATE_MAJOR_MISMATCH` | Guest SDK crate major version differs from `mzd-kit-base` / toolchain major version. |
| `CRATE_NEWER_THAN_TOOL` | Guest SDK crate minor (`0.X.y`) is newer than this `mzd-pack`/`mzd-check` release. Upgrade host SDK tools and check this matrix. |
| `UNPARSABLE_KIT_VERSION` | `kit_version` in `mzd-kit.lock` is not standard `X.Y.Z` SemVer. |

---

## 4. Release & Deprecation Policy

1. **Before `1.0.0`:** `PROTOCOL_V1` wire stability is preserved across `0.2.x`, `0.3.x`, and `0.4.x` releases; any intentional wire-breaking change requires bumping `PROTOCOL_V1` → `PROTOCOL_V2` (`protocol_version = 2`), updating `mzd-check`/`mzd-pack` compatibility rules in the same PR, and cutting a matching `mzd-kit-base` GitHub Release verified on real Mazda Connect Gen-1 silicon.
2. **Updating this matrix:** Every `mzd-kit-base` release and every crates.io minor bump of `mzd-protocol`, `mzd-dmabuf-egl`, or `mzd-display` must update §2 above and `sdk/crates/mzd-pack/src/compat.rs` in the same PR.
3. **Standalone Guest repos:** Do not enforce string equality between `mzd-kit.lock` `kit_version` and `Cargo.toml` `mzd-protocol` version — validate compatibility via `mzd-check package mzd-guest.toml --lock mzd-kit.lock` instead.
