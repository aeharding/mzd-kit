// SPDX-License-Identifier: GPL-3.0-or-later
/*
 * mzd-kit — Ultra-Minimal Static C Stage 1 (#38) `slot-initramfs` PID-1 Handoff.
 *
 * Replaces `1.28 MiB` static `/bin/busybox` + 223-line shell `slot-init` inside
 * `slot-initramfs.cpio.lz4` with a ~6-8 KiB zero-fork freestanding ARMv7 ELF
 * (zero PT_INTERP, zero DT_NEEDED, zero libc runtime overhead):
 *   1. Mounts `/proc`, emits `BOOT_STAGE init_start <us>` from `/proc/uptime`,
 *      then mounts `/sys`, `/dev` (devtmpfs), and `/run` (tmpfs 32M).
 *   2. Parses `mzd_boot.target={os,stage2,bench}` and `mzd_boot.stage1_ver=`
 *      from `/proc/cmdline`.
 *   3. Waits strictly for non-symlink block device `/dev/mmcblk0p4` at 5 ms
 *      cadence (0 ms fast path when already ready; pulses DO_WDI gpio84 once
 *      at 1.0 s; never falls back to kernel-RO Stage 2 `/dev/mmcblk0p3`).
 *   4. Mounts `mmcblk0p4` ONCE strictly READ-ONLY at `/run/mzd-boot/p4-root`
 *      (`MS_RDONLY|MS_NOATIME|MS_NODIRATIME|MS_NOSUID|MS_NODEV` — 0 eMMC writes).
 *   5. Validates non-symlink `mzd-boot/os/rootfs` and `/sbin/init` or `/init`,
 *      parses flat `mzd-boot/os/meta.toml` (`id`, `version`, `rootfs_tar_sha256`,
 *      `name`), prints exact `PATH_A_DISPATCH` line, and atomically writes
 *      `/run/mzd-boot/p3-booted`.
 *   6. Bind-mounts `os/rootfs` strictly RO (`MS_BIND` + `MS_REMOUNT|MS_BIND|MS_RDONLY|...`)
 *      onto `/newroot`, moves `/proc`, `/sys`, `/run`, `/dev` into `/newroot` (keeping
 *      `/run/mzd-boot/p4-root` mounted for main `/init` RO adoption!), opens `old_root_fd`
 *      on `/` BEFORE pivoting, `MS_MOVE`s `/newroot` to `/` + `chroot(".")` + `chdir("/")`
 *      FIRST so kernel `request_firmware()` sees zero `-ENOENT` gap on `/lib/firmware`,
 *      then recursively unlinks old initramfs entries via `old_root_fd`, closes it,
 *      and `execve()`s directly into the OS `/init`.
 *
 * Build modes:
 *   - Target ARMv7 freestanding (~5-6 KiB static ELF, zero glibc/musl needed):
 *       arm-linux-gnueabihf-gcc -DMZD_SLOT_INIT_FREESTANDING -static -no-pie \
 *         -nostdlib -ffreestanding -fno-builtin -Os -Wall -Wextra -Werror \
 *         -fno-stack-protector -fno-asynchronous-unwind-tables \
 *         -ffunction-sections -fdata-sections \
 *         -Wl,--gc-sections,-z,noexecstack,-z,max-page-size=4096,--build-id=none -s \
 *         -o slot-init.elf slot-init.c
 *   - Host unit-test binary (macOS/Linux, supports MZD_SLOT_INIT_TEST_MODE=1):
 *       cc -O2 -Wall -Wextra -Werror -o slot-init-host slot-init.c
 */

#ifndef MZD_SLOT_INIT_FREESTANDING
#if defined(__APPLE__) && !defined(_DARWIN_C_SOURCE)
#define _DARWIN_C_SOURCE
#endif
#ifndef _DEFAULT_SOURCE
#define _DEFAULT_SOURCE
#endif
#ifndef _POSIX_C_SOURCE
#define _POSIX_C_SOURCE 200809L
#endif
#endif

#include <stddef.h>
#include <stdint.h>

#ifdef MZD_SLOT_INIT_FREESTANDING

#ifndef __arm__
#error "MZD_SLOT_INIT_FREESTANDING is supported strictly on ARMv7 Linux EABI"
#endif

/*
 * Self-contained frozen Linux ARM32 EABI UAPI constants & `struct stat64`
 * so `slot-init.elf` compiles cleanly in minimal cross-compiler images
 * without `linux-libc-dev:armhf`. When kernel headers ARE present, compile-time
 * `_Static_assert`s lock 1:1 parity against `<asm/stat.h>` & `<asm/unistd.h>`.
 */
#if defined(__has_include) && __has_include(<asm/stat.h>) && __has_include(<asm/unistd.h>) && \
    __has_include(<linux/fcntl.h>) && __has_include(<linux/mount.h>) && __has_include(<linux/reboot.h>)
#include <asm/stat.h>
#include <asm/unistd.h>
#include <linux/fcntl.h>
#include <linux/mount.h>
#include <linux/reboot.h>
#define MZD_HAVE_KERNEL_UAPI_HEADERS 1
#else
struct stat64 {
	unsigned long long st_dev;
	unsigned char      __pad0[4];
	unsigned long      __st_ino;
	unsigned int       st_mode;
	unsigned int       st_nlink;
	unsigned long      st_uid;
	unsigned long      st_gid;
	unsigned long long st_rdev;
	unsigned char      __pad3[4];
	long long          st_size;
	unsigned long      st_blksize;
	unsigned long long st_blocks;
	unsigned long      st_atime;
	unsigned long      st_atime_nsec;
	unsigned long      st_mtime;
	unsigned long      st_mtime_nsec;
	unsigned long      st_ctime;
	unsigned long      st_ctime_nsec;
	unsigned long long st_ino;
};
#define __NR_exit        1
#define __NR_read        3
#define __NR_write       4
#define __NR_open        5
#define __NR_close       6
#define __NR_unlink      10
#define __NR_execve      11
#define __NR_chdir       12
#define __NR_chmod       15
#define __NR_mount       21
#define __NR_sync        36
#define __NR_rename      38
#define __NR_mkdir       39
#define __NR_umount2     52
#define __NR_chroot      61
#define __NR_reboot      88
#define __NR_nanosleep   162
#define __NR_lstat64     196
#define __NR_getdents64  217
#define __NR_openat      322
#define __NR_fstatat64   327
#define __NR_unlinkat    328
#define __NR_faccessat   334
#define O_RDONLY         00000000
#define O_WRONLY         00000001
#define O_CREAT          00000100
#define O_TRUNC          00001000
#define O_DIRECTORY      00040000
#define O_NOFOLLOW       00100000
#define O_CLOEXEC        02000000
#define MS_RDONLY        1UL
#define MS_NOSUID        2UL
#define MS_NODEV         4UL
#define MS_REMOUNT       32UL
#define MS_NOATIME       1024UL
#define MS_NODIRATIME    2048UL
#define MS_BIND          4096UL
#define MS_MOVE          8192UL
#define LINUX_REBOOT_MAGIC1      0xfee1deadU
#define LINUX_REBOOT_MAGIC2      672274793U
#define LINUX_REBOOT_CMD_RESTART 0x01234567U
#endif

_Static_assert(sizeof(struct stat64) == 104, "ARM32 EABI struct stat64 size mismatch");
_Static_assert(offsetof(struct stat64, st_dev) == 0, "ARM32 EABI st_dev offset mismatch");
_Static_assert(offsetof(struct stat64, st_mode) == 16, "ARM32 EABI st_mode offset mismatch");
#ifdef MZD_HAVE_KERNEL_UAPI_HEADERS
_Static_assert(__NR_openat == 322 && __NR_fstatat64 == 327 && __NR_faccessat == 334,
	       "ARM32 EABI syscall table mismatch");
_Static_assert(O_DIRECTORY == 00040000 && O_NOFOLLOW == 00100000 && O_CLOEXEC == 02000000,
	       "ARM32 EABI O_* flag mismatch");
#endif

#ifndef MNT_DETACH
#define MNT_DETACH 2
#endif
#ifndef S_IFMT
#define S_IFMT   0170000U
#define S_IFDIR  0040000U
#define S_IFBLK  0060000U
#define S_IFREG  0100000U
#define S_IFLNK  0120000U
#endif
#ifndef S_ISDIR
#define S_ISDIR(m) (((m) & S_IFMT) == S_IFDIR)
#define S_ISBLK(m) (((m) & S_IFMT) == S_IFBLK)
#define S_ISREG(m) (((m) & S_IFMT) == S_IFREG)
#define S_ISLNK(m) (((m) & S_IFMT) == S_IFLNK)
#endif
#ifndef R_OK
#define R_OK 4
#define X_OK 1
#endif
#ifndef AT_FDCWD
#define AT_FDCWD (-100)
#endif
#ifndef AT_SYMLINK_NOFOLLOW
#define AT_SYMLINK_NOFOLLOW 0x100
#endif
#ifndef AT_REMOVEDIR
#define AT_REMOVEDIR 0x200
#endif
#ifndef ENOSYS
#define ENOSYS 38
#endif
#ifndef EEXIST
#define EEXIST 17
#endif
#ifndef __NR_clock_nanosleep_time64
#define __NR_clock_nanosleep_time64 407
#endif

struct k_timespec32 {
	int32_t tv_sec;
	int32_t tv_nsec;
};

struct k_timespec64 {
	int64_t tv_sec;
	int64_t tv_nsec;
};

struct k_dirent64 {
	uint64_t d_ino;
	int64_t d_off;
	uint16_t d_reclen;
	uint8_t d_type;
	char d_name[];
};

static inline long sc0(long nr)
{
	register long r7 __asm__("r7") = nr;
	register long r0 __asm__("r0");
	__asm__ volatile("svc #0" : "=r"(r0) : "r"(r7) : "memory");
	return r0;
}

static inline long sc1(long nr, long a0)
{
	register long r7 __asm__("r7") = nr;
	register long r0 __asm__("r0") = a0;
	__asm__ volatile("svc #0" : "+r"(r0) : "r"(r7) : "memory");
	return r0;
}

static inline long sc2(long nr, long a0, long a1)
{
	register long r7 __asm__("r7") = nr;
	register long r0 __asm__("r0") = a0;
	register long r1 __asm__("r1") = a1;
	__asm__ volatile("svc #0" : "+r"(r0) : "r"(r7), "r"(r1) : "memory");
	return r0;
}

static inline long sc3(long nr, long a0, long a1, long a2)
{
	register long r7 __asm__("r7") = nr;
	register long r0 __asm__("r0") = a0;
	register long r1 __asm__("r1") = a1;
	register long r2 __asm__("r2") = a2;
	__asm__ volatile("svc #0" : "+r"(r0) : "r"(r7), "r"(r1), "r"(r2) : "memory");
	return r0;
}

static inline long sc4(long nr, long a0, long a1, long a2, long a3)
{
	register long r7 __asm__("r7") = nr;
	register long r0 __asm__("r0") = a0;
	register long r1 __asm__("r1") = a1;
	register long r2 __asm__("r2") = a2;
	register long r3 __asm__("r3") = a3;
	__asm__ volatile("svc #0"
			 : "+r"(r0)
			 : "r"(r7), "r"(r1), "r"(r2), "r"(r3)
			 : "memory");
	return r0;
}

static inline long sc5(long nr, long a0, long a1, long a2, long a3, long a4)
{
	register long r7 __asm__("r7") = nr;
	register long r0 __asm__("r0") = a0;
	register long r1 __asm__("r1") = a1;
	register long r2 __asm__("r2") = a2;
	register long r3 __asm__("r3") = a3;
	register long r4 __asm__("r4") = a4;
	__asm__ volatile("svc #0"
			 : "+r"(r0)
			 : "r"(r7), "r"(r1), "r"(r2), "r"(r3), "r"(r4)
			 : "memory");
	return r0;
}

static long sys_read(int fd, void *buf, size_t n)
{
	return sc3(__NR_read, fd, (long)buf, (long)n);
}

static long sys_write(int fd, const void *buf, size_t n)
{
	return sc3(__NR_write, fd, (long)buf, (long)n);
}

static long sys_openat(int dirfd, const char *p, int flags, unsigned int mode)
{
	return sc4(__NR_openat, dirfd, (long)p, flags, (long)mode);
}

static long sys_open(const char *p, int flags, unsigned int mode)
{
	return sys_openat(AT_FDCWD, p, flags, mode);
}

static void sys_close(int fd)
{
	if (fd >= 0)
		(void)sc1(__NR_close, fd);
}

static long sys_lstat64(const char *p, struct stat64 *st)
{
	return sc2(__NR_lstat64, (long)p, (long)st);
}

static long sys_fstatat64(int dirfd, const char *p, struct stat64 *st, int flags)
{
	return sc4(__NR_fstatat64, dirfd, (long)p, (long)st, flags);
}

static long sys_faccessat(int dirfd, const char *p, int mode)
{
	return sc4(__NR_faccessat, dirfd, (long)p, mode, 0);
}

static long sys_mkdir(const char *p, unsigned int mode)
{
	return sc2(__NR_mkdir, (long)p, (long)mode);
}

static long sys_chmod(const char *p, unsigned int mode)
{
	return sc2(__NR_chmod, (long)p, (long)mode);
}

static long sys_unlink(const char *p)
{
	return sc1(__NR_unlink, (long)p);
}

static long sys_unlinkat(int dirfd, const char *p, int flags)
{
	return sc3(__NR_unlinkat, dirfd, (long)p, flags);
}

static long sys_rename(const char *oldp, const char *newp)
{
	return sc2(__NR_rename, (long)oldp, (long)newp);
}

static long sys_mount(const char *src, const char *tgt, const char *fstype,
		      unsigned long flags, const void *data)
{
	return sc5(__NR_mount, (long)src, (long)tgt, (long)fstype, (long)flags,
		   (long)data);
}

static long sys_umount2(const char *tgt, int flags)
{
	return sc2(__NR_umount2, (long)tgt, flags);
}

static long sys_chdir(const char *p)
{
	return sc1(__NR_chdir, (long)p);
}

static long sys_chroot(const char *p)
{
	return sc1(__NR_chroot, (long)p);
}

static long sys_getdents64(int fd, void *buf, size_t len)
{
	return sc3(__NR_getdents64, fd, (long)buf, (long)len);
}

static void sys_sync(void)
{
	(void)sc0(__NR_sync);
}

static void sys_reboot_restart(void)
{
	(void)sc4(__NR_reboot, (long)LINUX_REBOOT_MAGIC1,
		  (long)LINUX_REBOOT_MAGIC2, (long)LINUX_REBOOT_CMD_RESTART, 0);
}

static long sys_execve(const char *path, char *const argv[], char *const envp[])
{
	return sc3(__NR_execve, (long)path, (long)argv, (long)envp);
}

static void sys_usleep(uint32_t usec)
{
	struct k_timespec32 ts32;
	int32_t sec = 0;
	long rc;

	while (usec >= 1000000U) {
		usec -= 1000000U;
		sec++;
	}
	ts32.tv_sec = sec;
	ts32.tv_nsec = (int32_t)(usec * 1000U);
	rc = sc2(__NR_nanosleep, (long)&ts32, 0);
	if (rc == -ENOSYS) {
		struct k_timespec64 ts64;
		ts64.tv_sec = ts32.tv_sec;
		ts64.tv_nsec = ts32.tv_nsec;
		(void)sc4(__NR_clock_nanosleep_time64, 0 /* CLOCK_REALTIME */,
			  0, (long)&ts64, 0);
	}
}

static __attribute__((noreturn)) void sys_exit(int code)
{
	for (;;)
		(void)sc1(__NR_exit, code);
}

static const char *sys_getenv(const char *name)
{
	(void)name;
	return NULL;
}

#else /* Host libc build for native unit tests */

#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/stat.h>
#include <unistd.h>

#ifdef __linux__
#include <sys/mount.h>
#include <sys/reboot.h>
#include <linux/reboot.h>
#endif

static long sys_read(int fd, void *buf, size_t n) { return (long)read(fd, buf, n); }
static long sys_write(int fd, const void *buf, size_t n) { return (long)write(fd, buf, n); }
static long sys_open(const char *p, int flags, unsigned int mode) { return (long)open(p, flags, mode); }
static void sys_close(int fd) { if (fd >= 0) close(fd); }
static long sys_lstat64(const char *p, struct stat *st) { return lstat(p, st) == 0 ? 0 : -errno; }
static long sys_faccessat(int dirfd, const char *p, int mode) { return faccessat(dirfd, p, mode, 0) == 0 ? 0 : -errno; }
static long sys_mkdir(const char *p, unsigned int mode) { return mkdir(p, mode) == 0 ? 0 : -errno; }
static long sys_chmod(const char *p, unsigned int mode) { return chmod(p, mode) == 0 ? 0 : -errno; }
static long sys_unlink(const char *p) { return unlink(p) == 0 ? 0 : -errno; }
static long sys_rename(const char *oldp, const char *newp) { return rename(oldp, newp) == 0 ? 0 : -errno; }
static void sys_usleep(uint32_t usec) { (void)usleep(usec); }
static void sys_sync(void) { sync(); }
static const char *sys_getenv(const char *name) { return getenv(name); }
static __attribute__((noreturn)) void sys_exit(int code) { _exit(code); }
typedef struct stat stat_t;

#endif /* MZD_SLOT_INIT_FREESTANDING */

#ifdef MZD_SLOT_INIT_FREESTANDING
typedef struct stat64 stat_t;
#endif

/* ============================================================================
 * Minimal Self-Contained String & I/O Primitives (Zero libc bloat)
 * ============================================================================ */

static size_t c_strlen(const char *s)
{
	size_t n = 0;

	while (s[n] != '\0')
		n++;
	return n;
}

static int c_strcmp(const char *a, const char *b)
{
	while (*a && *a == *b) {
		a++;
		b++;
	}
	return (unsigned char)*a - (unsigned char)*b;
}

static int c_strncmp(const char *a, const char *b, size_t n)
{
	size_t i;

	for (i = 0; i < n; i++) {
		if (a[i] != b[i] || a[i] == '\0')
			return (unsigned char)a[i] - (unsigned char)b[i];
	}
	return 0;
}

static void c_memcpy_bytes(char *dst, const char *src, size_t n)
{
	size_t i;

	for (i = 0; i < n; i++)
		dst[i] = src[i];
}

static size_t c_strlcpy(char *dst, const char *src, size_t cap)
{
	size_t n = c_strlen(src);

	if (cap > 0) {
		size_t cp = n < (cap - 1U) ? n : (cap - 1U);
		c_memcpy_bytes(dst, src, cp);
		dst[cp] = '\0';
	}
	return n;
}

static int path_join2(char *dst, size_t cap, const char *a, const char *b)
{
	size_t la = c_strlen(a);
	size_t lb = c_strlen(b);

	if (la + lb + 1U > cap)
		return -1;
	c_memcpy_bytes(dst, a, la);
	c_memcpy_bytes(dst + la, b, lb);
	dst[la + lb] = '\0';
	return 0;
}

static int write_all_checked(int fd, const char *buf, size_t len)
{
	size_t off = 0;

	while (off < len) {
		long w = sys_write(fd, buf + off, len - off);
		if (w <= 0)
			return -1;
		off += (size_t)w;
	}
	return 0;
}

static void write_str(int fd, const char *s)
{
	(void)write_all_checked(fd, s, c_strlen(s));
}

static int write_str_checked(int fd, const char *s)
{
	return write_all_checked(fd, s, c_strlen(s));
}

/* Format unsigned 32-bit decimal integer (division-free, zero libgcc calls). */
static size_t fmt_u32(char *dst, size_t cap, uint32_t v)
{
	static const uint32_t pow10[10] = {
		1000000000U, 100000000U, 10000000U, 1000000U, 100000U,
		10000U, 1000U, 100U, 10U, 1U,
	};
	size_t n = 0;
	size_t i;
	int started = 0;

	if (cap == 0U)
		return 0;
	for (i = 0; i < 10U; i++) {
		uint32_t p = pow10[i];
		uint32_t d = 0U;

		while (v >= p) {
			v -= p;
			d++;
		}
		if (d != 0U || started || i == 9U) {
			started = 1;
			if (n + 1U < cap)
				dst[n++] = (char)('0' + d);
		}
	}
	dst[n] = '\0';
	return n;
}

static long read_file_buf(const char *path, char *buf, size_t cap)
{
	int fd;
	size_t total = 0;

	if (cap < 2U)
		return -1;
	fd = (int)sys_open(path, O_RDONLY | O_CLOEXEC, 0);
	if (fd < 0)
		return -1;
	while (total < cap - 1U) {
		long r = sys_read(fd, buf + total, cap - 1U - total);
		if (r <= 0)
			break;
		total += (size_t)r;
	}
	sys_close(fd);
	buf[total] = '\0';
	return (long)total;
}

static int write_file_str(const char *path, const char *s)
{
	int fd = (int)sys_open(path, O_WRONLY | O_CLOEXEC, 0);

	if (fd < 0)
		return -1;
	write_str(fd, s);
	sys_close(fd);
	return 0;
}

static int mkdir_p(const char *path, unsigned int mode)
{
	char tmp[256];
	size_t len = c_strlen(path);
	size_t i;

	if (len == 0U || len >= sizeof(tmp))
		return -1;
	c_memcpy_bytes(tmp, path, len + 1U);
	for (i = 1; i < len; i++) {
		if (tmp[i] == '/') {
			tmp[i] = '\0';
			(void)sys_mkdir(tmp, 0755U);
			tmp[i] = '/';
		}
	}
	long rc = sys_mkdir(tmp, mode);
	if (rc == 0 || rc == -EEXIST)
		return 0;
	{
		stat_t st;
		if (sys_lstat64(tmp, &st) == 0 && S_ISDIR(st.st_mode))
			return 0;
	}
	return -1;
}

/* ============================================================================
 * Slot-Init Helpers (Exact Parity with bsp/mazda-gen1/init/slot-init)
 * ============================================================================ */

static int g_test_mode;
static const char *g_p4_mnt = "/run/mzd-boot/p4-root";

static __attribute__((noreturn)) void slot_fail(const char *msg)
{
	write_str(2, "PATH_A_DISPATCH_FAIL: ");
	write_str(2, msg);
	write_str(2, "\n");
	if (g_test_mode)
		sys_exit(1);
#ifdef MZD_SLOT_INIT_FREESTANDING
	if (sys_umount2("/newroot", 0) != 0)
		(void)sys_umount2("/newroot", MNT_DETACH);
	if (sys_umount2(g_p4_mnt, 0) != 0)
		(void)sys_umount2(g_p4_mnt, MNT_DETACH);
	sys_sync();
	sys_reboot_restart();
	for (;;)
		sys_usleep(60000000U);
#else
	sys_sync();
	sys_exit(1);
#endif
}

#ifdef MZD_SLOT_INIT_FREESTANDING
static int is_mounted(const char *mp)
{
	static char buf[8192];
	long n = read_file_buf("/proc/mounts", buf, sizeof(buf));
	long i = 0;

	if (n <= 0)
		return 0;
	while (i < n) {
		long line_end = i;
		long p = i;
		long mp_start, mp_end;

		while (line_end < n && buf[line_end] != '\n')
			line_end++;
		/* Skip field 1 (device) */
		while (p < line_end && buf[p] != ' ' && buf[p] != '\t')
			p++;
		while (p < line_end && (buf[p] == ' ' || buf[p] == '\t'))
			p++;
		mp_start = p;
		while (p < line_end && buf[p] != ' ' && buf[p] != '\t')
			p++;
		mp_end = p;
		if ((size_t)(mp_end - mp_start) == c_strlen(mp) &&
		    c_strncmp(buf + mp_start, mp, (size_t)(mp_end - mp_start)) == 0)
			return 1;
		i = line_end + 1;
	}
	return 0;
}
#endif

static void emit_boot_stage(const char *stage)
{
	char buf[128];
	char num[16];
	uint32_t sec = 0U;
	uint32_t cs = 0U;
	long n = read_file_buf("/proc/uptime", buf, sizeof(buf));
	long i = 0;
	uint32_t us;

	if (n <= 0)
		return;
	while (i < n && buf[i] >= '0' && buf[i] <= '9') {
		sec = sec * 10U + (uint32_t)(buf[i] - '0');
		i++;
	}
	if (i < n && buf[i] == '.') {
		int digits = 0;
		i++;
		while (i < n && buf[i] >= '0' && buf[i] <= '9' && digits < 2) {
			cs = cs * 10U + (uint32_t)(buf[i] - '0');
			i++;
			digits++;
		}
		if (digits == 1)
			cs *= 10U;
	}
	us = sec * 1000000U + cs * 10000U;
	write_str(1, "BOOT_STAGE ");
	write_str(1, stage);
	write_str(1, " ");
	fmt_u32(num, sizeof(num), us);
	write_str(1, num);
	write_str(1, "\n");
}

static int dev_ready(const char *path)
{
	stat_t st;

	if (!path || path[0] == '\0')
		return 0;
	if (sys_lstat64(path, &st) != 0)
		return 0;
	if (S_ISLNK(st.st_mode))
		return 0;
	if (g_test_mode)
		return 1;
	return S_ISBLK(st.st_mode) ? 1 : 0;
}

static void pulse_wdi_once(void)
{
	stat_t st;

	if (sys_lstat64("/sys/class/gpio/gpio84", &st) != 0)
		(void)write_file_str("/sys/class/gpio/export", "84\n");
	(void)write_file_str("/sys/class/gpio/gpio84/direction", "low\n");
	if (write_file_str("/sys/class/gpio/gpio84/value", "1\n") == 0) {
		sys_usleep(500U);
		(void)write_file_str("/sys/class/gpio/gpio84/value", "0\n");
	}
}

static void parse_cmdline_tokens(const char *cmdline_path,
				 char *out_target, size_t target_cap,
				 char *out_ver, size_t ver_cap)
{
	static char buf[2048];
	long n;
	long i = 0;

	c_strlcpy(out_target, "os", target_cap);
	out_ver[0] = '\0';

	n = read_file_buf(cmdline_path, buf, sizeof(buf));
	if (n <= 0)
		return;

	while (i < n) {
		long tok_s, tok_e;
		size_t tlen;

		while (i < n && (buf[i] == ' ' || buf[i] == '\t' || buf[i] == '\r' || buf[i] == '\n'))
			i++;
		if (i >= n)
			break;
		tok_s = i;
		while (i < n && buf[i] != ' ' && buf[i] != '\t' && buf[i] != '\r' && buf[i] != '\n')
			i++;
		tok_e = i;
		tlen = (size_t)(tok_e - tok_s);
		if (i < n)
			i++;
		buf[tok_e] = '\0';

		if (tlen > 16U && c_strncmp(buf + tok_s, "mzd_boot.target=", 16U) == 0) {
			const char *v = buf + tok_s + 16U;
			if (c_strcmp(v, "os") == 0 || c_strcmp(v, "stage2") == 0 ||
			    c_strcmp(v, "bench") == 0)
				c_strlcpy(out_target, v, target_cap);
		} else if (tlen > 20U && c_strncmp(buf + tok_s, "mzd_boot.stage1_ver=", 20U) == 0) {
			c_strlcpy(out_ver, buf + tok_s + 20U, ver_cap);
		}
	}
}

struct os_meta {
	char id[64];
	char version[64];
	char rootfs_sha[80];
	char name[64];
};

static void trim_ws(char **ps, char **pe)
{
	char *s = *ps;
	char *e = *pe;

	while (s < e && (*s == ' ' || *s == '\t' || *s == '\r'))
		s++;
	while (e > s && (e[-1] == ' ' || e[-1] == '\t' || e[-1] == '\r'))
		e--;
	*ps = s;
	*pe = e;
}

static void parse_meta_toml(const char *meta_path, struct os_meta *out)
{
	static char buf[4096];
	stat_t st;
	long n;
	long i = 0;

	out->id[0] = '\0';
	out->version[0] = '\0';
	out->rootfs_sha[0] = '\0';
	out->name[0] = '\0';

	if (sys_lstat64(meta_path, &st) != 0 || !S_ISREG(st.st_mode))
		return;
	n = read_file_buf(meta_path, buf, sizeof(buf));
	if (n <= 0)
		return;

	while (i < n) {
		long ls = i;
		long le = i;
		char *s, *e, *eq, *ks, *ke, *vs, *ve;
		int in_quotes = 0;
		long j;

		while (le < n && buf[le] != '\n')
			le++;
		i = le + 1;

		/* Strip '#' comment outside quotes */
		s = buf + ls;
		e = buf + le;
		for (j = ls; j < le; j++) {
			if (buf[j] == '"')
				in_quotes = !in_quotes;
			else if (buf[j] == '#' && !in_quotes) {
				e = buf + j;
				break;
			}
		}
		trim_ws(&s, &e);
		if (s >= e || *s == '[')
			continue;

		eq = NULL;
		for (ks = s; ks < e; ks++) {
			if (*ks == '=') {
				eq = ks;
				break;
			}
		}
		if (!eq)
			continue;

		ks = s;
		ke = eq;
		trim_ws(&ks, &ke);
		vs = eq + 1;
		ve = e;
		trim_ws(&vs, &ve);
		if (ve - vs >= 2 && vs[0] == '"' && ve[-1] == '"') {
			vs++;
			ve--;
		}
		*ke = '\0';
		*ve = '\0';

		if (c_strcmp(ks, "id") == 0)
			c_strlcpy(out->id, vs, sizeof(out->id));
		else if (c_strcmp(ks, "version") == 0)
			c_strlcpy(out->version, vs, sizeof(out->version));
		else if (c_strcmp(ks, "rootfs_tar_sha256") == 0)
			c_strlcpy(out->rootfs_sha, vs, sizeof(out->rootfs_sha));
		else if (c_strcmp(ks, "name") == 0)
			c_strlcpy(out->name, vs, sizeof(out->name));
	}
}

#ifdef MZD_SLOT_INIT_FREESTANDING
/*
 * Recursively remove old initramfs entries strictly on `root_dev` via
 * `old_root_fd` AFTER `MS_MOVE` + `chroot` so initramfs tmpfs RAM is reclaimed
 * with zero `/lib/firmware` `-ENOENT` window. Never crosses into mounted
 * filesystems (`st_dev != root_dev`) and explicitly skips `/newroot`.
 */
static void clean_initramfs_dir(int dirfd, uint64_t root_dev, int depth)
{
	char dbuf[2048] __attribute__((aligned(8)));
	long nread;

	if (depth > 16)
		return;

	for (;;) {
		long pos = 0;

		nread = sys_getdents64(dirfd, dbuf, sizeof(dbuf));
		if (nread <= 0)
			break;

		while (pos < nread) {
			struct k_dirent64 *d;
			const char *name;
			struct stat64 st;

			if (pos + (long)offsetof(struct k_dirent64, d_name) >= nread)
				return;
			d = (struct k_dirent64 *)(dbuf + pos);
			name = d->d_name;

			if (d->d_reclen == 0U || pos + (long)d->d_reclen > nread)
				return;
			pos += d->d_reclen;

			if ((name[0] == '.' && name[1] == '\0') ||
			    (name[0] == '.' && name[1] == '.' && name[2] == '\0'))
				continue;
			if (depth == 0 && c_strcmp(name, "newroot") == 0)
				continue;

			if (sys_fstatat64(dirfd, name, &st, AT_SYMLINK_NOFOLLOW) != 0)
				continue;
			if (st.st_dev != root_dev)
				continue;

			if (S_ISDIR(st.st_mode)) {
				int subfd = (int)sys_openat(dirfd, name,
					O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC, 0);
				if (subfd >= 0) {
					clean_initramfs_dir(subfd, root_dev, depth + 1);
					sys_close(subfd);
				}
				(void)sys_unlinkat(dirfd, name, AT_REMOVEDIR);
			} else {
				(void)sys_unlinkat(dirfd, name, 0);
			}
		}
	}
}
#endif

static uint32_t parse_u32_default(const char *s, uint32_t def)
{
	uint32_t v = 0U;
	size_t i = 0U;

	if (!s || s[0] == '\0')
		return def;
	while (s[i] != '\0') {
		if (s[i] < '0' || s[i] > '9')
			return def;
		v = v * 10U + (uint32_t)(s[i] - '0');
		i++;
	}
	return v;
}

static int slot_init_run(void)
{
	const char *env_tm = sys_getenv("MZD_SLOT_INIT_TEST_MODE");
	const char *cmdline_path = sys_getenv("MZD_SLOT_PROC_CMDLINE");
	const char *p4_dev = sys_getenv("MZD_SLOT_P4_DEV");
	const char *run_boot = sys_getenv("MZD_SLOT_RUN_BOOT");
	const char *p4_mnt_env = sys_getenv("MZD_SLOT_P4_MNT");
	const char *wait_ticks_env = sys_getenv("MZD_SLOT_WAIT_TICKS");

	char run_boot_buf[192];
	char p4_mnt_buf[224];
	char rootfs_path[256];
	char init_cand[288];
	char meta_path[256];
	char booted_tmp[256];
	char booted_dst[256];
	char target[16];
	char s1_ver[64];
	struct os_meta meta;
	const char *init_rel = NULL;
	stat_t st;
	int fd;

	g_test_mode = (env_tm && c_strcmp(env_tm, "1") == 0) ? 1 : 0;
	if (!cmdline_path || cmdline_path[0] == '\0')
		cmdline_path = "/proc/cmdline";
	if (!p4_dev || p4_dev[0] == '\0')
		p4_dev = "/dev/mmcblk0p4";
	if (!run_boot || run_boot[0] == '\0')
		run_boot = "/run/mzd-boot";
	c_strlcpy(run_boot_buf, run_boot, sizeof(run_boot_buf));
	if (p4_mnt_env && p4_mnt_env[0] != '\0') {
		c_strlcpy(p4_mnt_buf, p4_mnt_env, sizeof(p4_mnt_buf));
	} else {
		if (path_join2(p4_mnt_buf, sizeof(p4_mnt_buf), run_boot_buf, "/p4-root") != 0)
			slot_fail("p4_mnt path overflow");
	}
	g_p4_mnt = p4_mnt_buf;

#ifdef MZD_SLOT_INIT_FREESTANDING
	if (!g_test_mode) {
		if (sys_faccessat(AT_FDCWD, "/proc/mounts", R_OK) != 0)
			(void)sys_mount("proc", "/proc", "proc", 0, NULL);
		emit_boot_stage("init_start");
		if (!is_mounted("/sys"))
			(void)sys_mount("sysfs", "/sys", "sysfs", 0, NULL);
		if (!is_mounted("/dev"))
			(void)sys_mount("devtmpfs", "/dev", "devtmpfs", 0, NULL);
		(void)mkdir_p("/run", 0755U);
		(void)mkdir_p("/newroot", 0755U);
		if (!is_mounted("/run"))
			(void)sys_mount("tmpfs", "/run", "tmpfs", 0, "size=32M,mode=0755");
	}
#else
	if (!g_test_mode)
		emit_boot_stage("init_start");
#endif

	parse_cmdline_tokens(cmdline_path, target, sizeof(target), s1_ver, sizeof(s1_ver));

	/* 0 ms fast path when /dev/mmcblk0p4 is already present; else 5 ms poll up to 3 s. */
	if (!dev_ready(p4_dev)) {
		uint32_t max_ticks = parse_u32_default(wait_ticks_env, 600U);
		uint32_t t;
		int found = 0;

		for (t = 0; t < max_ticks; t++) {
			if (dev_ready(p4_dev)) {
				found = 1;
				break;
			}
			if (t == 200U && !g_test_mode)
				pulse_wdi_once();
			if (!g_test_mode)
				sys_usleep(5000U);
		}
		if (!found)
			slot_fail("stage1 eMMC data device unavailable (/dev/mmcblk0p4)");
	}

	if (mkdir_p(run_boot_buf, 0755U) != 0 || mkdir_p(p4_mnt_buf, 0700U) != 0)
		slot_fail("mkdir p4-root failed");
	(void)sys_chmod(p4_mnt_buf, 0700U);

#ifdef MZD_SLOT_INIT_FREESTANDING
	if (!g_test_mode) {
		unsigned long ro_flags = MS_RDONLY | MS_NOATIME | MS_NODIRATIME |
					 MS_NOSUID | MS_NODEV;
		if (sys_mount(p4_dev, p4_mnt_buf, "ext4", ro_flags, NULL) != 0)
			slot_fail("stage1 mount RO /dev/mmcblk0p4 -> /run/mzd-boot/p4-root failed");
	}
#endif

	if (path_join2(rootfs_path, sizeof(rootfs_path), p4_mnt_buf, "/mzd-boot/os/rootfs") != 0)
		slot_fail("rootfs path overflow");
	if (sys_lstat64(rootfs_path, &st) != 0 || S_ISLNK(st.st_mode) || !S_ISDIR(st.st_mode))
		slot_fail("stage1 missing OS rootfs");

	{
		static const char *const cands[2] = { "/sbin/init", "/init" };
		int i;

		for (i = 0; i < 2; i++) {
			if (path_join2(init_cand, sizeof(init_cand), rootfs_path, cands[i]) != 0)
				continue;
			if (sys_lstat64(init_cand, &st) == 0 && !S_ISLNK(st.st_mode) &&
			    S_ISREG(st.st_mode) &&
			    sys_faccessat(AT_FDCWD, init_cand, X_OK) == 0) {
				init_rel = cands[i];
				break;
			}
		}
	}
	if (!init_rel)
		slot_fail("stage1 missing executable init under OS rootfs");

	if (path_join2(meta_path, sizeof(meta_path), p4_mnt_buf, "/mzd-boot/os/meta.toml") != 0)
		slot_fail("meta.toml path overflow");
	parse_meta_toml(meta_path, &meta);

	write_str(1, "PATH_A_DISPATCH: action=stage1_boot_os target=");
	write_str(1, target);
	write_str(1, " stage1_ver=");
	write_str(1, s1_ver);
	write_str(1, " mode=switch_root rootfs=");
	write_str(1, rootfs_path);
	write_str(1, " init=");
	write_str(1, init_rel);
	write_str(1, " os=");
	write_str(1, meta.name);
	write_str(1, "\n");

	if (path_join2(booted_tmp, sizeof(booted_tmp), run_boot_buf, "/p3-booted.tmp") != 0 ||
	    path_join2(booted_dst, sizeof(booted_dst), run_boot_buf, "/p3-booted") != 0)
		slot_fail("p3-booted path overflow");
	(void)sys_unlink(booted_tmp);
	fd = (int)sys_open(booted_tmp, O_WRONLY | O_CREAT | O_TRUNC | O_NOFOLLOW | O_CLOEXEC, 0644U);
	if (fd < 0)
		slot_fail("failed opening p3-booted.tmp");
	{
		int werr = 0;

		werr |= write_str_checked(fd, "target=");
		werr |= write_str_checked(fd, target);
		werr |= write_str_checked(fd, "\n");
		if (meta.id[0] != '\0') {
			werr |= write_str_checked(fd, "OS_ID=");
			werr |= write_str_checked(fd, meta.id);
			werr |= write_str_checked(fd, "\n");
		}
		if (meta.version[0] != '\0') {
			werr |= write_str_checked(fd, "OS_VERSION=");
			werr |= write_str_checked(fd, meta.version);
			werr |= write_str_checked(fd, "\n");
		}
		if (meta.rootfs_sha[0] != '\0') {
			werr |= write_str_checked(fd, "ROOTFS_TAR_SHA256=");
			werr |= write_str_checked(fd, meta.rootfs_sha);
			werr |= write_str_checked(fd, "\n");
		}
		sys_close(fd);
		if (werr != 0) {
			(void)sys_unlink(booted_tmp);
			slot_fail("failed writing p3-booted.tmp");
		}
	}
	if (sys_rename(booted_tmp, booted_dst) != 0)
		slot_fail("failed renaming p3-booted.tmp -> p3-booted");

	if (g_test_mode)
		return 0;

#ifdef MZD_SLOT_INIT_FREESTANDING
	{
		struct stat64 root_st;
		unsigned long bind_ro_flags = MS_REMOUNT | MS_BIND | MS_RDONLY |
					      MS_NOATIME | MS_NODIRATIME |
					      MS_NOSUID | MS_NODEV;
		int old_root_fd = -1;
		int have_old_root = 0;
		char *argv_exec[2];
		char *envp_exec[4];

		if (sys_mount(rootfs_path, "/newroot", NULL, MS_BIND, NULL) != 0 ||
		    sys_mount(NULL, "/newroot", NULL, bind_ro_flags, NULL) != 0)
			slot_fail("bind-mount RO /newroot from OS rootfs failed");

		/* Keep /run/mzd-boot/p4-root mounted across MS_MOVE /run -> /newroot/run! */
		if (sys_mount("/proc", "/newroot/proc", NULL, MS_MOVE, NULL) != 0)
			(void)sys_umount2("/proc", 0);
		if (sys_mount("/sys", "/newroot/sys", NULL, MS_MOVE, NULL) != 0)
			(void)sys_umount2("/sys", 0);
		if (sys_mount("/run", "/newroot/run", NULL, MS_MOVE, NULL) != 0)
			slot_fail("MS_MOVE /run -> /newroot/run failed");
		if (sys_mount("/dev", "/newroot/dev", NULL, MS_MOVE, NULL) != 0)
			(void)sys_umount2("/dev", 0);

		/*
		 * Capture an open directory FD + st_dev of the old initramfs root
		 * BEFORE pivoting, then perform `MS_MOVE /newroot -> /` + `chroot(".")`
		 * FIRST so kernel `request_firmware()` (e.g. `hci-ti` loading
		 * `TIInit_10.6.15.bts` at ~0.275 s) transitions atomically from initramfs
		 * `/lib/firmware` to `/newroot/lib/firmware` with zero `-ENOENT` window.
		 */
		if (sys_lstat64("/", &root_st) == 0) {
			old_root_fd = (int)sys_open("/", O_RDONLY | O_DIRECTORY | O_CLOEXEC, 0);
			if (old_root_fd >= 0)
				have_old_root = 1;
		}

		if (sys_chdir("/newroot") != 0 ||
		    sys_mount(".", "/", NULL, MS_MOVE, NULL) != 0 ||
		    sys_chroot(".") != 0 ||
		    sys_chdir("/") != 0) {
			if (old_root_fd >= 0)
				sys_close(old_root_fd);
			slot_fail("switch_root pivot to /newroot failed");
		}

		if (have_old_root) {
			clean_initramfs_dir(old_root_fd, root_st.st_dev, 0);
			sys_close(old_root_fd);
		}

		argv_exec[0] = (char *)init_rel;
		argv_exec[1] = NULL;
		envp_exec[0] = "HOME=/";
		envp_exec[1] = "TERM=linux";
		envp_exec[2] = "PATH=/bin:/sbin:/usr/bin:/usr/sbin";
		envp_exec[3] = NULL;

		(void)sys_execve(init_rel, argv_exec, envp_exec);
		slot_fail("execve OS init after switch_root failed");
	}
#endif
	return 0;
}

#ifdef MZD_SLOT_INIT_FREESTANDING
/*
 * Naked ARM EABI entry point: kernel places argc/argv/envp on an 8-byte aligned
 * stack; ensure SP is 8-byte aligned and branch into C entry `slot_init_main`.
 */
__attribute__((used, noreturn)) static void slot_init_main(void)
{
	int rc = slot_init_run();
	sys_exit(rc);
}

__attribute__((naked, noreturn)) void _start(void)
{
	__asm__ volatile(
		"mov fp, #0\n"
		"mov lr, #0\n"
		"mov r0, sp\n"
		"bic r0, r0, #7\n"
		"mov sp, r0\n"
		"b slot_init_main\n"
	);
}
#else
int main(void)
{
	return slot_init_run();
}
#endif
