//! Ordinary mouse and keyboard capture via Linux evdev.
//!
//! Touchpads are excluded from this path and processed by the libinput worker.
//! EVIOCGRAB remains dynamic: devices are grabbed only while forwarding and
//! explicitly released when local control is restored.

use anyhow::Context;
use evdev::{InputEventKind, Key, RelativeAxisType};
use manguesechee_core::events::{InputEvent, KeyCode, MouseButton};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use tracing::info;

#[derive(Default)]
struct Pointer {
    out: VecDeque<InputEvent>,
    pending_dx: i32,
    pending_dy: i32,
    pending_scroll_x: f32,
    pending_scroll_y: f32,
    high_res_horizontal: bool,
    high_res_vertical: bool,
}

impl Pointer {
    fn reset(&mut self) {
        let high_res_horizontal = self.high_res_horizontal;
        let high_res_vertical = self.high_res_vertical;
        *self = Self {
            high_res_horizontal,
            high_res_vertical,
            ..Self::default()
        };
    }

    fn flush_motion(&mut self) {
        let dx = std::mem::take(&mut self.pending_scroll_x);
        let dy = std::mem::take(&mut self.pending_scroll_y);
        if dx != 0.0 || dy != 0.0 {
            self.out.push_back(InputEvent::MouseScroll { dx, dy });
        }
        if self.pending_dx != 0 || self.pending_dy != 0 {
            self.out.push_back(InputEvent::MouseMove {
                dx: std::mem::take(&mut self.pending_dx),
                dy: std::mem::take(&mut self.pending_dy),
            });
        }
    }

    fn emit(&mut self, event: InputEvent) {
        // Keep motion generated earlier in an evdev frame ahead of buttons.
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
            InputEventKind::Synchronization(_) => self.flush_motion(),
            InputEventKind::RelAxis(axis) => match axis {
                RelativeAxisType::REL_X => self.pending_dx += value,
                RelativeAxisType::REL_Y => self.pending_dy += value,
                // High-resolution Linux wheel events are measured in 1/120
                // wheel clicks. Ignore the paired low-resolution event when
                // the device advertises a high-resolution axis.
                RelativeAxisType::REL_WHEEL if !self.high_res_vertical => {
                    self.pending_scroll_y += value as f32;
                }
                RelativeAxisType::REL_HWHEEL if !self.high_res_horizontal => {
                    self.pending_scroll_x += value as f32;
                }
                RelativeAxisType::REL_WHEEL_HI_RES => {
                    self.pending_scroll_y += value as f32 / 120.0;
                }
                RelativeAxisType::REL_HWHEEL_HI_RES => {
                    self.pending_scroll_x += value as f32 / 120.0;
                }
                _ => {}
            },
            InputEventKind::Key(key) => match key {
                Key::BTN_LEFT => self.button(MouseButton::Left, value),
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
        info!("opening relative mouse: {}", path.display());
        let device =
            evdev::Device::open(path).with_context(|| format!("open {}", path.display()))?;
        anyhow::ensure!(
            is_relative_mouse(&device),
            "{} is not an ordinary relative mouse; touchpads are managed by libinput",
            path.display()
        );
        info!("  → {}", device.name().unwrap_or("<unknown>"));

        let axes = device.supported_relative_axes();
        let pointer = Pointer {
            high_res_horizontal: axes
                .map(|supported| supported.contains(RelativeAxisType::REL_HWHEEL_HI_RES))
                .unwrap_or(false),
            high_res_vertical: axes
                .map(|supported| supported.contains(RelativeAxisType::REL_WHEEL_HI_RES))
                .unwrap_or(false),
            ..Pointer::default()
        };

        let stream = device.into_event_stream()?;
        Ok(Self {
            stream,
            is_grabbed: false,
            pointer,
        })
    }

    /// Exclusively grab the device — the local compositor stops seeing events.
    pub fn grab(&mut self) -> anyhow::Result<()> {
        if !self.is_grabbed {
            self.stream.device_mut().grab()?;
            self.is_grabbed = true;
            info!("relative mouse grabbed");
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
            info!("relative mouse ungrabbed");
        }
        Ok(())
    }

    pub async fn next_event(&mut self) -> anyhow::Result<InputEvent> {
        loop {
            if let Some(event) = self.pointer.out.pop_front() {
                return Ok(event);
            }
            let event = self.stream.next_event().await?;
            self.pointer.push(event.kind(), event.value());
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
                    .filter(|key| !is_mouse_button(*key))
                    .map(|key| KeyCode(key.code()))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub async fn next_event(&mut self) -> anyhow::Result<InputEvent> {
        loop {
            let event = self.stream.next_event().await?;
            if let InputEventKind::Key(key) = event.kind() {
                if is_mouse_button(key) {
                    continue;
                }
                match event.value() {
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
            .split(|character: char| !character.is_alphanumeric())
            .any(|word| word == "mic" || word == "microphone")
        || lower.contains("speaker")
        || lower.contains("elan2513")
}

/// Best-effort filter for excluding absolute touchpads from the raw mouse
/// scanner. Libinput's own udev capability detection is authoritative for
/// deciding which devices use the touchpad processing path.
pub fn is_touchpad_device(device: &evdev::Device) -> bool {
    let name = device.name().unwrap_or("<unknown>");
    let lower = name.to_lowercase();
    let has_abs = device
        .supported_absolute_axes()
        .map(|axes| {
            (axes.contains(evdev::AbsoluteAxisType::ABS_X)
                && axes.contains(evdev::AbsoluteAxisType::ABS_Y))
                || (axes.contains(evdev::AbsoluteAxisType::ABS_MT_POSITION_X)
                    && axes.contains(evdev::AbsoluteAxisType::ABS_MT_POSITION_Y))
        })
        .unwrap_or(false);
    let has_touch_keys = device
        .supported_keys()
        .map(|keys| {
            keys.contains(Key::BTN_TOOL_FINGER)
                || keys.contains(Key::BTN_TOOL_DOUBLETAP)
                || keys.contains(Key::BTN_TOUCH)
        })
        .unwrap_or(false);
    let properties = device.properties();
    let is_direct = properties.contains(evdev::PropType::DIRECT);
    let is_pointer = properties.contains(evdev::PropType::POINTER)
        || properties.contains(evdev::PropType::BUTTONPAD)
        || properties.contains(evdev::PropType::SEMI_MT);
    let name_indicates_touchpad =
        lower.contains("touchpad") || lower.contains("trackpad") || lower.contains("glidepoint");

    has_abs && has_touch_keys && !is_direct && (is_pointer || name_indicates_touchpad)
}

fn is_relative_mouse(device: &evdev::Device) -> bool {
    let name = device.name().unwrap_or("<unknown>");
    if is_ignored_device(name)
        || name.to_lowercase().contains("touchscreen")
        || is_touchpad_device(device)
    {
        return false;
    }
    let has_relative_axes = device
        .supported_relative_axes()
        .map(|axes| {
            axes.contains(RelativeAxisType::REL_X) && axes.contains(RelativeAxisType::REL_Y)
        })
        .unwrap_or(false);
    let has_mouse_button = device
        .supported_keys()
        .map(|keys| keys.contains(Key::BTN_LEFT) || keys.contains(Key::BTN_RIGHT))
        .unwrap_or(false);
    has_relative_axes && has_mouse_button
}

fn sorted_event_entries() -> anyhow::Result<Vec<std::fs::DirEntry>> {
    let mut entries: Vec<_> = std::fs::read_dir("/dev/input")
        .context("read /dev/input")?
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("event"))
        .collect();
    // Natural numeric order: event0, event1, ..., event9, event10, ...
    entries.sort_by_key(|entry| {
        entry
            .file_name()
            .to_str()
            .and_then(|name| name.strip_prefix("event"))
            .and_then(|number| number.parse::<u32>().ok())
            .unwrap_or(u32::MAX)
    });
    Ok(entries)
}

pub fn find_all_mice() -> Vec<PathBuf> {
    let entries = match sorted_event_entries() {
        Ok(entries) => entries,
        Err(_) => return Vec::new(),
    };

    let mut discovered = Vec::new();
    for entry in entries {
        let path = entry.path();
        if let Ok(device) = evdev::Device::open(&path) {
            let name = device.name().unwrap_or("<unknown>").to_string();
            let mouse = is_relative_mouse(&device);
            let touchpad = is_touchpad_device(&device);
            discovered.push((path, name, touchpad, mouse));
        }
    }

    let has_touchpad = discovered.iter().any(|(_, _, touchpad, _)| *touchpad);
    let mut mice = Vec::new();
    for (path, name, _, mouse) in discovered {
        if !mouse {
            continue;
        }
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
        info!("found relative mouse: {} ({})", path.display(), name);
        mice.push(path);
    }
    mice
}

pub fn find_all_keyboards() -> Vec<PathBuf> {
    let entries = match sorted_event_entries() {
        Ok(entries) => entries,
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
                .map(|keys| {
                    keys.contains(Key::KEY_A)
                        && keys.contains(Key::KEY_Z)
                        && keys.contains(Key::KEY_ENTER)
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

    fn drain(pointer: &mut Pointer) -> Vec<InputEvent> {
        pointer.out.drain(..).collect()
    }

    #[test]
    fn relative_mouse_motion_is_batched_before_clicks() {
        let mut pointer = Pointer::default();
        pointer.push(InputEventKind::RelAxis(RelativeAxisType::REL_X), 3);
        pointer.push(InputEventKind::RelAxis(RelativeAxisType::REL_Y), 4);
        assert!(drain(&mut pointer).is_empty());
        pointer.push(InputEventKind::Key(Key::BTN_LEFT), 1);
        assert!(matches!(
            drain(&mut pointer).as_slice(),
            [
                InputEvent::MouseMove { dx: 3, dy: 4 },
                InputEvent::MouseButton {
                    button: MouseButton::Left,
                    pressed: true
                }
            ]
        ));
    }

    #[test]
    fn relative_mouse_right_and_middle_buttons_remain_independent() {
        let mut pointer = Pointer::default();
        pointer.push(InputEventKind::Key(Key::BTN_RIGHT), 1);
        pointer.push(InputEventKind::Key(Key::BTN_MIDDLE), 1);
        assert!(matches!(
            drain(&mut pointer).as_slice(),
            [
                InputEvent::MouseButton {
                    button: MouseButton::Right,
                    pressed: true
                },
                InputEvent::MouseButton {
                    button: MouseButton::Middle,
                    pressed: true
                }
            ]
        ));
    }

    #[test]
    fn high_resolution_mouse_wheel_is_not_double_counted() {
        let mut pointer = Pointer {
            high_res_vertical: true,
            ..Pointer::default()
        };
        pointer.push(InputEventKind::RelAxis(RelativeAxisType::REL_WHEEL), 1);
        pointer.push(
            InputEventKind::RelAxis(RelativeAxisType::REL_WHEEL_HI_RES),
            30,
        );
        pointer.push(
            InputEventKind::Synchronization(evdev::Synchronization::SYN_REPORT),
            0,
        );
        let events = drain(&mut pointer);
        assert_eq!(events.len(), 1);
        assert!(matches!(
            events[0],
            InputEvent::MouseScroll { dx: 0.0, dy }
                if (dy - 0.25).abs() < f32::EPSILON
        ));
    }

    #[test]
    fn ownership_reset_discards_already_queued_pointer_events() {
        let mut pointer = Pointer::default();
        pointer.push(InputEventKind::RelAxis(RelativeAxisType::REL_X), 5);
        pointer.push(
            InputEventKind::Synchronization(evdev::Synchronization::SYN_REPORT),
            0,
        );
        assert_eq!(pointer.out.len(), 1);
        pointer.reset();
        assert!(pointer.out.is_empty());
        assert_eq!(pointer.pending_dx, 0);
        assert_eq!(pointer.high_res_vertical, false);
    }

    #[test]
    fn Microsoft_is_not_misclassified_as_a_microphone() {
        assert!(!is_ignored_device("Microsoft Wired Keyboard 600"));
        assert!(is_ignored_device("USB Mic"));
        assert!(is_ignored_device("Blue Microphone"));
    }
}
