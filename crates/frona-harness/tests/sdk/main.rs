//! Public SDK contracts, grouped by the behavior under test.
//! Run a suite with `cargo test -p frona-harness --test sdk session::steering::`.
//! Chat restart belongs in session/recovery; record decoding and replay belong in history.
//! Shared test doubles live in support; each suite keeps its scenario-specific setup.
mod history;
mod inference;
mod session;
mod support;
mod tools;
mod turn;
