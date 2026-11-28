//! Background device enumerator. Spec: slow FS/evdev IO must NEVER run on
//! the engine thread — incident 2026-11-08: scan() inside the main loop
//! blocked it for ~16 min and the whole keyboard went mute.

use crate::daemon::devices;
use crate::daemon::input;
use crate::daemon::input::LoopMsg;
use crate::types::Kb;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};

pub struct Enumerator {
    tx: mpsc::Sender<LoopMsg>,
    excludes: Vec<String>,
    per_device_kb: BTreeMap<String, u8>,
    default_kb: Kb,
    default_swap: bool,
    tag_next: AtomicUsize,
    spawned: Mutex<BTreeMap<usize, PathBuf>>,
    /// shared registry read by the engine loop for per-device kbtype
    pub device_kbs: Arc<Mutex<BTreeMap<usize, (Kb, bool)>>>,
    busy: AtomicBool,
    stop: Arc<AtomicBool>,
}

impl Enumerator {
    pub fn new(
        tx: mpsc::Sender<LoopMsg>,
        excludes: Vec<String>,
        per_device_kb: BTreeMap<String, u8>,
        default_kb: Kb,
        default_swap: bool,
        device_kbs: Arc<Mutex<BTreeMap<usize, (Kb, bool)>>>,
        stop: Arc<AtomicBool>,
    ) -> Arc<Self> {
        Arc::new(Self {
            tx,
            excludes,
            per_device_kb,
            default_kb,
            default_swap,
            tag_next: AtomicUsize::new(0),
            spawned: Mutex::new(BTreeSet::new().into_iter().collect::<BTreeMap<_, _>>()),
            device_kbs,
            busy: AtomicBool::new(false),
            stop,
        })
    }

    /// One enumeration pass. Coalesced by `busy` — concurrent requests are
    /// dropped; later device events / the 60 s fallback re-trigger already.
    pub fn scan_once(self: &Arc<Self>) -> usize {
        if self.stop.load(Ordering::Relaxed) {
            return 0;
        }
        if self.busy.swap(true, Ordering::Relaxed) {
            return 0;
        }
        let mut grabbed = 0usize;
        let mut permission_race = false;
        match devices::scan_with_race(&self.excludes) {
            Ok((infos, race)) => {
                permission_race = race;
                for i in infos.iter().filter(|i| i.managed) {
                    let fresh = {
                        let mut sp = self.spawned.lock().unwrap();
                        if sp.values().any(|p| p == &i.path) {
                            None
                        } else {
                            let tag = self.tag_next.fetch_add(1, Ordering::Relaxed);
                            sp.insert(tag, i.path.clone());
                            Some(tag)
                        }
                    };
                    if let Some(tag) = fresh {
                        match input::spawn_reader(
                            i.clone(),
                            tag,
                            self.tx.clone(),
                            self.stop.clone(),
                        ) {
                            Ok(()) => {
                                tracing::info!(name = %i.name, path = %i.path.display(), "grabbed");
                                let kb_byte =
                                    self.per_device_kb.get(&i.name).copied().unwrap_or_else(|| {
                                        match self.default_kb {
                                            Kb::Apple => 1,
                                            _ => 0,
                                        }
                                    });
                                let dev_kb = match kb_byte {
                                    1 => Kb::Apple,
                                    _ => Kb::Windows,
                                };
                                self.device_kbs
                                    .lock()
                                    .unwrap()
                                    .insert(tag, (dev_kb, self.default_swap));
                                grabbed += 1;
                            }
                            Err(e) => {
                                tracing::debug!(name = %i.name, error = %e, "hotplug grab refused");
                                self.spawned.lock().unwrap().remove(&tag);
                            }
                        }
                    }
                }
            }
            Err(e) => tracing::warn!(error = %e, "device scan failed — will retry on next trigger"),
        }
        self.busy.store(false, Ordering::Relaxed);
        if permission_race {
            // udev hasn't applied device permissions yet (sub-second window).
            // Toshy uses an inotify ATTRIB watcher for this; we mirror with a
            // quick self-scheduled retry instead of waiting for the 60 s fallback.
            let me = self.clone();
            std::thread::Builder::new()
                .name("mackeys-enum-perm-retry".into())
                .spawn(move || {
                    for _ in 0..20 {
                        if me.stop.load(Ordering::Relaxed) {
                            return;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(500));
                        let Ok((_, still_race)) = devices::scan_with_race(&me.excludes) else {
                            return;
                        };
                        if !still_race {
                            let _ = me.scan_once();
                            return;
                        }
                    }
                    tracing::debug!("perm race retries exhausted");
                })
                .ok();
        }
        grabbed
    }

    /// Reader died → release its bookkeeping; the path may respawn on the
    /// next enumeration pass.
    pub fn release_tag(&self, tag: usize) {
        let gone = self.spawned.lock().unwrap().remove(&tag);
        self.device_kbs.lock().unwrap().remove(&tag);
        if let Some(path) = gone {
            tracing::info!(tag, path = %path.display(), "device reader ended; state flushed");
        } else {
            tracing::info!(tag, "device reader ended; state flushed");
        }
    }
}

#[allow(unused)]
fn _keep_atomicbool_import(hint: &'static str) -> AtomicBool {
    tracing::debug!(msg = hint);
    AtomicBool::new(false)
}
