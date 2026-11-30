// Override README source links for rustdoc. Markdown uses the first reference definition.
//! [example-steering]: crate::examples#steering
//! [example-session-jsonl]: crate::examples#session_jsonl
//! [example-approval]: crate::examples#approval
//! [example-background_tools]: crate::examples#background_tools
//! [example-session_host]: crate::examples#session_host
//! [example-basic]: crate::examples#basic
//! [example-budgets]: crate::examples#budgets
//! [example-jsonl]: crate::examples#jsonl
//! [example-manual]: crate::examples#manual
//! [example-progress]: crate::examples#progress
//! [example-refinement]: crate::examples#refinement
//! [example-rig]: crate::examples#rig
//! [example-tools]: crate::examples#tools
//! [example-workspace]: crate::examples#workspace
//!
#![doc = include_str!("../README.md")]

#[cfg(doc)]
pub mod examples;

extern crate self as frona_harness;

pub mod conversation;
pub mod harness;
pub mod inference;
pub mod persistence;
pub mod session;
pub mod tools;
pub mod turn;
