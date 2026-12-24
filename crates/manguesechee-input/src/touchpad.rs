//! libinput-backed touchpad processing.
//!
//! A single udev context owns touchpad interpretation, hardware quirks and
//! hotplug. It runs on one dedicated OS thread. Duplicated descriptors from
//! libinput's own open callback let Manguesechee toggle EVIOCGRAB dynamically
//! without replacing libinput's event reader.

use anyhow::{anyhow, Context};
use input::event::device::DeviceEvent;
use input::event::pointer::{
    Axis, ButtonState, PointerEvent, PointerEventTrait, PointerScrollEvent,
};
use input::event::{Event, EventTrait};
use input::{
    ClickMethod, DeviceCapability, DragLockState, Libinput, LibinputInterface, ScrollMethod,
    TapButtonMap,
};
use manguesechee_core::config::{
    TouchpadClickMethod, TouchpadConfig, TouchpadScrollMethod, TouchpadTapButtonMap,
    TouchpadTapDragLock,
};
use manguesechee_core::events::{InputEvent, MouseButton};
use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use tracing::{debug, info, warn};

const EVIOCGRAB: libc::c_ulong = 0x4004_4590;
const TOUCHPAD_SCROLL_UNITS_PER_CLICK: f64 = 16.0;

struct TouchpadHandle {
    fd: OwnedFd,
    sysname: String,
    touchpad: bool,
}

#[derive(Default)]
struct DeviceHandles {
    /// Duplicates are keyed by the original descriptor passed to libinput.
    by_fd: HashMap<RawFd, TouchpadHandle>,
    touchpads: HashSet<String>,
    grabbed: bool,
    open_error: Option<String>,
}

#[derive(Clone)]
struct TouchpadInterface {
    handles: Arc<Mutex<DeviceHandles>>,
}

impl LibinputInterface for TouchpadInterface {
    fn open_restricted(&mut self, path: &Path, flags: i32) -> Result<OwnedFd, i32> {
        let file = OpenOptions::new()
            .custom_flags(flags)
            .read(
                (flags & libc::O_ACCMODE == libc::O_RDONLY)
                    || (flags & libc::O_ACCMODE == libc::O_RDWR),
            )
            .write(
                (flags & libc::O_ACCMODE == libc::O_WRONLY)
                    || (flags & libc::O_ACCMODE == libc::O_RDWR),
            )
            .open(path)
            .map_err(|error| error.raw_os_error().unwrap_or(libc::EIO))?;

        // Only event nodes participate in the touchpad grab lifecycle. Their
        // duplicates are temporary until DeviceAdded confirms libinput's
        // capabilities; ordinary pointer/keyboard duplicates are then closed.
        let is_event_node = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("event"));

        if is_event_node {
            let original_fd = file.as_raw_fd();
            let duplicate = unsafe { libc::fcntl(original_fd, libc::F_DUPFD_CLOEXEC, 0) };
            if duplicate < 0 {
                return Err(std::io::Error::last_os_error()
                    .raw_os_error()
                    .unwrap_or(libc::EIO));
            }

            let fd = unsafe { OwnedFd::from_raw_fd(duplicate) };
            let sysname = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();

            self.handles.lock().unwrap().by_fd.insert(
                original_fd,
                TouchpadHandle {
                    fd,
                    sysname,
                    touchpad: false,
                },
            );
        }

        Ok(file.into())
    }

    fn close_restricted(&mut self, fd: OwnedFd) {
        let original_fd = fd.as_raw_fd();
        let mut handles = self.handles.lock().unwrap();

        if let Some(handle) = handles.by_fd.remove(&original_fd) {
            // Device removal can race an ownership transition. Attempt an
            // explicit ungrab, then let closing both descriptors provide the
            // kernel-level backstop if the device has already disappeared.
            if handle.touchpad && handles.grabbed {
                if let Err(error) = set_fd_grab(handle.fd.as_raw_fd(), false) {
                    debug!(
                        touchpad = %handle.sysname,
                        %error,
                        "touchpad disappeared while releasing its grab"
                    );
                }
            }

            if handle.touchpad
                && !handles
                    .by_fd
                    .values()
                    .any(|other| other.touchpad && other.sysname == handle.sysname)
            {
                handles.touchpads.remove(&handle.sysname);
            }
        }

        drop(handles);
        drop(fd);
    }
}

fn set_fd_grab(fd: RawFd, grab: bool) -> std::io::Result<()> {
    let value = if grab { 1 } else { 0 };
    if unsafe { libc::ioctl(fd, EVIOCGRAB, value) } < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[derive(Default)]
struct MotionRemainder {
    x: f64,
    y: f64,
}

/// A translated libinput event with its original monotonic timestamp.
#[derive(Debug)]
pub struct TimedInputEvent {
    pub event: InputEvent,
    pub time_usec: u64,
}

fn take_motion(value: f64, remainder: &mut f64) -> i32 {
    if !value.is_finite() {
        return 0;
    }
    let accumulated = value + *remainder;
    if !accumulated.is_finite() {
        *remainder = 0.0;
        return 0;
    }
    // Truncate toward zero while retaining fractional motion for later events.
    let whole = accumulated.trunc();
    *remainder = accumulated - whole;
    whole.clamp(i32::MIN as f64, i32::MAX as f64) as i32
}

fn button_from_code(code: u32, pressed: bool) -> Option<InputEvent> {
    let button = match code {
        0x110 => MouseButton::Left,
        0x111 => MouseButton::Right,
        0x112 => MouseButton::Middle,
        0x113 => MouseButton::Other(4),
        0x114 => MouseButton::Other(5),
        _ => return None,
    };
    Some(InputEvent::MouseButton { button, pressed })
}

/// libinput finger/continuous scroll values are relative motion units, with
/// positive vertical motion down. Keep the former integration's 16:1
/// motion-to-wheel ratio and use Manguesechee's existing wheel sign convention.
fn scroll_from_units(horizontal: f64, vertical: f64) -> Option<InputEvent> {
    if !horizontal.is_finite() || !vertical.is_finite() {
        return None;
    }
    let dx = (horizontal / TOUCHPAD_SCROLL_UNITS_PER_CLICK) as f32;
    let dy = (-vertical / TOUCHPAD_SCROLL_UNITS_PER_CLICK) as f32;
    if dx == 0.0 && dy == 0.0 {
        None
    } else {
        Some(InputEvent::MouseScroll { dx, dy })
    }
}

/// Wheel values are already normalized to 120 units per logical wheel click.
fn scroll_from_v120(horizontal: f64, vertical: f64) -> Option<InputEvent> {
    if !horizontal.is_finite() || !vertical.is_finite() {
        return None;
    }
    let dx = (horizontal / 120.0) as f32;
    let dy = (-vertical / 120.0) as f32;
    if dx == 0.0 && dy == 0.0 {
        None
    } else {
        Some(InputEvent::MouseScroll { dx, dy })
    }
}

fn translate_pointer_event(
    event: PointerEvent,
    motion: &mut MotionRemainder,
) -> Option<TimedInputEvent> {
    let time_usec = event.time_usec();
    let translated = match event {
        PointerEvent::Motion(event) => {
            // Forward libinput's accelerated deltas, matching the original
            // smooth path and avoiding raw device-coordinate scaling.
            let dx = take_motion(event.dx(), &mut motion.x);
            let dy = take_motion(event.dy(), &mut motion.y);
            if dx == 0 && dy == 0 {
                None
            } else {
                Some(InputEvent::MouseMove { dx, dy })
            }
        }
        PointerEvent::Button(event) => {
            button_from_code(event.button(), event.button_state() == ButtonState::Pressed)
        }
        PointerEvent::ScrollWheel(event) => {
            let horizontal = if event.has_axis(Axis::Horizontal) {
                event.scroll_value_v120(Axis::Horizontal)
            } else {
                0.0
            };
            let vertical = if event.has_axis(Axis::Vertical) {
                event.scroll_value_v120(Axis::Vertical)
            } else {
                0.0
            };
            scroll_from_v120(horizontal, vertical)
        }
        PointerEvent::ScrollFinger(event) => {
            let horizontal = if event.has_axis(Axis::Horizontal) {
                event.scroll_value(Axis::Horizontal)
            } else {
                0.0
            };
            let vertical = if event.has_axis(Axis::Vertical) {
                event.scroll_value(Axis::Vertical)
            } else {
                0.0
            };
            scroll_from_units(horizontal, vertical)
        }
        PointerEvent::ScrollContinuous(event) => {
            let horizontal = if event.has_axis(Axis::Horizontal) {
                event.scroll_value(Axis::Horizontal)
            } else {
                0.0
            };
            let vertical = if event.has_axis(Axis::Vertical) {
                event.scroll_value(Axis::Vertical)
            } else {
                0.0
            };
            scroll_from_units(horizontal, vertical)
        }
        _ => None,
    };
    translated.map(|event| TimedInputEvent { event, time_usec })
}

fn log_config_result<E: std::fmt::Debug>(device: &str, setting: &str, result: Result<(), E>) {
    if let Err(error) = result {
        warn!(
            touchpad = %device,
            setting,
            ?error,
            "libinput rejected or does not support this touchpad setting"
        );
    }
}

fn apply_settings(device: &mut input::Device, settings: &TouchpadConfig) {
    let name = device.name().to_string();

    if let Some(map) = settings.tap_button_map {
        let map = match map {
            TouchpadTapButtonMap::LeftRightMiddle => TapButtonMap::LeftRightMiddle,
            TouchpadTapButtonMap::LeftMiddleRight => TapButtonMap::LeftMiddleRight,
        };
        log_config_result(
            &name,
            "tap_button_map",
            device.config_tap_set_button_map(map),
        );
    }
    if let Some(enabled) = settings.tap_drag {
        log_config_result(
            &name,
            "tap_drag",
            device.config_tap_set_drag_enabled(enabled),
        );
    }
    if let Some(lock) = settings.tap_drag_lock {
        let lock = match lock {
            TouchpadTapDragLock::Disabled => DragLockState::Disabled,
            TouchpadTapDragLock::Timeout => DragLockState::EnabledTimeout,
        };
        log_config_result(
            &name,
            "tap_drag_lock",
            device.config_tap_set_drag_lock_enabled(lock),
        );
    }
    if let Some(enabled) = settings.tap_to_click {
        log_config_result(
            &name,
            "tap_to_click",
            device.config_tap_set_enabled(enabled),
        );
    }

    if let Some(method) = settings.click_method {
        let method = match method {
            TouchpadClickMethod::ButtonAreas => ClickMethod::ButtonAreas,
            TouchpadClickMethod::Clickfinger => ClickMethod::Clickfinger,
        };
        log_config_result(
            &name,
            "click_method",
            device.config_click_set_method(method),
        );
    }

    // libinput requires a button to be selected before enabling button scroll.
    if let Some(button) = settings.scroll_button {
        log_config_result(
            &name,
            "scroll_button",
            device.config_scroll_set_button(button),
        );
    }
    if let Some(method) = settings.scroll_method {
        let method = match method {
            TouchpadScrollMethod::None => ScrollMethod::NoScroll,
            TouchpadScrollMethod::TwoFinger => ScrollMethod::TwoFinger,
            TouchpadScrollMethod::Edge => ScrollMethod::Edge,
            TouchpadScrollMethod::OnButtonDown => ScrollMethod::OnButtonDown,
        };
        log_config_result(
            &name,
            "scroll_method",
            device.config_scroll_set_method(method),
        );
    }
    if let Some(enabled) = settings.natural_scroll {
        log_config_result(
            &name,
            "natural_scroll",
            device.config_scroll_set_natural_scroll_enabled(enabled),
        );
    }

    if let Some(enabled) = settings.disable_while_typing {
        log_config_result(
            &name,
            "disable_while_typing",
            device.config_dwt_set_enabled(enabled),
        );
    }
    if let Some(enabled) = settings.middle_button_emulation {
        log_config_result(
            &name,
            "middle_button_emulation",
            device.config_middle_emulation_set_enabled(enabled),
        );
    }
    if let Some(enabled) = settings.left_handed {
        log_config_result(&name, "left_handed", device.config_left_handed_set(enabled));
    }
}

/// libinput exposes touchpads as pointer devices and identifies them
/// through udev's ID_INPUT_TOUCHPAD property. DeviceCapability::Touch is
/// reserved for touchscreen devices.
fn is_touchpad_device(pointer: bool, id_input_touchpad: Option<&str>) -> bool {
    pointer && id_input_touchpad == Some("1")
}

/// Returns true when this libinput device was newly detected as a touchpad.
/// A newly added touchpad is grabbed immediately when forwarding is active.
fn device_added(
    handles: &Arc<Mutex<DeviceHandles>>,
    device: &mut input::Device,
    settings: &TouchpadConfig,
) -> anyhow::Result<bool> {
    let sysname = device.sysname().to_owned();
    let pointer = device.has_capability(DeviceCapability::Pointer);
    let id_input_touchpad = unsafe {
        device.udev_device().and_then(|udev| {
            udev.property_value("ID_INPUT_TOUCHPAD")
                .map(|value| value.to_string_lossy().into_owned())
        })
    };
    let touchpad = is_touchpad_device(pointer, id_input_touchpad.as_deref());
    debug!(
        device = %device.name(),
        node = %sysname,
        pointer,
        id_input_touchpad = ?id_input_touchpad,
        touchpad,
        "libinput device classified"
    );

    if !touchpad {
        // The libinput context also opens mice/keyboards for seat features
        // such as disable-while-typing. Do not retain their duplicate fds.
        handles
            .lock()
            .unwrap()
            .by_fd
            .retain(|_, handle| handle.sysname != sysname);
        return Ok(false);
    }

    apply_settings(device, settings);

    let mut state = handles.lock().unwrap();
    let mut descriptors = Vec::new();
    for handle in state.by_fd.values_mut() {
        if handle.sysname == sysname {
            handle.touchpad = true;
            descriptors.push(handle.fd.as_raw_fd());
        }
    }

    if descriptors.is_empty() {
        state.open_error = Some(format!(
            "libinput detected touchpad {sysname}, but its event descriptor was not tracked for dynamic EVIOCGRAB"
        ));
        return Ok(true);
    }

    state.touchpads.insert(sysname.clone());
    if state.grabbed {
        let mut grabbed = Vec::new();
        for fd in descriptors {
            if let Err(error) = set_fd_grab(fd, true) {
                for grabbed_fd in grabbed.into_iter().rev() {
                    let _ = set_fd_grab(grabbed_fd, false);
                }
                state.open_error = Some(format!(
                    "could not grab hotplugged touchpad {sysname}: {error}"
                ));
                return Ok(true);
            }
            grabbed.push(fd);
        }
    }

    info!(
        device = %device.name(),
        node = %sysname,
        "libinput touchpad detected"
    );
    Ok(true)
}

fn device_removed(handles: &Arc<Mutex<DeviceHandles>>, device: &input::Device) {
    let sysname = device.sysname();
    handles.lock().unwrap().touchpads.remove(sysname);
    debug!(node = %sysname, "libinput touchpad removed");
}

// Keep passive touchpad motion available to the local edge router without
// duplicating local button or scroll events. A grabbed touchpad forwards all
// translated pointer events to the remote machine.
fn should_emit_touchpad_event(forward: bool, event: &InputEvent) -> bool {
    forward || matches!(event, InputEvent::MouseMove { .. })
}

fn process_events(
    input: &mut Libinput,
    handles: &Arc<Mutex<DeviceHandles>>,
    settings: &TouchpadConfig,
    motion: &mut MotionRemainder,
    forward: bool,
) -> anyhow::Result<Vec<TimedInputEvent>> {
    let mut translated = Vec::new();
    let mut just_added = HashSet::new();

    for event in input {
        match event {
            Event::Device(DeviceEvent::Added(added)) => {
                let mut device = added.device();
                if device_added(handles, &mut device, settings)? {
                    just_added.insert(device.sysname().to_owned());
                }
            }
            Event::Device(DeviceEvent::Removed(removed)) => {
                let device = removed.device();
                device_removed(handles, &device);
            }
            Event::Pointer(pointer) => {
                let device = pointer.device();
                let sysname = device.sysname().to_owned();

                // Do not process pointer events from the same dispatch batch
                // that introduced a hotplugged device. It was not grabbed
                // before that dispatch began and could have reached the local
                // compositor.
                if just_added.contains(&sysname) {
                    continue;
                }

                let managed = handles.lock().unwrap().touchpads.contains(&sysname);
                if managed {
                    if let Some(event) = translate_pointer_event(pointer, motion) {
                        // While the compositor owns the touchpad, observe only
                        // motion for local edge detection. Buttons and scrolling
                        // stay local. Once grabbed, forward every pointer event.
                        if should_emit_touchpad_event(forward, &event.event) {
                            translated.push(event);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    if let Some(error) = handles.lock().unwrap().open_error.take() {
        return Err(anyhow!(error));
    }
    Ok(translated)
}

pub struct TouchpadCapture {
    input: Libinput,
    handles: Arc<Mutex<DeviceHandles>>,
    settings: TouchpadConfig,
    motion: MotionRemainder,
}

impl TouchpadCapture {
    pub fn new(settings: TouchpadConfig) -> anyhow::Result<Self> {
        let handles = Arc::new(Mutex::new(DeviceHandles::default()));
        let interface = TouchpadInterface {
            handles: handles.clone(),
        };
        let mut input = Libinput::new_with_udev(interface);
        let seat = std::env::var("XDG_SEAT").unwrap_or_else(|_| "seat0".to_string());
        input
            .udev_assign_seat(&seat)
            .map_err(|_| anyhow!("libinput could not assign desktop input seat {seat}"))?;

        info!(seat, "libinput udev touchpad context initialized");
        Ok(Self {
            input,
            handles,
            settings,
            motion: MotionRemainder::default(),
        })
    }

    pub fn as_raw_fd(&self) -> RawFd {
        self.input.as_raw_fd()
    }

    pub fn is_grabbed(&self) -> bool {
        self.handles.lock().unwrap().grabbed
    }

    /// Toggle EVIOCGRAB on libinput's own evdev clients. The event fd is not
    /// replaced, so libinput continues to process the captured touchpad.
    pub fn set_grab(&mut self, grab: bool) -> anyhow::Result<()> {
        let mut state = self.handles.lock().unwrap();
        if state.grabbed == grab {
            return Ok(());
        }

        let descriptors: Vec<RawFd> = state
            .by_fd
            .values()
            .filter(|handle| handle.touchpad)
            .map(|handle| handle.fd.as_raw_fd())
            .collect();

        let mut changed = Vec::new();
        for fd in descriptors {
            if let Err(error) = set_fd_grab(fd, grab) {
                // Keep all touchpads on the previous ownership state when one
                // ioctl fails. The caller drops the context if release fails.
                for changed_fd in changed.into_iter().rev() {
                    let _ = set_fd_grab(changed_fd, !grab);
                }
                return Err(error).context(if grab {
                    "EVIOCGRAB touchpads"
                } else {
                    "EVIOCGRAB release touchpads"
                });
            }
            changed.push(fd);
        }

        state.grabbed = grab;
        drop(state);

        self.motion = MotionRemainder::default();
        // Drain events queued before the transition and process hotplug while
        // forwarding is disabled. DeviceAdded will grab a new touchpad now.
        self.discard_pending()
    }

    fn discard_pending(&mut self) -> anyhow::Result<()> {
        self.input
            .dispatch()
            .context("dispatch libinput during ownership change")?;
        let _ = process_events(
            &mut self.input,
            &self.handles,
            &self.settings,
            &mut self.motion,
            false,
        )?;
        Ok(())
    }

    /// Process one libinput dispatch. Call once before reporting the initial
    /// grab readiness so existing seat devices have had their DeviceAdded
    /// events and tracked descriptors are ready.
    pub fn dispatch(&mut self) -> anyhow::Result<Vec<TimedInputEvent>> {
        self.input.dispatch().context("dispatch libinput")?;
        let forward = self.is_grabbed();
        process_events(
            &mut self.input,
            &self.handles,
            &self.settings,
            &mut self.motion,
            forward,
        )
    }
}

impl Drop for TouchpadCapture {
    fn drop(&mut self) {
        let _ = self.set_grab(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn touchpad_detection_uses_udev_type_for_pointer_devices() {
        assert!(is_touchpad_device(true, Some("1")));
        assert!(!is_touchpad_device(true, Some("0")));
        assert!(!is_touchpad_device(true, None));
        assert!(!is_touchpad_device(false, Some("1")));
    }

    #[test]
    fn ungrabbed_touchpad_reports_motion_only_for_local_edge_detection() {
        let motion = InputEvent::MouseMove { dx: 1, dy: -1 };
        let button = InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        };
        let scroll = InputEvent::MouseScroll { dx: 0.0, dy: 1.0 };

        assert!(should_emit_touchpad_event(false, &motion));
        assert!(!should_emit_touchpad_event(false, &button));
        assert!(!should_emit_touchpad_event(false, &scroll));

        assert!(should_emit_touchpad_event(true, &motion));
        assert!(should_emit_touchpad_event(true, &button));
        assert!(should_emit_touchpad_event(true, &scroll));
    }

    #[test]
    fn fractional_pointer_motion_is_truncated_and_accumulated_without_loss() {
        let mut remainder = MotionRemainder::default();
        assert_eq!(take_motion(0.4, &mut remainder.x), 0);
        assert_eq!(take_motion(0.4, &mut remainder.x), 0);
        assert_eq!(take_motion(0.4, &mut remainder.x), 1);
        assert!((remainder.x - 0.2).abs() < 0.000001);

        assert_eq!(take_motion(-0.4, &mut remainder.y), 0);
        assert_eq!(take_motion(-0.4, &mut remainder.y), 0);
        assert_eq!(take_motion(-0.4, &mut remainder.y), -1);
        assert!((remainder.y + 0.2).abs() < 0.000001);
    }

    #[test]
    fn libinput_buttons_keep_left_right_middle_mapping() {
        assert!(matches!(
            button_from_code(0x110, true),
            Some(InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true
            })
        ));
        assert!(matches!(
            button_from_code(0x111, false),
            Some(InputEvent::MouseButton {
                button: MouseButton::Right,
                pressed: false
            })
        ));
        assert!(matches!(
            button_from_code(0x112, true),
            Some(InputEvent::MouseButton {
                button: MouseButton::Middle,
                pressed: true
            })
        ));
        assert!(button_from_code(0x120, true).is_none());
    }

    #[test]
    fn finger_scroll_preserves_fractional_units_and_direction() {
        assert!(matches!(
            scroll_from_units(8.0, 16.0),
            Some(InputEvent::MouseScroll { dx, dy })
                if (dx - 0.5).abs() < f32::EPSILON
                    && (dy + 1.0).abs() < f32::EPSILON
        ));
    }

    #[test]
    fn wheel_v120_scroll_preserves_fractional_clicks_and_direction() {
        assert!(matches!(
            scroll_from_v120(30.0, 60.0),
            Some(InputEvent::MouseScroll { dx, dy })
                if (dx - 0.25).abs() < f32::EPSILON
                    && (dy + 0.5).abs() < f32::EPSILON
        ));
    }

    #[test]
    fn non_finite_scroll_values_are_discarded() {
        assert!(scroll_from_units(f64::NAN, 0.0).is_none());
        assert!(scroll_from_v120(0.0, f64::INFINITY).is_none());
    }
}
