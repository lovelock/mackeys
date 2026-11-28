//! DE focus adapters — replaceable component (spec §4).
//! daemon core depends ONLY on the FocusSource trait; kwin-specific details
//! live in kwin.rs and never escape this module.

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowReport {
    pub caption: String,
    pub resource_class: String,
    pub resource_name: String,
}

pub trait FocusSource: Send + Sync {
    fn id(&self) -> &'static str;
    fn install(&self) -> anyhow::Result<()>;
    fn uninstall(&self) -> anyhow::Result<()>;
    #[allow(dead_code)]
    fn current(&self) -> Option<WindowReport>;
    fn spawn_watch(
        self: std::sync::Arc<Self>,
        tx: std::sync::mpsc::SyncSender<Option<WindowReport>>,
    ) -> anyhow::Result<()>;
}

/// Stable app identity for rule matching: resourceClass + resourceName,
/// falling back to the caption. Lower-cased so `matches_app` can use it
/// without re-lowering the window fields on every key press.
pub fn app_identity(report: &WindowReport) -> Option<String> {
    let mut parts: Vec<&str> = [&report.resource_class, &report.resource_name]
        .into_iter()
        .filter(|s| !s.is_empty())
        .map(String::as_str)
        .collect();
    if parts.is_empty() && !report.caption.is_empty() {
        parts.push(&report.caption);
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" ").to_lowercase())
    }
}

/// Terminal-class matching: case-insensitive substring over resourceClass and
/// resourceName, falling back to the caption when both are empty (spec §8:
/// teachable via config list). A leading `^` is accepted for compatibility
/// with older configs and means the same substring match.
pub fn is_terminal(report: &WindowReport, classes: &[String]) -> bool {
    let class = report.resource_class.to_lowercase();
    let name = report.resource_name.to_lowercase();
    let caption = report.caption.to_lowercase();
    let fields: Vec<&str> = [&class, &name]
        .into_iter()
        .filter(|s| !s.is_empty())
        .map(String::as_str)
        .collect();
    for pat in classes {
        let p = pat.trim();
        if p.is_empty() {
            continue;
        }
        let (neg, p) = match p.strip_prefix('!') {
            Some(rest) => (true, rest),
            None => (false, p),
        };
        let needle = p.strip_prefix('^').unwrap_or(p).to_lowercase();
        let hit = if fields.is_empty() {
            !caption.is_empty() && caption.contains(&needle)
        } else {
            fields.iter().any(|hay| hay.contains(&needle))
        };
        if hit {
            return !neg;
        }
    }
    false
}

pub mod kwin;
pub mod none;

/// kwinrc [Plugins] persistence key = metadata Id literal + "Enabled".
#[allow(dead_code)]
pub fn kwinrc_enabled_key(script_id: &str) -> String {
    format!("{script_id}Enabled")
}

/// Generic retry-with-delay (testable pure plumbing for adapter installs).
#[allow(dead_code)]
pub fn poll_until(mut tries: u32, delay: std::time::Duration, mut f: impl FnMut() -> bool) -> bool {
    loop {
        if f() {
            return true;
        }
        if tries <= 1 {
            return false;
        }
        tries -= 1;
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
    }
}

pub fn best_for(config_adapter: &str) -> anyhow::Result<Box<dyn FocusSource>> {
    let env_desktop = std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .to_lowercase();
    let chosen = match config_adapter {
        "auto" => {
            if env_desktop.contains("kde") || std::env::var("KWIN_RUNNING").is_ok() {
                "kwin"
            } else {
                "none"
            }
        }
        other => other,
    };
    match chosen {
        "kwin" => Ok(Box::new(kwin::KwinAdapter::new())),
        "none" => Ok(Box::new(none::NoneAdapter::default())),
        "gnome" | "windows" => {
            let id: &'static str = if chosen == "gnome" {
                "gnome"
            } else {
                "windows"
            };
            tracing::warn!(
                adapter = id,
                "focus adapter not implemented yet — running as a no-report stub"
            );
            Ok(Box::new(none::NoneAdapter::new(id)))
        }
        other => Err(anyhow::anyhow!("adapter '{}' invalid", other)),
    }
}

#[cfg(test)]
mod adapters_tests {
    use super::poll_until;
    use std::cell::Cell;

    #[test]
    fn poll_until_returns_true_when_pred_succeeds() {
        let count = Cell::new(0u32);
        let ok = poll_until(5, std::time::Duration::ZERO, || {
            count.set(count.get() + 1);
            count.get() >= 3
        });
        assert!(ok, "pred true at 3rd call must succeed within 5 tries");
    }

    #[test]
    fn poll_until_returns_false_when_exhausted() {
        let count = Cell::new(0u32);
        let ok = poll_until(3, std::time::Duration::ZERO, || {
            count.set(count.get() + 1);
            false
        });
        assert!(!ok);
        assert_eq!(count.get(), 3, "tried exactly 3 times");
    }
}

#[cfg(test)]
mod kwin_key_tests {
    use super::kwinrc_enabled_key;
    // review C3 regression pin: kwinrc plugins key must be metadata-Id literal
    // + "Enabled" (mackeys-focusEnabled), NEVER camelCase.
    #[test]
    fn enabled_key_uses_id_literal() {
        assert_eq!(kwinrc_enabled_key("mackeys-focus"), "mackeys-focusEnabled");
    }
}
