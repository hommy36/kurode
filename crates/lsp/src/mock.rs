//! Public mock-server helpers for tests and app-level integration tests.

pub use crate::protocol::{notification, request, response};
pub use crate::transport::{MockHandler, MockServerConn};

/// Convenience re-export so app tests can construct JSON payloads without an
/// extra direct dependency.
pub use serde_json::{Value, json};
