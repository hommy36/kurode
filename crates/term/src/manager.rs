//! Container for all live PTY sessions owned by the application.

use std::sync::Arc;

use tokio::sync::mpsc::UnboundedSender;

use crate::error::TermError;
use crate::event::{SessionId, TerminalEvent};
use crate::session::{SpawnOptions, TerminalSession};
use crate::types::{TerminalModes, TerminalSnapshot};

/// Owns sessions in creation order. Tabs in the UI reference sessions by ID.
pub struct TerminalManager {
    events: UnboundedSender<TerminalEvent>,
    sessions: Vec<TerminalSession>,
    next_id: SessionId,
}

impl TerminalManager {
    pub fn new(events: UnboundedSender<TerminalEvent>) -> Self {
        Self {
            events,
            sessions: Vec::new(),
            next_id: 1,
        }
    }

    pub fn spawn(&mut self, options: SpawnOptions) -> Result<SessionId, TermError> {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let session = TerminalSession::spawn(id, options, self.events.clone())?;
        self.sessions.push(session);
        Ok(id)
    }

    pub fn sessions(&self) -> &[TerminalSession] {
        &self.sessions
    }

    pub fn len(&self) -> usize {
        self.sessions.len()
    }

    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }

    pub fn session(&self, id: SessionId) -> Option<&TerminalSession> {
        self.sessions.iter().find(|session| session.id() == id)
    }

    pub fn session_mut(&mut self, id: SessionId) -> Option<&mut TerminalSession> {
        self.sessions.iter_mut().find(|session| session.id() == id)
    }

    pub fn contains(&self, id: SessionId) -> bool {
        self.session(id).is_some()
    }

    /// Close and reap a session. Dropping the session kills its process tree.
    pub fn close(&mut self, id: SessionId) -> bool {
        if let Some(index) = self.sessions.iter().position(|session| session.id() == id) {
            let session = self.sessions.remove(index);
            drop(session);
            true
        } else {
            false
        }
    }

    pub fn write(&self, id: SessionId, bytes: &[u8]) -> Result<(), TermError> {
        let session = self.session(id).ok_or(TermError::NotFound(id))?;
        session.write(bytes)
    }

    pub fn paste(&self, id: SessionId, text: &str) -> Result<(), TermError> {
        let session = self.session(id).ok_or(TermError::NotFound(id))?;
        session.paste(text)
    }

    pub fn scroll(&self, id: SessionId, lines: i32) -> Result<(), TermError> {
        let session = self.session(id).ok_or(TermError::NotFound(id))?;
        session.scroll(lines);
        Ok(())
    }

    pub fn scroll_to_bottom(&self, id: SessionId) -> Result<(), TermError> {
        let session = self.session(id).ok_or(TermError::NotFound(id))?;
        session.scroll_to_bottom();
        Ok(())
    }

    pub fn resize(&mut self, id: SessionId, cols: u16, rows: u16) -> Result<(), TermError> {
        let session = self.session_mut(id).ok_or(TermError::NotFound(id))?;
        session.resize(cols, rows)
    }

    pub fn set_cell_size(
        &mut self,
        id: SessionId,
        cell_width: u16,
        cell_height: u16,
    ) -> Result<(), TermError> {
        let session = self.session(id).ok_or(TermError::NotFound(id))?;
        session.set_cell_size(cell_width, cell_height)
    }

    pub fn snapshot(&self, id: SessionId) -> Option<Arc<TerminalSnapshot>> {
        self.session(id).map(TerminalSession::snapshot)
    }

    pub fn search_scrollback(
        &self,
        id: SessionId,
        query: &str,
        case_sensitive: bool,
        limit: usize,
    ) -> Option<Vec<crate::TerminalSearchMatch>> {
        self.session(id)
            .map(|session| session.search_scrollback(query, case_sensitive, limit))
    }

    pub fn modes(&self, id: SessionId) -> Option<TerminalModes> {
        self.session(id).map(TerminalSession::modes)
    }

    pub fn title(&self, id: SessionId) -> Option<String> {
        self.session(id).and_then(TerminalSession::title)
    }

    pub fn is_exited(&self, id: SessionId) -> bool {
        self.session(id).is_some_and(TerminalSession::is_exited)
    }

    pub fn activity_state(
        &self,
        id: SessionId,
        now: std::time::Instant,
    ) -> Option<crate::ActivityState> {
        self.session(id).map(|session| session.activity_state(now))
    }

    /// Earliest instant at which any session's Active state expires.
    pub fn next_activity_deadline(&self, now: std::time::Instant) -> Option<std::time::Instant> {
        self.sessions
            .iter()
            .filter_map(|session| session.activity_deadline(now))
            .min()
    }

    pub fn clear_attention(&self, id: SessionId) {
        if let Some(session) = self.session(id) {
            session.clear_attention();
        }
    }

    pub fn acknowledge_output(&self, id: SessionId) {
        if let Some(session) = self.session(id) {
            session.acknowledge_output();
        }
    }

    pub fn set_clipboard_text(&self, id: SessionId, text: &str) {
        if let Some(session) = self.session(id) {
            session.set_clipboard_text(text);
        }
    }

    pub fn set_palette_all(&self, palette: &crate::types::TermPalette) {
        for session in &self.sessions {
            session.set_palette(palette.clone());
        }
    }
}

impl std::fmt::Debug for TerminalManager {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TerminalManager")
            .field("sessions", &self.sessions)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::mpsc;

    use super::*;
    use crate::types::TermPalette;

    #[test]
    fn missing_session_operations_report_not_found() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut manager = TerminalManager::new(tx);
        assert!(manager.is_empty());
        assert!(matches!(
            manager.write(99, b"x"),
            Err(TermError::NotFound(99))
        ));
        assert!(matches!(
            manager.resize(99, 80, 24),
            Err(TermError::NotFound(99))
        ));
        assert!(matches!(
            manager.set_cell_size(99, 8, 16),
            Err(TermError::NotFound(99))
        ));
        assert!(!manager.close(99));
        assert!(manager.snapshot(99).is_none());
        let _ = TermPalette::default();
    }
}
