/* SPDX-License-Identifier: GPL-2.0+ */
/*
 * 512-byte ARM32 zImage + MZD1 + Position-Independent Early Entry Preamble
 * for Mazda Connect Gen-1 Stage 1 U-Boot (mzd-stage1.bin, Issue #38).
 *
 * Layout:
 *   0x000..0x01F : 8x ARM NOP sled (ARM32 zImage convention)
 *   0x020..0x023 : b stub_entry (jumps to 0x080)
 *   0x024..0x027 : 0x016f2818 LE (ARM32 zImage magic)
 *   0x028..0x02B : 0x00000000 (_start)
 *   0x02C..0x02F : total_image_len (_end, patched by pack_stage1.py)
 *   0x030..0x03F : reserved zeros
 *   0x040..0x07F : 64-byte MZD1 version/ABI/CRC32 header (filled by pack_stage1.py)
 *   0x080..0x1FF : PIC ARMv7 early stub:
 *                    - cpsid if
 *                    - sanitize IBC 1.68.21 SCTLR.M=0/C=1/I=1 quirk + ICIALLU/BPIALL/TLBIALL
 *                    - start Cortex-A9 PMCCNTR (div-64) at ~insn #15
 *                    - snapshot entry telemetry (pc, r1, r2, sctlr, gpt1, gpio3, gpio2) -> 0x4F001000
 *                    - keep DO_WDI_DISABLE (GPIO3_IO23) asserted HIGH
 *                    - emit "[MZD1]\r\n" on UART2 (0x021E8000)
 *                    - branch PC-relatively to +0x200 (U-Boot _start)
 *   0x200..      : u-boot.bin (u-boot-nodtb.bin || u-boot.dtb)
 */
	.syntax unified
	.arm
	.section .text.head, "ax"

	.global _header_start
_header_start:
	/* 0x000..0x01F: 8x ARM NOP (0xe1a00000) */
	.rept 8
	mov	r0, r0
	.endr

	/* 0x020: Branch over header metadata to PIC early stub */
	b	stub_entry
	/* 0x024: ARM32 Linux zImage magic */
	.word	0x016f2818
	/* 0x028: _start */
	.word	0x00000000
	/* 0x02C: _end (patched by pack_stage1.py to total aligned length) */
	.word	0x00000000

	/* 0x030..0x07F: Reserved (0x30..0x3F) + 64B MZD1 header placeholder (0x40..0x7F) */
	.org	0x080

stub_entry:
	cpsid	if

	/* Save entry registers and compute runtime image base (PIC) */
	mov	r4, r1			/* mach_id (0x0efd IBC / 0xffffffff kexec) */
	mov	r5, r2			/* ATAGS (0x10000100) or DTB */
	adr	r6, _header_start	/* runtime physical base of byte 0 */

	/* Snapshot SCTLR BEFORE sanitizing IBC 1.68.21 M=0/C=1/I=1 quirk */
	mrc	p15, 0, r7, c1, c0, 0
	bic	r0, r7, #0x0005		/* clear M (bit 0) + C (bit 2) */
	bic	r0, r0, #0x1800		/* clear Z (bit 11) + I (bit 12) */
	mcr	p15, 0, r0, c1, c0, 0
	dsb
	isb

	/* Invalidate I-cache, branch predictor, and TLBs */
	mov	r0, #0
	mcr	p15, 0, r0, c7, c5, 0	/* ICIALLU */
	mcr	p15, 0, r0, c7, c5, 6	/* BPIALL */
	mcr	p15, 0, r0, c8, c7, 0	/* TLBIALL */
	dsb
	isb

	/* Start Cortex-A9 PMCCNTR (divide-by-64, reset to 0, enable) */
	mov	r0, #0x0d		/* PMCR: E=1 | C=1 | D=1 (div-64) */
	mcr	p15, 0, r0, c9, c12, 0
	mov	r0, #0x80000000		/* PMCNTENSET: enable cycle counter */
	mcr	p15, 0, r0, c9, c12, 1
	isb

	/* Record entry telemetry snapshot at 0x4F001000 (4 KiB ABOVE downward init stack @ 0x4F000000) */
	ldr	r8, =0x4F001000
	ldr	r0, =0x4D5A4431		/* "MZD1" */
	str	r0, [r8, #0]
	str	r6, [r8, #4]		/* entry_pc */
	str	r4, [r8, #8]		/* entry_r1 */
	str	r5, [r8, #12]		/* entry_r2 */
	str	r7, [r8, #16]		/* entry_sctlr */
	ldr	r9, =0x02098024		/* GPT1_CNT */
	ldr	r0, [r9]
	str	r0, [r8, #20]		/* entry_gpt_cnt */
	ldr	r9, =0x020A4000		/* GPIO3_DR */
	ldr	r10, [r9, #0]
	str	r10, [r8, #24]		/* entry_gpio3_dr */
	ldr	r11, =0x020A0008	/* GPIO2_PSR */
	ldr	r0, [r11]
	str	r0, [r8, #28]		/* entry_gpio2_psr */

	/* Enforce DO_WDI_DISABLE = 1 (GPIO3_IO23) & GDIR for IO23/IO20 */
	orr	r10, r10, #0x00800000
	str	r10, [r9, #0]
	ldr	r0, [r9, #4]
	orr	r0, r0, #0x00900000
	str	r0, [r9, #4]

	/* Emit "[MZD1]\r\n" breadcrumb directly to UART2 (0x021E8000) ONLY if UARTEN=1,
	 * with a finite TXFULL poll ceiling so a stalled/disabled UART can never hang boot. */
	ldr	r9, =0x021E8000
	ldr	r11, [r9, #0x80]	/* UCR1 */
	tst	r11, #0x01		/* UARTEN */
	beq	3f
	adr	r10, stub_banner
1:	ldrb	r0, [r10], #1
	cmp	r0, #0
	beq	3f
	mov	r12, #0x10000		/* bounded TXFULL wait */
2:	ldr	r11, [r9, #0xB4]	/* UTS */
	tst	r11, #0x10		/* TXFULL */
	beq	4f
	subs	r12, r12, #1
	bne	2b
	b	3f
4:	str	r0, [r9, #0x40]		/* UTXD */
	b	1b
3:
	/* Restore canonical ARM boot registers and jump PC-relatively to U-Boot _start (+0x200) */
	mov	r0, #0
	mov	r1, r4
	mov	r2, r5
	dsb
	isb
	b	_uboot_entry

stub_banner:
	.asciz	"[MZD1]\r\n"
	.balign	4
	.ltorg

	/* Exact 512-byte preamble boundary (assembler fails loudly if stub overflows!) */
	.org	0x200
_uboot_entry:
