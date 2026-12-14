/* SPDX-License-Identifier: GPL-2.0+ */
/*
 * Configuration header for Mazda Connect Gen-1 CMU (mzd-boot Stage 1, Issue #38)
 */

#ifndef __MAZDA_CMU_STAGE1_H
#define __MAZDA_CMU_STAGE1_H

#include "mx6_common.h"

/* Physical Memory Map (1 GiB DDR3 @ 0x10000000, trained by IBS 1.68.10) */
#define PHYS_SDRAM			MMDC0_ARB_BASE_ADDR
#define CFG_SYS_SDRAM_BASE		PHYS_SDRAM
#define CFG_SYS_INIT_RAM_ADDR		IRAM_BASE_ADDR
#define CFG_SYS_INIT_RAM_SIZE		IRAM_SIZE

/* Internal eMMC on uSDHC3 (0x02198000) */
#define CFG_SYS_FSL_ESDHC_ADDR		USDHC3_BASE_ADDR

/* Fixed DDR3 staging addresses (matching mzd-boot-kexec; disjoint from 0x1800_0000 lvds_fb0 & stack @ 0x4F00_0000) */
#define MZD_ATAGS_ADDR			0x10000100UL
#define MZD_STOCK_ZIMAGE_ADDR		0x10008000UL
#define MZD_STOCK_INITRD_ADDR		0x10800000UL
#define MZD_KERNEL_LOAD_ADDR		0x12000000UL
#define MZD_DTB_LOAD_ADDR		0x1B000000UL
#define MZD_INITRD_LOAD_ADDR		0x1C000000UL
#define MZD_STAGE1_TELEM_ADDR		0x4F001000UL

/* Silent hot path by default; board_late_init un-silences on Back/error/verbose/bench */
#define CFG_EXTRA_ENV_SETTINGS		"silent=1\0"

#endif /* __MAZDA_CMU_STAGE1_H */
