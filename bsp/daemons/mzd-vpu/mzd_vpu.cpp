// SPDX-License-Identifier: GPL-3.0-or-later
// mzd-vpu — Hardware Video Decoder Daemon (CODA960 VPU -> Linux imx-drm DMABUF L1 Server)
//
// True Zero-Lag Event-Driven CODA960 VPU -> Linux imx-drm YUV420/NV12 Hardware Overlay:
//   - Single non-blocking `poll({stream_listen, stream_fd, vpu_fd, video_listen, video_client})` event loop!
//   - Eliminates the synchronous `read_exact(STDIN)` 1-frame CODA960 capture phase lock:
//     every decoded frame is `DQBUF`'d and sent via 20-byte `PRESENT(buf_idx)` the exact
//     millisecond CODA960 raises `POLLIN` (~3 ms), never trapped for the next inter-frame gap!
//   - Binds `/run/mzd/video.sock` (`AF_UNIX`, `SOCK_SEQPACKET`, `0660`, fail-closed single-consumer
//     L1 server) and exports 8 CMA capture buffers ONCE via `VIDIOC_EXPBUF` + `SCM_RIGHTS` immediately
//     on `accept4()` (`< 1 ms`) or CODA960 allocation.
//   - Boot Pre-Warm Daemon Mode (`--daemon`):
//     * Pre-warms CODA960 (`SEQ_INIT` + DPB + 8x CAPTURE CMA alloc + `VIDIOC_EXPBUF`) at boot
//       using an embedded 800x480 Constrained Baseline SPS+PPS+IDR black frame (silently
//       discarded via sentinel timestamp — zero black flash on glass!).
//     * Listens on `/run/mzd/vpu-stream.sock` (`AF_UNIX`, `SOCK_STREAM`, `0660`).
//     * Standard stdin invocations auto-attach as a <1 ms zero-init relay when the daemon
//       socket is live (falls back transparently to standalone decode if daemon is absent or
//       `--standalone` is passed).
//   - Expands stdin pipe to 1 MiB (`F_SETPIPE_SZ`) and output bitstream buffer to 512 KiB.
//   - Cleanly falls back to OpenH264 NEON + SHM (`/run/mzd/video.shm`, `0640`) if VPU
//     or DRM overlay IPC is unavailable. Zero `/dev/mem` access anywhere!

#include <arm_neon.h>
#include <climits>
#include <csignal>
#include <cstdarg>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <deque>
#include <errno.h>
#include <fcntl.h>
#include <linux/videodev2.h>
#include <poll.h>
#include <string>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>
#include <vector>
#ifdef GL_ENABLE_OPENH264
#include <wels/codec_api.h>
#endif

#include "prewarm_h264.h"
#include "sps_policy.h"

#ifndef F_SETPIPE_SZ
#define F_SETPIPE_SZ 1031
#endif

static constexpr uint32_t SHM_MAGIC = 0x474C5052u; // "GLPR"
static constexpr int DST_W = 800;
static constexpr int DST_H = 480;
static constexpr size_t HEADER_BYTES = 64;
static constexpr size_t FRAME_BYTES = DST_W * DST_H * 4;
static constexpr size_t TOTAL_BYTES = HEADER_BYTES + FRAME_BYTES;
static constexpr const char* VIDEO_SOCK_PATH = "/run/mzd/video.sock";
static constexpr const char* STREAM_SOCK_PATH = "/run/mzd/vpu-stream.sock";
static constexpr const char* FLIGHTREC_SOCK_PATH = "/run/mzd/flightrec.sock";
// Sentinel `v4l2_buffer.timestamp.tv_usec` tag identifying synthetic pre-warm frames.
static constexpr uint32_t PREWARM_TAG_SEQ = 0x7FFFFFFEu;

static volatile sig_atomic_t g_stop_requested = 0;

static void handle_stop_signal(int) {
    g_stop_requested = 1;
}

// Binary IPC protocol matching `crates/greenlight-daemon/src/video_ipc.rs`
static constexpr uint32_t CMD_REGISTER_BUFFERS = 1;
static constexpr uint32_t CMD_PRESENT = 2;
static constexpr uint32_t CMD_STOP = 3;
static constexpr uint32_t CMD_RELEASE = 10;

struct RegisterBuffersMsg {
    uint32_t cmd;
    uint32_t count;
    uint32_t width;
    uint32_t height;
    uint32_t y_stride;
    uint32_t u_offset;
    uint32_t v_offset;
    uint32_t uv_stride;
    uint32_t buf_size;
};

struct PresentMsg {
    uint32_t cmd;
    uint32_t buf_idx;
    uint32_t seq;
    uint32_t fps_x10;
    /// Drive #8 Auto Pearl <-> Night right-edge luma: `0x100 | avg_y (0..255)` when valid, `0` if unavailable.
    uint32_t right_edge_luma;
};

static inline uint32_t sample_nv12_right_edge_luma(
    const void* y_mem, size_t buf_len, int w, int h, int stride)
{
    if (!y_mem || w < 780 || h < 340 || stride < 780) return 0;
    const size_t min_bytes = static_cast<size_t>(stride) * 340u;
    if (buf_len < min_bytes) return 0;
    const uint8_t* y = static_cast<const uint8_t*>(y_mem);
    static const int kXs[4] = {688, 718, 748, 778};
    static const int kYs[4] = {150, 210, 270, 330};
    uint32_t sum = 0;
    for (int j = 0; j < 4; ++j) {
        const uint8_t* row = y + static_cast<size_t>(kYs[j]) * static_cast<size_t>(stride);
        for (int i = 0; i < 4; ++i) {
            sum += row[kXs[i]];
        }
    }
    return 0x100u | ((sum + 8u) >> 4);
}

struct ReleaseMsg {
    uint32_t cmd;
    uint32_t buf_idx;
};

static_assert(sizeof(RegisterBuffersMsg) == 36, "RegisterBuffersMsg wire ABI must be 36 bytes");
static_assert(sizeof(PresentMsg) == 20, "PresentMsg wire ABI must be 20 bytes");
static_assert(sizeof(ReleaseMsg) == 8, "ReleaseMsg wire ABI must be 8 bytes");

static inline uint64_t now_us() {
    struct timespec ts{};
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return static_cast<uint64_t>(ts.tv_sec) * 1000000ULL + static_cast<uint64_t>(ts.tv_nsec) / 1000ULL;
}

static inline double now_ms() {
    return static_cast<double>(now_us()) / 1000.0;
}

// Unified CLOCK_MONOTONIC timestamped diagnostic logger (`[<mono_s>.<ms>] ...`),
// matching dmesg, /proc/uptime, greenlightd, carplay-rx, and telemetry.jsonl 1:1.
// NOTE: `BOOT_STAGE` lines stay unprefixed at column 0 for `grep '^BOOT_STAGE '`.
static void vpu_log(const char* fmt, ...) __attribute__((format(printf, 1, 2)));
static void vpu_log(const char* fmt, ...) {
    uint64_t ms = now_us() / 1000ULL;
    fprintf(stderr, "[%llu.%03llu] ",
            static_cast<unsigned long long>(ms / 1000ULL),
            static_cast<unsigned long long>(ms % 1000ULL));
    va_list ap;
    va_start(ap, fmt);
    vfprintf(stderr, fmt, ap);
    va_end(ap);
}

// Non-blocking Flight Recorder Unix datagram emitter (zero hot-path stalls!)
class FlightVpuEmitter {
public:
    int fd = -1;
    struct sockaddr_un addr{};

    FlightVpuEmitter() {
        fd = socket(AF_UNIX, SOCK_DGRAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
        if (fd >= 0) {
            int sz = 512 * 1024;
            setsockopt(fd, SOL_SOCKET, SO_SNDBUF, &sz, sizeof(sz));
        }
        const char* rec_sock = getenv("MZD_FLIGHTREC_SOCK");
        if (!rec_sock || rec_sock[0] == '\0') rec_sock = getenv("GL_FLIGHTREC_SOCK");
        if (!rec_sock || rec_sock[0] == '\0') rec_sock = FLIGHTREC_SOCK_PATH;
        addr.sun_family = AF_UNIX;
        strncpy(addr.sun_path, rec_sock, sizeof(addr.sun_path) - 1);
    }

    ~FlightVpuEmitter() {
        if (fd >= 0) close(fd);
    }

    void send_json(const char* buf, size_t len) const {
        if (fd < 0 || len == 0) return;
        sendto(fd, buf, len, MSG_DONTWAIT, reinterpret_cast<const struct sockaddr*>(&addr), sizeof(addr));
    }

    void emit_sps(uint32_t bytes, uint16_t w, uint16_t h) const {
        char buf[256];
        int n = snprintf(buf, sizeof(buf),
                         "{\"ts_us\":%llu,\"src\":\"vpu\",\"t\":\"vpu_sps\",\"bytes\":%u,\"w\":%u,\"h\":%u}",
                         static_cast<unsigned long long>(now_us()), bytes, w, h);
        if (n > 0 && n < static_cast<int>(sizeof(buf))) send_json(buf, static_cast<size_t>(n));
    }

    void emit_frame(uint32_t seq, uint32_t in_seq, int lag, uint32_t bytes, bool idr,
                    uint32_t read_gap_us, uint32_t vpu_us, uint32_t present_us) const {
        char buf[320];
        int n = snprintf(buf, sizeof(buf),
                         "{\"ts_us\":%llu,\"src\":\"vpu\",\"t\":\"vpu_frame\",\"seq\":%u,\"in_seq\":%u,"
                         "\"lag\":%d,\"bytes\":%u,\"idr\":%s,\"read_gap_us\":%u,\"vpu_us\":%u,\"present_us\":%u}",
                         static_cast<unsigned long long>(now_us()), seq, in_seq, lag, bytes,
                         idr ? "true" : "false", read_gap_us, vpu_us, present_us);
        if (n > 0 && n < static_cast<int>(sizeof(buf))) send_json(buf, static_cast<size_t>(n));
    }

    void emit_err(const char* msg) const {
        char buf[320];
        int n = snprintf(buf, sizeof(buf),
                         "{\"ts_us\":%llu,\"src\":\"vpu\",\"t\":\"vpu_err\",\"msg\":\"%s\"}",
                         static_cast<unsigned long long>(now_us()), msg);
        if (n > 0 && n < static_cast<int>(sizeof(buf))) send_json(buf, static_cast<size_t>(n));
    }

    void emit_boot_stage(const char* stage, uint64_t ts_us, double elapsed_ms = -1.0,
                         const char* detail = nullptr) const {
        char buf[384];
        int n = 0;
        if (elapsed_ms >= 0.0 && detail) {
            n = snprintf(buf, sizeof(buf),
                         "{\"ts_us\":%llu,\"src\":\"vpu\",\"t\":\"boot_stage\",\"stage\":\"%s\","
                         "\"elapsed_ms\":%.3f,\"detail\":\"%s\"}",
                         static_cast<unsigned long long>(ts_us), stage, elapsed_ms, detail);
        } else if (elapsed_ms >= 0.0) {
            n = snprintf(buf, sizeof(buf),
                         "{\"ts_us\":%llu,\"src\":\"vpu\",\"t\":\"boot_stage\",\"stage\":\"%s\","
                         "\"elapsed_ms\":%.3f}",
                         static_cast<unsigned long long>(ts_us), stage, elapsed_ms);
        } else if (detail) {
            n = snprintf(buf, sizeof(buf),
                         "{\"ts_us\":%llu,\"src\":\"vpu\",\"t\":\"boot_stage\",\"stage\":\"%s\","
                         "\"detail\":\"%s\"}",
                         static_cast<unsigned long long>(ts_us), stage, detail);
        } else {
            n = snprintf(buf, sizeof(buf),
                         "{\"ts_us\":%llu,\"src\":\"vpu\",\"t\":\"boot_stage\",\"stage\":\"%s\"}",
                         static_cast<unsigned long long>(ts_us), stage);
        }
        if (n > 0 && n < static_cast<int>(sizeof(buf))) send_json(buf, static_cast<size_t>(n));
    }
};

static bool ensure_parent_dir_no_symlink(const std::string& path, mode_t mode);

// Lock-free 16 MiB /dev/shm/mzd-vpu-h264.ring writer (optional flight-recorder H.264 bitstream ring)
class H264RingWriter {
public:
    static constexpr uint32_t RING_MAGIC = 0x31524C47u;  // "GLR1"
    static constexpr uint32_t ENTRY_MAGIC = 0x46524C47u; // "GLRF"
    static constexpr uint32_t WRAP_MAGIC = 0x57524C47u;  // "GLRW"
    static constexpr size_t HDR_BYTES = 4096;
    static constexpr size_t DATA_BYTES = 16 * 1024 * 1024;
    static constexpr size_t TOTAL_BYTES = HDR_BYTES + DATA_BYTES;

    int fd = -1;
    uint8_t* base = nullptr;
    uint32_t write_pos = 0;
    uint64_t write_epoch = 0;
    uint64_t total_frames = 0;

    void open_ring() {
        if (getenv("MZD_DISABLE_H264_RING") != nullptr || getenv("GL_DISABLE_H264_RING") != nullptr) return;
        const char* ring_env = getenv("MZD_VPU_H264_RING");
        const char* ring_path = (ring_env != nullptr && ring_env[0] != '\0')
            ? ring_env
            : "/dev/shm/mzd-vpu-h264.ring";
        if (!ensure_parent_dir_no_symlink(ring_path, 0750)) return;
        fd = open(ring_path, O_RDWR | O_CREAT | O_NOFOLLOW | O_CLOEXEC, 0600);
        if (fd < 0) return;
        if (ftruncate(fd, TOTAL_BYTES) < 0) { close(fd); fd = -1; return; }
        void* m = mmap(nullptr, TOTAL_BYTES, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
        if (m == MAP_FAILED) { close(fd); fd = -1; return; }
        base = static_cast<uint8_t*>(m);
        memset(base, 0, HDR_BYTES);
        put_u32(0, RING_MAGIC);
        put_u32(4, 1);
        put_u32(8, static_cast<uint32_t>(DATA_BYTES));
        put_u32(12, 0);
        put_u64(16, 0);
        put_u64(24, 0);
        put_u32(32, DST_W);
        put_u32(36, DST_H);
        put_u32(40, 0);
        __sync_synchronize();
    }

    ~H264RingWriter() {
        if (base) munmap(base, TOTAL_BYTES);
        if (fd >= 0) close(fd);
    }

    void update_sps(const uint8_t* data, size_t len) {
        if (!base || len == 0) return;
        size_t clen = (len > 2048) ? 2048 : len;
        memcpy(base + 48, data, clen);
        __sync_synchronize();
        put_u32(40, static_cast<uint32_t>(clen));
    }

    void push_frame(uint32_t seq, uint32_t flags, const uint8_t* p1, size_t l1, const uint8_t* p2, size_t l2) {
        if (!base) return;
        size_t payload = l1 + l2;
        if (payload == 0 || payload > 1024 * 1024) return;
        size_t total = (24 + payload + 7) & ~size_t(7);
        uint8_t* ring = base + HDR_BYTES;
        if (write_pos + total + 24 > DATA_BYTES) {
            if (write_pos + 4 <= DATA_BYTES) {
                uint32_t wm = WRAP_MAGIC;
                memcpy(ring + write_pos, &wm, 4);
            }
            write_epoch += (DATA_BYTES - write_pos);
            write_pos = 0;
        }
        uint8_t* dst = ring + write_pos;
        uint32_t em = ENTRY_MAGIC;
        uint32_t plen = static_cast<uint32_t>(payload);
        uint64_t ts = now_us();
        memcpy(dst + 0, &em, 4);
        memcpy(dst + 4, &plen, 4);
        memcpy(dst + 8, &ts, 8);
        memcpy(dst + 16, &seq, 4);
        memcpy(dst + 20, &flags, 4);
        if (l1 > 0) memcpy(dst + 24, p1, l1);
        if (l2 > 0) memcpy(dst + 24 + l1, p2, l2);
        __sync_synchronize();
        write_pos += static_cast<uint32_t>(total);
        write_epoch += total;
        total_frames++;
        put_u32(12, write_pos);
        put_u64(16, write_epoch);
        put_u64(24, total_frames);
    }

private:
    void put_u32(size_t off, uint32_t v) { memcpy(base + off, &v, 4); }
    void put_u64(size_t off, uint64_t v) { memcpy(base + off, &v, 8); }
};

static bool find_start_code(const uint8_t* data, size_t len, size_t from,
                            size_t& sc_start, size_t& nal_start) {
    for (size_t i = from; i + 3 < len; ++i) {
        if (data[i] == 0 && data[i + 1] == 0) {
            if (data[i + 2] == 1) {
                sc_start = i;
                nal_start = i + 3;
                return true;
            }
            if (i + 4 < len && data[i + 2] == 0 && data[i + 3] == 1) {
                sc_start = i;
                nal_start = i + 4;
                return true;
            }
        }
    }
    return false;
}

static bool has_nal_type(const uint8_t* data, size_t len, uint8_t target) {
    size_t pos = 0, sc = 0, nal = 0;
    while (find_start_code(data, len, pos, sc, nal)) {
        if (nal < len && (data[nal] & 0x1F) == target) return true;
        pos = nal;
    }
    return false;
}

static bool extract_nal_payload(const uint8_t* data, size_t len, uint8_t target,
                                std::vector<uint8_t>& out) {
    size_t pos = 0, sc = 0, nal = 0;
    while (find_start_code(data, len, pos, sc, nal)) {
        size_t next_sc = len, next_nal = len;
        bool has_next = find_start_code(data, len, nal, next_sc, next_nal);
        size_t nal_end = has_next ? next_sc : len;
        if (nal < nal_end && (data[nal] & 0x1F) == target) {
            out.assign(data + nal, data + nal_end);
            return true;
        }
        if (!has_next) break;
        pos = next_sc;
    }
    return false;
}

static void format_sps_hex(const std::vector<uint8_t>& sps, char* buf, size_t cap) {
    if (!buf || cap == 0) return;
    size_t pos = 0;
    size_t max_bytes = sps.size() < 32 ? sps.size() : 32;
    for (size_t i = 0; i < max_bytes && pos + 2 < cap; ++i) {
        int n = snprintf(buf + pos, cap - pos, "%02x", sps[i]);
        if (n <= 0) break;
        pos += static_cast<size_t>(n);
    }
    buf[pos] = '\0';
}

static int xioctl(int fd, unsigned long req, void* arg) {
    int r;
    do { r = ioctl(fd, req, arg); } while (r == -1 && errno == EINTR);
    return r;
}

static bool has_vcl_slice(const uint8_t* data, size_t len) {
    size_t pos = 0, sc = 0, nal = 0;
    while (find_start_code(data, len, pos, sc, nal)) {
        if (nal < len) {
            uint8_t nt = data[nal] & 0x1F;
            if (nt == 1 || nt == 5) return true;
        }
        pos = nal;
    }
    return false;
}

// Fast ARMv7 NEON YUV420p -> BGRA8888 fallback (only used if SW OpenH264 or SHM fallback runs)
static void yuv420_to_bgra_neon(
    const uint8_t* y_plane, const uint8_t* u_plane, const uint8_t* v_plane,
    int y_stride, int uv_stride, uint8_t* dst_bgra)
{
    const int16x8_t c128 = vdupq_n_s16(128);
    const int16x8_t c_rv = vdupq_n_s16(180);
    const int16x8_t c_gu = vdupq_n_s16(44);
    const int16x8_t c_gv = vdupq_n_s16(91);
    const int16x8_t c_bu = vdupq_n_s16(227);
    const uint8x8_t alpha = vdup_n_u8(255);

    for (int dy = 0; dy < DST_H; dy += 2) {
        const uint8_t* y0_row = y_plane + dy * y_stride;
        const uint8_t* y1_row = y0_row + y_stride;
        const uint8_t* u_row = u_plane + (dy >> 1) * uv_stride;
        const uint8_t* v_row = v_plane + (dy >> 1) * uv_stride;
        uint8_t* d0_row = dst_bgra + dy * (DST_W * 4);
        uint8_t* d1_row = d0_row + (DST_W * 4);

        for (int x = 0; x < DST_W; x += 16) {
            uint8x16_t y0_16 = vld1q_u8(y0_row + x);
            uint8x16_t y1_16 = vld1q_u8(y1_row + x);
            uint8x8_t u8 = vld1_u8(u_row + (x >> 1));
            uint8x8_t v8 = vld1_u8(v_row + (x >> 1));
            uint8x8x2_t u_zip = vzip_u8(u8, u8);
            uint8x8x2_t v_zip = vzip_u8(v8, v8);

            for (int half = 0; half < 2; ++half) {
                int16x8_t u_s = vsubq_s16(vreinterpretq_s16_u16(vmovl_u8(u_zip.val[half])), c128);
                int16x8_t v_s = vsubq_s16(vreinterpretq_s16_u16(vmovl_u8(v_zip.val[half])), c128);
                int16x8_t dr = vshrq_n_s16(vmulq_s16(v_s, c_rv), 7);
                int16x8_t dg = vshrq_n_s16(vaddq_s16(vmulq_s16(u_s, c_gu), vmulq_s16(v_s, c_gv)), 7);
                int16x8_t db = vshrq_n_s16(vmulq_s16(u_s, c_bu), 7);

                int16x8_t y0_s = vreinterpretq_s16_u16(vmovl_u8((half == 0) ? vget_low_u8(y0_16) : vget_high_u8(y0_16)));
                uint8x8x4_t bgra0;
                bgra0.val[0] = vqmovun_s16(vaddq_s16(y0_s, db));
                bgra0.val[1] = vqmovun_s16(vsubq_s16(y0_s, dg));
                bgra0.val[2] = vqmovun_s16(vaddq_s16(y0_s, dr));
                bgra0.val[3] = alpha;
                vst4_u8(d0_row + (x + half * 8) * 4, bgra0);

                int16x8_t y1_s = vreinterpretq_s16_u16(vmovl_u8((half == 0) ? vget_low_u8(y1_16) : vget_high_u8(y1_16)));
                uint8x8x4_t bgra1;
                bgra1.val[0] = vqmovun_s16(vaddq_s16(y1_s, db));
                bgra1.val[1] = vqmovun_s16(vsubq_s16(y1_s, dg));
                bgra1.val[2] = vqmovun_s16(vaddq_s16(y1_s, dr));
                bgra1.val[3] = alpha;
                vst4_u8(d1_row + (x + half * 8) * 4, bgra1);
            }
        }
    }
}

// Fast ARMv7 NEON NV12 (semi-planar interleaved UV) -> BGRA8888 fallback (P1-2)
static void nv12_to_bgra_neon(
    const uint8_t* y_plane, const uint8_t* uv_plane,
    int y_stride, int uv_stride, uint8_t* dst_bgra)
{
    const int16x8_t c128 = vdupq_n_s16(128);
    const int16x8_t c_rv = vdupq_n_s16(180);
    const int16x8_t c_gu = vdupq_n_s16(44);
    const int16x8_t c_gv = vdupq_n_s16(91);
    const int16x8_t c_bu = vdupq_n_s16(227);
    const uint8x8_t alpha = vdup_n_u8(255);

    for (int dy = 0; dy < DST_H; dy += 2) {
        const uint8_t* y0_row = y_plane + dy * y_stride;
        const uint8_t* y1_row = y0_row + y_stride;
        const uint8_t* uv_row = uv_plane + (dy >> 1) * uv_stride;
        uint8_t* d0_row = dst_bgra + dy * (DST_W * 4);
        uint8_t* d1_row = d0_row + (DST_W * 4);

        for (int x = 0; x < DST_W; x += 16) {
            uint8x16_t y0_16 = vld1q_u8(y0_row + x);
            uint8x16_t y1_16 = vld1q_u8(y1_row + x);
            uint8x8x2_t uv = vld2_u8(uv_row + x);
            uint8x8x2_t u_zip = vzip_u8(uv.val[0], uv.val[0]);
            uint8x8x2_t v_zip = vzip_u8(uv.val[1], uv.val[1]);

            for (int half = 0; half < 2; ++half) {
                int16x8_t u_s = vsubq_s16(vreinterpretq_s16_u16(vmovl_u8(u_zip.val[half])), c128);
                int16x8_t v_s = vsubq_s16(vreinterpretq_s16_u16(vmovl_u8(v_zip.val[half])), c128);
                int16x8_t dr = vshrq_n_s16(vmulq_s16(v_s, c_rv), 7);
                int16x8_t dg = vshrq_n_s16(vaddq_s16(vmulq_s16(u_s, c_gu), vmulq_s16(v_s, c_gv)), 7);
                int16x8_t db = vshrq_n_s16(vmulq_s16(u_s, c_bu), 7);

                int16x8_t y0_s = vreinterpretq_s16_u16(vmovl_u8((half == 0) ? vget_low_u8(y0_16) : vget_high_u8(y0_16)));
                uint8x8x4_t bgra0;
                bgra0.val[0] = vqmovun_s16(vaddq_s16(y0_s, db));
                bgra0.val[1] = vqmovun_s16(vsubq_s16(y0_s, dg));
                bgra0.val[2] = vqmovun_s16(vaddq_s16(y0_s, dr));
                bgra0.val[3] = alpha;
                vst4_u8(d0_row + (x + half * 8) * 4, bgra0);

                int16x8_t y1_s = vreinterpretq_s16_u16(vmovl_u8((half == 0) ? vget_low_u8(y1_16) : vget_high_u8(y1_16)));
                uint8x8x4_t bgra1;
                bgra1.val[0] = vqmovun_s16(vaddq_s16(y1_s, db));
                bgra1.val[1] = vqmovun_s16(vsubq_s16(y1_s, dg));
                bgra1.val[2] = vqmovun_s16(vaddq_s16(y1_s, dr));
                bgra1.val[3] = alpha;
                vst4_u8(d1_row + (x + half * 8) * 4, bgra1);
            }
        }
    }
}

static bool safe_unlink_socket(const std::string& sock_path);

static bool ensure_parent_dir_no_symlink(const std::string& path, mode_t mode) {
    if (path.empty()) return false;
    size_t slash = path.rfind('/');
    if (slash == std::string::npos || slash == 0) return true;
    std::string dir = path.substr(0, slash);
    struct stat st{};
    if (lstat(dir.c_str(), &st) == 0) {
        if (!S_ISDIR(st.st_mode)) {
            vpu_log("vpu parent path is not a real directory: %s\n", dir.c_str());
            return false;
        }
        return true;
    }
    if (errno != ENOENT) {
        vpu_log("vpu lstat parent dir %s failed: %s\n", dir.c_str(), strerror(errno));
        return false;
    }
    if (mkdir(dir.c_str(), mode) == 0) {
        return true;
    }
    if (errno == EEXIST && lstat(dir.c_str(), &st) == 0 && S_ISDIR(st.st_mode)) {
        return true;
    }
    vpu_log("vpu parent dir %s invalid or mkdir failed: %s\n", dir.c_str(), strerror(errno));
    return false;
}

// Hardened fail-closed single-consumer L1 `SOCK_SEQPACKET` server for `/run/mzd/video.sock`.
struct VideoIpcServer {
    int listen_fd = -1;
    int fd = -1;
    std::string sock_path = VIDEO_SOCK_PATH;
    bool bound_listener = false;

    static bool probe_existing_seqpacket(const std::string& path) {
        int s = socket(AF_UNIX, SOCK_SEQPACKET | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
        if (s < 0) return false;
        struct sockaddr_un addr{};
        addr.sun_family = AF_UNIX;
        if (path.size() >= sizeof(addr.sun_path)) {
            close(s);
            return false;
        }
        strncpy(addr.sun_path, path.c_str(), sizeof(addr.sun_path) - 1);
        bool alive = (connect(s, reinterpret_cast<struct sockaddr*>(&addr), sizeof(addr)) == 0);
        close(s);
        return alive;
    }

    bool bind_listener() {
        if (listen_fd >= 0) return true;
        if (sock_path.empty()) return false;
        if (!ensure_parent_dir_no_symlink(sock_path, 0750)) {
            return false;
        }

        struct stat st{};
        if (lstat(sock_path.c_str(), &st) == 0) {
            if (!S_ISSOCK(st.st_mode)) {
                vpu_log("vpu video path exists and is not a socket: %s\n", sock_path.c_str());
                return false;
            }
            if (probe_existing_seqpacket(sock_path)) {
                vpu_log("vpu video socket already served by active instance: %s\n", sock_path.c_str());
                return false;
            }
            if (unlink(sock_path.c_str()) != 0) {
                perror("vpu unlink stale video socket");
                return false;
            }
        } else if (errno != ENOENT) {
            perror("vpu lstat video socket");
            return false;
        }

        struct sockaddr_un addr{};
        addr.sun_family = AF_UNIX;
        if (sock_path.size() >= sizeof(addr.sun_path)) {
            vpu_log("vpu video socket path too long: %s\n", sock_path.c_str());
            return false;
        }
        int s = socket(AF_UNIX, SOCK_SEQPACKET | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
        if (s < 0) {
            perror("vpu video socket");
            return false;
        }
        strncpy(addr.sun_path, sock_path.c_str(), sizeof(addr.sun_path) - 1);
        if (bind(s, reinterpret_cast<struct sockaddr*>(&addr), sizeof(addr)) != 0) {
            perror("vpu video bind");
            close(s);
            return false;
        }
        chmod(sock_path.c_str(), 0660);
        if (listen(s, 4) != 0) {
            perror("vpu video listen");
            close(s);
            safe_unlink_socket(sock_path);
            return false;
        }
        listen_fd = s;
        bound_listener = true;
        vpu_log("CODA960_VPU_IPC: listening sock=%s mode=0660 single_consumer=1\n", sock_path.c_str());
        return true;
    }

    bool peer_is_dead() const {
        if (fd < 0) return true;
        struct pollfd pfd{fd, POLLIN | POLLHUP | POLLERR, 0};
        int pr;
        do {
            pr = poll(&pfd, 1, 0);
        } while (pr < 0 && errno == EINTR);
        if (pr > 0 && (pfd.revents & (POLLHUP | POLLERR | POLLNVAL)) != 0) {
            return true;
        }
        uint8_t probe = 0;
        ssize_t r;
        do {
            r = recv(fd, &probe, sizeof(probe), MSG_PEEK | MSG_DONTWAIT);
        } while (r < 0 && errno == EINTR);
        if (r == 0) return true;
        if (r < 0 && errno != EAGAIN && errno != EWOULDBLOCK) return true;
        return false;
    }

    // Accept pending Guest connections on `/run/mzd/video.sock` with fail-closed single-consumer
    // enforcement: rejects concurrent newcomers while active consumer is alive, immediately evicts
    // dead peers on POLLHUP/EOF and invokes `on_reclaim()` so display buffers return to CODA960.
    // Returns true iff a new consumer was accepted.
    template <typename ReclaimFn>
    bool accept_pending(ReclaimFn&& on_reclaim) {
        if (listen_fd < 0) return false;
        bool accepted_new = false;
        while (true) {
            int cfd = accept4(listen_fd, nullptr, nullptr, SOCK_NONBLOCK | SOCK_CLOEXEC);
            if (cfd < 0) {
                if (errno == EINTR) continue;
                break;
            }
            if (fd >= 0) {
                on_reclaim();
                if (fd >= 0 && peer_is_dead()) {
                    close_client();
                    on_reclaim();
                }
            }
            if (fd >= 0) {
                // Fail-closed single active consumer: never kick a live Guest mid-projection!
                close(cfd);
                vpu_log("CODA960_VPU_IPC: reject_busy sock=%s (active consumer alive)\n", sock_path.c_str());
                continue;
            }
            fd = cfd;
            accepted_new = true;
            vpu_log("CODA960_VPU_IPC: accepted consumer sock=%s fd=%d\n", sock_path.c_str(), cfd);
        }
        return accepted_new;
    }

    bool send_stop() {
        if (fd < 0) return false;
        uint32_t stop_cmd = CMD_STOP;
        ssize_t r;
        do {
            r = send(fd, &stop_cmd, sizeof(stop_cmd), MSG_DONTWAIT | MSG_NOSIGNAL);
        } while (r < 0 && errno == EINTR);
        if (r != static_cast<ssize_t>(sizeof(stop_cmd))) {
            // Even on EAGAIN, close client fd so the Guest unconditionally receives EOF ->
            // VideoEvent::Stopped instead of staying stranded with a frozen overlay!
            close(fd);
            fd = -1;
            return false;
        }
        return true;
    }

    void close_client() {
        if (fd >= 0) {
            uint32_t stop_cmd = CMD_STOP;
            ssize_t r;
            do {
                r = send(fd, &stop_cmd, sizeof(stop_cmd), MSG_DONTWAIT | MSG_NOSIGNAL);
            } while (r < 0 && errno == EINTR);
            close(fd);
            fd = -1;
        }
    }

    void close_listener() {
        close_client();
        if (listen_fd >= 0) {
            close(listen_fd);
            listen_fd = -1;
        }
        if (bound_listener) {
            safe_unlink_socket(sock_path);
            bound_listener = false;
        }
    }

    bool send_register_buffers(const RegisterBuffersMsg& info, const int* fds, int count) {
        if (fd < 0 || count <= 0 || count > 16) return false;
        struct msghdr msg{};
        struct iovec iov{};
        iov.iov_base = const_cast<RegisterBuffersMsg*>(&info);
        iov.iov_len = sizeof(info);
        msg.msg_iov = &iov;
        msg.msg_iovlen = 1;

        char cbuf[CMSG_SPACE(sizeof(int) * 16)];
        memset(cbuf, 0, sizeof(cbuf));
        msg.msg_control = cbuf;
        msg.msg_controllen = CMSG_SPACE(sizeof(int) * count);

        struct cmsghdr* cmsg = CMSG_FIRSTHDR(&msg);
        cmsg->cmsg_level = SOL_SOCKET;
        cmsg->cmsg_type = SCM_RIGHTS;
        cmsg->cmsg_len = CMSG_LEN(sizeof(int) * count);
        memcpy(CMSG_DATA(cmsg), fds, sizeof(int) * count);

        ssize_t r;
        do {
            r = sendmsg(fd, &msg, MSG_DONTWAIT | MSG_NOSIGNAL);
        } while (r < 0 && errno == EINTR);
        if (r != static_cast<ssize_t>(sizeof(info))) {
            perror("video_ipc send_register_buffers");
            close_client();
            return false;
        }
        return true;
    }

    bool send_present(uint32_t buf_idx, uint32_t seq, uint32_t fps_x10, uint32_t right_edge_luma = 0) {
        if (fd < 0) return false;
        PresentMsg m{CMD_PRESENT, buf_idx, seq, fps_x10, right_edge_luma};
        ssize_t r = send(fd, &m, sizeof(m), MSG_DONTWAIT | MSG_NOSIGNAL);
        if (r != static_cast<ssize_t>(sizeof(m))) {
            if (errno == EAGAIN || errno == EWOULDBLOCK) return false;
            close_client();
            return false;
        }
        return true;
    }

    template <typename Fn>
    void drain_releases(Fn&& on_release) {
        if (fd < 0) return;
        while (fd >= 0) {
            ReleaseMsg m{};
            struct iovec iov{};
            iov.iov_base = &m;
            iov.iov_len = sizeof(m);
            struct msghdr msg{};
            msg.msg_iov = &iov;
            msg.msg_iovlen = 1;
            ssize_t r = recvmsg(fd, &msg, MSG_DONTWAIT | MSG_CMSG_CLOEXEC);
            if (r == static_cast<ssize_t>(sizeof(m)) && m.cmd == CMD_RELEASE) {
                on_release(m.buf_idx);
            } else if (r == 0 || (r < 0 && errno != EAGAIN && errno != EWOULDBLOCK && errno != EINTR)) {
                close_client();
                break;
            } else {
                break;
            }
        }
    }
};

// Non-blocking length-prefixed stdin frame accumulator (`[u32 len][len bytes H.264 Annex-B]`)
struct StdinFrameReader {
    enum State { READ_LEN, READ_BODY };
    State state = READ_LEN;
    uint8_t len_buf[4] = {};
    size_t len_got = 0;
    uint32_t body_len = 0;
    size_t body_got = 0;
    std::vector<uint8_t> cur;
    std::deque<std::vector<uint8_t>> ready;
    bool eof = false;

    void reset() {
        state = READ_LEN;
        len_got = 0;
        body_len = 0;
        body_got = 0;
        cur.clear();
        ready.clear();
        eof = false;
    }

    void poll_read(int fd) {
        while (!eof && ready.size() < 16) {
            if (state == READ_LEN) {
                if (len_got >= sizeof(len_buf)) {
                    eof = true;
                    break;
                }
                const size_t rem = sizeof(len_buf) - len_got;
                ssize_t r = read(fd, len_buf + len_got, rem);
                if (r < 0) {
                    if (errno == EINTR) continue;
                    if (errno == EAGAIN || errno == EWOULDBLOCK) break;
                    eof = true;
                    break;
                }
                if (r == 0) { eof = true; break; }
                const size_t got = static_cast<size_t>(r);
                if (got > rem) { eof = true; break; }
                len_got += got;
                if (len_got == sizeof(len_buf)) {
                    memcpy(&body_len, len_buf, sizeof(body_len));
                    len_got = 0;
                    if (body_len == 0) continue;
                    if (body_len > 4 * 1024 * 1024) { eof = true; break; }
                    cur.resize(body_len);
                    body_got = 0;
                    state = READ_BODY;
                }
            } else {
                if (body_got >= cur.size()) {
                    eof = true;
                    break;
                }
                const size_t rem = cur.size() - body_got;
                ssize_t r = read(fd, cur.data() + body_got, rem);
                if (r < 0) {
                    if (errno == EINTR) continue;
                    if (errno == EAGAIN || errno == EWOULDBLOCK) break;
                    eof = true;
                    break;
                }
                if (r == 0) { eof = true; break; }
                const size_t got = static_cast<size_t>(r);
                if (got > rem) { eof = true; break; }
                body_got += got;
                if (body_got == cur.size()) {
                    ready.push_back(std::move(cur));
                    cur.clear();
                    body_got = 0;
                    state = READ_LEN;
                }
            }
        }
    }
};

struct Coda960AsyncDecoder {
    static constexpr int N_OUT = 4;
    static constexpr int N_CAP = 8;
    static constexpr size_t FILLER_BYTES = 518;

    int fd = -1;
    void* out_mem[N_OUT] = {};
    size_t out_len[N_OUT] = {};
    bool out_queued[N_OUT] = {};

    int cap_count = 0;
    void* cap_mem[N_CAP] = {};
    size_t cap_len[N_CAP] = {};
    int cap_dmabuf[N_CAP] = {};
    bool cap_in_display[N_CAP] = {};

    int cap_w = DST_W;
    int cap_h = DST_H;
    int cap_stride = DST_W;
    bool cap_is_nv12 = false;
    static constexpr size_t MAX_PENDING_HDR_BYTES = 64 * 1024;
    bool out_streaming = false;
    bool cap_streaming = false;
    bool cap_expbuf_ok = false;
    bool dmabuf_registered = false;
    bool prewarmed = false;
    bool session_first_presented = false;
    bool kernel_zero_lag = false;
    bool needs_reconfigure = false;
    bool active_sps_is_synthetic = false;
    uint32_t decode_error_streak = 0;
    uint32_t session_min_seq = 1;
    uint32_t last_frame_log_seq = 0;
    uint64_t last_frame_log_us = 0;
    std::vector<uint8_t> pending_hdr;
    std::vector<uint8_t> last_sps_pps;
    std::vector<uint8_t> active_sps;
    uint8_t filler_nal[FILLER_BYTES];

    // Track per-frame submit timestamps (ring of 64) for exact VPU decode latency telemetry
    static constexpr size_t TS_RING = 64;
    double submit_ms[TS_RING] = {};
    uint32_t submit_bytes[TS_RING] = {};
    uint32_t submit_gap_us[TS_RING] = {};
    bool submit_idr[TS_RING] = {};
    uint64_t last_submit_us = 0;
    uint32_t in_seq = 0;
    FlightVpuEmitter* flight_rec = nullptr;
    H264RingWriter* h264_ring = nullptr;

    Coda960AsyncDecoder() {
        for (int i = 0; i < N_CAP; ++i) cap_dmabuf[i] = -1;
        filler_nal[0] = 0x00;
        filler_nal[1] = 0x00;
        filler_nal[2] = 0x00;
        filler_nal[3] = 0x01;
        filler_nal[4] = 0x0C; // H.264 Filler Data NAL (zero-lag CODA960 bitstream flush)
        memset(filler_nal + 5, 0xFF, FILLER_BYTES - 6);
        filler_nal[FILLER_BYTES - 1] = 0x80;
    }

    ~Coda960AsyncDecoder() { close_dev(); }

    void close_dev() {
        if (fd >= 0) {
            enum v4l2_buf_type t = V4L2_BUF_TYPE_VIDEO_OUTPUT;
            xioctl(fd, VIDIOC_STREAMOFF, &t);
            t = V4L2_BUF_TYPE_VIDEO_CAPTURE;
            xioctl(fd, VIDIOC_STREAMOFF, &t);
            for (int i = 0; i < N_OUT; ++i) {
                if (out_mem[i] && out_mem[i] != MAP_FAILED) munmap(out_mem[i], out_len[i]);
                out_mem[i] = nullptr;
            }
            for (int i = 0; i < N_CAP; ++i) {
                if (cap_mem[i] && cap_mem[i] != MAP_FAILED) munmap(cap_mem[i], cap_len[i]);
                cap_mem[i] = nullptr;
                if (cap_dmabuf[i] >= 0) { close(cap_dmabuf[i]); cap_dmabuf[i] = -1; }
                cap_in_display[i] = false;
            }
            close(fd);
            fd = -1;
        }
        out_streaming = false;
        cap_streaming = false;
        cap_expbuf_ok = false;
        dmabuf_registered = false;
        prewarmed = false;
        session_first_presented = false;
        needs_reconfigure = false;
        active_sps_is_synthetic = false;
        decode_error_streak = 0;
        last_frame_log_seq = 0;
        last_frame_log_us = 0;
        cap_count = 0;
        pending_hdr.clear();
        active_sps.clear();
    }

    static int find_coda_h264_dev() {
        for (int idx = 0; idx < 24; ++idx) {
            char path[32];
            snprintf(path, sizeof(path), "/dev/video%d", idx);
            int f = open(path, O_RDWR | O_NONBLOCK);
            if (f < 0) continue;
            struct v4l2_capability cap{};
            if (xioctl(f, VIDIOC_QUERYCAP, &cap) == 0 &&
                strstr(reinterpret_cast<const char*>(cap.driver), "coda") != nullptr) {
                bool has_h264_out = false, has_yu12_cap = false;
                for (uint32_t i = 0; i < 16; ++i) {
                    struct v4l2_fmtdesc fdsc{};
                    fdsc.index = i;
                    fdsc.type = V4L2_BUF_TYPE_VIDEO_OUTPUT;
                    if (xioctl(f, VIDIOC_ENUM_FMT, &fdsc) != 0) break;
                    if (fdsc.pixelformat == V4L2_PIX_FMT_H264) has_h264_out = true;
                }
                for (uint32_t i = 0; i < 16; ++i) {
                    struct v4l2_fmtdesc fdsc{};
                    fdsc.index = i;
                    fdsc.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
                    if (xioctl(f, VIDIOC_ENUM_FMT, &fdsc) != 0) break;
                    if (fdsc.pixelformat == V4L2_PIX_FMT_YUV420) has_yu12_cap = true;
                }
                if (has_h264_out && has_yu12_cap) {
                    vpu_log("CODA960_VPU_FOUND: %s (%s)\n", path, cap.card);
                    return f;
                }
            }
            close(f);
        }
        return -1;
    }

    bool init() {
        fd = find_coda_h264_dev();
        if (fd < 0) return false;

        struct v4l2_format out_fmt{};
        out_fmt.type = V4L2_BUF_TYPE_VIDEO_OUTPUT;
        out_fmt.fmt.pix.width = DST_W;
        out_fmt.fmt.pix.height = DST_H;
        out_fmt.fmt.pix.pixelformat = V4L2_PIX_FMT_H264;
        out_fmt.fmt.pix.field = V4L2_FIELD_NONE;
        out_fmt.fmt.pix.sizeimage = 512 * 1024;
        if (xioctl(fd, VIDIOC_S_FMT, &out_fmt) < 0) { close_dev(); return false; }

        // Prefer V4L2_PIX_FMT_NV12: activates CODA960 tiled DPB + VDOA hardware DMA, which
        // enables lag=0 synchronous same-frame VDOA output (~4.5 ms!) when disable_reorder=1!
        struct v4l2_format cap_fmt{};
        cap_fmt.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        cap_fmt.fmt.pix.width = DST_W;
        cap_fmt.fmt.pix.height = DST_H;
        cap_fmt.fmt.pix.pixelformat = V4L2_PIX_FMT_NV12;
        cap_fmt.fmt.pix.field = V4L2_FIELD_NONE;
        if (xioctl(fd, VIDIOC_S_FMT, &cap_fmt) == 0 &&
            cap_fmt.fmt.pix.pixelformat == V4L2_PIX_FMT_NV12) {
            cap_is_nv12 = true;
        } else {
            cap_fmt.fmt.pix.pixelformat = V4L2_PIX_FMT_YUV420;
            if (xioctl(fd, VIDIOC_S_FMT, &cap_fmt) < 0) { close_dev(); return false; }
            cap_is_nv12 = false;
        }
        cap_w = static_cast<int>(cap_fmt.fmt.pix.width);
        cap_h = static_cast<int>(cap_fmt.fmt.pix.height);
        cap_stride = static_cast<int>(cap_fmt.fmt.pix.bytesperline);

        // When Linux coda_vpu.disable_reorder=1 is active, the kernel appends its own
        // 776-byte H.264 Filler NAL after meta->end for lag=0 same-frame decode; avoid
        // double-padding in userspace.
        if (FILE* fp = fopen("/sys/module/coda_vpu/parameters/disable_reorder", "r")) {
            char c = 0;
            if (fread(&c, 1, 1, fp) == 1 && c == '1') {
                kernel_zero_lag = true;
            }
            fclose(fp);
        }

        struct v4l2_requestbuffers req{};
        req.count = N_OUT;
        req.type = V4L2_BUF_TYPE_VIDEO_OUTPUT;
        req.memory = V4L2_MEMORY_MMAP;
        if (xioctl(fd, VIDIOC_REQBUFS, &req) < 0 || req.count < 2) { close_dev(); return false; }
        for (int i = 0; i < N_OUT && i < static_cast<int>(req.count); ++i) {
            struct v4l2_buffer b{};
            b.type = V4L2_BUF_TYPE_VIDEO_OUTPUT;
            b.memory = V4L2_MEMORY_MMAP;
            b.index = i;
            if (xioctl(fd, VIDIOC_QUERYBUF, &b) < 0) { close_dev(); return false; }
            out_len[i] = b.length;
            out_mem[i] = mmap(nullptr, b.length, PROT_READ | PROT_WRITE, MAP_SHARED, fd, b.m.offset);
            if (out_mem[i] == MAP_FAILED) { close_dev(); return false; }
            out_queued[i] = false;
        }
        // Subscribe to V4L2_EVENT_SOURCE_CHANGE so CODA960 mid-stream SPS/profile/geometry
        // changes trigger a clean V4L2 reconfigure rather than stalling or corrupting output (P0-1).
        struct v4l2_event_subscription sub{};
        sub.type = V4L2_EVENT_SOURCE_CHANGE;
        if (xioctl(fd, VIDIOC_SUBSCRIBE_EVENT, &sub) < 0) {
            perror("CODA SUBSCRIBE_EVENT SOURCE_CHANGE");
        }

        vpu_log("CODA960_VPU_READY: out=H264 out_len=%zu cap=%s %dx%d stride=%d async=1 zero_lag=%d\n",
                out_len[0], cap_is_nv12 ? "NV12" : "YU12", cap_w, cap_h, cap_stride, kernel_zero_lag ? 1 : 0);
        return true;
    }

    // Drain any pending V4L2 control/source-change events (triggered via POLLPRI).
    void poll_events() {
        if (fd < 0) return;
        while (true) {
            struct v4l2_event ev{};
            if (xioctl(fd, VIDIOC_DQEVENT, &ev) < 0) break;
            if (ev.type == V4L2_EVENT_SOURCE_CHANGE) {
                vpu_log("CODA960_VPU_SOURCE_CHANGE_EVENT: changes=0x%x\n",
                        ev.u.src_change.changes);
                needs_reconfigure = true;
            }
        }
    }

    // Cleanly reset CODA960 when incoming SPS/profile/geometry differs from active SEQ_INIT or
    // V4L2_EVENT_SOURCE_CHANGE fires, preserving `last_sps_pps` + `pending_hdr` so the first IDR
    // of the new stream initializes cleanly without falling back to SW decode (P0-1)!
    bool reconfigure_preserve_headers(VideoIpcServer& ipc) {
        std::vector<uint8_t> saved_hdr = pending_hdr;
        std::vector<uint8_t> saved_sps_pps = last_sps_pps;
        // Signal CMD_STOP so the Guest releases CMA DMABUFs before we free them (keeps listener alive).
        if (!ipc.send_stop()) {
            ipc.close_client();
        }
        dmabuf_registered = false;
        // Brief 2-VSYNC settle if any buffer was actively on scanout.
        bool any_display = false;
        for (int i = 0; i < cap_count; ++i) {
            if (cap_in_display[i]) { any_display = true; break; }
        }
        if (any_display) {
            struct timespec ts{0, 36 * 1000 * 1000};
            nanosleep(&ts, nullptr);
        }
        close_dev();
        if (!init()) return false;
        pending_hdr = std::move(saved_hdr);
        last_sps_pps = std::move(saved_sps_pps);
        return true;
    }

    bool register_dmabufs_with_ipc(VideoIpcServer& ipc) {
        if (!cap_expbuf_ok || cap_count <= 0 || ipc.fd < 0) return false;

        uint32_t y_size = static_cast<uint32_t>(cap_stride * cap_h);
        RegisterBuffersMsg msg{};
        msg.cmd = CMD_REGISTER_BUFFERS;
        msg.count = static_cast<uint32_t>(cap_count);
        msg.width = static_cast<uint32_t>(cap_w);
        msg.height = static_cast<uint32_t>(cap_h);
        msg.y_stride = static_cast<uint32_t>(cap_stride);
        msg.u_offset = y_size;
        if (cap_is_nv12) {
            // v_offset == 0 signals DRM_FORMAT_NV12 (interleaved UV plane at u_offset, stride = y_stride)
            msg.v_offset = 0;
            msg.uv_stride = static_cast<uint32_t>(cap_stride);
        } else {
            uint32_t uv_stride = static_cast<uint32_t>(cap_stride >> 1);
            uint32_t uv_size = uv_stride * static_cast<uint32_t>(cap_h >> 1);
            msg.v_offset = y_size + uv_size;
            msg.uv_stride = uv_stride;
        }
        msg.buf_size = static_cast<uint32_t>(cap_len[0]);
        dmabuf_registered = ipc.send_register_buffers(msg, cap_dmabuf, cap_count);
        return dmabuf_registered;
    }

    bool start_capture(VideoIpcServer& ipc, bool register_ipc = true) {
        struct v4l2_format cap_fmt{};
        cap_fmt.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        if (xioctl(fd, VIDIOC_G_FMT, &cap_fmt) == 0) {
            cap_w = static_cast<int>(cap_fmt.fmt.pix.width);
            cap_h = static_cast<int>(cap_fmt.fmt.pix.height);
            cap_stride = static_cast<int>(cap_fmt.fmt.pix.bytesperline);
        }

        struct v4l2_requestbuffers req{};
        req.count = N_CAP;
        req.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        req.memory = V4L2_MEMORY_MMAP;
        if (xioctl(fd, VIDIOC_REQBUFS, &req) < 0 || req.count < 3) {
            perror("CODA REQBUFS CAP");
            return false;
        }
        cap_count = static_cast<int>(req.count) < N_CAP ? static_cast<int>(req.count) : N_CAP;

        bool all_expbuf_ok = true;
        for (int i = 0; i < cap_count; ++i) {
            struct v4l2_buffer b{};
            b.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
            b.memory = V4L2_MEMORY_MMAP;
            b.index = i;
            if (xioctl(fd, VIDIOC_QUERYBUF, &b) < 0) return false;
            cap_len[i] = b.length;
            cap_mem[i] = mmap(nullptr, b.length, PROT_READ | PROT_WRITE, MAP_SHARED, fd, b.m.offset);
            if (cap_mem[i] == MAP_FAILED) return false;

            struct v4l2_exportbuffer exp{};
            exp.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
            exp.index = i;
            exp.plane = 0;
            exp.flags = O_RDWR | O_CLOEXEC;
            if (xioctl(fd, VIDIOC_EXPBUF, &exp) == 0 && exp.fd >= 0) {
                cap_dmabuf[i] = exp.fd;
            } else {
                all_expbuf_ok = false;
            }

            if (xioctl(fd, VIDIOC_QBUF, &b) < 0) return false;
            cap_in_display[i] = false;
        }
        cap_expbuf_ok = all_expbuf_ok;

        enum v4l2_buf_type t = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        if (xioctl(fd, VIDIOC_STREAMON, &t) < 0) { perror("CODA STREAMON CAP"); return false; }
        cap_streaming = true;

        if (register_ipc && cap_expbuf_ok) {
            register_dmabufs_with_ipc(ipc);
        }

        vpu_log("CODA960_CAPTURE_STREAMON_OK: %dx%d stride=%d bufs=%d expbuf=%d zero_copy_dmabuf=%d\n",
                cap_w, cap_h, cap_stride, cap_count, cap_expbuf_ok ? 1 : 0, dmabuf_registered ? 1 : 0);
        return true;
    }

    // Boot pre-warm: inject the embedded 800x480 High Profile SPS+PPS+black-IDR frame so CODA960
    // completes firmware load, SEQ_INIT, internal DPB allocation, 8x CAPTURE CMA alloc, and
    // VIDIOC_EXPBUF BEFORE any CarPlay RTSP SETUP arrives. The synthetic frame is tagged with
    // PREWARM_TAG_SEQ and silently re-queued on DQBUF so nothing ever flashes onto the display!
    bool prewarm(VideoIpcServer& ipc, bool eager_drm_register, int wait_ms = 250) {
        if (fd < 0 || out_streaming) return false;
        uint64_t t0_us = now_us();
        fprintf(stderr, "BOOT_STAGE stage=vpu_prewarm_start ts_us=%llu\n",
                static_cast<unsigned long long>(t0_us));
        if (flight_rec) flight_rec->emit_boot_stage("vpu_prewarm_start", t0_us);

        // Always pad the compact 161 B High Profile IDR with filler_nal so payload > 512 B
        // for immediate single-DMA bitstream fetch on CODA960.
        auto queue_prewarm_frame = [&]() -> bool {
            int slot = find_free_out_slot();
            if (slot < 0) return false;
            size_t total = sizeof(PREWARM_800X480_H264) + FILLER_BYTES;
            if (total > out_len[slot]) return false;
            uint8_t* dst = static_cast<uint8_t*>(out_mem[slot]);
            memcpy(dst, PREWARM_800X480_H264, sizeof(PREWARM_800X480_H264));
            memcpy(dst + sizeof(PREWARM_800X480_H264), filler_nal, FILLER_BYTES);

            struct v4l2_buffer ob{};
            ob.type = V4L2_BUF_TYPE_VIDEO_OUTPUT;
            ob.memory = V4L2_MEMORY_MMAP;
            ob.index = slot;
            ob.field = V4L2_FIELD_NONE;
            ob.length = static_cast<uint32_t>(out_len[slot]);
            ob.bytesused = static_cast<uint32_t>(total);
            ob.timestamp.tv_sec = 0;
            ob.timestamp.tv_usec = static_cast<suseconds_t>(PREWARM_TAG_SEQ);
            if (xioctl(fd, VIDIOC_QBUF, &ob) < 0) {
                perror("CODA PREWARM QBUF");
                return false;
            }
            out_queued[slot] = true;
            return true;
        };

        if (!queue_prewarm_frame()) return false;
        extract_nal_payload(PREWARM_800X480_H264, sizeof(PREWARM_800X480_H264), 7, active_sps);
        active_sps_is_synthetic = !active_sps.empty();

        // When disable_reorder=0, coda_job_ready() requires >= 2 queued buffers before starting
        // PIC_RUN; queue a second synthetic frame immediately so pre-warm finishes in ~10 ms
        // instead of stalling for wait_ms (P1-5)!
        if (!kernel_zero_lag) {
            queue_prewarm_frame();
        }

        enum v4l2_buf_type t_out = V4L2_BUF_TYPE_VIDEO_OUTPUT;
        if (xioctl(fd, VIDIOC_STREAMON, &t_out) < 0) {
            perror("CODA PREWARM STREAMON OUTPUT");
            return false;
        }
        out_streaming = true;

        // Default defers CMD_REGISTER_BUFFERS until first real VCL frame (compatible with
        // current supervisor.rs which sets dmabuf_stream_live=true on VideoEvent::Registered).
        if (!start_capture(ipc, eager_drm_register)) {
            return false;
        }

        bool recycled_synthetic = false;
        uint64_t deadline_us = now_us() + static_cast<uint64_t>(wait_ms > 0 ? wait_ms : 0) * 1000ULL;
        while (!recycled_synthetic && !g_stop_requested) {
            drain_output();
            while (cap_streaming) {
                struct v4l2_buffer cb{};
                cb.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
                cb.memory = V4L2_MEMORY_MMAP;
                if (xioctl(fd, VIDIOC_DQBUF, &cb) < 0) break;
                uint32_t tag_seq = static_cast<uint32_t>(cb.timestamp.tv_usec);
                if (cb.index < static_cast<uint32_t>(cap_count)) {
                    qbuf_capture(cb.index);
                }
                if (tag_seq == PREWARM_TAG_SEQ) {
                    recycled_synthetic = true;
                }
            }
            uint64_t now = now_us();
            if (recycled_synthetic || now >= deadline_us) break;
            struct pollfd pfd{fd, POLLIN | POLLPRI, 0};
            int remain_ms = static_cast<int>((deadline_us - now) / 1000ULL);
            if (remain_ms < 1) remain_ms = 1;
            if (poll(&pfd, 1, remain_ms > 50 ? 50 : remain_ms) < 0 && errno != EINTR) break;
            if (pfd.revents & POLLPRI) poll_events();
        }
        drain_output();
        // Drain any initial V4L2_EVENT_SOURCE_CHANGE emitted by the synthetic pre-warm SEQ_INIT
        // itself so it never forces an unnecessary cold teardown on an identical first real SPS.
        poll_events();
        needs_reconfigure = false;
        prewarmed = true;

        uint64_t t1_us = now_us();
        double elapsed_ms = static_cast<double>(t1_us - t0_us) / 1000.0;
        fprintf(stderr,
                "BOOT_STAGE stage=vpu_prewarm_ready ts_us=%llu elapsed_ms=%.2f bufs=%d "
                "dmabuf_exported=%d drm_registered=%d synthetic_recycled=%d\n",
                static_cast<unsigned long long>(t1_us), elapsed_ms, cap_count,
                cap_expbuf_ok ? 1 : 0, dmabuf_registered ? 1 : 0, recycled_synthetic ? 1 : 0);
        if (flight_rec) {
            flight_rec->emit_boot_stage(
                "vpu_prewarm_ready", t1_us, elapsed_ms,
                dmabuf_registered ? "drm_registered" : "dmabuf_exported");
        }
        return true;
    }

    // Called in `--daemon` mode when a stream client disconnects:
    // 1. Sends CMD_STOP over the L1 video.sock server (keeping the persistent Guest connection open
    //    unless send fails, so Session 2 re-registers DMABUFs in <1 ms with zero reconnect stall!).
    // 2. Waits up to 40 ms (~2 VSYNCs) while draining late CODA960 frames AND Guest CMD_RELEASE
    //    packets so `cap_in_display` buffers are NEVER `QBUF`'d over live scanout memory.
    // 3. Keeps CODA960, CMA capture buffers, and exported DMABUF fds 100% warm for Session 2!
    void on_stream_disconnect(VideoIpcServer& ipc) {
        pending_hdr.clear();
        last_sps_pps.clear();
        session_first_presented = false;
        decode_error_streak = 0;
        last_frame_log_seq = 0;
        last_frame_log_us = 0;

        bool had_display_bufs = false;
        for (int i = 0; i < cap_count; ++i) {
            if (cap_in_display[i]) { had_display_bufs = true; break; }
        }
        if (ipc.fd >= 0) {
            (void)ipc.send_stop();
        }
        dmabuf_registered = false;

        // Wait up to 40 ms (~2 VSYNCs at 60 Hz) for Guest to flip off overlay + return CMD_RELEASE
        // and for in-flight CODA960 decodes to finish before re-queuing capture buffers!
        uint64_t settle_deadline = now_us() + (had_display_bufs ? 40000ULL : 10000ULL);
        while (!g_stop_requested) {
            reclaim_released_buffers(ipc);
            drain_output();
            while (cap_streaming) {
                struct v4l2_buffer cb{};
                cb.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
                cb.memory = V4L2_MEMORY_MMAP;
                if (xioctl(fd, VIDIOC_DQBUF, &cb) < 0) break;
                if (cb.index < static_cast<uint32_t>(cap_count)) {
                    qbuf_capture(cb.index);
                }
            }
            uint64_t now = now_us();
            if (now >= settle_deadline) break;
            struct pollfd pfds[2];
            int nfds = 0;
            pfds[nfds++] = {fd, POLLIN | POLLPRI, 0};
            if (ipc.fd >= 0) {
                pfds[nfds++] = {ipc.fd, POLLIN, 0};
            }
            int remain_ms = static_cast<int>((settle_deadline - now) / 1000ULL);
            if (remain_ms < 1) remain_ms = 1;
            if (poll(pfds, nfds, remain_ms > 10 ? 10 : remain_ms) < 0 && errno != EINTR) break;
            if (pfds[0].revents & POLLPRI) poll_events();
        }
        reclaim_released_buffers(ipc);
        for (int i = 0; i < cap_count; ++i) {
            if (cap_in_display[i]) {
                qbuf_capture(static_cast<uint32_t>(i));
            }
        }
        // Advance session watermark so any ultra-late Session 1 capture is ignored in Session 2.
        session_min_seq = in_seq + 1;
    }

    void qbuf_capture(uint32_t idx) {
        if (idx >= static_cast<uint32_t>(cap_count)) return;
        struct v4l2_buffer b{};
        b.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        b.memory = V4L2_MEMORY_MMAP;
        b.index = idx;
        if (xioctl(fd, VIDIOC_QBUF, &b) == 0) {
            cap_in_display[idx] = false;
        }
    }

    void reclaim_released_buffers(VideoIpcServer& ipc) {
        ipc.drain_releases([this](uint32_t idx) {
            if (idx < static_cast<uint32_t>(cap_count) && cap_in_display[idx]) {
                qbuf_capture(idx);
            }
        });
        if (dmabuf_registered && ipc.fd < 0) {
            dmabuf_registered = false;
            for (int i = 0; i < cap_count; ++i) {
                if (cap_in_display[i]) qbuf_capture(static_cast<uint32_t>(i));
            }
        }
    }

    void drain_output() {
        while (true) {
            struct v4l2_buffer b{};
            b.type = V4L2_BUF_TYPE_VIDEO_OUTPUT;
            b.memory = V4L2_MEMORY_MMAP;
            if (xioctl(fd, VIDIOC_DQBUF, &b) == 0) {
                if (b.index < N_OUT) out_queued[b.index] = false;
            } else {
                break;
            }
        }
    }

    int find_free_out_slot() {
        drain_output();
        for (int i = 0; i < N_OUT; ++i) {
            if (!out_queued[i] && out_mem[i]) return i;
        }
        return -1;
    }

    // Non-blocking submit of one H.264 Annex-B unit.
    // Returns: 1 queued, 0 header buffered, -2 temporarily full (retry POLLOUT),
    //          -3 oversized frame dropped (VPU stays healthy!), -1 VPU hardware error.
    int try_submit(const uint8_t* data, size_t len, VideoIpcServer& ipc) {
        if (!has_vcl_slice(data, len)) {
            if (len > MAX_PENDING_HDR_BYTES) {
                if (flight_rec) flight_rec->emit_err("hdr_exceeds_64k_cap");
                return -3;
            }
            // Replace cached headers when a fresh SPS arrives so pending_hdr never grows unbounded (P0-3).
            if (has_nal_type(data, len, 7) || pending_hdr.size() + len > MAX_PENDING_HDR_BYTES) {
                pending_hdr.clear();
            }
            pending_hdr.insert(pending_hdr.end(), data, data + len);
            if (has_nal_type(pending_hdr.data(), pending_hdr.size(), 7)) {
                last_sps_pps = pending_hdr;
            }
            if (h264_ring) h264_ring->update_sps(pending_hdr.data(), pending_hdr.size());
            if (flight_rec) flight_rec->emit_sps(static_cast<uint32_t>(len), DST_W, DST_H);
            return 0;
        }

        // Only cold-reconfigure CODA960 on V4L2_EVENT_SOURCE_CHANGE / decode error streak
        // (`needs_reconfigure == true`) OR when the first real stream SPS replacing the
        // synthetic boot pre-warm SPS is genuinely CODA960-incompatible (geometry/crop/DPB).
        // Compatible 800x480 CarPlay SPS streams (e.g. differing in nal_ref_idc, level_idc, or
        // VUI bytes across iPhone models) stay on the warm `prewarmed=1` fast path (~4 ms IDR)!
        std::vector<uint8_t> incoming_sps;
        if (!pending_hdr.empty()) {
            extract_nal_payload(pending_hdr.data(), pending_hdr.size(), 7, incoming_sps);
        }
        if (incoming_sps.empty()) {
            extract_nal_payload(data, len, 7, incoming_sps);
        }
        if (should_cold_reconfigure_vpu(
                out_streaming, needs_reconfigure, active_sps_is_synthetic, incoming_sps, active_sps)) {
            char inc_hex[65];
            char act_hex[65];
            format_sps_hex(incoming_sps, inc_hex, sizeof(inc_hex));
            format_sps_hex(active_sps, act_hex, sizeof(act_hex));
            vpu_log("CODA960_VPU_RECONFIGURE_ON_SPS_CHANGE: incoming_sps=%zu active_sps=%zu "
                    "synthetic=%d ev=%d inc=%s act=%s\n",
                    incoming_sps.size(), active_sps.size(),
                    active_sps_is_synthetic ? 1 : 0, needs_reconfigure ? 1 : 0, inc_hex, act_hex);
            if (!reconfigure_preserve_headers(ipc)) {
                return -1;
            }
        } else if (out_streaming && active_sps_is_synthetic && !incoming_sps.empty() &&
                   incoming_sps != active_sps) {
            H264SpsSummary inc_s{};
            H264SpsSummary act_s{};
            (void)parse_h264_sps(incoming_sps.data(), incoming_sps.size(), inc_s);
            (void)parse_h264_sps(active_sps.data(), active_sps.size(), act_s);
            char inc_hex[65];
            format_sps_hex(incoming_sps, inc_hex, sizeof(inc_hex));
            vpu_log("CODA960_VPU_PREWARM_SPS_COMPATIBLE: incoming_sps=%zu active_sps=%zu "
                    "%ux%u prof=%u->%u dpb=%u->%u inc=%s (keeping prewarmed=1)\n",
                    incoming_sps.size(), active_sps.size(), inc_s.coded_width, inc_s.coded_height,
                    act_s.profile_idc, inc_s.profile_idc, act_s.effective_dpb_frames,
                    inc_s.effective_dpb_frames, inc_hex);
        }

        // If pending_hdr is empty after a reconfigure/reset, re-prepend retained last_sps_pps!
        const std::vector<uint8_t>* hdr_src = &pending_hdr;
        bool prepend_cached_sps = false;
        if (pending_hdr.empty() && !out_streaming && !has_nal_type(data, len, 7) && !last_sps_pps.empty()) {
            hdr_src = &last_sps_pps;
            prepend_cached_sps = true;
        }

        int slot = find_free_out_slot();
        if (slot < 0) return -2; // temporarily full, retry on POLLOUT

        size_t pad_bytes = kernel_zero_lag ? 0 : FILLER_BYTES;
        size_t total = hdr_src->size() + len + pad_bytes;
        if (total > out_len[slot]) {
            // Drop only this oversized frame — NEVER permanently disable CODA960 (P0-3)!
            if (flight_rec) flight_rec->emit_err("frame_exceeds_out_buf");
            vpu_log("CODA960_VPU_DROP_OVERSIZED_FRAME: bytes=%zu cap=%zu\n", total, out_len[slot]);
            return -3;
        }

        uint8_t* dst = static_cast<uint8_t*>(out_mem[slot]);
        size_t pos = 0;
        bool is_idr = has_nal_type(data, len, 5);
        bool has_sps = !hdr_src->empty() || has_nal_type(data, len, 7);
        uint32_t my_seq = ++in_seq;
        uint32_t tag_seq = my_seq & 0x7FFFFFFFu;
        if (tag_seq == 0 || tag_seq == PREWARM_TAG_SEQ) {
            my_seq = ++in_seq;
            tag_seq = my_seq & 0x7FFFFFFFu;
        }
        if (h264_ring) {
            uint32_t rflags = (is_idr ? 1u : 0u) | (has_sps ? 2u : 0u);
            h264_ring->push_frame(my_seq, rflags,
                                  hdr_src->empty() ? nullptr : hdr_src->data(), hdr_src->size(),
                                  data, len);
        }
        if (!hdr_src->empty()) {
            memcpy(dst + pos, hdr_src->data(), hdr_src->size());
            pos += hdr_src->size();
            if (!prepend_cached_sps) {
                if (has_nal_type(pending_hdr.data(), pending_hdr.size(), 7)) {
                    last_sps_pps = pending_hdr;
                }
                pending_hdr.clear();
            }
        }
        memcpy(dst + pos, data, len);
        pos += len;
        if (pad_bytes > 0) {
            memcpy(dst + pos, filler_nal, pad_bytes);
            pos += pad_bytes;
        }

        uint64_t t_now_us = now_us();
        uint32_t gap_us = (last_submit_us > 0 && t_now_us >= last_submit_us)
            ? static_cast<uint32_t>((t_now_us - last_submit_us > 60000000ULL) ? 60000000ULL : (t_now_us - last_submit_us))
            : 0;
        last_submit_us = t_now_us;
        submit_ms[tag_seq % TS_RING] = static_cast<double>(t_now_us) / 1000.0;
        submit_bytes[tag_seq % TS_RING] = static_cast<uint32_t>(len);
        submit_gap_us[tag_seq % TS_RING] = gap_us;
        submit_idr[tag_seq % TS_RING] = is_idr;

        // If pre-warmed with deferred DRM registration, register our already-exported DMABUF fds
        // right before submitting the first real CarPlay VCL frame (<1 ms, zero VPU/CMA work!).
        if (cap_streaming && cap_expbuf_ok && !dmabuf_registered && ipc.fd >= 0) {
            register_dmabufs_with_ipc(ipc);
        }

        struct v4l2_buffer ob{};
        ob.type = V4L2_BUF_TYPE_VIDEO_OUTPUT;
        ob.memory = V4L2_MEMORY_MMAP;
        ob.index = slot;
        ob.field = V4L2_FIELD_NONE;
        ob.length = static_cast<uint32_t>(out_len[slot]);
        ob.bytesused = static_cast<uint32_t>(pos);
        ob.timestamp.tv_sec = 0;
        ob.timestamp.tv_usec = static_cast<suseconds_t>(tag_seq);
        if (xioctl(fd, VIDIOC_QBUF, &ob) < 0) return -1;
        out_queued[slot] = true;

        if (!out_streaming) {
            enum v4l2_buf_type t_out = V4L2_BUF_TYPE_VIDEO_OUTPUT;
            if (xioctl(fd, VIDIOC_STREAMON, &t_out) < 0) { perror("CODA STREAMON OUTPUT"); return -1; }
            out_streaming = true;
            if (!incoming_sps.empty()) {
                active_sps = std::move(incoming_sps);
            } else if (!last_sps_pps.empty()) {
                extract_nal_payload(last_sps_pps.data(), last_sps_pps.size(), 7, active_sps);
            }
            active_sps_is_synthetic = false;
            if (!start_capture(ipc, true)) return -1;
        } else {
            if (!active_sps_is_synthetic && !incoming_sps.empty() && incoming_sps != active_sps) {
                vpu_log("CODA960_VPU_INBAND_SPS_PASSTHROUGH: incoming_sps=%zu prev_sps=%zu (keeping live stream)\n",
                        incoming_sps.size(), active_sps.size());
                active_sps = std::move(incoming_sps);
            } else if (!incoming_sps.empty()) {
                active_sps = std::move(incoming_sps);
            }
            active_sps_is_synthetic = false;
        }
        return 1;
    }

    // Drain EVERY ready decoded capture buffer immediately and hand off to greenlightd!
    // When `allow_present == false` (daemon idle after client disconnect), any late in-flight
    // capture frames are silently recycled to CODA960 without presenting or touching SHM.
    int drain_captures(
        VideoIpcServer& ipc, uint32_t* shm_pixels, volatile uint32_t* hdr,
        uint32_t& out_seq, uint32_t& fps_frames, double& fps_t0_ms, uint32_t& fps_x10,
        bool allow_present = true)
    {
        int presented = 0;
        while (cap_streaming) {
            struct v4l2_buffer cb{};
            cb.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
            cb.memory = V4L2_MEMORY_MMAP;
            if (xioctl(fd, VIDIOC_DQBUF, &cb) < 0) break;

            if (cb.index >= static_cast<uint32_t>(cap_count)) {
                continue;
            }

            uint32_t tag_seq = static_cast<uint32_t>(cb.timestamp.tv_usec);
            if (!allow_present || tag_seq == PREWARM_TAG_SEQ || tag_seq < session_min_seq) {
                // Synthetic pre-warm frame or stale previous-session frame — silently recycle (P0-2)!
                qbuf_capture(cb.index);
                continue;
            }

            // Detect CODA960 decode error flags / empty capture buffers (P0-1).
            if ((cb.flags & V4L2_BUF_FLAG_ERROR) != 0 || cb.bytesused == 0) {
                decode_error_streak++;
                vpu_log("CODA960_VPU_CAP_ERROR: flags=0x%x bytesused=%u streak=%u\n",
                        cb.flags, cb.bytesused, decode_error_streak);
                if (decode_error_streak >= 2) {
                    needs_reconfigure = true;
                }
                qbuf_capture(cb.index);
                continue;
            }
            decode_error_streak = 0;

            uint64_t t_done_us = now_us();
            double t_done = static_cast<double>(t_done_us) / 1000.0;
            double vpu_ms = (tag_seq > 0 && tag_seq <= in_seq)
                ? (t_done - submit_ms[tag_seq % TS_RING])
                : 0.0;

            out_seq++;
            fps_frames++;
            double dt_fps = (t_done - fps_t0_ms) / 1000.0;
            if (dt_fps >= 1.0) {
                fps_x10 = static_cast<uint32_t>((fps_frames / dt_fps) * 10.0);
                if (fps_x10 > 600) fps_x10 = 600;
                hdr[5] = fps_x10;
                fps_t0_ms = t_done;
                fps_frames = 0;
            }

            if (dmabuf_registered && ipc.fd >= 0) {
                uint32_t edge_luma = sample_nv12_right_edge_luma(
                    cap_mem[cb.index], cap_len[cb.index], cap_w, cap_h, cap_stride);
                cap_in_display[cb.index] = true;
                if (!ipc.send_present(cb.index, out_seq, fps_x10, edge_luma)) {
                    qbuf_capture(cb.index);
                }
            } else {
                if (cap_w >= DST_W && cap_h >= DST_H && cap_stride >= DST_W) {
                    const uint8_t* y = static_cast<const uint8_t*>(cap_mem[cb.index]);
                    int y_size = cap_stride * cap_h;
                    if (cap_is_nv12) {
                        nv12_to_bgra_neon(y, y + y_size, cap_stride, cap_stride,
                                          reinterpret_cast<uint8_t*>(shm_pixels));
                    } else {
                        int uv_stride = cap_stride >> 1;
                        int uv_size = uv_stride * (cap_h >> 1);
                        yuv420_to_bgra_neon(y, y + y_size, y + y_size + uv_size, cap_stride, uv_stride,
                                            reinterpret_cast<uint8_t*>(shm_pixels));
                    }
                    __sync_synchronize();
                    hdr[2] = out_seq;
                    hdr[1] = 1;
                }
                qbuf_capture(cb.index);
            }

            double present_ms = now_ms() - t_done;
            if (!session_first_presented) {
                session_first_presented = true;
                fprintf(stderr,
                        "BOOT_STAGE stage=vpu_first_idr_presented ts_us=%llu vpu_ms=%.2f "
                        "present_ms=%.3f dmabuf=%d prewarmed=%d\n",
                        static_cast<unsigned long long>(t_done_us), vpu_ms, present_ms,
                        dmabuf_registered ? 1 : 0, prewarmed ? 1 : 0);
                if (flight_rec) {
                    flight_rec->emit_boot_stage(
                        "vpu_first_idr_presented", t_done_us, vpu_ms,
                        prewarmed ? "prewarmed" : "cold");
                }
            }
            if (flight_rec) {
                uint32_t fbytes = (tag_seq > 0) ? submit_bytes[tag_seq % TS_RING] : 0;
                uint32_t fgap = (tag_seq > 0) ? submit_gap_us[tag_seq % TS_RING] : 0;
                bool fidr = (tag_seq > 0) ? submit_idr[tag_seq % TS_RING] : false;
                flight_rec->emit_frame(
                    out_seq, in_seq, static_cast<int>(in_seq - tag_seq),
                    fbytes, fidr, fgap,
                    static_cast<uint32_t>(vpu_ms * 1000.0),
                    static_cast<uint32_t>(present_ms * 1000.0));
            }
            int lag = static_cast<int>(in_seq - tag_seq);
            bool is_anomaly = (vpu_ms > 20.0) || (lag > 1);
            bool is_summary = (out_seq == 1)
                || (out_seq - last_frame_log_seq >= 300)
                || (last_frame_log_us == 0)
                || (t_done_us >= last_frame_log_us + 10000000ULL);
            if (is_anomaly || is_summary) {
                last_frame_log_seq = out_seq;
                last_frame_log_us = t_done_us;
                vpu_log("GREENLIGHT_VPU_FRAME: backend=CODA960 dmabuf=%d seq=%u in_seq=%u lag=%d src=%dx%d vpu_ms=%.2f present_ms=%.3f fps=%.1f%s\n",
                        dmabuf_registered ? 1 : 0, out_seq, in_seq, lag,
                        cap_w, cap_h, vpu_ms, present_ms, fps_x10 / 10.0,
                        is_anomaly ? " anomaly=1" : "");
            }
            presented++;
        }
        return presented;
    }
};

static int try_connect_stream_daemon(const std::string& sock_path);

static bool safe_unlink_socket(const std::string& sock_path) {
    struct stat st{};
    if (lstat(sock_path.c_str(), &st) != 0) {
        return errno == ENOENT;
    }
    if (!S_ISSOCK(st.st_mode)) {
        vpu_log("vpu refusing to unlink non-socket path: %s\n", sock_path.c_str());
        return false;
    }
    return unlink(sock_path.c_str()) == 0;
}

static int bind_stream_listener(const std::string& sock_path) {
    if (!ensure_parent_dir_no_symlink(sock_path, 0750)) {
        return -1;
    }

    // Never clobber an existing non-socket file or hijack an already-running daemon (P0-3)!
    struct stat st{};
    if (lstat(sock_path.c_str(), &st) == 0) {
        if (!S_ISSOCK(st.st_mode)) {
            vpu_log("vpu stream path exists and is not a socket: %s\n", sock_path.c_str());
            return -1;
        }
        int probe = try_connect_stream_daemon(sock_path);
        if (probe >= 0) {
            close(probe);
            vpu_log("vpu daemon already running on %s\n", sock_path.c_str());
            return -1;
        }
        if (unlink(sock_path.c_str()) != 0) {
            perror("vpu unlink stale socket");
            return -1;
        }
    }

    int s = socket(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
    if (s < 0) {
        perror("vpu stream socket");
        return -1;
    }
    struct sockaddr_un addr{};
    addr.sun_family = AF_UNIX;
    if (sock_path.size() >= sizeof(addr.sun_path)) {
        vpu_log("vpu stream socket path too long: %s\n", sock_path.c_str());
        close(s);
        return -1;
    }
    strncpy(addr.sun_path, sock_path.c_str(), sizeof(addr.sun_path) - 1);
    if (bind(s, reinterpret_cast<struct sockaddr*>(&addr), sizeof(addr)) != 0) {
        perror("vpu stream bind");
        close(s);
        return -1;
    }
    // Restrict stream socket to root:mzd (0660) so sidecar producers (e.g. cprxd) can feed H.264.
    chmod(sock_path.c_str(), 0660);
    if (listen(s, 4) != 0) {
        perror("vpu stream listen");
        close(s);
        safe_unlink_socket(sock_path);
        return -1;
    }
    return s;
}

static int try_connect_stream_daemon(const std::string& sock_path) {
    int s = socket(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
    if (s < 0) return -1;
    struct sockaddr_un addr{};
    addr.sun_family = AF_UNIX;
    if (sock_path.size() >= sizeof(addr.sun_path)) {
        close(s);
        return -1;
    }
    strncpy(addr.sun_path, sock_path.c_str(), sizeof(addr.sun_path) - 1);
    if (connect(s, reinterpret_cast<struct sockaddr*>(&addr), sizeof(addr)) == 0) {
        return s;
    }
    if (errno == EINPROGRESS) {
        struct pollfd pfd{s, POLLOUT, 0};
        if (poll(&pfd, 1, 200) > 0) {
            int err = 0;
            socklen_t len = sizeof(err);
            if (getsockopt(s, SOL_SOCKET, SO_ERROR, &err, &len) == 0 && err == 0) {
                return s;
            }
        }
    }
    close(s);
    return -1;
}

// Zero-init stdin -> pre-warmed daemon byte relay (<1 ms startup, 100% backward-compatible with
// legacy pipe-spawned `greenlight-vpu` callers!).
static int run_stream_relay(int sock_fd, const std::string& sock_path) {
    uint64_t t_attach = now_us();
    fprintf(stderr, "BOOT_STAGE stage=vpu_client_attach ts_us=%llu mode=relay sock=%s\n",
            static_cast<unsigned long long>(t_attach), sock_path.c_str());

    fcntl(STDIN_FILENO, F_SETPIPE_SZ, 1024 * 1024);
    int fl = fcntl(STDIN_FILENO, F_GETFL, 0);
    if (fl >= 0) fcntl(STDIN_FILENO, F_SETFL, fl | O_NONBLOCK);
    int sndbuf = 1024 * 1024;
    setsockopt(sock_fd, SOL_SOCKET, SO_SNDBUF, &sndbuf, sizeof(sndbuf));
    setpriority(PRIO_PROCESS, 0, -15);

    std::vector<uint8_t> buf(65536);
    size_t head = 0;
    size_t tail = 0;
    bool stdin_eof = false;
    bool sock_err = false;

    while (!g_stop_requested && !sock_err && (!stdin_eof || head < tail)) {
        // Flush any buffered bytes first.
        while (head < tail) {
            ssize_t w = send(sock_fd, buf.data() + head, tail - head, MSG_DONTWAIT | MSG_NOSIGNAL);
            if (w > 0) {
                head += static_cast<size_t>(w);
                if (head == tail) {
                    head = 0;
                    tail = 0;
                }
            } else if (w < 0 && (errno == EINTR)) {
                continue;
            } else if (w < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
                break;
            } else {
                sock_err = true;
                break;
            }
        }
        if (sock_err || (stdin_eof && head == tail)) break;

        if (head > 0 && tail == buf.size()) {
            size_t rem = tail - head;
            memmove(buf.data(), buf.data() + head, rem);
            head = 0;
            tail = rem;
        }

        struct pollfd pfds[2];
        int nfds = 0;
        int stdin_idx = -1;
        int sock_idx = -1;
        if (!stdin_eof && tail < buf.size()) {
            stdin_idx = nfds;
            pfds[nfds++] = {STDIN_FILENO, POLLIN, 0};
        }
        sock_idx = nfds;
        short sev = POLLERR | POLLHUP;
        if (head < tail) sev |= POLLOUT;
        pfds[nfds++] = {sock_fd, sev, 0};

        int pr = poll(pfds, nfds, 100);
        if (pr < 0) {
            if (errno == EINTR) continue;
            break;
        }
        if (sock_idx >= 0 && (pfds[sock_idx].revents & (POLLERR | POLLHUP))) {
            sock_err = true;
            break;
        }
        if (stdin_idx >= 0 && (pfds[stdin_idx].revents & (POLLIN | POLLHUP | POLLERR))) {
            while (tail < buf.size()) {
                ssize_t r = read(STDIN_FILENO, buf.data() + tail, buf.size() - tail);
                if (r > 0) {
                    tail += static_cast<size_t>(r);
                } else if (r == 0) {
                    stdin_eof = true;
                    break;
                } else if (errno == EINTR) {
                    continue;
                } else if (errno == EAGAIN || errno == EWOULDBLOCK) {
                    break;
                } else {
                    stdin_eof = true;
                    break;
                }
            }
        }
    }

    close(sock_fd);
    return sock_err ? 1 : 0;
}

static void print_usage(const char* argv0) {
    fprintf(stderr,
            "Usage: %s [options] [shm_path]\n"
            "  --daemon               Run persistent pre-warmed CODA960 VPU daemon\n"
            "  --standalone           Force standalone stdin decoder (do not relay to daemon)\n"
            "  --eager-drm-register   Send CMD_REGISTER_BUFFERS at boot pre-warm (requires Present-gated UI)\n"
            "  --no-prewarm           Skip boot synthetic 800x480 IDR pre-warm in --daemon mode\n"
            "  --stream-sock <path>   Unix stream socket path (default: %s)\n"
            "  --video-sock <path>    DRM video IPC socket path (default: %s)\n"
            "  -h, --help             Show this help\n",
            argv0, STREAM_SOCK_PATH, VIDEO_SOCK_PATH);
}

int main(int argc, char** argv) {
    signal(SIGPIPE, SIG_IGN);
    struct sigaction sa{};
    sa.sa_handler = handle_stop_signal;
    sigemptyset(&sa.sa_mask);
    sigaction(SIGINT, &sa, nullptr);
    sigaction(SIGTERM, &sa, nullptr);

    std::string shm_path = "/run/mzd/video.shm";
    std::string stream_sock_path = STREAM_SOCK_PATH;
    std::string video_sock_path = VIDEO_SOCK_PATH;
    if (const char* env_ss = getenv("MZD_VPU_STREAM_SOCK")) {
        if (env_ss[0] != '\0') stream_sock_path = env_ss;
    } else if (const char* env_ss = getenv("GL_VPU_STREAM_SOCK")) {
        if (env_ss[0] != '\0') stream_sock_path = env_ss;
    }
    if (const char* env_vs = getenv("MZD_VPU_VIDEO_SOCK")) {
        if (env_vs[0] != '\0') video_sock_path = env_vs;
    } else if (const char* env_vs = getenv("GL_VPU_VIDEO_SOCK")) {
        if (env_vs[0] != '\0') video_sock_path = env_vs;
    }

    bool daemon_mode = false;
    bool standalone_mode = false;
    bool eager_drm_register = false;
    bool do_prewarm = true;

    for (int i = 1; i < argc; ++i) {
        if (strcmp(argv[i], "--daemon") == 0) {
            daemon_mode = true;
        } else if (strcmp(argv[i], "--standalone") == 0) {
            standalone_mode = true;
        } else if (strcmp(argv[i], "--eager-drm-register") == 0) {
            eager_drm_register = true;
        } else if (strcmp(argv[i], "--no-prewarm") == 0) {
            do_prewarm = false;
        } else if (strcmp(argv[i], "--stream-sock") == 0) {
            if (i + 1 >= argc || argv[i + 1][0] == '\0') {
                fprintf(stderr, "Missing value for --stream-sock\n");
                print_usage(argv[0]);
                return 64;
            }
            stream_sock_path = argv[++i];
        } else if (strcmp(argv[i], "--video-sock") == 0) {
            if (i + 1 >= argc || argv[i + 1][0] == '\0') {
                fprintf(stderr, "Missing value for --video-sock\n");
                print_usage(argv[0]);
                return 64;
            }
            video_sock_path = argv[++i];
        } else if (strcmp(argv[i], "-h") == 0 || strcmp(argv[i], "--help") == 0) {
            print_usage(argv[0]);
            return 0;
        } else if (argv[i][0] != '-') {
            shm_path = argv[i];
        } else {
            fprintf(stderr, "Unknown option: %s\n", argv[i]);
            print_usage(argv[0]);
            return 64;
        }
    }

    // Fast path: if invoked in legacy stdin-pipe mode and a pre-warmed `--daemon` is already
    // listening on `/run/greenlight/vpu-stream.sock`, attach immediately as a <1 ms relay!
    if (!daemon_mode && !standalone_mode) {
        int relay_fd = try_connect_stream_daemon(stream_sock_path);
        if (relay_fd >= 0) {
            return run_stream_relay(relay_fd, stream_sock_path);
        }
    }

    if (!daemon_mode) {
        // Expand stdin pipe to 1 MiB and switch to non-blocking for zero-lag async event loop!
        fcntl(STDIN_FILENO, F_SETPIPE_SZ, 1024 * 1024);
        int fl = fcntl(STDIN_FILENO, F_GETFL, 0);
        if (fl >= 0) fcntl(STDIN_FILENO, F_SETFL, fl | O_NONBLOCK);
    }
    setpriority(PRIO_PROCESS, 0, -15);

    if (!ensure_parent_dir_no_symlink(shm_path, 0750)) {
        return 1;
    }
    int fd = open(shm_path.c_str(), O_RDWR | O_CREAT | O_NOFOLLOW | O_CLOEXEC, 0640);
    if (fd < 0) { perror("open shm"); return 1; }
    (void)fchmod(fd, 0640);
    if (ftruncate(fd, TOTAL_BYTES) < 0) { perror("ftruncate shm"); close(fd); return 1; }
    void* mem = mmap(nullptr, TOTAL_BYTES, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (mem == MAP_FAILED) { perror("mmap shm"); close(fd); return 1; }

    volatile uint32_t* hdr = static_cast<volatile uint32_t*>(mem);
    uint32_t* pixels = reinterpret_cast<uint32_t*>(static_cast<uint8_t*>(mem) + HEADER_BYTES);
    hdr[0] = SHM_MAGIC;
    hdr[1] = 0;
    hdr[2] = 0;
    hdr[3] = DST_W;
    hdr[4] = DST_H;
    hdr[5] = 600;
    hdr[6] = 1;

    VideoIpcServer ipc;
    ipc.sock_path = video_sock_path;
    if (!ipc.bind_listener()) {
        vpu_log("CODA960_VPU_IPC_WARN: failed to bind %s; SHM fallback only\n",
                video_sock_path.c_str());
    }
    FlightVpuEmitter flight_rec;
    H264RingWriter h264_ring;
    h264_ring.open_ring();
    bool use_vpu = (getenv("MZD_DISABLE_VPU") == nullptr && getenv("GL_DISABLE_VPU") == nullptr);
    Coda960AsyncDecoder vpu;
    vpu.flight_rec = &flight_rec;
    vpu.h264_ring = &h264_ring;
    if (use_vpu) {
        use_vpu = vpu.init();
    }

#ifdef GL_ENABLE_OPENH264
    ISVCDecoder* sw_dec = nullptr;
    auto init_sw = [&]() -> bool {
        if (sw_dec) return true;
        if (WelsCreateDecoder(&sw_dec) != 0 || !sw_dec) return false;
        SDecodingParam param{};
        param.sVideoProperty.eVideoBsType = VIDEO_BITSTREAM_AVC;
        param.uiTargetDqLayer = UCHAR_MAX;
        param.eEcActiveIdc = ERROR_CON_SLICE_COPY;
        return sw_dec->Initialize(&param) == 0;
    };
#else
    auto init_sw = [&]() -> bool { return false; };
#endif

    if (!use_vpu && !init_sw()) {
        vpu_log("Failed to initialize both CODA960 VPU and OpenH264\n");
        ipc.close_listener();
        munmap(mem, TOTAL_BYTES);
        close(fd);
        return 2;
    }

    int listen_fd = -1;
    int stream_fd = daemon_mode ? -1 : STDIN_FILENO;
    if (daemon_mode) {
        if (use_vpu && do_prewarm) {
            if (!vpu.prewarm(ipc, eager_drm_register, 250)) {
                vpu_log("CODA960_VPU_PREWARM_WARN: falling back to lazy init\n");
                vpu.close_dev();
                use_vpu = vpu.init();
                if (!use_vpu && !init_sw()) {
                    vpu_log("Failed to recover VPU or init OpenH264 after pre-warm failure\n");
                    ipc.close_listener();
                    munmap(mem, TOTAL_BYTES);
                    close(fd);
                    return 2;
                }
            }
        }
        listen_fd = bind_stream_listener(stream_sock_path);
        if (listen_fd < 0) {
            ipc.close_listener();
#ifdef GL_ENABLE_OPENH264
            if (sw_dec) {
                sw_dec->Uninitialize();
                WelsDestroyDecoder(sw_dec);
            }
#endif
            munmap(mem, TOTAL_BYTES);
            close(fd);
            return 3;
        }
        vpu_log("GREENLIGHT_VPU_DAEMON_READY: sock=%s shm=%s ipc=%s dst=%dx%d backend=%s prewarmed=%d\n",
                stream_sock_path.c_str(), shm_path.c_str(), video_sock_path.c_str(), DST_W, DST_H,
                use_vpu ? "CODA960_ASYNC_DMABUF" : "OpenH264_SW", vpu.prewarmed ? 1 : 0);
    } else {
        uint64_t t_attach = now_us();
        fprintf(stderr, "BOOT_STAGE stage=vpu_client_attach ts_us=%llu mode=standalone\n",
                static_cast<unsigned long long>(t_attach));
        flight_rec.emit_boot_stage("vpu_client_attach", t_attach, -1.0, "standalone");
        vpu_log("GREENLIGHT_VPU_READY: shm=%s ipc=%s dst=%dx%d backend=%s\n",
                shm_path.c_str(), video_sock_path.c_str(), DST_W, DST_H,
                use_vpu ? "CODA960_ASYNC_DMABUF" : "OpenH264_SW");
    }

    StdinFrameReader reader;
    uint32_t seq = 0;
    uint32_t fps_frames = 0;
    uint32_t fps_x10 = 600;
    double fps_t0_ms = now_ms();
    bool session_vpu_retried = false;

    auto disconnect_daemon_client = [&]() {
        if (stream_fd >= 0) {
            close(stream_fd);
            stream_fd = -1;
        }
        reader.reset();
        session_vpu_retried = false;
        if (use_vpu) {
            vpu.on_stream_disconnect(ipc);
        } else {
            (void)ipc.send_stop();
        }
        hdr[1] = 0;
        __sync_synchronize();
        vpu_log("GREENLIGHT_VPU_CLIENT_DISCONNECTED\n");
    };

    while (!g_stop_requested) {
        if (!daemon_mode && reader.eof && reader.ready.empty()) {
            break;
        }

        // 1. Reclaim any display-released DMABUFs, V4L2 source-change events, and completed frames
        bool allow_present = !daemon_mode || (stream_fd >= 0);
        if (use_vpu) {
            vpu.poll_events();
            vpu.reclaim_released_buffers(ipc);
            vpu.drain_output();
            vpu.drain_captures(ipc, pixels, hdr, seq, fps_frames, fps_t0_ms, fps_x10, allow_present);
        }

        // 2. Submit ready H.264 frames to CODA960 immediately (bounded by N_OUT slots)
        //    so CODA960 stays fed at full 60 fps while poll({STREAM, VPU, IPC}) drains captures live!
        while (!reader.ready.empty()) {
            const auto& pkt = reader.ready.front();
            if (use_vpu) {
                int sr = vpu.try_submit(pkt.data(), pkt.size(), ipc);
                if (sr == -2) {
                    break; // OUTPUT slots busy — wait on POLLOUT/POLLIN in poll() below
                } else if (sr == -3) {
                    // Single oversized frame dropped safely without disabling CODA960 (P0-3).
                    reader.ready.pop_front();
                    continue;
                } else if (sr == -1) {
                    if (daemon_mode && !session_vpu_retried) {
                        // One clean CODA960 reset preserving cached SPS/PPS before falling back (P0-1).
                        session_vpu_retried = true;
                        vpu_log("CODA960_VPU_RESET_AND_RETRY\n");
                        if (vpu.reconfigure_preserve_headers(ipc)) {
                            continue;
                        }
                    }
                    vpu_log("CODA960_VPU_ERR_FALLBACK_TO_SW\n");
                    use_vpu = false;
                    ipc.close_client();
                    vpu.close_dev();
                    if (!init_sw()) {
                        vpu_log("SW_FALLBACK_INIT_FAILED: dropping frame\n");
                        reader.ready.pop_front();
                    }
                    continue;
                }
                reader.ready.pop_front();
#ifdef GL_ENABLE_OPENH264
            } else if (sw_dec) {
                uint8_t* dst_planes[3] = {nullptr, nullptr, nullptr};
                SBufferInfo info{};
                DECODING_STATE st = sw_dec->DecodeFrameNoDelay(
                    pkt.data(), static_cast<int>(pkt.size()), dst_planes, &info);
                if (st == dsErrorFree && info.iBufferStatus == 1 &&
                    dst_planes[0] && dst_planes[1] && dst_planes[2] &&
                    info.UsrData.sSystemBuffer.iWidth >= DST_W &&
                    info.UsrData.sSystemBuffer.iHeight >= DST_H &&
                    info.UsrData.sSystemBuffer.iStride[0] >= DST_W &&
                    info.UsrData.sSystemBuffer.iStride[1] >= (DST_W / 2)) {
                    yuv420_to_bgra_neon(dst_planes[0], dst_planes[1], dst_planes[2],
                                        info.UsrData.sSystemBuffer.iStride[0],
                                        info.UsrData.sSystemBuffer.iStride[1],
                                        reinterpret_cast<uint8_t*>(pixels));
                    __sync_synchronize();
                    seq++;
                    hdr[2] = seq;
                    hdr[1] = 1;
                    if (!vpu.session_first_presented) {
                        vpu.session_first_presented = true;
                        uint64_t t_sw = now_us();
                        fprintf(stderr,
                                "BOOT_STAGE stage=vpu_first_idr_presented ts_us=%llu dmabuf=0 backend=sw\n",
                                static_cast<unsigned long long>(t_sw));
                        flight_rec.emit_boot_stage("vpu_first_idr_presented", t_sw, -1.0, "sw");
                    }
                }
                reader.ready.pop_front();
#endif
            } else {
                reader.ready.pop_front();
            }
        }

        // In daemon mode, once an active client hits EOF and all buffered frames are fed, cleanly
        // hide the overlay while keeping CODA960 + DMABUFs warm for the next CarPlay session!
        if (daemon_mode && stream_fd >= 0 && reader.eof && reader.ready.empty()) {
            disconnect_daemon_client();
        }

        // 3. Single unified poll over {STREAM_LISTEN, STREAM, VPU, VIDEO_LISTEN, VIDEO_CLIENT}
        struct pollfd pfds[5];
        int nfds = 0;
        int listen_idx = -1, stream_idx = -1, vpu_idx = -1, video_listen_idx = -1, ipc_idx = -1;

        if (daemon_mode && listen_fd >= 0) {
            listen_idx = nfds;
            pfds[nfds++] = {listen_fd, POLLIN, 0};
        }
        if (stream_fd >= 0 && !reader.eof && reader.ready.size() < 16) {
            stream_idx = nfds;
            pfds[nfds++] = {stream_fd, POLLIN, 0};
        }
        if (use_vpu && vpu.fd >= 0) {
            vpu_idx = nfds;
            short ev = POLLIN | POLLPRI;
            if (!reader.ready.empty()) ev |= POLLOUT;
            pfds[nfds++] = {vpu.fd, ev, 0};
        }
        if (ipc.listen_fd >= 0) {
            video_listen_idx = nfds;
            pfds[nfds++] = {ipc.listen_fd, POLLIN, 0};
        }
        if (use_vpu && ipc.fd >= 0) {
            ipc_idx = nfds;
            pfds[nfds++] = {ipc.fd, POLLIN, 0};
        }

        if (nfds == 0) break;
        int timeout_ms = (daemon_mode && stream_fd < 0) ? 250 : 50;
        int pr = poll(pfds, nfds, timeout_ms);
        if (pr < 0) {
            if (errno == EINTR) continue;
            break;
        }
        if (listen_idx >= 0 && (pfds[listen_idx].revents & POLLIN)) {
            int cfd = accept4(listen_fd, nullptr, nullptr, SOCK_NONBLOCK | SOCK_CLOEXEC);
            if (cfd >= 0) {
                if (stream_fd >= 0) {
                    disconnect_daemon_client();
                }
                // Recover hardware CODA960 on a fresh session if a prior session fell back to SW (P0-3).
                if (!use_vpu && getenv("MZD_DISABLE_VPU") == nullptr && getenv("GL_DISABLE_VPU") == nullptr) {
                    if (vpu.init()) {
                        use_vpu = true;
                        vpu_log("CODA960_VPU_RECOVERED_FOR_NEW_SESSION\n");
                    }
                }
                int rcvbuf = 1024 * 1024;
                setsockopt(cfd, SOL_SOCKET, SO_RCVBUF, &rcvbuf, sizeof(rcvbuf));
                stream_fd = cfd;
                reader.reset();
                vpu.session_first_presented = false;
                vpu.session_min_seq = vpu.in_seq + 1;
                session_vpu_retried = false;
                uint64_t t_attach = now_us();
                vpu_log("GREENLIGHT_VPU_CLIENT_CONNECTED: prewarmed=%d fd=%d\n",
                        vpu.prewarmed ? 1 : 0, cfd);
                fprintf(stderr,
                        "BOOT_STAGE stage=vpu_client_attach ts_us=%llu mode=daemon prewarmed=%d\n",
                        static_cast<unsigned long long>(t_attach), vpu.prewarmed ? 1 : 0);
                flight_rec.emit_boot_stage(
                    "vpu_client_attach", t_attach, -1.0,
                    vpu.prewarmed ? "daemon_prewarmed" : "daemon_cold");
            }
        }
        if (stream_idx >= 0 && (pfds[stream_idx].revents & (POLLIN | POLLHUP | POLLERR))) {
            reader.poll_read(stream_fd);
        }
        // Drain releases / POLLHUP BEFORE accept_pending so a restarted Guest immediately gets the slot!
        if (ipc_idx >= 0 && (pfds[ipc_idx].revents & (POLLIN | POLLHUP | POLLERR))) {
            vpu.reclaim_released_buffers(ipc);
        }
        if (video_listen_idx >= 0 && (pfds[video_listen_idx].revents & POLLIN)) {
            bool accepted = ipc.accept_pending([&]() {
                if (use_vpu) vpu.reclaim_released_buffers(ipc);
            });
            if (accepted && use_vpu) {
                vpu.dmabuf_registered = false;
                if (vpu.cap_streaming && vpu.cap_expbuf_ok) {
                    // Push REGISTER_BUFFERS immediately on accept() (<1 ms) once CODA960 buffers exist!
                    vpu.register_dmabufs_with_ipc(ipc);
                }
            }
        }
        if (vpu_idx >= 0 && (pfds[vpu_idx].revents & (POLLIN | POLLOUT | POLLPRI))) {
            if (pfds[vpu_idx].revents & POLLPRI) {
                vpu.poll_events();
            }
            vpu.drain_output();
            vpu.drain_captures(ipc, pixels, hdr, seq, fps_frames, fps_t0_ms, fps_x10,
                               !daemon_mode || (stream_fd >= 0));
        }
    }

    if (daemon_mode) {
        if (stream_fd >= 0) close(stream_fd);
        if (listen_fd >= 0) close(listen_fd);
        safe_unlink_socket(stream_sock_path);
    }
    ipc.close_listener();
    hdr[1] = 0;
    __sync_synchronize();
#ifdef GL_ENABLE_OPENH264
    if (sw_dec) {
        sw_dec->Uninitialize();
        WelsDestroyDecoder(sw_dec);
    }
#endif
    munmap(mem, TOTAL_BYTES);
    close(fd);
    return 0;
}
