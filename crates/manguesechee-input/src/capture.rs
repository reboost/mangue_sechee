//! Mouse and keyboard capture via Linux evdev.
//!
//! Supports exclusive grab (EVIOCGRAB) so that while the controller is
//! forwarding, the local compositor does NOT see the events.
//! Call `grab()` when entering forwarding mode, `ungrab()` when returning.

use anyhow::Context;
use evdev::{AbsoluteAxisType, InputEventKind, Key, PropType, RelativeAxisType};
use manguesechee_core::events::{InputEvent, KeyCode, MouseButton};
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use tracing::info;

/// The touchpad-specific coordinate handling used by libinput:
/// udev fuzz margins for hysteresis and per-axis physical resolution.
#[derive(Debug, Clone, Copy)]
struct TouchpadMotionConfig {
    scale_x: f32,
    scale_y: f32,
    margin_x: i32,
    margin_y: i32,
    hysteresis_enabled: bool,
}

impl Default for TouchpadMotionConfig {
    fn default() -> Self {
        Self {
            scale_x: 1.0,
            scale_y: 1.0,
            margin_x: 0,
            margin_y: 0,
            hysteresis_enabled: false,
        }
    }
}

impl TouchpadMotionConfig {
    fn from_device(device: &evdev::Device, path: &Path) -> Self {
        let Some(axes) = device.supported_absolute_axes() else {
            return Self::default();
        };

        // libinput uses MT position axes when present, otherwise ABS_X/Y.
        let (x_code, y_code) = if axes.contains(AbsoluteAxisType::ABS_MT_POSITION_X)
            && axes.contains(AbsoluteAxisType::ABS_MT_POSITION_Y)
        {
            (53usize, 54usize)
        } else if axes.contains(AbsoluteAxisType::ABS_X)
            && axes.contains(AbsoluteAxisType::ABS_Y)
        {
            (0usize, 1usize)
        } else {
            return Self::default();
        };

        let Ok(abs) = device.get_abs_state() else {
            return Self::default();
        };
        let (Some(x_axis), Some(y_axis)) = (abs.get(x_code), abs.get(y_code)) else {
            return Self::default();
        };

        // libinput imports LIBINPUT_FUZZ_XX from udev when kernel fuzz is
        // unset. When kernel fuzz is set, the kernel has already filtered
        // the stream, so applying it again here would double-filter motion.
        let x_fuzz = if x_axis.fuzz == 0 {
            read_libinput_fuzz(path, x_code).unwrap_or(0)
        } else {
            0
        };
        let y_fuzz = if y_axis.fuzz == 0 {
            read_libinput_fuzz(path, y_code).unwrap_or(0)
        } else {
            0
        };

        let margin_x = if x_fuzz > 0 {
            x_fuzz
        } else {
            x_axis.resolution.max(0) / 4
        };
        let margin_y = if y_fuzz > 0 {
            y_fuzz
        } else {
            y_axis.resolution.max(0) / 4
        };

        // libinput normalizes touchpad deltas to a 1000-DPI reference and
        // scales each axis independently to avoid distorted movement.
        let scale = |resolution: i32| {
            if resolution > 0 {
                (1000.0 / 25.4) / resolution as f32
            } else {
                1.0
            }
        };

        Self {
            scale_x: scale(x_axis.resolution),
            scale_y: scale(y_axis.resolution),
            margin_x,
            margin_y,
            hysteresis_enabled: x_fuzz > 0 || y_fuzz > 0,
        }
    }
}

/// Read the libinput fuzz property from udev's database without spawning a
/// process. Axis codes are formatted as two-digit hexadecimal, as in
/// LIBINPUT_FUZZ_35 for ABS_MT_POSITION_X.
fn read_libinput_fuzz(path: &Path, axis_code: usize) -> Option<i32> {
    let event_name = path.file_name()?.to_str()?;
    let device_number = fs::read_to_string(
        Path::new("/sys/class/input").join(event_name).join("dev"),
    )
    .ok()?;
    let record_path = Path::new("/run/udev/data")
        .join(format!("c{}", device_number.trim()));
    let record = fs::read_to_string(record_path).ok()?;
    parse_libinput_fuzz(&record, axis_code)
}

fn parse_libinput_fuzz(record: &str, axis_code: usize) -> Option<i32> {
    let property = format!("E:LIBINPUT_FUZZ_{axis_code:02x}=");
    record
        .lines()
        .find_map(|line| line.strip_prefix(&property))
        .and_then(|value| value.parse::<i32>().ok())
        .filter(|value| *value >= 0)
}

/// Equivalent to libinput's per-axis evdev_hysteresis().
fn hysteresis_position(input: i32, center: i32, margin: i32) -> i32 {
    let diff = input as i64 - center as i64;
    if diff.abs() <= margin.max(0) as i64 {
        center
    } else if diff > 0 {
        (input as i64 - margin as i64) as i32
    } else {
        (input as i64 + margin as i64) as i32
    }
}

fn accumulate_scaled_delta(delta: i32, scale: f32, remainder: &mut f32) -> i32 {
    let scaled = delta as f32 * scale + *remainder;
    let whole = scaled.trunc();
    *remainder = scaled - whole;
    whole as i32
}

/// Translation of raw pointer events, separate from the device so it can be tested.
#[derive(Default)]
struct Pointer {
    out: VecDeque<InputEvent>,
    pending_dx: i32,
    pending_dy: i32,
    pending_scroll_x: f32,
    pending_scroll_y: f32,

    // Touchpad (pavé tactile) tracking state
    touchpad_motion: Option<TouchpadMotionConfig>,
    motion_remainder_x: f32,
    motion_remainder_y: f32,
    slots: [Option<i32>; 16],
    active_slot: usize,
    btn_touch: bool,
    touch_active: bool,
    finger_count: u8,
    cur_x: Option<i32>,
    cur_y: Option<i32>,
    last_x: Option<i32>,
    last_y: Option<i32>,
    /// What the physical left button was reported as when it went down.
    left_as: Option<MouseButton>,
}

impl Pointer {
    /// Drop partial gestures when exclusive ownership changes.
    fn reset(&mut self) {
        *self = Self {
            touchpad_motion: self.touchpad_motion,
            left_as: self.left_as,
            out: std::mem::take(&mut self.out),
            ..Self::default()
        };
    }

    fn flush_motion(&mut self) {
        let sx = self.pending_scroll_x.trunc();
        let sy = self.pending_scroll_y.trunc();
        if sx != 0.0 || sy != 0.0 {
            self.pending_scroll_x -= sx;
            self.pending_scroll_y -= sy;
            self.out
                .push_back(InputEvent::MouseScroll { dx: sx, dy: sy });
        }
        if self.pending_dx != 0 || self.pending_dy != 0 {
            self.out.push_back(InputEvent::MouseMove {
                dx: std::mem::take(&mut self.pending_dx),
                dy: std::mem::take(&mut self.pending_dy),
            });
        }
    }

    fn emit(&mut self, event: InputEvent) {
        // Motion reported before a button or wheel must stay before it.
        self.flush_motion();
        self.out.push_back(event);
    }

    fn button(&mut self, button: MouseButton, value: i32) {
        self.emit(InputEvent::MouseButton {
            button,
            pressed: value != 0,
        });
    }

    fn push(&mut self, kind: InputEventKind, value: i32) {
        match kind {
            InputEventKind::Synchronization(_) => {
                // Update touch_active status across all slots and btn_touch
                let any_slot = self.slots.iter().any(|s| s.is_some());
                self.touch_active = any_slot || self.btn_touch;
                if !self.touch_active {
                    self.cur_x = None;
                    self.cur_y = None;
                    self.last_x = None;
                    self.last_y = None;
                    self.finger_count = 0;
                    self.motion_remainder_x = 0.0;
                    self.motion_remainder_y = 0.0;
                }

                // Apply libinput-compatible touchpad hysteresis before
                // deriving deltas. last_x/last_y hold the filtered center,
                // not the latest noisy raw coordinate.
                if self.touch_active {
                    if let (Some(cx), Some(cy)) = (self.cur_x, self.cur_y) {
                        if let (Some(lx), Some(ly)) = (self.last_x, self.last_y) {
                            let settings = self.touchpad_motion;
                            let (filtered_x, filtered_y) = match settings {
                                Some(s) if s.hysteresis_enabled => (
                                    hysteresis_position(cx, lx, s.margin_x),
                                    hysteresis_position(cy, ly, s.margin_y),
                                ),
                                _ => (cx, cy),
                            };
                            let dx = filtered_x - lx;
                            let dy = filtered_y - ly;

                            if dx != 0 || dy != 0 {
                                if self.finger_count >= 2 {
                                    // Keep two-finger scroll distance physically
                                    // consistent across axes with different resolutions.
                                    let scale_x = settings.map_or(1.0, |s| s.scale_x);
                                    let scale_y = settings.map_or(1.0, |s| s.scale_y);
                                    self.pending_scroll_y -= (dy as f32 * scale_y) / 16.0;
                                    self.pending_scroll_x -= (dx as f32 * scale_x) / 16.0;
                                } else {
                                    let (scaled_dx, scaled_dy) = match settings {
                                        Some(s) => (
                                            accumulate_scaled_delta(
                                                dx,
                                                s.scale_x,
                                                &mut self.motion_remainder_x,
                                            ),
                                            accumulate_scaled_delta(
                                                dy,
                                                s.scale_y,
                                                &mut self.motion_remainder_y,
                                            ),
                                        ),
                                        None => (dx, dy),
                                    };
                                    self.pending_dx += scaled_dx;
                                    self.pending_dy += scaled_dy;
                                }
                            }
                            self.last_x = Some(filtered_x);
                            self.last_y = Some(filtered_y);
                        } else {
                            // The first report of a contact establishes the
                            // hysteresis center and must not move the pointer.
                            self.last_x = Some(cx);
                            self.last_y = Some(cy);
                        }
                    }
                }

                self.flush_motion();
            }

            InputEventKind::RelAxis(axis) => match axis {
                RelativeAxisType::REL_X => {
                    self.pending_dx += value;
                }
                RelativeAxisType::REL_Y => {
                    self.pending_dy += value;
                }
                RelativeAxisType::REL_WHEEL => self.emit(InputEvent::MouseScroll {
                    dx: 0.0,
                    dy: value as f32,
                }),
                RelativeAxisType::REL_HWHEEL => self.emit(InputEvent::MouseScroll {
                    dx: value as f32,
                    dy: 0.0,
                }),
                _ => {}
            },

            InputEventKind::AbsAxis(axis) => match axis {
                AbsoluteAxisType::ABS_MT_SLOT => {
                    let s = value as usize;
                    if s < self.slots.len() {
                        self.active_slot = s;
                    }
                }
                AbsoluteAxisType::ABS_X => {
                    if self.touch_active {
                        self.cur_x = Some(value);
                    }
                }
                AbsoluteAxisType::ABS_Y => {
                    if self.touch_active {
                        self.cur_y = Some(value);
                    }
                }
                AbsoluteAxisType::ABS_MT_POSITION_X => {
                    if self.active_slot == 0 {
                        self.cur_x = Some(value);
                    }
                }
                AbsoluteAxisType::ABS_MT_POSITION_Y => {
                    if self.active_slot == 0 {
                        self.cur_y = Some(value);
                    }
                }
                AbsoluteAxisType::ABS_MT_TRACKING_ID => {
                    if self.active_slot < self.slots.len() {
                        if value >= 0 {
                            self.slots[self.active_slot] = Some(value);
                        } else {
                            self.slots[self.active_slot] = None;
                        }
                    }
                    let any_slot = self.slots.iter().any(|s| s.is_some());
                    self.touch_active = any_slot || self.btn_touch;
                    if !self.touch_active {
                        self.cur_x = None;
                        self.cur_y = None;
                        self.last_x = None;
                        self.last_y = None;
                        self.finger_count = 0;
                    }
                }
                _ => {}
            },

            InputEventKind::Key(key) => match key {
                Key::BTN_TOUCH => {
                    self.btn_touch = value != 0;
                    let any_slot = self.slots.iter().any(|s| s.is_some());
                    self.touch_active = any_slot || self.btn_touch;
                    if !self.touch_active {
                        self.cur_x = None;
                        self.cur_y = None;
                        self.last_x = None;
                        self.last_y = None;
                        self.finger_count = 0;
                    }
                }
                Key::BTN_TOOL_FINGER => {
                    let new_count = if value != 0 {
                        1
                    } else if self.finger_count == 1 {
                        0
                    } else {
                        self.finger_count
                    };
                    if new_count != self.finger_count {
                        self.finger_count = new_count;
                        self.last_x = None;
                        self.last_y = None;
                        self.motion_remainder_x = 0.0;
                        self.motion_remainder_y = 0.0;
                    }
                }
                Key::BTN_TOOL_DOUBLETAP => {
                    let new_count = if value != 0 {
                        2
                    } else if self.finger_count == 2 {
                        1
                    } else {
                        self.finger_count
                    };
                    if new_count != self.finger_count {
                        self.finger_count = new_count;
                        self.last_x = None;
                        self.last_y = None;
                        self.motion_remainder_x = 0.0;
                        self.motion_remainder_y = 0.0;
                    }
                }
                Key::BTN_TOOL_TRIPLETAP => {
                    let new_count = if value != 0 {
                        3
                    } else if self.finger_count == 3 {
                        2
                    } else {
                        self.finger_count
                    };
                    if new_count != self.finger_count {
                        self.finger_count = new_count;
                        self.last_x = None;
                        self.last_y = None;
                        self.motion_remainder_x = 0.0;
                        self.motion_remainder_y = 0.0;
                    }
                }
                Key::BTN_TOOL_QUADTAP => {
                    let new_count = if value != 0 {
                        4
                    } else if self.finger_count == 4 {
                        3
                    } else {
                        self.finger_count
                    };
                    if new_count != self.finger_count {
                        self.finger_count = new_count;
                        self.last_x = None;
                        self.last_y = None;
                        self.motion_remainder_x = 0.0;
                        self.motion_remainder_y = 0.0;
                    }
                }
                Key::BTN_LEFT => {
                    // Press and release must name the same logical button.
                    let button = match self.left_as.take() {
                        Some(button) if value == 0 => button,
                        _ if self.finger_count == 2 => MouseButton::Right,
                        _ => MouseButton::Left,
                    };
                    if value != 0 {
                        self.left_as = Some(button);
                    }
                    self.button(button, value);
                }
                Key::BTN_RIGHT => self.button(MouseButton::Right, value),
                Key::BTN_MIDDLE => self.button(MouseButton::Middle, value),
                Key::BTN_SIDE => self.button(MouseButton::Other(4), value),
                Key::BTN_EXTRA => self.button(MouseButton::Other(5), value),
                _ => {}
            },
            _ => {}
        }
    }
}

pub struct MouseCapture {
    stream: evdev::EventStream,
    is_grabbed: bool,
    pointer: Pointer,
}

impl MouseCapture {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        info!("opening pointer/touchpad device: {}", path.display());
        let device =
            evdev::Device::open(path).with_context(|| format!("open {}", path.display()))?;
        info!("  → {}", device.name().unwrap_or("<unknown>"));
        let touchpad_motion = is_touchpad_device(&device).then(|| {
            let settings = TouchpadMotionConfig::from_device(&device, path);
            info!(
                "touchpad motion: scale={:.3}x{:.3}, hysteresis={} (margin={}x{})",
                settings.scale_x,
                settings.scale_y,
                settings.hysteresis_enabled,
                settings.margin_x,
                settings.margin_y
            );
            settings
        });
        let stream = device.into_event_stream()?;
        Ok(Self {
            stream,
            is_grabbed: false,
            pointer: Pointer {
                touchpad_motion,
                ..Pointer::default()
            },
        })
    }

    /// Exclusively grab the device — local compositor stops seeing events.
    pub fn grab(&mut self) -> anyhow::Result<()> {
        if !self.is_grabbed {
            self.stream.device_mut().grab()?;
            self.is_grabbed = true;
            info!("pointer/touchpad grabbed");
        }
        self.pointer.reset();
        Ok(())
    }

    /// Release the exclusive grab. On error the caller must drop the device:
    /// closing the descriptor is then the only way to give input back.
    pub fn ungrab(&mut self) -> anyhow::Result<()> {
        self.pointer.reset();
        if self.is_grabbed {
            self.stream.device_mut().ungrab()?;
            self.is_grabbed = false;
            info!("pointer/touchpad ungrabbed");
        }
        Ok(())
    }

    pub async fn next_event(&mut self) -> anyhow::Result<InputEvent> {
        loop {
            if let Some(event) = self.pointer.out.pop_front() {
                return Ok(event);
            }
            let ev = self.stream.next_event().await?;
            self.pointer.push(ev.kind(), ev.value());
        }
    }
}

impl Drop for MouseCapture {
    fn drop(&mut self) {
        let _ = self.ungrab();
    }
}

pub struct KeyboardCapture {
    stream: evdev::EventStream,
    is_grabbed: bool,
}

impl KeyboardCapture {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        info!("opening keyboard: {}", path.display());
        let device =
            evdev::Device::open(path).with_context(|| format!("open {}", path.display()))?;
        info!("  → {}", device.name().unwrap_or("<unknown>"));
        let stream = device.into_event_stream()?;
        Ok(Self {
            stream,
            is_grabbed: false,
        })
    }

    pub fn grab(&mut self) -> anyhow::Result<()> {
        if !self.is_grabbed {
            self.stream.device_mut().grab()?;
            self.is_grabbed = true;
            info!("keyboard grabbed");
        }
        Ok(())
    }

    pub fn ungrab(&mut self) -> anyhow::Result<()> {
        if self.is_grabbed {
            self.stream.device_mut().ungrab()?;
            self.is_grabbed = false;
            info!("keyboard ungrabbed");
        }
        Ok(())
    }

    /// Keys physically held right now (e.g. when the reader is opened).
    pub fn held(&self) -> Vec<KeyCode> {
        self.stream
            .device()
            .get_key_state()
            .map(|keys| {
                keys.iter()
                    .filter(|k| !is_mouse_button(*k))
                    .map(|k| KeyCode(k.code()))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub async fn next_event(&mut self) -> anyhow::Result<InputEvent> {
        loop {
            let ev = self.stream.next_event().await?;
            if let InputEventKind::Key(key) = ev.kind() {
                if is_mouse_button(key) {
                    continue;
                }
                match ev.value() {
                    0 => {
                        return Ok(InputEvent::Key {
                            key: KeyCode(key.code()),
                            pressed: false,
                        })
                    }
                    1 => {
                        return Ok(InputEvent::Key {
                            key: KeyCode(key.code()),
                            pressed: true,
                        })
                    }
                    _ => continue,
                }
            }
        }
    }
}

impl Drop for KeyboardCapture {
    fn drop(&mut self) {
        let _ = self.ungrab();
    }
}

fn is_mouse_button(key: Key) -> bool {
    (0x110..=0x11f).contains(&key.code())
}

fn is_ignored_device(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.contains("manguesechee")
        || lower.contains("virtual")
        || lower.contains("uinput")
        || lower.contains("stylus")
        || lower.contains("unknown")
        || lower.contains("power button")
        || lower.contains("sleep button")
        || lower.contains("video bus")
        || lower.contains("hotkey")
        || lower.contains("lid switch")
        || lower.contains("earpods")
        || lower.contains("headphone")
        // Whole words only: "Microsoft" keyboards are not microphones.
        || lower
            .split(|c: char| !c.is_alphanumeric())
            .any(|word| word == "mic" || word == "microphone")
        || lower.contains("speaker")
        || lower.contains("elan2513")
}

pub fn is_touchpad_device(device: &evdev::Device) -> bool {
    let name = device.name().unwrap_or("<unknown>");
    let lower = name.to_lowercase();
    let has_abs = device
        .supported_absolute_axes()
        .map(|a| {
            a.contains(AbsoluteAxisType::ABS_X) || a.contains(AbsoluteAxisType::ABS_MT_POSITION_X)
        })
        .unwrap_or(false);
    let has_touch_keys = device
        .supported_keys()
        .map(|k| k.contains(Key::BTN_TOOL_FINGER) || k.contains(Key::BTN_TOUCH))
        .unwrap_or(false);
    has_abs
        && has_touch_keys
        && (lower.contains("touchpad")
            || lower.contains("trackpad")
            || lower.contains("glidepoint"))
}

fn sorted_event_entries() -> anyhow::Result<Vec<std::fs::DirEntry>> {
    let mut entries: Vec<_> = std::fs::read_dir("/dev/input")
        .context("read /dev/input")?
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with("event"))
        .collect();

    // Natural numeric sort: event0, event1, ..., event9, event10, ...
    entries.sort_by_key(|e| {
        e.file_name()
            .to_str()
            .and_then(|s| s.strip_prefix("event"))
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(u32::MAX)
    });
    Ok(entries)
}

fn is_mouse_or_touchpad(device: &evdev::Device) -> bool {
    let name = device.name().unwrap_or("<unknown>");
    let lower = name.to_lowercase();
    if is_ignored_device(name) || lower.contains("touchscreen") {
        return false;
    }

    // 1. Standard relative mouse (e.g. USB/Bluetooth/Wireless mouse)
    let has_rel = device
        .supported_relative_axes()
        .map(|a| a.contains(RelativeAxisType::REL_X) && a.contains(RelativeAxisType::REL_Y))
        .unwrap_or(false);
    let has_mouse_btn = device
        .supported_keys()
        .map(|k| k.contains(Key::BTN_LEFT) || k.contains(Key::BTN_RIGHT))
        .unwrap_or(false);

    if has_rel && has_mouse_btn {
        return true;
    }

    // 2. Touchpad / trackpad / pavé tactile
    let has_abs = device
        .supported_absolute_axes()
        .map(|a| {
            (a.contains(AbsoluteAxisType::ABS_X) && a.contains(AbsoluteAxisType::ABS_Y))
                || (a.contains(AbsoluteAxisType::ABS_MT_POSITION_X)
                    && a.contains(AbsoluteAxisType::ABS_MT_POSITION_Y))
        })
        .unwrap_or(false);

    let has_touch_keys = device
        .supported_keys()
        .map(|k| {
            k.contains(Key::BTN_TOOL_FINGER)
                || k.contains(Key::BTN_TOUCH)
                || k.contains(Key::BTN_LEFT)
        })
        .unwrap_or(false);

    let props = device.properties();
    let is_direct = props.contains(PropType::DIRECT);
    let is_pointer = props.contains(PropType::POINTER)
        || props.contains(PropType::BUTTONPAD)
        || props.contains(PropType::SEMI_MT);
    let name_indicates_touchpad =
        lower.contains("touchpad") || lower.contains("trackpad") || lower.contains("glidepoint");

    if has_abs && has_touch_keys && !is_direct && (is_pointer || name_indicates_touchpad) {
        return true;
    }

    false
}

pub fn find_all_mice() -> Vec<PathBuf> {
    let entries = match sorted_event_entries() {
        Ok(e) => e,
        Err(_) => return Vec::new(),
    };
    let mut discovered: Vec<(PathBuf, String)> = Vec::new();
    for entry in entries {
        let path = entry.path();
        if let Ok(device) = evdev::Device::open(&path) {
            let name = device.name().unwrap_or("<unknown>").to_string();
            if is_mouse_or_touchpad(&device) {
                discovered.push((path, name));
            }
        }
    }

    // Deduplicate companion devices: if we have a dedicated Touchpad node (e.g. "SYNA... Touchpad"),
    // discard the legacy/dummy companion Mouse node ("SYNA... Mouse").
    let has_touchpad = discovered
        .iter()
        .any(|(_, name)| name.to_lowercase().contains("touchpad"));
    let mut mice = Vec::new();
    for (path, name) in discovered {
        let lower = name.to_lowercase();
        if has_touchpad
            && !lower.contains("touchpad")
            && (lower.contains("syna") || lower.contains("alps"))
        {
            info!(
                "skipping duplicate companion pointer: {} ({})",
                path.display(),
                name
            );
            continue;
        }
        info!("found pointer/touchpad: {} ({})", path.display(), name);
        mice.push(path);
    }
    mice
}

pub fn find_all_keyboards() -> Vec<PathBuf> {
    let entries = match sorted_event_entries() {
        Ok(e) => e,
        Err(_) => return Vec::new(),
    };
    let mut keyboards = Vec::new();
    for entry in entries {
        let path = entry.path();
        if let Ok(device) = evdev::Device::open(&path) {
            let name = device.name().unwrap_or("<unknown>");
            if is_ignored_device(name) {
                continue;
            }
            let has_alpha = device
                .supported_keys()
                .map(|k| {
                    k.contains(Key::KEY_A) && k.contains(Key::KEY_Z) && k.contains(Key::KEY_ENTER)
                })
                .unwrap_or(false);

            if has_alpha {
                info!("found keyboard: {} ({})", path.display(), name);
                keyboards.push(path);
            }
        }
    }
    keyboards
}

pub fn find_mouse() -> anyhow::Result<PathBuf> {
    find_all_mice()
        .into_iter()
        .next()
        .context("no mouse found in /dev/input")
}

pub fn find_keyboard() -> anyhow::Result<PathBuf> {
    find_all_keyboards()
        .into_iter()
        .next()
        .context("no keyboard found in /dev/input")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drain(p: &mut Pointer) -> Vec<InputEvent> {
        p.out.drain(..).collect()
    }

    #[test]
    fn libinput_hysteresis_discards_motion_inside_each_axis_margin() {
        assert_eq!(hysteresis_position(115, 100, 16), 100);
        assert_eq!(hysteresis_position(85, 100, 16), 100);
        assert_eq!(hysteresis_position(120, 100, 16), 104);
        assert_eq!(hysteresis_position(80, 100, 16), 96);
    }

    #[test]
    fn libinput_fuzz_properties_use_hexadecimal_axis_codes() {
        let record = "E:LIBINPUT_FUZZ_35=16\nE:LIBINPUT_FUZZ_36=18\n";
        assert_eq!(parse_libinput_fuzz(record, 53), Some(16));
        assert_eq!(parse_libinput_fuzz(record, 54), Some(18));
        assert_eq!(parse_libinput_fuzz(record, 0), None);
        assert_eq!(parse_libinput_fuzz("E:LIBINPUT_FUZZ_35=-1", 53), None);
    }

    #[test]
    fn touchpad_axis_scaling_preserves_fractional_motion() {
        let mut remainder = 0.0;
        assert_eq!(accumulate_scaled_delta(1, 0.25, &mut remainder), 0);
        assert_eq!(accumulate_scaled_delta(1, 0.25, &mut remainder), 0);
        assert_eq!(accumulate_scaled_delta(1, 0.25, &mut remainder), 0);
        assert_eq!(accumulate_scaled_delta(1, 0.25, &mut remainder), 1);
        assert!((remainder).abs() < f32::EPSILON);
    }

    #[test]
    fn both_axes_of_one_report_form_one_move_before_a_click() {
        let mut p = Pointer::default();
        p.push(InputEventKind::RelAxis(RelativeAxisType::REL_X), 3);
        p.push(InputEventKind::RelAxis(RelativeAxisType::REL_Y), 4);
        assert!(drain(&mut p).is_empty(), "moved before SYN_REPORT");
        p.push(InputEventKind::Key(Key::BTN_LEFT), 1);
        assert!(matches!(
            drain(&mut p)[..],
            [
                InputEvent::MouseMove { dx: 3, dy: 4 },
                InputEvent::MouseButton { pressed: true, .. }
            ]
        ));
    }

    #[test]
    fn a_click_releases_the_button_it_pressed() {
        let mut p = Pointer::default();
        for (fingers_down, fingers_up, button) in
            [(2, 1, MouseButton::Right), (1, 2, MouseButton::Left)]
        {
            p.finger_count = fingers_down;
            p.push(InputEventKind::Key(Key::BTN_LEFT), 1);
            p.finger_count = fingers_up;
            p.push(InputEventKind::Key(Key::BTN_LEFT), 0);
            for event in drain(&mut p) {
                assert!(matches!(event, InputEvent::MouseButton { button: b, .. } if b == button));
            }
        }
    }

    #[test]
    fn microsoft_is_not_a_microphone() {
        assert!(!is_ignored_device("Microsoft Wired Keyboard 600"));
        assert!(is_ignored_device("USB Mic"));
        assert!(is_ignored_device("Blue Microphone"));
    }
}
