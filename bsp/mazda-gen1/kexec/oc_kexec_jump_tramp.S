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
 *   - r3 = flags        (bit 0: INPLACE_BOOT, bit 1: IBC_EMU, bit 2: IBC_COLD_GPIO)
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
oc_kexec_tramp_end:

	.section .note.GNU-stack,"",%progbits
