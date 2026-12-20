/* SPDX-License-Identifier: GPL-3.0-or-later */
/*
 * mzd-cam — ADV7182 -> IPU2 CSI1 -> [IPU2 VDIC 60p ->] IC_PRP -> IC_PRPVF -> Zero-Copy RG16 DMABUF
 * (/run/mzd/camera.sock L1 server) with seamless 2-slot RGB565 SHM fallback (/run/mzd/camera.shm)
 *
 * Zero-copy hardware pipeline (verified on live Mazda i.MX6Q + Mesa Etnaviv GC2000):
 *   - Inspects ipu2_ic_prpvf:0 active sink pad via VIDIOC_SUBDEV_G_FMT (NEVER modifies pad 0 sink,
 *     preserving 100% of the CSI->IC / CSI->VDIC hardware rolling-shutter fix):
 *       * VDIC 60p mode (`ipu2_ic_prpvf:0` field == V4L2_FIELD_NONE): IPU2 VDIC direct hardware
 *         deinterlacer (`HIGH_MOTION`, 4-tap vertical filter, zero comb, zero CPU/GPU cost) feeds
 *         59.94 fps progressive frames; configures `ipu2_ic_prpvf:1` and `/dev/video6` with
 *         `V4L2_FIELD_NONE` and 6 CMA DMABUFs (`max_daemon_held = 4`) for drop-free 60 Hz VSYNC.
 *       * Weave 30i fallback (`ipu2_ic_prpvf:0` field == V4L2_FIELD_SEQ_BT or unavailable):
 *         configures `ipu2_ic_prpvf:1` with `V4L2_FIELD_SEQ_BT`, `/dev/video6` with
 *         `V4L2_FIELD_INTERLACED_BT` (field=9), and 4 CMA DMABUFs (exact Drive #9a contract).
 *   - Configures ipu2_ic_prpvf:1 source to MEDIA_BUS_FMT_ARGB8888_1X32 / 800x480 via
 *     VIDIOC_SUBDEV_S_FMT so IPU2 IC performs BT.601 YUV->RGB CSC and 720->800 horizontal
 *     bilinear upscale in hardware for free (1:1 vertical so zero field bleed).
 *   - Captures 800x480 V4L2_PIX_FMT_RGB565 (DRM 'RG16', bpl=1600, 768,000 B) on /dev/video6,
 *     exports CMA buffers ONCE via VIDIOC_EXPBUF(O_RDWR | O_CLOEXEC), and sends them via
 *     SCM_RIGHTS (REGISTER_BUFFERS_V2) over /run/mzd/camera.sock for 0% CPU pixel copy
 *     into the Layer-1 display consumer's GL_TEXTURE_2D reverse backdrop!
 *   - Fail-safe runtime recovery: if VDIC 60p fails VIDIOC_STREAMON or fails to deliver its first
 *     frame within 2500 ms, closes /dev/video6, re-wires the media graph to weave_30i via
 *     lib-runtime.sh, and exits 1 so supervise.sh immediately recovers proven 30i Reverse video.
 *   - If ipu2_ic_prpvf:1 RGB565 setup or VIDIOC_EXPBUF fails, transparently reverts pad 1 to
 *     AYUV8_1X32/720x480 and runs the 720x480 UYVY -> RGB565 ping-pong SHM path; if camera.sock
 *     is temporarily disconnected while capturing 800x480 RGB565, downsamples 800->720 RGB565 into
 *     ping-pong SHM with zero stream restarts while retrying connect() every 250 ms.
 *
 * Eliminates the i.MX6Q IPUv3 CSI + ADV718x free-run -> live NTSC-M vertical
 * rolling-shutter erratum unconditionally via CSI -> IC hardware framing plus
 * clean driver/userspace separation:
 *   1. ADV7182 differential CVBS (0x00=0x0E, 0x52..0x60=0xB0), exact Stock
 *      Mazda 74.00.324A BT.656-4 (0x04=0xD5, 0x31=0x02 NEWAVMODE=0, 0xE5=0x25,
 *      0xE6=0x4F), pure black free-run (0x0C=0x02, 0x0D=0x88), and 1x drive
 *      strength (0xF4=0x00) are owned exclusively by the kernel adv7180 driver
 *      (patch 0012 + DTS). This daemon performs ZERO raw I2C writes (never
 *      glitches BT.656 post-STREAMON and never desyncs state->register_page).
 *   2. Read-only polls ADV7182 STATUS1 (0x10 bit 0 = IN_LOCK) & STATUS3
 *      (0x13 bit 4 = FREE_RUN_ACT) over /dev/i2c-1 (0x20, registers 0x00..0x3F
 *      are page-mirrored so 0x0E is never touched) while Reverse is active:
 *      publishes camera_signal_state in ProjectionHeader.reserved[2] AND in
 *      PRESENT word 4 (0x200 | sig_state) (0=legacy, 1=warming_up/unlocked,
 *      2=hardware_locked_ready) and runs a 1-shot VIDIOC_STREAMOFF -> re-QBUF
 *      -> VIDIOC_STREAMON V-sync snap + 2-frame transient drop on the first
 *      hardware lock of each Reverse session.
 *   3. Enables V4L2_CID_ADV_FAST_SWITCH=1 and i.MX6Q Frame Interval Monitor
 *      (V4L2_CID_IMX_FIM_*) with automatic V4L2 subdev fallback for MC-centric
 *      /dev/video6 (adv7182/adv7180 subdev for Fast Switch, ipu2_csi1 subdev
 *      for FIM when active) and non-blocking POLLPRI event drain (plus
 *      V4L2_BUF_FLAG_ERROR recovery), emitting zero spurious warnings.
 *
 * Copyright (C) 2026 Greenlight OS Contributors
 */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#ifndef _POSIX_C_SOURCE
#define _POSIX_C_SOURCE 200809L
#endif
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/i2c-dev.h>
#include <linux/i2c.h>
#include <linux/media-bus-format.h>
#include <linux/v4l2-controls.h>
#include <linux/v4l2-subdev.h>
#include <linux/videodev2.h>
#include <poll.h>
#include <signal.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include "cam_dmabuf_ipc.h"
#include "cam_pipeline_mode.h"
#include "cam_resync_policy.h"
#include "cam_shm_rgb565.h"
#include "cam_stream_gate.h"

#if defined(__STDC_VERSION__) && __STDC_VERSION__ >= 201112L
_Static_assert(CAM_V4L2_FIELD_NONE == V4L2_FIELD_NONE, "V4L2_FIELD_NONE ABI mismatch");
_Static_assert(CAM_V4L2_FIELD_INTERLACED == V4L2_FIELD_INTERLACED, "V4L2_FIELD_INTERLACED ABI mismatch");
_Static_assert(CAM_V4L2_FIELD_SEQ_TB == V4L2_FIELD_SEQ_TB, "V4L2_FIELD_SEQ_TB ABI mismatch");
_Static_assert(CAM_V4L2_FIELD_SEQ_BT == V4L2_FIELD_SEQ_BT, "V4L2_FIELD_SEQ_BT ABI mismatch");
_Static_assert(CAM_V4L2_FIELD_INTERLACED_BT == V4L2_FIELD_INTERLACED_BT, "V4L2_FIELD_INTERLACED_BT ABI mismatch");
_Static_assert(CAM_V4L2_CID_DEINTERLACING_MODE == V4L2_CID_DEINTERLACING_MODE, "V4L2_CID_DEINTERLACING_MODE ABI mismatch");
#endif

#ifndef MEDIA_BUS_FMT_ARGB8888_1X32
#define MEDIA_BUS_FMT_ARGB8888_1X32 0x100du
#endif
#ifndef MEDIA_BUS_FMT_AYUV8_1X32
#define MEDIA_BUS_FMT_AYUV8_1X32 0x2017u
#endif

#define SHM_PATH "/run/mzd/camera.shm"
#define DEFAULT_DEV "/dev/video6"
#define V4L2_SYSFS_CLASS_DIR "/sys/class/video4linux"
#define ADV7182_I2C_DEV "/dev/i2c-1"
#define ADV7182_I2C_ADDR 0x20u
#define REQ_SRC_W 720u
#define REQ_SRC_H 480u
#define MAX_ROW_BYTES 4096u

/* Linux ADV718x & i.MX6Q Frame Interval Monitor UAPI (v4l2-controls.h / imx-media.h) */
#define MZD_V4L2_CID_ADV_FAST_SWITCH 0x00981970u /* V4L2_CID_USER_ADV7180_BASE + 0x00 */
#define MZD_V4L2_CID_IMX_FIM_ENABLE  0x009819b0u /* V4L2_CID_USER_IMX_BASE + 0 */
#define MZD_V4L2_CID_IMX_FIM_NUM     0x009819b1u /* V4L2_CID_USER_IMX_BASE + 1 */
#define MZD_V4L2_CID_IMX_FIM_TOL_MIN 0x009819b2u /* V4L2_CID_USER_IMX_BASE + 2 */
#define MZD_V4L2_CID_IMX_FIM_TOL_MAX 0x009819b3u /* V4L2_CID_USER_IMX_BASE + 3 */
#define MZD_V4L2_CID_IMX_FIM_SKIP    0x009819b4u /* V4L2_CID_USER_IMX_BASE + 4 */
#define MZD_V4L2_EVENT_IMX_FIM_ERR   0x08000001u /* V4L2_EVENT_PRIVATE_START + 1 */

/* ProjectionHeader.reserved[2] camera_signal_state contract (mzd-cam -> mzdd) */
#define CAM_SIGNAL_LEGACY  0u
#define CAM_SIGNAL_WARMING 1u
#define CAM_SIGNAL_LOCKED  2u

static volatile sig_atomic_t g_stop = 0;

/* L1-cached row buffers: single burst read from uncached CMA DMA + burst row write into inactive SHM slot */
static uint8_t line_buf[MAX_ROW_BYTES];
static uint16_t line_rgb565[CAM_MAX_WIDTH];
static CamYuvLut g_yuv_lut;

static void on_sig(int sig) {
    (void)sig;
    g_stop = 1;
}

static int xioctl(int fd, unsigned long req, void *arg) {
    int r;
    do {
        r = ioctl(fd, req, arg);
    } while (r == -1 && errno == EINTR);
    return r;
}

static uint64_t mono_ms(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) {
        return 0;
    }
    return (uint64_t)ts.tv_sec * 1000u + (uint64_t)(ts.tv_nsec / 1000000L);
}

static void cam_log(const char *fmt, ...) __attribute__((format(printf, 1, 2)));
static void cam_log(const char *fmt, ...) {
    char msg[512];
    va_list ap;
    va_start(ap, fmt);
    vsnprintf(msg, sizeof(msg), fmt, ap);
    va_end(ap);

    uint64_t ms = mono_ms();
    fprintf(stderr, "[%llu.%03llu] %s",
            (unsigned long long)(ms / 1000u),
            (unsigned long long)(ms % 1000u),
            msg);
}

static int adv7182_open_i2c(void) {
    int i2c_fd = open(ADV7182_I2C_DEV, O_RDWR);
    if (i2c_fd < 0) {
        cam_log("V4L2_CAM_WARN: open %s failed (%s); legacy mode (reserved[2]=0)\n",
                ADV7182_I2C_DEV, strerror(errno));
        return -1;
    }
    if (ioctl(i2c_fd, I2C_SLAVE_FORCE, ADV7182_I2C_ADDR) < 0) {
        cam_log("V4L2_CAM_WARN: I2C_SLAVE_FORCE 0x%02x failed (%s); legacy mode\n",
                ADV7182_I2C_ADDR, strerror(errno));
        close(i2c_fd);
        return -1;
    }
    return i2c_fd;
}

/* Strictly read-only register read (used ONLY for page-mirrored STATUS1 0x10 & STATUS3 0x13).
 * Never writes register 0x0E or any control register so kernel adv7180 state->register_page
 * and BT.656 timing remain 100% undisturbed. */
static int adv7182_read_reg(int i2c_fd, uint8_t reg, uint8_t *val) {
    if (i2c_fd < 0 || val == NULL) {
        return -1;
    }
    uint8_t r = reg;
    uint8_t v = 0;
    struct i2c_msg msgs[2];
    memset(msgs, 0, sizeof(msgs));
    msgs[0].addr = ADV7182_I2C_ADDR;
    msgs[0].flags = 0;
    msgs[0].len = 1;
    msgs[0].buf = &r;
    msgs[1].addr = ADV7182_I2C_ADDR;
    msgs[1].flags = I2C_M_RD;
    msgs[1].len = 1;
    msgs[1].buf = &v;

    struct i2c_rdwr_ioctl_data data;
    data.msgs = msgs;
    data.nmsgs = 2;
    if (xioctl(i2c_fd, I2C_RDWR, &data) < 0) {
        return -1;
    }
    *val = v;
    return 0;
}

static int is_v4l_subdev_entry(const char *name) {
    if (name == NULL || strncmp(name, "v4l-subdev", 10) != 0 || name[10] == '\0') {
        return 0;
    }
    for (const char *p = name + 10; *p != '\0'; p++) {
        if (*p < '0' || *p > '9') {
            return 0;
        }
    }
    return 1;
}

static int open_v4l_subdev_by_names(const char *const *targets, size_t n_targets,
                                    char *out_dev, size_t out_cap) {
    DIR *dir = opendir(V4L2_SYSFS_CLASS_DIR);
    if (dir == NULL) {
        return -1;
    }
    int found_fd = -1;
    struct dirent *ent;
    while ((ent = readdir(dir)) != NULL) {
        if (!is_v4l_subdev_entry(ent->d_name)) {
            continue;
        }
        char name_path[128];
        int n = snprintf(name_path, sizeof(name_path), "%s/%s/name",
                         V4L2_SYSFS_CLASS_DIR, ent->d_name);
        if (n <= 0 || (size_t)n >= sizeof(name_path)) {
            continue;
        }
        int nfd = open(name_path, O_RDONLY);
        if (nfd < 0) {
            continue;
        }
        char buf[128];
        ssize_t r = read(nfd, buf, sizeof(buf) - 1u);
        close(nfd);
        if (r <= 0) {
            continue;
        }
        buf[r] = '\0';
        while (r > 0 && (buf[r - 1] == '\n' || buf[r - 1] == '\r' || buf[r - 1] == ' ')) {
            buf[--r] = '\0';
        }
        int matched = 0;
        for (size_t i = 0; i < n_targets; i++) {
            if (strcmp(buf, targets[i]) == 0) {
                matched = 1;
                break;
            }
        }
        if (!matched) {
            continue;
        }
        char dev_path[64];
        int dn = snprintf(dev_path, sizeof(dev_path), "/dev/%s", ent->d_name);
        if (dn <= 0 || (size_t)dn >= sizeof(dev_path)) {
            continue;
        }
        int sfd = open(dev_path, O_RDWR | O_NONBLOCK);
        if (sfd >= 0) {
            if (out_dev != NULL && out_cap > 0u) {
                snprintf(out_dev, out_cap, "%s", dev_path);
            }
            found_fd = sfd;
            break;
        }
    }
    closedir(dir);
    return found_fd;
}

static int set_v4l2_ctrl_quiet(int fd, uint32_t id, int32_t value) {
    struct v4l2_control ctrl;
    memset(&ctrl, 0, sizeof(ctrl));
    ctrl.id = id;
    ctrl.value = value;
    return xioctl(fd, VIDIOC_S_CTRL, &ctrl);
}

static int set_v4l2_ctrl(int fd, uint32_t id, int32_t value, const char *name) {
    if (set_v4l2_ctrl_quiet(fd, id, value) < 0) {
        cam_log("V4L2_CAM_WARN: VIDIOC_S_CTRL %s (0x%08x=%d) unavailable (%s)\n",
                name, id, value, strerror(errno));
        return -1;
    }
    return 0;
}

static int v4l2_poll_pri_ready(void *ctx) {
    int fd = *(const int *)ctx;
    struct pollfd pfd;
    pfd.fd = fd;
    pfd.events = POLLPRI;
    pfd.revents = 0;
    int pr;
    do {
        pr = poll(&pfd, 1, 0);
    } while (pr < 0 && errno == EINTR);
    return (pr > 0 && (pfd.revents & POLLPRI) != 0) ? 1 : 0;
}

static int v4l2_dqevent_once(void *ctx, uint32_t *out_type, uint32_t *out_pending) {
    int fd = *(const int *)ctx;
    struct v4l2_event ev;
    memset(&ev, 0, sizeof(ev));
    if (xioctl(fd, VIDIOC_DQEVENT, &ev) < 0) {
        if (errno == ENOENT || errno == EAGAIN || errno == EWOULDBLOCK) {
            return -1;
        }
        return -1;
    }
    *out_type = ev.type;
    *out_pending = ev.pending;
    return 0;
}

static int drain_fim_events(int fd) {
    return cam_drain_events_nonblocking(
        v4l2_poll_pri_ready, v4l2_dqevent_once, &fd, MZD_V4L2_EVENT_IMX_FIM_ERR);
}

/* Returns 1 if ADV7182 has live locked video (IN_LOCK=1 && FREE_RUN_ACT=0), 0 if unlocked/free-run, -1 on I2C err */
static int adv7182_poll_hw_lock(int i2c_fd, uint8_t *out_s1, uint8_t *out_s3) {
    uint8_t s1 = 0, s3 = 0;
    if (adv7182_read_reg(i2c_fd, 0x10u, &s1) < 0 || adv7182_read_reg(i2c_fd, 0x13u, &s3) < 0) {
        return -1;
    }
    if (out_s1 != NULL) {
        *out_s1 = s1;
    }
    if (out_s3 != NULL) {
        *out_s3 = s3;
    }
    return ((s1 & 0x01u) != 0u && (s3 & 0x10u) == 0u) ? 1 : 0;
}

static int restart_stream(int fd, unsigned nbufs, const char *reason) {
    enum v4l2_buf_type type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
    if (xioctl(fd, VIDIOC_STREAMOFF, &type) < 0) {
        cam_log("V4L2_CAM_ERR: restart(%s) VIDIOC_STREAMOFF failed: %s\n",
                reason, strerror(errno));
        return -1;
    }
    for (unsigned i = 0; i < nbufs; i++) {
        struct v4l2_buffer b;
        memset(&b, 0, sizeof(b));
        b.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        b.memory = V4L2_MEMORY_MMAP;
        b.index = i;
        if (xioctl(fd, VIDIOC_QBUF, &b) < 0) {
            cam_log("V4L2_CAM_ERR: restart(%s) VIDIOC_QBUF[%u] failed: %s\n",
                    reason, i, strerror(errno));
            return -1;
        }
    }
    if (xioctl(fd, VIDIOC_STREAMON, &type) < 0) {
        cam_log("V4L2_CAM_ERR: restart(%s) VIDIOC_STREAMON failed: %s\n",
                reason, strerror(errno));
        return -1;
    }
    (void)drain_fim_events(fd);
    cam_log("V4L2_CAM_RESYNC: reason=%s bufs=%u\n", reason, nbufs);
    return 0;
}

/* Query ipu2_ic_prpvf:0 active sink pad field (read-only) to auto-detect IPU2 VDIC 60p
 * progressive (`V4L2_FIELD_NONE`) vs direct CSI weave 30i (`V4L2_FIELD_SEQ_BT`). */
static int get_prpvf_sink_pad_field(uint32_t *out_field, char *out_dev, size_t out_cap) {
    static const char *const prpvf_names[] = { "ipu2_ic_prpvf" };
    int sfd = open_v4l_subdev_by_names(prpvf_names, 1u, out_dev, out_cap);
    if (sfd < 0) {
        return -1;
    }
    struct v4l2_subdev_format sfmt;
    memset(&sfmt, 0, sizeof(sfmt));
    sfmt.which = V4L2_SUBDEV_FORMAT_ACTIVE;
    sfmt.pad = 0u;
    int rc = xioctl(sfd, VIDIOC_SUBDEV_G_FMT, &sfmt);
    close(sfd);
    if (rc < 0) {
        return -1;
    }
    if (out_field != NULL) {
        *out_field = sfmt.format.field;
    }
    return 0;
}

/* Defensively assert V4L2_CID_DEINTERLACING_MODE = HIGH_MOTION (3) on ipu2_vdic subdev,
 * which is required by Linux imx-media-vdic direct CSI->VDIC link_validate(). */
static void assert_vdic_high_motion(void) {
    static const char *const vdic_names[] = { "ipu2_vdic" };
    char vdic_sd_path[64] = "";
    int vfd = open_v4l_subdev_by_names(vdic_names, 1u, vdic_sd_path, sizeof(vdic_sd_path));
    if (vfd < 0) {
        return;
    }
    if (set_v4l2_ctrl_quiet(vfd, CAM_V4L2_CID_DEINTERLACING_MODE, CAM_VDIC_MOTION_HIGH) == 0) {
        cam_log("V4L2_CAM_VDIC: subdev=%s motion=high_motion_60p\n", vdic_sd_path);
    } else {
        cam_log("V4L2_CAM_WARN: ipu2_vdic V4L2_CID_DEINTERLACING_MODE=HIGH_MOTION skipped (%s)\n",
                strerror(errno));
    }
    close(vfd);
}

/* Runtime fail-safe fallback: switch the media-controller graph back to the proven Drive #6..#9a
 * weave_30i pipeline via fixed-argv execv("/bin/sh", ...) (zero user input, zero system()).
 * Caller MUST close /dev/video6 BEFORE calling so media-ctl never hits -EBUSY. */
static void trigger_vdic_weave_fallback(const char *reason) {
    cam_log("V4L2_CAM_VDIC_FALLBACK: reason=%s -> switching media graph to weave_30i\n",
            (reason != NULL) ? reason : "unknown");
    const char *no_auto = getenv("MZD_CAM_NO_AUTO_FALLBACK");
    if (no_auto != NULL && strcmp(no_auto, "1") == 0) {
        return;
    }
    char cmd_mzd[] =
        ". /etc/mzd/init/lib-runtime.sh && configure_camera_media_pipeline weave /usr/bin/media-ctl /run/mzd-init/camera-pipeline-mode";
    if (access("/etc/mzd/init/lib-runtime.sh", R_OK) != 0) {
        return;
    }
    char *fallback_cmd = cmd_mzd;
    pid_t pid = fork();
    if (pid == 0) {
        char sh_path[] = "/bin/sh";
        char sh_flag[] = "-c";
        char *const sh_argv[] = {
            sh_path,
            sh_flag,
            fallback_cmd,
            NULL
        };
        execv("/bin/sh", sh_argv);
        _exit(127);
    }
    if (pid > 0) {
        int status = 0;
        while (waitpid(pid, &status, 0) < 0 && errno == EINTR) {
            /* retry */
        }
    }
}

/* Configure ONLY ipu2_ic_prpvf:1 source pad (NEVER touch pad 0 sink, which stays
 * configured by /init to preserve the CSI->VDIC / CSI->IC rolling-shutter fix!). */
static int set_prpvf_source_pad_fmt(
    uint32_t code, uint32_t width, uint32_t height, uint32_t field, char *out_dev, size_t out_cap)
{
    static const char *const prpvf_names[] = { "ipu2_ic_prpvf" };
    int sfd = open_v4l_subdev_by_names(prpvf_names, 1u, out_dev, out_cap);
    if (sfd < 0) {
        return -1;
    }
    struct v4l2_subdev_format sfmt;
    memset(&sfmt, 0, sizeof(sfmt));
    sfmt.which = V4L2_SUBDEV_FORMAT_ACTIVE;
    sfmt.pad = 1u;
    sfmt.format.width = width;
    sfmt.format.height = height;
    sfmt.format.code = code;
    sfmt.format.field = field;
    int rc = xioctl(sfd, VIDIOC_SUBDEV_S_FMT, &sfmt);
    close(sfd);
    if (rc < 0) {
        return -1;
    }
    if (sfmt.format.code != code || sfmt.format.width != width || sfmt.format.height != height) {
        return -1;
    }
    if (field == V4L2_FIELD_NONE && sfmt.format.field != V4L2_FIELD_NONE) {
        return -1;
    }
    return 0;
}

static int cam_qbuf_idx(int v4l2_fd, uint32_t idx) {
    struct v4l2_buffer b;
    memset(&b, 0, sizeof(b));
    b.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
    b.memory = V4L2_MEMORY_MMAP;
    b.index = idx;
    return xioctl(v4l2_fd, VIDIOC_QBUF, &b);
}

/* Read-only /run/mzd/state.shm seqlock reader so mzd-cam wakes on MZD_FLAG_REVERSE_ACTIVE
 * immediately even before CamDemandDriver updates /run/mzd/camera.shm (tracks inode across
 * mzdd restarts and rejects symlinks via O_NOFOLLOW + lstat). */
typedef struct {
    const char *path;
    const volatile CamStateShmPrefix *map;
    size_t map_len;
    dev_t dev;
    ino_t ino;
    uint64_t last_check_ms;
} CamStateShmReader;

static void cam_state_shm_init(CamStateShmReader *r, const char *path) {
    memset(r, 0, sizeof(*r));
    r->path = path;
}

static void cam_state_shm_close(CamStateShmReader *r) {
    if (r->map != NULL) {
        munmap((void *)(uintptr_t)r->map, r->map_len);
        r->map = NULL;
        r->map_len = 0u;
        r->dev = 0;
        r->ino = 0;
    }
}

static int cam_state_shm_sync_and_read_reverse(CamStateShmReader *r, uint64_t now_ms) {
    if (r->path == NULL || r->path[0] == '\0') {
        return 0;
    }
    uint64_t check_interval = (r->map != NULL) ? 500u : 250u;
    if (r->last_check_ms == 0u || now_ms < r->last_check_ms || (now_ms - r->last_check_ms) >= check_interval) {
        r->last_check_ms = now_ms;
        struct stat st;
        if (lstat(r->path, &st) == 0 && S_ISREG(st.st_mode) && st.st_size >= (off_t)CAM_STATE_SHM_SIZE) {
            if (r->map != NULL && (st.st_dev != r->dev || st.st_ino != r->ino)) {
                cam_state_shm_close(r);
            }
            if (r->map == NULL) {
                int sfd = open(r->path, O_RDONLY | O_NOFOLLOW | O_CLOEXEC);
                if (sfd >= 0) {
                    struct stat fst;
                    if (fstat(sfd, &fst) == 0
                        && S_ISREG(fst.st_mode)
                        && fst.st_size >= (off_t)CAM_STATE_SHM_SIZE) {
                        void *p = mmap(NULL, CAM_STATE_SHM_SIZE, PROT_READ, MAP_SHARED, sfd, 0);
                        if (p != MAP_FAILED) {
                            r->map = (const volatile CamStateShmPrefix *)p;
                            r->map_len = CAM_STATE_SHM_SIZE;
                            r->dev = fst.st_dev;
                            r->ino = fst.st_ino;
                        }
                    }
                    close(sfd);
                }
            }
        } else if (r->map != NULL) {
            cam_state_shm_close(r);
        }
    }
    return cam_state_shm_read_reverse(r->map, r->map_len);
}

static void cam_ipc_disconnect(
    int *ipc_fd, int v4l2_fd, int stream_active, CamDmabufRingState *ring, const char *reason)
{
    if (*ipc_fd >= 0) {
        uint32_t stop_cmd = CAM_IPC_CMD_STOP;
        ssize_t r;
        do {
            r = send(*ipc_fd, &stop_cmd, sizeof(stop_cmd), MSG_DONTWAIT | MSG_NOSIGNAL);
        } while (r < 0 && errno == EINTR);
        (void)r;
        close(*ipc_fd);
        *ipc_fd = -1;
    }
    uint32_t reclaim[CAM_DMABUF_MAX_BUFS];
    uint32_t n = cam_dmabuf_ring_collect_reclaim(ring, reclaim, CAM_DMABUF_MAX_BUFS);
    if (stream_active) {
        for (uint32_t i = 0u; i < n; i++) {
            if (cam_qbuf_idx(v4l2_fd, reclaim[i]) < 0) {
                cam_log("V4L2_CAM_WARN: reclaim VIDIOC_QBUF[%u] failed: %s\n",
                        reclaim[i], strerror(errno));
            }
        }
    }
    cam_log("V4L2_CAM_DMABUF_IPC: disconnected reason=%s reclaimed=%u streaming=%d\n",
            reason, n, stream_active ? 1 : 0);
}

/* Reset camera.sock RIGHT BEFORE restart_stream() (STREAMOFF -> QBUF 0..nbufs -> STREAMON):
 * sends CAM_IPC_CMD_STOP + closes ipc_fd (no per-buf reclaim QBUF because restart_stream QBUFs
 * every buffer). Closing the socket drops all pre-restart in-flight RELEASE frames at the kernel
 * boundary, forces the Layer-1 consumer to clear its camera DMABUFs + signal state so SHM
 * CAM_SIGNAL_WARMING masks the 2 drop frames, and sets last_ipc_try_ms=0 for immediate reconnect. */
static void cam_ipc_reset_for_stream_restart(
    int *ipc_fd, CamDmabufRingState *ring, uint64_t *last_ipc_try_ms, const char *reason)
{
    int had_ipc = (*ipc_fd >= 0);
    if (had_ipc) {
        uint32_t stop_cmd = CAM_IPC_CMD_STOP;
        ssize_t r;
        do {
            r = send(*ipc_fd, &stop_cmd, sizeof(stop_cmd), MSG_DONTWAIT | MSG_NOSIGNAL);
        } while (r < 0 && errno == EINTR);
        (void)r;
        close(*ipc_fd);
        *ipc_fd = -1;
        cam_log("V4L2_CAM_DMABUF_IPC: reset_for_restart reason=%s\n", reason);
    }
    (void)cam_dmabuf_ring_prepare_restart(ring, had_ipc, last_ipc_try_ms);
}

static int cam_ensure_parent_dir(const char *path, mode_t mode) {
    if (path == NULL) {
        return -1;
    }
    const char *slash = strrchr(path, '/');
    if (slash == NULL || slash == path) {
        return 0;
    }
    size_t dir_len = (size_t)(slash - path);
    if (dir_len >= 256u) {
        cam_log("V4L2_CAM_ERR: parent dir path too long for %s\n", path);
        return -1;
    }
    char dir[256];
    memcpy(dir, path, dir_len);
    dir[dir_len] = '\0';

    struct stat st;
    if (lstat(dir, &st) == 0) {
        if (!S_ISDIR(st.st_mode)) {
            cam_log("V4L2_CAM_ERR: parent path %s is not a real directory\n", dir);
            return -1;
        }
        return 0;
    }
    if (errno != ENOENT) {
        cam_log("V4L2_CAM_ERR: lstat %s failed: %s\n", dir, strerror(errno));
        return -1;
    }
    if (mkdir(dir, mode) == 0) {
        return 0;
    }
    if (errno == EEXIST && lstat(dir, &st) == 0 && S_ISDIR(st.st_mode)) {
        return 0;
    }
    cam_log("V4L2_CAM_ERR: parent dir %s invalid or mkdir failed: %s\n", dir, strerror(errno));
    return -1;
}

static int cam_safe_unlink_socket(const char *sock_path) {
    if (sock_path == NULL || sock_path[0] == '\0') {
        return -1;
    }
    struct stat st;
    if (lstat(sock_path, &st) != 0) {
        return (errno == ENOENT) ? 0 : -1;
    }
    if (!S_ISSOCK(st.st_mode)) {
        cam_log("V4L2_CAM_ERR: refusing to unlink non-socket path %s\n", sock_path);
        return -1;
    }
    return unlink(sock_path);
}

static int cam_ipc_probe_existing_server(const char *sock_path) {
    int s = socket(AF_UNIX, SOCK_SEQPACKET | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
    if (s < 0) {
        return 0;
    }
    struct sockaddr_un addr;
    memset(&addr, 0, sizeof(addr));
    addr.sun_family = AF_UNIX;
    if (strlen(sock_path) >= sizeof(addr.sun_path)) {
        close(s);
        return 0;
    }
    strncpy(addr.sun_path, sock_path, sizeof(addr.sun_path) - 1u);
    int alive = (connect(s, (const struct sockaddr *)&addr, sizeof(addr)) == 0);
    close(s);
    return alive;
}

static int cam_ipc_bind_listener(const char *sock_path) {
    if (sock_path == NULL || sock_path[0] == '\0') {
        return -1;
    }
    struct sockaddr_un addr;
    if (strlen(sock_path) >= sizeof(addr.sun_path)) {
        cam_log("V4L2_CAM_ERR: camera socket path too long: %s\n", sock_path);
        return -1;
    }
    if (cam_ensure_parent_dir(sock_path, 0750) != 0) {
        return -1;
    }

    struct stat st;
    if (lstat(sock_path, &st) == 0) {
        if (!S_ISSOCK(st.st_mode)) {
            cam_log("V4L2_CAM_ERR: camera socket path exists and is not a socket: %s\n", sock_path);
            return -1;
        }
        if (cam_ipc_probe_existing_server(sock_path)) {
            cam_log("V4L2_CAM_ERR: camera socket already served by active instance: %s\n", sock_path);
            return -1;
        }
        if (unlink(sock_path) != 0) {
            cam_log("V4L2_CAM_ERR: unlink stale camera socket %s failed: %s\n",
                    sock_path, strerror(errno));
            return -1;
        }
    } else if (errno != ENOENT) {
        cam_log("V4L2_CAM_ERR: lstat camera socket %s failed: %s\n", sock_path, strerror(errno));
        return -1;
    }

    int s = socket(AF_UNIX, SOCK_SEQPACKET | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
    if (s < 0) {
        cam_log("V4L2_CAM_ERR: socket(AF_UNIX, SOCK_SEQPACKET) failed: %s\n", strerror(errno));
        return -1;
    }
    memset(&addr, 0, sizeof(addr));
    addr.sun_family = AF_UNIX;
    strncpy(addr.sun_path, sock_path, sizeof(addr.sun_path) - 1u);
    if (bind(s, (const struct sockaddr *)&addr, sizeof(addr)) != 0) {
        cam_log("V4L2_CAM_ERR: bind(%s) failed: %s\n", sock_path, strerror(errno));
        close(s);
        return -1;
    }
    (void)chmod(sock_path, 0660);
    if (listen(s, 4) != 0) {
        cam_log("V4L2_CAM_ERR: listen(%s) failed: %s\n", sock_path, strerror(errno));
        close(s);
        (void)cam_safe_unlink_socket(sock_path);
        return -1;
    }
    cam_log("V4L2_CAM_DMABUF_IPC: listening sock=%s mode=0660 single_consumer=1\n", sock_path);
    return s;
}

static int cam_ipc_peer_is_dead(int fd) {
    if (fd < 0) {
        return 1;
    }
    struct pollfd pfd;
    pfd.fd = fd;
    pfd.events = POLLIN | POLLHUP | POLLERR;
    pfd.revents = 0;
    int pr;
    do {
        pr = poll(&pfd, 1, 0);
    } while (pr < 0 && errno == EINTR);
    if (pr > 0 && (pfd.revents & (POLLHUP | POLLERR | POLLNVAL)) != 0) {
        return 1;
    }
    uint8_t probe = 0u;
    ssize_t r;
    do {
        r = recv(fd, &probe, sizeof(probe), MSG_PEEK | MSG_DONTWAIT);
    } while (r < 0 && errno == EINTR);
    if (r == 0) {
        return 1;
    }
    if (r < 0 && errno != EAGAIN && errno != EWOULDBLOCK) {
        return 1;
    }
    return 0;
}

static int cam_ipc_send_register_v2(
    int client_fd,
    const int *dmabuf_fds,
    uint32_t nbufs,
    uint32_t width,
    uint32_t height,
    uint32_t stride,
    uint32_t buf_size)
{
    if (client_fd < 0 || nbufs == 0u || nbufs > CAM_DMABUF_MAX_BUFS) {
        return -1;
    }

    CamRegisterBuffersV2Msg reg;
    cam_fill_register_rg16(&reg, nbufs, width, height, stride, buf_size);

    struct iovec iov;
    iov.iov_base = &reg;
    iov.iov_len = sizeof(reg);

    union {
        char buf[CMSG_SPACE(sizeof(int) * CAM_DMABUF_MAX_BUFS)];
        struct cmsghdr align;
    } cbuf;
    memset(&cbuf, 0, sizeof(cbuf));

    struct msghdr msg;
    memset(&msg, 0, sizeof(msg));
    msg.msg_iov = &iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf.buf;
    msg.msg_controllen = CMSG_SPACE(sizeof(int) * nbufs);

    struct cmsghdr *cmsg = CMSG_FIRSTHDR(&msg);
    cmsg->cmsg_level = SOL_SOCKET;
    cmsg->cmsg_type = SCM_RIGHTS;
    cmsg->cmsg_len = CMSG_LEN(sizeof(int) * nbufs);
    memcpy(CMSG_DATA(cmsg), dmabuf_fds, sizeof(int) * nbufs);

    ssize_t sent;
    do {
        sent = sendmsg(client_fd, &msg, MSG_DONTWAIT | MSG_NOSIGNAL);
    } while (sent < 0 && errno == EINTR);
    if (sent != (ssize_t)sizeof(reg)) {
        cam_log("V4L2_CAM_WARN: REGISTER_BUFFERS_V2 sendmsg failed (%s)\n", strerror(errno));
        return -1;
    }
    return 0;
}

/* Drain all pending non-blocking RELEASE(idx) packets from the connected consumer and re-QBUF
 * valid indices. Uses recvmsg(..., MSG_DONTWAIT | MSG_CMSG_CLOEXEC) so unexpected ancillary FDs
 * can never leak across exec. Returns 0 on normal drain, -1 on disconnect (already reclaimed),
 * -2 on fatal QBUF error. */
static int cam_ipc_drain_releases(
    int *ipc_fd, int v4l2_fd, int stream_active, CamDmabufRingState *ring)
{
    while (*ipc_fd >= 0) {
        CamReleaseMsg rel;
        struct iovec iov;
        iov.iov_base = &rel;
        iov.iov_len = sizeof(rel);
        struct msghdr msg;
        memset(&msg, 0, sizeof(msg));
        msg.msg_iov = &iov;
        msg.msg_iovlen = 1;
        ssize_t r = recvmsg(*ipc_fd, &msg, MSG_DONTWAIT | MSG_CMSG_CLOEXEC);
        if (r < 0) {
            if (errno == EINTR) {
                continue;
            }
            if (errno == EAGAIN || errno == EWOULDBLOCK) {
                return 0;
            }
            cam_ipc_disconnect(ipc_fd, v4l2_fd, stream_active, ring, "recv_err");
            return -1;
        }
        if (r == 0) {
            cam_ipc_disconnect(ipc_fd, v4l2_fd, stream_active, ring, "peer_eof");
            return -1;
        }
        if ((size_t)r >= sizeof(rel) && rel.cmd == CAM_IPC_CMD_RELEASE) {
            if (cam_dmabuf_ring_on_release(ring, rel.buf_idx) && stream_active) {
                if (cam_qbuf_idx(v4l2_fd, rel.buf_idx) < 0) {
                    cam_log("V4L2_CAM_ERR: release VIDIOC_QBUF[%u] failed: %s\n",
                            rel.buf_idx, strerror(errno));
                    return -2;
                }
            }
        }
    }
    return 0;
}

/* Accept pending connections on the L1 camera.sock server with fail-closed single-consumer
 * enforcement: reject concurrent newcomers while the active consumer FD is alive; immediately
 * evict & QBUF-reclaim if the prior consumer is dead, then push REGISTER_BUFFERS_V2 (<1 ms).
 * Returns 0 on normal completion, -2 on fatal QBUF error. */
static int cam_ipc_accept_pending(
    int listen_fd,
    int *ipc_fd,
    int v4l2_fd,
    int stream_active,
    CamDmabufRingState *ring,
    const char *sock_path,
    const int *dmabuf_fds,
    uint32_t nbufs,
    uint32_t width,
    uint32_t height,
    uint32_t stride,
    uint32_t buf_size)
{
    if (listen_fd < 0) {
        return 0;
    }
    for (;;) {
        int cfd = accept4(listen_fd, NULL, NULL, SOCK_NONBLOCK | SOCK_CLOEXEC);
        if (cfd < 0) {
            if (errno == EINTR) {
                continue;
            }
            if (errno == EAGAIN || errno == EWOULDBLOCK) {
                return 0;
            }
            cam_log("V4L2_CAM_WARN: accept4(%s) failed: %s\n", sock_path, strerror(errno));
            return 0;
        }

        if (*ipc_fd >= 0) {
            int drain_rc = cam_ipc_drain_releases(ipc_fd, v4l2_fd, stream_active, ring);
            if (drain_rc == -2) {
                close(cfd);
                return -2;
            }
            if (*ipc_fd >= 0 && cam_ipc_peer_is_dead(*ipc_fd)) {
                cam_ipc_disconnect(ipc_fd, v4l2_fd, stream_active, ring, "peer_dead_on_accept");
            }
        }

        if (*ipc_fd >= 0) {
            /* Fail-closed single active consumer: never kick a live Guest mid-Reverse! */
            close(cfd);
            cam_log("V4L2_CAM_DMABUF_IPC: reject_busy sock=%s (active consumer alive)\n", sock_path);
            continue;
        }

        if (cam_ipc_send_register_v2(cfd, dmabuf_fds, nbufs, width, height, stride, buf_size) == 0) {
            *ipc_fd = cfd;
            cam_log("V4L2_CAM_DMABUF_IPC: accepted sock=%s bufs=%u %ux%u stride=%u fourcc=RG16 streaming=%d\n",
                    sock_path, nbufs, width, height, stride, stream_active ? 1 : 0);
        } else {
            close(cfd);
        }
    }
}

/* Send zero-copy PRESENT(buf_idx, seq, fps_x10, 0x200 | sig_state).
 * Returns 1 on sent, 0 on transient EAGAIN, -1 on disconnect (reclaimed). */
static int cam_ipc_send_present(
    int *ipc_fd,
    int v4l2_fd,
    int stream_active,
    CamDmabufRingState *ring,
    uint32_t buf_idx,
    uint32_t seq,
    uint32_t fps_x10,
    uint32_t sig_state)
{
    if (*ipc_fd < 0) {
        return -1;
    }
    CamPresentMsg m;
    m.cmd = CAM_IPC_CMD_PRESENT;
    m.buf_idx = buf_idx;
    m.seq = seq;
    m.fps_x10 = fps_x10;
    m.meta_word = cam_encode_present_signal(sig_state);

    ssize_t r;
    do {
        r = send(*ipc_fd, &m, sizeof(m), MSG_DONTWAIT | MSG_NOSIGNAL);
    } while (r < 0 && errno == EINTR);
    if (r == (ssize_t)sizeof(m)) {
        return 1;
    }
    if (r < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
        return 0;
    }
    cam_ipc_disconnect(ipc_fd, v4l2_fd, stream_active, ring, "send_present_err");
    return -1;
}

static void print_cam_usage(const char *argv0) {
    fprintf(stderr,
            "Usage: %s [--camera-sock <path>] [--dev <v4l2_dev>] [v4l2_dev]\n"
            "  --camera-sock <path>  DMABUF IPC SEQPACKET socket (default: %s)\n"
            "  --dev <v4l2_dev>      V4L2 capture node (default: %s)\n"
            "  -h, --help            Show this help\n",
            argv0, CAM_IPC_SOCK_PATH, DEFAULT_DEV);
}

int main(int argc, char **argv) {
    const char *dev = DEFAULT_DEV;
    const char *cam_sock_cli = NULL;
    for (int i = 1; i < argc; i++) {
        if (strcmp(argv[i], "--camera-sock") == 0) {
            if (i + 1 >= argc || argv[i + 1][0] == '\0') {
                fprintf(stderr, "Missing value for --camera-sock\n");
                print_cam_usage(argv[0]);
                return 64;
            }
            cam_sock_cli = argv[++i];
        } else if (strcmp(argv[i], "--dev") == 0) {
            if (i + 1 >= argc || argv[i + 1][0] == '\0') {
                fprintf(stderr, "Missing value for --dev\n");
                print_cam_usage(argv[0]);
                return 64;
            }
            dev = argv[++i];
        } else if (strcmp(argv[i], "-h") == 0 || strcmp(argv[i], "--help") == 0) {
            print_cam_usage(argv[0]);
            return 0;
        } else if (argv[i][0] != '-') {
            if (argv[i][0] != '\0') {
                dev = argv[i];
            }
        } else {
            fprintf(stderr, "Unknown option: %s\n", argv[i]);
            print_cam_usage(argv[0]);
            return 64;
        }
    }
    setvbuf(stderr, NULL, _IOLBF, 0);
    setvbuf(stdout, NULL, _IOLBF, 0);

    cam_yuv_lut_init(&g_yuv_lut);
    signal(SIGINT, on_sig);
    signal(SIGTERM, on_sig);
    signal(SIGPIPE, SIG_IGN);

    const char *cam_sock_env = getenv("MZD_CAM_SOCK");
    const char *cam_sock_path = (cam_sock_cli != NULL)
        ? cam_sock_cli
        : ((cam_sock_env != NULL && cam_sock_env[0] != '\0') ? cam_sock_env : CAM_IPC_SOCK_PATH);
    const char *no_dmabuf_env = getenv("MZD_CAM_NO_DMABUF");
    int allow_rg16_dmabuf = !(no_dmabuf_env != NULL && strcmp(no_dmabuf_env, "1") == 0);
    const char *no_vdic_env = getenv("MZD_CAM_NO_VDIC");
    int force_no_vdic = (no_vdic_env != NULL && strcmp(no_vdic_env, "1") == 0);

    uint32_t prpvf_sink_field = V4L2_FIELD_ANY;
    char prpvf_sink_dev[64] = "";
    int prpvf_sink_ok = (get_prpvf_sink_pad_field(
        &prpvf_sink_field, prpvf_sink_dev, sizeof(prpvf_sink_dev)) == 0);
    if (force_no_vdic && prpvf_sink_ok && prpvf_sink_field == V4L2_FIELD_NONE) {
        /* Explicit bench A/B override before opening /dev/video6: re-wire graph to weave_30i. */
        trigger_vdic_weave_fallback("env_no_vdic");
        prpvf_sink_ok = (get_prpvf_sink_pad_field(
            &prpvf_sink_field, prpvf_sink_dev, sizeof(prpvf_sink_dev)) == 0);
    }
    CamPipelineMode pipe_mode = cam_pipeline_detect_from_prpvf_sink(
        prpvf_sink_ok, prpvf_sink_field, force_no_vdic);
    CamPipelineConfig pipe_cfg = cam_pipeline_config_for_mode(pipe_mode);
    const char *vdic_fallback_reason = NULL;

    const char *shm_env = getenv("MZD_CAM_SHM");
    const char *shm_path = (shm_env != NULL && shm_env[0] != '\0') ? shm_env : SHM_PATH;
    const char *state_shm_env = getenv("MZD_STATE_SHM");
    const char *state_shm_path = (state_shm_env != NULL && state_shm_env[0] != '\0')
        ? state_shm_env
        : CAM_STATE_SHM_PATH;
    const char *always_on_env = getenv("MZD_CAM_ALWAYS_ON");
    int cam_always_on = (always_on_env != NULL && strcmp(always_on_env, "1") == 0);
    CamStateShmReader state_shm;
    cam_state_shm_init(&state_shm, state_shm_path);

    cam_log("V4L2_CAM_START: dev=%s sock=%s shm=%s deint=%s bufs=%u target_fps_x10=%u fmt=rg16_dmabuf_or_rgb565_shm stride=%u\n",
            dev, cam_sock_path, shm_path, pipe_cfg.mode_name, pipe_cfg.num_mmap_bufs,
            pipe_cfg.nominal_fps_x10, CAM_SHM_SLOT_STRIDE);
    cam_log("V4L2_CAM_PIPE: deint=%s prpvf_sink=%s sink_ok=%d sink_field=%u no_vdic=%d\n",
            pipe_cfg.mode_name,
            (prpvf_sink_dev[0] != '\0') ? prpvf_sink_dev : "absent",
            prpvf_sink_ok, prpvf_sink_field, force_no_vdic);

    if (pipe_cfg.mode == CAM_PIPE_VDIC_60P) {
        assert_vdic_high_motion();
    }

    if (cam_ensure_parent_dir(shm_path, 0750) != 0) {
        return 1;
    }
    int shm_fd = open(shm_path, O_RDWR | O_CREAT | O_NOFOLLOW | O_CLOEXEC, 0640);
    if (shm_fd < 0) {
        cam_log("V4L2_CAM_ERR: open %s failed: %s\n", shm_path, strerror(errno));
        return 1;
    }
    (void)fchmod(shm_fd, 0640);
    struct stat shm_st;
    if (fstat(shm_fd, &shm_st) != 0) {
        cam_log("V4L2_CAM_ERR: fstat %s failed: %s\n", shm_path, strerror(errno));
        close(shm_fd);
        return 1;
    }
    /* Grow SHM if smaller than 2-slot RGB565 size; never shrink an already-mapped file (avoids SIGBUS). */
    if (shm_st.st_size < (off_t)CAM_SHM_TOTAL_BYTES) {
        if (ftruncate(shm_fd, (off_t)CAM_SHM_TOTAL_BYTES) != 0) {
            cam_log("V4L2_CAM_ERR: ftruncate %s failed: %s\n", shm_path, strerror(errno));
            close(shm_fd);
            return 1;
        }
    }
    uint8_t *shm = mmap(NULL, CAM_SHM_TOTAL_BYTES, PROT_READ | PROT_WRITE, MAP_SHARED, shm_fd, 0);
    close(shm_fd);
    if (shm == MAP_FAILED) {
        cam_log("V4L2_CAM_ERR: mmap shm failed: %s\n", strerror(errno));
        return 1;
    }

    CamProjectionHeader *hdr = (CamProjectionHeader *)shm;

    int fd = open(dev, O_RDWR | O_NONBLOCK);
    if (fd < 0) {
        cam_log("V4L2_CAM_ERR: open %s failed: %s\n", dev, strerror(errno));
        munmap(shm, CAM_SHM_TOTAL_BYTES);
        return 1;
    }

    int i2c_fd = adv7182_open_i2c();

    /* Configure NTSC-M 60 Hz before STREAMON on legacy video nodes; MC-centric /dev/video6
     * (V4L2_CAP_IO_MC) omits .vidioc_s_std (-ENOTTY/-EINVAL) and inherits kernel adv7180 NTSC-M. */
    v4l2_std_id std = V4L2_STD_NTSC;
    if (xioctl(fd, VIDIOC_S_STD, &std) < 0 && errno != ENOTTY && errno != EINVAL) {
        cam_log("V4L2_CAM_WARN: VIDIOC_S_STD(NTSC) ignored (%s)\n", strerror(errno));
    }

    /* Zero-copy Drive #9/#68 path (proven live on i.MX6Q + Mesa Etnaviv GC2000):
     *   1. Leave ipu2_ic_prpvf:0 sink UNTOUCHED (field:none for VDIC 60p, field:seq-bt for weave 30i).
     *   2. Set ipu2_ic_prpvf:1 source to ARGB8888_1X32 / 800x480 / pipe_cfg.prpvf_src_field via
     *      VIDIOC_SUBDEV_S_FMT so IPU2 IC does BT.601 YUV->RGB CSC + 720->800 horizontal upscale in hardware.
     *   3. Set /dev/video6 to 800x480 V4L2_PIX_FMT_RGB565 (DRM 'RG16') with pipe_cfg.capture_field_primary
     *      (V4L2_FIELD_NONE for VDIC 60p progressive, V4L2_FIELD_INTERLACED_BT for weave 30i).
     * If any step fails (or MZD_CAM_NO_DMABUF=1), restore pad 1 to AYUV8_1X32/720x480 and
     * fall back seamlessly to the proven 720x480 UYVY -> RGB565 ping-pong SHM path! */
    struct v4l2_format fmt;
    int rg16_capture = 0;
    if (allow_rg16_dmabuf) {
        char prpvf_sd_path[64] = "";
        if (set_prpvf_source_pad_fmt(MEDIA_BUS_FMT_ARGB8888_1X32,
                                     CAM_RG16_WIDTH,
                                     CAM_RG16_HEIGHT,
                                     pipe_cfg.prpvf_src_field,
                                     prpvf_sd_path,
                                     sizeof(prpvf_sd_path)) == 0) {
            memset(&fmt, 0, sizeof(fmt));
            fmt.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
            fmt.fmt.pix.width = CAM_RG16_WIDTH;
            fmt.fmt.pix.height = CAM_RG16_HEIGHT;
            fmt.fmt.pix.pixelformat = V4L2_PIX_FMT_RGB565;
            fmt.fmt.pix.field = pipe_cfg.capture_field_primary;
            int sfmt_rc = xioctl(fd, VIDIOC_S_FMT, &fmt);
            if (sfmt_rc < 0 && pipe_cfg.capture_field_fallback != pipe_cfg.capture_field_primary) {
                memset(&fmt, 0, sizeof(fmt));
                fmt.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
                fmt.fmt.pix.width = CAM_RG16_WIDTH;
                fmt.fmt.pix.height = CAM_RG16_HEIGHT;
                fmt.fmt.pix.pixelformat = V4L2_PIX_FMT_RGB565;
                fmt.fmt.pix.field = pipe_cfg.capture_field_fallback;
                sfmt_rc = xioctl(fd, VIDIOC_S_FMT, &fmt);
            }
            if (sfmt_rc == 0
                && fmt.fmt.pix.pixelformat == V4L2_PIX_FMT_RGB565
                && fmt.fmt.pix.width == CAM_RG16_WIDTH
                && fmt.fmt.pix.height == CAM_RG16_HEIGHT
                && fmt.fmt.pix.bytesperline >= CAM_RG16_STRIDE
                && cam_pipeline_capture_field_ok(pipe_cfg.mode, fmt.fmt.pix.field)) {
                rg16_capture = 1;
                cam_log("V4L2_CAM_RG16: prpvf=%s:1 ARGB8888_1X32/800x480 -> RGB565 bpl=%u size=%u field=%u deint=%s\n",
                        prpvf_sd_path, fmt.fmt.pix.bytesperline, fmt.fmt.pix.sizeimage,
                        fmt.fmt.pix.field, pipe_cfg.mode_name);
            } else {
                cam_log("V4L2_CAM_WARN: VIDIOC_S_FMT 800x480 RGB565 rejected (%s); reverting prpvf:1 to 720x480 AYUV\n",
                        (sfmt_rc < 0) ? strerror(errno) : "format_mismatch");
                (void)set_prpvf_source_pad_fmt(MEDIA_BUS_FMT_AYUV8_1X32,
                                               REQ_SRC_W,
                                               REQ_SRC_H,
                                               pipe_cfg.prpvf_src_field,
                                               NULL,
                                               0u);
            }
        } else {
            cam_log("V4L2_CAM_WARN: ipu2_ic_prpvf:1 ARGB8888_1X32/800x480 unavailable; using 720x480 UYVY SHM\n");
        }
    } else {
        /* Explicit A/B fallback (MZD_CAM_NO_DMABUF=1): ensure prpvf:1 is restored to AYUV 720x480. */
        (void)set_prpvf_source_pad_fmt(MEDIA_BUS_FMT_AYUV8_1X32,
                                       REQ_SRC_W,
                                       REQ_SRC_H,
                                       pipe_cfg.prpvf_src_field,
                                       NULL,
                                       0u);
    }

    if (!rg16_capture) {
        /* Configure 720x480 UYVY with mode-matched field (V4L2_FIELD_NONE for VDIC 60p progressive,
         * V4L2_FIELD_INTERLACED_BT -> INTERLACED -> G_FMT for weave 30i). */
        memset(&fmt, 0, sizeof(fmt));
        fmt.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        fmt.fmt.pix.width = REQ_SRC_W;
        fmt.fmt.pix.height = REQ_SRC_H;
        fmt.fmt.pix.pixelformat = V4L2_PIX_FMT_UYVY;
        fmt.fmt.pix.field = pipe_cfg.capture_field_primary;
        if (xioctl(fd, VIDIOC_S_FMT, &fmt) < 0) {
            int fallback_ok = 0;
            if (pipe_cfg.capture_field_fallback != pipe_cfg.capture_field_primary) {
                memset(&fmt, 0, sizeof(fmt));
                fmt.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
                fmt.fmt.pix.width = REQ_SRC_W;
                fmt.fmt.pix.height = REQ_SRC_H;
                fmt.fmt.pix.pixelformat = V4L2_PIX_FMT_UYVY;
                fmt.fmt.pix.field = pipe_cfg.capture_field_fallback;
                fallback_ok = (xioctl(fd, VIDIOC_S_FMT, &fmt) == 0);
            }
            if (!fallback_ok) {
                cam_log("V4L2_CAM_WARN: VIDIOC_S_FMT 720x480 UYVY failed (%s); falling back to VIDIOC_G_FMT\n",
                        strerror(errno));
                memset(&fmt, 0, sizeof(fmt));
                fmt.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
                if (xioctl(fd, VIDIOC_G_FMT, &fmt) < 0) {
                    cam_log("V4L2_CAM_ERR: VIDIOC_G_FMT failed: %s\n", strerror(errno));
                    if (i2c_fd >= 0) close(i2c_fd);
                    close(fd);
                    munmap(shm, CAM_SHM_TOTAL_BYTES);
                    if (cam_pipeline_should_vdic_fallback_on_err(pipe_cfg.mode, 0u)) {
                        trigger_vdic_weave_fallback("g_fmt_failed");
                    }
                    return 1;
                }
            }
        }
    }

    int src_w = (int)fmt.fmt.pix.width;
    int src_h = (int)fmt.fmt.pix.height;
    int bpl = (int)fmt.fmt.pix.bytesperline;
    uint32_t pixfmt = fmt.fmt.pix.pixelformat;
    uint32_t field = fmt.fmt.pix.field;
    cam_log("V4L2_CAM_FMT: dev=%s %dx%d bpl=%d sizeimage=%u field=%u fmt=%c%c%c%c rg16=%d deint=%s\n",
            dev, src_w, src_h, bpl, fmt.fmt.pix.sizeimage, field,
            (char)(pixfmt & 0xff), (char)((pixfmt >> 8) & 0xff),
            (char)((pixfmt >> 16) & 0xff), (char)((pixfmt >> 24) & 0xff),
            rg16_capture, pipe_cfg.mode_name);

    size_t row_bytes = (size_t)src_w * 2u;
    int shm_out_w = rg16_capture ? (int)CAM_SHM_FALLBACK_W : src_w;
    size_t rgb565_row_bytes = (size_t)shm_out_w * sizeof(uint16_t);
    size_t rgb565_frame_bytes = rgb565_row_bytes * (size_t)src_h;
    if (src_w <= 0 || src_h <= 0
        || (uint32_t)src_w > CAM_MAX_WIDTH
        || (uint32_t)src_h > CAM_MAX_HEIGHT
        || bpl < (int)row_bytes
        || row_bytes > MAX_ROW_BYTES
        || rgb565_frame_bytes > CAM_SHM_SLOT_STRIDE) {
        cam_log("V4L2_CAM_ERR: invalid capture geometry (%dx%d bpl=%d frame=%zu stride=%u)\n",
                src_w, src_h, bpl, rgb565_frame_bytes, CAM_SHM_SLOT_STRIDE);
        if (i2c_fd >= 0) close(i2c_fd);
        close(fd);
        munmap(shm, CAM_SHM_TOTAL_BYTES);
        if (cam_pipeline_should_vdic_fallback_on_err(pipe_cfg.mode, 0u)) {
            trigger_vdic_weave_fallback("invalid_geometry");
        }
        return 1;
    }
    if (!rg16_capture && pixfmt != V4L2_PIX_FMT_UYVY && pixfmt != V4L2_PIX_FMT_YUYV) {
        cam_log("V4L2_CAM_ERR: unsupported pixel format 0x%08x (need RGB565, UYVY, or YUYV)\n", pixfmt);
        if (i2c_fd >= 0) close(i2c_fd);
        close(fd);
        munmap(shm, CAM_SHM_TOTAL_BYTES);
        if (cam_pipeline_should_vdic_fallback_on_err(pipe_cfg.mode, 0u)) {
            trigger_vdic_weave_fallback("unsupported_pixfmt");
        }
        return 1;
    }
    int is_yuyv = (pixfmt == V4L2_PIX_FMT_YUYV);

    /* Keep ADV7182 Fast Switching enabled across kernel adv7180_s_stream() -> ctrl_handler_setup().
     * On MC-centric /dev/video6 (V4L2_CAP_IO_MC), subdev controls are not inherited on the video node,
     * so transparently fall back to the adv7182/adv7180 V4L2 subdev with zero spurious warnings. */
    if (set_v4l2_ctrl_quiet(fd, MZD_V4L2_CID_ADV_FAST_SWITCH, 1) == 0) {
        cam_log("V4L2_CAM_CTRL: ADV_FAST_SWITCH=1 via=video\n");
    } else if (errno == EINVAL || errno == ENOTTY) {
        static const char *const adv_names[] = { "adv7182 1-0020", "adv7180 1-0020" };
        char adv_sd_path[64] = "";
        int adv_sd_fd = open_v4l_subdev_by_names(adv_names, 2u, adv_sd_path, sizeof(adv_sd_path));
        if (adv_sd_fd >= 0) {
            if (set_v4l2_ctrl(adv_sd_fd, MZD_V4L2_CID_ADV_FAST_SWITCH, 1, "ADV_FAST_SWITCH") == 0) {
                cam_log("V4L2_CAM_CTRL: ADV_FAST_SWITCH=1 via=subdev(%s)\n", adv_sd_path);
            }
            close(adv_sd_fd);
        }
    } else {
        cam_log("V4L2_CAM_WARN: VIDIOC_S_CTRL ADV_FAST_SWITCH (0x%08x=1) unavailable (%s)\n",
                MZD_V4L2_CID_ADV_FAST_SWITCH, strerror(errno));
    }

    /* Tune & enable i.MX6Q Frame Interval Monitor (FIM) + subscribe to rolling/sync-error events:
     *   - NUM=16 frames cuts random EOF IRQ jitter by 4x
     *   - TOL_MIN=55 us catches ~63.5 us 1-line rolling offset without tripping on normal IRQ noise
     *   - TOL_MAX=2500 us discards >=2.5 ms Linux IRQ stalls while NEVER blinding FIM to multi-line
     *     rolls (e.g., 6-line 381 us or 27-line 1777 us vertical roll — 250 us blinded FIM in Drive #4!)
     *   - SKIP=8 skips post-restart settling frames before averaging begins
     * On MC-centric /dev/video6 (CSI1 -> IC_PRP -> IC_PRPVF), FIM controls return -EINVAL/-ENOTTY
     * on the video node because they live on the ipu2_csi1 subdev (and are only registered when the
     * IDMAC pad is active; CSI->IC direct handshake is hardware frame-locked with 0.0 row drift). */
    int fim_ctrl_fd = -1;
    int csi_sd_fd = -1;
    char csi_sd_path[64] = "";
    const char *fim_via = "none";

    if (set_v4l2_ctrl_quiet(fd, MZD_V4L2_CID_IMX_FIM_NUM, 16) == 0) {
        fim_ctrl_fd = fd;
        fim_via = "video";
    } else if (errno == EINVAL || errno == ENOTTY) {
        static const char *const csi_names[] = { "ipu2_csi1" };
        csi_sd_fd = open_v4l_subdev_by_names(csi_names, 1u, csi_sd_path, sizeof(csi_sd_path));
        if (csi_sd_fd >= 0) {
            if (set_v4l2_ctrl_quiet(csi_sd_fd, MZD_V4L2_CID_IMX_FIM_NUM, 16) == 0) {
                fim_ctrl_fd = csi_sd_fd;
                fim_via = csi_sd_path;
            } else {
                close(csi_sd_fd);
                csi_sd_fd = -1;
            }
        }
    }

    int fim_enabled = 0;
    if (fim_ctrl_fd >= 0) {
        (void)set_v4l2_ctrl(fim_ctrl_fd, MZD_V4L2_CID_IMX_FIM_TOL_MIN, 55, "IMX_FIM_TOL_MIN");
        (void)set_v4l2_ctrl(fim_ctrl_fd, MZD_V4L2_CID_IMX_FIM_TOL_MAX, 2500, "IMX_FIM_TOL_MAX");
        (void)set_v4l2_ctrl(fim_ctrl_fd, MZD_V4L2_CID_IMX_FIM_SKIP, 8, "IMX_FIM_SKIP");
        int fim_en_ok = (set_v4l2_ctrl(fim_ctrl_fd, MZD_V4L2_CID_IMX_FIM_ENABLE, 1, "IMX_FIM_ENABLE") == 0);
        if (csi_sd_fd >= 0) {
            close(csi_sd_fd);
            csi_sd_fd = -1;
        }
        if (fim_en_ok) {
            struct v4l2_event_subscription sub;
            memset(&sub, 0, sizeof(sub));
            sub.type = MZD_V4L2_EVENT_IMX_FIM_ERR;
            if (xioctl(fd, VIDIOC_SUBSCRIBE_EVENT, &sub) == 0) {
                fim_enabled = 1;
                cam_log("V4L2_CAM_FIM: enabled via=%s cid=0x%08x ev=0x%08x num=16 tol=55..2500 skip=8 cap=%u\n",
                        fim_via, MZD_V4L2_CID_IMX_FIM_ENABLE, MZD_V4L2_EVENT_IMX_FIM_ERR,
                        MAX_FIM_RESYNCS_PER_REVERSE);
            } else {
                cam_log("V4L2_CAM_WARN: VIDIOC_SUBSCRIBE_EVENT FIM failed (%s)\n", strerror(errno));
            }
        }
    } else {
        struct v4l2_event_subscription sub;
        memset(&sub, 0, sizeof(sub));
        sub.type = MZD_V4L2_EVENT_IMX_FIM_ERR;
        int ev_sub_ok = (xioctl(fd, VIDIOC_SUBSCRIBE_EVENT, &sub) == 0);
        if (ev_sub_ok) {
            fim_enabled = 1;
        }
        cam_log("V4L2_CAM_FIM: standby via=csi_ic ev_sub=%s (IDMAC FIM controls inactive on CSI->IC path)\n",
                ev_sub_ok ? "ok" : "absent");
    }

    struct v4l2_requestbuffers req;
    memset(&req, 0, sizeof(req));
    req.count = pipe_cfg.num_mmap_bufs;
    req.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
    req.memory = V4L2_MEMORY_MMAP;
    if (xioctl(fd, VIDIOC_REQBUFS, &req) < 0 || req.count == 0) {
        cam_log("V4L2_CAM_ERR: VIDIOC_REQBUFS(%u) failed: %s\n", pipe_cfg.num_mmap_bufs, strerror(errno));
        if (i2c_fd >= 0) close(i2c_fd);
        close(fd);
        munmap(shm, CAM_SHM_TOTAL_BYTES);
        if (cam_pipeline_should_vdic_fallback_on_err(pipe_cfg.mode, 0u)) {
            trigger_vdic_weave_fallback("reqbufs_failed");
        }
        return 1;
    }

    void *bufs[CAM_DMABUF_MAX_BUFS] = {0};
    size_t blens[CAM_DMABUF_MAX_BUFS] = {0};
    int dmabuf_fds[CAM_DMABUF_MAX_BUFS];
    for (unsigned i = 0; i < CAM_DMABUF_MAX_BUFS; i++) {
        dmabuf_fds[i] = -1;
    }
    int ipc_listen_fd = -1;
    int ipc_fd = -1;
    int dmabuf_ready = 0;
    enum v4l2_buf_type type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
    int stream_active = 0;
    unsigned nbufs = (req.count < CAM_DMABUF_MAX_BUFS) ? req.count : CAM_DMABUF_MAX_BUFS;
    size_t min_frame_bytes = (size_t)bpl * (size_t)src_h;
    int all_expbuf_ok = (rg16_capture && nbufs > CAM_DMABUF_MIN_V4L2_QUEUED);
    for (unsigned i = 0; i < nbufs; i++) {
        struct v4l2_buffer b;
        memset(&b, 0, sizeof(b));
        b.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        b.memory = V4L2_MEMORY_MMAP;
        b.index = i;
        if (xioctl(fd, VIDIOC_QUERYBUF, &b) < 0) {
            cam_log("V4L2_CAM_ERR: VIDIOC_QUERYBUF[%u] failed: %s\n", i, strerror(errno));
            if (cam_pipeline_should_vdic_fallback_on_err(pipe_cfg.mode, 0u)) {
                vdic_fallback_reason = "buf_setup_failed";
            }
            goto cleanup;
        }
        if (b.length < min_frame_bytes) {
            cam_log("V4L2_CAM_ERR: buffer[%u] length %u < required %zu\n", i, b.length, min_frame_bytes);
            if (cam_pipeline_should_vdic_fallback_on_err(pipe_cfg.mode, 0u)) {
                vdic_fallback_reason = "buf_setup_failed";
            }
            goto cleanup;
        }
        blens[i] = b.length;
        bufs[i] = mmap(NULL, b.length, PROT_READ | PROT_WRITE, MAP_SHARED, fd, b.m.offset);
        if (bufs[i] == MAP_FAILED) {
            bufs[i] = NULL;
            cam_log("V4L2_CAM_ERR: mmap buf[%u] failed: %s\n", i, strerror(errno));
            if (cam_pipeline_should_vdic_fallback_on_err(pipe_cfg.mode, 0u)) {
                vdic_fallback_reason = "buf_setup_failed";
            }
            goto cleanup;
        }
        if (all_expbuf_ok) {
            struct v4l2_exportbuffer exp;
            memset(&exp, 0, sizeof(exp));
            exp.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
            exp.index = i;
            exp.plane = 0u;
            exp.flags = O_RDWR | O_CLOEXEC;
            if (xioctl(fd, VIDIOC_EXPBUF, &exp) == 0 && exp.fd >= 0) {
                dmabuf_fds[i] = exp.fd;
            } else {
                cam_log("V4L2_CAM_WARN: VIDIOC_EXPBUF[%u] failed (%s); falling back to SHM\n",
                        i, strerror(errno));
                all_expbuf_ok = 0;
            }
        }
    }
    if (all_expbuf_ok) {
        dmabuf_ready = 1;
    } else {
        for (unsigned i = 0; i < nbufs; i++) {
            if (dmabuf_fds[i] >= 0) {
                close(dmabuf_fds[i]);
                dmabuf_fds[i] = -1;
            }
        }
    }

    hdr->magic = CAM_SHM_MAGIC;
    hdr->active = 0u;
    hdr->width = (uint32_t)shm_out_w;
    hdr->height = (uint32_t)src_h;
    hdr->fps_x10 = pipe_cfg.nominal_fps_x10;
    hdr->provider_kind = 3u;
    hdr->reserved[2] = (i2c_fd >= 0) ? CAM_SIGNAL_WARMING : CAM_SIGNAL_LEGACY;
    hdr->reserved[3] = 0u;
    hdr->reserved[4] = CAM_PIXFMT_RGB565_PINGPONG;
    hdr->reserved[5] = CAM_SHM_SLOT_STRIDE;
    __sync_synchronize();

    CamDmabufRingState dmabuf_ring;
    cam_dmabuf_ring_init(&dmabuf_ring, nbufs);
    uint64_t last_ipc_try_ms = 0u;
    if (dmabuf_ready) {
        ipc_listen_fd = cam_ipc_bind_listener(cam_sock_path);
    }

    CamStreamGate stream_gate;
    cam_stream_gate_init(&stream_gate, CAM_STREAM_COOLDOWN_MS, cam_always_on);
    uint64_t streamon_ms = 0u;

    uint32_t seq = 0u;
    uint32_t current_slot = 1u; /* First published frame lands in slot 0 */
    uint64_t dma_frames = 0u;
    uint64_t rate_window_ms = mono_ms();
    uint64_t rate_window_dma = 0u;
    uint32_t last_fps_x10 = pipe_cfg.nominal_fps_x10;
    CamResyncState resync;
    cam_resync_init(&resync);
    int post_restart_drop = 0;
    int logged_locked = 0;
    int bg_hw_locked = -1;
    uint8_t last_s1 = 0u;
    uint8_t last_s3 = 0u;
    uint64_t last_i2c_poll_ms = 0u;
    uint32_t last_published_sig = (i2c_fd >= 0) ? CAM_SIGNAL_WARMING : CAM_SIGNAL_LEGACY;

    cam_log("V4L2_CAM_IDLE_STANDBY: bufs=%u i2c=%s fim=%d rg16=%d expbuf=%d deint=%s always_on=%d cooldown_ms=%u\n",
            nbufs, (i2c_fd >= 0) ? "ok" : "absent", fim_enabled, rg16_capture, dmabuf_ready,
            pipe_cfg.mode_name, cam_always_on, (unsigned)CAM_STREAM_COOLDOWN_MS);

    while (!g_stop) {
        /* Bind listener lazily if initial bind failed transiently (e.g. /run/mzd race) */
        if (dmabuf_ready && ipc_listen_fd < 0) {
            uint64_t now_try = mono_ms();
            if (cam_ipc_should_retry_connect(now_try, last_ipc_try_ms, CAM_IPC_RECONNECT_INTERVAL_MS)) {
                last_ipc_try_ms = now_try;
                ipc_listen_fd = cam_ipc_bind_listener(cam_sock_path);
            }
        }

        volatile uint32_t *demand_ptr = &hdr->reserved[0];
        uint64_t now_gate_ms = mono_ms();
        int rev_state = cam_state_shm_sync_and_read_reverse(&state_shm, now_gate_ms);
        int demand = cam_fuse_reverse_demand(*demand_ptr, rev_state);

        CamStreamGateAction gate_act = cam_stream_gate_step(&stream_gate, demand, now_gate_ms);
        if (gate_act == CAM_GATE_ACT_STREAMON) {
            /* Probe ADV7182 hardware lock right BEFORE VIDIOC_STREAMON: if 6 V camera power
             * already stabilized NTSC-M sync, this fresh STREAMON is already V-sync aligned
             * (2-frame drop only, ZERO redundant second STREAMOFF/STREAMON!). */
            uint8_t pre_s1 = 0u, pre_s3 = 0u;
            int pre_lock = (i2c_fd >= 0) ? adv7182_poll_hw_lock(i2c_fd, &pre_s1, &pre_s3) : -1;
            int qbuf_ok = 1;
            for (unsigned i = 0; i < nbufs; i++) {
                if (cam_qbuf_idx(fd, i) < 0) {
                    cam_log("V4L2_CAM_ERR: reverse-gate VIDIOC_QBUF[%u] failed: %s\n",
                            i, strerror(errno));
                    qbuf_ok = 0;
                    break;
                }
            }
            if (!qbuf_ok) {
                if (cam_pipeline_should_vdic_fallback_on_err(pipe_cfg.mode, dma_frames)) {
                    vdic_fallback_reason = "buf_setup_failed";
                }
                break;
            }
            uint64_t streamon_t0_ms = mono_ms();
            if (xioctl(fd, VIDIOC_STREAMON, &type) < 0) {
                cam_log("V4L2_CAM_ERR: VIDIOC_STREAMON failed: %s\n", strerror(errno));
                if (cam_pipeline_should_vdic_fallback_on_err(pipe_cfg.mode, dma_frames)) {
                    vdic_fallback_reason = "streamon_failed";
                }
                break;
            }
            stream_active = 1;
            cam_stream_gate_commit_streamon(&stream_gate);
            streamon_ms = mono_ms();
            unsigned streamon_ioctl_ms =
                (streamon_ms >= streamon_t0_ms) ? (unsigned)(streamon_ms - streamon_t0_ms) : 0u;
            cam_dmabuf_ring_on_stream_restart(&dmabuf_ring);
            cam_resync_init(&resync);
            resync.prev_demand = demand;
            if (pre_lock == 1) {
                bg_hw_locked = 1;
                last_s1 = pre_s1;
                last_s3 = pre_s3;
                cam_resync_record_bg_in_lock_snap(&resync, streamon_ms);
            } else {
                bg_hw_locked = (pre_lock == 0) ? 0 : -1;
            }
            last_i2c_poll_ms = 0u;
            logged_locked = 0;
            post_restart_drop = pipe_cfg.post_restart_drop_frames;
            rate_window_ms = streamon_ms;
            rate_window_dma = dma_frames;
            if (fim_enabled) {
                (void)drain_fim_events(fd);
            }
            cam_log("V4L2_CAM_STREAMON: bufs=%u i2c=%s pre_lock=%d ioctl_ms=%u fim=%d rg16=%d expbuf=%d deint=%s cycle=%u\n",
                    nbufs, (i2c_fd >= 0) ? "ok" : "absent", pre_lock, streamon_ioctl_ms, fim_enabled,
                    rg16_capture, dmabuf_ready, pipe_cfg.mode_name, stream_gate.streamon_count);
        } else if (gate_act == CAM_GATE_ACT_STREAMOFF) {
            /* Drain any final RELEASE packets without QBUFing, then drop to 0 MB/s DMA.
             * In the normal Greenlight case held_count == 0 (all buffers released on Reverse
             * exit), so ipc_fd stays open with all EGLImageKHR handles warm for <0.05 ms re-entry! */
            if (ipc_fd >= 0) {
                (void)cam_ipc_drain_releases(&ipc_fd, fd, 0, &dmabuf_ring);
            }
            if (ipc_fd >= 0 && dmabuf_ring.held_count > 0u) {
                cam_ipc_reset_for_stream_restart(
                    &ipc_fd, &dmabuf_ring, &last_ipc_try_ms, "idle_streamoff_reclaim");
            }
            if (xioctl(fd, VIDIOC_STREAMOFF, &type) < 0) {
                cam_log("V4L2_CAM_ERR: idle VIDIOC_STREAMOFF failed: %s\n", strerror(errno));
                break;
            }
            stream_active = 0;
            cam_stream_gate_commit_streamoff(&stream_gate);
            cam_dmabuf_ring_on_stream_restart(&dmabuf_ring);
            cam_resync_init(&resync);
            bg_hw_locked = -1;
            logged_locked = 0;
            hdr->active = 0u;
            hdr->reserved[2] = (i2c_fd >= 0) ? CAM_SIGNAL_WARMING : CAM_SIGNAL_LEGACY;
            last_published_sig = hdr->reserved[2];
            __sync_synchronize();
            cam_log("V4L2_CAM_IDLE_STREAMOFF: dma=%llu published_seq=%u ipc=%d deint=%s cycle=%u\n",
                    (unsigned long long)dma_frames, seq, (ipc_fd >= 0) ? 1 : 0,
                    pipe_cfg.mode_name, stream_gate.streamoff_count);
        }

        struct pollfd pfds[3];
        nfds_t nfds = 0;
        int v4l2_idx = -1;
        int listen_idx = -1;
        int ipc_idx = -1;
        if (stream_active) {
            v4l2_idx = (int)nfds;
            pfds[nfds].fd = fd;
            pfds[nfds].events = POLLIN | (fim_enabled ? POLLPRI : 0);
            pfds[nfds].revents = 0;
            nfds++;
        }
        if (ipc_listen_fd >= 0) {
            listen_idx = (int)nfds;
            pfds[nfds].fd = ipc_listen_fd;
            pfds[nfds].events = POLLIN;
            pfds[nfds].revents = 0;
            nfds++;
        }
        if (ipc_fd >= 0) {
            ipc_idx = (int)nfds;
            pfds[nfds].fd = ipc_fd;
            pfds[nfds].events = POLLIN;
            pfds[nfds].revents = 0;
            nfds++;
        }

        int poll_timeout_ms = cam_stream_gate_poll_timeout_ms(&stream_gate, mono_ms());
        int pr = poll((nfds > 0) ? pfds : NULL, nfds, poll_timeout_ms);
        if (pr < 0) {
            if (errno == EINTR) {
                continue;
            }
            cam_log("V4L2_CAM_ERR: poll failed: %s\n", strerror(errno));
            break;
        }

        /* Always drain consumer RELEASE(idx) -> VIDIOC_QBUF (only while streaming!) BEFORE accept/DQBUF
         * so IDMAC never starves and dead consumer POLLHUP immediately frees the single-consumer slot. */
        if (ipc_idx >= 0 && (pfds[ipc_idx].revents & (POLLIN | POLLHUP | POLLERR))) {
            if (cam_ipc_drain_releases(&ipc_fd, fd, stream_active, &dmabuf_ring) == -2) {
                break;
            }
        }

        /* Accept new Guest connections immediately (<1 ms) and push REGISTER_BUFFERS_V2 (even while IDLE!) */
        if (listen_idx >= 0 && (pfds[listen_idx].revents & POLLIN)) {
            if (cam_ipc_accept_pending(
                    ipc_listen_fd, &ipc_fd, fd, stream_active, &dmabuf_ring, cam_sock_path,
                    dmabuf_fds, nbufs, (uint32_t)src_w, (uint32_t)src_h,
                    (uint32_t)bpl, (uint32_t)blens[0]) == -2) {
                break;
            }
        }

        if (!stream_active) {
            continue;
        }

        rev_state = cam_state_shm_sync_and_read_reverse(&state_shm, mono_ms());
        demand = cam_fuse_reverse_demand(*demand_ptr, rev_state);
        if (cam_resync_on_demand_preserve_bg_lock(&resync, demand, bg_hw_locked)) {
            /* Park -> Reverse rising edge: discard any stale FIM events queued while idle. */
            if (fim_enabled) {
                (void)drain_fim_events(fd);
            }
        }
        if (!demand && (i2c_fd >= 0) && !(bg_hw_locked == 1 && resync.bg_locked_snapped)) {
            logged_locked = 0;
            hdr->reserved[2] = CAM_SIGNAL_WARMING;
            last_published_sig = CAM_SIGNAL_WARMING;
        }

        if (pr == 0) {
            if (cam_pipeline_vdic_startup_timed_out(pipe_cfg.mode, dma_frames, streamon_ms, mono_ms())) {
                vdic_fallback_reason = "first_frame_timeout";
                break;
            }
            continue;
        }

        if (v4l2_idx < 0) {
            continue;
        }

        if ((pfds[v4l2_idx].revents & (POLLERR | POLLHUP | POLLNVAL)) != 0
            && (pfds[v4l2_idx].revents & POLLIN) == 0) {
            cam_log("V4L2_CAM_ERR: v4l2 poll error revents=0x%x dma=%llu\n",
                    (unsigned)pfds[v4l2_idx].revents, (unsigned long long)dma_frames);
            if (cam_pipeline_should_vdic_fallback_on_err(pipe_cfg.mode, dma_frames)) {
                vdic_fallback_reason = "poll_err_before_first_frame";
            }
            break;
        }

        /* Drain i.MX6Q FIM rolling/vertical-sync events (bounded per Reverse engagement!) */
        int fim_err = 0;
        if (pfds[v4l2_idx].revents & POLLPRI) {
            fim_err = drain_fim_events(fd);
        }
        if (fim_err && demand) {
            int fim_hw_locked = -1;
            if (i2c_fd >= 0) {
                fim_hw_locked = adv7182_poll_hw_lock(i2c_fd, NULL, NULL);
            }
            uint64_t now = mono_ms();
            if (cam_resync_should_fim(&resync, demand, i2c_fd >= 0, fim_hw_locked, now)) {
                hdr->reserved[2] = (i2c_fd >= 0) ? CAM_SIGNAL_WARMING : CAM_SIGNAL_LEGACY;
                last_published_sig = hdr->reserved[2];
                __sync_synchronize();
                cam_ipc_reset_for_stream_restart(
                    &ipc_fd, &dmabuf_ring, &last_ipc_try_ms, "imx_fim_interval_error");
                if (restart_stream(fd, nbufs, "imx_fim_interval_error") < 0) {
                    break;
                }
                cam_dmabuf_ring_on_stream_restart(&dmabuf_ring);
                cam_resync_record_fim(&resync, mono_ms());
                rate_window_ms = mono_ms();
                rate_window_dma = dma_frames;
                post_restart_drop = pipe_cfg.post_restart_drop_frames;
                logged_locked = 0;
                continue;
            } else if (cam_resync_fim_cap_reached(&resync) && !resync.fim_cap_logged) {
                resync.fim_cap_logged = 1;
                cam_log(
                        "V4L2_CAM_FIM_CAP_REACHED: resyncs=%u (keeping live stream without further FIM resets)\n",
                        resync.fim_resyncs_this_reverse);
            }
        }

        if (!(pfds[v4l2_idx].revents & POLLIN)) {
            continue;
        }

        struct v4l2_buffer b;
        memset(&b, 0, sizeof(b));
        b.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        b.memory = V4L2_MEMORY_MMAP;
        if (xioctl(fd, VIDIOC_DQBUF, &b) < 0) {
            if (errno == EAGAIN || errno == EWOULDBLOCK) {
                continue;
            }
            cam_log("V4L2_CAM_ERR: VIDIOC_DQBUF failed: %s\n", strerror(errno));
            if (cam_pipeline_should_vdic_fallback_on_err(pipe_cfg.mode, dma_frames)) {
                vdic_fallback_reason = "dqbuf_err_before_first_frame";
            }
            break;
        }
        if (b.index >= nbufs || bufs[b.index] == NULL) {
            cam_log("V4L2_CAM_ERR: invalid DQBUF index %u\n", b.index);
            break;
        }
        (void)cam_dmabuf_ring_on_dqbuf(&dmabuf_ring, b.index);
        dma_frames++;

        rev_state = cam_state_shm_sync_and_read_reverse(&state_shm, mono_ms());
        demand = cam_fuse_reverse_demand(*demand_ptr, rev_state);
        if (cam_resync_on_demand_preserve_bg_lock(&resync, demand, bg_hw_locked)) {
            if (fim_enabled) {
                (void)drain_fim_events(fd);
            }
        }

        /* Recover immediately on IPU NFB4EOF / frame-corrupt flag while Reverse is active */
        if (demand && (b.flags & V4L2_BUF_FLAG_ERROR) != 0u) {
            uint64_t now = mono_ms();
            if (cam_resync_should_buf_err(&resync, demand, now)) {
                hdr->reserved[2] = (i2c_fd >= 0) ? CAM_SIGNAL_WARMING : CAM_SIGNAL_LEGACY;
                last_published_sig = hdr->reserved[2];
                __sync_synchronize();
                cam_ipc_reset_for_stream_restart(
                    &ipc_fd, &dmabuf_ring, &last_ipc_try_ms, "v4l2_buf_flag_error");
                if (restart_stream(fd, nbufs, "v4l2_buf_flag_error") < 0) {
                    break;
                }
                cam_dmabuf_ring_on_stream_restart(&dmabuf_ring);
                cam_resync_record_buf_err(&resync, mono_ms());
                rate_window_ms = mono_ms();
                rate_window_dma = dma_frames;
                post_restart_drop = pipe_cfg.post_restart_drop_frames;
                logged_locked = 0;
                continue;
            }
        }

        /* Continuous read-only ADV7182 lock poll (0x10 bit0=IN_LOCK && 0x13 bit4=FREE_RUN_ACT==0):
         * Polls even while demand==0 (150ms unlocked / 500ms locked) so background 0x004b pre-warm
         * runs the 1-shot V-sync snap + 2-frame drop BEFORE Reverse engages -> <16 ms instant video! */
        if (i2c_fd >= 0) {
            uint64_t now_i2c_ms = mono_ms();
            if (cam_resync_should_poll_i2c_now(
                    demand, bg_hw_locked, resync.bg_locked_snapped, now_i2c_ms, last_i2c_poll_ms)) {
                uint8_t s1 = 0u, s3 = 0u;
                int sampled = adv7182_poll_hw_lock(i2c_fd, &s1, &s3);
                last_i2c_poll_ms = now_i2c_ms;
                if (sampled >= 0) {
                    last_s1 = s1;
                    last_s3 = s3;
                    bg_hw_locked = sampled;
                    if (cam_resync_on_bg_lock_sample(&resync, bg_hw_locked)) {
                        /* First hardware lock since power-on -> 1-shot V-sync snap RIGHT NOW!
                         * Drain any pending consumer RELEASE packets without QBUFing, then run
                         * restart_stream IN-PLACE whenever held_count == 0 (the normal pre_lock=0
                         * warmup path) so /run/mzd/camera.sock and all consumer EGLImageKHR handles
                         * stay hot with zero reconnect penalty. Fall back to full IPC reset ONLY if
                         * the consumer still holds >= 1 buffer. */
                        hdr->reserved[2] = CAM_SIGNAL_WARMING;
                        last_published_sig = CAM_SIGNAL_WARMING;
                        __sync_synchronize();
                        if (ipc_fd >= 0) {
                            (void)cam_ipc_drain_releases(&ipc_fd, fd, 0, &dmabuf_ring);
                        }
                        if (ipc_fd >= 0 && !cam_dmabuf_ring_can_restart_inplace(&dmabuf_ring)) {
                            cam_ipc_reset_for_stream_restart(
                                &ipc_fd, &dmabuf_ring, &last_ipc_try_ms, "adv7182_in_lock");
                        } else if (ipc_fd >= 0) {
                            cam_log("V4L2_CAM_DMABUF_IPC: restart_inplace reason=adv7182_in_lock held=%u\n",
                                    dmabuf_ring.held_count);
                        }
                        if (restart_stream(fd, nbufs, "adv7182_in_lock") < 0) {
                            break;
                        }
                        cam_dmabuf_ring_on_stream_restart(&dmabuf_ring);
                        cam_resync_record_bg_in_lock_snap(&resync, mono_ms());
                        rate_window_ms = mono_ms();
                        rate_window_dma = dma_frames;
                        post_restart_drop = pipe_cfg.post_restart_drop_frames;
                        logged_locked = 0;
                        continue;
                    }
                    if (bg_hw_locked == 0) {
                        logged_locked = 0;
                    }
                }
            }
        }

        /* Drop transient post-restart frames while keeping reserved[2]=warming_up */
        if (post_restart_drop > 0) {
            post_restart_drop--;
            if (i2c_fd >= 0) {
                hdr->reserved[2] = CAM_SIGNAL_WARMING;
                last_published_sig = CAM_SIGNAL_WARMING;
            }
            if (xioctl(fd, VIDIOC_QBUF, &b) < 0) {
                cam_log("V4L2_CAM_ERR: VIDIOC_QBUF[%u] failed: %s\n", b.index, strerror(errno));
                break;
            }
            cam_dmabuf_ring_on_qbuf(&dmabuf_ring, b.index);
            continue;
        }

        uint32_t sig_state;
        if (i2c_fd < 0) {
            sig_state = CAM_SIGNAL_LEGACY;
        } else if (bg_hw_locked == 1 && resync.bg_locked_snapped) {
            sig_state = CAM_SIGNAL_LOCKED;
            if (!logged_locked) {
                logged_locked = 1;
                cam_log("V4L2_CAM_LOCKED: seq=%u bg=%d s1=0x%02x s3=0x%02x\n",
                        seq + 1u, demand ? 0 : 1, last_s1, last_s3);
            }
        } else {
            sig_state = CAM_SIGNAL_WARMING;
        }
        if (sig_state != last_published_sig) {
            hdr->reserved[2] = sig_state;
            __sync_synchronize();
            last_published_sig = sig_state;
        }

        int presented_zero_copy = 0;

        /* Path A: True 0% CPU zero-copy RG16 DMABUF PRESENT over /run/mzd/camera.sock.
         * Suppress unlocked CAM_SIGNAL_WARMING PRESENT frames during CAM_WARMUP_GRACE_MS after
         * STREAMON so cold camera lock keeps held_count == 0 (in-place adv7182_in_lock restart)
         * and never flashes "No Signal", while cameraless/faulted units still report sig=1 once
         * the grace window expires. */
        int suppress_warming_present = cam_dmabuf_should_suppress_warming_present(
            sig_state, CAM_SIGNAL_WARMING, mono_ms(), streamon_ms, (uint64_t)CAM_WARMUP_GRACE_MS);
        if (ipc_fd >= 0 && demand && !suppress_warming_present) {
            hdr->reserved[2] = sig_state;
            __sync_synchronize();
            if (cam_ipc_drain_releases(&ipc_fd, fd, stream_active, &dmabuf_ring) == -2) {
                break;
            }
            if (ipc_fd >= 0 && cam_dmabuf_ring_can_present(&dmabuf_ring)) {
                int ps = cam_ipc_send_present(
                    &ipc_fd, fd, stream_active, &dmabuf_ring, b.index, seq + 1u, last_fps_x10, sig_state);
                if (ps == 1) {
                    seq++;
                    (void)cam_dmabuf_ring_mark_presented(&dmabuf_ring, b.index);
                    presented_zero_copy = 1;
                    if (seq == 1u || (seq % pipe_cfg.log_frame_interval) == 0u) {
                        uint64_t now_ms = mono_ms();
                        uint32_t fps_x10 = (seq == 1u)
                            ? 0u
                            : cam_measure_fps_x10((uint32_t)(dma_frames - rate_window_dma),
                                                  (now_ms > rate_window_ms) ? (now_ms - rate_window_ms) : 0u);
                        if (fps_x10 > 0u) {
                            last_fps_x10 = fps_x10;
                        }
                        rate_window_ms = now_ms;
                        rate_window_dma = dma_frames;
                        cam_log("V4L2_CAM_FRAME: seq=%u dma=%llu bytes=%u sig=%u mode=dmabuf_rg16 deint=%s buf=%u held=%u fps_x10=%u\n",
                                seq, (unsigned long long)dma_frames, b.bytesused, sig_state,
                                pipe_cfg.mode_name, b.index, dmabuf_ring.held_count, fps_x10);
                    }
                }
            }
        }

        /* Path B: Seamless 2-slot ping-pong RGB565 SHM fallback (when camera.sock is absent/down
         * or on legacy 720x480 UYVY capture). Always warms slot 0 once at boot when disconnected. */
        if (!presented_zero_copy && ipc_fd < 0 && (seq == 0u || demand)) {
            const uint8_t *src = (const uint8_t *)bufs[b.index];
            uint32_t next_slot = cam_shm_next_slot(current_slot);
            uint16_t *slot_px = cam_shm_slot_pixels(shm, next_slot);
            int half_h = src_h / 2;

            for (int dy = 0; dy < src_h; dy++) {
                int sy = dy;
                /* Support sequential field layouts (SEQ_TB / SEQ_BT) alongside linear INTERLACED_BT (field=9) */
                if (field == V4L2_FIELD_SEQ_TB) {
                    sy = (dy & 1) ? (half_h + (dy >> 1)) : (dy >> 1);
                } else if (field == V4L2_FIELD_SEQ_BT) {
                    sy = (dy & 1) ? (dy >> 1) : (half_h + (dy >> 1));
                }
                if (sy >= src_h) {
                    sy = src_h - 1;
                }
                /* Single burst read from uncached CMA DMA into L1-cached line_buf */
                memcpy(line_buf, src + (size_t)sy * (size_t)bpl, row_bytes);
                if (rg16_capture) {
                    /* Hardware already converted YUV->RGB565 (800px); decimate 800->720 into L1 line_rgb565 */
                    cam_downsample_rgb565_row((const uint16_t *)line_buf, src_w, line_rgb565, shm_out_w);
                } else {
                    /* Native-width YUV422 -> RGB565 into L1-cached line_rgb565 (zero scaling!) */
                    cam_convert_yuv422_row_to_rgb565(&g_yuv_lut, line_buf, line_rgb565, src_w, is_yuyv);
                }
                /* Burst 1440 B row write into the inactive ping-pong SHM slot */
                memcpy(slot_px + (size_t)dy * (size_t)shm_out_w, line_rgb565, rgb565_row_bytes);
            }

            cam_shm_publish_slot_with_fps(
                shm, next_slot, (uint32_t)shm_out_w, (uint32_t)src_h, last_fps_x10, sig_state, &seq);
            current_slot = next_slot;

            if (seq == 1u || (seq % pipe_cfg.log_frame_interval) == 0u) {
                uint64_t now_ms = mono_ms();
                uint32_t fps_x10 = (seq == 1u)
                    ? 0u
                    : cam_measure_fps_x10((uint32_t)(dma_frames - rate_window_dma),
                                          (now_ms > rate_window_ms) ? (now_ms - rate_window_ms) : 0u);
                if (fps_x10 > 0u) {
                    last_fps_x10 = fps_x10;
                }
                rate_window_ms = now_ms;
                rate_window_dma = dma_frames;
                cam_log("V4L2_CAM_FRAME: seq=%u dma=%llu bytes=%u sig=%u slot=%u deint=%s fps_x10=%u\n",
                        seq, (unsigned long long)dma_frames, b.bytesused, sig_state, next_slot,
                        pipe_cfg.mode_name, fps_x10);
            }
        } else if (!presented_zero_copy && (dma_frames % pipe_cfg.warm_dma_log_interval) == 0u) {
            uint64_t now_ms = mono_ms();
            uint32_t fps_x10 = cam_measure_fps_x10(
                (uint32_t)(dma_frames - rate_window_dma),
                (now_ms > rate_window_ms) ? (now_ms - rate_window_ms) : 0u);
            if (fps_x10 > 0u) {
                last_fps_x10 = fps_x10;
            }
            rate_window_ms = now_ms;
            rate_window_dma = dma_frames;
            cam_log("V4L2_CAM_WARM_DMA: dma=%llu published_seq=%u bytes=%u ipc=%d held=%u deint=%s fps_x10=%u\n",
                    (unsigned long long)dma_frames, seq, b.bytesused,
                    (ipc_fd >= 0) ? 1 : 0, dmabuf_ring.held_count, pipe_cfg.mode_name, fps_x10);
        }

        if (!presented_zero_copy) {
            if (xioctl(fd, VIDIOC_QBUF, &b) < 0) {
                cam_log("V4L2_CAM_ERR: VIDIOC_QBUF[%u] failed: %s\n", b.index, strerror(errno));
                break;
            }
            cam_dmabuf_ring_on_qbuf(&dmabuf_ring, b.index);
        }
    }

    hdr->active = 0u;
    hdr->reserved[2] = (i2c_fd >= 0) ? CAM_SIGNAL_WARMING : CAM_SIGNAL_LEGACY;
    __sync_synchronize();
    if (ipc_fd >= 0) {
        uint32_t stop_cmd = CAM_IPC_CMD_STOP;
        ssize_t r;
        do {
            r = send(ipc_fd, &stop_cmd, sizeof(stop_cmd), MSG_DONTWAIT | MSG_NOSIGNAL);
        } while (r < 0 && errno == EINTR);
        (void)r;
        close(ipc_fd);
        ipc_fd = -1;
    }
    if (stream_active) {
        xioctl(fd, VIDIOC_STREAMOFF, &type);
        stream_active = 0;
    }
    cam_log("V4L2_CAM_STOP: published_seq=%u dma=%llu deint=%s cycles_on=%u cycles_off=%u\n",
            seq, (unsigned long long)dma_frames, pipe_cfg.mode_name,
            stream_gate.streamon_count, stream_gate.streamoff_count);

cleanup:
    cam_state_shm_close(&state_shm);
    if (stream_active && fd >= 0) {
        xioctl(fd, VIDIOC_STREAMOFF, &type);
        stream_active = 0;
    }
    if (ipc_fd >= 0) {
        close(ipc_fd);
        ipc_fd = -1;
    }
    if (ipc_listen_fd >= 0) {
        close(ipc_listen_fd);
        ipc_listen_fd = -1;
        (void)cam_safe_unlink_socket(cam_sock_path);
    }
    for (unsigned i = 0; i < nbufs; i++) {
        if (dmabuf_fds[i] >= 0) {
            close(dmabuf_fds[i]);
        }
        if (bufs[i] != NULL) {
            munmap(bufs[i], blens[i]);
        }
    }
    if (i2c_fd >= 0) {
        close(i2c_fd);
    }
    if (fd >= 0) {
        close(fd);
        fd = -1;
    }
    munmap(shm, CAM_SHM_TOTAL_BYTES);
    if (vdic_fallback_reason != NULL && !g_stop) {
        trigger_vdic_weave_fallback(vdic_fallback_reason);
        return 1;
    }
    return g_stop ? 0 : 1;
}
