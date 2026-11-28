//! setup / doctor / service control — CLI surface (Task 8).

pub mod doctor;
pub mod service;
pub mod vscode;

use anyhow::Result;

pub const SELF_UNITS: &[&str] = &[
    "toshy-config",
    "toshy-kwin-dbus",
    "toshy-session-monitor",
    "toshy-cosmic-dbus",
    "toshy-wlroots-dbus",
    "toshy-var",
    "app-Toshy_Tray@autostart",
];

/// Canonical config path (respects XDG_CONFIG_HOME).
pub fn config_path() -> Result<std::path::PathBuf> {
    Ok(user_config_dir().join("mackeys/config.toml"))
}

/// Adapter selected in the user's config, falling back to `auto` when the
/// config is absent or unreadable.
fn configured_adapter() -> String {
    config_path()
        .ok()
        .and_then(|p| crate::map::config::load_config(&p).ok())
        .map(|c| c.general.adapter)
        .unwrap_or_else(|| "auto".into())
}

pub const DEFAULT_CONFIG_TOML: &str = r#"# mackeys 配置 — 默认值即作者偏好，只写需要覆盖的项
[general]
# kbtype_default = "windows"            # windows | apple
# adapter = "auto"                      # auto | kwin | gnome | none | windows
# swap_caps_lctrl = true
# disable_builtins = ["cmd_tab"]        # 按内置 id 关闭规则
# exclude_devices = ["Gaming Keyboard"] # 按名大小写不敏感子串排除设备

[targets]
terminal_classes = ["konsole", "ghostty", "alacritty", "kitty", "wezterm", "foot", "org.wezfurlong.wezterm", "rio"]
# 窗口 class/name 的大小写不敏感子串匹配（都为空时回退 caption）；以 ! 开头表示排除

[launcher]
# cmd_space = "alt+space"               # Cmd+Space 去哪儿；"none" = 吞键

# [[rules]]                              # 用户规则（first-match-wins，排最前）
# input  = "cmd+w"
# output = "ignore"
# context = "gui"                        # gui | term | any
# apps = ["code", "vscodium"]            # 可选：窗口 class/name 子串过滤
"#;

// ---------------- doctor pure helpers (used by doctor.rs) ----------------

/// other remappers currently grabbing devices
pub fn conflicting_remappers(process_list: &str) -> Vec<String> {
    ["keyd", "xremap", "xwaykeyz"]
        .iter()
        .filter(|n| process_list.contains(*n))
        .map(|n| n.to_string())
        .collect()
}

/// fcitx5 trigger: does [Hotkey/TriggerKeys] start with Control+space?
pub fn fcitx_trigger_ok(cfg_text: &str) -> bool {
    let mut in_sec = false;
    for line in cfg_text.lines() {
        let l = line.trim();
        if l.starts_with('[') {
            in_sec = l.starts_with("[Hotkey/TriggerKeys]");
            continue;
        }
        if in_sec && l.starts_with("0=") {
            return l.eq_ignore_ascii_case("0=Control+space");
        }
    }
    false
}

/// systemctl is-active output → running?
pub fn parse_is_active(out: &str) -> bool {
    out.trim().eq_ignore_ascii_case("active")
}

/// uinput permission from stat mode output, e.g. "660" + group knowledge
pub fn uinput_ok(mode: &str, user_in_input_group: bool) -> (bool, String) {
    let m = mode.trim();
    if m.is_empty() {
        return (false, "/dev/uinput missing".into());
    }
    if m == "660" && user_in_input_group {
        (true, format!("mode {m} + input group"))
    } else if m == "666" || m == "606" {
        (true, format!("mode {m} (world-writable)"))
    } else {
        (
            false,
            format!("mode {m}: needs udev rule or input-group membership"),
        )
    }
}

pub fn user_config_dir_pub() -> std::path::PathBuf {
    user_config_dir()
}

fn user_config_dir() -> std::path::PathBuf {
    if let Ok(x) = std::env::var("XDG_CONFIG_HOME")
        && !x.is_empty()
    {
        return std::path::PathBuf::from(x);
    }
    let home = std::env::var("HOME").unwrap_or_default();
    std::path::PathBuf::from(home).join(".config")
}

pub fn in_group(group: &str) -> bool {
    // review I4: /etc/group membership strings are not evidence — ask the
    // kernel what groups the CURRENT user actually has (incl. primary group)
    let out = std::process::Command::new("id")
        .args(["-Gn"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default();
    groups_contains(&out, group)
}

/// pure: does `groups` (id -Gn style whitespace list) contain group?
pub fn groups_contains(groups: &str, group: &str) -> bool {
    groups.split_whitespace().any(|g| g == group)
}

/// main-level flag: enable per-key debug tracing for the daemon.
pub fn wants_debug(args: &[String]) -> bool {
    args.iter().any(|a| a == "--debug" || a == "-d")
}

// ---------------- CLI ----------------

pub fn setup() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    setup_with(&args[1..])
}

pub fn setup_with(args: &[String]) -> Result<()> {
    let dry = args.iter().any(|a| a == "--dry-run");
    let takeover = args.iter().any(|a| a == "--takeover");
    let no_vscode = args.iter().any(|a| a == "--no-vscode");
    do_setup(dry, takeover, no_vscode)
}

fn do_setup(dry: bool, takeover: bool, no_vscode: bool) -> Result<()> {
    println!("mackeys setup{}", if dry { " (dry-run)" } else { "" });
    if no_vscode {
        println!("vscode integration skipped (--no-vscode)");
    }
    if !no_vscode {
        let xdg = user_config_dir();
        let affected = vscode::apply(&xdg, dry)?;
        if dry {
            println!("would inject vscode integration ({affected:?})");
        } else {
            println!("vscode integration applied: {affected:?}");
            println!("  撤销：`mackeys vscode --revert` 或删除标记块（详见 README）");
        }
    }

    // 1. config template (idempotent)
    let cfg_path = user_config_dir().join("mackeys/config.toml");
    if cfg_path.exists() {
        println!("already: config exists at {} (kept)", cfg_path.display());
    } else if dry {
        println!("would write config template to {}", cfg_path.display());
    } else {
        if let Some(parent) = cfg_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&cfg_path, DEFAULT_CONFIG_TOML)?;
        println!("wrote config template: {}", cfg_path.display());
    }

    // 2. unit file (idempotent)
    let exe = std::env::current_exe()
        .ok()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|| "/usr/local/bin/mackeys".into());
    let xdg = user_config_dir();
    let (written, unit_path) = service::write_unit(&xdg, &exe, dry)?;
    if written && !dry {
        println!("wrote unit file: {}", unit_path.display());
    } else if written && dry {
        println!("would write unit file: {}", unit_path.display());
    } else {
        println!(
            "already: unit file exists at {} (kept)",
            unit_path.display()
        );
    }

    // 3. adapter install (honours general.adapter; auto-detects when unset)
    if dry {
        println!("would install focus adapter");
    } else {
        let adapter_name = configured_adapter();
        match crate::adapters::best_for(&adapter_name) {
            Ok(adapter) => match adapter.install() {
                Ok(()) => println!("focus adapter '{}' installed", adapter.id()),
                Err(e) => tracing::warn!(error = %e, "adapter install failed (skipped)"),
            },
            Err(e) => tracing::warn!(error = %e, "configured adapter unavailable (skipped)"),
        }
    }

    // 4. systemctl daemon-reload
    if dry {
        println!("would run: systemctl --user daemon-reload");
    } else {
        let _ = std::process::Command::new("systemctl")
            .args(["--user", "daemon-reload"])
            .status();
    }

    // 5. toshy takeover
    if takeover && !dry {
        takeover_toshy();
    } else if takeover && dry {
        println!("would disable toshy units");
    }

    if dry {
        println!("(dry-run: nothing above was written)");
        return Ok(());
    }

    println!("next: systemctl --user enable --now mackeys");
    println!("—— doctor ——");
    doctor::run()?;
    Ok(())
}

fn takeover_toshy() {
    for unit in SELF_UNITS {
        let res = std::process::Command::new("systemctl")
            .args(["--user", "disable", "--now", unit])
            .output();
        match res {
            Ok(o) if o.status.success() => println!("disabled: {unit}"),
            _ => println!("skip: {unit} (not found or refused)"),
        }
    }
}

pub fn vscode_cli(args: &[String]) -> Result<()> {
    vscode::cli(args)
}

pub fn doctor() -> Result<()> {
    doctor::run()?;
    Ok(())
}

pub fn service_ctl(cmd: &str) -> Result<()> {
    let _ = std::process::Command::new("systemctl")
        .args(["--user", "daemon-reload"])
        .status();
    let st = std::process::Command::new("systemctl")
        .args(["--user", cmd, "mackeys"])
        .status()?;
    if !st.success() {
        anyhow::bail!("systemctl --user {cmd} mackeys failed");
    }
    Ok(())
}

pub fn uninstall() -> Result<()> {
    let _ = std::process::Command::new("systemctl")
        .args(["--user", "disable", "--now", "mackeys"])
        .status();
    if let Ok(adapter) = crate::adapters::best_for(&configured_adapter()) {
        let _ = adapter.uninstall();
    }
    let _ = vscode::revert(&user_config_dir());
    let unit = user_config_dir().join("systemd/user/mackeys.service");
    if unit.exists() {
        std::fs::remove_file(&unit)?;
        println!("removed unit: {}", unit.display());
    }
    println!(
        "mackeys uninstalled (config left at {})",
        user_config_dir().join("mackeys/config.toml").display()
    );
    Ok(())
}

pub fn devices() -> Result<()> {
    let infos = crate::daemon::devices::scan(&[])?;
    println!("device inventory:");
    for i in &infos {
        println!(
            "  {:10} {}",
            if i.managed { "[managed]" } else { "[native ]" },
            i.name
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests;
