# mzd-boot Third-Party OS Bundle Contract

`mzd-boot` is OS-agnostic: any Mazda Connect Gen-1 third-party operating system (such as Greenlight OS or future community distributions) can embed `mzd-boot` transparently inside its USB installer and OTA updater by conforming to this contract.

---

## 1. Bundle Structure (Signed USB / OTA Package)

An OS installer or OTA package provides an Ed25519-signed `os-bundle.toml` manifest (with detached `os-bundle.toml.sig` verified against the OS distributor's pinned public key):

```toml
schema = 1
os_id = "example-os"
os_version = "2.1.0"
min_mzd_boot_version = "0.1.0"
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

---

## 2. A/B Slot & Boot State Machine (`mmcblk0p3:/mzd-boot/boot-state.toml`)

1. **Pre-Boot Decrement (Atomic):** Before launching Slot A or Slot B, `mzd-boot` decrements `remaining_attempts` (`max_unsettled_boots -> max_unsettled_boots - 1`), sets `status = "unsettled"`, and `fsync`s file + parent directory.
2. **Healthy Settle:** Once the guest OS confirms critical hardware health (display scanout, Renesas VIP heartbeat, external `DO_WDI` watchdog), the guest OS invokes `mzd-boot settle` (or equivalent API), atomically resetting `status = "settled"` and `remaining_attempts = max_unsettled_boots`.
3. **Automatic Rollback:**
   - If a newly updated **Slot B** exhausts `remaining_attempts == 0` before settling, `mzd-boot` automatically rolls `active_slot` back to the last known-good **Slot A**.
   - If **both** slots are unhealthy/exhausted (or the user asserts `hold-back`, engages Reverse gear when `defer_on_reverse = true`, or inserts a USB stick containing `boot-stock`), `mzd-boot` falls through cleanly to **Stock Mazda Connect**.

---

## 3. Standard Guest OS Lifecycle Actions

Every guest OS running atop `mzd-boot` inherits three standardized, zero-brick lifecycle operations:

1. **One-Tap Reboot to Stock (`reboot-stock`):** Sets one-shot `skip_next_boot = true` (or warm-kexecs the preserved Stock TOOB payload) so the car boots unmodified Stock Mazda Connect while leaving `mzd-boot` installed for the next ignition cycle.
2. **Atomic A/B OS Update (`stage-update`):** Writes and verifies the incoming signed bundle into the **inactive** slot, marks `pending_slot`, and boots it with `remaining_attempts = max_unsettled_boots` — automatically reverting to the prior slot if the new release fails to settle.
3. **One-Tap 100% Factory Uninstall (`uninstall`):** Reverts `/dev/ffx00` Sector 0 first, restores the backed-up factory MBR + Stock `mmcblk0p1` RelFS size/contents, and removes `mmcblk0p3` so the head unit returns to bit-exact factory state.

---

## 4. Storage Rules for Guest OSes

- Guest OSes **must** keep SPI-NOR (`ecspi1` / `mtd*`), raw NAND (`gpmi`), OCOTP eFuses, and `mmcblk0p2` (`/tmp/mnt/data_persist`) strictly read-only or hardware-disabled during normal runtime.
- Runtime writes are scoped exclusively to `mmcblk0p3` (and optional `mmcblk0boot1` fast-boot cache with `PARTITION_ACCESS = 0` restore before Stock handoff).
