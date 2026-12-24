//! Physical device readers supervised by the input router.
//!
//! Ordinary mice and keyboards remain asynchronous evdev readers. The
//! libinput context is confined to a dedicated OS thread and joins the same
//! grab-epoch/readiness contract so handoff waits for it like other readers.

use anyhow::Context;
use manguesechee_core::config::TouchpadConfig;
use manguesechee_core::events::{InputEvent, KeyCode};
use manguesechee_input::{KeyboardCapture, MouseCapture, TimedInputEvent, TouchpadCapture};
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tracing::warn;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Mouse,
    Keyboard,
    Touchpad,
}

#[derive(Debug)]
pub enum Report {
    Ready {
        device: u64,
        kind: Kind,
        held: Vec<KeyCode>,
    },
    Grabbed {
        device: u64,
        epoch: u64,
    },
    Lost {
        device: u64,
        error: String,
    },
}

pub trait Device: Send + 'static {
    fn next_event(&mut self) -> impl Future<Output = anyhow::Result<InputEvent>> + Send;
    fn set_grab(&mut self, grab: bool) -> anyhow::Result<()>;
    fn held(&self) -> Vec<KeyCode> {
        Vec::new()
    }
}

impl Device for MouseCapture {
    fn next_event(&mut self) -> impl Future<Output = anyhow::Result<InputEvent>> + Send {
        MouseCapture::next_event(self)
    }
    fn set_grab(&mut self, grab: bool) -> anyhow::Result<()> {
        if grab {
            self.grab()
        } else {
            self.ungrab()
        }
    }
}

impl Device for KeyboardCapture {
    fn next_event(&mut self) -> impl Future<Output = anyhow::Result<InputEvent>> + Send {
        KeyboardCapture::next_event(self)
    }
    fn set_grab(&mut self, grab: bool) -> anyhow::Result<()> {
        if grab {
            self.grab()
        } else {
            self.ungrab()
        }
    }
    fn held(&self) -> Vec<KeyCode> {
        KeyboardCapture::held(self)
    }
}

#[derive(Clone)]
pub struct Links {
    pub events: mpsc::Sender<(u64, InputEvent)>,
    pub reports: mpsc::UnboundedSender<Report>,
    pub grab: watch::Receiver<u64>,
}

fn apply_grab<D: Device>(
    id: u64,
    device: &mut D,
    grab: &mut watch::Receiver<u64>,
    reports: &mpsc::UnboundedSender<Report>,
) -> anyhow::Result<()> {
    let epoch = *grab.borrow_and_update();
    device.set_grab(epoch > 0)?;
    if epoch > 0 {
        let _ = reports.send(Report::Grabbed { device: id, epoch });
    }
    Ok(())
}

async fn read<D: Device>(id: u64, device: &mut D, links: &mut Links) -> anyhow::Result<()> {
    let Links {
        events,
        reports,
        grab,
    } = links;
    grab.mark_changed();
    loop {
        let event = tokio::select! {
            biased;
            changed = grab.changed() => {
                if changed.is_err() { return Ok(()); }
                apply_grab(id, device, grab, reports)?;
                continue;
            }
            event = device.next_event() => event?,
        };

        // A full event queue must not delay an ownership transition.
        loop {
            tokio::select! {
                biased;
                changed = grab.changed() => {
                    if changed.is_err() { return Ok(()); }
                    apply_grab(id, device, grab, reports)?;
                }
                permit = events.reserve() => {
                    let Ok(permit) = permit else { return Ok(()) };
                    permit.send((id, event));
                    break;
                }
            }
        }
    }
}

pub fn spawn_reader<D: Device>(
    id: u64,
    kind: Kind,
    mut device: D,
    mut links: Links,
) -> JoinHandle<()> {
    let _ = links.reports.send(Report::Ready {
        device: id,
        kind,
        held: device.held(),
    });
    tokio::spawn(async move {
        let error = match read(id, &mut device, &mut links).await {
            Ok(()) => "capture stopped".to_string(),
            Err(error) => format!("{error:#}"),
        };
        drop(device);
        let _ = links.reports.send(Report::Lost { device: id, error });
    })
}

struct TouchpadReader {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for TouchpadReader {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

enum ReaderHandle {
    Async(JoinHandle<()>),
    Touchpad(TouchpadReader),
}

impl ReaderHandle {
    fn is_finished(&self) -> bool {
        match self {
            Self::Async(task) => task.is_finished(),
            Self::Touchpad(reader) => reader
                .thread
                .as_ref()
                .map(std::thread::JoinHandle::is_finished)
                .unwrap_or(true),
        }
    }
}

fn spawn_touchpad_reader(
    id: u64,
    links: Links,
    settings: TouchpadConfig,
) -> anyhow::Result<TouchpadReader> {
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = stop.clone();
    let events = links.events.clone();
    let reports = links.reports.clone();
    let mut grab = links.grab.clone();
    let (start_tx, start_rx) = std::sync::mpsc::sync_channel(0);

    let thread = std::thread::Builder::new()
        .name("manguesechee-libinput".into())
        .spawn(move || {
            if start_rx.recv().is_err() {
                return;
            }
            let error = match run_touchpad_reader(
                id,
                settings,
                events,
                &reports,
                &mut grab,
                &thread_stop,
            ) {
                Ok(()) => "capture stopped".to_string(),
                Err(error) => format!("{error:#}"),
            };
            let _ = reports.send(Report::Lost { device: id, error });
        })?;

    // Queue readiness before allowing the worker to report a failure.
    let _ = links.reports.send(Report::Ready {
        device: id,
        kind: Kind::Touchpad,
        held: Vec::new(),
    });
    let _ = start_tx.send(());

    Ok(TouchpadReader {
        stop,
        thread: Some(thread),
    })
}

#[derive(Default)]
struct EventPacer {
    last_source_usec: Option<u64>,
    last_sent_at: Option<Instant>,
}

impl EventPacer {
    fn delay_before(&self, source_usec: u64, now: Instant) -> Duration {
        let (Some(previous_usec), Some(previous_sent_at)) =
            (self.last_source_usec, self.last_sent_at)
        else {
            return Duration::ZERO;
        };
        Duration::from_micros(source_usec.saturating_sub(previous_usec))
            .saturating_sub(now.saturating_duration_since(previous_sent_at))
    }

    fn record_sent(&mut self, source_usec: u64, sent_at: Instant) {
        self.last_source_usec = Some(source_usec);
        self.last_sent_at = Some(sent_at);
    }

    fn reset(&mut self) {
        *self = Self::default();
    }
}

fn apply_touchpad_epoch(
    id: u64,
    touchpad: &mut TouchpadCapture,
    grab: &mut watch::Receiver<u64>,
    pending: &mut VecDeque<TimedInputEvent>,
    pacer: &mut EventPacer,
    reports: &mpsc::UnboundedSender<Report>,
) -> anyhow::Result<()> {
    let epoch = *grab.borrow_and_update();
    pending.clear();
    pacer.reset();
    touchpad.set_grab(epoch > 0)?;
    if epoch > 0 {
        let _ = reports.send(Report::Grabbed { device: id, epoch });
    }
    Ok(())
}

fn run_touchpad_reader(
    id: u64,
    settings: TouchpadConfig,
    events: mpsc::Sender<(u64, InputEvent)>,
    reports: &mpsc::UnboundedSender<Report>,
    grab: &mut watch::Receiver<u64>,
    stop: &AtomicBool,
) -> anyhow::Result<()> {
    let mut touchpad = TouchpadCapture::new(settings)?;

    // Dispatch the seat's initial DeviceAdded events before acknowledging an
    // ownership epoch, so existing touchpads have descriptors ready to grab.
    let _ = touchpad.dispatch()?;

    let mut pending = VecDeque::new();
    let mut pacer = EventPacer::default();
    let epoch = *grab.borrow_and_update();
    touchpad.set_grab(epoch > 0)?;
    if epoch > 0 {
        let _ = reports.send(Report::Grabbed { device: id, epoch });
    }

    'reader: loop {
        if stop.load(Ordering::Acquire) || events.is_closed() {
            break;
        }

        match grab.has_changed() {
            Ok(true) => {
                apply_touchpad_epoch(id, &mut touchpad, grab, &mut pending, &mut pacer, reports)?
            }
            Ok(false) => {}
            Err(_) => break,
        }

        while let Some(event) = pending.front() {
            // libinput may batch synthetic click events. Recreate their source
            // spacing so double-click recognition survives the handoff, but
            // never pace continuous motion or scrolling.
            let is_button = matches!(&event.event, InputEvent::MouseButton { .. });
            let delay = if is_button {
                pacer.delay_before(event.time_usec, Instant::now())
            } else {
                Duration::ZERO
            };
            if !delay.is_zero() {
                // Check stop and ownership transitions every 2 ms while
                // replaying button transitions from one libinput dispatch.
                std::thread::sleep(delay.min(Duration::from_millis(2)));
                continue 'reader;
            }

            let permit = match events.try_reserve() {
                Ok(permit) => permit,
                Err(_) => break,
            };
            let event = pending.pop_front().expect("pending event exists");
            permit.send((id, event.event));
            if is_button {
                pacer.record_sent(event.time_usec, Instant::now());
            }
        }
        if !pending.is_empty() {
            std::thread::sleep(Duration::from_millis(2));
            continue;
        }

        let mut descriptor = libc::pollfd {
            fd: touchpad.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut descriptor, 1, 10) };
        if ready < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error).context("poll libinput");
        }
        if ready == 0 {
            continue;
        }

        // Prefer a pending ownership transition over dispatching queued input.
        match grab.has_changed() {
            Ok(true) => {
                apply_touchpad_epoch(id, &mut touchpad, grab, &mut pending, &mut pacer, reports)?;
                continue;
            }
            Ok(false) => {}
            Err(_) => break,
        }

        if descriptor.revents & libc::POLLIN != 0 {
            pending.extend(touchpad.dispatch()?);
        } else if descriptor.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            anyhow::bail!("libinput file descriptor reported an input error");
        }
    }

    let _ = touchpad.set_grab(false);
    Ok(())
}

pub struct Group {
    pub events: mpsc::Receiver<(u64, InputEvent)>,
    pub reports: mpsc::UnboundedReceiver<Report>,
    links: Links,
    mice: Option<PathBuf>,
    keyboards: Option<PathBuf>,
    touchpad_settings: TouchpadConfig,
    running: HashMap<(Kind, PathBuf), ReaderHandle>,
    next_id: u64,
    seen: Option<SystemTime>,
    retries: u8,
}

impl Group {
    pub fn new(
        grab: watch::Receiver<u64>,
        mice: Option<PathBuf>,
        keyboards: Option<PathBuf>,
    ) -> Self {
        let (events_tx, events) = mpsc::channel(512);
        let (reports_tx, reports) = mpsc::unbounded_channel();
        Self {
            events,
            reports,
            links: Links {
                events: events_tx,
                reports: reports_tx,
                grab,
            },
            mice,
            keyboards,
            touchpad_settings: TouchpadConfig::default(),
            running: HashMap::new(),
            next_id: 0,
            seen: None,
            retries: 0,
        }
    }

    pub fn with_touchpad_settings(mut self, settings: TouchpadConfig) -> Self {
        self.touchpad_settings = settings;
        self
    }

    /// Rescan raw devices and restart a failed libinput seat worker. The
    /// running libinput context handles touchpad add/remove events itself.
    pub fn refresh(&mut self) {
        let changed = std::fs::metadata("/dev/input")
            .and_then(|metadata| metadata.modified())
            .ok();
        if changed != self.seen {
            self.seen = changed;
            self.retries = 5;
        }

        let missing = [Kind::Mouse, Kind::Keyboard, Kind::Touchpad]
            .iter()
            .any(|kind| {
                !self
                    .running
                    .iter()
                    .any(|((running_kind, _), task)| running_kind == kind && !task.is_finished())
            });
        if self.retries == 0 && !missing {
            return;
        }
        self.retries = self.retries.saturating_sub(1);
        self.scan();
    }

    pub fn lost(&mut self) {
        self.retries = 5;
    }

    pub fn scan(&mut self) {
        self.running.retain(|_, task| !task.is_finished());

        let mice = self
            .mice
            .clone()
            .map(|path| vec![path])
            .unwrap_or_else(manguesechee_input::find_all_mice);
        let keyboards = self
            .keyboards
            .clone()
            .map(|path| vec![path])
            .unwrap_or_else(manguesechee_input::find_all_keyboards);

        let paths = mice
            .into_iter()
            .map(|path| (Kind::Mouse, path))
            .chain(keyboards.into_iter().map(|path| (Kind::Keyboard, path)))
            .chain(std::iter::once((
                Kind::Touchpad,
                PathBuf::from("/dev/input"),
            )));

        for (kind, path) in paths {
            let key = (kind, path);
            if self.running.contains_key(&key) {
                continue;
            }
            self.next_id += 1;
            let id = self.next_id;
            let links = self.links.clone();
            let task = match kind {
                Kind::Mouse => MouseCapture::open(&key.1)
                    .map(|device| ReaderHandle::Async(spawn_reader(id, kind, device, links))),
                Kind::Keyboard => KeyboardCapture::open(&key.1)
                    .map(|device| ReaderHandle::Async(spawn_reader(id, kind, device, links))),
                Kind::Touchpad => spawn_touchpad_reader(id, links, self.touchpad_settings)
                    .map(ReaderHandle::Touchpad),
            };
            match task {
                Ok(task) => {
                    self.running.insert(key, task);
                }
                Err(error) => warn!("{kind:?} {}: {error:#}", key.1.display()),
            }
        }
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        for reader in self.running.values_mut() {
            if let ReaderHandle::Async(task) = reader {
                task.abort();
            }
        }
        // TouchpadReader's Drop signals and joins its thread, which releases
        // EVIOCGRAB and closes the libinput context before teardown completes.
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake {
        input: mpsc::Receiver<InputEvent>,
        refuse: bool,
    }

    impl Device for Fake {
        async fn next_event(&mut self) -> anyhow::Result<InputEvent> {
            self.input
                .recv()
                .await
                .ok_or_else(|| anyhow::anyhow!("unplugged"))
        }
        fn set_grab(&mut self, grab: bool) -> anyhow::Result<()> {
            anyhow::ensure!(!(grab && self.refuse), "busy");
            Ok(())
        }
    }

    type Ends = (
        Links,
        watch::Sender<u64>,
        mpsc::UnboundedReceiver<Report>,
        mpsc::Receiver<(u64, InputEvent)>,
    );

    fn links() -> Ends {
        let (events, events_rx) = mpsc::channel(1);
        let (reports, reports_rx) = mpsc::unbounded_channel();
        let (grab_tx, grab) = watch::channel(0);
        (
            Links {
                events,
                reports,
                grab,
            },
            grab_tx,
            reports_rx,
            events_rx,
        )
    }

    #[tokio::test]
    async fn a_saturated_queue_does_not_delay_grab_changes_or_loss() {
        let (links, grab, mut reports, _events) = links();
        let (input, rx) = mpsc::channel(8);
        let fake = Fake {
            input: rx,
            refuse: false,
        };
        spawn_reader(7, Kind::Keyboard, fake, links);
        assert!(matches!(reports.recv().await, Some(Report::Ready { .. })));
        for _ in 0..2 {
            input
                .send(InputEvent::MouseMove { dx: 1, dy: 0 })
                .await
                .unwrap();
        }
        tokio::task::yield_now().await;
        grab.send_replace(3);
        assert!(matches!(
            reports.recv().await,
            Some(Report::Grabbed {
                device: 7,
                epoch: 3
            })
        ));
    }

    #[tokio::test]
    async fn dropping_the_group_closes_idle_evdev_readers() {
        let (links, _grab, _reports, _events) = links();
        let (input, rx) = mpsc::channel(1);
        let fake = Fake {
            input: rx,
            refuse: false,
        };
        let mut group = Group::new(links.grab.clone(), None, None);
        let task = spawn_reader(1, Kind::Mouse, fake, links);
        group
            .running
            .insert((Kind::Mouse, PathBuf::new()), ReaderHandle::Async(task));
        drop(group);
        input.closed().await;
    }

    #[tokio::test]
    async fn refused_grab_and_unplug_end_the_reader() {
        let (links, grab, mut reports, _events) = links();
        let (_input, rx) = mpsc::channel(1);
        let fake = Fake {
            input: rx,
            refuse: true,
        };
        let task = spawn_reader(1, Kind::Mouse, fake, links.clone());
        let (unplug, rx) = mpsc::channel(1);
        let fake = Fake {
            input: rx,
            refuse: false,
        };
        spawn_reader(2, Kind::Keyboard, fake, links);
        drop(unplug);
        grab.send_replace(1);
        task.await.unwrap();

        let mut lost = Vec::new();
        while lost.len() < 2 {
            if let Some(Report::Lost { device, .. }) = reports.recv().await {
                lost.push(device);
            }
        }
        lost.sort_unstable();
        assert_eq!(lost, [1, 2]);
    }
}

#[cfg(test)]
mod event_pacer_tests {
    use super::*;

    #[test]
    fn only_button_transitions_require_source_timing() {
        let motion = TimedInputEvent {
            event: InputEvent::MouseMove { dx: 1, dy: 0 },
            time_usec: 2_000,
        };
        let scroll = TimedInputEvent {
            event: InputEvent::MouseScroll { dx: 0.0, dy: 1.0 },
            time_usec: 3_000,
        };
        let button = TimedInputEvent {
            event: InputEvent::MouseButton {
                button: manguesechee_core::events::MouseButton::Left,
                pressed: true,
            },
            time_usec: 4_000,
        };

        assert!(!matches!(&motion.event, InputEvent::MouseButton { .. }));
        assert!(!matches!(&scroll.event, InputEvent::MouseButton { .. }));
        assert!(matches!(&button.event, InputEvent::MouseButton { .. }));
    }

    #[test]
    fn preserves_source_intervals_when_events_are_batched() {
        let start = Instant::now();
        let mut pacer = EventPacer::default();

        assert_eq!(pacer.delay_before(1_000, start), Duration::ZERO);
        pacer.record_sent(1_000, start);

        assert_eq!(pacer.delay_before(21_000, start), Duration::from_millis(20));
        assert_eq!(
            pacer.delay_before(21_000, start + Duration::from_millis(7)),
            Duration::from_millis(13)
        );
        assert_eq!(
            pacer.delay_before(21_000, start + Duration::from_millis(25)),
            Duration::ZERO
        );
    }

    #[test]
    fn elapsed_source_intervals_are_not_replayed() {
        let start = Instant::now();
        let mut pacer = EventPacer::default();
        pacer.record_sent(1_000, start);

        assert_eq!(
            pacer.delay_before(21_000, start + Duration::from_millis(25)),
            Duration::ZERO
        );
    }

    #[test]
    fn non_monotonic_source_timestamps_do_not_add_a_delay() {
        let start = Instant::now();
        let mut pacer = EventPacer::default();
        pacer.record_sent(21_000, start);

        assert_eq!(pacer.delay_before(1_000, start), Duration::ZERO);
        pacer.record_sent(1_000, start);
        assert_eq!(pacer.delay_before(22_000, start), Duration::from_millis(21));
    }

    #[test]
    fn reset_discards_previous_event_timing() {
        let start = Instant::now();
        let mut pacer = EventPacer::default();
        pacer.record_sent(1_000, start);
        pacer.reset();

        assert_eq!(pacer.delay_before(21_000, start), Duration::ZERO);
    }
}
