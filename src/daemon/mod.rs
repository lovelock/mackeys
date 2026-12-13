//! Daemon loop: input readers → engine → uinput sink, lifecycle, focus.
//! The main loop is deliberately THIN: routing events only. Any slow work
//! (device enumeration, adapter install) lives in background threads —
//! incident 2026-11-08: a 16-minute main-loop block came from scan().

pub mod devices;
pub mod enumerator;
pub mod input;
pub mod instance;
pub mod sink;
pub mod udevwatch;

use enumerator::Enumerator;
use input::LoopMsg;
use sink::Sink;
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use crate::engine::{DeviceState, apply, shutdown};
use crate::types::{Act, Ctx, Kb, Out, RuleSet};

/// Atomic<Ctx> carrier for the event loop.
#[derive(Default)]
pub struct AtomicCtx(pub std::sync::atomic::AtomicU8);
impl AtomicCtx {
    pub fn get(&self) -> Ctx {
        match self.0.load(Ordering::Relaxed) {
            1 => Ctx::Terminal,
            _ => Ctx::Gui,
        }
    }
    pub fn set(&self, c: Ctx) {
        self.0.store(
            match c {
                Ctx::Terminal => 1,
                _ => 0,
            },
            Ordering::Relaxed,
        );
    }
}

const SCAN_FALLBACK_SECS: u64 = 60; // belt & suspenders when netlink is deaf
const HEARTBEAT_SECS: u64 = 30; // wall-clock based on purpose (diagnostic window)
const DIAGNOSTIC_IDLE: Duration = Duration::from_secs(1);
const DIAGNOSTIC_REPEAT: Duration = Duration::from_secs(30);
const RECENT_ACT_LIMIT: usize = 32;
/// Last-resort repair: the device must have delivered no act for this long…
const RECONCILE_QUIET: Duration = Duration::from_millis(2_500);
/// …and EVIOCGKEY must have returned the same (empty) key set this many
/// consecutive 1 s samples before ANY engine-side key is released.
const RECONCILE_CONFIRMATIONS: u32 = 3;

#[derive(Clone, Copy)]
struct RecentAct {
    at: Instant,
    act: Act,
}

/// Safety gate for the idle reconcile. Deliberately conservative: it only
/// fires after `RECONCILE_CONFIRMATIONS` consecutive samples that are both
/// quiet (no acts) and byte-identical in the kernel key state. The v0.4.4/5
/// regression released keys while their events were still in flight; this
/// gate makes that impossible, because an in-flight event either arrives as
/// an act (resetting the gate) or is already reflected in `held` (not empty).
#[derive(Default)]
struct ReconcileGate {
    confirmations: u32,
    last: Option<Vec<u16>>,
}

impl ReconcileGate {
    fn reset(&mut self) {
        *self = Self::default();
    }

    /// Observe one snapshot; returns true once (and only once) when the
    /// threshold is reached, so callers cannot re-fire on the same window.
    fn observe(&mut self, held: &[u16], quiet: bool) -> bool {
        if held.is_empty() && quiet && self.last.as_deref() == Some(held) {
            self.confirmations += 1;
        } else {
            self.confirmations = 0;
        }
        self.last = Some(held.to_vec());
        if self.confirmations >= RECONCILE_CONFIRMATIONS {
            self.confirmations = 0;
            true
        } else {
            false
        }
    }
}

#[derive(Default)]
struct DeviceDiagnostics {
    last_act: Option<Instant>,
    recent: VecDeque<RecentAct>,
    diverged_since: Option<Instant>,
    last_warn: Option<Instant>,
    reconcile: ReconcileGate,
}

impl DeviceDiagnostics {
    fn note_act(&mut self, act: Act) {
        let now = Instant::now();
        self.last_act = Some(now);
        if self.recent.len() >= RECENT_ACT_LIMIT {
            self.recent.pop_front();
        }
        self.recent.push_back(RecentAct { at: now, act });
    }

    fn recently_active(&self, now: Instant) -> bool {
        self.last_act
            .is_some_and(|at| now.saturating_duration_since(at) < DIAGNOSTIC_IDLE)
    }

    fn recent_summary(&self) -> Vec<String> {
        let now = Instant::now();
        self.recent
            .iter()
            .map(|entry| {
                format!(
                    "{}:{}@{}ms",
                    entry.act.code,
                    entry.act.value,
                    now.saturating_duration_since(entry.at).as_millis()
                )
            })
            .collect()
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct StateDivergence {
    stale_mods: Vec<u16>,
    untracked_mods: Vec<u16>,
    latched_while_empty: bool,
}

fn detect_divergence(state: &DeviceState, physical_held: &[u16]) -> Option<StateDivergence> {
    let tracked_mods = state.tracked_modifier_inputs();
    let mut physical_mods: Vec<u16> = physical_held
        .iter()
        .copied()
        .filter(|code| crate::engine::is_modifier(*code))
        .collect();
    physical_mods.sort_unstable();
    physical_mods.dedup();

    let mut stale_mods: Vec<u16> = tracked_mods
        .iter()
        .copied()
        .filter(|code| !physical_held.contains(code))
        .collect();
    let mut untracked_mods: Vec<u16> = physical_mods
        .iter()
        .copied()
        .filter(|code| !tracked_mods.contains(code))
        .collect();
    stale_mods.sort_unstable();
    untracked_mods.sort_unstable();

    let latched_while_empty = physical_held.is_empty() && state.has_latched_state();
    if stale_mods.is_empty() && untracked_mods.is_empty() && !latched_while_empty {
        None
    } else {
        Some(StateDivergence {
            stale_mods,
            untracked_mods,
            latched_while_empty,
        })
    }
}

fn released_codes(outv: &[Out]) -> Vec<u16> {
    outv.iter()
        .filter_map(|out| match out {
            Out::Key(code, 0) => Some(*code),
            _ => None,
        })
        .collect()
}

/// Administrative entry for the `run` subcommand.
pub fn run(args: &[String]) -> anyhow::Result<()> {
    let cfg = match crate::map::config::load_config(&crate::setup::config_path()?) {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(error=%e, "config not loaded — using defaults (run `mackeys setup`)");
            crate::map::config::Config::parse_toml("")?
        }
    };
    if args.iter().any(|a| a == "--dry") {
        let infos = devices::scan(&cfg.general.exclude_devices)?;
        println!("mackeys dry-run: device inventory:");
        for i in &infos {
            println!(
                "  {:10} letter-device={} {}",
                if i.managed { "[managed]" } else { "[native ]" },
                i.letter.arg_if(),
                i.name,
            );
        }
        println!("(no grabs performed in dry mode)");
        return Ok(());
    }
    let kb = match cfg.general.kbtype_default.as_str() {
        "apple" => Kb::Apple,
        _ => Kb::Windows,
    };
    let swap = cfg.general.swap_caps_lctrl;
    let (gui, term) = crate::map::compile_all(kb, &cfg);
    let per_device_kb: BTreeMap<String, u8> = cfg
        .per_device
        .iter()
        .map(|(name, kind)| {
            (
                name.clone(),
                match kind.as_str() {
                    "apple" => 1,
                    _ => 0,
                },
            )
        })
        .collect();

    run_daemon(
        gui,
        term,
        cfg.targets.terminal_classes.clone(),
        cfg.general.adapter.clone(),
        kb,
        swap,
        per_device_kb,
        cfg.general.exclude_devices.clone(),
    )
}

trait BoolExt {
    fn arg_if(&self) -> &'static str;
}
impl BoolExt for bool {
    fn arg_if(&self) -> &'static str {
        if *self { "yes" } else { "no " }
    }
}

/// NOTE: `per_device_kb` keys are device names; values: 1=apple 0=windows.
#[allow(clippy::too_many_arguments)]
pub fn run_daemon(
    rules_gui: RuleSet,
    rules_term: RuleSet,
    terminal_classes: Vec<String>,
    adapter_name: String,
    default_kb: Kb,
    default_swap: bool,
    per_device_kb: BTreeMap<String, u8>,
    excludes: Vec<String>,
) -> anyhow::Result<()> {
    // Exactly one daemon may own the evdev grabs: a leftover instance would
    // split/steal events and leave stale virtual devices behind.
    let _instance = instance::InstanceLock::acquire()?;
    tracing::info!(lock = %_instance.path().display(), "mackeys daemon starting");
    let (tx, rx) = mpsc::channel::<LoopMsg>();
    let stop = Arc::new(AtomicBool::new(false));
    let ctx = Arc::new(AtomicCtx::default());
    // App identity used by app-scoped rules. Kept separate from the raw focus
    // report so the hot Act path only clones one short string.
    let cur_app: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

    // signal handling: SIGINT/SIGTERM set the stop flag; main loop observes it.
    signal_hook::flag::register(signal_hook::consts::SIGINT, stop.clone())?;
    signal_hook::flag::register(signal_hook::consts::SIGTERM, stop.clone())?;

    // device_kbs shared with the background enumerator
    let device_kbs: Arc<Mutex<BTreeMap<usize, (Kb, bool)>>> =
        Arc::new(Mutex::new(Default::default()));
    let enumerator = Enumerator::new(
        tx.clone(),
        excludes.clone(),
        per_device_kb.clone(),
        default_kb,
        default_swap,
        device_kbs.clone(),
        stop.clone(),
    );

    // kernel uevent watcher — REAL device add/remove events
    if let Err(e) = crate::daemon::udevwatch::spawn_watcher(tx.clone(), stop.clone()) {
        tracing::warn!(
            error = %e,
            "uevent watcher unavailable — falling back to periodic device scans"
        );
    }

    // focus adapter (replaceable component, spec §4). Never fatal (incident:
    // boot-time KWin-not-ready crash-loop left the keyboard unmapped).
    let adapter: Arc<dyn crate::adapters::FocusSource> =
        Arc::from(crate::adapters::best_for(&adapter_name)?);
    tracing::info!("focus adapter: {}", adapter.id());
    {
        let a = adapter.clone();
        let stop2 = stop.clone();
        let i_tx2 = tx.clone();
        std::thread::Builder::new()
            .name("mackeys-adapter-install".into())
            .spawn(move || {
                let mut delay = 2u64;
                while !stop2.load(Ordering::Relaxed) {
                    match a.install() {
                        Ok(()) => break,
                        Err(e) => {
                            tracing::warn!(
                                error = %e,
                                "adapter install failed — key remap already live; retrying in {delay}s"
                            );
                            std::thread::sleep(std::time::Duration::from_secs(delay));
                            delay = (delay * 2).min(30);
                        }
                    }
                }
                if stop2.load(Ordering::Relaxed) { return; }
                let (sender, recvr) =
                    mpsc::sync_channel::<Option<crate::adapters::WindowReport>>(16);
                std::thread::Builder::new()
                    .name("mackeys-focus-relay".into())
                    .spawn(move || {
                        for report in recvr {
                            if i_tx2.send(LoopMsg::Focus(report)).is_err() {
                                break;
                            }
                        }
                    })
                    .ok();
                if let Err(e) = a.spawn_watch(sender) {
                    tracing::error!(error = %e, "adapter watch failed after install");
                }
            })
            .ok();
    }

    // initial enumeration runs in the background too (never blocks the loop)
    {
        let en = enumerator.clone();
        std::thread::Builder::new()
            .name("mackeys-enum-init".into())
            .spawn(move || {
                en.scan_once();
            })
            .ok();
    }

    let mut sink = Sink::new()?;
    let mut states: BTreeMap<usize, DeviceState> = BTreeMap::new();
    let mut diagnostics: BTreeMap<usize, DeviceDiagnostics> = BTreeMap::new();
    let mut next_heartbeat = Instant::now() + Duration::from_secs(HEARTBEAT_SECS);
    let mut next_scan_fallback = Instant::now() + Duration::from_secs(SCAN_FALLBACK_SECS);
    let mut acts_since_tick = 0u64;
    let mut scan_fallback_count = 0u64;

    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        // cap at 200 ms: SIGTERM must be honored long before systemd's 10 s
        // stop timeout (bug: a 60 s recv window made `systemctl stop` SIGKILL)
        let timeout = std::cmp::min(next_heartbeat, next_scan_fallback)
            .checked_duration_since(now)
            .unwrap_or(Duration::from_millis(5))
            .min(Duration::from_millis(200));
        let msg = match rx.recv_timeout(timeout) {
            Ok(m) => m,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // wall-clock deadlines: fallback scan + heartbeat. The engine
                // loop handles no IO itself; scans are always background.
                if now >= next_scan_fallback {
                    next_scan_fallback = now + Duration::from_secs(SCAN_FALLBACK_SECS);
                    scan_fallback_count += 1;
                    tracing::debug!(count = scan_fallback_count, "fallback rescan");
                    let en = enumerator.clone();
                    std::thread::Builder::new()
                        .name("mackeys-enum-fallback".into())
                        .spawn(move || {
                            en.scan_once();
                        })
                        .ok();
                }
                if now >= next_heartbeat {
                    next_heartbeat = now + Duration::from_secs(HEARTBEAT_SECS);
                    tracing::info!(
                        keys = acts_since_tick,
                        devices = states.len(),
                        latched = states
                            .values()
                            .filter(|state| state.has_latched_state())
                            .count(),
                        threads = std::fs::read_dir("/proc/self/task")
                            .map(|d| d.count())
                            .unwrap_or_default(),
                        "heartbeat (100s wall-clock; keys>0 means events ARE arriving)"
                    );
                    acts_since_tick = 0;
                }
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };

        match msg {
            LoopMsg::Rescan => {
                tracing::info!("device event → enumeration");
                // IMMEDIATE background enumeration on device events (the
                // coalescing latch inside Enumerator absorbs event floods).
                // This is the path netlink uses — never gate it on deadlines
                // (bug found 2026-11-08 22:45: replug events fell into the
                // no-op branch and devices stayed ungrabbed).
                let en = enumerator.clone();
                std::thread::Builder::new()
                    .name("mackeys-enum".into())
                    .spawn(move || {
                        en.scan_once();
                    })
                    .ok();
                next_scan_fallback = now + Duration::from_secs(SCAN_FALLBACK_SECS);
            }
            LoopMsg::Focus(report) => {
                let app = report.as_ref().and_then(crate::adapters::app_identity);
                *cur_app.lock().unwrap() = app;
                let term = report
                    .as_ref()
                    .map(|r| crate::adapters::is_terminal(r, &terminal_classes));
                tracing::debug!(
                    app = report.as_ref().map(|r| format!("{} / {}", r.resource_class, r.resource_name)).unwrap_or_default(),
                    is_terminal = ?term,
                    "FOCUS-report"
                );
                let newctx = if term.unwrap_or(false) {
                    Ctx::Terminal
                } else {
                    Ctx::Gui
                };
                if ctx.get() != newctx {
                    for (tag, st) in states.iter_mut() {
                        let outv = crate::engine::release_held(st);
                        if !outv.is_empty() {
                            tracing::info!(
                                tag,
                                released = ?released_codes(&outv),
                                "context switch released held key state"
                            );
                        }
                        tracing::debug!(tag, cmds = outv.len(), "context switch teardown");
                        emit(&mut sink, outv);
                    }
                    let app = report
                        .as_ref()
                        .map(|r| format!("{} / {}", r.resource_class, r.resource_name))
                        .unwrap_or_default();
                    tracing::info!(
                        kind = if newctx == Ctx::Terminal {
                            "terminal"
                        } else {
                            "gui"
                        },
                        app,
                        "context change"
                    );
                    ctx.set(newctx);
                }
            }
            LoopMsg::Act(tag, act) => {
                acts_since_tick += 1;
                diagnostics.entry(tag).or_default().note_act(act);
                let ctx_now = ctx.get();
                let rules = match ctx_now {
                    Ctx::Terminal => &rules_term,
                    _ => &rules_gui,
                };
                let state = states.entry(tag).or_default();
                let (kb, swap) = device_kbs
                    .lock()
                    .unwrap()
                    .get(&tag)
                    .copied()
                    .unwrap_or((default_kb, default_swap));
                // NOTE: single guard, cloned before `apply` — never lock the
                // same mutex twice in one expression (the old double-lock was
                // the root cause of the keyboard-mute incident).
                let cur_app = {
                    let guard = cur_app.lock().unwrap();
                    guard.clone()
                };
                let outv = apply(state, act, kb, swap, ctx_now, rules, cur_app.as_deref());
                emit(&mut sink, outv);
            }
            LoopMsg::PhysicalKeys(tag, held) => {
                let Some(state) = states.get_mut(&tag) else {
                    continue;
                };
                let now = Instant::now();
                let diag = diagnostics.entry(tag).or_default();
                if diag.recently_active(now) {
                    diag.reconcile.reset();
                    tracing::debug!(
                        tag,
                        physical_held = ?held,
                        state = ?state,
                        "keyboard state snapshot (input active)"
                    );
                    continue;
                }

                // Last-resort repair, ONLY when the device is provably silent:
                // no act for RECONCILE_QUIET and an empty, identical kernel key
                // set across RECONCILE_CONFIRMATIONS consecutive samples. A key
                // event still in flight would arrive as an act and reset this
                // gate; a physically held key would show up in `held`.
                let quiet = diag
                    .last_act
                    .is_none_or(|at| now.saturating_duration_since(at) >= RECONCILE_QUIET);
                if diag.reconcile.observe(&held, quiet) && state.has_latched_state() {
                    let before = format!("{state:?}");
                    let idle_ms = diag
                        .last_act
                        .map(|at| now.saturating_duration_since(at).as_millis())
                        .unwrap_or(0);
                    let outv = crate::engine::reconcile_idle(state);
                    tracing::warn!(
                        tag,
                        state_before = %before,
                        released = ?released_codes(&outv),
                        idle_ms,
                        confirmations = RECONCILE_CONFIRMATIONS,
                        "reconciled latched key state: device idle, kernel key state empty and stable"
                    );
                    emit(&mut sink, outv);
                    diag.diverged_since = None;
                    diag.last_warn = None;
                    continue;
                }

                if let Some(divergence) = detect_divergence(state, &held) {
                    let first = diag.diverged_since.is_none();
                    let repeat_due = diag
                        .last_warn
                        .is_none_or(|at| now.saturating_duration_since(at) >= DIAGNOSTIC_REPEAT);
                    if first || repeat_due {
                        if first {
                            diag.diverged_since = Some(now);
                        }
                        diag.last_warn = Some(now);
                        tracing::warn!(
                            tag,
                            physical_held = ?held,
                            state = ?state,
                            stale_mods = ?divergence.stale_mods,
                            untracked_mods = ?divergence.untracked_mods,
                            latched_while_empty = divergence.latched_while_empty,
                            recent = ?diag.recent_summary(),
                            "keyboard state divergence observed (diagnostic only; no keys modified)"
                        );
                    }
                } else if let Some(since) = diag.diverged_since.take() {
                    diag.last_warn = None;
                    tracing::info!(
                        tag,
                        physical_held = ?held,
                        diverged_ms = now.saturating_duration_since(since).as_millis(),
                        "keyboard state divergence cleared"
                    );
                } else {
                    tracing::debug!(
                        tag,
                        physical_held = ?held,
                        state = ?state,
                        "keyboard state snapshot"
                    );
                }
            }
            LoopMsg::Eof(tag) => {
                if let Some(mut st) = states.remove(&tag) {
                    if st.has_latched_state() {
                        let recent = diagnostics
                            .get(&tag)
                            .map(DeviceDiagnostics::recent_summary)
                            .unwrap_or_default();
                        tracing::warn!(
                            tag,
                            state = ?st,
                            recent = ?recent,
                            "device shutdown with latched key state"
                        );
                    }
                    let outv = shutdown(&mut st);
                    let released = released_codes(&outv);
                    if !released.is_empty() {
                        tracing::info!(tag, released = ?released, "device shutdown released outputs");
                    }
                    emit(&mut sink, outv);
                }
                states.remove(&tag);
                diagnostics.remove(&tag);
                enumerator.release_tag(tag);
                // A new device may already have appeared at the same event
                // node while the old reader was still shutting down.
                let en = enumerator.clone();
                std::thread::Builder::new()
                    .name("mackeys-enum-eof".into())
                    .spawn(move || {
                        en.scan_once();
                    })
                    .ok();
            }
        }
    }

    // teardown: shutdown every device state, flush, then exit (readers ungrab)
    stop.store(true, Ordering::Relaxed);
    for (tag, st) in states.iter_mut() {
        if st.has_latched_state() {
            let recent = diagnostics
                .get(tag)
                .map(DeviceDiagnostics::recent_summary)
                .unwrap_or_default();
            tracing::warn!(tag, state = ?st, recent = ?recent, "teardown with latched key state");
        }
        let outv = shutdown(st);
        let released = released_codes(&outv);
        if !released.is_empty() {
            tracing::info!(tag, released = ?released, "teardown released outputs");
        }
        emit(&mut sink, outv);
    }
    Ok(())
}

fn emit(sink: &mut Sink, outv: Vec<Out>) {
    for o in outv {
        if let Out::Key(code, value) = o {
            let _ = sink.emit(code, value);
        }
    }
}

#[allow(dead_code)]
enum _Keep {
    _ActMarker(usize, Act),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press_modifier(state: &mut DeviceState, code: u16) {
        apply(
            state,
            Act { code, value: 1 },
            Kb::Windows,
            false,
            Ctx::Gui,
            &RuleSet::default(),
            None,
        );
    }

    #[test]
    fn detects_stale_tracked_modifier() {
        let mut state = DeviceState::default();
        press_modifier(&mut state, 125);

        let divergence = detect_divergence(&state, &[]).expect("stale modifier must be detected");
        assert_eq!(divergence.stale_mods, vec![125]);
        assert!(divergence.latched_while_empty);
    }

    #[test]
    fn does_not_flag_consistent_modifier_state() {
        let mut state = DeviceState::default();
        press_modifier(&mut state, 125);
        assert_eq!(detect_divergence(&state, &[125]), None);
    }

    #[test]
    fn detects_physical_modifier_missing_from_engine_state() {
        let state = DeviceState::default();
        let divergence = detect_divergence(&state, &[125]).expect("missing press must be detected");
        assert_eq!(divergence.untracked_mods, vec![125]);
    }

    #[test]
    fn detects_latched_output_with_empty_physical_state() {
        let mut state = DeviceState::default();
        apply(
            &mut state,
            Act { code: 46, value: 1 },
            Kb::Windows,
            false,
            Ctx::Gui,
            &RuleSet::default(),
            None,
        );

        let divergence = detect_divergence(&state, &[]).expect("latched key must be detected");
        assert!(divergence.latched_while_empty);
    }

    #[test]
    fn reconcile_gate_needs_quiet_and_identical_empty_snapshots() {
        let mut gate = ReconcileGate::default();
        assert!(
            !gate.observe(&[], true),
            "first empty sample only primes the gate"
        );
        assert!(!gate.observe(&[], true));
        assert!(!gate.observe(&[], true));
        assert!(
            gate.observe(&[], true),
            "fourth consecutive empty+quiet sample fires"
        );
    }

    #[test]
    fn reconcile_gate_never_fires_while_a_key_is_physically_held() {
        let mut gate = ReconcileGate::default();
        for _ in 0..10 {
            assert!(
                !gate.observe(&[58], true),
                "held keys must block the repair"
            );
        }
    }

    #[test]
    fn reconcile_gate_never_fires_while_input_is_flowing() {
        let mut gate = ReconcileGate::default();
        for _ in 0..10 {
            assert!(
                !gate.observe(&[], false),
                "acts reset the quiet requirement"
            );
        }
    }

    #[test]
    fn reconcile_gate_resets_when_the_kernel_snapshot_changes() {
        let mut gate = ReconcileGate::default();
        assert!(!gate.observe(&[], true)); // 0
        assert!(!gate.observe(&[], true)); // 1
        assert!(!gate.observe(&[], true)); // 2
        assert!(!gate.observe(&[58], true)); // key down → reset
        assert!(!gate.observe(&[], true)); // back to empty → 0
        assert!(!gate.observe(&[], true)); // 1
        assert!(!gate.observe(&[], true)); // 2
        assert!(gate.observe(&[], true)); // 3 → fire
    }

    #[test]
    fn idle_reconcile_releases_a_latched_modifier() {
        let mut state = DeviceState::default();
        apply(
            &mut state,
            Act { code: 58, value: 1 },
            Kb::Windows,
            true, // swap_caps: physical Caps is the Ctrl key
            Ctx::Gui,
            &RuleSet::default(),
            None,
        );
        assert!(state.has_latched_state());
        let outv = crate::engine::reconcile_idle(&mut state);
        assert!(
            outv.contains(&Out::Key(29, 0)),
            "Caps→Ctrl release must be emitted, got {outv:?}"
        );
        assert!(!state.has_latched_state());
    }

    #[test]
    fn idle_reconcile_releases_a_stuck_ordinary_key() {
        let mut state = DeviceState::default();
        apply(
            &mut state,
            Act { code: 57, value: 1 }, // Space
            Kb::Windows,
            false,
            Ctx::Gui,
            &RuleSet::default(),
            None,
        );
        assert!(state.has_latched_state());
        let outv = crate::engine::reconcile_idle(&mut state);
        assert!(outv.contains(&Out::Key(57, 0)), "got {outv:?}");
        assert!(!state.has_latched_state());
    }

    #[test]
    fn recent_act_history_is_bounded() {
        let mut diag = DeviceDiagnostics::default();
        for code in 0..(RECENT_ACT_LIMIT as u16 + 10) {
            diag.note_act(Act { code, value: 1 });
        }
        assert_eq!(diag.recent.len(), RECENT_ACT_LIMIT);
        assert_eq!(
            diag.recent.back().unwrap().act.code,
            RECENT_ACT_LIMIT as u16 + 9
        );
    }
}
