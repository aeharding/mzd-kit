# mzd-boot Safety Invariants

Every invariant below is **fail-closed**: if any precondition cannot be verified with 100% certainty, `mzd-boot` aborts without mutating internal storage.

---

## INV-01: SPI-NOR (`mtd0..mtd8`) & OCOTP eFuses Are Permanently Read-Only
- No code path in `mzd-boot` may open `/dev/mtd*`, `/dev/mtdblock*`, `/dev/spidev0*`, or `ocotp`/`nvmem` for writing.
- Bootloader verification reads `mtd0`, `mtd1`, `mtd2`, and `mtd3` strictly `O_RDONLY`, pads/verifies against the compiled SHA-256 allowlist, and aborts if an unrecognized bootloader is detected.

## INV-02: `mmcblk0p2` (`/tmp/mnt/data_persist`) Is Byte-For-Byte Untouched
- `InstallPlan` and `RevertPlan` both assert:
  - `planned.p2.start_sector == factory.p2.start_sector`
  - `planned.p2.sector_count == factory.p2.sector_count`
  - `planned.p2.partition_type == factory.p2.partition_type`
  - `planned.p2.bootable == factory.p2.bootable`
- `mmcblk0p3` (`16 MiB` Stage 2 + factory backups) and `mmcblk0p4` (custom OS sandbox) sectors must be strictly disjoint from `mmcblk0p2` and strictly bounded within the original `mmcblk0p1` extent.

## INV-03: Conservative RelFS Headroom & Fail-Closed Overflow Rejection
- Shrinking `mmcblk0p1` must satisfy:
  - `new_p1_bytes >= ceil(used_bytes * overhead_num / overhead_den) + fixed_metadata_bytes + safety_margin_bytes`
  - `new_p1_sectors <= factory.p1.sector_count`
  - `p3_sectors == 32_768` (`16 MiB` fixed Stage 2 RO) and `p4_sectors >= min_p4_sectors` (default `512 MiB` minimum so live `os/` + atomic `os.next/` staging + persistent state always fit safely)
- If live `mmcblk0p1` usage leaves less than `512 MiB` for `p4` after conservative RelFS overhead + safety margin + `16 MiB` `p3`, planning **fails closed** with a clear diagnostic and refuses installation.
- Formatting and integrity checks must always invoke Stock binaries with `DevName` strictly before options (`/sbin/mkfs.relfs /dev/mmcblk0p1 -B:4096 -V:3 -NoConfirm` and `/sbin/fsck.relfs /dev/mmcblk0p1 -V:3`) and reject any device path outside `/dev/mmcblk0p1` (or loopback test devices). Bulk-restore RelFS mounts must use `MS_NOATIME` + `trans=5020` (`VOLFULL | UMOUNT | SYNC`) and strictly forbid `ignoresync` or `trans=0`.

## INV-04: Sector Alignment & Bounds Checking
- Every modified/created partition (`new_p1`, `p3`, `p4`) is aligned to `4 MiB` (`8,192`-sector) boundaries while preserving `factory.p1.start_sector` intact.
- Checked integer arithmetic (`checked_add`, `checked_mul`, `checked_sub`) is enforced across all sector and byte calculations; zero silent truncation or overflow is permitted.
- No partition may overlap sector `0` (MBR), overlap any other partition, or exceed `disk.total_sectors`.

## INV-05: Stage-0 Atomic Commit Ordering
- All payload writes (relocated `resources`, `mmcblk0p3` Stage 2/factory store, `mmcblk0p4:/mzd-boot/os/`, `/dev/ffx00` tail Stage 1 SPL) must complete and pass full physical read-back SHA-256 verification (`fsync` + `ioctl(BLKFLSBUF)`) **before** flipping `/dev/ffx00` Sector 0.
- On uninstall (`Restore Factory`), factory `/dev/ffx00` Sector 0 is restored **first** so a power cut at any later step still leaves a bootable Stock Mazda Connect head unit.

## INV-06: Renesas VIP MCU Watchdog Keepalive
- Stock Mazda's Renesas VIP MCU resets the i.MX6Q CPU after `~20 s` without valid SPI `0x0030` heartbeat traffic.
- Any PID-1 execution phase that performs RelFS reformat/copy or NAND tail writes must run a live VIP SPI keepalive thread on `/dev/spidev1.0` (loaded read-only from Stock `/dev/ffx01p1`'s `spidev.ko`, unmounted before writes) and abort fail-closed if VIP keepalive cannot start.

## INV-07: 100% Bit-Exact Factory Revert Invariant
- `plan_factory_revert(&install_plan)` must produce an MBR table that is **structurally and numerically identical** to the original pre-install factory MBR (`p1`, `p2`, empty `p3`, empty `p4`).
- Stock's `/dev/ffx00` active kernel/cmdline/initrd sectors (`1..stock_end`) are never overwritten during install or update.

## INV-08: Clean-Room & Public-Repo Hygiene
- Enforced automatically by `scripts/check-safety-invariants.sh --strict`:
  - Zero MTD/SPI-NOR/OCOTP write primitives.
  - Zero proprietary blobs or `.up`/`.ko`/`.bin` dumps in git.
  - Zero private LAN/VPN IPs, local lab hostnames, personal home directory paths, or internal agent identifiers.
  - Zero references to proprietary OEM branding/logo assets.
