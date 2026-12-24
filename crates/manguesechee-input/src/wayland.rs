//! Wayland-specific backend helpers.
//!
//! COSMIC runs a Wayland-native compositor. For the agent running on COSMIC:
//!
//! ── Input capture ────────────────────────────────────────────────────────────
//! evdev + EVIOCGRAB works on COSMIC just as on X11 — device nodes are
//! kernel-level and the compositor does not intercept them.
//! No special Wayland protocol is needed for the capture path.
//!
//! ── Input injection ──────────────────────────────────────────────────────────
//! uinput is also kernel-level and works on COSMIC unchanged.
//!
//! ── Pointer lock (Phase 4.1 alternative) ─────────────────────────────────────
//! On pure Wayland, `zwp_pointer_constraints_v1` can lock the pointer to a
//! surface. This is compositor-side and complementary to EVIOCGRAB.
//! We skip this for now because EVIOCGRAB alone is sufficient for the agent
//! (we read raw events before the compositor, so the compositor's cursor
//! simply stops receiving relative deltas while grabbed).
//!
//! ── Screen dimensions ────────────────────────────────────────────────────────
//! `try_detect_screen_size()` prefers session-aware logical output geometry
//! from KScreen, wlr-randr, or xrandr. DRM connector modes are only a final
//! fallback because they may not represent scaling or the full desktop layout.
//!
//! ── Clipboard ────────────────────────────────────────────────────────────────
//! arboard uses smithay-clipboard on Wayland, which calls `wl-copy`/`wl-paste`
//! from the `wl-clipboard` package. Ensure `wl-clipboard` is installed:
//!   sudo apt install wl-clipboard   # Debian/Ubuntu
//!   sudo dnf install wl-clipboard   # Fedora / COSMIC
//!   sudo pacman -S wl-clipboard     # Arch

use tracing::{info, warn};

/// Detect the logical desktop bounds using available session-aware tools,
/// with a physical DRM mode as a last-resort fallback.
/// Returns `Some((width, height))` on success, or `None` if detection fails.
pub fn try_detect_screen_size() -> Option<(u32, u32)> {
    // KDE reports the logical geometry of every enabled output.
    let kscreen = std::process::Command::new("kscreen-doctor")
        .arg("-o")
        .output()
        .ok()
        .filter(|output| output.status.success());
    if let Some(output) = &kscreen {
        let text = String::from_utf8_lossy(&output.stdout);
        if let Some((w, h)) = parse_kscreen_geometry(&text) {
            info!("detected logical desktop size from kscreen-doctor: {w}×{h}");
            return Some((w, h));
        }
    }

    // wlroots reports enabled output positions, transforms and fractional scale.
    if let Ok(output) = std::process::Command::new("wlr-randr").output() {
        if output.status.success() {
            let text = String::from_utf8_lossy(&output.stdout);
            if let Some((w, h)) = parse_wlr_randr_geometry(&text) {
                info!("detected logical desktop size from wlr-randr: {w}×{h}");
                return Some((w, h));
            }
        }
    }

    // xrandr under Wayland may describe only the Xwayland compatibility screen.
    let wayland_session = std::env::var_os("WAYLAND_DISPLAY").is_some()
        || std::env::var("XDG_SESSION_TYPE").is_ok_and(|kind| kind == "wayland");
    if !wayland_session {
        if let Ok(output) = std::process::Command::new("xrandr").output() {
            if output.status.success() {
                let text = String::from_utf8_lossy(&output.stdout);
                if let Some((w, h)) = parse_xrandr_geometry(&text) {
                    info!("detected X11 logical desktop size from xrandr: {w}×{h}");
                    return Some((w, h));
                }
            }
        }
    }

    // Older KScreen versions may expose active modes but no logical Geometry.
    if let Some(output) = &kscreen {
        let text = String::from_utf8_lossy(&output.stdout);
        if let Some((w, h)) = parse_kscreen_doctor_output(&text) {
            if w > 0 && h > 0 {
                warn!("using KScreen active mode {w}×{h}; logical geometry was unavailable");
                return Some((w, h));
            }
        }
    }

    // DRM modes describe physical connector modes, not necessarily the
    // selected logical desktop dimensions or the complete multi-monitor layout.
    if let Ok(drm) = std::fs::read_dir("/sys/class/drm") {
        for entry in drm.filter_map(|e| e.ok()) {
            let p = entry.path();
            if !p.is_dir() {
                continue;
            }
            let status_path = p.join("status");
            if !status_path.exists() {
                continue;
            }
            if !std::fs::read_to_string(&status_path)
                .is_ok_and(|status| status.trim() == "connected")
            {
                continue;
            }
            if let Ok(content) = std::fs::read_to_string(p.join("modes")) {
                for line in content.lines() {
                    if let Some((w, h)) = parse_mode(line) {
                        if w > 0 && h > 0 {
                            warn!(
                                "falling back to physical DRM mode for {:?}: {}×{};                                  scaled or additional outputs may not be represented",
                                p.file_name().unwrap_or_default(),
                                w,
                                h
                            );
                            return Some((w, h));
                        }
                    }
                }
            }
        }
    }

    None
}

/// Detect screen resolution with fallback to 1920x1080 if detection fails.
pub fn detect_screen_size() -> (u32, u32) {
    match try_detect_screen_size() {
        Some(dims) => dims,
        None => {
            warn!("could not detect screen size from display subsystem — using 1920×1080 default");
            (1920, 1080)
        }
    }
}

fn parse_kscreen_doctor_output(s: &str) -> Option<(u32, u32)> {
    for line in s.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("Modes:") {
            let modes_part = &trimmed["Modes:".len()..];
            // Prefer current mode marked with '*'
            for token in modes_part.split_whitespace() {
                if token.contains('*') {
                    if let Some(dims) = parse_kscreen_token(token) {
                        return Some(dims);
                    }
                }
            }
            // Fallback: take first valid mode token
            for token in modes_part.split_whitespace() {
                if let Some(dims) = parse_kscreen_token(token) {
                    return Some(dims);
                }
            }
        }
    }
    None
}

/// Return the size of the smallest desktop-space rectangle containing all
/// enabled output rectangles. Coordinates may be negative.
fn bounding_size(rectangles: impl IntoIterator<Item = (i64, i64, u32, u32)>) -> Option<(u32, u32)> {
    let mut bounds: Option<(i64, i64, i64, i64)> = None;
    for (x, y, width, height) in rectangles {
        if width == 0 || height == 0 {
            continue;
        }
        let right = x.checked_add(i64::from(width))?;
        let bottom = y.checked_add(i64::from(height))?;
        bounds = Some(match bounds {
            Some((left, top, old_right, old_bottom)) => (
                left.min(x),
                top.min(y),
                old_right.max(right),
                old_bottom.max(bottom),
            ),
            None => (x, y, right, bottom),
        });
    }
    let (left, top, right, bottom) = bounds?;
    let width = u32::try_from(right.checked_sub(left)?).ok()?;
    let height = u32::try_from(bottom.checked_sub(top)?).ok()?;
    (width > 0 && height > 0).then_some((width, height))
}

/// KScreen Geometry lines are already in logical desktop coordinates.
fn parse_kscreen_geometry(s: &str) -> Option<(u32, u32)> {
    let mut plain = String::with_capacity(s.len());
    let mut escape = false;
    for c in s.chars() {
        match c {
            '\x1b' => escape = true,
            'm' if escape => escape = false,
            _ if escape => {}
            _ => plain.push(c),
        }
    }
    let rectangles = plain.lines().filter_map(|line| {
        let (at, size) = line
            .trim()
            .strip_prefix("Geometry:")?
            .trim()
            .split_once(' ')?;
        let (x, y) = at.split_once(',')?;
        let x = x.parse::<i64>().ok()?;
        let y = y.parse::<i64>().ok()?;
        let (width, height) = parse_mode(size)?;
        Some((x, y, width, height))
    });
    bounding_size(rectangles)
}

/// Parse one signed coordinate from an xrandr WIDTHxHEIGHT±X±Y token.
fn parse_signed_coordinate(input: &str) -> Option<(i64, &str)> {
    let (negative, digits) = match input.as_bytes().first()? {
        b'+' => (false, &input[1..]),
        b'-' => (true, &input[1..]),
        _ => return None,
    };
    let count = digits.bytes().take_while(u8::is_ascii_digit).count();
    if count == 0 {
        return None;
    }
    let magnitude = digits[..count].parse::<i64>().ok()?;
    let value = if negative { -magnitude } else { magnitude };
    Some((value, &digits[count..]))
}

fn parse_positioned_mode(token: &str) -> Option<(i64, i64, u32, u32)> {
    let offset_at = token
        .char_indices()
        .find(|(index, character)| *index > 0 && matches!(*character, '+' | '-'))?
        .0;
    let (mode, offsets) = token.split_at(offset_at);
    let (width, height) = parse_mode(mode)?;
    let (x, offsets) = parse_signed_coordinate(offsets)?;
    let (y, remaining) = parse_signed_coordinate(offsets)?;
    remaining.is_empty().then_some((x, y, width, height))
}

/// Current enabled X11 outputs, including negative offsets and secondary monitors.
fn parse_xrandr_geometry(s: &str) -> Option<(u32, u32)> {
    let rectangles = s
        .lines()
        .filter(|line| line.contains(" connected"))
        .filter_map(|line| line.split_whitespace().find_map(parse_positioned_mode));
    bounding_size(rectangles)
}

/// Parse wlr-randr's output state, including scale, transform and layout position.
fn parse_wlr_randr_geometry(s: &str) -> Option<(u32, u32)> {
    #[derive(Default)]
    struct Output {
        enabled: bool,
        mode: Option<(u32, u32)>,
        position: Option<(i64, i64)>,
        transform: String,
        scale: Option<f64>,
    }

    fn rectangle(output: Output) -> Option<(i64, i64, u32, u32)> {
        if !output.enabled {
            return None;
        }
        let (mut width, mut height) = output.mode?;
        let (x, y) = output.position?;
        let scale = output.scale.unwrap_or(1.0);
        if !scale.is_finite() || scale <= 0.0 {
            return None;
        }
        if matches!(
            output.transform.as_str(),
            "90" | "270" | "flipped-90" | "flipped-270"
        ) {
            std::mem::swap(&mut width, &mut height);
        }
        let logical_width = (f64::from(width) / scale).ceil();
        let logical_height = (f64::from(height) / scale).ceil();
        if !logical_width.is_finite()
            || !logical_height.is_finite()
            || logical_width <= 0.0
            || logical_height <= 0.0
            || logical_width > f64::from(u32::MAX)
            || logical_height > f64::from(u32::MAX)
        {
            return None;
        }
        Some((x, y, logical_width as u32, logical_height as u32))
    }

    let mut current: Option<Output> = None;
    let mut rectangles = Vec::new();
    for line in s.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if line
            .chars()
            .next()
            .is_some_and(|character| !character.is_whitespace())
        {
            if let Some(output) = current.take().and_then(rectangle) {
                rectangles.push(output);
            }
            current = Some(Output::default());
            continue;
        }

        let Some(output) = current.as_mut() else {
            continue;
        };
        if let Some(value) = trimmed.strip_prefix("Enabled:") {
            output.enabled = value.trim() == "yes";
        } else if let Some(value) = trimmed.strip_prefix("Position:") {
            if let Some((x, y)) = value.trim().split_once(',') {
                if let (Ok(x), Ok(y)) = (x.trim().parse(), y.trim().parse()) {
                    output.position = Some((x, y));
                }
            }
        } else if let Some(value) = trimmed.strip_prefix("Transform:") {
            output.transform = value.trim().to_owned();
        } else if let Some(value) = trimmed.strip_prefix("Scale:") {
            output.scale = value.trim().parse().ok();
        } else if trimmed.ends_with("(current)") || trimmed.ends_with("(preferred, current)") {
            output.mode = trimmed.split_whitespace().next().and_then(parse_mode);
        }
    }
    if let Some(output) = current.and_then(rectangle) {
        rectangles.push(output);
    }
    bounding_size(rectangles)
}

fn parse_kscreen_token(token: &str) -> Option<(u32, u32)> {
    // Format: "1:3072x1920@60.14*!" or "*1:3072x1920"
    let clean = token.trim_matches(|c: char| {
        !c.is_alphanumeric() && c != ':' && c != '@' && c != 'x' && c != '.'
    });
    let mode_str = clean.split(':').nth(1).unwrap_or(clean);
    let resolution = mode_str.split('@').next().unwrap_or(mode_str);
    parse_mode(resolution)
}

fn parse_mode(s: &str) -> Option<(u32, u32)> {
    // Format: "WIDTHxHEIGHT" e.g. "1920x1080" or "2560x1440i"
    let s = s.trim().trim_end_matches('i'); // strip interlaced suffix
    let mut parts = s.split('x');
    let w = parts.next()?.parse::<u32>().ok()?;
    let h = parts.next()?.parse::<u32>().ok()?;
    Some((w, h))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_mode() {
        assert_eq!(parse_mode("1920x1080"), Some((1920, 1080)));
        assert_eq!(parse_mode("2560x1440"), Some((2560, 1440)));
        assert_eq!(parse_mode("1024x768i"), Some((1024, 768)));
        assert_eq!(parse_mode("invalid"), None);
    }

    #[test]
    fn test_parse_kscreen_doctor() {
        let sample = "Output: 1 eDP-1\n\tenabled\n\tModes:  1:3072x1920@60.14*!  2:3072x1920@40.09  3:1600x1200@59.87\n\tGeometry: 0,0 1536x960";
        assert_eq!(parse_kscreen_doctor_output(sample), Some((3072, 1920)));
    }

    #[test]
    fn kscreen_geometry_uses_logical_bounds_with_negative_offsets() {
        let one = "\tModes: 1:3072x1920@60*!\n\x1b[01;33m\tGeometry: \x1b[0;0m0,0 1536x960\n";
        assert_eq!(parse_kscreen_geometry(one), Some((1536, 960)));

        let two = "Geometry: -1920,0 1920x1080\nGeometry: 0,0 2560x1440";
        assert_eq!(parse_kscreen_geometry(two), Some((4480, 1440)));
        assert_eq!(parse_kscreen_geometry("Modes: 1:800x600"), None);
    }

    #[test]
    fn xrandr_geometry_combines_connected_outputs_and_negative_offsets() {
        let sample = "Screen 0: minimum 320 x 200, current 4480 x 1440, maximum 16384 x 16384\neDP-1 connected primary 2560x1440+0+0\nDP-1 connected 1920x1080-1920+0\nHDMI-1 disconnected";
        assert_eq!(parse_xrandr_geometry(sample), Some((4480, 1440)));
    }

    #[test]
    fn wlr_randr_geometry_applies_scale_transform_and_output_position() {
        let sample = "eDP-1 \"Internal panel\"\n Enabled: yes\n Modes:\n  2880x1800 px, 60.000000 Hz (preferred, current)\n Position: 0,0\n Transform: normal\n Scale: 2.000000\nDP-1 \"External\"\n Enabled: yes\n Modes:\n  1920x1080 px, 60.000000 Hz (current)\n Position: 1440,0\n Transform: 90\n Scale: 1.000000\nHDMI-1 \"Disabled\"\n Enabled: no\n";
        assert_eq!(parse_wlr_randr_geometry(sample), Some((2520, 1920)));
    }

    #[test]
    fn test_detect_screen_size() {
        let (w, h) = super::detect_screen_size();
        println!("Detected screen size: {w}x{h}");
        assert!(w > 0 && h > 0);
    }
}
