//! Complete, runnable examples.
//!
//! Each section renders the example source. Run examples from a source checkout
//! with `cargo run -p frona-harness --example NAME`. These listings are compiled
//! as Cargo examples rather than standalone doctests.
//!
//! Scripted examples use the shared [support](#support) module and need no provider
//! credentials. The `rig` example uses `OPENAI_API_KEY`; `jsonl` and `session_jsonl` need
//! `--features jsonl`.

//!
//! ## basic
//!
//! Run text and typed requests, then send two messages in one chat session.
//!
//! ```rust,ignore
#![doc = include_str!("../examples/basic.rs")]
//! ```

//!
//! ## budgets
//!
//! Reuse one allowance across outer runs and nested model calls inside a tool.
//!
//! ```rust,ignore
#![doc = include_str!("../examples/budgets.rs")]
//! ```

//!
//! ## jsonl
//!
//! Save application state beside a stopped dialogue; load first, then explicitly resume.
//!
//! ```rust,ignore
#![doc = include_str!("../examples/jsonl.rs")]
//! ```

//!
//! ## manual
//!
//! Choose individual actions and the next model while the SDK keeps history and pairing.
//!
//! ```rust,ignore
#![doc = include_str!("../examples/manual.rs")]
//! ```

//!
//! ## progress
//!
//! Display streamed text while a run produces its final answer.
//!
//! ```rust,ignore
#![doc = include_str!("../examples/progress.rs")]
//! ```

//!
//! ## refinement
//!
//! Revise an empty title and accept the normalized title.
//!
//! ```rust,ignore
#![doc = include_str!("../examples/refinement.rs")]
//! ```

//!
//! ## rig
//!
//! Use an existing Rig client with Frona's loops. Requires OPENAI_API_KEY.
//!
//! ```rust,ignore
#![doc = include_str!("../examples/rig.rs")]
//! ```

//!
//! ## steering
//!
//! Send a correction immediately and queue a message for later.
//!
//! ```rust,ignore
#![doc = include_str!("../examples/steering.rs")]
//! ```

//!
//! ## session_jsonl
//!
//! Reopen a saved chat and continue the conversation.
//!
//! ```rust,ignore
#![doc = include_str!("../examples/session_jsonl.rs")]
//! ```

//!
//! ## approval
//!
//! Pause a turn for approval and handle the saved request when the host answers.
//!
//! ```rust,ignore
#![doc = include_str!("../examples/approval.rs")]
//! ```

//!
//! ## background_tools
//!
//! Register ordinary tools and let the model collect or cancel a background build.
//!
//! ```rust,ignore
#![doc = include_str!("../examples/background_tools.rs")]
//! ```

//!
//! ## session_host
//!
//! Select turn policy, handle a local command and observe admissions through a hook.
//!
//! ```rust,ignore
#![doc = include_str!("../examples/session_host.rs")]
//! ```

//!
//! ## tools
//!
//! Annotate ordinary async functions and register them by name.
//!
//! ```rust,ignore
#![doc = include_str!("../examples/tools.rs")]
//! ```

//!
//! ## workspace
//!
//! Opt into the read/glob bundle for one directory; default runs have no application tools.
//!
//! ```rust,ignore
#![doc = include_str!("../examples/workspace.rs")]
//! ```

//!
//! ## support
//!
//! A deterministic application-owned client, used only by these examples.
//! See the [rig example](#rig) for a provider-backed model.
//!
//! ```rust,ignore
#![doc = include_str!("../examples/support/mod.rs")]
//! ```
