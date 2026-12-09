//! Pure keymap engine: `Act -> Vec<Out>`. No evdev, no uinput — fully unit
//! testable. Semantics pinned by `engine/tests.rs` and the core plan.

use crate::types::{Act, Combo, Ctx, Kb, Out, OutputSel, Rule, RuleSet};

pub const L_CTRL: u16 = 29;
pub const L_ALT: u16 = 56;
pub const L_META: u16 = 125;
pub const L_SHIFT: u16 = 42;
pub const CAPSLOCK: u16 = 58;
pub const R_CTRL: u16 = 97;
pub const R_ALT: u16 = 100;
pub const R_META: u16 = 126;
pub const R_SHIFT: u16 = 54;

/// Physically-held modifier mapping input physical code -> output code.
#[derive(Debug, Clone)]
struct Keyst {
    in_code: u16,
    out_code: u16,
}

#[derive(Debug, Clone)]
struct SeqState {
    in_code: u16,
    seq: Vec<Combo>,
}

#[derive(Debug)]
struct HeldCombo {
    key_in: u16,  // input key (post-modmap) — used to match the release
    out_key: u16, // output key actually pressed (rule's c.key)
    #[allow(dead_code)]
    out: Combo,
    out_pressed: Vec<u16>,
}

/// Per-device state (spec: never share across devices).
#[derive(Debug, Default)]
pub struct DeviceState {
    held: Vec<Keyst>,
    auto_released: Vec<u16>,
    bound: Vec<(u16, u16)>,
    held_combo: Option<HeldCombo>,
    /// If a rule with Ignore matched, its key's release is swallowed too
    /// (until the same key releases, or any other event happens).
    pending_ignored: Option<u16>,
    /// Sequence-output memory: (in_code, seq) so kernel autorepeats replay it.
    last_seq: Option<SeqState>,
    /// Output-side keys currently believed pressed (down) — incl. passthrough.
    down_keys: Vec<u16>,
}

/// Context resolution: explicit user override > adapter report > Gui (spec §8).
#[allow(dead_code)]
pub fn active_ctx(user: Option<Ctx>, report: Option<Ctx>) -> Ctx {
    user.or(report).unwrap_or(Ctx::Gui)
}

pub fn is_modifier(code: u16) -> bool {
    matches!(
        code,
        L_CTRL | L_ALT | L_META | L_SHIFT | CAPSLOCK | R_CTRL | R_ALT | R_META | R_SHIFT
    )
}

/// OB code translator. windows: caps<->lctrl, lalt->r_ctrl, lmeta->l_alt.
/// apple: caps<->lctrl, lmeta->r_ctrl, lalt passthrough.
pub fn code_map(kb: Kb, swap_caps: bool) -> impl Fn(u16) -> u16 + 'static {
    move |code| match code {
        58 if swap_caps => L_CTRL,
        29 if swap_caps => CAPSLOCK,
        56 if kb == Kb::Windows => R_CTRL,
        125 if kb == Kb::Windows => L_ALT,
        125 if kb == Kb::Apple => R_CTRL,
        other => other,
    }
}

impl DeviceState {
    /// Whether any output-side state is still latched. Sequence/ignore
    /// bookkeeping alone does not mean keys are physically stuck down.
    pub fn has_latched_state(&self) -> bool {
        !self.held.is_empty()
            || !self.auto_released.is_empty()
            || !self.bound.is_empty()
            || self.held_combo.is_some()
            || !self.down_keys.is_empty()
    }

    /// Physical modifier input keys the engine still believes are held.
    /// Used by the daemon's diagnostic snapshots; never used for correction.
    pub fn tracked_modifier_inputs(&self) -> Vec<u16> {
        let mut inputs: Vec<u16> = self
            .held
            .iter()
            .map(|key| key.in_code)
            .chain(self.bound.iter().map(|(input, _)| *input))
            .filter(|code| is_modifier(*code))
            .collect();
        inputs.sort_unstable();
        inputs.dedup();
        inputs
    }

    /// ALL output codes belonging to physically-held input modifiers —
    /// auto_released entries INCLUDED. Rule matching must use this pool:
    /// a sticky-released own mod (e.g. Cmd held while Alt takes over) is
    /// still *input-side* held, and repeat taps must keep matching
    /// (Toshy transform.py:424-428 semantics — the C1 lesson).
    fn held_input_outs(&self) -> Vec<u16> {
        self.held.iter().map(|k| k.out_code).collect()
    }

    fn stop_combo(&mut self) -> Vec<Out> {
        let Some(h) = self.held_combo.take() else {
            return vec![];
        };
        let mut outv = vec![Out::Key(h.out_key, 0)];
        for m in &h.out_pressed {
            outv.push(Out::Key(*m, 0));
            if let Some(ks) = self
                .held
                .iter()
                .find(|k| k.out_code == *m)
                .map(|k| k.out_code)
                && !self.auto_released.contains(&ks)
            {
                self.auto_released.push(ks);
            }
            self.bound.retain(|(_, o)| o != m);
        }
        outv.push(Out::Sync);
        outv
    }

    fn mark_auto_released(&mut self, out_code: u16) {
        if !self.auto_released.contains(&out_code) {
            self.auto_released.push(out_code);
        }
    }
}

/// Process one input act, returning output commands.
fn process_inner(
    state: &mut DeviceState,
    act: Act,
    kb: Kb,
    swap_caps: bool,
    ctx: Ctx,
    rules: &RuleSet,
    app: Option<&str>,
) -> Vec<Out> {
    let km = code_map(kb, swap_caps);
    let out_code = km(act.code);
    tracing::debug!(
        physical = act.code,
        value = act.value,
        out = out_code,
        "KEY"
    );

    if is_modifier(out_code) || act.value == 0 {
        // modifier events + key releases never replay a sequence
        state.last_seq = None;
    }

    if is_modifier(out_code) && act.value != 2 {
        return match act.value {
            1 => {
                if let Some(pos) = state.held.iter().position(|k| k.in_code == act.code) {
                    let old = state.held.remove(pos);
                    if old.out_code != out_code {
                        // remap changed identity mid-hold — release old shape
                        state.auto_released.retain(|c| *c != old.out_code);
                    }
                }
                state.held.push(Keyst {
                    in_code: act.code,
                    out_code,
                });
                vec![Out::Key(out_code, 1), Out::Sync]
            }
            _ => {
                if !state
                    .held
                    .iter()
                    .any(|k| k.in_code == act.code && k.out_code == out_code)
                {
                    // stale release passthrough
                    return vec![Out::Key(out_code, 0), Out::Sync];
                }
                state
                    .held
                    .retain(|k| !(k.in_code == act.code && k.out_code == out_code));
                let was_released = state.auto_released.contains(&out_code);
                state.auto_released.retain(|c| *c != out_code);
                let mut outv = Vec::new();
                if !was_released {
                    outv.push(Out::Key(out_code, 0));
                }
                // bound (sticky) pairs: input release carries the bound output,
                // unless an active held combo still needs that output mod down
                let in_combo = |bout: u16, state: &DeviceState| -> bool {
                    state
                        .held_combo
                        .as_ref()
                        .map(|h| h.out_pressed.contains(&bout))
                        .unwrap_or(false)
                };
                let mut released_bound = Vec::new();
                for (bin, bout) in state.bound.clone() {
                    if bin == act.code && !in_combo(bout, state) {
                        released_bound.push(bout);
                        outv.push(Out::Key(bout, 0));
                    }
                }
                state
                    .bound
                    .retain(|b| !(b.0 == act.code && released_bound.contains(&b.1)));
                if !outv.is_empty() {
                    outv.push(Out::Sync);
                }
                outv
            }
        };
    }

    // ---- non-modifier ----
    match act.value {
        1 => {
            // a key press while a combo is held: teardown then proceed
            let teardown = state.stop_combo();
            let mut outv = teardown; // (rare path; keeps output sane)
            state.pending_ignored = None;

            let held_outs = state.held_input_outs(); // match pool: input-held, incl. auto_released (C1)
            let matched = find_matching_rule(rules, ctx, app, &held_outs, out_code);

            match matched.map(|r| (&r.output, r.sticky, r.id.as_str(), r)) {
                Some((OutputSel::Ignore, _, r_id, r)) => {
                    // swallow + release own output mods (they stay auto-released
                    // so the later physical release is silent)
                    state.pending_ignored = Some(out_code);
                    tracing::debug!(rule = r_id, "IGNORE");
                    for m in &r.input.mods {
                        if held_outs.contains(m) {
                            outv.push(Out::Key(*m, 0));
                            state.mark_auto_released(*m);
                        }
                    }
                    outv.push(Out::Sync);
                    outv
                }
                Some((OutputSel::Combo(c), is_sticky, r_id2, rule)) => {
                    tracing::debug!(rule = r_id2, sticky = is_sticky, "MATCH");
                    // release "own" output mods that are PRESSED but absent
                    // from the output combo (auto_released stay untouched —
                    // they were already released and must NOT emit again)
                    let held_outs_now = state.held.clone();
                    let outs_held: Vec<u16> = held_outs_now
                        .iter()
                        .filter(|k| !state.auto_released.contains(&k.out_code))
                        .map(|k| k.out_code)
                        .collect();
                    for om in &outs_held {
                        if !c.mods.contains(om) {
                            outv.push(Out::Key(*om, 0));
                            state.mark_auto_released(*om);
                        }
                    }
                    let mut pressed = Vec::new();
                    for m in &c.mods {
                        // already-bound sticky output is still DOWN (its input
                        // mod owns it); skip re-press, keep bind (C1 fix)
                        if state.bound.iter().any(|(_b, o)| o == m) {
                            continue;
                        }
                        // sticky binding: bind the input modifier that produced
                        // (or holds) this output mod, so its release carries it
                        let binder_in = held_outs_now
                            .iter()
                            .find(|k| {
                                k.out_code == *m && !state.auto_released.contains(&k.out_code)
                            })
                            .map(|k| k.in_code);
                        if let Some(kin) = binder_in {
                            if is_sticky && !state.bound.contains(&(kin, *m)) {
                                state.bound.push((kin, *m));
                            }
                            continue; // already down
                        }
                        if pressed.contains(m) {
                            continue;
                        }
                        outv.push(Out::Key(*m, 1));
                        pressed.push(*m);
                        if is_sticky {
                            // fresh-pressed output mod binds to the input mod
                            // that started the combo (auto_sticky semantics)
                            let first_in = rule.input.mods.first().and_then(|first| {
                                state
                                    .held
                                    .iter()
                                    .find(|k| k.out_code == *first)
                                    .map(|k| k.in_code)
                            });
                            if let Some(first_in) = first_in
                                && !state.bound.contains(&(first_in, *m))
                            {
                                state.bound.push((first_in, *m));
                            }
                        }
                    }
                    // press the RULE's output key (may differ from the input key,
                    // e.g. Cmd+Q -> Alt+F4). The release matches on key_in and
                    // tears down out_key.
                    let out_key = c.key.unwrap_or(out_code);
                    outv.push(Out::Key(out_key, 1));
                    outv.push(Out::Sync);
                    let filtered_pressed: Vec<u16> = pressed
                        .into_iter()
                        .filter(|m| !state.bound.iter().any(|(_, o)| o == m))
                        .collect();
                    state.held_combo = Some(HeldCombo {
                        key_in: out_code,
                        out_key,
                        out: c.clone(),
                        out_pressed: filtered_pressed,
                    });
                    outv
                }
                Some((OutputSel::Seq(seq_combos), ..)) => {
                    // release held/pressed output mods to keep the sequence clean
                    let held_outs_now: Vec<u16> = state.held.iter().map(|k| k.out_code).collect();
                    for om in &held_outs_now {
                        if !state.auto_released.contains(om) {
                            outv.push(Out::Key(*om, 0));
                            state.mark_auto_released(*om);
                        }
                    }
                    outv.extend(emit_seq(seq_combos));
                    outv.push(Out::Sync);
                    state.last_seq = Some(SeqState {
                        in_code: out_code,
                        seq: seq_combos.clone(),
                    });
                    outv
                }
                None => {
                    // resume auto-released mods, then emit the key. Only resume
                    // outputs that still have a physically-held owner: an
                    // ownerless entry means the output is already up, and
                    // re-pressing it would latch a modifier nothing can release.
                    let released = std::mem::take(&mut state.auto_released);
                    let resume: Vec<u16> = released
                        .into_iter()
                        .filter(|m| state.held.iter().any(|k| k.out_code == *m))
                        .collect();
                    for m in resume {
                        outv.push(Out::Key(m, 1));
                    }
                    outv.push(Out::Key(out_code, 1));
                    outv.push(Out::Sync);
                    outv
                }
            }
        }
        _ => {
            // a swallowed key's release is swallowed too
            if state.pending_ignored == Some(out_code) {
                state.pending_ignored = None;
                return vec![];
            }
            state.pending_ignored = None;
            if let Some(h) = &state.held_combo
                && h.key_in == out_code
            {
                let tail = state.stop_combo();
                return tail;
            }
            vec![Out::Key(out_code, 0), Out::Sync]
        }
    }
}

/// App-scoped rules only fire when the focus report's resourceClass/name
/// contains any of their tokens (case-insensitive). None report → never.
fn matches_app(apps: &Option<Vec<String>>, app: Option<&str>) -> bool {
    let Some(list) = apps else { return true };
    let Some(app) = app else { return false };
    let hay = app.to_lowercase();
    list.iter().any(|t| hay.contains(&t.to_lowercase()))
}

/// Emit a Seq output: for each combo — mods down, key down/up, mods up.
/// Transient by design; caller handles autorepeat replay + own-mod release.
fn emit_seq(seq: &[Combo]) -> Vec<Out> {
    let mut outv = Vec::new();
    for c in seq {
        for m in &c.mods {
            outv.push(Out::Key(*m, 1));
        }
        if let Some(k) = c.key {
            outv.push(Out::Key(k, 1));
            outv.push(Out::Key(k, 0));
        }
        for m in c.mods.iter().rev() {
            outv.push(Out::Key(*m, 0));
        }
        outv.push(Out::Sync);
    }
    outv
}

fn matches_combo(input: &Combo, held_outs: &[u16], key: u16) -> bool {
    input.key == Some(key) && input.mods.iter().all(|m| held_outs.contains(m))
}

fn rule_matches(rule: &Rule, ctx: Ctx, app: Option<&str>, held_outs: &[u16], key: u16) -> bool {
    rule.context == ctx
        && matches_app(&rule.apps, app)
        && matches_combo(&rule.input, held_outs, key)
}

/// Resolve a key press to one rule.
///
/// User rules keep their documented first-match-wins priority. Built-ins are
/// resolved most-specific-first (app-scoped, then more modifiers) so a generic
/// rule such as Cmd+` cannot shadow VSCode's app-scoped rule, and Cmd+Tab
/// cannot shadow Cmd+Shift+Tab.
fn find_matching_rule<'a>(
    rules: &'a RuleSet,
    ctx: Ctx,
    app: Option<&str>,
    held_outs: &[u16],
    key: u16,
) -> Option<&'a Rule> {
    for rule in rules.rules.iter().filter(|r| !r.builtin) {
        if rule_matches(rule, ctx, app, held_outs, key) {
            return Some(rule);
        }
    }

    let mut best: Option<&Rule> = None;
    let mut best_score = (0usize, 0usize);
    for rule in rules.rules.iter().filter(|r| r.builtin) {
        if !rule_matches(rule, ctx, app, held_outs, key) {
            continue;
        }
        // App scoping is the strongest discriminator; within the same scope,
        // the rule requiring more modifiers is the more specific one. Ties
        // keep insertion order (stable first-match behaviour).
        let score = (usize::from(rule.apps.is_some()), rule.input.mods.len());
        if best.is_none() || score > best_score {
            best = Some(rule);
            best_score = score;
        }
    }
    best
}

/// Release every pressed output key/canonical mod (termination path).
pub fn shutdown(state: &mut DeviceState) -> Vec<Out> {
    let mut outv = state.stop_combo();
    let mut released: Vec<u16> = Vec::new();
    for k in state.held.iter() {
        if state.auto_released.contains(&k.out_code) || released.contains(&k.out_code) {
            continue;
        }
        outv.push(Out::Key(k.out_code, 0));
        released.push(k.out_code);
    }
    for b in std::mem::take(&mut state.bound) {
        if released.contains(&b.1) {
            continue;
        }
        outv.push(Out::Key(b.1, 0));
        released.push(b.1);
    }
    for d in std::mem::take(&mut state.down_keys) {
        if released.contains(&d) {
            continue;
        }
        outv.push(Out::Key(d, 0));
        released.push(d);
    }
    outv.push(Out::ReleaseAll);
    state.auto_released.clear();
    state.held.clear();
    outv
}

/// Last-resort repair for a device the kernel reports as fully idle: every
/// key the engine still believes is down must come back up.
///
/// The daemon only calls this after the device has delivered no events for
/// `RECONCILE_QUIET` and EVIOCGKEY has returned an empty, unchanged key set
/// across several consecutive samples — i.e. no key event can be in flight
/// in the reader, the channel, or the uinput sink. Routing through `shutdown`
/// keeps the usual termination semantics (combo teardown, auto-released mods,
/// bound pairs, down_keys), so this cannot invent a release for a live key.
pub fn reconcile_idle(state: &mut DeviceState) -> Vec<Out> {
    let outv = shutdown(state);
    // Sequence memory must not survive the repair: a stale `last_seq` would
    // replay a transform on the next kernel autorepeat of that key.
    state.pending_ignored = None;
    state.last_seq = None;
    outv
}

/// Public entry: drops kernel-autorepeat events, tracks pressed output keys.
#[allow(clippy::too_many_arguments)]
pub fn apply(
    state: &mut DeviceState,
    act: Act,
    kb: Kb,
    swap_caps: bool,
    ctx: Ctx,
    rules: &RuleSet,
    app: Option<&str>,
) -> Vec<Out> {
    if act.value == 2 {
        // kernel autorepeat — compositor drives repeat for held output keys
        // (spec §8); but Seq outputs can't "hold": replay the sequence instead
        if let Some(seq_state) = &state.last_seq
            && seq_state.in_code == act.code
        {
            return emit_seq(&seq_state.seq);
        }
        return vec![];
    }
    let outv = process_inner(state, act, kb, swap_caps, ctx, rules, app);
    for out in &outv {
        match out {
            Out::Key(c, 1) => {
                if !state.down_keys.contains(c) {
                    state.down_keys.push(*c);
                }
            }
            Out::Key(c, 0) => {
                if let Some(pos) = state.down_keys.iter().position(|d| d == c) {
                    state.down_keys.remove(pos);
                }
            }
            _ => {}
        }
    }
    outv
}

/// Release the active held combo's key (context-switch path). Sticky bound
/// output mods are NOT touched here — their owning input will release them.
pub fn release_held(state: &mut DeviceState) -> Vec<Out> {
    let Some(h) = state.held_combo.take() else {
        return vec![];
    };
    let mut outv = vec![Out::Key(h.out_key, 0)];
    for m in h.out_pressed {
        if state.bound.iter().any(|(_, o)| o == &m) {
            continue; // bound mod released by its input owner
        }
        outv.push(Out::Key(m, 0));
        // Only mark auto_released when a physically-held input owns this output
        // (same rule stop_combo already follows). A mod the rule pressed itself
        // (e.g. terminal Cmd+C -> Ctrl+Shift) has no physical owner: nothing
        // would ever clear the entry, and the next passthrough press would
        // re-press a key that is already up — a latched modifier.
        if state.held.iter().any(|k| k.out_code == m) {
            state.mark_auto_released(m);
        }
    }
    // This path emits without going through `apply`, so keep down_keys in sync.
    for out in &outv {
        if let Out::Key(code, 0) = out
            && let Some(pos) = state.down_keys.iter().position(|d| d == code)
        {
            state.down_keys.remove(pos);
        }
    }
    outv.push(Out::Sync);
    outv
}

#[cfg(test)]
mod tests;
