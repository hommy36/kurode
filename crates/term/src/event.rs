//! Events sent from PTY worker threads to the main async event loop.

/// Identifier of a terminal session. Monotonic within a manager.
pub type SessionId = u64;

/// Notifications emitted by a running PTY session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalEvent {
    /// Coalesced "grid changed" wakeup. The receiver must call
    /// `TerminalManager::acknowledge_output` after reading the latest snapshot.
    Output { id: SessionId },
    /// BEL character received from the child.
    Bell { id: SessionId },
    /// OSC 9 / OSC 99 / OSC 777 desktop notification received from the child.
    Notification { id: SessionId },
    /// OSC 0/2 window title changed (or reset when `title` is `None`).
    Title {
        id: SessionId,
        title: Option<String>,
    },
    /// OSC 52 clipboard store requested by the child.
    ClipboardStore { id: SessionId, text: String },
    /// Child process exited; `code` is `None` when the status could not be read.
    Exited { id: SessionId, code: Option<u32> },
}
