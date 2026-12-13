# Mazda Gen-1 UX Invariants (Ground Truth)

Hardware-verified UX & ergonomic laws for **Mazda Connect Gen-1** (2014–2023 Gen-1 models, 7.0″ `800×480` `133 PPI` recessed TN-LVDS dash at ~30″ driver eye distance, Vivante GC2000 GLES2, Renesas VIP + Bose/TAU).

`mzd-kit`'s default optional `mzdd` daemon handles hardware safety baselines and semantic state — **Guests run with full Linux root freedom and own 100% of their visual style**, while obeying these non-negotiable automotive invariants so driving at 60 mph stays predictable and safe.

---

## 1. Audio, Volume & Stock Mazda Mute-Latch

- **Three real independent Bose/TAU streams:** `Media` (Music), `Navigation` (turn prompts, with `180 ms` post-prompt silence hold), and `Telephony` (phone calls). Never treat Nav or Call volume as legacy or read-only.
- **Music-only Mute:** Only `Media` can be muted by the driver. `Navigation` and `Telephony` are **never** user-muted.
- **Mute never breaks the active volume latch:** Pressing Mute while volume is latched to `Navigation` or `Telephony` toggles `music_muted` **without** altering `latched_stream`. The HUD briefly confirms `display_stream = Media` (`Muted` / unmuted), and the very next rotary/SWC Vol± twist continues adjusting the latched `Navigation` or `Telephony` stream without unmuting Music.
- **Zero unsolicited Volume HUD popups:** Show the Volume HUD **strictly** when `EvtVolumeUi.user_initiated == true` (`event_origin` in `UserKnob | UserSwc | UserMute`: rotary knob, SWC Vol±, or Mute press). Boot readbacks, amp polls, and stream-switch echoes (`user_initiated == false`, `event_origin == HwSync`) update internal state silently — never flash the HUD unless the driver touched a volume control.
- **Perceptual audio taper (recommended):** Real driving lives in the bottom 15–40% of Bose steps. Mapping visual bar fill with a monotonic curve (`vis = norm.powf(0.68)`, exact `0 → 0` and `1 → 1`, with exact inverse `vis.powf(1.0 / 0.68)` for 1:1 touch drag) keeps cruising volume legible without lying about min/max.

---

## 2. Safety & FMVSS 111 Reverse Interlock

- **2.0 s Federal Reverse ceiling:** Backup camera must present within 2.0 s of physical Gear-R (ADV7182 lock takes ~1.2 s).
- **`CAP_REVERSE_RENDER` contract:**
  - `0` (default, fail-safe for minimal/non-camera Guests): On Gear-R, `mzdd` sends `EvtYieldDrmMaster`; Guest drops DRM master and replies `CmdDrmYielded`, `mzdd` renders live `mzd-cam` via `/run/mzd/camera.shm` direct DRM failover, and returns control on Gear-R exit without killing the Guest.
  - `1` (explicit opt-out for custom Reverse-rendering Guests): Guest owns single-pass 60 FPS Reverse directly from `/run/mzd/camera.sock` with **true zero interference from `mzdd` — even if the Guest crashes or disconnects**. Your OS owns 100% of Reverse presentation and crash recovery.
- **Never blank Reverse or inject fake imagery:** Never allow brightness controls to blank LVDS backlight to `0` during Reverse, never cover live camera video with synthetic/demo clutter, and never fight `mzd-boot`'s universal **Hold `Back` while booting** recovery (or its `<= 15 ms` Reverse preemption of parked USB OS prompts).

---

## 3. Mazda Commander Spatial Grammar

Design for **eyes-free tactile operation** first, touch second:

| Hardware Input | Spatial Meaning |
| --- | --- |
| **Rotary Turn (`±1`)** | Move horizontally along the active horizon/rail, or vertically through a list, or adjust an inline value |
| **Dial Push (`Enter`)** | Primary direct action (open/connect/toggle/expand inline — never bury the happy path in a modal submenu) |
| **Physical Down-Bump (`↓`)** | Dive one spatial layer down (e.g., Top category rail → Settings rows; Home Stop 0 → Device Horizon) |
| **Physical Up-Bump (`↑`)** | Lift one spatial layer up (exact inverse of Down-Bump) |
| **`Back` Key** | Step back one layer / collapse inline expansion / cancel active connecting or pairing |

- **Zero nested CRUD modals:** Prefer smooth inline row expansion (dim neighbors to `~0.24` alpha) over modal dialogs, confirmation popups, or hold-to-confirm timers for easily reversible actions (e.g., forgetting a phone that re-pairs in seconds).
- **Collapse unused chrome:** Don't show multi-item hints (e.g., a `⌄` device-switcher chevron) when `< 2` items exist.

---

## 4. 7″ 133-PPI TN-LVDS Display Legibility (ISO 15008)

Laptop Retina pixels at 18″ lie brutally about a 7.0″ `133 PPI` (`0.191 mm/px`) dash display at 30″ in sunlight:

- **Hard `22 px` (`~3.0 mm` cap-height) typography floor:** Zero interactive or informative copy below `22 px`. Use `25–29 px` for primary list labels and `44–58 px` for glanceable hero titles.
- **Bold glanceable strokes:** Ephemeral HUD indicators (e.g., volume bar) need `>= 20 px` (`~3.8 mm`) thickness to read in peripheral vision — `6–8 px` (`1.5 mm`) hairlines disappear at 60 mph.
- **TN-LVDS off-axis contrast floor:** Keep muted secondary copy at `>= 0.62` Night / `>= 0.72` Day alpha on dark obsidian (`#03060A`) with zero double-dimming — `0.40–0.50` gray washes out at driver seating angles on the backlit TN panel.
- **Touch targets `>= 48 × 48 px` (`~9.2 mm`):** Always expand hit-rects generously around thin visual glyphs (e.g., top-left `<` back chevron gets a full corner zone).
- **Daylight glare adaptation:** Over bright daytime CarPlay/Maps frames, switch overlays to **100% flat high-contrast architectural ink** over light frosted pearl (zero 3D shadows/gloss/glow); reserve luminous light blades for dark night scenes.

---

## 5. Semantic Color Discipline

- **Red is sacred (`Critical Fault / Destructive` ONLY):** Reserve red (`#F87171` / `#DC2626`) strictly for real faults (camera signal unavailable, critical errors) or irreversible destructive actions (uninstall / wipe). **Never** use red for benign, one-press reversible states like **Mute** — use **Quiescent Neutral Slate** (`#94A3B8` Night / `#64748B` Daylight) so silencing audio reads as *"energy powered down"*, not *"system failure"*.
- **Amber (`#FDE68A` / `#F59E0B`):** Caution, retries, and reversible unpair/forget highlights (avoid over bright daytime Maps where golden highways sit behind overlays).
- **Emerald (`#6EE7B7`) / Sapphire (`#7DD3FC`):** Connected / Telephony (`Emerald`) and Navigation / Pairing / interactive focus (`Sapphire`).

---

## 6. Vivante GC2000 60.0 FPS Hardware Ceiling

Optimized single-pass DMABUF CarPlay runs at **`~5 ms` GPU work (`~11 ms` headroom inside the `16.67 ms` VSync budget)** on live Gen-1 silicon — leaving comfortable margin for crisp single-pass UI, while multi-pass full-screen blended blur or a double-compositing desktop compositor quickly erodes that margin on the 2012-era GC2000:

- **Strict single-pass budget:** `fullscreen_passes <= 1`, `fullscreen_blended_passes == 0`. Never stack fullscreen translucent scrims over live video (opt-in direct-scanout Wayland / `IPU1 DP-FG` hardware overlay is feasible future Phase 4 work).
- **Cap blended overlay overdraw:** Keep active HUD/inline-glow blended area tiny (`<= 95k–125k px`); use scissor-clipped 1-pass quarter-res Kawase frost only over bright external video, and zero-texture solid/gradient cushions over native dark screens.
- **Zero fake telemetry:** Never synthesize states, bars, or labels the hardware isn't genuinely reporting.
