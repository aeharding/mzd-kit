# `mzd-boot` OS-Agnostic Bundle & Revert Contract

`mzd-boot` is a lean, strictly **OS-agnostic** Layer-0 bootloader for Gen-1 Mazda Connect (`i.MX6Q` CMU150). It boots **any** ARMv7 Linux `zImage` + Device Tree Blob (`.dtb`) + optional `initramfs` — whether the target OS runs `mzdd`, links `libmzd` directly, uses a custom init/userspace, or boots a minimal recovery shell.

---

## 1. Strict Layer-0 Decoupling Invariant

`boot/` has **zero** compile-time, runtime, or operational dependency on `mzdd`, `libmzd`, `mzd-protocol`, `mzd-pack`, Wayland, or any specific guest OS:

- `mzd-boot-layout`, `mzd-boot-kexec`, `mzd-boot-menu`, and `mzd-boot-cli` (`mzd-boot`) carry **zero external crate dependencies** and enforce `#![forbid(unsafe_code)]` across all planning, SHA-256, manifest, FDT, TOOB, zImage, proportional Inter UI renderer, and PNG validation modules.
- `mzd-carrier` (Stock Linux 3.0.35 static musl carrier) and `mzd-option-a2-ffx00` (atomic `/dev/ffx00` Split-TOOB tool) depend only on `libc` and never touch `/run/mzd/*` or any Layer-1/Layer-2 daemon.
- `boot/usb-bootstrapper/` (`mzd-bootstrap.sh`, `mzd-bootstrap-hook.sh`, `build-usb-bootstrapper.sh`, `serial-install.sh`) is pure POSIX `/bin/sh` (BusyBox 1.20 safe) and knows only the `cmu-boot.toml` + `mzd-carrier` bundle boundary.

This boundary is mechanically enforced by `scripts/check-safety-invariants.sh` (`[12/20]`).

---

## 2. Live-USB / SD Bundle Contract (`cmu-boot.toml`, Schema v1)

Any OS image can boot in **Mode A (Live USB / SD, zero internal flash writes)** by placing a standard FAT32 root containing `cmu-boot.toml`, `mzd-carrier`, the verified kernel/DTB/optional initramfs, and (for Stock 3.0.35 chainloading) `oc_kexec_jump.ko`:

```toml
schema = 1
name = "My Custom CMU Linux"             # optional (falls back to "<unnamed>" when omitted/blank)
version = "0.5.0"                        # optional short ASCII <= 24 chars (formats as "<Name> <Version>")
board = "mazda-gen1-imx6q"
kexec_module = "boot/oc_kexec_jump.ko"   # required for Stock 3.0.35 carrier; optional for Linux-to-Linux kexec
kernel = "boot/zImage"
dtb = "boot/imx6q-mazda-cmu.dtb"
initramfs = "boot/initramfs.cpio.zst"    # optional (omit when embedded in zImage or rootfs on USB)
# cmdline = "console=ttymxc1,115200 ..." # optional extra kernel bootargs

[sha256]
kexec_module = "<64-hex>"                # required if kexec_module is set
kernel = "<64-hex>"
dtb = "<64-hex>"
initramfs = "<64-hex>"                   # required if initramfs is set

[safety]
max_unsettled_boots = 2                  # bounded 1..=10; decremented atomically before kexec
defer_on_reverse = true                  # FMVSS 111: exit 13 without kexec while Reverse GPIO is active
escape_hatch = "hold-back"               # "hold-back" (Commander Back key / escape flag) or "none"
```

### Offline & On-Device Validation

Any bundle directory can be validated read-only (zero flash writes, rejects symlinks, verifies SHA-256, ARMv7 `zImage` header, and FDT v17 structure) with:

```bash
mzd-boot verify-bundle --boot-dir /path/to/cmuboot [--json]
```

And packed deterministically for a FAT32 Live USB stick with:

```bash
mzd-carrier pack --artifact-dir <ARTIFACTS> --out-dir /Volumes/CMUBOOT
```

### Runtime Boot, Settle & Escape Semantics

1. **Pre-Boot Anti-Bootloop Decrement:** Before `kexec`, `mzd-carrier` atomically decrements `remaining_attempts` in `cmu-boot.state` (`status=unsettled`) and `fsync`s the file and directory.
2. **OS-Agnostic Healthy Settle:** Once the booted OS confirms its own critical health criteria (display scanout, Renesas VIP heartbeat, hardware `DO_WDI` watchdog), it invokes:
   ```sh
   mzd-carrier settle --boot-dir <MNT>
   ```
   This atomically resets `status=settled` and restores `remaining_attempts = max_unsettled_boots`. `mzd-boot` does **not** require `mzdd` or `/run/mzd/healthy` — the OS decides what constitutes healthy.
3. **Automatic Fall-Through to Stock:** If `remaining_attempts == 0`, SHA-256 fails, or the USB/SD drive is removed, `mzd-carrier` exits cleanly (`10..15`) and Stock Mazda Connect boots untouched.
4. **FMVSS 111 Reverse Deferral (`exit 13`):** When `defer_on_reverse = true` and Reverse gear is engaged, `mzd-carrier` / `mzd-boot live-usb-boot` exits `13` **without** burning a boot attempt; `mzd-bootstrap-hook.sh` yields immediately to Stock's backup camera and auto-retries once Reverse stays clear for 2 consecutive reads.
5. **Headless Escape Hatches:**
   - Pull the Live USB/SD drive -> immediate 100% Stock Mazda Connect boot.
   - Hold Commander **Back** (`escape_hatch = "hold-back"`) or touch `/tmp/mzd-escape-hatch` -> skips kexec for the current boot without burning an attempt.
   - Drop a regular 0-byte `skip-once` or `boot-stock` file on the USB root -> one-shot skip / immediate Stock handoff.

---

## 3. Installed A/B Slot Bundle Contract (`os-bundle.toml`, Schema v1)

For **Mode B (Internal Dual-Boot on `mmcblk0p3`)**, an OS installer or OTA updater provides a signed `os-bundle.toml` manifest (with detached `os-bundle.toml.sig` verified against the distributor's pinned Ed25519 key):

```toml
schema = 1
os_id = "example-os"
os_version = "2.1.0"
min_mzd_boot_version = "0.4.0"
min_slot_mib = 192
min_persist_mib = 64

[kernel]
path = "boot/zImage-dtb"
sha256 = "<64-hex>"

[initramfs]
path = "boot/initramfs.cpio.zst"
sha256 = "<64-hex>"

[rootfs]
# Optional read-only squashfs/ext4 rootfs image stored inside the active A/B slot on mmcblk0p3
path = "slot/rootfs.img"
sha256 = "<64-hex>"

[safety]
max_unsettled_boots = 2
defer_on_reverse = true
escape_hatch = "hold-back"
```

### A/B Slot State Machine (`mmcblk0p3:/mzd-boot/boot-state.toml`)

1. **Pre-Boot Decrement (Atomic):** Decrements `remaining_attempts`, writes `status = "unsettled"`, and `fsync`s before kexec.
2. **Healthy Settle:** Guest OS settles the active slot once healthy, restoring `status = "settled"` and `remaining_attempts = max_unsettled_boots`.
3. **Automatic Rollback:** Exhausting `remaining_attempts == 0` on a newly updated **Slot B** automatically rolls `active_slot` back to the last known-good **Slot A**; if both slots fail (or an escape hatch / Reverse / `boot-stock` triggers), `mzd-boot` falls through cleanly to **Stock Mazda Connect**.

---

## 4. OS-Independent 0-Byte-Diff Factory Revert Contract

Reverting a Mazda Connect Gen-1 head unit to **100% bit-exact factory stock (0 bytes different across every flash chip)** MUST NEVER depend on the loaded third-party OS still booting or running `mzdd`, and MUST NOT bloat resident `mzd-boot`:

| Mode | Footprint Touched | Trigger (Zero Guest-OS Dependence) | Atomic 0-Byte-Diff Restoration |
| --- | --- | --- | --- |
| **Mode A (Live USB + `mzd-bootstrap`)** | `/jci/scripts/stage_1.sh` isolated marker block + `/jci/scripts/mzd-bootstrap-hook.sh` + `.mzd-boot-orig` backup (zero raw flash / eMMC partition writes) | Pull USB/SD (immediate Stock boot), then insert FAT32 Uninstall USB (`build-usb-bootstrapper.sh --uninstall-mode` -> 0-byte `UNINSTALL_MZD_BOOTSTRAP`; legacy `UNINSTALL_GREENLIGHT_BOOTSTRAP` also honored) or run `mzd-bootstrap.sh uninstall` | Strips `# BEGIN MZD-BOOT BOOTSTRAP` (and any legacy `# BEGIN GREENLIGHT BOOTSTRAP` / `# BEGIN GREENLIGHT CARRIER HOOK` blocks), removes hook + backup files, and restores `/jci/scripts/stage_1.sh` **0 bytes different** from factory backup (preserving co-resident Open Connect / AIO edits if present). |
| **Mode B — Silicon-Proven Fast-Boot (Split-TOOB)** | `/dev/ffx00` Sector 0 + unused tail sectors `8,192..44,680` + `mmcblk0boot1` (incl. mirrored write-once `MZF1` factory Sector-0 anchor at `0x00400`/`0x00C00`, with read-only fallback to embedded `/lib/stock/ffx00-stock.bin[0..512]`; `mmcblk0p1` & `mmcblk0p2` **100% untouched**; SPI-NOR read-only) | Zero-USB Uninstall directly from Commander-only `mzd-boot menu` (hold Back on power-on or 3× crash recovery), working OS Settings (`CmdUninstall`), OR drop 0-byte `boot-stock` on FAT32 USB -> `~4 s` Stock `3.0.35` PID-1 flash helper (`option-a2-ffx00 revert --restore-erased-fill --scrub-boot1`) | Restores factory `/dev/ffx00` Sector 0 **first** (power-cut safe: unit boots bone-stock immediately), refills tail sectors `8,192..44,680` back to factory `0xFE` erased fill, and scrubs `mmcblk0boot1` back to its recorded `MZF1` factory fill byte (`PARTITION_ACCESS=0`) -> **0 bytes different** across every flash chip. |
| **Mode B — Planned Internal A/B Slots (`mmcblk0p3`)** | Adds `mmcblk0p1` tail shrink + `mmcblk0p3` ext4 A/B slots (`mmcblk0p2` remains bit-identical; dry-run verifiable via `mzd-boot plan` / `mzd-boot verify-revert`) | Same Stock `3.0.35` escape path (`boot-stock` / `mzd-boot reboot-stock`) completely outside the guest OS | Restores factory `/dev/ffx00` Sector 0 first, restores bit-exact 512 B factory MBR (`p1` expanded & verified with Stock `mkfs.relfs`/`fsck.relfs`, `p3` removed, `p2` untouched), and wipes `/dev/ffx00` tail to `0xFE`. |

---

## 5. Mandatory Hardware Safety Rules for Every Guest OS

Regardless of userspace stack, every guest OS booted by `mzd-boot` MUST preserve the Mazda Gen-1 zero-brick contract:

- Keep SPI-NOR (`ecspi1` / `mtd0..mtd8`), raw NAND (`gpmi` / `ffx*`), and OCOTP eFuses permanently disabled / read-only in kernel config and DTS (`13` mandatory Kconfig lock-offs).
- Leave `mmcblk0p2` (`/tmp/mnt/data_persist`), `mmcblk0boot0`, and `mmcblk0rpmb` untouched during normal runtime.
- Service the Renesas VIP MCU SPI heartbeat (`/dev/spidev1.0`, `0x0030`) and hardware watchdog `DO_WDI` (`gpio-84`) before their hardware reset ceilings (`~20 s` / `~4.7 s`).
- Scope persistent writes exclusively to removable Live-USB media (Mode A) or `mmcblk0p3` / opt-in `mmcblk0boot1` with `PARTITION_ACCESS = 0` restore before any Stock kexec handoff (Mode B).
