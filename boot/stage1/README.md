# mzd-boot Stage 1 SPL (Mazda Connect Gen-1 i.MX6Q)

Reproducible, stripped mainline **U-Boot `v2025.01`** Stage 1 bootloader for the two-stage `mzd-boot` architecture ([Issue #38](https://github.com/aeharding/mzd-kit/issues/38)).

Stage 1 resides in `/dev/ffx00` as a tiny (`< 96 KiB`) position-independent ARM32 `zImage`-compatible binary loaded directly by Mazda's SPI-NOR IBC `1.68.21` (cutting ~600–900 ms off IBC FlashFX NAND load time compared to a ~12 MiB Linux Stage 2 payload in `/dev/ffx00`), then hands off straight to the configured custom OS slot, preserved factory Stock `3.0.35`, or the updatable Stage 2 Boot Menu / Recovery environment on `mmcblk0p3`.

## Architecture & Boot Flow

1. **512-byte PIC Preamble (`stage1_stub.S`, `0x000..0x1FF`):**
   - `0x000..0x01F`: ARM32 `zImage` NOP sled
   - `0x020..0x02F`: Branch to `0x080`, ARM32 `zImage` magic `0x016F2818`, `_start = 0`, `_end = total_len`
   - `0x040..0x07F`: 64-byte `MZD1` version/ABI/capability/CRC-32 header
   - `0x080..0x1FF`: Sanitizes IBC `1.68.21` `SCTLR` (`M=0/C=1/I=1` quirk), starts `PMCCNTR` (div-64), snapshots entry state to `0x4F001000`, keeps `DO_WDI_DISABLE` (`GPIO3_IO23`) HIGH, emits `[MZD1]\r\n` on `UART2`, and branches PC-relatively to U-Boot `_start` at `+0x200`.
2. **Early Hardware Bring-Up (`board/mazda/cmu_gen1/cmu_gen1.c`):**
   - True silent console on hot path (`CONFIG_SILENT_CONSOLE=y`, `silent=1`); UART2 is un-silenced only on `MZB1_FLAG_VERBOSE_UART`, error fallback, or blank-`MZB1` RAM-bench mode.
   - **VIP SPI Early Probe:** Glitch-free `ECSPI2` (`4 MHz` Mode 3, `CONREG=0x09f0e0f1`, `CONFIGREG=0x00100111`) with a leading 1-frame `FRAME_IDLE` warm-kexec flush, `GPIO42` (`VIP_IRQ`) active-LOW pacing, and NACK retry exchanging `0x0002` + `0x0160` + `0x0030` while sampling Commander `Back` (`0x00B3` / `0x009B`).
   - **eMMC Bring-Up:** `uSDHC3` 8-bit 3.3 V `DDR52` (`49.5 MHz`) with `PROCTL_INIT=0x08800020`, `WTMK_LVL=0x10401040` (`patches/0002-fsl-esdhc-usdhc-burst-wml.patch`), warm-safe fast eMMC init (`patches/0004-mmc-fast-emmc-init-safe.patch`: preserves both `mmc_power_off()` and both `CMD0` resets for warm `WDOG1` reliability, raises `400 kHz -> 26 MHz` after `CMD7` before `EXT_CSD`, skips SD probes, and overlaps `vip_early_probe()` inside `MMC04G` cold-12V `CMD1` busy wait), and `CONFIG_SYS_MMC_MAX_BLK_COUNT=1024` (`512 KiB` chunks with mainline `CMD18+CMD12`, verified at `21.58–28.5 MB/s` on Toshiba `MMC04G` silicon).
   - **Boot-Time Bluetooth `local-bd-address` Injection:** On Custom OS boots, reads any persisted adapter MAC directory from RO `p4:/mzd-boot/persist/bluetooth/` (preferring a bonded `<PEER>/info` directory, strict `XX:XX:XX:XX:XX:XX` validation, clean no-op if absent/unpaired) and injects LSB-first 6-byte `local-bd-address` into the `ti,wl1285-st` DT node so `hci-ti` brings up `hci0` in a single `.bts` upload.
3. **Atomic Single-Slot `MZB1 v2` Boot-Control State Machine (`mzb1.h` <-> `mzd-boot-layout::mzb1`):**
   - Stored in `mmcblk0boot1` (`hwpart == 2`) sectors **`1` (`0x0200`)** and **`5` (`0x0A00`)**, strictly disjoint from `MZF1` (`2..3/6..7`).
   - Exact 512-byte little-endian `schema_ver = 2` struct with trailing IEEE 802.3 CRC-32 (`[0x000..0x1FC)`), verified at compile time by 21 `_Static_assert`s and pure C11 `mzb1_validate()` / `mzb1_is_legacy_v1()` / `mzb1_plan_boot()` in `mzb1.h`, mirrored byte-for-byte in `boot/crates/mzd-boot-layout/src/mzb1.rs` and proven on every build via Gate 2b/4 (`tests/mzb1_v2_test.c`).
   - Reads both copies, picks the CRC-valid `v2` copy with the highest monotonic `seq`, and commits updates strictly to the opposite sector (`1 <-> 5`) with readback verification and unconditional restore to User Data Area (`hwpart 0`).
   - Priority order:
     1. `Back` held -> Stage 2 (no `MZB1` write)
     2. `min_stage1_abi > 2` -> Stage 2 (`MZB1_RC_ABI_TOO_OLD`)
     3. `next_action == BootMenu` -> clear atomically -> Stage 2
     4. `next_action == BootStock` or (`default_os == Stock` without `BootCustomOnce`/`InstallComplete`) -> preserved Stock `3.0.35` via canonical IBC `1.68.21` ATAGS (`stage2_part:/mzd-boot/factory/{stock-zimage,stock-initrd}`)
     5. Custom OS single slot (`os_part:/mzd-boot/os/boot/{zImage,board.dtb[,initramfs][,cmdline]}`):
        - **Steady-state already-settled OS** (`trial_pending == 0`, `next_action == NONE`, `boot_attempts == 0`, `last_stage1_rc == 0`): boots directly with **zero `mmcblk0boot1` writes** (`attempt=0/<max>`, eliminating ~644 ms cold / ~161 ms warm `MMC04G` SLC write latency and everyday `boot1` flash wear).
        - **Active trial / unconfirmed install or update** (`trial_pending == 1`, `InstallComplete`, or `boot_attempts > 0`): enforces full 3-strike `boot_attempts` tracking (`1/<max>..=<max>/<max>`), automatically dropping to Stage 2 Recovery (`MZB1_RC_STRIKE_EXHAUSTED`) after `max_attempts` with preserved Stock 1 click away.
   - **Legacy `MZB1 v1` Fail-Closed Route:** If neither sector `1` nor `5` contains a valid `v2` block, but a CRC-valid legacy `schema_ver == 1` block is present, Stage 1 performs **zero `boot1` writes**, logs `[MZD1_WARN] legacy MZB1 schema_ver=1`, and routes straight to Stage 2 on `p3` (never dropping into blank-`MZB1` RAM-bench mode).
   - **Blank-`MZB1` Non-Destructive Mode:** When neither sector `1` nor `5` contains a valid `v2` or legacy `v1` `MZB1` block (e.g., Bone-Stock RAM-kexec bench or QEMU smoke), Stage 1 performs **zero eMMC writes**, runs the 5.20 MiB raw DDR52 benchmark, prints dual-clock (`PMCCNTR` + `3 MHz GPT1`) telemetry, quiesces `uSDHC3` (`PART=0 + CMD0 + RSTA`), and services `DO_WDI` until `'r'` triggers a `WDOG1` warm reset.

## Kernel Handoff Contract

Stage 1 exports its identity and boot metadata to every booted kernel:

- **FDT `/chosen` properties (Linux DT boots):**
  - `mzd,stage1-ver` (string, e.g. `"2.0.0"`)
  - `mzd,stage1-abi` (`u32`, `2`)
  - `mzd,stage1-caps` (`u32`, `0x3f`)
  - `mzd,stage1-us` (`u32`, microseconds from instruction #0 to jump)
  - `mzd,stage1-rc` (`u32`, `MZB1_RC_*`)
  - `mzd,target` (string: `"os"`, `"stage2"`, or `"bench"`)
  - `mzd,attempt` (`u32`)
- **Kernel command line (both FDT `bootargs` and ATAGS `ATAG_CMDLINE`):**
  - `mzd_boot.stage1_ver=2.0.0 mzd_boot.stage1_abi=2 mzd_boot.stage1_caps=0x3f mzd_boot.stage1_us=<us> mzd_boot.stage1_rc=<rc>` (plus `mzd_boot.target=<target> mzd_boot.attempt=<n>/<max>` on DT boots, and `mzd_boot.s1_prof=...`)

## Zero-Brick Hardware Locks

Stage 1 enforces defense-in-depth at three layers:

1. **Compile-time `.config` locks:** `CONFIG_EXT4_WRITE=n`, `CONFIG_SPI_FLASH=n`, `CONFIG_MTD=n`, `CONFIG_NAND=n`, `CONFIG_MXC_OCOTP=n`, `CONFIG_NO_NET=y`, `CONFIG_USB=n`, `CONFIG_VIDEO=n`, `CONFIG_PINCTRL=n`, `CONFIG_CMDLINE=n`.
2. **Driver-level write fence (`patches/0003-mmc-write-fence-boot1-mzb1-only.patch`):** Disables `mmc_berase` completely and rejects every `mmc_bwrite` call unless `block_dev->hwpart == 2 && blkcnt == 1 && (start == 1 || start == 5)`.
3. **Automated build gates (`bsp/scripts/build-stage1-uboot.sh`):** Audits `.config`, `nm` symbol table (zero NOR/NAND/MTD/OCOTP/ext4-write/erase/USB/net symbols), `readelf -r` (`R_ARM_RELATIVE` only), `<= 96 KiB` size ceiling, `MZD1` CRC-32s, and dual-address QEMU `sabrelite` PIC smoke tests.

## Building & Verifying

```bash
# Reproducible Docker build + all 4 Zero-Brick gates + dual-address QEMU PIC smoke
./bsp/scripts/build-stage1-uboot.sh --qemu-smoke

# Or reuse an already-downloaded u-boot-2025.01.tar.gz tarball offline
./bsp/scripts/build-stage1-uboot.sh \
  --tarball /path/to/u-boot-2025.01.tar.gz \
  --out ./build/stage1-uboot \
  --qemu-smoke
```
