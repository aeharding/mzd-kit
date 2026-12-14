/* SPDX-License-Identifier: GPL-2.0 */
/*
 * Position-independent ARMv7 MMU-off trampoline copied to physical 0x37ff0000.
 *
 * Entered at 0x37ff0000 (identity-mapped via setup_mm_for_reboot(0)) with:
 *   - CPU0 only (CPU1 stopped via offline + smp_send_stop)
 *   - IRQs & FIQs disabled (cpsid if)
 *   - L1 & PL310 L2 caches flushed and disabled
 *   - r0 = payload_src  (0x38000000)
 *   - r1 = payload_dst  (0x38000000 inplace | 0x10008000 IBC_EMU | 0x12000000 legacy)
 *   - r2 = payload_size (bytes, rounded up to 32-byte multiple)
 *   - r3 = flags        (bit 0: INPLACE_BOOT, bit 1: IBC_EMU, bit 2: IBC_COLD_GPIO, bit 3: STOCK_PID1)
 */
	.syntax unified
	.arm
	.section .rodata.tramp, "a"
	.balign 4
	.global oc_kexec_tramp_start
	.global oc_kexec_tramp_end

oc_kexec_tramp_start:
	/* Save arguments in r4, r5, r6, r12 (preserved across UART/copy loops) */
	mov	r4, r0			/* src   = 0x38000000 */
	mov	r5, r1			/* dst   = 0x38000000 / 0x10008000 / 0x12000000 */
	mov	r6, r2			/* size  (bytes) */
	mov	r12, r3			/* flags (GLKX_FLAG_*) */

	/* Disable MMU, D-cache, I-cache, branch prediction (SCTLR.M|C|I|Z = 0) */
	mrc	p15, 0, r0, c1, c0, 0
	bic	r0, r0, #0x0005		/* M (bit 0) + C (bit 2) */
	bic	r0, r0, #0x1800		/* Z (bit 11) + I (bit 12) */
	mcr	p15, 0, r0, c1, c0, 0
	dsb
	isb

	/* Invalidate I-cache + branch predictor + TLBs */
	mov	r0, #0
	mcr	p15, 0, r0, c7, c5, 0	/* ICIALLU */
	mcr	p15, 0, r0, c7, c5, 6	/* BPIALL */
	mcr	p15, 0, r0, c8, c7, 0	/* TLBIALL */
	dsb
	isb

	/* UART2 (0x021e8000) breadcrumb 'B' — proves MMU-OFF trampoline reached! */
	ldr	r7, =0x021e8000
1:	ldr	r3, [r7, #0xb4]		/* UTS */
	tst	r3, #0x10		/* TXFULL */
	bne	1b
	mov	r3, #'B'
	str	r3, [r7, #0x40]		/* UTXD */

	/* Direct Stock 3.0.35 -> Stock 3.0.35 PID-1 handoff (GLKX_FLAG_STOCK_PID1 = bit 3) */
	tst	r12, #0x08
	bne	stock_pid1_jump

	/* Skip MMU-off payload copy (0 ms!) when src == dst (in-place 0x38000000 boot
	 * for Linux 7 kernels with /chosen/greenlight,inplace-zreladdr + cacheable head.S). */
	cmp	r4, r5
	beq	3f

	/* Legacy copy payload from r4 (0x38000000) to r5 (0x12000000), 32 bytes/iter */
	mov	r0, r4
	mov	r1, r5
	add	r2, r4, r6
2:	cmp	r0, r2
	bhs	3f
	ldmia	r0!, {r8, r9, r10, r11}
	stmia	r1!, {r8, r9, r10, r11}
	ldmia	r0!, {r8, r9, r10, r11}
	stmia	r1!, {r8, r9, r10, r11}
	b	2b
3:
	dsb
	isb

	/* Final I-cache / branch predictor invalidate before jumping to zImage */
	mov	r0, #0
	mcr	p15, 0, r0, c7, c5, 0
	mcr	p15, 0, r0, c7, c5, 6
	dsb
	isb

	/* If GLKX_FLAG_IBC_EMU (bit 1) is set, write exact IBC 1.68.21 2-entry ATAGS
	 * to physical 0x10000100 and emit UART2 breadcrumb 'I' before 'C\r\n'. */
	tst	r12, #0x02
	beq	4f

	adr	r0, ibc_emu_atags
	ldr	r1, =0x10000100
	adr	r2, ibc_emu_atags_end
8:	cmp	r0, r2
	bhs	9f
	ldr	r3, [r0], #4
	str	r3, [r1], #4
	b	8b
9:	dsb
	isb

10:	ldr	r3, [r7, #0xb4]
	tst	r3, #0x10
	bne	10b
	mov	r3, #'I'
	str	r3, [r7, #0x40]

	/* UART2 breadcrumb "C\r\n" — proves copy complete, jumping to Linux 7! */
4:	ldr	r3, [r7, #0xb4]
	tst	r3, #0x10
	bne	4b
	mov	r3, #'C'
	str	r3, [r7, #0x40]
5:	ldr	r3, [r7, #0xb4]
	tst	r3, #0x10
	bne	5b
	mov	r3, #'\r'
	str	r3, [r7, #0x40]
6:	ldr	r3, [r7, #0xb4]
	tst	r3, #0x10
	bne	6b
	mov	r3, #'\n'
	str	r3, [r7, #0x40]

	/* Wait for UART2 TX complete (USR2 @ 0x98 bit 3 TXDC == 1), then mask
	 * all stale 3.0.35 UART2 IRQ enables and W1C sticky status flags so
	 * mainline imx_uart_probe() gets a clean IRQ 26 with zero IRQ storm! */
7:	ldr	r3, [r7, #0x98]
	tst	r3, #0x08		/* USR2_TXDC */
	beq	7b
	mov	r3, #0x0001		/* UCR1: keep UARTEN only, clear all IRQ/DMA enables */
	str	r3, [r7, #0x80]
	mov	r3, #0x0000		/* UCR4: clear all IRQ enables */
	str	r3, [r7, #0x8c]
	movw	r3, #0xffff		/* USR1/USR2: W1C all sticky flags */
	str	r3, [r7, #0x94]
	str	r3, [r7, #0x98]

	/* Check GLKX_FLAG_IBC_EMU (bit 1): emulate exact IBC 1.68.21 handoff! */
	tst	r12, #0x02
	bne	ibc_emu_jump

	/* Standard ARM Linux boot protocol for CONFIG_ARM_APPENDED_DTB=y:
	 *   r0 = 0
	 *   r1 = 0xffffffff (DT boot)
	 *   r2 = appended DTB physical address (if valid FDT_MAGIC at r5 + (_end - _start)),
	 *        else 0. Passing r2 = dtb_phys causes CONFIG_ARM_ATAG_DTB_COMPAT=y
	 *        `atags_to_fdt()` to see FDT_MAGIC and return 0 immediately instead of falling
	 *        back to stale Stock IBC ATAGs at 0x10000100 (preserving patched bootargs &
	 *        /chosen/linux,initrd-{start,end} for external-initrd fastboot bundles!).
	 *   pc = 0x38000000 (inplace) or 0x12000000 (legacy)
	 */
	mov	r0, #0
	mvn	r1, #0
	mov	r2, #0
	ldr	r3, [r5, #0x28]		/* zImage _start */
	ldr	r4, [r5, #0x2c]		/* zImage _end */
	cmp	r4, r3
	bls	11f
	sub	r4, r4, r3		/* zimage_len = _end - _start */
	tst	r4, #3
	bne	11f
	cmp	r4, r6			/* zimage_len < pay_aligned */
	bhs	11f
	add	r8, r4, #4
	cmp	r8, r6			/* zimage_len + 4 <= pay_aligned */
	bhi	11f
	add	r4, r5, r4		/* candidate appended DTB physical address */
	ldr	r3, [r4]
	ldr	r8, =0xedfe0dd0		/* FDT_MAGIC (0xd00dfeed big-endian) */
	cmp	r3, r8
	moveq	r2, r4
11:
	bx	r5

ibc_emu_jump:
	/* Emulate IBC 1.68.21 pre-jump cache state (0x00912858/70 inverted tst/bne quirk):
	 * ICIALLU + BPIALL + DSB + ISB, then SCTLR.M=0, SCTLR.C=1 (bit 2), SCTLR.I=1 (bit 12).
	 * Jump to 0x10008000 with r0=0, r1=0x0efd (3837), r2=0x10000100 (ATAGS). */
	mov	r0, #0
	mcr	p15, 0, r0, c7, c5, 0	/* ICIALLU */
	mcr	p15, 0, r0, c7, c5, 6	/* BPIALL */
	dsb
	isb
	mrc	p15, 0, r3, c1, c0, 0
	bic	r3, r3, #0x0001		/* ensure SCTLR.M = 0 */
	orr	r3, r3, #0x1000		/* set SCTLR.I (bit 12) */
	orr	r3, r3, #0x0004		/* set SCTLR.C (bit 2) */
	mcr	p15, 0, r3, c1, c0, 0
	dsb
	isb

	mov	r0, #0
	movw	r1, #0x0efd		/* MACH_TYPE_MX6Q_ARM2 (3837) */
	ldr	r2, =0x10000100		/* IBC ATAGS physical base */
	bx	r5

	.ltorg

	/* Exact IBC 1.68.21 ATAGS emitted for a 2-entry TOOB (type=0 + type=2, no type=1/3). */
	.balign 4
ibc_emu_atags:
	.word	5, 0x54410001, 0, 0x00001000, 0		/* ATAG_CORE */
	.word	3, 0x54410007, 0x00063000		/* ATAG_REVISION (i.MX6Q) */
	.word	4, 0x54410002, 0x40000000, 0x10000000	/* ATAG_MEM (1 GiB @ 0x10000000) */
	.word	5, 0x54410004, 0, 0x00001000, 0		/* ATAG_RAMDISK */
	.word	4, 0x54420005, 0, 0			/* ATAG_INITRD2 (start=0, size=0) */
	.word	10, 0x54410009				/* ATAG_CMDLINE (2 header + 8 str words) */
	.ascii	"1.68.21 ibs=1.68.10 BOOTSEL=1\0\0\0"	/* 32 bytes exact */
	.word	0, 0					/* ATAG_NONE */
ibc_emu_atags_end:

stock_pid1_jump:
	/* Stage 2 (#37): Direct Stock 3.0.35 -> Stock 3.0.35 PID-1 handoff from SP1H Page-0 buffer.
	 * Inputs:
	 *   r4 = PHYS_STAGING (0x38000000) holding [SP1H @ +0x00 | ATAGS @ +0x100 | zImage | initrd]
	 *   r5 = PHYS_IBC_ZIMAGE (0x10008000)
	 * Registers preserved across MMIO quiesce:
	 *   r9  = entry_phys (0x10008000)
	 *   r10 = mach_type  (SP1H[6], 0x0efd)
	 */

	/* 1. Copy pre-built ATAGS from (r4 + 0x100) to 0x10000100 (4-byte words) */
	add	r0, r4, #0x100
	ldr	r1, =0x10000100
	ldr	r2, [r4, #0x14]		/* sp1h[5] = atags_len (4B-aligned) */
	add	r2, r0, r2
sp1_atags_loop:
	cmp	r0, r2
	bhs	sp1_atags_done
	ldr	r3, [r0], #4
	str	r3, [r1], #4
	b	sp1_atags_loop
sp1_atags_done:

	/* 2. Copy Stock 3.0.35 zImage from (r4 + sp1h[1]) to 0x10008000 (32-byte chunks) */
	ldr	r3, [r4, #0x04]		/* sp1h[1] = zimage_off (0x1000) */
	add	r0, r4, r3
	mov	r1, r5			/* 0x10008000 */
	ldr	r2, [r4, #0x08]		/* sp1h[2] = zimage_len (32B-aligned) */
	add	r2, r0, r2
sp1_zimg_loop:
	cmp	r0, r2
	bhs	sp1_zimg_done
	ldmia	r0!, {r8, r9, r10, r11}
	stmia	r1!, {r8, r9, r10, r11}
	ldmia	r0!, {r8, r9, r10, r11}
	stmia	r1!, {r8, r9, r10, r11}
	b	sp1_zimg_loop
sp1_zimg_done:

	/* 3. Copy optional Stock+Stage2 initrd from (r4 + sp1h[3]) to 0x10800000 (32-byte chunks) */
	ldr	r2, [r4, #0x10]		/* sp1h[4] = initrd_len (32B-aligned) */
	cmp	r2, #0
	beq	sp1_initrd_done
	ldr	r3, [r4, #0x0c]		/* sp1h[3] = initrd_off */
	add	r0, r4, r3
	ldr	r1, =0x10800000		/* PHYS_STOCK_INITRD */
	add	r2, r0, r2
sp1_initrd_loop:
	cmp	r0, r2
	bhs	sp1_initrd_done
	ldmia	r0!, {r8, r9, r10, r11}
	stmia	r1!, {r8, r9, r10, r11}
	ldmia	r0!, {r8, r9, r10, r11}
	stmia	r1!, {r8, r9, r10, r11}
	b	sp1_initrd_loop
sp1_initrd_done:
	dsb
	isb

	/* Preserve entry_phys in r9 and mach_type in r10 across MMIO quiesce (which uses r0..r7) */
	mov	r9, r5
	ldr	r10, [r4, #0x18]	/* sp1h[6] = mach_type (0x0efd) */

	/* 4. Disable external HW WDI (GPIO3_IO23=1) & drop USB 5V VBUS (GPIO3_IO31=0, GPIO4_IO15=0) */
	ldr	r4, =0x020a4000		/* GPIO3 */
	ldr	r3, [r4, #0x00]
	orr	r3, r3, #(1 << 23)	/* DO_WDI_DISABLE = 1 */
	bic	r3, r3, #(1 << 31)	/* DO_HOST1_PWR = 0 */
	str	r3, [r4, #0x00]
	ldr	r3, [r4, #0x04]
	orr	r3, r3, #(1 << 23)
	orr	r3, r3, #(1 << 31)
	str	r3, [r4, #0x04]
	ldr	r4, =0x020a8000		/* GPIO4 */
	ldr	r3, [r4, #0x00]
	bic	r3, r3, #(1 << 15)	/* DO_OTG_PWR = 0 */
	str	r3, [r4, #0x00]
	ldr	r3, [r4, #0x04]
	orr	r3, r3, #(1 << 15)
	str	r3, [r4, #0x04]
	dsb

	/* 5. Ungate CCM clocks for APBH-DMA, IPU1/2, SDMA, UART1/2, USB, and uSDHC3 */
	ldr	r4, =0x020c4000		/* CCM base */
	ldr	r3, [r4, #0x68]		/* CCM_CCGR0: apbh_dma (bits 5:4 = 0x30) */
	orr	r3, r3, #0x00000030
	str	r3, [r4, #0x68]
	ldr	r3, [r4, #0x74]		/* CCM_CCGR3: ipu1/2 + di0/1 (bits 11:0) */
	ldr	r2, =0x00000fff
	orr	r3, r3, r2
	str	r3, [r4, #0x74]
	ldr	r3, [r4, #0x7c]		/* CCM_CCGR5: sdma (0xc0) | uart (0x0f000000) */
	orr	r3, r3, #0x000000c0
	orr	r3, r3, #0x0f000000
	str	r3, [r4, #0x7c]
	ldr	r3, [r4, #0x80]		/* CCM_CCGR6: usboh3 (0x03) | usdhc3 (0xc0) */
	orr	r3, r3, #0x000000c3
	str	r3, [r4, #0x80]
	dsb
	isb

	/* 6. Unsuspend USB PHYs (PHCD=0, PLL_USB1/2 lock) & reset USBNC + USBPHY1/2 to cold IBC */
	ldr	r5, =0x02184000		/* USB base */
	ldr	r3, [r5, #0x184]
	bic	r3, r3, #(1 << 23)	/* OTG PORTSC1.PHCD = 0 */
	str	r3, [r5, #0x184]
	ldr	r3, [r5, #0x384]
	bic	r3, r3, #(1 << 23)	/* H1 PORTSC1.PHCD = 0 */
	str	r3, [r5, #0x384]
	dsb
	ldr	r6, =0x020c8000		/* ANATOP */
	movw	r3, #0x3040		/* PLL_USB1/2 ENABLE|POWER|EN_USB_CLKS */
	str	r3, [r6, #0x10]
	str	r3, [r6, #0x20]
	dsb
	ldr	r2, =200000
sp1_pll_wait:
	ldr	r3, [r6, #0x10]
	ldr	r1, [r6, #0x20]
	and	r3, r3, r1
	tst	r3, #(1 << 31)
	bne	sp1_pll_ok
	subs	r2, r2, #1
	bne	sp1_pll_wait
sp1_pll_ok:
	/* Quiesce & reset USB OTG (+0x140) and H1 (+0x340) AFTER PHCD=0 + PLL_USB1/2 lock,
	 * strictly BEFORE USBPHY1/2 SFTRST=1 kills the 480 MHz PHY clock (matches kexec_stock_shim.S). */
	ldr	r3, [r5, #0x140]
	bic	r3, r3, #1		/* OTG USBCMD.RS = 0 */
	str	r3, [r5, #0x140]
	ldr	r3, [r5, #0x340]
	bic	r3, r3, #1		/* H1 USBCMD.RS = 0 */
	str	r3, [r5, #0x340]
	dsb
	ldr	r2, =50000
sp1_usb_stop_wait:
	subs	r2, r2, #1
	bne	sp1_usb_stop_wait
	mov	r3, #2			/* USBCMD.RST = 1 */
	str	r3, [r5, #0x140]
	str	r3, [r5, #0x340]
	dsb
	ldr	r2, =100000
sp1_usb_rst_wait:
	ldr	r3, [r5, #0x140]
	ldr	r1, [r5, #0x340]
	orr	r3, r3, r1
	tst	r3, #2
	beq	sp1_usb_rst_ok
	subs	r2, r2, #1
	bne	sp1_usb_rst_wait
sp1_usb_rst_ok:
	movw	r3, #0x1280
	str	r3, [r5, #0x800]	/* USBNC_OTG_CTRL */
	str	r3, [r5, #0x804]	/* USBNC_UH1_CTRL */
	ldr	r6, =0x020c9000		/* USBPHY1 */
	add	r7, r6, #0x1000		/* USBPHY2 */
	mov	r3, #(1 << 30)		/* CLKGATE CLR */
	str	r3, [r6, #0x38]
	str	r3, [r7, #0x38]
	dsb
	mov	r3, #(1 << 18)		/* IP bit 18 CLR */
	str	r3, [r6, #0x98]
	str	r3, [r7, #0x98]
	dsb
	mov	r3, #(1 << 31)		/* SFTRST SET */
	str	r3, [r6, #0x34]
	str	r3, [r7, #0x34]
	dsb

	/* 7. Quiesce & soft-reset uSDHC3 (0x02198000, internal eMMC) */
	ldr	r5, =0x02198000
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
sp1_usdhc3_wait:
	ldr	r3, [r5, #0x2c]
	tst	r3, #(1 << 24)
	beq	sp1_usdhc3_ok
	subs	r2, r2, #1
	bne	sp1_usdhc3_wait
sp1_usdhc3_ok:
	mov	r3, #0
	str	r3, [r5, #0x34]
	str	r3, [r5, #0x38]
	mvn	r3, #0
	str	r3, [r5, #0x30]
	dsb

	/* 8. Quiesce & soft-reset APBH-DMA (0x00110000, GPMI-NAND DMA engine; zero NAND cmds!) */
	ldr	r5, =0x00110000
	mvn	r3, #0
	str	r3, [r5, #0x18]		/* HW_APBHX_CTRL1_CLR: mask & W1C all channel IRQs */
	mov	r3, #(1 << 31)		/* SFTRST */
	str	r3, [r5, #0x08]		/* HW_APBHX_CTRL0_CLR: clear SFTRST first (STMP protocol) */
	dsb
	ldr	r2, =100000
sp1_apbh_clr_wait:
	ldr	r3, [r5, #0x00]
	tst	r3, #(1 << 31)
	beq	sp1_apbh_clr_ok
	subs	r2, r2, #1
	bne	sp1_apbh_clr_wait
sp1_apbh_clr_ok:
	mov	r3, #(1 << 30)		/* CLKGATE */
	str	r3, [r5, #0x08]		/* HW_APBHX_CTRL0_CLR: ungate APBH clock */
	dsb
	mov	r3, #(1 << 31)		/* SFTRST */
	str	r3, [r5, #0x04]		/* HW_APBHX_CTRL0_SET: assert clean cold reset */
	dsb
	ldr	r2, =100000
sp1_apbh_rst_wait:
	ldr	r3, [r5, #0x00]
	tst	r3, #(1 << 30)		/* Wait for CLKGATE=1 acknowledging reset complete */
	bne	sp1_apbh_rst_ok
	subs	r2, r2, #1
	bne	sp1_apbh_rst_wait
sp1_apbh_rst_ok:

	/* 9. Reset IPU1 & IPU2 via SRC_SCR (eliminates Stock ipu_probe IRQ 38 fault!) */
	ldr	r5, =0x020d8000		/* SRC_SCR */
	ldr	r6, =0x00001008		/* SW_IPU1_RST (bit 3) | SW_IPU2_RST (bit 12) */
	ldr	r3, [r5, #0x00]
	orr	r3, r3, r6
	str	r3, [r5, #0x00]
	dsb
	ldr	r2, =200000
sp1_ipu_wait:
	ldr	r3, [r5, #0x00]
	tst	r3, r6
	beq	sp1_ipu_ok
	subs	r2, r2, #1
	bne	sp1_ipu_wait
sp1_ipu_ok:

	/* 10. Cold-reset LVDS serializer (GPIO5_IO20=0), mask UART1, restore CSI0_DAT11 = ALT3 */
	ldr	r5, =0x020ac000		/* GPIO5 */
	ldr	r3, [r5, #0x00]
	bic	r3, r3, #(1 << 20)	/* DO_LVDS_PWRDWN = 0 */
	str	r3, [r5, #0x00]
	ldr	r3, [r5, #0x04]
	orr	r3, r3, #(1 << 20)
	str	r3, [r5, #0x04]
	ldr	r5, =0x02020000		/* UART1 */
	ldr	r3, [r5, #0x80]
	tst	r3, #0x0001
	beq	sp1_uart1_ok
	mov	r3, #0x0001
	str	r3, [r5, #0x80]
	mov	r3, #0x0000
	str	r3, [r5, #0x8c]
	movw	r3, #0xffff
	str	r3, [r5, #0x94]
	str	r3, [r5, #0x98]
sp1_uart1_ok:
	ldr	r5, =0x020e0000		/* IOMUXC */
	mov	r3, #3
	str	r3, [r5, #0x284]	/* CSI0_DAT11 = ALT3 (UART1_RX_DATA) */
	mov	r3, #1
	str	r3, [r5, #0x920]	/* UART1_RX_DATA daisy-chain */
	dsb

	/* 11. Quiesce GIC Distributor (0x00a01000), CPU IF (0x00a00100), & GPC_IMR1..4 = 0 */
	ldr	r5, =0x00a01000
	mov	r3, #0
	str	r3, [r5, #0x000]	/* ICDDCR = 0 */
	ldr	r1, [r5, #0x004]	/* ICDICTR */
	and	r1, r1, #0x1f
	add	r1, r1, #1
	cmp	r1, #8
	movhi	r1, #8
	add	r6, r5, #0x180		/* ICDICER0 */
	add	r7, r5, #0x280		/* ICDICPR0 */
	mvn	r3, #0
sp1_gic_loop:
	str	r3, [r6], #4
	str	r3, [r7], #4
	subs	r1, r1, #1
	bne	sp1_gic_loop
	ldr	r5, =0x00a00100		/* GIC_CPU */
	mov	r3, #0
	str	r3, [r5, #0x000]	/* ICCICR = 0 */
	ldr	r5, =0x020dc000		/* GPC */
	mov	r3, #0
	str	r3, [r5, #0x08]		/* GPC_IMR1 = 0 */
	str	r3, [r5, #0x0c]		/* GPC_IMR2 = 0 */
	str	r3, [r5, #0x10]		/* GPC_IMR3 = 0 */
	str	r3, [r5, #0x14]		/* GPC_IMR4 = 0 */
	dsb
	isb

	/* 12. Bounded UART2 breadcrumb "[SP1]\r\n" + TXDC drain + IRQ mask */
	ldr	r7, =0x021e8000		/* UART2 */
	ldr	r3, [r7, #0x80]
	tst	r3, #0x0001
	beq	sp1_uart2_mask
	adr	r6, sp1_uart_tag
	mov	r1, #7
sp1_uart2_loop:
	ldr	r2, =100000
sp1_uart2_txwait:
	ldr	r3, [r7, #0xb4]
	tst	r3, #0x10
	beq	sp1_uart2_put
	subs	r2, r2, #1
	bne	sp1_uart2_txwait
sp1_uart2_put:
	ldrb	r3, [r6], #1
	str	r3, [r7, #0x40]
	subs	r1, r1, #1
	bne	sp1_uart2_loop
	ldr	r2, =200000
sp1_uart2_drain:
	ldr	r3, [r7, #0x98]
	tst	r3, #0x08
	bne	sp1_uart2_mask
	subs	r2, r2, #1
	bne	sp1_uart2_drain
sp1_uart2_mask:
	mov	r3, #0x0001
	str	r3, [r7, #0x80]
	mov	r3, #0x0000
	str	r3, [r7, #0x8c]
	movw	r3, #0xffff
	str	r3, [r7, #0x94]
	str	r3, [r7, #0x98]
	dsb

	/* 13. Final cache/BP invalidate & legacy ARM ATAGS jump to Stock 3.0.35 PID-1! */
	mov	r0, #0
	mcr	p15, 0, r0, c7, c5, 0	/* ICIALLU */
	mcr	p15, 0, r0, c7, c5, 6	/* BPIALL */
	dsb
	isb
	mov	r1, r10			/* mach_type (0x0efd) */
	ldr	r2, =0x10000100		/* ATAGS physical base */
	bx	r9			/* 0x10008000 (Stock 3.0.35 zImage) */

sp1_uart_tag:
	.ascii	"[SP1]\r\n"
	.balign 4
	.ltorg
oc_kexec_tramp_end:

	.section .note.GNU-stack,"",%progbits
