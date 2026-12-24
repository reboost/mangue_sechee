use manguesechee_core::protocol::Edge;
use std::time::{Duration, Instant};
use tracing::debug;

pub struct EdgeDetector {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    corner_deadzone: f64,
    switch_delay: Duration,
    contact_start: Option<(Edge, Instant)>,
    locked: bool,
    allowed_edge: Option<Edge>,
    entry_cooldown: Option<(Instant, Duration)>,
    velocity_threshold: f64,
}

impl EdgeDetector {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            x: width as f64 / 2.0,
            y: height as f64 / 2.0,
            width: width as f64,
            height: height as f64,
            corner_deadzone: 50.0,
            switch_delay: Duration::from_millis(0),
            contact_start: None,
            locked: false,
            allowed_edge: None,
            entry_cooldown: None,
            velocity_threshold: 20.0,
        }
    }

    pub fn with_settings(
        mut self,
        deadzone_px: u32,
        delay_ms: u32,
        locked: bool,
        velocity_threshold: u32,
    ) -> Self {
        self.corner_deadzone = deadzone_px as f64;
        self.switch_delay = Duration::from_millis(delay_ms as u64);
        self.locked = locked;
        self.velocity_threshold = velocity_threshold as f64;
        self
    }

    #[allow(dead_code)]
    pub fn x(&self) -> f64 {
        self.x
    }
    #[allow(dead_code)]
    pub fn y(&self) -> f64 {
        self.y
    }
    #[allow(dead_code)]
    pub fn width(&self) -> f64 {
        self.width
    }
    #[allow(dead_code)]
    pub fn height(&self) -> f64 {
        self.height
    }

    #[allow(dead_code)]
    pub fn set_switch_delay(&mut self, delay: Duration) {
        self.switch_delay = delay;
    }

    #[allow(dead_code)]
    pub fn set_velocity_threshold(&mut self, threshold: u32) {
        self.velocity_threshold = threshold as f64;
    }

    pub fn set_allowed_edge(&mut self, edge: Option<Edge>) {
        self.allowed_edge = edge;
    }

    pub fn set_locked(&mut self, locked: bool) {
        self.locked = locked;
        if locked {
            self.contact_start = None;
        }
    }

    /// Calculate normalized perpendicular position (0.0 ..= 1.0) along the edge.
    /// For Left/Right edges: ratio is y / height.
    /// For Top/Bottom edges: ratio is x / width.
    pub fn current_ratio(&self, edge: Edge) -> f32 {
        match edge {
            Edge::Left | Edge::Right => {
                if self.height > 1.0 {
                    ((self.y / (self.height - 1.0)) as f32).clamp(0.0, 1.0)
                } else {
                    0.5
                }
            }
            Edge::Top | Edge::Bottom => {
                if self.width > 1.0 {
                    ((self.x / (self.width - 1.0)) as f32).clamp(0.0, 1.0)
                } else {
                    0.5
                }
            }
        }
    }

    /// Arm a temporary cooldown during which edge transitions are suppressed
    /// (e.g. after hotkey jumps to prevent sensor jitter from fighting focus).
    pub fn arm_cooldown(&mut self, duration: Duration) {
        self.contact_start = None;
        let now = Instant::now();
        let existing_expiry = self
            .entry_cooldown
            .map(|(started, current)| started + current)
            .unwrap_or(now);
        let expiry = existing_expiry.max(now + duration);
        self.entry_cooldown = Some((now, expiry.saturating_duration_since(now)));
    }

    /// Position the cursor at the center of the screen (e.g. for teleport jump or emergency breakout).
    pub fn place_at_center(&mut self) {
        self.x = self.width / 2.0;
        self.y = self.height / 2.0;
        self.contact_start = None;
        self.entry_cooldown = Some((Instant::now(), Duration::from_millis(400)));
    }

    /// A crossing that found no destination keeps the pointer on the edge, so
    /// a new outward push is required.
    pub fn reject(&mut self, edge: Edge) {
        match edge {
            Edge::Right => self.x = self.width - 1.0,
            Edge::Left => self.x = 0.0,
            Edge::Bottom => self.y = self.height - 1.0,
            Edge::Top => self.y = 0.0,
        }
        self.contact_start = None;
    }

    /// Clamp the estimate to the edge just crossed, matching compositor boundary
    /// clamping before the next device event is processed.
    fn crossed(&mut self, edge: Edge) -> Option<Edge> {
        self.contact_start = None;
        match edge {
            Edge::Right => self.x = self.width - 1.0,
            Edge::Left => self.x = 0.0,
            Edge::Bottom => self.y = self.height - 1.0,
            Edge::Top => self.y = 0.0,
        }
        Some(edge)
    }

    /// Apply a relative mouse delta.
    pub fn update(&mut self, dx: i32, dy: i32) -> Option<Edge> {
        self.x += dx as f64;
        self.y += dy as f64;

        if self.locked {
            self.x = self.x.clamp(0.0, self.width - 1.0);
            self.y = self.y.clamp(0.0, self.height - 1.0);
            return None;
        }

        debug!(
            "cursor at ({:.0}, {:.0}) / ({:.0}, {:.0})",
            self.x, self.y, self.width, self.height
        );

        let is_allowed = |edge: Edge, allowed: Option<Edge>| -> bool {
            match allowed {
                Some(a) => a == edge,
                None => true,
            }
        };

        let mut candidate = None;

        if self.x >= self.width {
            if is_allowed(Edge::Right, self.allowed_edge) {
                if self.y < self.corner_deadzone || self.y >= (self.height - self.corner_deadzone) {
                    self.x = self.width - 1.0;
                } else {
                    candidate = Some(Edge::Right);
                }
            } else {
                self.x = self.width - 1.0;
            }
        } else if self.x < 0.0 {
            if is_allowed(Edge::Left, self.allowed_edge) {
                if self.y < self.corner_deadzone || self.y >= (self.height - self.corner_deadzone) {
                    self.x = 0.0;
                } else {
                    candidate = Some(Edge::Left);
                }
            } else {
                self.x = 0.0;
            }
        }

        if self.y >= self.height {
            if is_allowed(Edge::Bottom, self.allowed_edge) {
                if self.x < self.corner_deadzone || self.x >= (self.width - self.corner_deadzone) {
                    self.y = self.height - 1.0;
                } else {
                    candidate = Some(Edge::Bottom);
                }
            } else {
                self.y = self.height - 1.0;
            }
        } else if self.y < 0.0 {
            if is_allowed(Edge::Top, self.allowed_edge) {
                if self.x < self.corner_deadzone || self.x >= (self.width - self.corner_deadzone) {
                    self.y = 0.0;
                } else {
                    candidate = Some(Edge::Top);
                }
            } else {
                self.y = 0.0;
            }
        }

        // Check entry cooldown to avoid immediately bouncing back through entry edge
        if let Some((cooldown_start, cooldown_dur)) = self.entry_cooldown {
            if cooldown_start.elapsed() < cooldown_dur {
                if let Some(c) = candidate {
                    match c {
                        Edge::Right => self.x = self.width - 1.0,
                        Edge::Left => self.x = 0.0,
                        Edge::Bottom => self.y = self.height - 1.0,
                        Edge::Top => self.y = 0.0,
                    }
                    candidate = None;
                }
            } else {
                self.entry_cooldown = None;
            }
        }

        let clamp_to_edge =
            |x: &mut f64, y: &mut f64, width: f64, height: f64, edge: Edge| match edge {
                Edge::Right => *x = width - 1.0,
                Edge::Left => *x = 0.0,
                Edge::Bottom => *y = height - 1.0,
                Edge::Top => *y = 0.0,
            };

        match candidate {
            Some(edge) => {
                let approach_speed = match edge {
                    Edge::Right => dx as f64,
                    Edge::Left => (-dx) as f64,
                    Edge::Bottom => dy as f64,
                    Edge::Top => (-dy) as f64,
                };

                let is_fast =
                    self.velocity_threshold > 0.0 && approach_speed >= self.velocity_threshold;

                if is_fast {
                    // Fast flick into edge: cross immediately
                    self.crossed(edge)
                } else if self.velocity_threshold == 0.0 {
                    // Velocity gating disabled (legacy behavior)
                    if self.switch_delay.as_millis() == 0 {
                        self.crossed(edge)
                    } else {
                        match self.contact_start {
                            Some((contact_edge, start_time)) if contact_edge == edge => {
                                if start_time.elapsed() >= self.switch_delay {
                                    self.crossed(edge)
                                } else {
                                    clamp_to_edge(
                                        &mut self.x,
                                        &mut self.y,
                                        self.width,
                                        self.height,
                                        edge,
                                    );
                                    None
                                }
                            }
                            _ => {
                                self.contact_start = Some((edge, Instant::now()));
                                clamp_to_edge(
                                    &mut self.x,
                                    &mut self.y,
                                    self.width,
                                    self.height,
                                    edge,
                                );
                                None
                            }
                        }
                    }
                } else {
                    // Slow movement (approach_speed < velocity_threshold):
                    // Stay clamped on current machine unless dwell delay is configured and elapsed
                    if self.switch_delay.as_millis() == 0 {
                        clamp_to_edge(&mut self.x, &mut self.y, self.width, self.height, edge);
                        self.contact_start = None;
                        None
                    } else {
                        match self.contact_start {
                            Some((contact_edge, start_time)) if contact_edge == edge => {
                                if start_time.elapsed() >= self.switch_delay {
                                    self.crossed(edge)
                                } else {
                                    clamp_to_edge(
                                        &mut self.x,
                                        &mut self.y,
                                        self.width,
                                        self.height,
                                        edge,
                                    );
                                    None
                                }
                            }
                            _ => {
                                self.contact_start = Some((edge, Instant::now()));
                                clamp_to_edge(
                                    &mut self.x,
                                    &mut self.y,
                                    self.width,
                                    self.height,
                                    edge,
                                );
                                None
                            }
                        }
                    }
                }
            }
            None => {
                // Sliding along the edge or jitter must not restart the dwell
                // timer; only moving away from that edge does.
                let resting = self.contact_start.is_some_and(|(edge, _)| match edge {
                    Edge::Right => self.x >= self.width - 1.0,
                    Edge::Left => self.x <= 0.0,
                    Edge::Bottom => self.y >= self.height - 1.0,
                    Edge::Top => self.y <= 0.0,
                });
                if !resting {
                    self.contact_start = None;
                }
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_allowed_edge_clamping() {
        let mut detector = EdgeDetector::new(1920, 1080);
        // Restrict only to Left (e.g. peer returning to controller on Left)
        detector.set_allowed_edge(Some(Edge::Left));

        // Move cursor to top wall
        assert_eq!(detector.update(0, -1000), None);
        assert_eq!(detector.y, 0.0);

        // Move cursor to right wall
        assert_eq!(detector.update(3000, 0), None);
        assert_eq!(detector.x, 1919.0);

        // Move cursor to bottom wall
        assert_eq!(detector.update(0, 3000), None);
        assert_eq!(detector.y, 1079.0);

        // Move cursor to left wall (allowed)
        assert_eq!(detector.update(-5000, -500), Some(Edge::Left));
    }

    #[test]
    fn cooldown_keeps_a_rejected_crossing_clamped_to_the_real_edge() {
        let mut detector = EdgeDetector::new(1920, 1080).with_settings(0, 0, false, 0);
        detector.x = 1910.0;
        detector.y = 500.0;
        assert_eq!(detector.update(20, 0), Some(Edge::Right));
        assert_eq!(detector.x, 1919.0);

        detector.arm_cooldown(Duration::from_millis(1500));
        assert_eq!(detector.update(500, 0), None);
        assert_eq!(detector.x, 1919.0);
        assert_eq!(detector.y, 500.0);
    }

    #[test]
    fn test_fast_flick_jumps_immediately() {
        let mut detector = EdgeDetector::new(1920, 1080).with_settings(50, 200, false, 20);
        // Position near right edge (x = 1910)
        detector.x = 1910.0;
        detector.y = 500.0;

        // Fast flick: dx = 25 (>= threshold of 20)
        let crossed = detector.update(25, 0);
        assert_eq!(crossed, Some(Edge::Right));
    }

    #[test]
    fn test_slow_movement_clamped_when_switch_delay_zero() {
        let mut detector = EdgeDetector::new(1920, 1080).with_settings(50, 0, false, 20);
        detector.x = 1910.0;
        detector.y = 500.0;

        // Slow movement: dx = 15 (< threshold of 20)
        let crossed = detector.update(15, 0);
        assert_eq!(crossed, None);
        assert_eq!(detector.x, 1919.0);

        // Continued slow movement keeps cursor clamped on current machine
        let crossed2 = detector.update(5, 0);
        assert_eq!(crossed2, None);
        assert_eq!(detector.x, 1919.0);

        // But a fast flick immediately crosses
        let crossed3 = detector.update(25, 0);
        assert_eq!(crossed3, Some(Edge::Right));
    }

    #[test]
    fn test_slow_movement_dwell_delay() {
        let mut detector = EdgeDetector::new(1920, 1080).with_settings(50, 50, false, 20);
        detector.x = 1910.0;
        detector.y = 500.0;

        // Slow movement hits edge: contact timer starts
        let crossed = detector.update(15, 0);
        assert_eq!(crossed, None);

        // Too soon (< 50ms)
        let crossed2 = detector.update(2, 0);
        assert_eq!(crossed2, None);

        // Sleep to let dwell time expire
        std::thread::sleep(Duration::from_millis(60));
        let crossed3 = detector.update(2, 0);
        assert_eq!(crossed3, Some(Edge::Right));
    }

    #[test]
    fn sliding_along_the_edge_keeps_the_dwell_timer() {
        let mut detector = EdgeDetector::new(1920, 1080).with_settings(50, 50, false, 20);
        detector.x = 1919.0;
        detector.y = 500.0;
        assert_eq!(detector.update(2, 0), None);
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(detector.update(0, 3), None);
        assert_eq!(detector.update(2, 0), Some(Edge::Right));

        // Moving away from the edge starts over.
        detector.x = 1919.0;
        assert_eq!(detector.update(2, 0), None);
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(detector.update(-10, 0), None);
        assert_eq!(detector.update(12, 0), None);
    }

    #[test]
    fn test_velocity_threshold_zero_disabled() {
        let mut detector = EdgeDetector::new(1920, 1080).with_settings(50, 0, false, 0);
        detector.x = 1910.0;
        detector.y = 500.0;

        // Slow movement crosses immediately because threshold is 0 (disabled)
        let crossed = detector.update(15, 0);
        assert_eq!(crossed, Some(Edge::Right));
    }

    #[test]
    fn normalized_perpendicular_ratios_are_resolution_independent() {
        let mut source = EdgeDetector::new(3840, 2160);
        let mut destination = EdgeDetector::new(1920, 1080);

        source.y = (2160.0 - 1.0) * 0.375;
        destination.y = (1080.0 - 1.0) * 0.375;
        assert!(
            (source.current_ratio(Edge::Right) - destination.current_ratio(Edge::Left)).abs()
                < 0.001
        );

        source.x = (3840.0 - 1.0) * 0.625;
        destination.x = (1920.0 - 1.0) * 0.625;
        assert!(
            (source.current_ratio(Edge::Top) - destination.current_ratio(Edge::Bottom)).abs()
                < 0.001
        );
    }

    #[test]
    fn successful_crossings_clamp_the_estimate_in_all_four_directions() {
        let cases = [
            (Edge::Right, 1910.0, 500.0, 20, 0, 1919.0, 500.0),
            (Edge::Left, 10.0, 500.0, -20, 0, 0.0, 500.0),
            (Edge::Bottom, 960.0, 1070.0, 0, 20, 960.0, 1079.0),
            (Edge::Top, 960.0, 10.0, 0, -20, 960.0, 0.0),
        ];

        for (edge, x, y, dx, dy, expected_x, expected_y) in cases {
            let mut detector = EdgeDetector::new(1920, 1080).with_settings(0, 0, false, 0);
            detector.x = x;
            detector.y = y;
            assert_eq!(detector.update(dx, dy), Some(edge), "{edge:?}");
            assert_eq!(detector.x, expected_x, "{edge:?} x");
            assert_eq!(detector.y, expected_y, "{edge:?} y");
        }
    }

    #[test]
    fn test_hotkey_cooldown_suppression() {
        let mut detector = EdgeDetector::new(1920, 1080);
        // Teleport to center upon hotkey jump
        detector.place_at_center();
        assert_eq!(detector.x, 960.0);
        assert_eq!(detector.y, 540.0);

        // Arm cooldown of 300ms
        detector.arm_cooldown(Duration::from_millis(300));
        // High speed fling towards edge during cooldown is suppressed
        let crossed = detector.update(2000, 0);
        assert_eq!(crossed, None);
        assert_eq!(detector.x, detector.width - 1.0);
    }

    #[test]
    fn corner_dead_zones_are_symmetric() {
        for (y, crosses) in [(49, false), (50, true), (1029, true), (1030, false)] {
            let mut edge = EdgeDetector::new(1920, 1080).with_settings(50, 0, false, 1);
            edge.update(0, y - 540);
            assert_eq!(edge.update(2000, 0).is_some(), crosses, "y = {y}");
        }
    }

    #[test]
    fn a_rejected_crossing_needs_a_new_push() {
        let mut edge = EdgeDetector::new(1920, 1080).with_settings(0, 0, false, 0);
        assert_eq!(edge.update(5000, 0), Some(Edge::Right));
        edge.reject(Edge::Right);
        assert_eq!(edge.update(-1, 0), None);
    }
}
