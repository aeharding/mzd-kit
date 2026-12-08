/* SPDX-License-Identifier: GPL-2.0 */
/*
 * Position-independent ARMv7 MMU-off hardware-quiesce + register-fixup shim for
 * Linux 7.3.7 -> Stock Mazda Connect 3.0.35 kexec software undo (Phase 2 Gate 2A, #46).
 *
 * Loaded at physical 0x10003000 by `greenlight-boot kexec-stock` (strictly above ATAGS
 * 0x10000000..0x10000fff and below Stock 3.0.35 head.S L1 page tables 0x10004000..0x10007fff).
 * Entered from mainline Linux 7.3.7 `relocate_new_kernel` on CPU0 with MMU, L1, and PL310 L2
 * disabled and IRQs/FIQs masked.
 *
 * Why hardware quiesce is mandatory here (empirically proven in live Test C):
 *   1. Mainline Linux 7.3.7 `imx-drm`/`ipu-v3` has no `.shutdown()` hook, leaving IPU1 scanning
 *      out LVDS with live pending VSYNC IRQs across `machine_kexec()`. When Stock 3.0.35
 *      `ipu_probe()` registers IRQ 38 (IPU1_SYNC_IRQ) before initializing its driver state,
 *      the pending IRQ fires immediately and NULL-derefs `0x00000210` in `ipu_irq_handler`.
 *   2. Mainline Linux 7.3.7 `arch/arm/mach-imx/gpc.c` masks unused IRQs in `GPC_IMR1..4`
 *      (`0x020dc008..0x020dc014`, incl. APBH DMA / BCH / USB / SDHCI) and re-masks them during
 *      `device_shutdown()`. Stock 3.0.35 enables i.MX6Q WAIT mode expecting IBC's cold-reset
 *      `GPC_IMR1..4 = 0`; masked bits starve WFI wakeups in `ffxblk.ko` / `v4lcapture`.
 *   3. Mainline Linux 7.3.7 leaves `GPIO5_IO20` HIGH (MAX9259 LVDS powered), `UART1` active,
 *      `CSI0_DAT11` (`0x020e0284`) parked at `ALT5` by `greenlightd`'s RX-guard, USB 5V VBUS
 *      HOT (`GPIO3_IO31=1`, `GPIO4_IO15=1`), `PORTSC1.PHCD=1` + `PLL_USB2` powered down during
 *      `ci_hdrc` shutdown, and `USBPHY1/2` + `USBNC` with stale IRQ/IP/burst bits; restoring
 *      exact cold-IBC state lets Stock `lvds_service` bring up MAX9259 + HDCP and Stock
 *      `fsl-ehci.0/.1` cleanly enumerate downstream USB hubs, SD reader, and Ethernet.
 *
 * Sequence (every poll loop strictly bounded; every gated block ungated in CCM before access):
 *   1. Disable external HW watchdog (`GPIO3_IO23 = 1`, matches IBC 0x913708) and drop USB 5V
 *      VBUS (`GPIO3_IO31 = 0`, `GPIO4_IO15 = 0`) so downstream hubs/dongles power-cycle cleanly.
 *   2. Ungate CCM_CCGR1/3/5/6 clocks for USB, uSDHC3 (eMMC), SDMA, IPU1/2, UART1/2 before MMIO.
 *   3. Clear PORTSC1.PHCD (bit 23) on OTG (+0x184) & H1 (+0x384), lock PLL_USB1/2 (0x020c8010/20
 *      = 0x3040 -> LOCK=1), quiesce USB OTG (+0x140) & H1 (+0x340) (RS=0 -> RST=1), restore
 *      USBNC_OTG/UH1_CTRL (+0x800/+0x804 = 0x1280), clear USBPHY1/2 CLKGATE + IP bit 18
 *      (0x020c9098/020ca098), and soft-reset USBPHY1/2 (SFTRST=1) to cold IBC state (0xC0200000).
 *   4. Quiesce SDMA (0x020ec000) channels & assert SDMA soft reset; quiesce & soft-reset uSDHC3
 *      (0x02198000, RSTA bit 24 + IRQ mask/W1C) so Stock cleanly mounts /tmp/mnt/data_persist.
 *   5. Reset IPU1 & IPU2 via SRC_SCR (SW_IPU1_RST | SW_IPU2_RST = 0x1008).
 *   6. If VDDPU (ANATOP_REG_CORE[13:9]) != 0, ungate GPU/VPU clocks and assert SRC_SCR
 *      SW_GPU_RST | SW_VPU_RST | SW_OPEN_VG_RST (0x16) while leaving VDDPU ON (matches Stock!).
 *   7. Restore cold-IBC LVDS serializer state: GPIO5_IO20 (DO_LVDS_PWRDWN) = output LOW,
 *      mask UART1 (0x02020000) IRQ/DMA enables (if UARTEN=1), and restore CSI0_DAT11
 *      (0x020e0284 = ALT3 UART1_RX_DATA, daisy-chain 0x020e0920 = 1).
 *   8. Disable & clear all pending IRQs in GIC Distributor (0x00a01000) & CPU IF (0x00a00100),
 *      and clear GPC_IMR1..4 (0x020dc008..0x020dc014 = 0) to restore cold-IBC WFI wakeups.
 *   9. Emit bounded "[KS]\r\n" breadcrumb on UART2 (0x021e8000, if UARTEN=1), drain TXDC,
 *      mask UART2 IRQ/DMA enables, and W1C sticky USR1/USR2 flags.
 *  10. ICIALLU + BPIALL + DSB + ISB, set r0=0, r1=mach_type, r2=atags_phys, pc=entry_phys.
 *
 * Assemble & verify:
 *   arm-linux-gnueabihf-gcc -march=armv7-a -marm -mfloat-abi=soft -c kexec_stock_shim.S -o shim.o
 *   arm-linux-gnueabihf-objcopy -O binary shim.o shim.bin
 *   (Final 12 bytes of shim.bin are the 3 parameterized words: [mach_type, atags_phys, entry_phys].)
 */
	.syntax unified
	.arm
	.text
	.balign 4
	.global kexec_stock_shim_start
	.global kexec_stock_shim_end

kexec_stock_shim_start:
	/* Ensure IRQs and FIQs are strictly masked */
	cpsid	if

	/* ── 1. Disable external HW WDI (GPIO3_IO23=1) & drop USB 5V VBUS (GPIO3_IO31=0, GPIO4_IO15=0) ── */
	ldr	r4, =0x020a4000		/* GPIO3_DR (+0x00), GPIO3_GDIR (+0x04) */
	ldr	r3, [r4, #0x00]
	orr	r3, r3, #(1 << 23)	/* DO_WDI_DISABLE = 1 (IBC 0x00913708) */
	bic	r3, r3, #(1 << 31)	/* DO_HOST1_PWR = 0 (cold-reset USB H1 hub/eth0/SD) */
	str	r3, [r4, #0x00]
	ldr	r3, [r4, #0x04]
	orr	r3, r3, #(1 << 23)
	orr	r3, r3, #(1 << 31)
	str	r3, [r4, #0x04]
	ldr	r4, =0x020a8000		/* GPIO4_DR (+0x00), GPIO4_GDIR (+0x04) */
	ldr	r3, [r4, #0x00]
	bic	r3, r3, #(1 << 15)	/* DO_OTG_PWR = 0 (cold-reset USB OTG hub) */
	str	r3, [r4, #0x00]
	ldr	r3, [r4, #0x04]
	orr	r3, r3, #(1 << 15)
	str	r3, [r4, #0x04]
	dsb

	/* ── 2. Ungate CCM clocks for IPU1/2, SDMA, UART2, USB before touching their MMIO ── */
	ldr	r4, =0x020c4000		/* CCM base */
	/* CCM_CCGR3 (+0x74): ipu1, ipu1_di0, ipu1_di1, ipu2, ipu2_di0, ipu2_di1 (bits 11:0) */
	ldr	r3, [r4, #0x74]
	ldr	r2, =0x00000fff
	orr	r3, r3, r2
	str	r3, [r4, #0x74]
	/* CCM_CCGR5 (+0x7c): sdma (bits 7:6 = 0xc0) | uart_ipg+uart_serial (bits 27:24 = 0x0f000000) */
	ldr	r3, [r4, #0x7c]
	orr	r3, r3, #0x000000c0
	orr	r3, r3, #0x0f000000
	str	r3, [r4, #0x7c]
	/* CCM_CCGR6 (+0x80): usboh3 (bits 1:0 = 0x03) | usdhc3 (bits 7:6 = 0xc0) */
	ldr	r3, [r4, #0x80]
	orr	r3, r3, #0x000000c3
	str	r3, [r4, #0x80]
	dsb
	isb

	/* ── 3. Unsuspend USB PHYs (PHCD=0, lock PLL_USB1/2), quiesce OTG/H1, reset USBNC & USBPHY1/2 ── */
	ldr	r5, =0x02184000		/* USB base */
	/* Clear PORTSC1.PHCD (bit 23 = 0x00800000) so PHY 480 MHz clock can run for reset & Stock */
	ldr	r3, [r5, #0x184]	/* OTG PORTSC1 */
	bic	r3, r3, #(1 << 23)
	str	r3, [r5, #0x184]
	ldr	r3, [r5, #0x384]	/* H1 PORTSC1 */
	bic	r3, r3, #(1 << 23)
	str	r3, [r5, #0x384]
	dsb
	/* Power ON & lock PLL_USB1 (0x020c8010) & PLL_USB2 (0x020c8020) = 0x00003040 -> 0x80003040 */
	ldr	r6, =0x020c8000		/* ANATOP base */
	movw	r3, #0x3040		/* ENABLE | POWER | EN_USB_CLKS, BYPASS=0 */
	str	r3, [r6, #0x10]		/* PLL_USB1 */
	str	r3, [r6, #0x20]		/* PLL_USB2 */
	dsb
	ldr	r2, =200000
17:	ldr	r3, [r6, #0x10]
	ldr	r1, [r6, #0x20]
	and	r3, r3, r1
	tst	r3, #(1 << 31)		/* Both PLL_USB1 & PLL_USB2 LOCK=1? */
	bne	18f
	subs	r2, r2, #1
	bne	17b
18:
	ldr	r3, [r5, #0x140]
	bic	r3, r3, #1		/* OTG USBCMD.RS = 0 */
	str	r3, [r5, #0x140]
	ldr	r3, [r5, #0x340]
	bic	r3, r3, #1		/* H1 USBCMD.RS = 0 */
	str	r3, [r5, #0x340]
	dsb
	ldr	r2, =50000
1:	subs	r2, r2, #1
	bne	1b
	mov	r3, #2			/* USBCMD.RST = 1 */
	str	r3, [r5, #0x140]
	str	r3, [r5, #0x340]
	dsb
	ldr	r2, =100000
2:	ldr	r3, [r5, #0x140]
	ldr	r1, [r5, #0x340]
	orr	r3, r3, r1
	tst	r3, #2
	beq	3f
	subs	r2, r2, #1
	bne	2b
3:
	/* Restore USBNC_OTG_CTRL (+0x800) & USBNC_UH1_CTRL (+0x804) to exact Stock 0x00001280 */
	movw	r3, #0x1280
	str	r3, [r5, #0x800]
	str	r3, [r5, #0x804]
	/* Clear USBPHY1/2 CLKGATE=0 (+0x38) & stale Linux 7 IP bit 18 (+0x98), then SFTRST=1 (+0x34) */
	ldr	r6, =0x020c9000		/* USBPHY1 base (+0x34 CTRL_SET, +0x38 CTRL_CLR, +0x98 IP_CLR) */
	add	r7, r6, #0x1000		/* USBPHY2 base (0x020ca000) */
	mov	r3, #(1 << 30)		/* BM_USBPHY_CTRL_CLKGATE */
	str	r3, [r6, #0x38]		/* USBPHY1 CLKGATE = 0 so IP_CLR & SFTRST latch */
	str	r3, [r7, #0x38]		/* USBPHY2 CLKGATE = 0 so IP_CLR & SFTRST latch */
	dsb
	mov	r3, #(1 << 18)		/* Clear Linux 7 stale USBPHY_IP bit 18 (0x00040000) */
	str	r3, [r6, #0x98]		/* USBPHY1_IP_CLR = 0x00040000 */
	str	r3, [r7, #0x98]		/* USBPHY2_IP_CLR = 0x00040000 */
	dsb
	mov	r3, #(1 << 31)		/* BM_USBPHY_CTRL_SFTRST */
	str	r3, [r6, #0x34]		/* USBPHY1 SFTRST = 1 */
	str	r3, [r7, #0x34]		/* USBPHY2 SFTRST = 1 */
	dsb

	/* ── 4. Quiesce SDMA (0x020ec000) channels & soft-reset ── */
	ldr	r5, =0x020ec000		/* SDMA base */
	mvn	r3, #0			/* 0xffffffff */
	str	r3, [r5, #0x08]		/* STOP_STAT = 0xffffffff */
	mov	r3, #0
	str	r3, [r5, #0x0c]		/* HSTART = 0 */
	str	r3, [r5, #0x00]		/* MC0PTR = 0 */
	str	r3, [r5, #0x38]		/* EVTOVR = 0 */
	mov	r3, #1
	str	r3, [r5, #0x24]		/* RESET = 1 */
	dsb
	ldr	r2, =100000
4:	ldr	r3, [r5, #0x24]
	tst	r3, #1
	beq	5f
	subs	r2, r2, #1
	bne	4b
5:
	/* ── 4b. Quiesce & soft-reset uSDHC3 (0x02198000, internal eMMC) for Stock data_persist ── */
	ldr	r5, =0x02198000		/* uSDHC3 base (ESDHC_SYSTEM_CONTROL +0x2c, INT +0x30..38) */
	mov	r3, #0
	str	r3, [r5, #0x34]		/* INT_STATUS_EN = 0 */
	str	r3, [r5, #0x38]		/* INT_SIGNAL_EN = 0 */
	mvn	r3, #0
	str	r3, [r5, #0x30]		/* INT_STATUS W1C */
	ldr	r3, [r5, #0x2c]		/* ESDHC_SYSTEM_CONTROL */
	orr	r3, r3, #(1 << 24)	/* RSTA (SDHCI_RESET_ALL) */
	str	r3, [r5, #0x2c]
	dsb
	ldr	r2, =100000
19:	ldr	r3, [r5, #0x2c]
	tst	r3, #(1 << 24)
	beq	20f
	subs	r2, r2, #1
	bne	19b
20:	mov	r3, #0
	str	r3, [r5, #0x34]		/* INT_STATUS_EN = 0 */
	str	r3, [r5, #0x38]		/* INT_SIGNAL_EN = 0 */
	mvn	r3, #0
	str	r3, [r5, #0x30]		/* INT_STATUS W1C */
	dsb

	/* ── 5. Reset IPU1 & IPU2 via SRC_SCR (eliminates Stock ipu_probe IRQ 38 panic!) ── */
	ldr	r5, =0x020d8000		/* SRC_SCR */
	ldr	r6, =0x00001008		/* SW_IPU1_RST (bit 3) | SW_IPU2_RST (bit 12) */
	ldr	r3, [r5, #0x00]
	orr	r3, r3, r6
	str	r3, [r5, #0x00]
	dsb
	ldr	r2, =200000
6:	ldr	r3, [r5, #0x00]
	tst	r3, r6
	beq	7f
	subs	r2, r2, #1
	bne	6b
7:

	/* ── 6. If VDDPU (ANATOP_REG_CORE[13:9]) != 0, reset GPU/VPU/VG (keep VDDPU ON!) ── */
	ldr	r6, =0x020c8140		/* ANATOP_REG_CORE */
	ldr	r3, [r6, #0x00]
	ldr	r2, =0x00003e00		/* REG1_TRG (VDDPU) mask: 0x1f << 9 */
	tst	r3, r2
	beq	9f

	/* Ungate GPU2D/3D (CCGR1 0x0f000000), OpenVG (CCGR3 0xc0000000), VPU (CCGR6 0x0000c000) */
	ldr	r3, [r4, #0x6c]
	orr	r3, r3, #0x0f000000
	str	r3, [r4, #0x6c]
	ldr	r3, [r4, #0x74]
	orr	r3, r3, #0xc0000000
	str	r3, [r4, #0x74]
	ldr	r3, [r4, #0x80]
	orr	r3, r3, #0x0000c000
	str	r3, [r4, #0x80]
	dsb

	/* Assert SW_GPU_RST (bit 1) | SW_VPU_RST (bit 2) | SW_OPEN_VG_RST (bit 4) = 0x16 */
	ldr	r3, [r5, #0x00]
	orr	r3, r3, #0x16
	str	r3, [r5, #0x00]
	dsb
	ldr	r2, =200000
8:	ldr	r3, [r5, #0x00]
	tst	r3, #0x16
	beq	9f
	subs	r2, r2, #1
	bne	8b
9:

	/* ── 7. Restore cold-IBC LVDS state (GPIO5_IO20=0, quiesce UART1 if enabled) ── */
	ldr	r5, =0x020ac000		/* GPIO5_DR (+0x00), GPIO5_GDIR (+0x04) */
	ldr	r3, [r5, #0x00]
	bic	r3, r3, #(1 << 20)	/* DO_LVDS_PWRDWN = 0 (MAX9259 cold reset, matches IBC) */
	str	r3, [r5, #0x00]
	ldr	r3, [r5, #0x04]
	orr	r3, r3, #(1 << 20)
	str	r3, [r5, #0x04]
	ldr	r5, =0x02020000		/* UART1 base (MAX9259 LVDS control UART) */
	ldr	r3, [r5, #0x80]		/* UCR1 */
	tst	r3, #0x0001		/* UARTEN? */
	beq	16f
	mov	r3, #0x0001		/* UCR1: keep UARTEN, clear all IRQ/DMA enables */
	str	r3, [r5, #0x80]
	mov	r3, #0x0000		/* UCR4: clear all IRQ enables */
	str	r3, [r5, #0x8c]
	movw	r3, #0xffff		/* USR1/USR2: W1C sticky flags */
	str	r3, [r5, #0x94]
	str	r3, [r5, #0x98]
16:
	/* Restore CSI0_DAT11 = ALT3 (UART1_RX_DATA) & daisy-chain = 1 (reverses greenlightd RX-guard) */
	ldr	r5, =0x020e0000		/* IOMUXC base */
	mov	r3, #3			/* ALT3 = UART1_RX_DATA */
	str	r3, [r5, #0x284]	/* IOMUXC_SW_MUX_CTL_PAD_CSI0_DAT11 (0x020e0284) */
	mov	r3, #1			/* CSI0_DAT11_ALT3 */
	str	r3, [r5, #0x920]	/* IOMUXC_UART1_UART_RX_DATA_SELECT_INPUT (0x020e0920) */
	dsb

	/* ── 8. Quiesce GIC Distributor (0x00a01000), CPU IF (0x00a00100), & GPC_IMR1..4 ── */
	ldr	r5, =0x00a01000		/* GIC_DIST */
	mov	r3, #0
	str	r3, [r5, #0x000]	/* ICDDCR = 0 */
	ldr	r1, [r5, #0x004]	/* ICDICTR / TYPER */
	and	r1, r1, #0x1f
	add	r1, r1, #1		/* nr_regs = (ITLinesNumber + 1), i.MX6Q = 5 */
	cmp	r1, #8
	movhi	r1, #8
	add	r6, r5, #0x180		/* ICDICER0 */
	add	r7, r5, #0x280		/* ICDICPR0 */
	mvn	r3, #0			/* 0xffffffff */
10:	str	r3, [r6], #4		/* Disable 32 IRQs */
	str	r3, [r7], #4		/* Clear 32 pending IRQs */
	subs	r1, r1, #1
	bne	10b
	ldr	r5, =0x00a00100		/* GIC_CPU */
	mov	r3, #0
	str	r3, [r5, #0x000]	/* ICCICR = 0 */
	/* Unmask GPC_IMR1..4 (0x020dc008..0x020dc014 = 0) so Stock 3.0.35 WFI WAIT mode wakes! */
	ldr	r5, =0x020dc000		/* GPC base */
	mov	r3, #0
	str	r3, [r5, #0x08]		/* GPC_IMR1 = 0 */
	str	r3, [r5, #0x0c]		/* GPC_IMR2 = 0 */
	str	r3, [r5, #0x10]		/* GPC_IMR3 = 0 */
	str	r3, [r5, #0x14]		/* GPC_IMR4 = 0 */
	dsb
	isb

	/* ── 9. Quiesce UART2 (0x021e8000): bounded "[KS]\r\n" breadcrumb + mask IRQs ── */
	ldr	r7, =0x021e8000		/* UART2 base */
	ldr	r3, [r7, #0x80]		/* UCR1 */
	tst	r3, #0x0001		/* UARTEN? */
	beq	14f

	adr	r6, uart_tag
	mov	r1, #6			/* "[KS]\r\n" */
11:	ldr	r2, =100000
12:	ldr	r3, [r7, #0xb4]		/* UTS */
	tst	r3, #0x10		/* TXFULL */
	beq	13f
	subs	r2, r2, #1
	bne	12b
13:	ldrb	r3, [r6], #1
	str	r3, [r7, #0x40]		/* UTXD */
	subs	r1, r1, #1
	bne	11b

	/* Bounded wait for USR2.TXDC (bit 3) */
	ldr	r2, =200000
15:	ldr	r3, [r7, #0x98]		/* USR2 */
	tst	r3, #0x08		/* TXDC */
	bne	14f
	subs	r2, r2, #1
	bne	15b

14:	mov	r3, #0x0001		/* UCR1: keep UARTEN, clear all IRQ/DMA enables */
	str	r3, [r7, #0x80]
	mov	r3, #0x0000		/* UCR4: clear all IRQ enables */
	str	r3, [r7, #0x8c]
	movw	r3, #0xffff		/* USR1/USR2: W1C sticky flags */
	str	r3, [r7, #0x94]
	str	r3, [r7, #0x98]
	dsb

	/* ── 10. Final cache/BP invalidate & legacy ARM ATAGS jump to Stock 3.0.35 ── */
	mov	r0, #0
	mcr	p15, 0, r0, c7, c5, 0	/* ICIALLU */
	mcr	p15, 0, r0, c7, c5, 6	/* BPIALL */
	dsb
	isb
	ldr	r1, lit_mach
	ldr	r2, lit_atags
	ldr	pc, lit_entry

uart_tag:
	.ascii	"[KS]\r\n"
	.balign 4
	.ltorg

	/* Parameterized 3-word tail (MUST remain exact final 12 bytes of shim!) */
	.balign 4
lit_mach:
	.word	0x00000efd
lit_atags:
	.word	0x10000100
lit_entry:
	.word	0x10008000
kexec_stock_shim_end:
