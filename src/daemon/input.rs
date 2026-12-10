//! Per-device reader: grab-with-idle-wait (faithful port of xwaykeyz
//! `devices.py`: `_wait_for_device_idle` / `_drain_buffered_events` /
//! grab retry loop), then blocking event pump → channel.
//!
//! Why the idle wait matters (Toshy's comment, ported): a grab must not span
//! a key release the desktop is waiting for — the desktop saw the press but
//! only we get the release, and libinput treats that key as held forever.
//! So: wait for the device to be quiet (no held keys, no buffered key events,
//! 150 ms silence), grab immediately, verify kernel state; if keys are held
//! across the grab, ungrab and retry within a 5 s budget. (We deliberately
//! do NOT replay held keys as presses — that was a previous invention and
//! the opposite of what the desktop needs.)
//!
//! Event integrity: we read RAW events (`RawDevice`, which does no
//! SYN_DROPPED magic) and recover kernel-dropped key changes ourselves.
//! evdev-0.13's `Device::fetch_events` tries to resync on SYN_DROPPED but
//! loses the compensating events: the resync only happens on the *next*
//! call, whose first step is a non-blocking `read()` that almost always
//! returns EAGAIN right after a drain — `?` throws the freshly computed diff
//! away, and `block_dropped` was already cleared. The kernel's SYN_DROPPED
//! warning is swallowed and key state silently diverges (stuck keys;
//! incident 2026-12-09 22:28: the Caps release never reached the engine while
//! the kernel reported the key up). `KeyPump` keeps the exact set of key
//! codes the engine has been *told about* (updated in channel order) and
//! diffs it against EVIOCGKEY after every SYN_DROPPED, so a dropped release
//! is recovered exactly once.

use super::devices::DeviceInfo;
use crate::types::Act;
use anyhow::{Context, Result};
use evdev::raw_stream::RawDevice;
use evdev::{EventType, InputEvent, SynchronizationCode};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

pub enum LoopMsg {
    Act(usize, Act),
    /// Diagnostic-only kernel key-state snapshot. The daemon logs differences
    /// between this and its engine state and uses it as the last-resort
    /// idle-reconcile gate; it never releases keys by itself.
    PhysicalKeys(usize, Vec<u16>),
    /// device disappeared — main loop drops its state
    Eof(usize),
    Focus(Option<crate::adapters::WindowReport>), // full report; bool computed at consumer
    /// kernel uevent says devices changed → rescan_tick
    Rescan,
}

const MAX_IDLE_WAIT: Duration = Duration::from_secs(5);
const QUIET_PERIOD: Duration = Duration::from_millis(150);
const POLL_INTERVAL: Duration = Duration::from_millis(20);
const GRAB_TRIES: u32 = 9;
const GRAB_DELAY_BASE: Duration = Duration::from_millis(200);
const DIAGNOSTIC_KEY_STATE_INTERVAL: Duration = Duration::from_secs(1);

/// What a SYN_DROPPED resync had to repair (empty when kernel state matched).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ResyncReport {
    pub released: Vec<u16>,
    pub pressed: Vec<u16>,
}

impl ResyncReport {
    pub fn is_empty(&self) -> bool {
        self.released.is_empty() && self.pressed.is_empty()
    }
}

/// Frame-accurate evdev key pump with SYN_DROPPED recovery.
///
/// `delivered` mirrors what the engine believes is physically down. It is
/// updated at the same moment an act is queued for the channel, so reader and
/// engine cannot disagree about ordering: a synthetic release computed here
/// is sent after every act that preceded it.
#[derive(Debug, Default)]
pub struct KeyPump {
    delivered: BTreeSet<u16>,
    /// Codes whose press the engine only knows because `resync` synthesized
    /// it. The genuine press event may still be queued in a later fetch
    /// chunk; it must be swallowed, not delivered as a second press.
    synth_pressed: BTreeSet<u16>,
    /// KEY acts of the frame currently being assembled (evdev frames end at
    /// SYN_REPORT; only complete frames reach the engine).
    pending: Vec<Act>,
    /// Inside a SYN_DROPPED window: discard every event until SYN_REPORT.
    dropping: bool,
    /// Codes the kernel reported down at grab time. They have no press in
    /// our stream, so their release is not a lost press.
    held_at_start: BTreeSet<u16>,
}

impl KeyPump {
    #[cfg(test)]
    pub fn new() -> Self {
        Self::default()
    }

    /// Seed the codes the kernel reports down at grab time.
    pub fn with_held_at_start(held: BTreeSet<u16>) -> Self {
        Self {
            held_at_start: held,
            ..Self::default()
        }
    }

    /// Feed one raw evdev event. Completed, non-dropped key frames are
    /// appended to `out` in order. Returns `true` when a SYN_REPORT just
    /// closed a SYN_DROPPED window: the caller must read EVIOCGKEY and call
    /// [`KeyPump::resync`] before delivering anything else.
    pub fn feed(&mut self, ev: InputEvent, out: &mut Vec<Act>) -> bool {
        if ev.event_type() == EventType::SYNCHRONIZATION {
            if ev.code() == SynchronizationCode::SYN_DROPPED.0 {
                // The frame straddling the drop is unusable: the kernel drops
                // the whole client buffer, so its earlier half is unreliable.
                self.dropping = true;
                self.pending.clear();
            } else if ev.code() == SynchronizationCode::SYN_REPORT.0 {
                if self.dropping {
                    self.dropping = false;
                    self.pending.clear();
                    return true;
                }
                for act in self.pending.drain(..) {
                    match act.value {
                        1 => {
                            self.delivered.insert(act.code);
                        }
                        0 => {
                            self.delivered.remove(&act.code);
                        }
                        _ => {} // repeat (2): no state change
                    }
                    out.push(act);
                }
            }
            return false;
        }

        if self.dropping || ev.event_type() != EventType::KEY {
            return false;
        }
        let code = ev.code();
        let value = ev.value();
        match value {
            0 => {
                // A release always reaches the engine (it is how the synthetic
                // or genuinely lost press ends); it also retires the swallow
                // entry.
                self.synth_pressed.remove(&code);
                let started_down = self.held_at_start.remove(&code);
                if !started_down
                    && !self.delivered.contains(&code)
                    && !self.pending.iter().any(|a| a.code == code && a.value == 1)
                {
                    // The kernel never sent us this press (the release proves
                    // the key was down). Reconstruct the transition so the
                    // character lands in its original position instead of
                    // being dropped.
                    tracing::debug!(code, "lost key press reconstructed at its release");
                    self.pending.push(Act { code, value: 1 });
                }
            }
            1 => {
                self.held_at_start.remove(&code);
                if self.synth_pressed.remove(&code) {
                    // The engine already pressed this code from EVIOCGKEY; this
                    // is the same physical transition arriving late in a later
                    // chunk.
                    return false;
                }
                if self.delivered.contains(&code) {
                    // The kernel cannot report a press for a key it still
                    // considers down, so the release ending the previous
                    // press never reached us. End it now, before the new
                    // press: otherwise the uinput core dedupes the repeated
                    // press and the character is swallowed.
                    tracing::debug!(code, "lost key release reconstructed before re-press");
                    self.pending.push(Act { code, value: 0 });
                }
            }
            _ => {}
        }
        if (0..=2).contains(&value) {
            self.pending.push(Act { code, value });
        }
        false
    }

    /// Re-align engine-visible key state with the kernel after SYN_DROPPED.
    ///
    /// `kernel` is EVIOCGKEY (authoritative device state). `upcoming_presses`
    /// are codes whose real press event is still later in the *same* batch — a
    /// synthetic press is skipped for those so a sequence rule (e.g. Cmd+Tab)
    /// does not fire twice.
    ///
    /// A real press can also sit in a *later* fetch chunk. Every synthetic
    /// press is remembered in `synth_pressed` and the genuine event swallowed
    /// when it arrives, so the engine sees exactly one press per physical
    /// transition. (Keys held across a past-idle-budget grab are the one
    /// exception: the engine never saw their physical press, so the synthetic
    /// press is the only press it gets — intended.)
    pub fn resync(
        &mut self,
        kernel: &BTreeSet<u16>,
        upcoming_presses: &BTreeSet<u16>,
        out: &mut Vec<Act>,
    ) -> ResyncReport {
        let mut report = ResyncReport::default();
        for code in self.delivered.iter().copied() {
            if !kernel.contains(&code) {
                out.push(Act { code, value: 0 });
                report.released.push(code);
            }
        }
        for code in kernel.iter().copied() {
            if !self.delivered.contains(&code) && !upcoming_presses.contains(&code) {
                out.push(Act { code, value: 1 });
                report.pressed.push(code);
                self.synth_pressed.insert(code);
            }
        }
        // Only codes the kernel still reports down can owe a duplicate
        // swallow; a release ends that obligation.
        self.synth_pressed.retain(|code| kernel.contains(code));
        let was_delivered = std::mem::replace(&mut self.delivered, kernel.clone());
        // A press still sitting in the current batch has not reached the
        // engine yet. Do not let the kernel snapshot mark it delivered:
        // otherwise the genuine event looks like a lost release and the
        // re-press repair would inject a spurious up/down pair.
        for code in upcoming_presses {
            if !was_delivered.contains(code) {
                self.delivered.remove(code);
            }
        }
        self.pending.clear();
        report
    }
}

/// Spawn one blocking reader thread for a managed device.
pub fn spawn_reader(
    info: DeviceInfo,
    tag: usize,
    tx: Sender<LoopMsg>,
    stop: Arc<AtomicBool>,
) -> Result<()> {
    let mut dev =
        RawDevice::open(&info.path).with_context(|| format!("open {}", info.path.display()))?;
    // python-evdev opens input devices O_RDWR|O_NONBLOCK; mirror that so the
    // idle-wait / drain helpers can poll it without blocking forever.
    set_nonblocking(&dev);

    grab_with_idle_wait(&mut dev, &info, &stop)?;

    // Keys physically held at grab time have no press in our stream; their
    // release must not be mistaken for a lost press.
    let held_at_start: BTreeSet<u16> = dev
        .get_key_state()
        .map(|state| state.iter().map(|key| key.0).collect())
        .unwrap_or_default();

    std::thread::Builder::new()
        .name(format!("mackeys-reader-{}", info.name))
        .spawn(move || {
            let mut pump = KeyPump::with_held_at_start(held_at_start);
            let mut batch: Vec<InputEvent> = Vec::with_capacity(64);
            let mut acts: Vec<Act> = Vec::new();
            let mut last_diagnostic_snapshot = Instant::now();
            'outer: loop {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                match dev.fetch_events() {
                    Ok(events) => {
                        batch.clear();
                        batch.extend(events);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(POLL_INTERVAL);
                        batch.clear();
                    }
                    Err(e) => {
                        tracing::warn!(tag, error = %e, "reader stream error — device lost (hotplug/suspend)");
                        break;
                    }
                }

                for (i, ev) in batch.iter().enumerate() {
                    acts.clear();
                    if pump.feed(*ev, &mut acts) {
                        // EVIOCGKEY is a cheap ioctl; one immediate retry
                        // covers transient failures without stalling the pump.
                        match dev.get_key_state().or_else(|_| dev.get_key_state()) {
                            Ok(state) => {
                                let kernel: BTreeSet<u16> =
                                    state.iter().map(|key| key.0).collect();
                                // Events between here and the next SYN_DROPPED
                                // are about to be delivered normally; don't
                                // synthesize a duplicate press for them.
                                let upcoming_presses: BTreeSet<u16> = batch[i + 1..]
                                    .iter()
                                    .take_while(|e| {
                                        !(e.event_type() == EventType::SYNCHRONIZATION
                                            && e.code()
                                                == SynchronizationCode::SYN_DROPPED.0)
                                    })
                                    .filter(|e| {
                                        e.event_type() == EventType::KEY && e.value() == 1
                                    })
                                    .map(|e| e.code())
                                    .collect();
                                let report =
                                    pump.resync(&kernel, &upcoming_presses, &mut acts);
                                if report.is_empty() {
                                    tracing::info!(
                                        tag,
                                        "evdev SYN_DROPPED: kernel key state already matched"
                                    );
                                } else {
                                    tracing::warn!(
                                        tag,
                                        released = ?report.released,
                                        pressed = ?report.pressed,
                                        "evdev SYN_DROPPED: recovered lost key events from kernel state"
                                    );
                                }
                            }
                            Err(e) => tracing::warn!(
                                tag,
                                error = %e,
                                "evdev SYN_DROPPED: kernel key-state read failed — idle reconcile will cover it"
                            ),
                        }
                    }
                    for act in &acts {
                        if tx.send(LoopMsg::Act(tag, *act)).is_err() {
                            tracing::warn!(tag, "main loop gone — reader exiting");
                            break 'outer;
                        }
                    }
                }

                if last_diagnostic_snapshot.elapsed() >= DIAGNOSTIC_KEY_STATE_INTERVAL {
                    match dev.get_key_state() {
                        Ok(state) => {
                            let held: Vec<u16> = state.iter().map(|key| key.0).collect();
                            if tx.send(LoopMsg::PhysicalKeys(tag, held)).is_err() {
                                tracing::warn!(tag, "main loop gone — reader exiting");
                                break 'outer;
                            }
                        }
                        Err(e) => tracing::debug!(tag, error = %e, "kernel key-state snapshot failed"),
                    }
                    last_diagnostic_snapshot = Instant::now();
                }
            }
            match dev.ungrab() {
                Ok(()) => tracing::debug!(tag, "ungrab ok"),
                Err(e) => tracing::warn!(tag, error = %e, "ungrab failed (device already gone — ENODEV expected on hardware unplug)"),
            }
            let _ = tx.send(LoopMsg::Eof(tag));
        })?;
    Ok(())
}

fn set_nonblocking(dev: &RawDevice) {
    use std::os::fd::AsRawFd;
    unsafe {
        let fd = dev.as_raw_fd();
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
}

fn held_keys(dev: &RawDevice) -> Vec<u16> {
    match dev.get_key_state() {
        Ok(state) => state.iter().map(|k| k.0).collect(),
        Err(_) => vec![],
    }
}

/// Drain anything already buffered on our fd (Python: `_drain_buffered_events`).
fn drain_buffered(dev: &mut RawDevice) {
    if let Ok(events) = dev.fetch_events() {
        for _ in events { /* discard */ }
    }
}

/// Wait until the device has no held keys and no buffered KEY events for
/// `QUIET_PERIOD`, up to `budget`. Returns true when idle.
fn wait_for_idle(dev: &mut RawDevice, budget: Duration) -> bool {
    let start = Instant::now();
    let mut last_activity = Instant::now();
    while start.elapsed() < budget {
        let held = held_keys(dev);
        if !held.is_empty() {
            last_activity = Instant::now();
        }
        // any buffered key event also resets the idle timer
        if let Ok(events) = dev.fetch_events() {
            for ev in events {
                if ev.event_type() == EventType::KEY {
                    last_activity = Instant::now();
                }
            }
        }
        if last_activity.elapsed() >= QUIET_PERIOD {
            return true;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    false
}

/// Faithful port of xwaykeyz `grab()`: idle wait, grab immediately, verify
/// exact kernel state, undo+retry (shared 5 s budget) if a key is held
/// across the grab, exponential retry on grab errors.
fn grab_with_idle_wait(
    dev: &mut RawDevice,
    info: &DeviceInfo,
    stop: &Arc<AtomicBool>,
) -> Result<()> {
    let deadline = Instant::now() + MAX_IDLE_WAIT;
    let _ = wait_for_idle(dev, MAX_IDLE_WAIT);
    if stop.load(Ordering::Relaxed) {
        anyhow::bail!("stop requested");
    }

    let mut delay = GRAB_DELAY_BASE;
    for attempt in 1..=GRAB_TRIES {
        match dev.grab() {
            Ok(()) => {
                drain_buffered(dev);
                let held = held_keys(dev);
                if held.is_empty() {
                    tracing::info!(name = %info.name, path = %info.path.display(), "grabbed");
                    return Ok(());
                }
                // keys held across the grab: undo, wait for idle again while
                // the 5 s budget remains (Toshy: don't hold the release the
                // desktop is waiting for)
                tracing::debug!(name = %info.name, ?held, "keys held across grab — ungrab and wait");
                let _ = dev.ungrab();
                if Instant::now() >= deadline {
                    // budget exhausted: grab anyway (Toshy does the same and
                    // relies on stuck-key repair for the rare straggler)
                    dev.grab().context("re-grab past idle budget")?;
                    drain_buffered(dev);
                    tracing::info!(name = %info.name, "grabbed (past idle budget)");
                    return Ok(());
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                let _ = wait_for_idle(dev, remaining);
            }
            Err(e) => {
                // Toshy: 9 tries, exponential backoff (EBUSY / perms settling)
                tracing::warn!(
                    name = %info.name,
                    attempt,
                    error = %e,
                    "grab failed — retrying"
                );
                std::thread::sleep(delay);
                delay = std::cmp::min(delay * 2, Duration::from_secs(60));
            }
        }
    }
    anyhow::bail!("grab retries exhausted for {}", info.name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: u16, value: i32) -> InputEvent {
        InputEvent::new(EventType::KEY.0, code, value)
    }
    fn syn(code: u16) -> InputEvent {
        InputEvent::new(EventType::SYNCHRONIZATION.0, code, 0)
    }
    fn dropped() -> InputEvent {
        syn(SynchronizationCode::SYN_DROPPED.0)
    }
    fn report() -> InputEvent {
        syn(SynchronizationCode::SYN_REPORT.0)
    }
    fn kernel(codes: &[u16]) -> BTreeSet<u16> {
        codes.iter().copied().collect()
    }

    #[test]
    fn delivers_complete_key_frames_in_order() {
        let mut pump = KeyPump::new();
        let mut out = vec![];
        assert!(!pump.feed(key(30, 1), &mut out));
        assert!(out.is_empty(), "no act before SYN_REPORT");
        assert!(!pump.feed(report(), &mut out));
        assert!(!pump.feed(key(30, 0), &mut out));
        assert!(!pump.feed(report(), &mut out));
        assert_eq!(
            out,
            vec![Act { code: 30, value: 1 }, Act { code: 30, value: 0 },]
        );
        assert!(pump.delivered.is_empty());
    }

    /// THE regression: press delivered, kernel then drops the release and
    /// injects SYN_DROPPED. The engine must get the release back from
    /// EVIOCGKEY instead of holding the key forever.
    #[test]
    fn recovers_release_lost_inside_syn_dropped_window() {
        let mut pump = KeyPump::new();
        let mut out = vec![];
        pump.feed(key(58, 1), &mut out);
        assert!(!pump.feed(report(), &mut out));
        assert_eq!(out, vec![Act { code: 58, value: 1 }]);
        out.clear();

        assert!(!pump.feed(dropped(), &mut out));
        // even if the lost release shows up, it is inside the dropped window
        assert!(!pump.feed(key(58, 0), &mut out));
        assert!(
            pump.feed(report(), &mut out),
            "SYN_REPORT after SYN_DROPPED must request a kernel resync"
        );
        assert!(out.is_empty(), "dropped-window events are not delivered");

        let rep = pump.resync(&kernel(&[]), &kernel(&[]), &mut out);
        assert_eq!(rep.released, vec![58]);
        assert!(rep.pressed.is_empty());
        assert_eq!(out, vec![Act { code: 58, value: 0 }]);
    }

    #[test]
    fn resync_does_not_duplicate_state_that_matches_kernel() {
        let mut pump = KeyPump::new();
        let mut out = vec![];
        pump.feed(key(58, 1), &mut out);
        pump.feed(report(), &mut out);
        out.clear();

        pump.feed(dropped(), &mut out);
        assert!(pump.feed(report(), &mut out));
        let rep = pump.resync(&kernel(&[58]), &kernel(&[]), &mut out);
        assert!(rep.is_empty());
        assert!(out.is_empty());
    }

    #[test]
    fn recovers_press_missed_inside_dropped_window() {
        let mut pump = KeyPump::new();
        let mut out = vec![];
        pump.feed(dropped(), &mut out);
        pump.feed(key(29, 1), &mut out); // inside the dropped window
        assert!(pump.feed(report(), &mut out));
        assert!(out.is_empty());

        let rep = pump.resync(&kernel(&[29]), &kernel(&[]), &mut out);
        assert_eq!(rep.pressed, vec![29]);
        assert_eq!(out, vec![Act { code: 29, value: 1 }]);
    }

    #[test]
    fn upcoming_real_press_suppresses_synthetic_press() {
        let mut pump = KeyPump::new();
        let mut out = vec![];
        pump.feed(dropped(), &mut out);
        assert!(pump.feed(report(), &mut out));

        // The kernel already reports 29 down because the real press is later
        // in this same batch; delivering it twice would replay a sequence.
        let rep = pump.resync(&kernel(&[29]), &kernel(&[29]), &mut out);
        assert!(rep.is_empty());
        assert!(out.is_empty());

        assert!(!pump.feed(key(29, 1), &mut out));
        assert!(!pump.feed(report(), &mut out));
        assert_eq!(out, vec![Act { code: 29, value: 1 }]);
    }

    /// The genuine press may arrive in a *later* fetch chunk (evdev reads at
    /// most 32 events at a time). It must be swallowed, not delivered as a
    /// second press that could re-fire a sequence rule.
    #[test]
    fn synthetic_press_swallows_the_real_press_from_a_later_chunk() {
        let mut pump = KeyPump::new();
        let mut out = vec![];
        pump.feed(dropped(), &mut out);
        assert!(pump.feed(report(), &mut out));
        let rep = pump.resync(&kernel(&[29]), &kernel(&[]), &mut out);
        assert_eq!(rep.pressed, vec![29]);
        assert_eq!(out, vec![Act { code: 29, value: 1 }]);
        out.clear();

        // a later chunk finally delivers the genuine press
        assert!(!pump.feed(key(29, 1), &mut out));
        assert!(!pump.feed(report(), &mut out));
        assert!(out.is_empty(), "duplicate press must be swallowed: {out:?}");

        // its release still goes through
        pump.feed(key(29, 0), &mut out);
        pump.feed(report(), &mut out);
        assert_eq!(out, vec![Act { code: 29, value: 0 }]);
    }

    #[test]
    fn a_new_press_after_a_release_is_not_swallowed() {
        let mut pump = KeyPump::new();
        let mut out = vec![];
        pump.feed(dropped(), &mut out);
        assert!(pump.feed(report(), &mut out));
        pump.resync(&kernel(&[29]), &kernel(&[]), &mut out);

        // synthetic press → genuine press swallowed → genuine release
        pump.feed(key(29, 1), &mut out);
        pump.feed(report(), &mut out);
        pump.feed(key(29, 0), &mut out);
        pump.feed(report(), &mut out);
        out.clear();

        // a fresh tap must be delivered normally
        pump.feed(key(29, 1), &mut out);
        pump.feed(report(), &mut out);
        assert_eq!(out, vec![Act { code: 29, value: 1 }]);
    }

    #[test]
    fn partial_frame_straddling_the_drop_is_discarded() {
        let mut pump = KeyPump::new();
        let mut out = vec![];
        pump.feed(key(30, 1), &mut out); // frame not terminated yet
        pump.feed(dropped(), &mut out); // drop invalidates the partial frame
        assert!(pump.feed(report(), &mut out));
        assert!(out.is_empty());
        assert!(pump.delivered.is_empty());
    }

    /// End-to-end proof against the real kernel: a key pressed, then its
    /// release swallowed by an evdev buffer overflow (SYN_DROPPED), must come
    /// back to the engine. Uses uinput; silently skips where /dev/uinput is
    /// unavailable (CI sandboxes) — the synthetic unit tests above still run.
    #[test]
    fn end_to_end_syn_dropped_recovery_under_real_kernel() {
        use evdev::KeyCode;
        use evdev::uinput::VirtualDevice;

        fn pump_for(
            dev: &mut RawDevice,
            pump: &mut KeyPump,
            acts: &mut Vec<Act>,
            dur: Duration,
        ) -> Vec<ResyncReport> {
            let start = Instant::now();
            let mut reports = vec![];
            let mut batch: Vec<InputEvent> = vec![];
            while start.elapsed() < dur {
                match dev.fetch_events() {
                    Ok(events) => {
                        batch.clear();
                        batch.extend(events);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(POLL_INTERVAL);
                        continue;
                    }
                    Err(_) => break,
                }
                for (i, ev) in batch.iter().enumerate() {
                    if pump.feed(*ev, acts) {
                        let Ok(state) = dev.get_key_state() else {
                            continue;
                        };
                        let kernel: BTreeSet<u16> = state.iter().map(|k| k.0).collect();
                        let upcoming: BTreeSet<u16> = batch[i + 1..]
                            .iter()
                            .take_while(|e| {
                                !(e.event_type() == EventType::SYNCHRONIZATION
                                    && e.code() == SynchronizationCode::SYN_DROPPED.0)
                            })
                            .filter(|e| e.event_type() == EventType::KEY && e.value() == 1)
                            .map(|e| e.code())
                            .collect();
                        reports.push(pump.resync(&kernel, &upcoming, acts));
                    }
                }
            }
            reports
        }

        let keys: evdev::AttributeSet<KeyCode> = [KeyCode::KEY_A, KeyCode::KEY_CAPSLOCK]
            .into_iter()
            .collect();
        let Ok(mut vd) = VirtualDevice::builder()
            .map(|b| b.name("mackeys syn-test (virtual)"))
            .and_then(|b| b.with_keys(&keys))
            .and_then(|b| b.build())
        else {
            return;
        };
        let Some(Ok(path)) = vd
            .enumerate_dev_nodes_blocking()
            .ok()
            .and_then(|mut it| it.next())
        else {
            return;
        };
        // udev applies ownership to fresh uinput nodes with a small delay
        let mut dev = None;
        for _ in 0..50 {
            if let Ok(d) = RawDevice::open(&path) {
                dev = Some(d);
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let Some(mut dev) = dev else { return };
        set_nonblocking(&dev);
        // Sole reader: the test must never inject keystrokes into the session.
        if dev.grab().is_err() {
            return;
        }

        let emit = |vd: &mut VirtualDevice, code: KeyCode, value: i32| {
            vd.emit(&[InputEvent::new(EventType::KEY.0, code.0, value)])
        };

        let mut pump = KeyPump::new();
        let mut acts = vec![];
        let _ = pump_for(&mut dev, &mut pump, &mut acts, Duration::from_millis(100));
        acts.clear();

        emit(&mut vd, KeyCode::KEY_CAPSLOCK, 1).unwrap();
        let _ = pump_for(&mut dev, &mut pump, &mut acts, Duration::from_millis(100));
        assert!(
            acts.contains(&Act { code: 58, value: 1 }),
            "precondition: the Caps press must be delivered, got {acts:?}"
        );
        acts.clear();

        // Overflow the 64-event client buffer while we are not reading, then
        // release Caps and leave A down inside the dropped window's tail.
        for _ in 0..300 {
            emit(&mut vd, KeyCode::KEY_A, 1).unwrap();
            emit(&mut vd, KeyCode::KEY_A, 0).unwrap();
        }
        emit(&mut vd, KeyCode::KEY_CAPSLOCK, 0).unwrap();
        emit(&mut vd, KeyCode::KEY_A, 1).unwrap();

        let reports = pump_for(&mut dev, &mut pump, &mut acts, Duration::from_millis(500));
        let state = dev.get_key_state().unwrap();
        let kernel: BTreeSet<u16> = state.iter().map(|k| k.0).collect();

        assert!(!reports.is_empty(), "kernel must inject SYN_DROPPED here");
        assert!(
            reports.iter().any(|r| r.released.contains(&58)),
            "the lost Caps release must be recovered: {reports:?}"
        );
        assert!(
            acts.contains(&Act { code: 58, value: 0 }),
            "the engine must receive the Caps release: {acts:?}"
        );
        assert_eq!(
            pump.delivered, kernel,
            "pump state must converge to kernel key state"
        );
        let _ = dev.ungrab();
    }

    #[test]
    fn events_after_the_resync_point_are_delivered_normally() {
        let mut pump = KeyPump::new();
        let mut out = vec![];
        pump.feed(key(58, 1), &mut out);
        pump.feed(report(), &mut out);
        out.clear();

        pump.feed(dropped(), &mut out);
        pump.feed(report(), &mut out);
        let rep = pump.resync(&kernel(&[]), &kernel(&[]), &mut out);
        assert_eq!(rep.released, vec![58]);
        out.clear();

        // the user keeps typing right after the resync: nothing may be lost
        pump.feed(key(57, 1), &mut out);
        pump.feed(report(), &mut out);
        pump.feed(key(57, 0), &mut out);
        pump.feed(report(), &mut out);
        assert_eq!(
            out,
            vec![Act { code: 57, value: 1 }, Act { code: 57, value: 0 },]
        );
    }

    /// The kernel generated this press (EVIOCGKEY proves it) but the event
    /// never reached the reader. The release must bring the character back
    /// instead of silently dropping it.
    #[test]
    fn reconstructs_a_press_that_never_reached_the_reader() {
        let mut pump = KeyPump::new();
        let mut out = vec![];
        assert!(!pump.feed(key(18, 0), &mut out));
        assert!(!pump.feed(report(), &mut out));
        assert_eq!(
            out,
            vec![Act { code: 18, value: 1 }, Act { code: 18, value: 0 }]
        );
        assert!(pump.delivered.is_empty());
    }

    #[test]
    fn a_press_and_release_in_the_same_frame_is_not_duplicated() {
        let mut pump = KeyPump::new();
        let mut out = vec![];
        pump.feed(key(18, 1), &mut out);
        pump.feed(key(18, 0), &mut out);
        pump.feed(report(), &mut out);
        assert_eq!(
            out,
            vec![Act { code: 18, value: 1 }, Act { code: 18, value: 0 }]
        );
    }

    /// A key held across the grab has no press in our stream; its release
    /// must not type a phantom character.
    #[test]
    fn a_key_held_at_grab_time_does_not_type_a_phantom_character() {
        let mut pump = KeyPump::with_held_at_start(kernel(&[18]));
        let mut out = vec![];
        pump.feed(key(18, 0), &mut out);
        pump.feed(report(), &mut out);
        assert_eq!(out, vec![Act { code: 18, value: 0 }]);
    }

    /// The kernel cannot report a press for a key it still considers down, so
    /// a second press means the release was lost. Without the reconstructed
    /// release the uinput core dedupes the press and swallows the character.
    #[test]
    fn reconstructs_a_lost_release_before_the_next_press() {
        let mut pump = KeyPump::new();
        let mut out = vec![];
        pump.feed(key(24, 1), &mut out);
        pump.feed(report(), &mut out);
        assert_eq!(out, vec![Act { code: 24, value: 1 }]);
        out.clear();

        pump.feed(key(24, 1), &mut out);
        pump.feed(report(), &mut out);
        assert_eq!(
            out,
            vec![Act { code: 24, value: 0 }, Act { code: 24, value: 1 }]
        );
        out.clear();

        pump.feed(key(24, 0), &mut out);
        pump.feed(report(), &mut out);
        assert_eq!(out, vec![Act { code: 24, value: 0 }]);
        assert!(pump.delivered.is_empty());
    }

    #[test]
    fn autorepeat_does_not_trigger_a_repair() {
        let mut pump = KeyPump::new();
        let mut out = vec![];
        pump.feed(key(24, 1), &mut out);
        pump.feed(report(), &mut out);
        out.clear();
        pump.feed(key(24, 2), &mut out);
        pump.feed(report(), &mut out);
        assert_eq!(out, vec![Act { code: 24, value: 2 }]);
    }

    /// The PR #8 swallow path must win over the re-press repair: the press
    /// synthesized from EVIOCGKEY never had a release, so a late genuine
    /// press is its duplicate, not a new transition.
    #[test]
    fn a_swallowed_press_after_resync_is_not_treated_as_a_new_press() {
        let mut pump = KeyPump::new();
        let mut out = vec![];
        pump.feed(dropped(), &mut out);
        assert!(pump.feed(report(), &mut out));
        let rep = pump.resync(&kernel(&[58]), &kernel(&[]), &mut out);
        assert_eq!(rep.pressed, vec![58]);
        out.clear();

        // genuine press arrives late
        pump.feed(key(58, 1), &mut out);
        pump.feed(report(), &mut out);
        assert!(out.is_empty(), "duplicate press must be swallowed");
        pump.feed(key(58, 0), &mut out);
        pump.feed(report(), &mut out);
        assert_eq!(out, vec![Act { code: 58, value: 0 }]);
    }
}
