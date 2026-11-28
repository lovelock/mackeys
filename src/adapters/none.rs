//! No-op adapters: no focus reports; contexts stay Gui unless config forces.

use super::WindowReport;
use std::sync::mpsc::SyncSender;

pub struct NoneAdapter {
    id: &'static str,
}

impl NoneAdapter {
    pub fn new(id: &'static str) -> Self {
        Self { id }
    }
}

impl Default for NoneAdapter {
    fn default() -> Self {
        Self::new("none")
    }
}

impl super::FocusSource for NoneAdapter {
    fn id(&self) -> &'static str {
        self.id
    }
    fn install(&self) -> anyhow::Result<()> {
        tracing::info!("none adapter: nothing to install");
        Ok(())
    }
    fn uninstall(&self) -> anyhow::Result<()> {
        Ok(())
    }
    fn current(&self) -> Option<WindowReport> {
        None
    }
    fn spawn_watch(
        self: std::sync::Arc<Self>,
        _tx: SyncSender<Option<WindowReport>>,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}
