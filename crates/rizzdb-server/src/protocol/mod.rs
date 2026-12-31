//! PostgreSQL v3.0 connection session state machine (`ADR-0110`):
//! - [`conn`]: connection lifecycle, event-driven `poll` message loop, and fatal-on-panic teardown
//! - [`session`]: per-connection state, prepared statements, and portals
//! - [`auth`]: `SCRAM-SHA-256` and cleartext authentication
//! - [`control`]: transaction, GUC, and maintenance control commands
//! - [`simple`]: Simple Query, streaming `SELECT`, and `COPY FROM STDIN`
//! - [`extended`]: Extended Query (`Parse`/`Bind`/`Describe`/`Execute`/`Close`)

mod auth;
mod conn;
mod control;
mod extended;
mod portal_stream;
mod prepared;
pub(crate) mod session;
mod simple;

pub(crate) use conn::{
    PreAuthHandoff, handle_cancel_request, handle_cancel_request_inline, handle_client_handoff,
    handle_client_stream,
};
