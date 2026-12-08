// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-allocation Linux hardware workers for Mazda Connect Gen-1:
//! - [`LinuxReverseGpio`]: pre-opened `GPIO43` (`DI_VIP_SHIFTR`) `pread` poller (0 heap allocs/tick)
//! - [`AsyncAlsaWorker`]: non-blocking coalescing TI TLV320AIC310x card 0 ALSA worker
//! - [`Rs485RdsPort`]: receive-only UART5 (`/dev/ttymxc4`, 500 kbps 8N1) + `GPIO102` RS-485 RDS port

use crate::vip::{
    linux::{open_gpio_input_file, pread_gpio_bool},
    HW_REVERSE_GPIO, HW_RS485_BUF_EN_GPIO,
};
use mzdd_core::audio::{volume_to_tlv320_pcm, AudioHwTarget};
use mzdd_core::reverse::GpioFaultFilter;
use mzdd_core::tuner::RdsLineParser;
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::unix::io::AsRawFd;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

pub const UART5_RDS_DEV: &str = "/dev/ttymxc4";

/// Pre-opened FD `GPIO43` (`DI_VIP_SHIFTR`) poller using 1-syscall `pread` (0 heap allocs at 200 Hz).
pub struct LinuxReverseGpio {
    gpio: u32,
    file: Option<File>,
    filter: GpioFaultFilter,
}

impl LinuxReverseGpio {
    pub fn open_default() -> Self {
        Self::open(HW_REVERSE_GPIO)
    }

    pub fn open(gpio: u32) -> Self {
        let file = open_gpio_input_file(gpio);
        let initial = file
            .as_ref()
            .and_then(|f| pread_gpio_bool(f.as_raw_fd()))
            .unwrap_or(false);
        Self {
            gpio,
            file,
            filter: GpioFaultFilter::new(initial),
        }
    }

    #[inline]
    pub fn poll(&mut self) -> bool {
        if self.file.is_none() {
            self.file = open_gpio_input_file(self.gpio);
        }
        let reading = self
            .file
            .as_ref()
            .and_then(|f| pread_gpio_bool(f.as_raw_fd()))
            .ok_or(());
        if reading.is_err() {
            self.file = None;
        }
        self.filter.sample(reading)
    }
}

#[derive(Default)]
struct AlsaQueueState {
    pending: Option<AudioHwTarget>,
    stop: bool,
}

/// Non-blocking coalescing ALSA worker for TI TLV320AIC310x card 0 (never stalls VIP/reactor).
pub struct AsyncAlsaWorker {
    shared: Arc<(Mutex<AlsaQueueState>, Condvar)>,
}

impl AsyncAlsaWorker {
    pub fn spawn() -> Self {
        let shared = Arc::new((Mutex::new(AlsaQueueState::default()), Condvar::new()));
        let bg = Arc::clone(&shared);
        let _ = thread::Builder::new()
            .name("mzd-alsa".into())
            .spawn(move || {
                let mut last: Option<AudioHwTarget> = None;
                let (lock, cvar) = &*bg;
                loop {
                    let target = {
                        let mut guard = match lock.lock() {
                            Ok(g) => g,
                            Err(_) => return,
                        };
                        while guard.pending.is_none() && !guard.stop {
                            guard = match cvar.wait(guard) {
                                Ok(g) => g,
                                Err(_) => return,
                            };
                        }
                        if guard.stop {
                            return;
                        }
                        guard.pending.take()
                    };
                    if let Some(t) = target {
                        if last == Some(t) {
                            continue;
                        }
                        Self::apply_target(t, last);
                        last = Some(t);
                    }
                }
            });
        Self { shared }
    }

    pub fn submit(&self, target: AudioHwTarget) {
        let (lock, cvar) = &*self.shared;
        if let Ok(mut g) = lock.lock() {
            g.pending = Some(target);
            cvar.notify_one();
        }
    }

    fn run_amixer(args: &[&str]) {
        if let Ok(mut child) = Command::new("amixer")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            let _ = child.wait();
        }
    }

    fn apply_target(t: AudioHwTarget, prev: Option<AudioHwTarget>) {
        let pcm = volume_to_tlv320_pcm(t.step, t.max_volume).to_string();
        let mute_changed = prev.map_or(true, |p| p.muted != t.muted);
        let vol_changed = prev.map_or(true, |p| p.step != t.step || p.max_volume != t.max_volume);
        if t.muted {
            if mute_changed {
                Self::run_amixer(&["-D", "hw:0", "sset", "Line", "mute"]);
            }
            if vol_changed && !t.bose_amp {
                Self::run_amixer(&["-D", "hw:0", "sset", "PCM", &pcm]);
            }
        } else {
            if vol_changed && !t.bose_amp {
                Self::run_amixer(&["-D", "hw:0", "sset", "PCM", &pcm]);
            }
            if mute_changed {
                Self::run_amixer(&["-D", "hw:0", "sset", "Line", "unmute"]);
            }
        }
    }
}

impl Drop for AsyncAlsaWorker {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.shared;
        if let Ok(mut g) = lock.lock() {
            g.stop = true;
            cvar.notify_one();
        }
    }
}

/// Receive-only UART5 (`/dev/ttymxc4`, 500 kbps 8N1) RS-485 RDS port with `GPIO102` RX enable.
pub struct Rs485RdsPort {
    file: File,
    parser: RdsLineParser,
}

impl Rs485RdsPort {
    pub fn open_default() -> Option<Self> {
        let dir = PathBuf::from(format!("/sys/class/gpio/gpio{HW_RS485_BUF_EN_GPIO}"));
        if !dir.exists() {
            let _ = fs::write(
                "/sys/class/gpio/export",
                format!("{HW_RS485_BUF_EN_GPIO}\n"),
            );
        }
        let _ = fs::write(dir.join("direction"), "out\n");
        let _ = fs::write(dir.join("value"), "0\n");

        let file = OpenOptions::new().read(true).open(UART5_RDS_DEV).ok()?;
        let fd = file.as_raw_fd();
        unsafe {
            let mut tio: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut tio) != 0 {
                return None;
            }
            libc::cfmakeraw(&mut tio);
            tio.c_cflag |= libc::CS8 | libc::CLOCAL | libc::CREAD;
            tio.c_cflag &= !(libc::PARENB | libc::CSTOPB | libc::CRTSCTS);
            libc::cfsetispeed(&mut tio, libc::B500000);
            libc::cfsetospeed(&mut tio, libc::B500000);
            tio.c_cc[libc::VMIN] = 0;
            tio.c_cc[libc::VTIME] = 1;
            if libc::tcsetattr(fd, libc::TCSANOW, &tio) != 0 {
                return None;
            }
        }
        Some(Self {
            file,
            parser: RdsLineParser::default(),
        })
    }

    pub fn poll_pairs(&mut self) -> Vec<(String, String)> {
        let mut buf = [0u8; 256];
        match self.file.read(&mut buf) {
            Ok(n) if n > 0 => self.parser.push_bytes(&buf[..n]),
            _ => Vec::new(),
        }
    }
}
