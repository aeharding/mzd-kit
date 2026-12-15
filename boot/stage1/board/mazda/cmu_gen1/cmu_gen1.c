// SPDX-License-Identifier: GPL-2.0+
/*
 * Mazda Connect Gen-1 CMU (i.MX6Q) — mzd-boot Stage 1 SPL (Issue #38)
 *
 * Production stripped mainline U-Boot Stage 1 residing in /dev/ffx00:
 *   - True silent hot path (un-silences UART2 only on verbose flag, bench mode, or failure)
 *   - Glitch-free ECSPI2 + GPIO42 Renesas VIP early probe (0x0002 + 0x0160 + 0x0030)
 *     with 1-frame warm-kexec flush and NACK retry for Back-key detection (0x00B3/0x009B)
 *   - Atomic dual-sector MZB1 boot-control block on mmcblk0boot1 sectors 1 & 5
 *     with double-layered Zero-Brick write fence (board + drivers/mmc/mmc_write.c)
 *   - 3-strike rollback state machine mirroring boot/crates/mzd-boot-layout/src/mzb1.rs
 *   - Direct FDT Linux boot (zImage + board.dtb [+ initramfs] [+ cmdline])
 *   - Canonical IBC 1.68.21 ATAGS boot for preserved Stock 3.0.35 and Stage 2 overlay
 *   - Non-destructive RAM-benchmark mode when MZB1 is absent (zero eMMC writes)
 */

#include <config.h>
#include <blk.h>
#include <cpu_func.h>
#include <dm.h>
#include <ext4fs.h>
#include <init.h>
#include <mmc.h>
#include <part.h>
#include <u-boot/crc.h>
#include <asm/arch/clock.h>
#include <asm/arch/imx-regs.h>
#include <asm/cache.h>
#include <asm/global_data.h>
#include <asm/io.h>
#include <linux/delay.h>
#include <linux/libfdt.h>
#include <linux/sizes.h>

#include "mzb1.h"

DECLARE_GLOBAL_DATA_PTR;

/* ============================================================================
 * Hardware Register Definitions (Mazda Connect Gen-1 i.MX6Q CMU)
 * ============================================================================ */

#define MZD_GPT1_CNT_ADDR		0x02098024UL	/* 3.000 MHz free-running */
#define MZD_UART2_BASE			0x021E8000UL
#define MZD_UART_URXD			0x00
#define MZD_UART_UTXD			0x40
#define MZD_UART_UCR1			0x80
#define MZD_UART_UCR4			0x8C
#define MZD_UART_USR1			0x94
#define MZD_UART_USR2			0x98
#define MZD_UART_USR2_RDR		BIT(0)
#define MZD_UART_USR2_TXDC		BIT(3)

#define MZD_GPIO2_BASE			0x020A0000UL
#define MZD_GPIO3_BASE			0x020A4000UL
#define MZD_GPIO_DR			0x00
#define MZD_GPIO_GDIR			0x04
#define MZD_GPIO_PSR			0x08

#define MZD_VIP_IRQ_BIT			BIT(10)		/* GPIO42 = GPIO2_IO10 (active LOW) */
#define MZD_REVERSE_BIT			BIT(11)		/* GPIO43 = GPIO2_IO11 (active HIGH) */
#define MZD_DO_WDI_BIT			BIT(20)		/* GPIO84 = GPIO3_IO20 */
#define MZD_DO_WDI_DIS_BIT		BIT(23)		/* GPIO87 = GPIO3_IO23 */

#define MZD_ECSPI2_BASE			0x0200C000UL
#define ECSPI_RXDATA			0x00
#define ECSPI_TXDATA			0x04
#define ECSPI_CONREG			0x08
#define ECSPI_CONFIGREG			0x0C
#define ECSPI_INTREG			0x10
#define ECSPI_DMAREG			0x14
#define ECSPI_STATREG			0x18
#define ECSPI_PERIODREG			0x1C
#define ECSPI_CONREG_EN			BIT(0)
#define ECSPI_CONREG_XCH		BIT(2)
#define ECSPI_CONREG_MODE_ALL		(0xFU << 4)
#define ECSPI_STATREG_RR		BIT(3)
#define ECSPI_STATREG_RO		BIT(6)
#define ECSPI_STATREG_TC		BIT(7)

#define MZD_USDHC3_PROT_CTRL		(USDHC3_BASE_ADDR + 0x28)
#define MZD_USDHC3_SYSCTL		(USDHC3_BASE_ADDR + 0x2C)
#define MZD_USDHC3_WTMK_LVL		(USDHC3_BASE_ADDR + 0x44)
#define MZD_USDHC3_MIX_CTRL		(USDHC3_BASE_ADDR + 0x48)
#define MZD_USDHC3_VEND_SPEC		(USDHC3_BASE_ADDR + 0xC0)
#define MZD_USDHC_SYSCTL_RSTA		BIT(24)

#define MZD_IOMUXC_SD3_DATA7		(IOMUXC_BASE_ADDR + 0x2A8)
#define MZD_IOMUXC_SD3_DATA6		(IOMUXC_BASE_ADDR + 0x2AC)
#define MZD_IOMUXC_SD3_DATA5		(IOMUXC_BASE_ADDR + 0x2B0)
#define MZD_IOMUXC_SD3_DATA4		(IOMUXC_BASE_ADDR + 0x2B4)

#define MZD_WDOG1_WCR			(WDOG1_BASE_ADDR + 0x00)
#define MZD_CCM_CCGR1			(CCM_BASE_ADDR + 0x6C)
#define MZD_CCM_CCGR5			(CCM_BASE_ADDR + 0x7C)
#define MZD_CCM_CCGR6			(CCM_BASE_ADDR + 0x80)

/* Stage 1 version / ABI identity (must match uboot-version.env & pack_stage1.py) */
#define MZD_STAGE1_VER_STR		"1.0.0"
#define MZD_STAGE1_ABI			MZB1_STAGE1_ABI_V1
#define MZD_STAGE1_CAPS			0x0000003FU

/* Image staging ceilings (strictly disjoint from lvds_fb0 @ 0x1800_0000 & kexec_vault @ 0x37FF_2000) */
#define MZD_RAW_BENCH_START_LBA		8192UL		/* 4 MiB aligned, past MMC04G boot/MBR zone */
#define MZD_RAW_BENCH_SECTORS		10650UL		/* 5.20 MiB raw DDR52 benchmark */
#define MZD_MAX_KERNEL_BYTES		(24U * 1024U * 1024U)
#define MZD_MAX_STOCK_ZIMAGE_BYTES	(MZD_STOCK_INITRD_ADDR - MZD_STOCK_ZIMAGE_ADDR)
#define MZD_MAX_STOCK_INITRD_BYTES	(32U * 1024U * 1024U)
#define MZD_MAX_INITRD_BYTES		(48U * 1024U * 1024U)
#define MZD_MAX_DTB_BYTES		(512U * 1024U)
#define MZD_MAX_CMDLINE_BYTES		768U

/* Minimum DMA cacheline alignment enforced on every ext4 SDMA load destination */
#define MZD_DMA_ALIGN			(ARCH_DMA_MINALIGN >= 64U ? ARCH_DMA_MINALIGN : 64U)

_Static_assert((MZD_DMA_ALIGN & (MZD_DMA_ALIGN - 1U)) == 0,
	       "MZD_DMA_ALIGN must be a power of two");
_Static_assert((MZD_STOCK_ZIMAGE_ADDR & (MZD_DMA_ALIGN - 1U)) == 0 &&
	       (MZD_MAX_STOCK_ZIMAGE_BYTES & (MZD_DMA_ALIGN - 1U)) == 0,
	       "stock zImage region must be DMA cacheline aligned");
_Static_assert((MZD_STOCK_INITRD_ADDR & (MZD_DMA_ALIGN - 1U)) == 0 &&
	       (MZD_MAX_STOCK_INITRD_BYTES & (MZD_DMA_ALIGN - 1U)) == 0,
	       "stock initrd region must be DMA cacheline aligned");
_Static_assert((MZD_KERNEL_LOAD_ADDR & (MZD_DMA_ALIGN - 1U)) == 0 &&
	       (MZD_MAX_KERNEL_BYTES & (MZD_DMA_ALIGN - 1U)) == 0,
	       "kernel staging region must be DMA cacheline aligned");
_Static_assert((MZD_DTB_LOAD_ADDR & (MZD_DMA_ALIGN - 1U)) == 0 &&
	       (MZD_MAX_DTB_BYTES & (MZD_DMA_ALIGN - 1U)) == 0,
	       "dtb staging region must be DMA cacheline aligned");
_Static_assert((MZD_INITRD_LOAD_ADDR & (MZD_DMA_ALIGN - 1U)) == 0 &&
	       (MZD_MAX_INITRD_BYTES & (MZD_DMA_ALIGN - 1U)) == 0,
	       "initrd staging region must be DMA cacheline aligned");
_Static_assert((MZD_MAX_CMDLINE_BYTES & (MZD_DMA_ALIGN - 1U)) == 0,
	       "cmdline staging buffer must be a multiple of MZD_DMA_ALIGN");
_Static_assert(MZD_STOCK_INITRD_ADDR + MZD_MAX_STOCK_INITRD_BYTES <= 0x18000000UL,
	       "stock initrd must stay strictly below lvds_fb0");
_Static_assert(MZD_KERNEL_LOAD_ADDR + MZD_MAX_KERNEL_BYTES <= 0x18000000UL,
	       "kernel staging must stay strictly below lvds_fb0");
_Static_assert(MZD_DTB_LOAD_ADDR >= 0x18300000UL &&
	       MZD_DTB_LOAD_ADDR + MZD_MAX_DTB_BYTES <= MZD_INITRD_LOAD_ADDR,
	       "dtb staging must stay strictly disjoint from lvds_fb0 and initrd");
_Static_assert(MZD_INITRD_LOAD_ADDR >= 0x18300000UL &&
	       MZD_INITRD_LOAD_ADDR + MZD_MAX_INITRD_BYTES <= 0x37FF2000UL,
	       "initrd staging must stay strictly disjoint from lvds_fb0 and kexec_vault");

/* ARM32 zImage, FDT, and IBC 1.68.21 ATAGS constants */
#define ARM_ZIMAGE_MAGIC		0x016F2818U
#define FDT_MAGIC_BE			0xEDFE0DD0U
#define MZD_STOCK_MACH_TYPE		0x00000EFDU
#define MZD_STOCK_DEFAULT_REV		0x00063000U
#define MZD_ATAG_NONE			0x00000000U
#define MZD_ATAG_CORE			0x54410001U
#define MZD_ATAG_MEM			0x54410002U
#define MZD_ATAG_RAMDISK		0x54410004U
#define MZD_ATAG_REVISION		0x54410007U
#define MZD_ATAG_CMDLINE		0x54410009U
#define MZD_ATAG_INITRD2		0x54420005U

/* ============================================================================
 * Preamble Entry Telemetry (populated at instruction #0 by stage1_stub.S)
 * ============================================================================ */

struct mzd_entry_telem {
	u32 magic;		/* 0x4D5A4431 ("MZD1") */
	u32 entry_pc;		/* Runtime physical load address of byte 0 */
	u32 entry_r1;		/* mach_id (0x0efd IBC / 0xffffffff kexec) */
	u32 entry_r2;		/* ATAGS (0x10000100) or DTB pointer */
	u32 entry_sctlr;	/* SCTLR before stub sanitized M/C/I/Z */
	u32 entry_gpt_cnt;	/* Raw GPT1_CNT before U-Boot timer_init() */
	u32 entry_gpio3_dr;	/* GPIO3_DR at entry */
	u32 entry_gpio2_psr;	/* GPIO2_PSR at entry (bit10=VIP_IRQ, bit11=REV) */
};

/* ============================================================================
 * High-Resolution Dual-Clock Helpers (PMCCNTR div-64 + 3 MHz GPT1)
 * ============================================================================ */

static u32 g_pm_board_init;
static u32 g_gpt_board_init;
static u32 g_pm_hz;		/* Calibrated PMCCNTR tick rate (Hz) */

static inline u32 read_pmccntr(void)
{
	u32 val;

	asm volatile("mrc p15, 0, %0, c9, c13, 0" : "=r"(val));
	return val;
}

static inline u32 read_gpt1(void)
{
	return readl(MZD_GPT1_CNT_ADDR);
}

static u32 pm_delta_to_us(u32 delta_ticks)
{
	if (!g_pm_hz) {
		u32 arm_hz = mxc_get_clock(MXC_ARM_CLK);

		g_pm_hz = arm_hz ? (arm_hz / 64U) : 15562500U;
	}
	return (u32)(((u64)delta_ticks * 1000000ULL) / (u64)g_pm_hz);
}

static u32 gpt_delta_to_us(u32 start, u32 end)
{
	/* GPT1 runs at exactly 3.000 MHz under CONFIG_MXC_GPT_HCLK=y */
	return (end - start) / 3U;
}

static void calibrate_pmccntr(void)
{
	u32 g0, g1, p0, p1, dg, dp;

	/* Measure over exactly 3000 GPT1 ticks (= 1.000 ms) */
	g0 = read_gpt1();
	p0 = read_pmccntr();
	do {
		g1 = read_gpt1();
	} while ((u32)(g1 - g0) < 3000U);
	p1 = read_pmccntr();

	dg = g1 - g0;
	dp = p1 - p0;
	if (dg > 0 && dp > 0)
		g_pm_hz = (u32)(((u64)dp * 3000000ULL) / (u64)dg);
	else
		g_pm_hz = mxc_get_clock(MXC_ARM_CLK) / 64U;
}

static void unsilence_console(void)
{
	gd->flags &= ~GD_FLG_SILENT;
}

/* ============================================================================
 * Watchdog & GPIO Helpers
 * ============================================================================ */

static void wdi_ensure_disabled_and_kick(void)
{
	u32 dr, gdir;

	/* Keep DO_WDI_DISABLE (GPIO3_IO23) asserted HIGH and pulse DO_WDI (GPIO3_IO20) */
	gdir = readl(MZD_GPIO3_BASE + MZD_GPIO_GDIR);
	gdir |= MZD_DO_WDI_DIS_BIT | MZD_DO_WDI_BIT;
	writel(gdir, MZD_GPIO3_BASE + MZD_GPIO_GDIR);

	dr = readl(MZD_GPIO3_BASE + MZD_GPIO_DR);
	dr |= MZD_DO_WDI_DIS_BIT | MZD_DO_WDI_BIT;
	writel(dr, MZD_GPIO3_BASE + MZD_GPIO_DR);
	udelay(5);
	dr &= ~MZD_DO_WDI_BIT;
	writel(dr, MZD_GPIO3_BASE + MZD_GPIO_DR);
}

static inline bool vip_irq_asserted(void)
{
	return (readl(MZD_GPIO2_BASE + MZD_GPIO_PSR) & MZD_VIP_IRQ_BIT) == 0;
}

static inline bool reverse_gpio_engaged(void)
{
	return (readl(MZD_GPIO2_BASE + MZD_GPIO_PSR) & MZD_REVERSE_BIT) != 0;
}

/* ============================================================================
 * Direct ECSPI2 (0x0200C000) 4 MHz Mode 3 Renesas VIP SPI Early Probe
 * ============================================================================ */

#define VIP_FRAME_LEN			20
#define VIP_MSG_SYS_HELLO		0x0002U
#define VIP_MSG_HB_RESP			0x0030U
#define VIP_MSG_HB_REQ			0x0031U
#define VIP_MSG_BACK_DEV		0x009BU
#define VIP_MSG_BACK_CMD		0x00B3U
#define VIP_MSG_SPI_COMM_READY		0x0160U

struct vip_probe_result {
	u32 pre_conreg;
	u32 pre_configreg;
	u32 cspi_clk_hz;
	u32 sclk_hz;
	u32 xfers;
	u32 rx_acks;
	u32 rx_valid;
	u32 rx_nacks;
	u32 rx_timeouts;
	bool irq_at_start;
	bool back_seen;
	u16 seen_ids[8];
	u32 seen_count;
	u32 rx_samples[4];
	u32 rx_sample_count;
};

static u8 vip_checksum(const u8 *buf)
{
	u8 sum = 0;
	int i;

	for (i = 0; i < 19; i++)
		sum = (u8)(sum + buf[i]);
	return sum;
}

static void vip_encode_frame(u8 out[VIP_FRAME_LEN], u16 msg_id)
{
	memset(out, 0, VIP_FRAME_LEN);
	out[0] = (u8)(msg_id & 0xFF);
	out[1] = (u8)((msg_id >> 8) & 0xFF);
	out[2] = 0;
	out[19] = vip_checksum(out);
}

static u32 ecspi2_init_4mhz_mode3(struct vip_probe_result *res)
{
	u32 clk_hz, pre_div = 0, post_div = 0, conreg, cfgreg;
	u32 target_hz = 4000000U;

	/* Ungate ECSPI2 clock (spi_num = 1 -> CCM_CCGR1[3:2]) */
	enable_spi_clk(1, 1);

	res->pre_conreg = readl(MZD_ECSPI2_BASE + ECSPI_CONREG);
	res->pre_configreg = readl(MZD_ECSPI2_BASE + ECSPI_CONFIGREG);

	clk_hz = mxc_get_clock(MXC_CSPI_CLK);
	if (clk_hz == 0)
		clk_hz = 60000000U;
	res->cspi_clk_hz = clk_hz;

	if (clk_hz > target_hz) {
		u32 div = (clk_hz + target_hz - 1U) / target_hz;

		while (div > 16U && post_div < 15U) {
			div = (div + 1U) >> 1;
			post_div++;
		}
		pre_div = (div > 0U) ? (div - 1U) : 0U;
		if (pre_div > 15U)
			pre_div = 15U;
	}
	res->sclk_hz = clk_hz / ((pre_div + 1U) << post_div);

	/* Glitch-free reset: keep CHANNEL_MODE=0xF set so SCLK never glitches */
	writel(ECSPI_CONREG_MODE_ALL, MZD_ECSPI2_BASE + ECSPI_CONREG);
	udelay(2);
	writel(0, MZD_ECSPI2_BASE + ECSPI_INTREG);
	writel(0, MZD_ECSPI2_BASE + ECSPI_DMAREG);
	writel(0, MZD_ECSPI2_BASE + ECSPI_PERIODREG);

	/* Master mode, all channels = 0xF, 160-bit burst (matches silicon 0x09f0e0f1) */
	conreg = ECSPI_CONREG_EN | ECSPI_CONREG_MODE_ALL |
		 ((post_div & 0xFU) << 8) | ((pre_div & 0xFU) << 12) |
		 ((160U - 1U) << 20);
	writel(conreg, MZD_ECSPI2_BASE + ECSPI_CONREG);
	udelay(2);

	/* Mode 3 (CPHA=1, CPOL=1, SS_CTL=1, idle-high SCLK; silicon 0x00100111) */
	cfgreg = BIT(0) | BIT(4) | BIT(8) | BIT(20);
	writel(cfgreg, MZD_ECSPI2_BASE + ECSPI_CONFIGREG);
	writel(ECSPI_STATREG_TC | ECSPI_STATREG_RO, MZD_ECSPI2_BASE + ECSPI_STATREG);

	while (readl(MZD_ECSPI2_BASE + ECSPI_STATREG) & ECSPI_STATREG_RR)
		(void)readl(MZD_ECSPI2_BASE + ECSPI_RXDATA);
	udelay(50);

	return conreg;
}

static bool ecspi2_xfer_20(u32 base_conreg, const u8 tx[VIP_FRAME_LEN],
			   u8 rx[VIP_FRAME_LEN])
{
	int i;
	u32 t0;

	while (readl(MZD_ECSPI2_BASE + ECSPI_STATREG) & ECSPI_STATREG_RR)
		(void)readl(MZD_ECSPI2_BASE + ECSPI_RXDATA);

	writel(ECSPI_STATREG_TC | ECSPI_STATREG_RO, MZD_ECSPI2_BASE + ECSPI_STATREG);

	for (i = 0; i < 5; i++) {
		u32 w = ((u32)tx[i * 4 + 0] << 24) |
			((u32)tx[i * 4 + 1] << 16) |
			((u32)tx[i * 4 + 2] << 8) |
			((u32)tx[i * 4 + 3]);
		writel(w, MZD_ECSPI2_BASE + ECSPI_TXDATA);
	}

	writel(base_conreg | ECSPI_CONREG_XCH, MZD_ECSPI2_BASE + ECSPI_CONREG);

	t0 = read_gpt1();
	while (!(readl(MZD_ECSPI2_BASE + ECSPI_STATREG) & ECSPI_STATREG_TC)) {
		if ((u32)(read_gpt1() - t0) > 6000U) /* 2 ms timeout */
			return false;
	}
	writel(ECSPI_STATREG_TC, MZD_ECSPI2_BASE + ECSPI_STATREG);

	for (i = 0; i < 5; i++) {
		u32 w = readl(MZD_ECSPI2_BASE + ECSPI_RXDATA);

		rx[i * 4 + 0] = (u8)((w >> 24) & 0xFF);
		rx[i * 4 + 1] = (u8)((w >> 16) & 0xFF);
		rx[i * 4 + 2] = (u8)((w >> 8) & 0xFF);
		rx[i * 4 + 3] = (u8)(w & 0xFF);
	}

	return true;
}

static void vip_record_id(struct vip_probe_result *res, u16 id)
{
	u32 i;

	for (i = 0; i < res->seen_count; i++) {
		if (res->seen_ids[i] == id)
			return;
	}
	if (res->seen_count < ARRAY_SIZE(res->seen_ids))
		res->seen_ids[res->seen_count++] = id;
}

static void vip_pace_wait_irq(u32 max_wait_us)
{
	u32 t0;

	/* Minimum settle so VIP ISR releases GPIO42 from the just-completed frame */
	udelay(100);
	if (max_wait_us <= 100U)
		return;

	t0 = read_gpt1();
	while (!vip_irq_asserted()) {
		if ((u32)(read_gpt1() - t0) >= (max_wait_us - 100U) * 3U)
			break;
	}
}

static void vip_early_probe(struct vip_probe_result *res)
{
	static const u8 frame_idle[VIP_FRAME_LEN] = { 0 };
	static const u8 frame_ack[VIP_FRAME_LEN] = { 0xC1, 0x03 };
	static const u8 frame_nack[VIP_FRAME_LEN] = { 0xC2, 0x03 };
	u8 tx_queue[8][VIP_FRAME_LEN];
	u32 q_head = 0, q_tail = 0;
	u8 in_flight[VIP_FRAME_LEN];
	bool has_in_flight = false;
	bool awaiting_ack = false;
	bool back_acked = false;
	u8 send_count = 0;
	u8 tx_ctrl_kind = 0; /* 0=none, 1=ACK, 2=NACK */
	u32 base_conreg, max_instant, xfer, probe_t0;

	memset(res, 0, sizeof(*res));
	res->irq_at_start = vip_irq_asserted();
	base_conreg = ecspi2_init_4mhz_mode3(res);
	probe_t0 = read_gpt1();

	/* Enqueue minimal verified handshake: 0x0002 + 0x0160 + 0x0030 */
	vip_encode_frame(tx_queue[q_tail++ & 7], VIP_MSG_SYS_HELLO);
	vip_encode_frame(tx_queue[q_tail++ & 7], VIP_MSG_SPI_COMM_READY);
	vip_encode_frame(tx_queue[q_tail++ & 7], VIP_MSG_HB_RESP);

	max_instant = res->irq_at_start ? 24U : 11U;

	for (xfer = 0; xfer < 40U; xfer++) {
		const u8 *tx_ptr;
		bool sent_data = false;
		u8 rx[VIP_FRAME_LEN];
		bool is_idle, is_ack, is_nack, pop_in_flight;

		/* Transfer 0: leading FRAME_IDLE flush clears any mid-frame state
		 * across warm kexec before we transmit our first command frame. */
		if (xfer == 0U) {
			tx_ptr = frame_idle;
		} else if (tx_ctrl_kind == 1) {
			tx_ptr = frame_ack;
		} else if (tx_ctrl_kind == 2) {
			tx_ptr = frame_nack;
		} else if (!awaiting_ack) {
			if (!has_in_flight && q_head != q_tail) {
				memcpy(in_flight, tx_queue[q_head++ & 7], VIP_FRAME_LEN);
				has_in_flight = true;
				send_count = 0;
			}
			if (has_in_flight) {
				tx_ptr = in_flight;
				sent_data = true;
			} else {
				tx_ptr = frame_idle;
			}
		} else {
			tx_ptr = frame_idle;
		}

		if (!ecspi2_xfer_20(base_conreg, tx_ptr, rx)) {
			res->rx_timeouts++;
			break;
		}
		res->xfers++;

		is_idle = (rx[0] == 0x00 && rx[1] == 0x00);
		is_ack = (rx[0] == 0xC1 && rx[1] == 0x03);
		is_nack = (rx[0] == 0xC2 && rx[1] == 0x03);
		if (!is_idle && res->rx_sample_count < ARRAY_SIZE(res->rx_samples)) {
			res->rx_samples[res->rx_sample_count++] =
				((u32)rx[0] << 24) | ((u32)rx[1] << 16) |
				((u32)rx[2] << 8) | (u32)rx[19];
		}

		/* Retry in-flight TX up to 3 attempts on NACK/missed ACK */
		pop_in_flight = awaiting_ack && has_in_flight &&
			(is_ack || (is_nack ? send_count >= 3U : send_count >= 2U));

		if (is_idle) {
			tx_ctrl_kind = 0;
		} else if (is_ack) {
			res->rx_acks++;
			tx_ctrl_kind = 0;
		} else if (is_nack) {
			res->rx_nacks++;
			tx_ctrl_kind = 0;
		} else if (rx[19] != vip_checksum(rx)) {
			tx_ctrl_kind = 2;
		} else {
			u16 msg_id = (u16)(((u16)rx[0] | ((u16)rx[1] << 8)) & 0x03FFU);
			u8 plen = rx[2] <= 16 ? rx[2] : 16;

			res->rx_valid++;
			tx_ctrl_kind = 1;
			vip_record_id(res, msg_id);

			if (msg_id == VIP_MSG_HB_REQ && (q_tail - q_head) < 8)
				vip_encode_frame(tx_queue[q_tail++ & 7], VIP_MSG_HB_RESP);
			else if (msg_id == VIP_MSG_SYS_HELLO && (q_tail - q_head) < 8)
				vip_encode_frame(tx_queue[q_tail++ & 7], VIP_MSG_SPI_COMM_READY);
			else if ((msg_id == VIP_MSG_BACK_CMD || msg_id == VIP_MSG_BACK_DEV) &&
				 (plen == 0 || rx[3] != 0))
				res->back_seen = true;
		}

		if (res->back_seen && tx_ptr == frame_ack)
			back_acked = true;

		if (sent_data) {
			awaiting_ack = true;
			send_count++;
		} else {
			awaiting_ack = false;
		}
		if (pop_in_flight) {
			has_in_flight = false;
			send_count = 0;
		}

		/* Once Back is detected, send one final FRAME_ACK to VIP before breaking */
		if (back_acked || (res->back_seen && tx_ctrl_kind == 0))
			break;

		/* Hard 15 ms ceiling so cold-boot latency stays deterministic */
		if ((u32)(read_gpt1() - probe_t0) >= 45000U)
			break;

		if ((xfer + 1U) >= max_instant && !vip_irq_asserted() &&
		    !has_in_flight && q_head == q_tail && tx_ctrl_kind == 0)
			break;

		vip_pace_wait_irq((awaiting_ack || tx_ctrl_kind != 0) ? 1500U : 500U);
	}
}

/* ============================================================================
 * MZB1 Boot-Control Block (mmcblk0boot1 sectors 1 & 5, double-fenced writes)
 * ============================================================================ */

struct mzb1_runtime {
	struct mzb1_block active;
	bool valid;
	bool copy_a_valid;
	bool copy_b_valid;
	u32 active_sector;
	u32 next_write_sector;
	u32 boot1_magics[8];
};

enum mzb1_boot_kind {
	MZB1_TARGET_CUSTOM = 0,
	MZB1_TARGET_STAGE2 = 1,
	MZB1_TARGET_STOCK  = 2,
};

struct mzb1_decision {
	enum mzb1_boot_kind kind;
	u8 slot;		/* MZB1_SLOT_A or MZB1_SLOT_B when CUSTOM */
	u8 attempt;		/* 1..=max_attempts when CUSTOM */
	bool rolled_back;
	u32 reason_rc;
	bool need_commit;
	struct mzb1_block next_block;
};

static bool mzb1_validate(const struct mzb1_block *blk)
{
	u32 calc;

	if (blk->magic != MZB1_MAGIC_LE)
		return false;
	if (blk->schema_ver != MZB1_SCHEMA_VER)
		return false;
	if (blk->active_slot > MZB1_SLOT_B)
		return false;
	if (blk->pending_slot > MZB1_SLOT_B && blk->pending_slot != MZB1_SLOT_NONE)
		return false;
	if (blk->default_os > MZB1_DEFAULT_STOCK)
		return false;
	if (blk->max_attempts < MZB1_MIN_ATTEMPTS ||
	    blk->max_attempts > MZB1_MAX_ATTEMPTS_CAP)
		return false;
	if (blk->next_action > MZB1_ACTION_INSTALL_COMPLETE)
		return false;
	if (blk->stage2_part_num < MZB1_MIN_DATA_PART ||
	    blk->stage2_part_num > MZB1_MAX_DATA_PART)
		return false;
	if (blk->os_part_num < MZB1_MIN_DATA_PART ||
	    blk->os_part_num > MZB1_MAX_DATA_PART)
		return false;

	calc = crc32(0, (const unsigned char *)blk, MZB1_CRC_OFFSET);
	return calc == blk->crc32;
}

static void mzb1_finalize_crc(struct mzb1_block *blk)
{
	blk->magic = MZB1_MAGIC_LE;
	blk->schema_ver = MZB1_SCHEMA_VER;
	memset(blk->reserved, 0, sizeof(blk->reserved));
	blk->crc32 = crc32(0, (const unsigned char *)blk, MZB1_CRC_OFFSET);
}

static void mzb1_read_boot1(struct blk_desc *desc, struct mzb1_runtime *rt)
{
	static u8 boot1_buf[4096] __aligned(ARCH_DMA_MINALIGN);
	u32 i;

	memset(rt, 0, sizeof(*rt));
	rt->next_write_sector = MZB1_SECTOR_A;

	if (!desc)
		return;

	if (blk_dselect_hwpart(desc, 2) != 0)
		return;

	if (blk_dread(desc, 0, 8, boot1_buf) == 8) {
		const struct mzb1_block *a =
			(const struct mzb1_block *)(boot1_buf + MZB1_SECTOR_A * 512);
		const struct mzb1_block *b =
			(const struct mzb1_block *)(boot1_buf + MZB1_SECTOR_B * 512);

		for (i = 0; i < 8; i++)
			memcpy(&rt->boot1_magics[i], boot1_buf + i * 512, 4);

		rt->copy_a_valid = mzb1_validate(a);
		rt->copy_b_valid = mzb1_validate(b);

		if (rt->copy_a_valid && (!rt->copy_b_valid || a->seq >= b->seq)) {
			rt->active = *a;
			rt->valid = true;
			rt->active_sector = MZB1_SECTOR_A;
			rt->next_write_sector = MZB1_SECTOR_B;
		} else if (rt->copy_b_valid) {
			rt->active = *b;
			rt->valid = true;
			rt->active_sector = MZB1_SECTOR_B;
			rt->next_write_sector = MZB1_SECTOR_A;
		}
	}

	/* Always return immediately to User Data Area (hwpart 0) */
	(void)blk_dselect_hwpart(desc, 0);
}

/*
 * Double-fenced atomic single-sector MZB1 writer:
 *   Layer 1 (here): refuses any sector other than 1 or 5, validates CRC before write,
 *                   requires hwpart == 2, verifies readback byte-for-byte, and
 *                   unconditionally restores hwpart 0 on every exit path.
 *   Layer 2 (drivers/mmc/mmc_write.c): rejects any mmc_bwrite unless
 *                   hwpart == 2 && blkcnt == 1 && (start == 1 || start == 5).
 */
static int mzb1_write_sector(struct blk_desc *desc, struct mzb1_runtime *rt,
			     const struct mzb1_block *candidate)
{
	static u8 tx_buf[512] __aligned(ARCH_DMA_MINALIGN);
	static u8 rx_buf[512] __aligned(ARCH_DMA_MINALIGN);
	struct mzb1_block next_blk;
	u32 target_lba;
	int ret = -EIO;

	if (!desc || !rt || !rt->valid || !candidate)
		return -EINVAL;

	target_lba = rt->next_write_sector;
	if (target_lba != MZB1_SECTOR_A && target_lba != MZB1_SECTOR_B)
		return -EINVAL;

	if (rt->active.seq == ~0ULL)
		return -EOVERFLOW;

	next_blk = *candidate;
	next_blk.seq = rt->active.seq + 1ULL;
	mzb1_finalize_crc(&next_blk);
	if (!mzb1_validate(&next_blk))
		return -EINVAL;

	memcpy(tx_buf, &next_blk, sizeof(next_blk));

	if (blk_dselect_hwpart(desc, 2) != 0)
		return -EIO;

	if (desc->hwpart == 2) {
		if (blk_dwrite(desc, target_lba, 1, tx_buf) == 1 &&
		    blk_dread(desc, target_lba, 1, rx_buf) == 1 &&
		    memcmp(tx_buf, rx_buf, sizeof(next_blk)) == 0) {
			rt->active = next_blk;
			rt->active_sector = target_lba;
			rt->next_write_sector = (target_lba == MZB1_SECTOR_A)
				? MZB1_SECTOR_B : MZB1_SECTOR_A;
			ret = 0;
		}
	}

	/* Unconditionally restore User Data Area (hwpart 0) */
	(void)blk_dselect_hwpart(desc, 0);
	return ret;
}

/* Exact C mirror of boot/crates/mzd-boot-layout/src/mzb1.rs::evaluate_stage1_boot() */
static void mzb1_plan_boot(const struct mzb1_block *cur, bool back_held,
			   struct mzb1_decision *out)
{
	struct mzb1_block next = *cur;
	bool had_install_complete;
	bool had_action;
	bool has_pending;
	u8 candidate;

	memset(out, 0, sizeof(*out));

	if (back_held) {
		out->kind = MZB1_TARGET_STAGE2;
		out->reason_rc = MZB1_RC_OK;
		out->need_commit = false;
		return;
	}

	if (cur->min_stage1_abi > MZD_STAGE1_ABI) {
		next.last_stage1_rc = MZB1_RC_ABI_TOO_OLD;
		out->kind = MZB1_TARGET_STAGE2;
		out->reason_rc = MZB1_RC_ABI_TOO_OLD;
		out->need_commit = true;
		out->next_block = next;
		return;
	}

	if (cur->next_action == MZB1_ACTION_BOOT_MENU) {
		next.next_action = MZB1_ACTION_NONE;
		next.last_stage1_rc = MZB1_RC_OK;
		out->kind = MZB1_TARGET_STAGE2;
		out->reason_rc = MZB1_RC_OK;
		out->need_commit = true;
		out->next_block = next;
		return;
	}

	if (cur->next_action == MZB1_ACTION_BOOT_STOCK ||
	    (cur->default_os == MZB1_DEFAULT_STOCK &&
	     cur->next_action != MZB1_ACTION_BOOT_CUSTOM_ONCE &&
	     cur->next_action != MZB1_ACTION_INSTALL_COMPLETE)) {
		out->kind = MZB1_TARGET_STOCK;
		out->reason_rc = MZB1_RC_OK;
		if (cur->next_action == MZB1_ACTION_BOOT_STOCK) {
			next.next_action = MZB1_ACTION_NONE;
			next.last_stage1_rc = MZB1_RC_OK;
			out->need_commit = true;
			out->next_block = next;
		}
		return;
	}

	/*
	 * Custom OS boot:
	 *  - Active trial / unconfirmed slot (pending_slot != NONE,
	 *    next_action == InstallComplete, or boot_attempts > 0):
	 *    enforce full 3-strike trial & automatic rollback / Stage 2 recovery.
	 *  - Already-settled steady-state slot (pending_slot == NONE,
	 *    next_action == NONE, boot_attempts == 0, last_stage1_rc == OK):
	 *    boot directly with ZERO mmcblk0boot1 writes (saves ~644 ms cold /
	 *    ~161 ms warm on Toshiba MMC04G and eliminates everyday boot1 wear).
	 */
	had_install_complete = (next.next_action == MZB1_ACTION_INSTALL_COMPLETE);
	had_action = (next.next_action != MZB1_ACTION_NONE);
	if (had_install_complete) {
		next.next_action = MZB1_ACTION_NONE;
		next.boot_attempts = 0;
	} else if (next.next_action == MZB1_ACTION_BOOT_CUSTOM_ONCE) {
		next.next_action = MZB1_ACTION_NONE;
	}

	has_pending = (next.pending_slot <= MZB1_SLOT_B);
	candidate = has_pending ? next.pending_slot : next.active_slot;

	if (!has_pending && !had_install_complete && next.boot_attempts == 0) {
		out->kind = MZB1_TARGET_CUSTOM;
		out->slot = candidate;
		out->attempt = 0;
		out->rolled_back = false;
		out->reason_rc = MZB1_RC_OK;
		if (had_action || next.last_stage1_rc != MZB1_RC_OK) {
			next.last_stage1_rc = MZB1_RC_OK;
			out->need_commit = true;
			out->next_block = next;
		} else {
			out->need_commit = false;
		}
		return;
	}

	if (next.boot_attempts >= next.max_attempts) {
		if (has_pending && next.pending_slot != next.active_slot) {
			next.pending_slot = MZB1_SLOT_NONE;
			next.boot_attempts = 1;
			next.last_stage1_rc = MZB1_RC_ROLLED_BACK;
			out->kind = MZB1_TARGET_CUSTOM;
			out->slot = next.active_slot;
			out->attempt = 1;
			out->rolled_back = true;
			out->reason_rc = MZB1_RC_ROLLED_BACK;
			out->need_commit = true;
			out->next_block = next;
			return;
		}
		next.last_stage1_rc = MZB1_RC_STRIKE_EXHAUSTED;
		out->kind = MZB1_TARGET_STAGE2;
		out->reason_rc = MZB1_RC_STRIKE_EXHAUSTED;
		out->need_commit = true;
		out->next_block = next;
		return;
	}

	if (next.boot_attempts < 0xFFU)
		next.boot_attempts++;
	next.last_stage1_rc = MZB1_RC_OK;
	out->kind = MZB1_TARGET_CUSTOM;
	out->slot = candidate;
	out->attempt = next.boot_attempts;
	out->rolled_back = false;
	out->reason_rc = MZB1_RC_OK;
	out->need_commit = true;
	out->next_block = next;
}

/* ============================================================================
 * Clean uSDHC3 & UART2 Quiesce, Ext4 RO Loader, FDT & ATAGS Builders
 * ============================================================================ */

static void quiesce_usdhc3_for_linux(struct mmc *mmc, struct blk_desc *desc)
{
	struct mmc_cmd cmd;
	u32 t0;

	if (desc)
		(void)blk_dselect_hwpart(desc, 0);

	if (mmc) {
		(void)mmc_switch_part(mmc, 0);

		memset(&cmd, 0, sizeof(cmd));
		cmd.cmdidx = MMC_CMD_GO_IDLE_STATE;
		cmd.cmdarg = 0;
		cmd.resp_type = MMC_RSP_NONE;
		(void)mmc_send_cmd(mmc, &cmd, NULL);
	}

	setbits_le32(MZD_USDHC3_SYSCTL, MZD_USDHC_SYSCTL_RSTA);
	t0 = read_gpt1();
	while (readl(MZD_USDHC3_SYSCTL) & MZD_USDHC_SYSCTL_RSTA) {
		if ((u32)(read_gpt1() - t0) > 30000U)
			break;
	}
}

static void uart2_flush_and_quiesce(bool mask_irqs)
{
	u32 t0 = read_gpt1();

	while (!(readl(MZD_UART2_BASE + MZD_UART_USR2) & MZD_UART_USR2_TXDC)) {
		if ((u32)(read_gpt1() - t0) > 300000U)
			break;
	}
	if (mask_irqs) {
		writel(0x0001U, MZD_UART2_BASE + MZD_UART_UCR1);
		writel(0x0000U, MZD_UART2_BASE + MZD_UART_UCR4);
		writel(0xFFFFU, MZD_UART2_BASE + MZD_UART_USR1);
		writel(0xFFFFU, MZD_UART2_BASE + MZD_UART_USR2);
	}
}

static int mount_ext4_data_part(struct blk_desc *desc, u8 part_num,
				const struct mzb1_block *mzb)
{
	struct disk_partition pinfo;
	u64 exp_start = 0, exp_sectors = 0;

	if (!desc || part_num < MZB1_MIN_DATA_PART || part_num > MZB1_MAX_DATA_PART)
		return -EINVAL;

	if (blk_dselect_hwpart(desc, 0) != 0)
		return -EIO;

	if (part_get_info(desc, part_num, &pinfo) != 0)
		return -ENOENT;

	if (mzb) {
		if (part_num == 3) {
			exp_start = mzb->p3_start_lba;
			exp_sectors = mzb->p3_sectors;
		} else if (part_num == 4) {
			exp_start = mzb->p4_start_lba;
			exp_sectors = mzb->p4_sectors;
		}
		if ((exp_start && (u64)pinfo.start != exp_start) ||
		    (exp_sectors && (u64)pinfo.size != exp_sectors))
			return -EIO;
	}

	return ext4fs_probe(desc, &pinfo);
}

/*
 * Fail-closed DMA-aligned ext4 loader:
 *   - Rejects any destination pointer not aligned to MZD_DMA_ALIGN (>= 64 B)
 *     and any buffer capacity not a multiple of MZD_DMA_ALIGN BEFORE touching
 *     ext4 so uSDHC3 SDMA invalidate_dcache_range() can NEVER clobber an
 *     adjacent dirty L1 cacheline.
 *   - Verifies ALIGN(flen, MZD_DMA_ALIGN) <= buf_cap so trailing cacheline
 *     invalidation can never straddle live memory past dst + buf_cap.
 */
static int try_load_ext4_file(const char *path, void *dst, loff_t buf_cap,
			      loff_t max_bytes, loff_t *out_len)
{
	loff_t flen = 0, act = 0;
	u64 aligned_end;

	if (!path || !dst || !out_len || buf_cap <= 0 || max_bytes <= 0 ||
	    max_bytes > buf_cap ||
	    ((uintptr_t)dst & (MZD_DMA_ALIGN - 1U)) != 0 ||
	    ((u64)buf_cap & (u64)(MZD_DMA_ALIGN - 1U)) != 0) {
		unsilence_console();
		printf("[MZD1_ERR] DMA alignment invariant failed: path=%s dst=%p cap=%lld max=%lld align=%u\n",
		       path ? path : "(null)", dst,
		       (long long)buf_cap, (long long)max_bytes,
		       (unsigned int)MZD_DMA_ALIGN);
		return -EINVAL;
	}

	if (!ext4fs_exists(path))
		return -ENOENT;
	if (ext4fs_open(path, &flen) < 0)
		return -EIO;
	if (flen <= 0)
		return -EINVAL;
	if (flen > max_bytes)
		return -EFBIG;

	aligned_end = ((u64)flen + (u64)(MZD_DMA_ALIGN - 1U)) &
		      ~(u64)(MZD_DMA_ALIGN - 1U);
	if (aligned_end > (u64)buf_cap) {
		unsilence_console();
		printf("[MZD1_ERR] DMA tail alignment exceeds buffer: path=%s flen=%lld aligned=%llu cap=%lld\n",
		       path, (long long)flen, (unsigned long long)aligned_end,
		       (long long)buf_cap);
		return -EFBIG;
	}

	if (ext4fs_read((char *)dst, 0, flen, &act) < 0 || act != flen)
		return -EIO;
	*out_len = act;
	return 0;
}

static void trim_ascii_cmdline(char *buf, size_t len);

/* Load a small ASCII cmdline file strictly via a cacheline-aligned static staging buffer */
static int try_load_ext4_cmdline(const char *path, char *out_buf, size_t out_cap)
{
	static char dma_cmdline_buf[MZD_MAX_CMDLINE_BYTES] __aligned(MZD_DMA_ALIGN);
	loff_t c_len = 0;
	size_t max_copy;
	int rc;

	if (!out_buf || out_cap == 0)
		return -EINVAL;
	out_buf[0] = '\0';

	max_copy = (out_cap - 1U) < sizeof(dma_cmdline_buf)
		? (out_cap - 1U) : sizeof(dma_cmdline_buf);
	if (max_copy == 0)
		return -EINVAL;

	rc = try_load_ext4_file(path, dma_cmdline_buf, (loff_t)sizeof(dma_cmdline_buf),
				(loff_t)max_copy, &c_len);
	if (rc != 0)
		return rc;

	memcpy(out_buf, dma_cmdline_buf, (size_t)c_len);
	trim_ascii_cmdline(out_buf, (size_t)c_len);
	return 0;
}

static void trim_ascii_cmdline(char *buf, size_t len)
{
	size_t i;

	buf[len] = '\0';
	for (i = 0; i < len; i++) {
		if (buf[i] == '\r' || buf[i] == '\n' || buf[i] == '\0') {
			buf[i] = '\0';
			break;
		}
		if ((u8)buf[i] < 0x20 || (u8)buf[i] > 0x7E)
			buf[i] = ' ';
	}
	i = strlen(buf);
	while (i > 0 && buf[i - 1] == ' ')
		buf[--i] = '\0';
}

/* Parse incoming IBC 1.68.21 ATAGS @ r2 (before we overwrite 0x10000100) */
static void parse_incoming_ibc_atags(u32 atags_addr, u32 *out_rev,
				     char *out_cmd, size_t out_cmd_sz)
{
	const u32 *p;
	u32 walked = 0;

	*out_rev = MZD_STOCK_DEFAULT_REV;
	out_cmd[0] = '\0';

	if (atags_addr < PHYS_SDRAM || atags_addr >= (PHYS_SDRAM + SZ_1G - 4096U) ||
	    (atags_addr & 3U) != 0)
		return;

	p = (const u32 *)(uintptr_t)atags_addr;
	if (p[0] < 2U || p[1] != MZD_ATAG_CORE)
		return;

	while (walked < 1024U) {
		u32 words = p[0];
		u32 tag = p[1];

		if (tag == MZD_ATAG_NONE || words < 2U || (walked + words) > 1024U)
			break;
		if (tag == MZD_ATAG_REVISION && words >= 3U) {
			*out_rev = p[2];
		} else if (tag == MZD_ATAG_CMDLINE && words > 2U) {
			size_t avail = (size_t)(words - 2U) * 4U;
			size_t n = avail < (out_cmd_sz - 1U) ? avail : (out_cmd_sz - 1U);

			memcpy(out_cmd, &p[2], n);
			trim_ascii_cmdline(out_cmd, n);
		}
		p += words;
		walked += words;
	}
}

struct mzd_s1_prof {
	u32 core_us;
	u32 vip_us;
	u32 mmc_us;
	u32 mzb_r_us;
	u32 mzb_w_us;
	u32 mnt_us;
	u32 k_us;
	u32 d_us;
	u32 i_us;
	const char *mode;
	u32 width;
	u32 clk_mhz;
	u32 sclk_mhz;
	u32 sd3_mux;
};

static const char *mmc_mode_short_tag(enum bus_mode mode)
{
	switch (mode) {
	case MMC_LEGACY:
		return "LEG";
	case MMC_HS:
		return "HS26";
	case SD_HS:
		return "SDHS";
	case MMC_HS_52:
		return "HS52";
	case MMC_DDR_52:
		return "DDR52";
	case MMC_HS_200:
		return "HS200";
	case MMC_HS_400:
		return "HS400";
	case MMC_HS_400_ES:
		return "HS400ES";
	default:
		return "UNK";
	}
}

static u32 read_sd3_upper_mux_nibbles(void)
{
	u32 d7 = readl(MZD_IOMUXC_SD3_DATA7) & 0x7U;
	u32 d6 = readl(MZD_IOMUXC_SD3_DATA6) & 0x7U;
	u32 d5 = readl(MZD_IOMUXC_SD3_DATA5) & 0x7U;
	u32 d4 = readl(MZD_IOMUXC_SD3_DATA4) & 0x7U;

	return (d7 << 12) | (d6 << 8) | (d5 << 4) | d4;
}

static int format_s1_prof(char *buf, size_t sz, const struct mzd_s1_prof *p)
{
	int n;

	if (!p) {
		if (sz == 0)
			return -ENOSPC;
		buf[0] = '\0';
		return 0;
	}
	n = snprintf(buf, sz,
		     "core:%u,vip:%u,mmc:%u,mzb_r:%u,mzb_w:%u,mnt:%u,k:%u,d:%u,i:%u,mode:%s,w:%u,clk:%u,sclk:%u,sd3:%x",
		     p->core_us, p->vip_us, p->mmc_us, p->mzb_r_us, p->mzb_w_us,
		     p->mnt_us, p->k_us, p->d_us, p->i_us,
		     p->mode ? p->mode : "UNK", p->width, p->clk_mhz,
		     p->sclk_mhz, p->sd3_mux);
	if (n < 0 || (size_t)n >= sz)
		return -ENOSPC;
	return 0;
}

static int patch_linux_fdt(void *dtb, size_t max_size, u32 stage1_us,
			   const char *slot_name, u8 attempt, u8 max_attempts,
			   u32 stage1_rc, const char *cmdline_override,
			   u32 initrd_start, u32 initrd_size,
			   const struct mzd_s1_prof *prof)
{
	int ret, chosen, n;
	const char *base_args = NULL;
	int base_len = 0;
	char new_args[1024];
	char extra[512];
	char prof_buf[224];

	ret = fdt_open_into(dtb, dtb, (int)max_size);
	if (ret < 0)
		return ret;

	chosen = fdt_path_offset(dtb, "/chosen");
	if (chosen < 0)
		chosen = fdt_add_subnode(dtb, 0, "chosen");
	if (chosen < 0)
		return chosen;

	ret = fdt_setprop_string(dtb, chosen, "mzd,stage1-ver", MZD_STAGE1_VER_STR);
	if (ret < 0)
		return ret;
	ret = fdt_setprop_u32(dtb, chosen, "mzd,stage1-abi", MZD_STAGE1_ABI);
	if (ret < 0)
		return ret;
	ret = fdt_setprop_u32(dtb, chosen, "mzd,stage1-caps", MZD_STAGE1_CAPS);
	if (ret < 0)
		return ret;
	ret = fdt_setprop_u32(dtb, chosen, "mzd,stage1-us", stage1_us);
	if (ret < 0)
		return ret;
	ret = fdt_setprop_u32(dtb, chosen, "mzd,stage1-rc", stage1_rc);
	if (ret < 0)
		return ret;
	ret = fdt_setprop_string(dtb, chosen, "mzd,slot", slot_name);
	if (ret < 0)
		return ret;
	ret = fdt_setprop_u32(dtb, chosen, "mzd,attempt", attempt);
	if (ret < 0)
		return ret;

	if (initrd_size > 0) {
		ret = fdt_setprop_u32(dtb, chosen, "linux,initrd-start", initrd_start);
		if (ret < 0)
			return ret;
		ret = fdt_setprop_u32(dtb, chosen, "linux,initrd-end", initrd_start + initrd_size);
		if (ret < 0)
			return ret;
	}

	ret = format_s1_prof(prof_buf, sizeof(prof_buf), prof);
	if (ret < 0)
		return ret;

	n = snprintf(extra, sizeof(extra),
		     "mzd_boot.stage1_ver=%s mzd_boot.stage1_abi=%u mzd_boot.stage1_caps=0x%x "
		     "mzd_boot.stage1_us=%u mzd_boot.stage1_rc=%u mzd_boot.slot=%s mzd_boot.attempt=%u/%u"
		     "%s%s",
		     MZD_STAGE1_VER_STR, MZD_STAGE1_ABI, MZD_STAGE1_CAPS,
		     stage1_us, stage1_rc, slot_name, attempt, max_attempts,
		     prof_buf[0] ? " mzd_boot.s1_prof=" : "", prof_buf);
	if (n < 0 || (size_t)n >= sizeof(extra))
		return -ENOSPC;

	if (cmdline_override && cmdline_override[0] != '\0') {
		base_args = cmdline_override;
	} else {
		base_args = fdt_getprop(dtb, chosen, "bootargs", &base_len);
		if (!base_args || base_len <= 0 || base_args[0] == '\0')
			base_args = NULL;
	}

	if (base_args)
		n = snprintf(new_args, sizeof(new_args), "%s %s", base_args, extra);
	else
		n = snprintf(new_args, sizeof(new_args), "%s", extra);
	if (n < 0 || (size_t)n >= sizeof(new_args))
		return -ENOSPC;

	ret = fdt_setprop_string(dtb, chosen, "bootargs", new_args);
	if (ret < 0)
		return ret;

	return fdt_pack(dtb);
}

/* Load and jump to an FDT-based ARM32 Linux image from an already-mounted ext4 partition */
static int try_boot_linux_dir(struct mmc *mmc, struct blk_desc *desc,
			      const char *dir, const char *slot_name,
			      u8 attempt, u8 max_attempts, u32 stage1_rc,
			      bool verbose, struct mzd_s1_prof *prof)
{
	static const char * const initrd_names[] = {
		"initramfs.cpio.zst",
		"initramfs.cpio.gz",
		"initrd.cpio.gz",
		"initrd.cpio",
	};
	char path[128];
	char cmdline_buf[MZD_MAX_CMDLINE_BYTES + 1];
	loff_t k_len = 0, d_len = 0, i_len = 0;
	u32 z_magic, z_start, z_end, f_magic, jump_us, t0;
	int rc, n;
	size_t idx;
	void (*linux_entry)(u32 r0, u32 r1, u32 r2) =
		(void (*)(u32, u32, u32))MZD_KERNEL_LOAD_ADDR;

	if (prof) {
		prof->k_us = 0;
		prof->d_us = 0;
		prof->i_us = 0;
	}

	n = snprintf(path, sizeof(path), "%s/zImage", dir);
	if (n < 0 || (size_t)n >= sizeof(path))
		return -ENAMETOOLONG;
	t0 = read_gpt1();
	rc = try_load_ext4_file(path, (void *)MZD_KERNEL_LOAD_ADDR,
				MZD_MAX_KERNEL_BYTES, MZD_MAX_KERNEL_BYTES, &k_len);
	if (prof)
		prof->k_us = gpt_delta_to_us(t0, read_gpt1());
	if (rc != 0)
		return rc;

	n = snprintf(path, sizeof(path), "%s/board.dtb", dir);
	if (n < 0 || (size_t)n >= sizeof(path))
		return -ENAMETOOLONG;
	t0 = read_gpt1();
	rc = try_load_ext4_file(path, (void *)MZD_DTB_LOAD_ADDR,
				MZD_MAX_DTB_BYTES, MZD_MAX_DTB_BYTES, &d_len);
	if (prof)
		prof->d_us = gpt_delta_to_us(t0, read_gpt1());
	if (rc != 0)
		return rc;

	if (k_len < 0x30 || d_len < (loff_t)sizeof(struct fdt_header))
		return -EINVAL;

	z_magic = readl(MZD_KERNEL_LOAD_ADDR + 0x24);
	z_start = readl(MZD_KERNEL_LOAD_ADDR + 0x28);
	z_end = readl(MZD_KERNEL_LOAD_ADDR + 0x2C);
	if (z_magic != ARM_ZIMAGE_MAGIC || z_end <= z_start ||
	    (u64)(z_end - z_start) > (u64)k_len)
		return -EINVAL;

	f_magic = readl(MZD_DTB_LOAD_ADDR);
	if (f_magic != FDT_MAGIC_BE ||
	    fdt_totalsize((const void *)MZD_DTB_LOAD_ADDR) > (u32)d_len)
		return -EINVAL;

	/* Optional initramfs: missing (-ENOENT) is OK, but an existing corrupt/oversized
	 * initramfs MUST fail closed rather than booting with initrd_size=0. */
	t0 = read_gpt1();
	for (idx = 0; idx < ARRAY_SIZE(initrd_names); idx++) {
		n = snprintf(path, sizeof(path), "%s/%s", dir, initrd_names[idx]);
		if (n < 0 || (size_t)n >= sizeof(path))
			return -ENAMETOOLONG;
		rc = try_load_ext4_file(path, (void *)MZD_INITRD_LOAD_ADDR,
					MZD_MAX_INITRD_BYTES, MZD_MAX_INITRD_BYTES, &i_len);
		if (rc == 0)
			break;
		if (rc != -ENOENT)
			return rc;
	}
	if (prof)
		prof->i_us = gpt_delta_to_us(t0, read_gpt1());

	/* Optional cmdline file: loaded via aligned staging buffer; fail closed on non-ENOENT */
	cmdline_buf[0] = '\0';
	n = snprintf(path, sizeof(path), "%s/cmdline", dir);
	if (n < 0 || (size_t)n >= sizeof(path))
		return -ENAMETOOLONG;
	rc = try_load_ext4_cmdline(path, cmdline_buf, sizeof(cmdline_buf));
	if (rc != 0 && rc != -ENOENT)
		return rc;

	/* Prevent stale appended DTB inside zImage from overriding patched r2 DTB */
	if ((z_end - z_start) < (u32)MZD_MAX_KERNEL_BYTES - 4U)
		writel(0, MZD_KERNEL_LOAD_ADDR + (z_end - z_start));

	jump_us = pm_delta_to_us(read_pmccntr());
	rc = patch_linux_fdt((void *)MZD_DTB_LOAD_ADDR, MZD_MAX_DTB_BYTES,
			     jump_us, slot_name, attempt, max_attempts,
			     stage1_rc,
			     cmdline_buf[0] ? cmdline_buf : NULL,
			     i_len > 0 ? MZD_INITRD_LOAD_ADDR : 0U,
			     (u32)i_len, prof);
	if (rc != 0)
		return rc;

	ext4fs_close();
	quiesce_usdhc3_for_linux(mmc, desc);
	wdi_ensure_disabled_and_kick();

	if (verbose) {
		unsilence_console();
		printf("[MZD1_JUMP] dir=%s slot=%s k=%lluB dtb=%lluB initrd=%lluB total_us=%u\n",
		       dir, slot_name, (unsigned long long)k_len,
		       (unsigned long long)d_len, (unsigned long long)i_len,
		       pm_delta_to_us(read_pmccntr()));
	}

	uart2_flush_and_quiesce(true);
	cleanup_before_linux();
	linux_entry(0U, 0xFFFFFFFFU, (u32)MZD_DTB_LOAD_ADDR);
	return -EIO;
}

/* Build canonical IBC 1.68.21 ATAGS at 0x10000100 (matching mzd-boot-kexec) */
static void write_ibc_atags(u32 revision, u32 initrd_start, u32 initrd_size,
			    const char *cmdline)
{
	u32 *p = (u32 *)(uintptr_t)MZD_ATAGS_ADDR;
	size_t cmd_len = cmdline ? strlen(cmdline) : 0;

	/* ATAG_CORE (5 words) */
	*p++ = 5U;
	*p++ = MZD_ATAG_CORE;
	*p++ = 0U;
	*p++ = 4096U;
	*p++ = 0U;

	/* ATAG_REVISION (3 words) */
	*p++ = 3U;
	*p++ = MZD_ATAG_REVISION;
	*p++ = revision;

	/* ATAG_MEM (4 words: 1 GiB @ 0x10000000) */
	*p++ = 4U;
	*p++ = MZD_ATAG_MEM;
	*p++ = SZ_1G;
	*p++ = PHYS_SDRAM;

	/* ATAG_RAMDISK (5 words) */
	*p++ = 5U;
	*p++ = MZD_ATAG_RAMDISK;
	*p++ = 0U;
	*p++ = 4096U;
	*p++ = 0U;

	/* ATAG_INITRD2 (4 words) */
	*p++ = 4U;
	*p++ = MZD_ATAG_INITRD2;
	*p++ = initrd_start;
	*p++ = initrd_size;

	/* ATAG_CMDLINE */
	if (cmd_len > 0) {
		size_t padded = (cmd_len + 1U + 3U) & ~3U;

		if (padded <= 1024U) {
			*p++ = (u32)(2U + (padded / 4U));
			*p++ = MZD_ATAG_CMDLINE;
			memset(p, 0, padded);
			memcpy(p, cmdline, cmd_len);
			p += (padded / 4U);
		}
	}

	/* ATAG_NONE */
	*p++ = 0U;
	*p++ = MZD_ATAG_NONE;
}

/* Boot preserved Stock 3.0.35 (or Stock-kernel Stage 2 overlay) from stage2_part:/mzd-boot/factory/ */
static int try_boot_stock_atags(struct mmc *mmc, struct blk_desc *desc,
				u32 ibc_rev, const char *ibc_cmdline,
				bool is_stage2_overlay, u32 stage1_rc,
				bool verbose, struct mzd_s1_prof *prof)
{
	char cmdline_file[MZD_MAX_CMDLINE_BYTES + 1];
	char full_cmdline[1024];
	char prof_buf[224];
	const char *base_cmd;
	loff_t k_len = 0, i_len = 0, ov_len = 0;
	u32 total_initrd = 0, z_magic, z_start, z_end, jump_us, t0;
	int rc, n;
	void (*stock_entry)(u32 r0, u32 r1, u32 r2) =
		(void (*)(u32, u32, u32))MZD_STOCK_ZIMAGE_ADDR;

	if (prof) {
		prof->k_us = 0;
		prof->d_us = 0;
		prof->i_us = 0;
	}

	t0 = read_gpt1();
	rc = try_load_ext4_file("/mzd-boot/factory/stock-zimage",
				(void *)MZD_STOCK_ZIMAGE_ADDR,
				MZD_MAX_STOCK_ZIMAGE_BYTES,
				MZD_MAX_STOCK_ZIMAGE_BYTES, &k_len);
	if (prof)
		prof->k_us = gpt_delta_to_us(t0, read_gpt1());
	if (rc != 0)
		return rc;

	if (k_len < 0x30)
		return -EINVAL;
	z_magic = readl(MZD_STOCK_ZIMAGE_ADDR + 0x24);
	z_start = readl(MZD_STOCK_ZIMAGE_ADDR + 0x28);
	z_end = readl(MZD_STOCK_ZIMAGE_ADDR + 0x2C);
	if (z_magic != ARM_ZIMAGE_MAGIC || z_end <= z_start ||
	    (u64)(z_end - z_start) > (u64)k_len)
		return -EINVAL;

	t0 = read_gpt1();
	rc = try_load_ext4_file("/mzd-boot/factory/stock-initrd",
				(void *)MZD_STOCK_INITRD_ADDR,
				MZD_MAX_STOCK_INITRD_BYTES,
				MZD_MAX_STOCK_INITRD_BYTES, &i_len);
	if (rc == 0)
		total_initrd = (u32)i_len;
	else if (rc != -ENOENT)
		return rc;

	if (is_stage2_overlay) {
		u32 aligned = (total_initrd + 3U) & ~3U;
		u32 avail = (aligned < MZD_MAX_STOCK_INITRD_BYTES)
			? (MZD_MAX_STOCK_INITRD_BYTES - aligned) : 0U;
		u32 ov_max = (avail < MZD_MAX_INITRD_BYTES)
			? avail : MZD_MAX_INITRD_BYTES;

		if (ov_max == 0)
			return -ENOSPC;

		/* Load overlay into disjoint 64 MiB-aligned MZD_INITRD_LOAD_ADDR (0x1C000000)
		 * with full MZD_MAX_INITRD_BYTES DMA buffer capacity so uSDHC3 SDMA
		 * invalidate_dcache_range() never overlaps stock-initrd's trailing L1 line. */
		rc = try_load_ext4_file("/mzd-boot/factory/stage2-overlay.cpio.gz",
					(void *)MZD_INITRD_LOAD_ADDR,
					MZD_MAX_INITRD_BYTES, ov_max, &ov_len);
		if (rc == -ENOENT)
			rc = try_load_ext4_file("/mzd-boot/factory/stage2-overlay.cpio",
						(void *)MZD_INITRD_LOAD_ADDR,
						MZD_MAX_INITRD_BYTES, ov_max, &ov_len);
		if (rc != 0)
			return rc;
		if ((u64)ov_len > (u64)avail)
			return -EFBIG;
		if (aligned > total_initrd)
			memset((void *)(MZD_STOCK_INITRD_ADDR + total_initrd), 0,
			       aligned - total_initrd);
		memcpy((void *)(MZD_STOCK_INITRD_ADDR + aligned),
		       (void *)MZD_INITRD_LOAD_ADDR, (size_t)ov_len);
		total_initrd = aligned + (u32)ov_len;
	}
	if (prof)
		prof->i_us = gpt_delta_to_us(t0, read_gpt1());

	rc = try_load_ext4_cmdline("/mzd-boot/factory/stock-cmdline",
				   cmdline_file, sizeof(cmdline_file));
	if (rc != 0 && rc != -ENOENT)
		return rc;

	if (cmdline_file[0])
		base_cmd = cmdline_file;
	else if (ibc_cmdline && ibc_cmdline[0])
		base_cmd = ibc_cmdline;
	else
		base_cmd = "console=ttymxc1,115200";

	rc = format_s1_prof(prof_buf, sizeof(prof_buf), prof);
	if (rc < 0)
		return rc;

	jump_us = pm_delta_to_us(read_pmccntr());
	/* Stock 3.0.35 factory ATAG_CMDLINE sets usbcore.authorized_default=0; override to 1
	 * for Stage 2 PID-1 overlay (where Stock usbmgr/udev does not run) while leaving plain
	 * Stock Mazda Connect boot cmdline untouched. */
	n = snprintf(full_cmdline, sizeof(full_cmdline),
		     "%s%s mzd_boot.stage1_ver=%s mzd_boot.stage1_abi=%u mzd_boot.stage1_caps=0x%x "
		     "mzd_boot.stage1_us=%u mzd_boot.stage1_rc=%u%s%s",
		     base_cmd,
		     is_stage2_overlay ? " usbcore.authorized_default=1 rdinit=/mzd-boot" : "",
		     MZD_STAGE1_VER_STR, MZD_STAGE1_ABI, MZD_STAGE1_CAPS,
		     jump_us, stage1_rc,
		     prof_buf[0] ? " mzd_boot.s1_prof=" : "", prof_buf);
	if (n < 0 || (size_t)n >= sizeof(full_cmdline))
		return -ENOSPC;

	ext4fs_close();
	write_ibc_atags(ibc_rev,
			total_initrd > 0 ? MZD_STOCK_INITRD_ADDR : 0U,
			total_initrd, full_cmdline);
	quiesce_usdhc3_for_linux(mmc, desc);
	wdi_ensure_disabled_and_kick();

	if (verbose) {
		unsilence_console();
		printf("[MZD1_JUMP] stock_atags overlay=%d k=%lluB initrd=%uB rev=0x%08x total_us=%u\n",
		       is_stage2_overlay ? 1 : 0, (unsigned long long)k_len,
		       total_initrd, ibc_rev, pm_delta_to_us(read_pmccntr()));
	}

	uart2_flush_and_quiesce(true);
	cleanup_before_linux();
	stock_entry(0U, MZD_STOCK_MACH_TYPE, (u32)MZD_ATAGS_ADDR);
	return -EIO;
}

/* Boot Stage 2 (Linux 7 Stage 2 primary -> Stock-kernel overlay fallback -> Stock fallback) */
static int try_boot_stage2(struct mmc *mmc, struct blk_desc *desc,
			   u8 stage2_part, const struct mzb1_block *mzb,
			   u32 ibc_rev, const char *ibc_cmdline,
			   u32 reason_rc, bool verbose,
			   struct mzd_s1_prof *prof)
{
	u32 t0 = read_gpt1();
	int rc = mount_ext4_data_part(desc, stage2_part, mzb);

	if (prof)
		prof->mnt_us = gpt_delta_to_us(t0, read_gpt1());
	if (rc != 0)
		return rc;

	/* 1. Dedicated Linux Stage 2 UI on stage2_part:/mzd-boot/stage2/ */
	rc = try_boot_linux_dir(mmc, desc, "/mzd-boot/stage2", "stage2",
				0, 0, reason_rc, verbose, prof);
	if (rc == 0)
		return 0;

	/* 2. Stock-kernel Stage 2 overlay on stage2_part:/mzd-boot/factory/ */
	rc = try_boot_stock_atags(mmc, desc, ibc_rev, ibc_cmdline,
				  true, reason_rc, verbose, prof);
	if (rc == 0)
		return 0;

	/* 3. Plain preserved Stock 3.0.35 emergency fallback */
	rc = try_boot_stock_atags(mmc, desc, ibc_rev, ibc_cmdline,
				  false, reason_rc, verbose, prof);
	ext4fs_close();
	return rc;
}

static void record_failure_rc_best_effort(struct blk_desc *desc,
					  struct mzb1_runtime *rt, u32 rc_code)
{
	struct mzb1_block upd;

	if (!rt || !rt->valid)
		return;
	upd = rt->active;
	upd.last_stage1_rc = rc_code;
	(void)mzb1_write_sector(desc, rt, &upd);
}

/* ============================================================================
 * U-Boot Board Hooks (i.MX6Q Mazda Gen-1 Stage 1)
 * ============================================================================ */

int dram_init(void)
{
	/* 1 GiB DDR3 @ 0x10000000 is already trained by IBS 1.68.10 */
	gd->ram_size = SZ_1G;
	return 0;
}

void init_clk_usdhc(u32 index)
{
	enable_usdhc_clk(1, index);
}

int board_init(void)
{
	g_pm_board_init = read_pmccntr();
	g_gpt_board_init = read_gpt1();

	gd->bd->bi_boot_params = PHYS_SDRAM + 0x100;
	wdi_ensure_disabled_and_kick();
	return 0;
}

int board_late_init(void)
{
	const struct mzd_entry_telem *telem =
		(const struct mzd_entry_telem *)MZD_STAGE1_TELEM_ADDR;
	struct vip_probe_result vip;
	struct mzb1_runtime mzb;
	struct udevice *mmc_dev = NULL;
	struct mmc *mmc = NULL;
	struct blk_desc *desc = NULL;
	u32 ibc_rev = MZD_STOCK_DEFAULT_REV;
	char ibc_cmdline[MZD_MAX_CMDLINE_BYTES + 1];

	u32 pm_late_start, gpt_late_start;
	u32 gpt_vip_s, gpt_vip_e;
	u32 gpt_mmc_s, gpt_mmc_e;
	u32 gpt_mzb_s, gpt_mzb_e;
	u32 gpt_raw_s = 0, gpt_raw_e = 0;
	u32 gpt_ext4_s = 0, gpt_ext4_e = 0;
	u32 pm_bench_end;

	int mmc_ret = -ENODEV;
	int p3_ret = -ENODEV;
	int ext4_ret = -ENODEV;
	ulong raw_blks_read = 0;
	u32 sdhc_prot = 0, sdhc_sys = 0, sdhc_wml = 0, sdhc_mix = 0, sdhc_vend = 0;
	bool bench_only = false;
	bool have_bench_kernel = false;
	u32 us_uboot_core, us_late_init, us_vip, us_mmc_init, us_mzb1;
	u32 us_raw_read, us_ext4, us_non_io_total, us_grand_total;
	u32 raw_kib_s = 0;
	u32 i;

	pm_late_start = read_pmccntr();
	gpt_late_start = read_gpt1();
	wdi_ensure_disabled_and_kick();

	/* Snapshot incoming IBC ATAGS (revision + cmdline) before anything uses low RAM */
	ibc_cmdline[0] = '\0';
	if (telem->magic == 0x4D5A4431U)
		parse_incoming_ibc_atags(telem->entry_r2, &ibc_rev,
					 ibc_cmdline, sizeof(ibc_cmdline));

	/* Phase 1: Direct ECSPI2 + GPIO42 VIP handshake & Back-key probe */
	gpt_vip_s = read_gpt1();
	vip_early_probe(&vip);
	gpt_vip_e = read_gpt1();

	/* Phase 2: Bring up uSDHC3 eMMC (DDR52 8-bit 3.3V) */
	gpt_mmc_s = read_gpt1();
	if (uclass_get_device_by_seq(UCLASS_MMC, 2, &mmc_dev) != 0)
		uclass_first_device(UCLASS_MMC, &mmc_dev);
	if (mmc_dev) {
		mmc = mmc_get_mmc_dev(mmc_dev);
		if (mmc) {
			mmc_ret = mmc_init(mmc);
			if (mmc_ret == 0)
				desc = mmc_get_blk_desc(mmc);
		}
	}
	gpt_mmc_e = read_gpt1();

	/* Phase 3: Read atomic MZB1 control block from mmcblk0boot1 sectors 1 & 5 */
	gpt_mzb_s = read_gpt1();
	if (mmc && desc && mmc_ret == 0)
		mzb1_read_boot1(desc, &mzb);
	else
		memset(&mzb, 0, sizeof(mzb));
	gpt_mzb_e = read_gpt1();

	/* ====================================================================
	 * Production Boot Path: Valid MZB1 Found -> Execute State Machine
	 * ==================================================================== */
	if (mzb.valid && mmc && desc && mmc_ret == 0) {
		struct mzb1_decision dec;
		struct mzd_s1_prof prof;
		bool verbose = (mzb.active.flags & MZB1_FLAG_VERBOSE_UART) != 0;
		u8 stage2_part = mzb.active.stage2_part_num;
		u8 os_part = mzb.active.os_part_num;
		u8 max_att = mzb.active.max_attempts;
		u32 t0;
		int rc;

		memset(&prof, 0, sizeof(prof));
		prof.core_us = pm_delta_to_us(pm_late_start);
		prof.vip_us = gpt_delta_to_us(gpt_vip_s, gpt_vip_e);
		prof.mmc_us = gpt_delta_to_us(gpt_mmc_s, gpt_mmc_e);
		prof.mzb_r_us = gpt_delta_to_us(gpt_mzb_s, gpt_mzb_e);
		prof.mode = mmc_mode_short_tag(mmc->selected_mode);
		prof.width = mmc->bus_width;
		prof.clk_mhz = mmc->clock / 1000000U;
		prof.sclk_mhz = mxc_get_clock(MXC_ESDHC3_CLK) / 1000000U;
		prof.sd3_mux = read_sd3_upper_mux_nibbles();

		mzb1_plan_boot(&mzb.active, vip.back_seen, &dec);

		if (dec.need_commit) {
			int wrc;

			t0 = read_gpt1();
			wrc = mzb1_write_sector(desc, &mzb, &dec.next_block);
			prof.mzb_w_us = gpt_delta_to_us(t0, read_gpt1());

			if (wrc != 0) {
				unsilence_console();
				printf("[MZD1_WARN] MZB1 commit to boot1 s%u failed rc=%d\n",
				       mzb.next_write_sector, wrc);
			}
		}

		if (dec.kind == MZB1_TARGET_CUSTOM) {
			const char *slot_dir = (dec.slot == MZB1_SLOT_B)
				? "/mzd-boot/slots/b/boot" : "/mzd-boot/slots/a/boot";
			const char *slot_name = (dec.slot == MZB1_SLOT_B) ? "b" : "a";

			t0 = read_gpt1();
			rc = mount_ext4_data_part(desc, os_part, &mzb.active);
			prof.mnt_us = gpt_delta_to_us(t0, read_gpt1());
			if (rc == 0) {
				rc = try_boot_linux_dir(mmc, desc, slot_dir, slot_name,
							dec.attempt, max_att,
							dec.reason_rc, verbose, &prof);
				ext4fs_close();
			}

			/* Custom slot failed to load/verify -> record & fall back to Stage 2 */
			unsilence_console();
			printf("[MZD1_ERR] slot=%s part=p%u load failed rc=%d; entering Stage 2\n",
			       slot_name, os_part, rc);
			record_failure_rc_best_effort(desc, &mzb, MZB1_RC_SLOT_LOAD_ERR);
			(void)try_boot_stage2(mmc, desc, stage2_part, &mzb.active,
					      ibc_rev, ibc_cmdline,
					      MZB1_RC_SLOT_LOAD_ERR, true, &prof);
			record_failure_rc_best_effort(desc, &mzb, MZB1_RC_STAGE2_LOAD_ERR);
		} else if (dec.kind == MZB1_TARGET_STOCK) {
			t0 = read_gpt1();
			rc = mount_ext4_data_part(desc, stage2_part, &mzb.active);
			prof.mnt_us = gpt_delta_to_us(t0, read_gpt1());
			if (rc == 0) {
				rc = try_boot_stock_atags(mmc, desc, ibc_rev, ibc_cmdline,
							  false, dec.reason_rc, verbose,
							  &prof);
				ext4fs_close();
			}
			unsilence_console();
			printf("[MZD1_ERR] Stock boot failed rc=%d; entering Stage 2\n", rc);
			record_failure_rc_best_effort(desc, &mzb, MZB1_RC_STOCK_LOAD_ERR);
			(void)try_boot_stage2(mmc, desc, stage2_part, &mzb.active,
					      ibc_rev, ibc_cmdline,
					      MZB1_RC_STOCK_LOAD_ERR, true, &prof);
		} else {
			/* MZB1_TARGET_STAGE2 (Back held, BootMenu, ABI too old, or 3-strike exhausted) */
			rc = try_boot_stage2(mmc, desc, stage2_part, &mzb.active,
					     ibc_rev, ibc_cmdline, dec.reason_rc, verbose,
					     &prof);
			unsilence_console();
			printf("[MZD1_ERR] Stage 2 boot failed rc=%d\n", rc);
			record_failure_rc_best_effort(desc, &mzb, MZB1_RC_STAGE2_LOAD_ERR);
		}
	}

	/* ====================================================================
	 * Blank/Absent MZB1 Path (ZERO eMMC writes): RAM-Bench & Stage 2 Probe
	 * Only runs when MZB1 is absent; if MZB1 was valid and all boot targets
	 * failed, fall straight through to emergency diagnostics + 'r' prompt.
	 * ==================================================================== */
	if (!mzb.valid) {
		gpt_raw_s = read_gpt1();
		if (mmc && desc && mmc_ret == 0) {
			lbaint_t bench_lba =
				(desc->lba > (MZD_RAW_BENCH_START_LBA + MZD_RAW_BENCH_SECTORS))
				? MZD_RAW_BENCH_START_LBA : 0UL;

			raw_blks_read = blk_dread(desc, bench_lba, MZD_RAW_BENCH_SECTORS,
						  (void *)MZD_KERNEL_LOAD_ADDR);
			sdhc_prot = readl(MZD_USDHC3_PROT_CTRL);
			sdhc_sys = readl(MZD_USDHC3_SYSCTL);
			sdhc_wml = readl(MZD_USDHC3_WTMK_LVL);
			sdhc_mix = readl(MZD_USDHC3_MIX_CTRL);
			sdhc_vend = readl(MZD_USDHC3_VEND_SPEC);
		}
		gpt_raw_e = read_gpt1();

		gpt_ext4_s = read_gpt1();
		if (mmc && desc && mmc_ret == 0) {
			struct disk_partition p3_info;

			p3_ret = part_get_info(desc, 3, &p3_info);
			if (p3_ret == 0) {
				ext4_ret = ext4fs_probe(desc, &p3_info);
				if (ext4_ret == 0) {
					bench_only = ext4fs_exists("/mzd-boot/stage1-bench/bench-only") != 0;
					have_bench_kernel =
						ext4fs_exists("/mzd-boot/stage1-bench/zImage") &&
						ext4fs_exists("/mzd-boot/stage1-bench/board.dtb");

					if (have_bench_kernel && !bench_only && !vip.back_seen) {
						(void)try_boot_linux_dir(mmc, desc,
									 "/mzd-boot/stage1-bench",
									 "bench", 0, 0,
									 MZB1_RC_OK, true, NULL);
					}
					ext4fs_close();
				}
			}
		}
		gpt_ext4_e = read_gpt1();
	}
	pm_bench_end = read_pmccntr();

	/* Calibrate PMCCNTR strictly AFTER all timed phases complete (0.000 ms boot cost) */
	calibrate_pmccntr();
	unsilence_console();

	us_uboot_core = pm_delta_to_us(g_pm_board_init);
	us_late_init = pm_delta_to_us(pm_late_start);
	us_vip = gpt_delta_to_us(gpt_vip_s, gpt_vip_e);
	us_mmc_init = gpt_delta_to_us(gpt_mmc_s, gpt_mmc_e);
	us_mzb1 = gpt_delta_to_us(gpt_mzb_s, gpt_mzb_e);
	us_raw_read = gpt_delta_to_us(gpt_raw_s, gpt_raw_e);
	us_ext4 = gpt_delta_to_us(gpt_ext4_s, gpt_ext4_e);
	us_grand_total = pm_delta_to_us(pm_bench_end);
	us_non_io_total = us_late_init + us_vip + us_mmc_init + us_mzb1;

	if (raw_blks_read > 0 && us_raw_read > 0) {
		u64 bytes = (u64)raw_blks_read * 512ULL;

		raw_kib_s = (u32)((bytes * 976ULL) / (u64)us_raw_read);
	}

	printf("\n============================================================\n");
	printf("[MZD1_BENCH] mzd-boot Stage 1 v%s (abi=%u caps=0x%x)\n",
	       MZD_STAGE1_VER_STR, MZD_STAGE1_ABI, MZD_STAGE1_CAPS);
	printf("============================================================\n");
	if (telem->magic == 0x4D5A4431U) {
		printf("[MZD1_ENTRY] pc=0x%08x r1=0x%08x r2=0x%08x sctlr=0x%08x gpt0=0x%08x gpio3=0x%08x gpio2=0x%08x\n",
		       telem->entry_pc, telem->entry_r1, telem->entry_r2,
		       telem->entry_sctlr, telem->entry_gpt_cnt,
		       telem->entry_gpio3_dr, telem->entry_gpio2_psr);
	} else {
		printf("[MZD1_ENTRY] WARN telem_magic=0x%08x\n", telem->magic);
	}

	printf("[MZD1_CLK] arm=%uMHz usdhc3=%uMHz cspi=%uMHz pm_hz=%u ccgr1=0x%08x ccgr5=0x%08x ccgr6=0x%08x rev=%d\n",
	       mxc_get_clock(MXC_ARM_CLK) / 1000000U,
	       mxc_get_clock(MXC_ESDHC3_CLK) / 1000000U,
	       mxc_get_clock(MXC_CSPI_CLK) / 1000000U,
	       g_pm_hz,
	       readl(MZD_CCM_CCGR1), readl(MZD_CCM_CCGR5), readl(MZD_CCM_CCGR6),
	       reverse_gpio_engaged() ? 1 : 0);

	printf("[MZD1_VIP] pre_con=0x%08x pre_cfg=0x%08x sclk=%ukHz irq0=%d xfers=%u acks=%u valid=%u nacks=%u to=%u back=%d ids=[",
	       vip.pre_conreg, vip.pre_configreg, vip.sclk_hz / 1000U,
	       vip.irq_at_start ? 1 : 0, vip.xfers, vip.rx_acks,
	       vip.rx_valid, vip.rx_nacks, vip.rx_timeouts,
	       vip.back_seen ? 1 : 0);
	for (i = 0; i < vip.seen_count; i++)
		printf("%s0x%04x", i ? "," : "", vip.seen_ids[i]);
	printf("] rx=[");
	for (i = 0; i < vip.rx_sample_count; i++)
		printf("%s0x%08x", i ? "," : "", vip.rx_samples[i]);
	printf("]\n");

	if (mmc && mmc_ret == 0) {
		printf("[MZD1_MMC] ok mode=%s width=%u clk=%uMHz b_max=%u cap_user=%lluMiB cap_boot=%lluKiB prot=0x%08x sys=0x%08x wml=0x%08x mix=0x%08x vend=0x%08x\n",
		       mmc_mode_name(mmc->selected_mode),
		       mmc->bus_width,
		       mmc->clock / 1000000U,
		       mmc->cfg ? mmc->cfg->b_max : 0U,
		       (unsigned long long)(mmc->capacity_user >> 20),
		       (unsigned long long)(mmc->capacity_boot >> 10),
		       sdhc_prot, sdhc_sys, sdhc_wml, sdhc_mix, sdhc_vend);
	} else {
		printf("[MZD1_MMC] FAIL ret=%d dev=%p\n", mmc_ret, mmc_dev);
	}

	printf("[MZD1_BOOT1] s0=0x%08x s1=0x%08x s2=0x%08x s4=0x%08x s5=0x%08x s6=0x%08x mzb1_valid=%d",
	       mzb.boot1_magics[0], mzb.boot1_magics[1], mzb.boot1_magics[2],
	       mzb.boot1_magics[4], mzb.boot1_magics[5], mzb.boot1_magics[6],
	       mzb.valid ? 1 : 0);
	if (mzb.valid) {
		printf(" slot=%c seq=%llu att=%u/%u act=%u os_p=%u s2_p=%u rc=%u",
		       mzb.active.active_slot ? 'B' : 'A',
		       (unsigned long long)mzb.active.seq,
		       mzb.active.boot_attempts, mzb.active.max_attempts,
		       mzb.active.next_action, mzb.active.os_part_num,
		       mzb.active.stage2_part_num, mzb.active.last_stage1_rc);
	}
	printf("\n");

	printf("[MZD1_RAW52] blks=%lu/%lu us=%u speed=%u.%02uMB/s\n",
	       raw_blks_read, MZD_RAW_BENCH_SECTORS, us_raw_read,
	       raw_kib_s / 1024U, ((raw_kib_s % 1024U) * 100U) / 1024U);

	printf("[MZD1_EXT4] p3_ret=%d mount_ret=%d bench_k=%d bench_only=%d\n",
	       p3_ret, ext4_ret, have_bench_kernel ? 1 : 0, bench_only ? 1 : 0);

	printf("[MZD1_TIME_US] uboot_to_board_init=%u uboot_to_late_init=%u gpt_to_board_init=%u gpt_to_late_init=%u vip=%u mmc_init=%u mzb1=%u raw_5_2m=%u ext4=%u non_io_total=%u grand_total=%u\n",
	       us_uboot_core, us_late_init,
	       g_gpt_board_init / 3U, gpt_late_start / 3U,
	       us_vip, us_mmc_init, us_mzb1,
	       us_raw_read, us_ext4, us_non_io_total, us_grand_total);
	printf("[MZD1_GATE] non_io_ms=%u.%03u (target <= 80.000 ms) raw_5_2m_ms=%u.%03u ext4_ms=%u.%03u\n",
	       us_non_io_total / 1000U, us_non_io_total % 1000U,
	       us_raw_read / 1000U, us_raw_read % 1000U,
	       us_ext4 / 1000U, us_ext4 % 1000U);

	/* Clean halt / recovery prompt: quiesce uSDHC3 & service WDI ('r' = WDOG1 warm reset) */
	quiesce_usdhc3_for_linux(mmc_ret == 0 ? mmc : NULL, mmc_ret == 0 ? desc : NULL);
	printf("[MZD1_BENCH_DONE] uSDHC3 quiesced (PART=0 + CMD0 + RSTA). Send 'r' on UART2 to warm-reboot.\n");
	uart2_flush_and_quiesce(false);

	for (;;) {
		u32 t0 = read_gpt1();

		wdi_ensure_disabled_and_kick();
		while ((u32)(read_gpt1() - t0) < 600000U) { /* 200 ms */
			if (readl(MZD_UART2_BASE + MZD_UART_USR2) & MZD_UART_USR2_RDR) {
				u32 ch = readl(MZD_UART2_BASE + MZD_UART_URXD) & 0xFFU;

				if (ch == 'r' || ch == 'R') {
					printf("\n[MZD1_RESET] triggering WDOG1 warm reset...\n");
					uart2_flush_and_quiesce(false);
					writew(0x0004U, MZD_WDOG1_WCR);
					for (;;)
						;
				}
			}
		}
	}
	return 0;
}
