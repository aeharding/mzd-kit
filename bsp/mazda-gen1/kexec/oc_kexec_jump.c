/* SPDX-License-Identifier: GPL-2.0 */
/*
 * Tiny (~6 KiB) ARMv7 Linux 3.0.35 RAM soft-kexec jump module for Mazda Gen-1 CMU (#18, #45).
 *
 * Uses the v2 fast cached staging protocol via the 0x37ff1000 "GLK2" (0x474c4b32) header
 * (ZERO flash writes): copies verified zImage || dtb directly from caller userspace RAM into
 * physical 0x38000000 mapped MT_DEVICE_CACHED (mtype=2, verified WB C|B in Stock 3.0.35
 * mem_types[2]) via 32 KiB L1-hot __copy_from_user + fused 4x-unrolled FNV-1a verification
 * (~70-100 ms for 24 MiB), flushed cleanly to DDR3 via v7_flush_kern_cache_all + l2x0_flush_all.
 * Supports GLKX_FLAG_INPLACE_BOOT (bit 0) for 0 ms trampoline copy at 0x38000000.
 *
 * Target carrier: Stock Mazda Connect Gen-1 (70.00.367A / 74.00.324A, Linux 3.0.35, i.MX6Q rev 1.2,
 * VMSPLIT_2G, CONFIG_MODVERSIONS=n).
 */
#include <stdint.h>
#include <stddef.h>

extern const uint8_t oc_kexec_tramp_start[];
extern const uint8_t oc_kexec_tramp_end[];

typedef int (*printk_fn)(const char *fmt, ...);
typedef void *(*arm_ioremap_fn)(unsigned long phys_addr, size_t size, unsigned int mtype);
typedef void (*iounmap_fn)(volatile void *addr);
typedef unsigned long (*copy_from_user_fn)(void *to, const void *from, unsigned long n);
typedef void (*void_fn)(void);
typedef void (*setup_mm_fn)(char mode);

#define KSYM_PRINTK_V74             ((printk_fn)0x80350534u)
#define KSYM_PRINTK_V70             ((printk_fn)0x8035020cu)
#define KSYM_PRINTK_KSYMTAB_ENTRY   0x80420ca4u
#define KSYM_PRINTK_KSYMTAB_NAME    0x804273a5u
#define KSYM_ARM_IOREMAP            ((arm_ioremap_fn)0x8004f3e4u)
#define KSYM_IOUNMAP                ((iounmap_fn)0x8004f174u)
#define KSYM_COPY_FROM_USER         ((copy_from_user_fn)0x801adf10u)
#define KSYM_SMP_SEND_STOP          ((void_fn)0x8004c3a4u)
#define KSYM_SETUP_MM_FOR_REBOOT    ((setup_mm_fn)0x8004f0d8u)
#define KSYM_V7_FLUSH_KERN_CACHE    ((void_fn)0x800509ccu)
#define KSYM_L2X0_FLUSH_ALL         ((void_fn)0x80051374u)
#define KSYM_L2X0_DISABLE           ((void_fn)0x80051324u)

#define PHYS_TRAMP       0x37ff0000u
#define PHYS_STAGING     0x38000000u
#define PHYS_ZIMAGE      0x12000000u
#define PHYS_IBC_ZIMAGE  0x10008000u
#define PHYS_UART2       0x021e8000u
#define PHYS_SRC         0x020d8000u
#define PHYS_GPC         0x020dc000u
#define PHYS_CCM         0x020c4000u
#define PHYS_ANATOP      0x020c8000u
#define PHYS_WDOG1       0x020bc000u
#define PHYS_SDMA        0x020ec000u
#define PHYS_USB         0x02184000u
#define PHYS_GPIO1       0x0209c000u
#define PHYS_GPIO3       0x020a4000u
#define PHYS_GPIO4       0x020a8000u
#define PHYS_GPIO5       0x020ac000u

/* Stock 74.00.324A mem_types[] verified directly from live ffx00 kernel binary:
 *   [0] MT_DEVICE        : prot_pte=0x0653 prot_sect=0x10402 dom=2 (Device/uncached)
 *   [2] MT_DEVICE_CACHED : prot_pte=0x026f prot_sect=0x0040e dom=2 (Write-Back C|B=0x0c) */
#define MT_DEVICE        0u
#define MT_DEVICE_CACHED 2u

#define GLK2_MAGIC              0x474c4b32u /* "GLK2" (cached __copy_from_user) */
#define GLK2_HDR_XOR_MASK       0xa5a55a5au
#define GLKX_FLAG_INPLACE_BOOT  0x00000001u /* Jump directly to 0x38000000 (0 ms copy) */
#define GLKX_FLAG_IBC_EMU       0x00000002u /* Gate 2A: emulate IBC 1.68.21 @ 0x10008000 + ATAGS + SCTLR */
#define GLKX_FLAG_IBC_COLD_GPIO 0x00000004u /* Gate 2A: also reset Stock-vs-IBC diff GPIOs (requires IBC_EMU) */
#define GLKX_FLAG_STOCK_PID1    0x00000008u /* Stage 2 (#37): direct Stock 3.0.35 -> Stock 3.0.35 PID-1 jump */
#define GLKX_FLAGS_ALLOWED \
    (GLKX_FLAG_INPLACE_BOOT | GLKX_FLAG_IBC_EMU | GLKX_FLAG_IBC_COLD_GPIO | GLKX_FLAG_STOCK_PID1)
#define ZIMAGE_MAGIC            0x016f2818u
#define SP1H_MAGIC              0x53503148u /* "SP1H" Stock PID-1 Page-0 handoff descriptor */
#define SP1H_HDR_XOR_MASK       0x5a5aa5a5u
#define SP1H_ATAGS_OFF          0x0100u
#define SP1H_MAX_ATAGS_BYTES    0x0f00u
#define SP1H_ZIMAGE_OFF         0x1000u
#define ATAG_CORE_MAGIC         0x54410001u
#define MAX_PAYLOAD             (64u * 1024u * 1024u)
#define MAX_IBC_EMU_PAYLOAD     (32u * 1024u * 1024u) /* 0x10008000 + 32 MiB << 0x37ff0000 */
#define MAX_STOCK_PID1_PAYLOAD  (40u * 1024u * 1024u) /* 4 KiB SP1H/ATAGS + <=8 MiB zImage + <=32 MiB initrd */
#define MAX_STOCK_ZIMAGE_BYTES  (0x10800000u - 0x10008000u)
#define MAX_STOCK_INITRD_BYTES  (32u * 1024u * 1024u)
#define USER_VADDR_LIMIT        0x7f000000u /* VMSPLIT_2G strict userspace ceiling */
#define L1_CHUNK_BYTES          (32u * 1024u) /* Fits inside Cortex-A9 32 KiB L1 D-cache */

static void uart2_putc_mapped(volatile uint32_t *uart, char c) {
    for (unsigned i = 0; i < 100000u; ++i) {
        if ((uart[0xb4 / 4] & 0x10u) == 0u) break;
    }
    uart[0x40 / 4] = (uint32_t)(uint8_t)c;
}

static uint32_t rd_le32(const uint8_t *p) {
    return (uint32_t)p[0] | ((uint32_t)p[1] << 8) | ((uint32_t)p[2] << 16) | ((uint32_t)p[3] << 24);
}

static inline uint32_t current_cpu_id(void) {
    uint32_t mpidr = 0u;
    __asm__ volatile("mrc p15, 0, %0, c0, c0, 5" : "=r"(mpidr));
    return mpidr & 0x3u;
}

static printk_fn resolve_printk(void) {
    /* oc_kexec_jump.ko is linked freestanding with zero UND relocations.
     * Both Stock 70.00.367A EU (printk @ 0x8035020c) and 74.00.324A (printk @ 0x80350534)
     * share identical addresses for the other 8 KSYM_* symbols and mem_types[], and export
     * printk at __ksymtab entry 0x80420ca4 with name string "printk\0" @ 0x804273a5.
     * Validate the entry and only accept statically verified printk addresses; fall back
     * to 74.00.324A's printk if unmatched to preserve existing 74.00.324A NA behavior. */
    const uint32_t *ksym = (const uint32_t *)(uintptr_t)KSYM_PRINTK_KSYMTAB_ENTRY;
    if (ksym[1] == KSYM_PRINTK_KSYMTAB_NAME) {
        const char *name = (const char *)(uintptr_t)ksym[1];
        if (name[0] == 'p' && name[1] == 'r' && name[2] == 'i' &&
            name[3] == 'n' && name[4] == 't' && name[5] == 'k' && name[6] == '\0') {
            uint32_t fn = ksym[0];
            if (fn == (uint32_t)(uintptr_t)KSYM_PRINTK_V70) {
                return KSYM_PRINTK_V70;
            }
            if (fn == (uint32_t)(uintptr_t)KSYM_PRINTK_V74) {
                return KSYM_PRINTK_V74;
            }
        }
    }
    return KSYM_PRINTK_V74;
}

int init_module(void) {
    const printk_fn kprintk = resolve_printk();
    size_t tramp_sz = (size_t)(oc_kexec_tramp_end - oc_kexec_tramp_start);
    if (tramp_sz == 0 || tramp_sz > 4096u || (tramp_sz & 3u) != 0u) {
        kprintk("oc_kexec_jump: invalid tramp_sz=%u\n", (unsigned)tramp_sz);
        return -22;
    }

    /* Map 0x37ff0000..0x37ffffff (trampoline + 0x37ff1000 handoff header) */
    volatile uint32_t *tramp_page = (volatile uint32_t *)KSYM_ARM_IOREMAP(PHYS_TRAMP, 0x10000u, MT_DEVICE);
    if (!tramp_page) {
        kprintk("oc_kexec_jump: ioremap(tramp) failed\n");
        return -12;
    }
    volatile uint32_t *hdr = tramp_page + (0x1000u / 4u);

    /* Refuse execution on any secondary core: KSYM_SMP_SEND_STOP() would halt CPU 0 and
     * clearing SRC_SCR.CORE1_ENABLE (bit 22) would immediately hardware-reset ourselves! */
    uint32_t cpu_id = current_cpu_id();
    if (cpu_id != 0u) {
        kprintk("oc_kexec_jump: refusing kexec on non-CPU0 (cpu=%u); pin to CPU0 first\n",
                cpu_id);
        hdr[0] = 0u;
        __asm__ volatile("dsb" ::: "memory");
        KSYM_IOUNMAP(tramp_page);
        return -22;
    }

    uint32_t magic = hdr[0];
    __asm__ volatile("dsb" ::: "memory");
    uint32_t pay_sz = hdr[1];
    uint32_t expect_hash = hdr[2];
    uint32_t zmagic_hdr = hdr[3];
    uint32_t user_vaddr = hdr[4];
    uint32_t flags = hdr[5];
    uint32_t caller_pid = hdr[6];
    uint32_t hdr_check = hdr[7];
    __asm__ volatile("dsb" ::: "memory");

    if (magic != GLK2_MAGIC || zmagic_hdr != ZIMAGE_MAGIC ||
        pay_sz < 4096u || pay_sz > MAX_PAYLOAD) {
        kprintk("oc_kexec_jump: bad hdr magic=0x%08x sz=%u zm=0x%08x\n", magic, pay_sz, zmagic_hdr);
        hdr[0] = 0u;
        __asm__ volatile("dsb" ::: "memory");
        KSYM_IOUNMAP(tramp_page);
        return -22;
    }
    uint32_t pay_aligned = (pay_sz + 31u) & ~31u;
    uint32_t hash = 2166136261u;

    uint32_t expect_check =
        magic ^ pay_sz ^ expect_hash ^ zmagic_hdr ^ user_vaddr ^ flags ^ caller_pid ^
        GLK2_HDR_XOR_MASK;
    int want_stock_pid1 = (flags & GLKX_FLAG_STOCK_PID1) != 0u;
    int bad_flags = ((flags & ~GLKX_FLAGS_ALLOWED) != 0u) ||
                    (((flags & GLKX_FLAG_INPLACE_BOOT) != 0u) && ((flags & GLKX_FLAG_IBC_EMU) != 0u)) ||
                    (((flags & GLKX_FLAG_IBC_COLD_GPIO) != 0u) && ((flags & GLKX_FLAG_IBC_EMU) == 0u)) ||
                    (want_stock_pid1 && (flags != GLKX_FLAG_STOCK_PID1));
    int bad_ibc_size = ((flags & GLKX_FLAG_IBC_EMU) != 0u) && (pay_aligned > MAX_IBC_EMU_PAYLOAD);
    int bad_sp1_size = want_stock_pid1 &&
                       (pay_aligned < (SP1H_ZIMAGE_OFF + 48u) || pay_aligned > MAX_STOCK_PID1_PAYLOAD);
    if (hdr_check != expect_check || bad_flags || bad_ibc_size || bad_sp1_size ||
        user_vaddr == 0u || (user_vaddr & 3u) != 0u || user_vaddr >= USER_VADDR_LIMIT ||
        pay_aligned > (USER_VADDR_LIMIT - user_vaddr)) {
        kprintk(
            "oc_kexec_jump: bad GLK2 hdr vaddr=0x%08x flags=0x%08x pay=%u chk=0x%08x exp=0x%08x\n",
            user_vaddr, flags, pay_aligned, hdr_check, expect_check);
        hdr[0] = 0u;
        __asm__ volatile("dsb" ::: "memory");
        KSYM_IOUNMAP(tramp_page);
        return -22;
    }

    /* Map physical 0x38000000 as WB-cached (MT_DEVICE_CACHED=2, verified mem_types[2]
     * prot_pte=0x26f / prot_sect=0x40e) and stream 32 KiB L1-hot chunks directly from
     * caller userspace RAM via Stock 3.0.35 __copy_from_user + fused FNV-1a! */
    uint8_t *stage_cached =
        (uint8_t *)KSYM_ARM_IOREMAP(PHYS_STAGING, pay_aligned, MT_DEVICE_CACHED);
    if (!stage_cached) {
        kprintk("oc_kexec_jump: ioremap_cached(staging, %u) failed\n", pay_aligned);
        hdr[0] = 0u;
        __asm__ volatile("dsb" ::: "memory");
        KSYM_IOUNMAP(tramp_page);
        return -12;
    }

    uint32_t off = 0u;
    while (off < pay_aligned) {
        uint32_t rem = pay_aligned - off;
        uint32_t chunk = (rem > L1_CHUNK_BYTES) ? L1_CHUNK_BYTES : rem;
        unsigned long uncopied = KSYM_COPY_FROM_USER(
            stage_cached + off,
            (const void *)(uintptr_t)(user_vaddr + off),
            (unsigned long)chunk);
        if (uncopied != 0ul) {
            kprintk("oc_kexec_jump: copy_from_user fault off=%u rem=%lu\n", off, uncopied);
            hdr[0] = 0u;
            __asm__ volatile("dsb" ::: "memory");
            KSYM_IOUNMAP(stage_cached);
            KSYM_IOUNMAP(tramp_page);
            return -14;
        }
        const uint32_t *w = (const uint32_t *)(const void *)(stage_cached + off);
        uint32_t nwords = chunk / 4u;
        uint32_t i = 0u;
        for (; i + 4u <= nwords; i += 4u) {
            hash ^= w[i];
            hash *= 16777619u;
            hash ^= w[i + 1u];
            hash *= 16777619u;
            hash ^= w[i + 2u];
            hash *= 16777619u;
            hash ^= w[i + 3u];
            hash *= 16777619u;
        }
        for (; i < nwords; ++i) {
            hash ^= w[i];
            hash *= 16777619u;
        }
        off += chunk;
    }

    if (hash != expect_hash) {
        kprintk("oc_kexec_jump: cached DDR3 checksum mismatch got=0x%08x exp=0x%08x\n",
                    hash, expect_hash);
        hdr[0] = 0u;
        __asm__ volatile("dsb" ::: "memory");
        KSYM_IOUNMAP(stage_cached);
        KSYM_IOUNMAP(tramp_page);
        return -5;
    }

    const uint32_t *stage_words = (const uint32_t *)(const void *)stage_cached;
    if (want_stock_pid1) {
        uint32_t sp_magic = stage_words[0];
        uint32_t sp_zoff = stage_words[1];
        uint32_t sp_zlen = stage_words[2];
        uint32_t sp_ioff = stage_words[3];
        uint32_t sp_ilen = stage_words[4];
        uint32_t sp_alen = stage_words[5];
        uint32_t sp_mach = stage_words[6];
        uint32_t sp_chk = stage_words[7];
        uint32_t sp_exp_chk =
            sp_magic ^ sp_zoff ^ sp_zlen ^ sp_ioff ^ sp_ilen ^ sp_alen ^ sp_mach ^
            SP1H_HDR_XOR_MASK;

        int bad_sp1 =
            (sp_magic != SP1H_MAGIC) || (sp_chk != sp_exp_chk) ||
            (sp_zoff != SP1H_ZIMAGE_OFF) ||
            ((sp_zlen & 31u) != 0u) || (sp_zlen < 48u) ||
            (sp_zlen > MAX_STOCK_ZIMAGE_BYTES) ||
            (sp_zlen > (pay_aligned - sp_zoff)) ||
            ((sp_ioff & 31u) != 0u) || ((sp_ilen & 31u) != 0u) ||
            (sp_ilen > MAX_STOCK_INITRD_BYTES) ||
            (sp_ilen == 0u && sp_ioff != 0u) ||
            (sp_ilen != 0u &&
             (sp_ioff < (sp_zoff + sp_zlen) || sp_ioff > pay_aligned ||
              sp_ilen > (pay_aligned - sp_ioff))) ||
            ((sp_alen & 3u) != 0u) || (sp_alen < 8u) || (sp_alen > SP1H_MAX_ATAGS_BYTES) ||
            (sp_mach == 0u);
        if (!bad_sp1) {
            uint32_t atag_sz0 = stage_words[SP1H_ATAGS_OFF / 4u];
            uint32_t atag_tag0 = stage_words[(SP1H_ATAGS_OFF + 4u) / 4u];
            uint32_t atag_end0 = stage_words[(SP1H_ATAGS_OFF + sp_alen - 8u) / 4u];
            uint32_t atag_end1 = stage_words[(SP1H_ATAGS_OFF + sp_alen - 4u) / 4u];
            uint32_t staged_zmagic = stage_words[(sp_zoff + 0x24u) / 4u];
            if (atag_sz0 != 5u || atag_tag0 != ATAG_CORE_MAGIC ||
                atag_end0 != 0u || atag_end1 != 0u ||
                staged_zmagic != ZIMAGE_MAGIC) {
                bad_sp1 = 1;
            }
        }
        if (bad_sp1) {
            kprintk(
                "oc_kexec_jump: bad SP1H hdr magic=0x%08x zoff=0x%x zlen=%u ioff=0x%x ilen=%u alen=%u mach=0x%x\n",
                sp_magic, sp_zoff, sp_zlen, sp_ioff, sp_ilen, sp_alen, sp_mach);
            hdr[0] = 0u;
            __asm__ volatile("dsb" ::: "memory");
            KSYM_IOUNMAP(stage_cached);
            KSYM_IOUNMAP(tramp_page);
            return -22;
        }
    } else {
        uint32_t staged_zmagic = stage_words[0x24u / 4u];
        if (staged_zmagic != ZIMAGE_MAGIC) {
            kprintk("oc_kexec_jump: cached DDR3 zImage magic mismatch 0x%08x\n", staged_zmagic);
            hdr[0] = 0u;
            __asm__ volatile("dsb" ::: "memory");
            KSYM_IOUNMAP(stage_cached);
            KSYM_IOUNMAP(tramp_page);
            return -5;
        }
    }

    /* Unmap vmalloc window before mapping MMIO; dirty WB lines for 0x38000000+ remain
     * in PIPT L1+PL310 L2 and are flushed cleanly to DDR3 by V7_FLUSH + L2X0_FLUSH_ALL
     * immediately before jumping to the MMU-off trampoline! */
    KSYM_IOUNMAP(stage_cached);

    volatile uint32_t *uart2 = (volatile uint32_t *)KSYM_ARM_IOREMAP(PHYS_UART2, 4096u, MT_DEVICE);
    volatile uint32_t *src = (volatile uint32_t *)KSYM_ARM_IOREMAP(PHYS_SRC, 4096u, MT_DEVICE);
    volatile uint32_t *gpc = (volatile uint32_t *)KSYM_ARM_IOREMAP(PHYS_GPC, 4096u, MT_DEVICE);
    volatile uint32_t *ccm = (volatile uint32_t *)KSYM_ARM_IOREMAP(PHYS_CCM, 4096u, MT_DEVICE);
    volatile uint32_t *anatop = (volatile uint32_t *)KSYM_ARM_IOREMAP(PHYS_ANATOP, 4096u, MT_DEVICE);
    volatile uint16_t *wdog1 = (volatile uint16_t *)KSYM_ARM_IOREMAP(PHYS_WDOG1, 4096u, MT_DEVICE);
    volatile uint32_t *sdma = (volatile uint32_t *)KSYM_ARM_IOREMAP(PHYS_SDMA, 4096u, MT_DEVICE);
    volatile uint32_t *usb = (volatile uint32_t *)KSYM_ARM_IOREMAP(PHYS_USB, 4096u, MT_DEVICE);
    volatile uint32_t *gpio4 = (volatile uint32_t *)KSYM_ARM_IOREMAP(PHYS_GPIO4, 4096u, MT_DEVICE);
    int want_cold_gpio = (flags & GLKX_FLAG_IBC_COLD_GPIO) != 0u;
    volatile uint32_t *gpio1 = want_cold_gpio
        ? (volatile uint32_t *)KSYM_ARM_IOREMAP(PHYS_GPIO1, 4096u, MT_DEVICE)
        : NULL;
    volatile uint32_t *gpio3 = want_cold_gpio
        ? (volatile uint32_t *)KSYM_ARM_IOREMAP(PHYS_GPIO3, 4096u, MT_DEVICE)
        : NULL;
    volatile uint32_t *gpio5 = want_cold_gpio
        ? (volatile uint32_t *)KSYM_ARM_IOREMAP(PHYS_GPIO5, 4096u, MT_DEVICE)
        : NULL;
    if (!uart2 || !src || !gpc || !ccm || !anatop || !wdog1 || !sdma || !usb || !gpio4 ||
        (want_cold_gpio && (!gpio1 || !gpio3 || !gpio5))) {
        kprintk("oc_kexec_jump: critical MMIO ioremap failed, aborting safely\n");
        hdr[0] = 0u;
        __asm__ volatile("dsb" ::: "memory");
        if (gpio5) KSYM_IOUNMAP(gpio5);
        if (gpio3) KSYM_IOUNMAP(gpio3);
        if (gpio1) KSYM_IOUNMAP(gpio1);
        if (gpio4) KSYM_IOUNMAP(gpio4);
        if (usb) KSYM_IOUNMAP(usb);
        if (sdma) KSYM_IOUNMAP(sdma);
        if (wdog1) KSYM_IOUNMAP(wdog1);
        if (anatop) KSYM_IOUNMAP(anatop);
        if (ccm) KSYM_IOUNMAP(ccm);
        if (gpc) KSYM_IOUNMAP(gpc);
        if (src) KSYM_IOUNMAP(src);
        if (uart2) KSYM_IOUNMAP(uart2);
        KSYM_IOUNMAP(tramp_page);
        return -12;
    }

    /* Re-verify CPU 0 immediately before installing trampoline / printing [OC]A (closes any
     * preemption migration window during FNV-1a verification if caller failed to pin CPU 0). */
    cpu_id = current_cpu_id();
    if (cpu_id != 0u) {
        kprintk("oc_kexec_jump: migrated off CPU0 (cpu=%u) before jump, aborting safely\n",
                    cpu_id);
        hdr[0] = 0u;
        __asm__ volatile("dsb" ::: "memory");
        if (gpio5) KSYM_IOUNMAP(gpio5);
        if (gpio3) KSYM_IOUNMAP(gpio3);
        if (gpio1) KSYM_IOUNMAP(gpio1);
        KSYM_IOUNMAP(gpio4);
        KSYM_IOUNMAP(usb);
        KSYM_IOUNMAP(sdma);
        KSYM_IOUNMAP(wdog1);
        KSYM_IOUNMAP(anatop);
        KSYM_IOUNMAP(ccm);
        KSYM_IOUNMAP(gpc);
        KSYM_IOUNMAP(src);
        KSYM_IOUNMAP(uart2);
        KSYM_IOUNMAP(tramp_page);
        return -22;
    }

    /* Copy MMU-off trampoline to 0x37ff0000 and consume handoff header */
    size_t tramp_words = tramp_sz / 4u;
    for (size_t i = 0; i < tramp_words; ++i) {
        tramp_page[i] = rd_le32(oc_kexec_tramp_start + i * 4u);
    }
    hdr[0] = 0u;
    __asm__ volatile("dsb" ::: "memory");

    kprintk("oc_kexec_jump: verified %u bytes in DDR3 (GLK2 fnv=0x%08x flags=0x%x), jumping to %s!\n",
                pay_sz, hash, flags, want_stock_pid1 ? "Stock 3.0.35 PID-1" : "Linux 7");
    uart2_putc_mapped(uart2, '\r');
    uart2_putc_mapped(uart2, '\n');
    uart2_putc_mapped(uart2, '[');
    uart2_putc_mapped(uart2, 'O');
    uart2_putc_mapped(uart2, 'C');
    uart2_putc_mapped(uart2, ']');
    uart2_putc_mapped(uart2, 'A');

    KSYM_SMP_SEND_STOP();
    if (src) {
        uint32_t scr = src[0];
        scr &= ~(1u << 22); /* CORE1_ENABLE = 0 */
        src[0] = scr;
        __asm__ volatile("dsb" ::: "memory");
    }
    if (wdog1) {
        wdog1[1] = 0x5555u;
        wdog1[1] = 0xaaaau;
    }
    __asm__ volatile("cpsid if" ::: "memory");

    if (usb) {
        usb[0x140 / 4] &= ~1u;
        usb[0x340 / 4] &= ~1u;
        for (volatile unsigned i = 0; i < 50000u; ++i) {}
        usb[0x140 / 4] = 2u;
        usb[0x340 / 4] = 2u;
        for (volatile unsigned i = 0; i < 50000u; ++i) {}
    }
    if (sdma) {
        sdma[0x08 / 4] = 0xffffffffu;
        sdma[0x0c / 4] = 0u;
        sdma[0x00 / 4] = 0u;
        sdma[0x38 / 4] = 0u;
        sdma[0x24 / 4] = 1u;
        for (volatile unsigned i = 0; i < 100000u; ++i) {
            if ((sdma[0x24 / 4] & 1u) == 0u) break;
        }
    }
    if (anatop && ccm && src && gpc) {
        uart2_putc_mapped(uart2, 'P');
        uint32_t vddpu = (anatop[0x140 / 4] >> 9) & 0x1fu;
        if (vddpu != 0u) {
            ccm[0x6c / 4] |= (0x3u << 24) | (0x3u << 26);
            ccm[0x74 / 4] |= (0x3u << 30);
            ccm[0x80 / 4] |= (0x3u << 14);
            __asm__ volatile("dsb" ::: "memory");

            const uint32_t pu_rst = (1u << 1) | (1u << 2) | (1u << 4);
            src[0] |= pu_rst;
            __asm__ volatile("dsb" ::: "memory");
            for (volatile unsigned i = 0; i < 200000u; ++i) {
                if ((src[0] & pu_rst) == 0u) break;
            }

            /* For Linux 7 handoffs, power-gate VDDPU down cleanly via GPC PGC.
             * For Stock 3.0.35 PID-1 handoffs, leave VDDPU ON (matching IBC/kexec_stock_shim.S)
             * after asserting the GPU/VPU/VG SRC resets so Stock 3.0.35 probes cleanly. */
            if (!want_stock_pid1) {
                gpc[0x260 / 4] |= 1u;
                gpc[0x000 / 4] |= 1u;
                __asm__ volatile("dsb" ::: "memory");
                for (volatile unsigned i = 0; i < 200000u; ++i) {
                    if ((gpc[0x000 / 4] & 1u) == 0u) break;
                }
                for (volatile unsigned i = 0; i < 50000u; ++i) {}
            }
        }
        uart2_putc_mapped(uart2, 'Q');
    }
    if (gpio4) {
        gpio4[0] &= ~(1u << 25);
    }
    if (want_cold_gpio && gpio1 && gpio3 && gpio4 && gpio5) {
        /* Emulate exact IBC 1.68.21 cold GPIO state before handing off to Linux 7 (Gate 2A #46):
         *  - GPIO1_IO16 (i2css_reset):    GDIR=1, DR=0 (Apple MFi 2.0C held in reset)
         *  - GPIO5_IO06 (DO_CODEC_RESET): GDIR=1, DR=0 (TI TLV320AIC310x held in hardware reset)
         *  - GPIO5_IO20 (DO_LVDS_PWRDWN): GDIR=1, DR=0 (MAX9259 LVDS serializer PWDNB LOW)
         *  - GPIO4_IO10 (DI_ACC_SENSE):   GDIR=1, DR=0 (IBC table 0x009266ec drives LOW!)
         *  - GPIO4_IO16 (DO_BT_EN):       GDIR=1, DR=0 (TI WL1285Q BT held in reset)
         *  - GPIO3_IO20 (DO_WDI):         GDIR=1, DR=0 (watchdog kick pin low)
         *  - GPIO3_IO23 (DO_WDI_DISABLE): GDIR=1, DR=1 (IBC 0x00913708 disables ext WDI) */
        gpio1[0] &= ~(1u << 16);
        gpio1[1] |= (1u << 16);
        gpio5[0] &= ~((1u << 6) | (1u << 20));
        gpio5[1] |= (1u << 6) | (1u << 20);
        gpio4[0] &= ~((1u << 10) | (1u << 16));
        gpio4[1] |= (1u << 10) | (1u << 16);
        gpio3[0] &= ~(1u << 20);
        gpio3[0] |= (1u << 23);
        gpio3[1] |= (1u << 20) | (1u << 23);
        __asm__ volatile("dsb" ::: "memory");
        uart2_putc_mapped(uart2, 'G');
    }
    uart2_putc_mapped(uart2, '1');

    KSYM_SETUP_MM_FOR_REBOOT(0);
    uart2_putc_mapped(uart2, '2');

    KSYM_V7_FLUSH_KERN_CACHE();
    uart2_putc_mapped(uart2, '3');
    KSYM_L2X0_FLUSH_ALL();
    uart2_putc_mapped(uart2, '4');
    KSYM_L2X0_DISABLE();
    uart2_putc_mapped(uart2, '5');
    KSYM_V7_FLUSH_KERN_CACHE();
    uart2_putc_mapped(uart2, '6');

    uint32_t jump_dst = (flags & GLKX_FLAG_INPLACE_BOOT)
        ? PHYS_STAGING
        : (((flags & (GLKX_FLAG_IBC_EMU | GLKX_FLAG_STOCK_PID1)) != 0u)
               ? PHYS_IBC_ZIMAGE
               : PHYS_ZIMAGE);
    register uint32_t r0 __asm__("r0") = PHYS_STAGING;
    register uint32_t r1 __asm__("r1") = jump_dst;
    register uint32_t r2 __asm__("r2") = pay_aligned;
    register uint32_t r3 __asm__("r3") = flags;
    register uint32_t r12 __asm__("ip") = PHYS_TRAMP;
    __asm__ volatile("bx %4" :: "r"(r0), "r"(r1), "r"(r2), "r"(r3), "r"(r12) : "memory");

    for (;;) {
        __asm__ volatile("wfi");
    }
    return 0;
}

void cleanup_module(void) {}

struct oc_linux30_module {
    uint8_t pad0[0x0c];
    char name[64];
    uint8_t pad1[0xbc - (0x0c + 64)];
    int (*init)(void);
    uint8_t pad2[0x144 - (0xbc + 4)];
    void (*exit)(void);
    uint8_t pad3[0x14c - (0x144 + 4)];
};

_Static_assert(sizeof(struct oc_linux30_module) == 0x14c, "struct module size mismatch");
_Static_assert(offsetof(struct oc_linux30_module, name) == 0x0c, "name offset mismatch");
_Static_assert(offsetof(struct oc_linux30_module, init) == 0xbc, "init offset mismatch");
_Static_assert(offsetof(struct oc_linux30_module, exit) == 0x144, "exit offset mismatch");

__attribute__((section(".gnu.linkonce.this_module"), used))
struct oc_linux30_module __this_module = {
    .name = "oc_kexec_jump",
    .init = init_module,
    .exit = cleanup_module,
};

__attribute__((section(".modinfo"), used))
static const char modinfo_vermagic[] = "vermagic=3.0.35 SMP preempt mod_unload ARMv7 ";
__attribute__((section(".modinfo"), used))
static const char modinfo_license[] = "license=GPL";
__attribute__((section(".modinfo"), used))
static const char modinfo_depends[] = "depends=";
__attribute__((section(".modinfo"), used))
static const char modinfo_glkx_abi[] = "glkx_abi=v2_cached";
__attribute__((section(".modinfo"), used))
static const char modinfo_glkx_ibc_emu[] = "glkx_ibc_emu=1";
__attribute__((section(".modinfo"), used))
static const char modinfo_glkx_dtb_r2[] = "glkx_dtb_r2=1";
__attribute__((section(".modinfo"), used))
static const char modinfo_glkx_stock_pid1[] = "glkx_stock_pid1=1";
