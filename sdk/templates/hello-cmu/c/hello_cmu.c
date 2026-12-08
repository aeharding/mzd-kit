/* SPDX-License-Identifier: GPL-3.0-or-later */
/*
 * hello_cmu.c — Minimal zero-dependency C11 Guest starter for mzd-kit.
 *
 * Build (host or ARMv7):
 *   cc -std=c11 -Wall -Wextra -Werror -Wpedantic -I sdk/include \
 *      sdk/templates/hello-cmu/c/hello_cmu.c -o hello-cmu-c
 *
 * Demonstrates:
 *   1. < 50 ns lock-free Reverse polling from /run/mzd/state.shm via mzd_state_shm_read().
 *   2. 16-byte binary input reading from /run/mzd/input.sock (rotary, buttons, touch).
 *   3. 16-byte binary HAL commands (SetBrightness, SetVolume, GuestReady, PowerdownReady)
 *      over /run/mzd/hal.sock with ACK verification.
 *   4. Touching /run/mzd/healthy to settle the A/B slot and hand off early DO_WDI.
 */

#ifdef __APPLE__
#define _DARWIN_C_SOURCE
#else
#define _POSIX_C_SOURCE 200809L
#endif

#include "mzd.h"

#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <unistd.h>

#ifdef __linux__
#define MZD_UNIX_SOCK_TYPE SOCK_SEQPACKET
#else
#define MZD_UNIX_SOCK_TYPE SOCK_STREAM
#endif

static volatile sig_atomic_t g_stop = 0;
static uint8_t g_hal_rx[MZD_HAL_HDR_SIZE + MZD_MAX_HAL_PAYLOAD_BYTES];

static void handle_sig(int sig) {
    (void)sig;
    g_stop = 1;
}

static int join_path(char *dst, size_t dst_sz, const char *dir, const char *leaf) {
    int n = snprintf(dst, dst_sz, "%s/%s", dir, leaf);
    return (n > 0 && (size_t)n < dst_sz) ? 0 : -1;
}

static int connect_unix_sock(const char *path) {
    struct sockaddr_un addr;
    size_t len = strlen(path);
    if (len == 0 || len >= sizeof(addr.sun_path)) {
        fprintf(stderr, "error: socket path too long: %s\n", path);
        return -1;
    }

    int fd = socket(AF_UNIX, MZD_UNIX_SOCK_TYPE, 0);
    if (fd < 0) {
        perror("socket");
        return -1;
    }

    memset(&addr, 0, sizeof(addr));
    addr.sun_family = AF_UNIX;
    memcpy(addr.sun_path, path, len + 1);

    if (connect(fd, (const struct sockaddr *)&addr, (socklen_t)sizeof(addr)) != 0) {
        fprintf(stderr, "error: connect(%s): %s\n", path, strerror(errno));
        close(fd);
        return -1;
    }
    return fd;
}

static int send_all(int fd, const void *buf, size_t len) {
    const uint8_t *p = (const uint8_t *)buf;
    size_t off = 0;
    while (off < len) {
        ssize_t n = send(fd, p + off, len - off, 0);
        if (n < 0) {
            if (errno == EINTR) {
                continue;
            }
            return -1;
        }
        if (n == 0) {
            return -1;
        }
        off += (size_t)n;
    }
    return 0;
}

#ifndef __linux__
static int read_exact(int fd, void *buf, size_t len) {
    uint8_t *p = (uint8_t *)buf;
    size_t off = 0;
    while (off < len) {
        ssize_t n = recv(fd, p + off, len - off, 0);
        if (n < 0) {
            if (errno == EINTR) {
                continue;
            }
            return -1;
        }
        if (n == 0) {
            return 0; /* clean EOF */
        }
        off += (size_t)n;
    }
    return 1;
}
#endif

static int hal_send_cmd(int fd, uint16_t op, uint32_t id, bool want_ack,
                        const void *payload, uint32_t payload_len) {
    uint8_t frame[MZD_HAL_HDR_SIZE + 64];
    if (payload_len > 64u) {
        return -1;
    }
    struct mzd_hal_hdr hdr;
    hdr.magic_ver = MZD_HAL_MAGIC_VER;
    hdr.op = op;
    hdr.flags = (uint16_t)(MZD_HAL_FLAG_CMD | (want_ack ? MZD_HAL_FLAG_WANT_ACK : 0u));
    hdr.status = 0u;
    hdr.id = id;
    hdr.payload_len = payload_len;

    memcpy(frame, &hdr, MZD_HAL_HDR_SIZE);
    if (payload_len > 0u && payload != NULL) {
        memcpy(frame + MZD_HAL_HDR_SIZE, payload, payload_len);
    }
    return send_all(fd, frame, MZD_HAL_HDR_SIZE + payload_len);
}

/* Returns 1 on frame received, 0 on EOF, -1 on protocol or I/O error. */
static int hal_recv_frame(int fd, struct mzd_hal_hdr *hdr_out) {
#ifdef __linux__
    /* SOCK_SEQPACKET delivers one whole frame per recv(); MSG_TRUNC detects oversize frames. */
    ssize_t n;
    do {
        n = recv(fd, g_hal_rx, sizeof(g_hal_rx), MSG_TRUNC);
    } while (n < 0 && errno == EINTR);
    if (n == 0) {
        return 0;
    }
    if (n < (ssize_t)MZD_HAL_HDR_SIZE || (size_t)n > sizeof(g_hal_rx)) {
        return -1;
    }
    memcpy(hdr_out, g_hal_rx, MZD_HAL_HDR_SIZE);
    if (hdr_out->magic_ver != MZD_HAL_MAGIC_VER ||
        hdr_out->payload_len > MZD_MAX_HAL_PAYLOAD_BYTES ||
        (size_t)n != MZD_HAL_HDR_SIZE + (size_t)hdr_out->payload_len) {
        return -1;
    }
    return 1;
#else
    /* macOS dev/sim streams the identical [hdr(16) || payload] bytes over SOCK_STREAM. */
    int rc = read_exact(fd, g_hal_rx, MZD_HAL_HDR_SIZE);
    if (rc <= 0) {
        return rc;
    }
    memcpy(hdr_out, g_hal_rx, MZD_HAL_HDR_SIZE);
    if (hdr_out->magic_ver != MZD_HAL_MAGIC_VER ||
        hdr_out->payload_len > MZD_MAX_HAL_PAYLOAD_BYTES) {
        return -1;
    }
    if (hdr_out->payload_len > 0u) {
        rc = read_exact(fd, g_hal_rx + MZD_HAL_HDR_SIZE, hdr_out->payload_len);
        if (rc <= 0) {
            return -1;
        }
    }
    return 1;
#endif
}

static int input_recv_event(int fd, struct mzd_input_event *ev_out) {
#ifdef __linux__
    ssize_t n;
    do {
        n = recv(fd, ev_out, sizeof(*ev_out), MSG_TRUNC);
    } while (n < 0 && errno == EINTR);
    if (n == 0) {
        return 0;
    }
    return (n == (ssize_t)sizeof(*ev_out)) ? 1 : -1;
#else
    return read_exact(fd, ev_out, sizeof(*ev_out));
#endif
}

static int hal_wait_ack(int fd, uint32_t expected_id, uint16_t *status_out) {
    for (unsigned attempt = 0; attempt < 64u; ++attempt) {
        struct pollfd pfd;
        pfd.fd = fd;
        pfd.events = POLLIN;
        pfd.revents = 0;
        int prc = poll(&pfd, 1, 2000);
        if (prc < 0) {
            if (errno == EINTR) {
                continue;
            }
            return -1;
        }
        if (prc == 0 || (pfd.revents & (POLLERR | POLLNVAL))) {
            return -1; /* timed out or socket error waiting for ACK */
        }
        struct mzd_hal_hdr hdr;
        int rc = hal_recv_frame(fd, &hdr);
        if (rc <= 0) {
            return -1;
        }
        if (hdr.op == MZD_OP_ACK && hdr.id == expected_id) {
            *status_out = hdr.status;
            return 0;
        }
    }
    return -1;
}

static int touch_healthy_file(const char *path) {
    int fd = open(path, O_CREAT | O_WRONLY | O_TRUNC | O_NOFOLLOW, 0644);
    if (fd < 0) {
        perror("open(healthy)");
        return -1;
    }
    const char msg[] = "ready\n";
    ssize_t w = write(fd, msg, sizeof(msg) - 1u);
    int sync_rc = fsync(fd);
    close(fd);
    return (w == (ssize_t)(sizeof(msg) - 1u) && sync_rc == 0) ? 0 : -1;
}

int main(void) {
    signal(SIGPIPE, SIG_IGN);
    signal(SIGINT, handle_sig);
    signal(SIGTERM, handle_sig);

    const char *run_dir = getenv("MZD_RUN_DIR");
    if (run_dir == NULL || run_dir[0] == '\0') {
        run_dir = MZD_DEFAULT_RUN_DIR;
    }

    char shm_path[256], input_path[256], hal_path[256], healthy_path[256];
    if (join_path(shm_path, sizeof(shm_path), run_dir, "state.shm") != 0 ||
        join_path(input_path, sizeof(input_path), run_dir, "input.sock") != 0 ||
        join_path(hal_path, sizeof(hal_path), run_dir, "hal.sock") != 0 ||
        join_path(healthy_path, sizeof(healthy_path), run_dir, "healthy") != 0) {
        fprintf(stderr, "error: MZD_RUN_DIR path too long\n");
        return 1;
    }

    /* 1. Map /run/mzd/state.shm RO (O_NOFOLLOW + fstat size guard prevents SIGBUS). */
    int shm_fd = open(shm_path, O_RDONLY | O_NOFOLLOW);
    if (shm_fd < 0) {
        fprintf(stderr, "error: open(%s): %s\n", shm_path, strerror(errno));
        return 1;
    }
    struct stat st;
    if (fstat(shm_fd, &st) != 0 || !S_ISREG(st.st_mode) ||
        st.st_size < (off_t)sizeof(struct mzd_state_shm)) {
        fprintf(stderr, "error: %s is not a valid >= %zu-byte regular file\n",
                shm_path, sizeof(struct mzd_state_shm));
        close(shm_fd);
        return 1;
    }
    const struct mzd_state_shm *shm = (const struct mzd_state_shm *)mmap(
        NULL, sizeof(struct mzd_state_shm), PROT_READ, MAP_SHARED, shm_fd, 0);
    close(shm_fd);
    if (shm == MAP_FAILED) {
        perror("mmap(state.shm)");
        return 1;
    }

    struct mzd_state_shm snap;
    if (!mzd_state_shm_read(shm, &snap)) {
        fprintf(stderr, "error: invalid state.shm header\n");
        munmap((void *)(uintptr_t)shm, sizeof(struct mzd_state_shm));
        return 1;
    }
    int last_reverse = (snap.flags & MZD_FLAG_REVERSE_ACTIVE) ? 1 : 0;
    printf("[hello-cmu-c] state.shm seq=%u reverse=%d backlight=%u%% vol=%u/%u\n",
           snap.seq, last_reverse, snap.backlight_pct, snap.volume, snap.max_volume);

    /* 2. Connect to input.sock (16 B events) and hal.sock (binary C-ABI + TLV). */
    int input_fd = connect_unix_sock(input_path);
    int hal_fd = connect_unix_sock(hal_path);
    if (input_fd < 0 || hal_fd < 0) {
        if (input_fd >= 0) close(input_fd);
        if (hal_fd >= 0) close(hal_fd);
        munmap((void *)(uintptr_t)shm, sizeof(struct mzd_state_shm));
        return 1;
    }

    /* 3. Send SetBrightness, SetVolume, GuestReady, verify ACKs, and touch healthy. */
    uint8_t bright_payload[4] = { snap.backlight_pct ? snap.backlight_pct : 70u, 0u, 0u, 0u };
    struct mzd_cmd_set_volume vol_payload = { snap.volume, MZD_STREAM_MEDIA, { 0u, 0u } };
    uint16_t status = MZD_STATUS_OK;

    if (hal_send_cmd(hal_fd, MZD_OP_CMD_SET_BRIGHTNESS, 1u, true, bright_payload, 4u) != 0 ||
        hal_wait_ack(hal_fd, 1u, &status) != 0) {
        fprintf(stderr, "error: SetBrightness handshake failed\n");
        close(input_fd);
        close(hal_fd);
        munmap((void *)(uintptr_t)shm, sizeof(struct mzd_state_shm));
        return 1;
    }
    if (status != MZD_STATUS_OK) {
        fprintf(stderr, "warn: SetBrightness returned status=%u\n", status);
    }

    if (hal_send_cmd(hal_fd, MZD_OP_CMD_SET_VOLUME, 2u, true, &vol_payload,
                     (uint32_t)sizeof(vol_payload)) != 0 ||
        hal_wait_ack(hal_fd, 2u, &status) != 0) {
        fprintf(stderr, "error: SetVolume handshake failed\n");
        close(input_fd);
        close(hal_fd);
        munmap((void *)(uintptr_t)shm, sizeof(struct mzd_state_shm));
        return 1;
    }
    if (status != MZD_STATUS_OK) {
        fprintf(stderr, "warn: SetVolume returned status=%u\n", status);
    }

    if (hal_send_cmd(hal_fd, MZD_OP_CMD_GUEST_READY, 3u, true, NULL, 0u) != 0 ||
        hal_wait_ack(hal_fd, 3u, &status) != 0 ||
        status != MZD_STATUS_OK) {
        fprintf(stderr, "error: CmdGuestReady rejected (status=%u)\n", status);
        close(input_fd);
        close(hal_fd);
        munmap((void *)(uintptr_t)shm, sizeof(struct mzd_state_shm));
        return 1;
    }

    if (touch_healthy_file(healthy_path) != 0) {
        close(input_fd);
        close(hal_fd);
        munmap((void *)(uintptr_t)shm, sizeof(struct mzd_state_shm));
        return 1;
    }
    printf("[hello-cmu-c] ready (touched %s)\n", healthy_path);
    fflush(stdout);

    /* 4. Poll input.sock + hal.sock while checking state.shm Reverse state (< 50 ns). */
    while (!g_stop) {
        if (mzd_state_shm_read(shm, &snap)) {
            int rev = (snap.flags & MZD_FLAG_REVERSE_ACTIVE) ? 1 : 0;
            if (rev != last_reverse) {
                last_reverse = rev;
                printf("[hello-cmu-c] reverse=%d\n", rev);
            }
        }

        struct pollfd pfds[2];
        pfds[0].fd = input_fd;
        pfds[0].events = POLLIN;
        pfds[0].revents = 0;
        pfds[1].fd = hal_fd;
        pfds[1].events = POLLIN;
        pfds[1].revents = 0;

        int prc = poll(pfds, 2, 100);
        if (prc < 0) {
            if (errno == EINTR) {
                continue;
            }
            perror("poll");
            break;
        }
        if (prc == 0) {
            continue;
        }
        if ((pfds[0].revents & (POLLERR | POLLNVAL)) ||
            (pfds[1].revents & (POLLERR | POLLNVAL))) {
            break;
        }

        if (pfds[0].revents & (POLLIN | POLLHUP)) {
            struct mzd_input_event ev;
            int irc = input_recv_event(input_fd, &ev);
            if (irc <= 0) {
                break;
            }
            if (ev.kind == MZD_INPUT_KIND_ROTARY) {
                printf("[hello-cmu-c] rotary %s delta=%d\n",
                       ev.code == MZD_ROTARY_COMMANDER ? "commander" : "volume", (int)ev.x);
                if (ev.code == MZD_ROTARY_VOLUME) {
                    int32_t delta = (int32_t)ev.x;
                    (void)hal_send_cmd(hal_fd, MZD_OP_CMD_ADJUST_VOLUME, 10u, false,
                                       &delta, (uint32_t)sizeof(delta));
                }
            } else if (ev.kind == MZD_INPUT_KIND_BUTTON) {
                printf("[hello-cmu-c] button code=%u phase=%u\n", ev.code, ev.phase);
            } else if (ev.kind == MZD_INPUT_KIND_TOUCH) {
                printf("[hello-cmu-c] touch slot=%u phase=%u (%d,%d)\n",
                       ev.code, ev.phase, (int)ev.x, (int)ev.y);
            }
            fflush(stdout);
        }

        if (pfds[1].revents & (POLLIN | POLLHUP)) {
            struct mzd_hal_hdr hdr;
            int hrc = hal_recv_frame(hal_fd, &hdr);
            if (hrc <= 0) {
                break;
            }
            if (hdr.op == MZD_OP_EVT_SHUTDOWN_REQUESTED) {
                printf("[hello-cmu-c] shutdown requested -> PowerdownReady\n");
                fflush(stdout);
                (void)hal_send_cmd(hal_fd, MZD_OP_CMD_POWERDOWN_READY, 4u, true, NULL, 0u);
                break;
            }
        }
    }

    close(input_fd);
    close(hal_fd);
    munmap((void *)(uintptr_t)shm, sizeof(struct mzd_state_shm));
    return 0;
}
