# `mzd-protocol`

Zero-dependency binary C-ABI + Netlink-style TLV protocol crate for [`mzd-kit`](https://github.com/aeharding/mzd-kit) — the Layer-1 automotive runtime for Gen-1 Mazda Connect (`i.MX6Q` / 7″ `800×480` LVDS) head units.

- **Pure binary C-ABI, zero JSON:** Zero `serde`, zero `serde_json`, and zero external dependencies beyond `libc`.
- **1:1 C11/C++17 wire parity:** Byte-for-byte identical to [`sdk/include/mzd.h`](https://github.com/aeharding/mzd-kit/blob/main/sdk/include/mzd.h) on 32-bit ARMv7 (`armv7-unknown-linux-gnueabihf`), ARM64, and x86_64.
- **Cross-platform simulator transport:** Uses `AF_UNIX` `SOCK_SEQPACKET` on Linux (in-car CMU & `mzd-vm`) and transparently frames identical wire bytes over `AF_UNIX` `SOCK_STREAM` on macOS dev hosts.
- **Zero-spin event loops:** Both `HalClient` and `InputClient` implement `std::os::unix::io::AsRawFd` and `.set_nonblocking(bool)` so Guests can `poll(2)` / `epoll(7)` input, HAL, and DRM VSync together.
- **Safe telemetry & settings helpers:** `MzdStateShm` typed flag helpers (`is_reverse()`, `is_muted()`, `is_bose_amp()`, `is_night_mode()`, `is_drm_failover()`), `EnergyEconomyEvent` (`fuel_unit`, `cluster_avg_fuel_us_mpg_x10`, `cluster_avg_fuel_km_per_l_x10`, `cap_charge_bars`, `is_regen_active`, `merge_from`), `MaintenanceEvent` (`oil_life_pct`, `is_oil_warning_active`, `is_wrench_active`, `merge_from`), `MaintenanceAction` typed constructors, and `VehicleSettingKey::discrete_values()` / `step_value()`.

## `/run/mzd/*` Endpoints

| Endpoint | Module | Wire Format | Purpose |
| --- | --- | --- | --- |
| `/run/mzd/state.shm` | `shm` | 64 B `MZDS` atomic seqlock (`< 50 ns`) | Zero-syscall live vehicle snapshot (Reverse, ignition, battery, speed, steering, backlight, volume, gear, status flags) |
| `/run/mzd/input.sock` | `input` | 16 B fixed C-ABI (`< 5 µs`) | 100 Hz LVDS touch, Commander rotary, and console/steering buttons (hardware volume/mute controls are consumed in Layer 1 into `state.shm` + `EvtVolumeUi`, never emitted raw on `input.sock`) |
| `/run/mzd/hal.sock` | `hal` / `tlv` | 16 B header (`0x4D01`) + LE payload + 4 B-aligned TLVs | Control RPC & events: audio/TAU/Bose, `EvtVolumeUi`, display/night trim, tuner, HUD, Bluetooth, WL1285Q radio coex, `EvtYieldDrmMaster`, and 64 KiB flight recorder |
| `/run/mzd/camera.sock` & `video.sock` | `dmabuf` | Packed LE `u32` + `SCM_RIGHTS` DMABUF FDs | Zero-copy `RG16` backup camera (`mzd-cam`) and `NV12`/`YU12` CODA960 H.264 decode (`mzd-vpu`) |
| `/run/mzd/camera.shm` | `dmabuf` | 64 B `GLPR` header + 2×692,224 B RGB565 ring | Crash-failover backup camera backing buffer for Layer-1 FMVSS 111 DRM takeover |

## Quick Usage

```rust,no_run
use mzd_protocol::{AudioStream, HalClient, HalCommand, InputClient, StateShmReader};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let shm = StateShmReader::open_default()?;
    let mut input = InputClient::connect_default()?;
    let mut hal = HalClient::connect_default()?;

    let snap = shm.read();
    if snap.is_reverse() {
        // FMVSS 111: backup camera active
    }

    if let Some(_ev) = input.try_recv()? {
        // Touch, Commander rotary, and non-volume buttons; volume/mute arrives via state.shm + EvtVolumeUi
    }

    // Announce Guest readiness (caps = 0: fail-safe default where Layer 1 renders Reverse)
    hal.send_cmd(1, true, HalCommand::GuestReady { caps: 0 })?;
    hal.send_cmd(
        2,
        true,
        HalCommand::SetVolume {
            level: 20,
            stream: Some(AudioStream::Media),
        },
    )?;
    Ok(())
}
```

## Documentation & License

- **Compiler-synced Rust API reference & cookbook:** [`docs/RUST_SDK.md`](../../../docs/RUST_SDK.md)
- **Developer onboarding:** [`docs/BUILD_AN_OS.md`](../../../docs/BUILD_AN_OS.md)
- **Full wire specification:** [`docs/PROTOCOL_V1.md`](../../../docs/PROTOCOL_V1.md)
- **C11/C++17 header:** [`sdk/include/mzd.h`](../../include/mzd.h)
- **License:** [`GPL-3.0-or-later`](../../../LICENSE)
