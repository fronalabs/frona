//! SDK entry points and application-wide execution controls.
mod binding;
pub mod budget;
pub mod execution;
pub mod hooks;
pub mod progress;
pub mod report;
use crate::{
    conversation::Conversation,
    inference::Model,
    turn::{Text, TurnBuilder},
};
pub use binding::{BoundRun, RunBinding};

/// Reusable model configuration. Each run starts fresh conversation and budget
/// state; explicitly supply a shared budget when work should share an allowance.
pub struct Harness<'a, Binding = ()> {
    model: Model<'a>,
    binding: Binding,
}

impl<'a> Harness<'a> {
    pub fn new(model: Model<'a>) -> Self {
        Self { model, binding: () }
    }

    /// The run shares the prepared model without borrowing this harness. Its
    /// lifetime is constrained only by the model and dependencies added to it.
    pub fn run<'run>(&self, input: impl Into<String>) -> TurnBuilder<'run, Text>
    where
        'a: 'run,
    {
        TurnBuilder::configured(&self.model, Conversation::new(input), false)
    }

    /// Configure explicit continuation of owned memory or loaded JSONL history.
    /// No recovery, file mutation, or provider/tool work happens until execution.
    pub fn resume<'run>(&self, history: impl Into<Conversation>) -> TurnBuilder<'run, Text>
    where
        'a: 'run,
    {
        TurnBuilder::configured(&self.model, history.into(), true)
    }
}

impl Harness<'static> {
    pub fn session(&self) -> crate::session::SessionBuilder {
        crate::session::SessionBuilder::new(self.model.clone())
    }
}
