//! Engine scenario tests (Task 2 of the core plan + later additions).
//! Pure: no evdev, no uinput — events in, commands out.

use super::{DeviceState, apply, shutdown};
use crate::types::{Act, Combo, Ctx, Kb, Out, OutputSel, Rule, RuleSet};

fn act(code: u16, value: i32) -> Act {
    Act { code, value }
}

fn combo(mods: &[u16], key: Option<u16>) -> Combo {
    Combo {
        mods: mods.to_vec(),
        key,
    }
}

/// Drive acts through a fresh state, collecting all Out commands.
fn drive(kb: Kb, swap: bool, ctx: Ctx, rules: &RuleSet, acts: &[Act]) -> Vec<super::Out> {
    drive_app(kb, swap, ctx, None, rules, acts)
}

fn drive_app(
    kb: Kb,
    swap: bool,
    ctx: Ctx,
    app: Option<&str>,
    rules: &RuleSet,
    acts: &[Act],
) -> Vec<super::Out> {
    let mut st = DeviceState::default();
    let mut out = Vec::new();
    for a in acts {
        out.extend(apply(&mut st, *a, kb, swap, ctx, rules, app));
    }
    out
}

#[test]
fn shutdown_releases_tracked_and_ends_with_release_all() {
    let mut st = DeviceState::default();
    // hold cmd (physical 56), press+hold Z
    apply(
        &mut st,
        act(56, 1),
        Kb::Windows,
        true,
        Ctx::Gui,
        &RuleSet::default(),
        None,
    );
    apply(
        &mut st,
        act(44, 1),
        Kb::Windows,
        true,
        Ctx::Gui,
        &RuleSet::default(),
        None,
    );
    let out = shutdown(&mut st);
    assert!(out.contains(&Out::Key(44, 0)), "held combo key released");
    assert!(out.contains(&Out::Key(97, 0)), "held output mod released");
    assert!(matches!(out.last(), Some(Out::ReleaseAll)));
}

fn rule_set(rules: Vec<Rule>) -> RuleSet {
    RuleSet { rules }
}

// ---- S1: passthrough_ctrl_space (Global Constraint: never intercepted) ----
#[test]
fn passthrough_ctrl_space() {
    // physical Caps (58) = the user's real Ctrl; combos with Space must fly
    // through as LEFT_CTRL(29)+SPACE(57) in every kbtype and context.
    let acts = [act(58, 1), act(57, 1), act(57, 0), act(58, 0)];
    let expected = [
        super::Out::Key(29, 1),
        super::Out::Sync,
        super::Out::Key(57, 1),
        super::Out::Sync,
        super::Out::Key(57, 0),
        super::Out::Sync,
        super::Out::Key(29, 0),
        super::Out::Sync,
    ];
    for kb in [Kb::Windows, Kb::Apple] {
        for ctx in [Ctx::Gui, Ctx::Terminal] {
            let got = drive(kb, true, ctx, &RuleSet::default(), &acts);
            assert_eq!(
                got, expected,
                "kbtype={kb:?} ctx={ctx:?} — Ctrl+Space must pass through"
            );
        }
    }
}

// ---- S2: swap_caps_base (windows: caps->lctrl, lctrl->caps, cmd->r_ctrl) ----
#[test]
fn swap_caps_base_windows() {
    let kb = Kb::Windows;
    let rs = rule_set(Vec::new());
    // physical 左Ctrl (29) pressed => output is CAPSLOCK (58)
    let got = drive(kb, true, Ctx::Gui, &rs, &[act(29, 1)]);
    assert_eq!(got.len(), 2, "one Key + one Sync");
    assert!(got.contains(&super::Out::Key(58, 1)));
    // physical Caps (58) => output LEFT_CTRL (29)
    let got = drive(kb, true, Ctx::Gui, &rs, &[act(58, 1)]);
    assert!(got.contains(&super::Out::Key(29, 1)));
    // physical 左Alt (56) = Cmd => output RIGHT_CTRL (97)
    let got = drive(kb, true, Ctx::Gui, &rs, &[act(56, 1)]);
    assert!(got.contains(&super::Out::Key(97, 1)));
    // physical 左Win (125) = Opt => output LEFT_ALT (56)
    let got = drive(kb, true, Ctx::Gui, &rs, &[act(125, 1)]);
    assert!(got.contains(&super::Out::Key(56, 1)));
}

#[test]
fn swap_caps_base_apple() {
    let kb = Kb::Apple;
    let rs = rule_set(Vec::new());
    let got = drive(kb, true, Ctx::Gui, &rs, &[act(58, 1)]);
    assert!(got.contains(&super::Out::Key(29, 1)));
    // Apple: physical 左Meta(125)=Cmd => RIGHT_CTRL(97)
    let got = drive(kb, true, Ctx::Gui, &rs, &[act(125, 1)]);
    assert!(got.contains(&super::Out::Key(97, 1)));
    // Apple: physical 左Alt(56)=Opt => passthrough LEFT_ALT(56)
    let got = drive(kb, true, Ctx::Gui, &rs, &[act(56, 1)]);
    assert!(got.contains(&super::Out::Key(56, 1)));
}

// ---- S3: repeats (value==2) dropped globally ----
#[test]
fn repeats_dropped() {
    for kb in [Kb::Windows, Kb::Apple] {
        let got = {
            let mut st = DeviceState::default();
            apply(
                &mut st,
                act(57, 2), // space repeat
                kb,
                true,
                Ctx::Gui,
                &RuleSet::default(),
                None,
            )
        };
        assert!(got.is_empty(), "value=2 events must vanish");
        let got = {
            let mut st = DeviceState::default();
            apply(
                &mut st,
                act(58, 2), // caps repeat
                kb,
                true,
                Ctx::Gui,
                &RuleSet::default(),
                None,
            )
        };
        assert!(got.is_empty(), "modifier repeats must vanish too");
    }
}

// ---- S4: combo rewrite (GUI letter family via modmap-held output mods) ----
#[test]
fn gui_family_rewrite_shows_option_scan() {
    // cmd+Z → ctrl+Z: rule input (held R_CTRL=97 from cmd, key Z=44) simply
    // flows through the modmap: the exercised path is that held cmd yields
    // R_CTRL on output and the letter key re-emits unchanged.
    let acts = [
        act(56, 1), // physical lalt (cmd) down -> R_CTRL down
        act(44, 1), // Z down
        act(44, 0), // Z up
        act(56, 0), // cmd up
    ];
    let expected = [
        super::Out::Key(97, 1),
        super::Out::Sync,
        super::Out::Key(44, 1),
        super::Out::Sync,
        super::Out::Key(44, 0),
        super::Out::Sync,
        super::Out::Key(97, 0),
        super::Out::Sync,
    ];
    let got = drive(Kb::Windows, true, Ctx::Gui, &RuleSet::default(), &acts);
    assert_eq!(got, expected);
}

// ---- S5: Ignore swallows the key and releases own output mods ----
#[test]
fn ignore_swallows_and_releases() {
    // rule: R_CTRL(97) + H(35) -> Ignore
    let rs = rule_set(vec![Rule {
        id: "cmd_h".into(),
        builtin: true,
        sticky: false,
        context: Ctx::Gui,
        input: combo(&[97], Some(35)),
        apps: None,
        output: OutputSel::Ignore,
    }]);
    let acts = [
        act(56, 1), // cmd down -> R_CTRL(97) down
        act(35, 1), // H down  -> swallowed, 97 released
        act(35, 0), // H up    -> still nothing (already released cleanly)
        act(56, 0), // cmd up  -> nothing (97 no longer claimed)
    ];
    let got = drive(Kb::Windows, true, Ctx::Gui, &rs, &acts);
    // allowed stream: 97 down, H swallow w/ 97 release, then nothing further
    assert_eq!(
        got,
        vec![
            super::Out::Key(97, 1),
            super::Out::Sync,
            super::Out::Key(97, 0),
            super::Out::Sync,
        ],
        "Cmd+H must be swallowed (no Key(35,...)) and own mods released exactly once"
    );
    assert!(!got.contains(&super::Out::Key(35, 1)));
    assert!(!got.contains(&super::Out::Key(35, 0)));
}

// ---- S6: combo re-press after auto-release (resume semantics) ----
#[test]
fn resume_after_combo_release() {
    // cmd+X then cmd+Y while cmd held: after X release the output ctrl may be
    // released; Y press must re-establish it before the letter.
    let acts = [
        act(56, 1), // cmd down -> 97 down
        act(45, 1), // X down  (no rule: passthrough w/ held 97)
        act(45, 0), // X up
        act(44, 1), // Z down
        act(44, 0),
        act(56, 0), // cmd up
    ];
    let got = drive(Kb::Windows, true, Ctx::Gui, &RuleSet::default(), &acts);
    // find index of last 45 release and first 44 press: between them nothing,
    // and 44 press must be preceded by 97 press (re-resume) repeating.
    let mut saw_after_x = Vec::new();
    let mut it = got.iter().peekable();
    for ev in got.iter() {
        if let super::Out::Key(45, 0) = ev {
            break; // stop after X release
        }
        saw_after_x.push(*ev);
        let _ = it.next();
    }
    // collect stream between X-release and Z-press
    let mut z_press_idx = got
        .iter()
        .position(|e| matches!(e, super::Out::Key(44, 1)))
        .expect("Z press present");
    let x_rel_idx = got
        .iter()
        .position(|e| matches!(e, super::Out::Key(45, 0)))
        .expect("X release present");
    let between = &got[x_rel_idx + 1..z_press_idx];
    // ??? — passthrough semantics may keep 97 down (never released) instead of
    // auto-release — either way Z press while cmd held must see ctrl held.
    // The contract we pin here: Z press event is present and 97 has been
    // re-asserted if it was dropped between X and Z.
    let _ = between; // inspected by explicit second check below
    z_press_idx += 0;
    // passthrough must NOT have auto-released 97 between X and Z:
    assert!(
        !got[x_rel_idx..z_press_idx]
            .iter()
            .any(|e| matches!(e, super::Out::Key(97, 0))),
        "passthrough keeps held mods down — no spurious 97 release between keys"
    );
}

// ---- S7: held combo output shape with a simple rewrite rule ----
#[test]
fn combo_rule_stream_shape() {
    // rule: R_CTRL(97)+C(46) -> output R_CTRL... only to verify held-mod
    // dedup: output mods that are already pressed are not re-pressed.
    let rs = rule_set(vec![Rule {
        id: "keep_c".into(),
        builtin: false,
        sticky: false,
        context: Ctx::Gui,
        input: combo(&[97], Some(46)),
        apps: None,
        output: OutputSel::Combo(combo(&[97], Some(46))),
    }]);
    let acts = [
        act(56, 1), // cmd -> 97
        act(46, 1), // C down: output combo mods [97] already held -> only Key(46,1)
        act(46, 0),
        act(56, 0),
    ];
    let got = drive(Kb::Windows, true, Ctx::Gui, &rs, &acts);
    // must NOT contain a second 97 press on C press
    let press97: Vec<_> = got
        .iter()
        .filter(|e| matches!(e, super::Out::Key(97, 1)))
        .collect();
    assert_eq!(press97.len(), 1, "R_CTRL pressed exactly once");
    let press_c = got
        .iter()
        .filter(|e| matches!(e, super::Out::Key(46, 1)))
        .count();
    assert_eq!(press_c, 1);
}

// ---- T5: terminal family via the real compiled table ----
#[test]
fn term_cmd_c_yields_ctrl_shift_c() {
    let cfg = crate::map::config::Config::parse_toml("").expect("default config");
    let rules = crate::map::compile(Kb::Windows, Ctx::Terminal, &cfg);
    let acts = [
        act(56, 1), // physical lalt (cmd) down
        act(46, 1), // C down
        act(46, 0),
        act(56, 0),
    ];
    let got = drive(Kb::Windows, true, Ctx::Terminal, &rules, &acts);
    // stream shape: R_CTRL down, LSHIFT down, C down, C up, LSHIFT up, R_CTRL up
    let shift_before_c = got
        .iter()
        .take_while(|e| !(matches!(e, Out::Key(46, 1))))
        .any(|e| matches!(e, Out::Key(42, 1)));
    let shift_after_c = got
        .iter()
        .skip_while(|e| !matches!(e, Out::Key(46, 0)))
        .any(|e| matches!(e, Out::Key(42, 0)));
    assert!(shift_before_c, "SHIFT must be pressed before C");
    assert!(shift_after_c, "SHIFT must be released after C");
    assert!(
        got.iter().any(|e| matches!(e, Out::Key(42, 1))),
        "ctrl+shift present"
    );
}

#[test]
fn passthrough_ctrl_space_every_context_and_kb() {
    // full-matrix reinforcement of the S1 contract with the REAL tables
    let cfg = crate::map::config::Config::parse_toml("").expect("default config");
    let acts = [act(58, 1), act(57, 1), act(57, 0), act(58, 0)];
    let expected_keys: Vec<(u16, i32)> = vec![(29, 1), (57, 1), (57, 0), (29, 0)];
    for kb in [Kb::Windows, Kb::Apple] {
        for ctx in [Ctx::Gui, Ctx::Terminal] {
            let got = drive(kb, true, ctx, &crate::map::compile(kb, ctx, &cfg), &acts);
            let keys: Vec<(u16, i32)> = got
                .iter()
                .filter_map(|o| match o {
                    Out::Key(c, v) => Some((*c, *v)),
                    _ => None,
                })
                .collect();
            assert_eq!(keys, expected_keys, "kb={kb:?} ctx={ctx:?}");
        }
    }
}

#[test]
fn active_ctx_resolution() {
    use crate::engine::active_ctx;
    assert_eq!(
        active_ctx(Some(Ctx::Terminal), Some(Ctx::Gui)),
        Ctx::Terminal,
        "explicit user override wins"
    );
    assert_eq!(
        active_ctx(None, Some(Ctx::Terminal)),
        Ctx::Terminal,
        "adapter report"
    );
    assert_eq!(
        active_ctx(None, None),
        Ctx::Gui,
        "desktop==GUI default (spec §8)"
    );
    assert_eq!(active_ctx(Some(Ctx::Gui), None), Ctx::Gui);
}

// ---- T6: sticky bind — Cmd+Tab must cycle forward per tap ----
#[test]
fn tab_cycle_sticky() {
    let cfg = crate::map::config::Config::parse_toml("").expect("default config");
    let rules = crate::map::compile(Kb::Windows, Ctx::Gui, &cfg);
    let acts = [
        act(56, 1), // cmd down -> R_CTRL 97 down
        act(15, 1), // TAB down  -> own mod 97 released; ALT 56 stays for cycle
        act(15, 0), // TAB up    -> ALT must REMAIN down (sticky)
        act(15, 1), // TAB down  -> just TAB (no ALT re-press)
        act(15, 0), // TAB up
        act(56, 0), // cmd up    -> ALT released exactly once now
    ];
    let got = drive(Kb::Windows, true, Ctx::Gui, &rules, &acts);
    let pos_check = |cond: &dyn Fn(&Out) -> bool, from: usize, to: usize| -> bool {
        got[from..to].iter().any(cond)
    };
    let first_tab_up = got
        .iter()
        .position(|e| matches!(e, Out::Key(15, 0)))
        .unwrap();
    let second_tab_down = got
        .iter()
        .rposition(|e| matches!(e, Out::Key(15, 1)))
        .unwrap();
    assert!(
        second_tab_down > first_tab_up,
        "two-cycle order: taps alternate down/up"
    );
    assert!(
        !pos_check(
            &|e| matches!(e, Out::Key(56, 0)),
            first_tab_up,
            second_tab_down
        ),
        "ALT must stay held between TAB taps (sticky bind)"
    );
    // forward cycle per tap: two TAB presses, each with 15 down
    assert_eq!(
        got.iter().filter(|e| matches!(e, Out::Key(15, 1))).count(),
        2
    );
    // R_CTRL(97) released when ALT took over (no Ctrl+Alt+Tab to apps)
    let tab_press_1 = got
        .iter()
        .position(|e| matches!(e, Out::Key(15, 1)))
        .unwrap();
    assert!(
        got[..tab_press_1]
            .iter()
            .any(|e| matches!(e, Out::Key(97, 0)))
    );
    // ALT released exactly once, after cmd release
    assert_eq!(
        got.iter().filter(|e| matches!(e, Out::Key(56, 0))).count(),
        1
    );
    // second tab tap must NOT re-press R_CTRL (that would be Ctrl+Tab)
    assert!(
        !pos_check(
            &|e| matches!(e, Out::Key(97, 1)),
            first_tab_up,
            second_tab_down
        ),
        "2nd tab tap must NOT synthesize Ctrl+Tab (C1)"
    );
    // and after the whole run, exactly one R_CTRL press (at cmd down) — no res on repeat taps
    assert_eq!(
        got.iter().filter(|e| matches!(e, Out::Key(97, 1))).count(),
        1
    );
}

#[test]
fn double_tap_cmd_space_never_makes_ctrl_space() {
    // C1 regression pin: 2nd Cmd+Space press must not synthesize Ctrl+Space
    let cfg = crate::map::config::Config::parse_toml("").expect("default config");
    let rules = crate::map::compile(Kb::Windows, Ctx::Gui, &cfg);
    let acts = [
        act(56, 1), // cmd -> 97
        act(57, 1),
        act(57, 0), // Space tap ok
        act(57, 1),
        act(57, 0), // 2nd tap
        act(56, 0),
    ];
    let got = drive(Kb::Windows, true, Ctx::Gui, &rules, &acts);
    for w in got.windows(2) {
        assert!(
            !(matches!(w[0], Out::Key(97, 1)) && matches!(w[1], Out::Key(57, 1))),
            "Ctrl+Space synthesized! (C1 regression)"
        );
    }
    // strong assertion: no 97 press at all except at cmd down
    assert_eq!(
        got.iter().filter(|e| matches!(e, Out::Key(97, 1))).count(),
        1,
        "R_CTRL never re-pressed on repeat taps"
    );
    // and every space tap produced exactly one space press
    assert_eq!(
        got.iter().filter(|e| matches!(e, Out::Key(57, 1))).count(),
        2
    );
}

// ---- T6: release_held keeps sticky bound mods (context-switch path) ----
#[test]
fn release_held_keeps_bound_sticky_releases_combo_key() {
    let cfg = crate::map::config::Config::parse_toml("").expect("default config");
    let rules = crate::map::compile(Kb::Windows, Ctx::Gui, &cfg);
    let mut st = DeviceState::default();
    apply(
        &mut st,
        act(56, 1),
        Kb::Windows,
        true,
        Ctx::Gui,
        &rules,
        None,
    );
    apply(
        &mut st,
        act(15, 1),
        Kb::Windows,
        true,
        Ctx::Gui,
        &rules,
        None,
    );
    let out = super::release_held(&mut st);
    assert!(out.contains(&Out::Key(15, 0)), "combo key released");
    assert!(
        !out.iter().any(|e| matches!(e, Out::Key(56, 0))),
        "bound sticky mod untouched by release_held"
    );
    assert!(
        st.down_keys.contains(&56),
        "bound sticky mod must stay tracked as down: {:?}",
        st.down_keys
    );
    // later cmd release still releases the bound output
    let out2 = apply(
        &mut st,
        act(56, 0),
        Kb::Windows,
        true,
        Ctx::Gui,
        &rules,
        None,
    );
    assert!(
        out2.iter().any(|e| matches!(e, Out::Key(56, 0))),
        "bound mod released on input release"
    );
}

// ---- T6: teardown on non-sticky combos releases output mods with the key ----
#[test]
fn teardown_releases() {
    let cfg = crate::map::config::Config::parse_toml("").expect("default config");
    let rules = crate::map::compile(Kb::Windows, Ctx::Terminal, &cfg);
    let acts = [
        act(56, 1), // cmd -> 97
        act(46, 1), // C: ctrl+shift+c — shift(42) pressed fresh (own released? 97 kept: in combo)
        act(46, 0), // C release -> shift released, ctrl released (non-sticky)
        act(56, 0),
    ];
    let got = drive(Kb::Windows, true, Ctx::Terminal, &rules, &acts);
    let c_up = got
        .iter()
        .position(|e| matches!(e, Out::Key(46, 0)))
        .unwrap();
    let after = &got[c_up..];
    assert!(
        after.iter().any(|e| matches!(e, Out::Key(42, 0))),
        "shift released after key"
    );
    assert!(
        after.iter().any(|e| matches!(e, Out::Key(29, 0))),
        "fresh-pinned L_CTRL released at combo end"
    );
    // own mod (R_CTRL) was already released at combo START (Toshy own-mod rules)
    // and cmd release emits nothing more for 97 (already handled at combo start)
    assert!(
        !after.iter().any(|e| matches!(e, Out::Key(97, 0))),
        "no duplicate R_CTRL release trusted to auto_released bookkeeping"
    );
    assert!(
        got.iter().filter(|e| matches!(e, Out::Key(97, 0))).count() == 1,
        "R_CTRL released exactly once overall"
    );
}

// ---- C2 regression: default config reaches Terminal for konsole ----
#[test]
fn default_config_terminal_classes_reach_terminal_ctx() {
    use crate::adapters::{WindowReport, is_terminal};
    let cfg = crate::map::config::Config::parse_toml("").expect("empty TOML = full defaults");
    assert!(
        !cfg.targets.terminal_classes.is_empty(),
        "Targets::default must carry the spec §3.2 list"
    );
    let konsole = WindowReport {
        caption: "zsh".into(),
        resource_class: "org.kde.Konsole".into(),
        resource_name: "zsh".into(),
    };
    assert!(is_terminal(&konsole, &cfg.targets.terminal_classes));
    // engine path: with ctx=Terminal resolved from that report, cmd+c is shift-protected
    let rules = crate::map::compile(Kb::Windows, Ctx::Terminal, &cfg);
    let mut st = DeviceState::default();
    let _ = apply(
        &mut st,
        act(56, 1),
        Kb::Windows,
        true,
        Ctx::Terminal,
        &rules,
        None,
    );
    let out = apply(
        &mut st,
        act(46, 1),
        Kb::Windows,
        true,
        Ctx::Terminal,
        &rules,
        None,
    );
    assert!(
        out.iter().any(|e| matches!(e, Out::Key(42, 1))),
        "shift must be synthesized in terminal ctx (SIGINT protection)"
    );
}

// ---- T10: per-app rules + Seq output (VSCode hybrid feature) ----
#[test]
fn app_scoped_rules_only_match_matching_app() {
    let rules = RuleSet {
        rules: vec![Rule {
            id: "vsc_grave".into(),
            builtin: true,
            sticky: false,
            context: Ctx::Gui,
            input: combo(&[97], Some(41)),
            apps: Some(vec!["code".into(), "vscodium".into()]),
            output: OutputSel::Combo(combo(&[29], Some(41))),
        }],
    };
    let got = drive_app(
        Kb::Windows,
        true,
        Ctx::Gui,
        Some("firefox"),
        &rules,
        &[act(56, 1), act(41, 1), act(41, 0), act(56, 0)],
    );
    assert!(
        !got.iter().any(|e| matches!(e, Out::Key(29, 1))),
        "firefox must not get ctrl+grave"
    );
    let got = drive_app(
        Kb::Windows,
        true,
        Ctx::Gui,
        Some("code"),
        &rules,
        &[act(56, 1), act(41, 1), act(41, 0), act(56, 0)],
    );
    assert!(
        got.iter().any(|e| matches!(e, Out::Key(29, 1))),
        "vscode gets ctrl+grave"
    );
    let got = drive_app(
        Kb::Windows,
        true,
        Ctx::Gui,
        Some("Code - Insiders"),
        &rules,
        &[act(56, 1), act(41, 1)],
    );
    assert!(got.iter().any(|e| matches!(e, Out::Key(29, 1))));
}

#[test]
fn seq_output_emits_and_replays() {
    let seq = vec![combo(&[97], Some(75)), combo(&[29], Some(105))];
    let rules = RuleSet {
        rules: vec![Rule {
            id: "vsc_wordwise_left".into(),
            builtin: true,
            sticky: false,
            context: Ctx::Gui,
            input: combo(&[97], Some(105)),
            apps: Some(vec!["code".into()]),
            output: OutputSel::Seq(seq),
        }],
    };
    let mut st = DeviceState::default();
    let got: Vec<Out> = super::apply(
        &mut st,
        act(56, 1),
        Kb::Windows,
        true,
        Ctx::Gui,
        &rules,
        Some("code"),
    );
    assert!(got.contains(&Out::Key(97, 1)));
    let got: Vec<Out> = super::apply(
        &mut st,
        act(105, 1),
        Kb::Windows,
        true,
        Ctx::Gui,
        &rules,
        Some("code"),
    );
    let pressed = got.iter().filter(|e| matches!(e, Out::Key(_, 1))).count();
    assert!(
        got.contains(&Out::Key(97, 0)),
        "own mod released before sequence"
    );
    assert!(got.contains(&Out::Key(105, 1)), "wordwise output emitted");
    assert!(pressed >= 4);
    let got2: Vec<Out> = super::apply(
        &mut st,
        act(105, 2),
        Kb::Windows,
        true,
        Ctx::Gui,
        &rules,
        Some("code"),
    );
    assert!(got2.contains(&Out::Key(105, 1)), "repeat replays sequence");
    let got3: Vec<Out> = super::apply(
        &mut st,
        act(30, 1),
        Kb::Windows,
        true,
        Ctx::Gui,
        &rules,
        Some("code"),
    );
    assert!(got3.contains(&Out::Key(30, 1)));
    let got4: Vec<Out> = super::apply(
        &mut st,
        act(30, 2),
        Kb::Windows,
        true,
        Ctx::Gui,
        &rules,
        Some("code"),
    );
    assert!(got4.is_empty(), "plain repeats dropped");
}

// ---- regression: combo output must press the RULE's key, not the input key ----
#[test]
fn combo_output_key_differs_from_input() {
    // cmd+Q style: input R_CTRL(97)+Q(16) -> output L_ALT(56)+F4(62)
    let rules = RuleSet {
        rules: vec![Rule {
            id: "cmd_q".into(),
            builtin: true,
            sticky: false,
            context: Ctx::Gui,
            input: combo(&[97], Some(16)),
            apps: None,
            output: OutputSel::Combo(combo(&[56], Some(62))),
        }],
    };
    let acts = [act(56, 1), act(16, 1), act(16, 0), act(56, 0)];
    let got = drive(Kb::Windows, true, Ctx::Gui, &rules, &acts);
    assert!(
        got.contains(&Out::Key(62, 1)),
        "output must press F4 (rule key), got {got:?}"
    );
    assert!(
        got.contains(&Out::Key(62, 0)),
        "output must release F4 on input release, got {got:?}"
    );
    assert!(
        !got.iter().any(|e| matches!(e, Out::Key(16, 1))),
        "input key Q must NOT be forwarded when rule rewrites it, got {got:?}"
    );
    // release order: F4 up before ALT up
    let f4up = got
        .iter()
        .position(|e| matches!(e, Out::Key(62, 0)))
        .unwrap();
    let altup = got
        .iter()
        .position(|e| matches!(e, Out::Key(56, 0)))
        .unwrap();
    assert!(f4up < altup);
}

#[test]
fn shift_qualified_rule_matches() {
    let rules = rule_set(vec![Rule {
        id: "shift_rule".into(),
        builtin: true,
        sticky: false,
        context: Ctx::Gui,
        input: combo(&[97, 42], Some(15)),
        apps: None,
        output: OutputSel::Combo(combo(&[56, 42], Some(15))),
    }]);
    let got = drive(
        Kb::Windows,
        true,
        Ctx::Gui,
        &rules,
        &[act(56, 1), act(42, 1), act(15, 1)],
    );
    assert!(
        got.contains(&Out::Key(56, 1)),
        "rule with Shift in input.mods must match: {got:?}"
    );
}

#[test]
fn builtin_cmd_shift_tab_keeps_shift_held() {
    let cfg = crate::map::config::Config::parse_toml("").expect("default config");
    let rules = crate::map::compile(Kb::Windows, Ctx::Gui, &cfg);
    let got = drive(
        Kb::Windows,
        true,
        Ctx::Gui,
        &rules,
        &[
            act(56, 1), // Cmd -> R_CTRL
            act(42, 1), // Shift
            act(15, 1), // Tab
        ],
    );
    let tab = got
        .iter()
        .position(|e| matches!(e, Out::Key(15, 1)))
        .expect("tab pressed");
    assert!(got.contains(&Out::Key(56, 1)), "Alt must be held: {got:?}");
    assert!(
        !got[..tab].contains(&Out::Key(42, 0)),
        "Shift must stay held through Alt+Shift+Tab: {got:?}"
    );
}

#[test]
fn app_scoped_builtin_beats_generic_builtin() {
    let cfg = crate::map::config::Config::parse_toml("").expect("default config");
    let rules = crate::map::compile(Kb::Windows, Ctx::Gui, &cfg);
    let got = drive_app(
        Kb::Windows,
        true,
        Ctx::Gui,
        Some("code"),
        &rules,
        &[act(56, 1), act(41, 1)],
    );
    assert!(
        got.contains(&Out::Key(29, 1)),
        "VSCode Cmd+` must emit Ctrl+`: {got:?}"
    );
    assert!(
        !got.contains(&Out::Key(56, 1)),
        "generic Alt+` rule must not shadow the app-scoped rule: {got:?}"
    );
}

#[test]
fn generic_builtin_applies_outside_vscode() {
    let cfg = crate::map::config::Config::parse_toml("").expect("default config");
    let rules = crate::map::compile(Kb::Windows, Ctx::Gui, &cfg);
    let got = drive_app(
        Kb::Windows,
        true,
        Ctx::Gui,
        Some("firefox"),
        &rules,
        &[act(56, 1), act(41, 1)],
    );
    assert!(
        got.contains(&Out::Key(56, 1)),
        "outside VSCode Cmd+` stays Alt+`: {got:?}"
    );
    assert!(
        !got.contains(&Out::Key(29, 1)),
        "no Ctrl+` for Firefox: {got:?}"
    );
}

#[test]
fn release_held_releases_rule_output_key() {
    let rules = rule_set(vec![Rule {
        id: "cmd_q".into(),
        builtin: true,
        sticky: false,
        context: Ctx::Gui,
        input: combo(&[97], Some(16)),
        apps: None,
        output: OutputSel::Combo(combo(&[56], Some(62))),
    }]);
    let mut st = DeviceState::default();
    apply(
        &mut st,
        act(56, 1),
        Kb::Windows,
        true,
        Ctx::Gui,
        &rules,
        None,
    );
    apply(
        &mut st,
        act(16, 1),
        Kb::Windows,
        true,
        Ctx::Gui,
        &rules,
        None,
    );
    let out = super::release_held(&mut st);
    assert!(
        out.contains(&Out::Key(62, 0)),
        "context switch must release F4, not the input Q: {out:?}"
    );
    assert!(
        !out.contains(&Out::Key(16, 0)),
        "Q was never pressed: {out:?}"
    );
}

#[test]
fn user_rules_keep_priority_over_more_specific_builtins() {
    let rules = rule_set(vec![
        Rule {
            id: "user:cmd+shift+tab".into(),
            builtin: false,
            sticky: false,
            context: Ctx::Gui,
            input: combo(&[97, 42], Some(15)),
            apps: None,
            output: OutputSel::Ignore,
        },
        Rule {
            id: "cmd_shift_tab".into(),
            builtin: true,
            sticky: true,
            context: Ctx::Gui,
            input: combo(&[97, 42], Some(15)),
            apps: None,
            output: OutputSel::Combo(combo(&[56, 42], Some(15))),
        },
    ]);
    let got = drive(
        Kb::Windows,
        true,
        Ctx::Gui,
        &rules,
        &[act(56, 1), act(42, 1), act(15, 1)],
    );
    assert!(
        !got.iter().any(|e| matches!(e, Out::Key(15, 1))),
        "user Ignore rule must win over the built-in: {got:?}"
    );
}

// ---- regression: context switch during a non-sticky combo must not latch mods ----
#[test]
fn context_switch_does_not_leak_ownerless_output_mods() {
    let cfg = crate::map::config::Config::parse_toml("").expect("default config");
    let term = crate::map::compile(Kb::Windows, Ctx::Terminal, &cfg);
    let gui = crate::map::compile(Kb::Windows, Ctx::Gui, &cfg);
    let mut st = DeviceState::default();
    apply(
        &mut st,
        act(56, 1),
        Kb::Windows,
        true,
        Ctx::Terminal,
        &term,
        None,
    );
    let press = apply(
        &mut st,
        act(46, 1),
        Kb::Windows,
        true,
        Ctx::Terminal,
        &term,
        None,
    );
    assert!(press.contains(&Out::Key(29, 1)) && press.contains(&Out::Key(42, 1)));
    let sw = super::release_held(&mut st);
    assert!(sw.contains(&Out::Key(29, 0)) && sw.contains(&Out::Key(42, 0)));
    let _ = apply(
        &mut st,
        act(56, 0),
        Kb::Windows,
        true,
        Ctx::Terminal,
        &term,
        None,
    );
    let after = apply(&mut st, act(46, 1), Kb::Windows, true, Ctx::Gui, &gui, None);
    assert!(
        !after.contains(&Out::Key(29, 1)),
        "Ctrl re-pressed: {after:?}"
    );
    assert!(
        !after.contains(&Out::Key(42, 1)),
        "Shift re-pressed: {after:?}"
    );
    assert!(
        after.contains(&Out::Key(46, 1)),
        "passthrough key must still pass through: {after:?}"
    );
}

#[test]
fn release_held_clears_down_key_bookkeeping() {
    let cfg = crate::map::config::Config::parse_toml("").expect("default config");
    let term = crate::map::compile(Kb::Windows, Ctx::Terminal, &cfg);
    let mut st = DeviceState::default();
    apply(
        &mut st,
        act(56, 1),
        Kb::Windows,
        true,
        Ctx::Terminal,
        &term,
        None,
    );
    apply(
        &mut st,
        act(46, 1),
        Kb::Windows,
        true,
        Ctx::Terminal,
        &term,
        None,
    );
    let sw = super::release_held(&mut st);
    assert!(sw.contains(&Out::Key(46, 0)));
    assert!(
        !st.down_keys.contains(&46),
        "released combo key must leave down_keys: {:?}",
        st.down_keys
    );
    let _ = apply(
        &mut st,
        act(56, 0),
        Kb::Windows,
        true,
        Ctx::Terminal,
        &term,
        None,
    );
    assert!(
        !st.has_latched_state(),
        "stale state after full release: {st:?}"
    );
}

#[test]
fn real_modifier_release_is_not_suppressed_after_context_switch() {
    let cfg = crate::map::config::Config::parse_toml("").expect("default config");
    let term = crate::map::compile(Kb::Windows, Ctx::Terminal, &cfg);
    let gui = crate::map::compile(Kb::Windows, Ctx::Gui, &cfg);
    let mut st = DeviceState::default();
    apply(
        &mut st,
        act(56, 1),
        Kb::Windows,
        true,
        Ctx::Terminal,
        &term,
        None,
    );
    apply(
        &mut st,
        act(46, 1),
        Kb::Windows,
        true,
        Ctx::Terminal,
        &term,
        None,
    );
    let _ = super::release_held(&mut st);
    let _ = apply(
        &mut st,
        act(56, 0),
        Kb::Windows,
        true,
        Ctx::Terminal,
        &term,
        None,
    );
    let down = apply(&mut st, act(58, 1), Kb::Windows, true, Ctx::Gui, &gui, None);
    let up = apply(&mut st, act(58, 0), Kb::Windows, true, Ctx::Gui, &gui, None);
    assert!(down.contains(&Out::Key(29, 1)));
    assert!(up.contains(&Out::Key(29, 0)), "release suppressed: {up:?}");
}

// ---- reviewer finding: ownerful auto_released mods must still resume (C1) ----
#[test]
fn context_switch_preserves_ownerful_auto_released_resume() {
    let cfg = crate::map::config::Config::parse_toml("").expect("default config");
    let term = crate::map::compile(Kb::Windows, Ctx::Terminal, &cfg);
    let gui = crate::map::compile(Kb::Windows, Ctx::Gui, &cfg);
    let mut st = DeviceState::default();
    apply(
        &mut st,
        act(42, 1),
        Kb::Windows,
        true,
        Ctx::Terminal,
        &term,
        None,
    ); // Shift
    apply(
        &mut st,
        act(56, 1),
        Kb::Windows,
        true,
        Ctx::Terminal,
        &term,
        None,
    ); // Cmd -> 97
    apply(
        &mut st,
        act(46, 1),
        Kb::Windows,
        true,
        Ctx::Terminal,
        &term,
        None,
    ); // C
    let _ = super::release_held(&mut st);
    let _ = apply(
        &mut st,
        act(46, 0),
        Kb::Windows,
        true,
        Ctx::Terminal,
        &term,
        None,
    );
    // unmatched key in the GUI while Cmd is still held: only Cmd (ownerful) resumes
    let after = apply(&mut st, act(30, 1), Kb::Windows, true, Ctx::Gui, &gui, None);
    assert!(
        after.contains(&Out::Key(97, 1)),
        "Cmd must resume: {after:?}"
    );
    assert!(
        !after.contains(&Out::Key(29, 1)),
        "released Ctrl must stay up: {after:?}"
    );
    assert!(
        !after.contains(&Out::Key(42, 1)),
        "held Shift is already down, not re-pressed: {after:?}"
    );
    assert!(
        after.contains(&Out::Key(30, 1)),
        "passthrough key lost: {after:?}"
    );
}

#[test]
fn context_switch_then_second_key_does_not_resurrect_released_mods() {
    let cfg = crate::map::config::Config::parse_toml("").expect("default config");
    let term = crate::map::compile(Kb::Windows, Ctx::Terminal, &cfg);
    let gui = crate::map::compile(Kb::Windows, Ctx::Gui, &cfg);
    let mut st = DeviceState::default();
    apply(
        &mut st,
        act(56, 1),
        Kb::Windows,
        true,
        Ctx::Terminal,
        &term,
        None,
    );
    apply(
        &mut st,
        act(46, 1),
        Kb::Windows,
        true,
        Ctx::Terminal,
        &term,
        None,
    ); // Cmd+C
    let _ = super::release_held(&mut st);
    let _ = apply(
        &mut st,
        act(46, 0),
        Kb::Windows,
        true,
        Ctx::Terminal,
        &term,
        None,
    );
    // next key in the GUI: Cmd is re-asserted, released Ctrl/Shift are not
    let after = apply(&mut st, act(47, 1), Kb::Windows, true, Ctx::Gui, &gui, None); // V
    assert!(
        after.contains(&Out::Key(97, 1)),
        "Cmd must resume: {after:?}"
    );
    assert!(
        after.contains(&Out::Key(47, 1)),
        "passthrough key lost: {after:?}"
    );
    assert!(
        !after.contains(&Out::Key(29, 1)),
        "Ctrl resurrected: {after:?}"
    );
    assert!(
        !after.contains(&Out::Key(42, 1)),
        "Shift resurrected: {after:?}"
    );
}

// ---- reviewer finding: the owner filter itself must be pinned ----
#[test]
fn passthrough_drops_ownerless_auto_released_entries() {
    let mut st = DeviceState::default();
    st.auto_released.push(29);
    st.auto_released.push(42);
    let out = apply(
        &mut st,
        act(30, 1),
        Kb::Windows,
        true,
        Ctx::Gui,
        &RuleSet::default(),
        None,
    );
    assert_eq!(out, vec![Out::Key(30, 1), Out::Sync]);
    assert!(
        st.auto_released.is_empty(),
        "ownerless entries must be dropped"
    );
}
