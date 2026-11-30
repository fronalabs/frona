use super::*;

impl<'a> TurnBuilder<'a, Text> {
    pub(crate) fn configured<'run>(
        model: &Model<'a>,
        conversation: Conversation,
        resume_pending: bool,
    ) -> TurnBuilder<'run, Text>
    where
        'a: 'run,
    {
        let instructions = conversation
            .saved_configuration()
            .map(|(instructions, _)| instructions.to_owned())
            .unwrap_or_default();
        let recorder = RunRecorder::new();
        let progress = ProgressOwner::default();
        let conversation = conversation
            .with_report(recorder.0.clone())
            .with_progress(progress.publisher());
        TurnBuilder {
            hooks: Vec::new(),
            core: TurnCore {
                model: model.clone(),
                conversation,
                recorder,
                progress,
                tools: ToolRegistry::default(),
                budget: Box::new(DefaultBudget::default()),
                cancellation: CancellationToken::new(),
                instructions,
                submission: None,
                setup_error: None,
                tool_hooks: Vec::new(),
                start_hooks: Vec::new(),
                run_guards: Vec::new(),
                max_concurrent_tool_calls: model.tool_concurrency(),
                compaction: model.compaction_config(),
                compaction_configured: false,
                observer: None,
                exploration_turns: None,
                submission_attempts: None,
                model_responses: None,
                resume_pending,
                resume_response: false,
            },
            mode: PhantomData,
        }
    }
}

pub struct Text;
pub struct Structured<T>(PhantomData<fn() -> T>);

/// Configuration does not execute work. Registration errors are retained and
/// reported by the first execution operation, before any provider/tool effect.
/// Owned runs can outlive their harness, but borrowed dependencies cannot escape:
///
/// ```compile_fail
/// use frona_harness::{harness::Harness, inference::Model, turn::ManualTurn};
/// fn escape_model<'a>(model: Model<'a>) -> ManualTurn<'static> {
///     Harness::new(model).run("input").manual()
/// }
/// ```
///
/// ```compile_fail
/// use frona_harness::{harness::{Harness, budget::DefaultBudget}, inference::Model, turn::ManualTurn};
/// fn escape_budget(model: Model<'static>, budget: &DefaultBudget) -> ManualTurn<'static> {
///     Harness::new(model).run("input").budget(budget).manual()
/// }
/// ```
///
/// ```compile_fail
/// use frona_harness::{harness::Harness, inference::Model, turn::ManualTurn, tools::tool};
/// fn escape_tool(model: Model<'static>, value: &str) -> ManualTurn<'static> {
///     Harness::new(model).run("input")
///         .tool(tool("borrowed", "Borrowed output", move |_: String| async move { Ok(value) }).unwrap())
///         .manual()
/// }
/// ```
pub struct TurnBuilder<'a, Mode = Text> {
    hooks: Vec<Box<dyn crate::harness::hooks::HarnessHook>>,
    pub(crate) core: TurnCore<'a>,
    mode: PhantomData<fn() -> Mode>,
}

impl<'a, Mode> TurnBuilder<'a, Mode> {
    /// Append one hook for the manual or fluent driver.
    pub fn hook(mut self, hook: impl crate::harness::hooks::HarnessHook + 'static) -> Self {
        self.hooks.push(Box::new(hook));
        self
    }
    /// Append hooks in registration order.
    pub fn hooks(mut self, hooks: Vec<Box<dyn crate::harness::hooks::HarnessHook>>) -> Self {
        self.hooks.extend(hooks);
        self
    }

    /// Attach the required history writer before execution. The conversation
    /// owns it; every durable transition awaits the same commit contract.
    pub fn history_writer(
        mut self,
        writer: impl crate::persistence::HistoryWriter + 'static,
    ) -> Self {
        if self.core.setup_error.is_none() {
            self.core.setup_error = self
                .core
                .conversation
                .attach_history(Box::new(writer))
                .err()
                .map(Into::into);
        }
        self
    }

    /// Attach a freshly created file writer. Instructions and mode remain
    /// configurable until execution writes Opened. Errors use the normal outcome.
    #[cfg(feature = "jsonl")]
    pub fn jsonl(mut self, writer: crate::persistence::jsonl::JsonlWriter) -> Self {
        if self.core.setup_error.is_none() {
            self.core.setup_error = self
                .core
                .conversation
                .attach_jsonl(writer)
                .err()
                .map(ManualError::HistorySetup);
        }
        self
    }

    pub fn compaction(mut self, config: crate::conversation::CompactionConfig) -> Self {
        self.core.compaction = config;
        self.core.compaction_configured = true;
        self
    }
    /// Disable summary calls while retaining context-overflow checks.
    pub fn disable_compaction(mut self) -> Self {
        self.core.compaction.enabled = false;
        self
    }

    /// Subscribe without starting work. Each receiver buffers 64 notifications.
    pub fn subscribe_progress(&self) -> ProgressReceiver {
        self.subscribe_progress_with_capacity(ProgressOwner::DEFAULT_CAPACITY)
    }

    /// An independent bounded buffer. Tokio rounds capacity up to a power of two.
    /// A lagging receiver observes `Progress::Missed`; it never blocks execution.
    pub fn subscribe_progress_with_capacity(&self, capacity: NonZeroUsize) -> ProgressReceiver {
        self.core.progress.subscribe(capacity)
    }

    /// An independent read-only handle; this neither borrows nor starts the run.
    pub fn report(&self) -> ReportHandle {
        self.core.recorder.0.clone()
    }

    /// Optional telemetry for both ordinary calls and compaction. Observer errors
    /// are logged; they never become required-storage or execution failures.
    pub fn observer(
        mut self,
        observer: impl crate::inference::observation::InferenceObserver + 'a,
    ) -> Self {
        self.core.observer = Some(Box::new(observer));
        self
    }

    /// Offer application tools for at most this many response batches containing
    /// ordinary tool proposals. Submission-only responses and compaction do not
    /// consume this phase. This is not a budget: later submission requests still
    /// need ordinary shared admission. Restored runs configure a fresh phase.
    pub fn exploration_turns(mut self, turns: usize) -> Self {
        self.core.exploration_turns = Some(turns);
        self
    }

    /// Bound ordinary model responses in this run, including tool-only responses.
    /// Provider retries/fallbacks and compaction do not consume this local policy;
    /// every actual call still requires shared budget admission. The last response
    /// may finish normally, but a further request stops incomplete before compaction
    /// or provider work. Each run/resume starts with a fresh counter.
    pub fn model_responses(mut self, maximum: usize) -> Self {
        self.core.model_responses = Some(ResponseLimit {
            maximum,
            remaining: maximum,
        });
        self
    }

    /// Bound tool calls per response. Defaults to available CPUs clamped to
    /// 2–8. One restores sequential execution; mutable instances remain serial.
    pub fn max_concurrent_tool_calls(mut self, maximum: NonZeroUsize) -> Self {
        self.core.max_concurrent_tool_calls = maximum;
        self
    }

    pub fn instructions(mut self, instructions: impl Into<String>) -> Self {
        self.core.instructions = instructions.into();
        self
    }
    pub fn tool<M>(mut self, tool: impl crate::tools::IntoTool<M, Tool: 'a>) -> Self {
        if self.core.setup_error.is_none() {
            self.core.setup_error = self.core.tools.register(tool).err().map(Into::into);
        }
        self
    }
    pub fn tools(mut self, tools: ToolRegistry<'a>) -> Self {
        if self.core.setup_error.is_none() {
            self.core.setup_error = self.core.tools.extend(tools).err().map(Into::into);
        }
        self
    }
    /// Apply limits with a fresh budget for this run.
    pub fn budget_limits(self, limits: crate::harness::budget::BudgetLimits) -> Self {
        self.budget(DefaultBudget::new(limits))
    }

    /// Pass a budget, its shared clone/Arc, or a reference to a borrowed policy.
    pub fn budget(mut self, budget: impl Budget + 'a) -> Self {
        self.core.budget = Box::new(budget);
        self
    }
    pub fn cancellation(mut self, cancellation: CancellationToken) -> Self {
        self.core.cancellation = cancellation;
        self
    }
    /// Register a hook for each execution scope. Hooks run in registration order
    /// when automatic execution is first polled, a manual turn is opened, or
    /// a storage-stopped session starts a fresh scope with `into_memory`.
    /// Each returned guard is dropped on completion, terminal failure, or drop.
    pub fn on_start<G: Send + 'a>(
        mut self,
        mut hook: impl FnMut(CancellationToken) -> G + Send + 'a,
    ) -> Self {
        self.core
            .start_hooks
            .push(Box::new(move |token| Box::new(hook(token))));
        self
    }

    /// Append a callback that inspects an owned snapshot before each eligible tool invocation.
    /// Editing the snapshot cannot change canonical arguments. The callback may
    /// borrow application references; for mutable captures lending across await,
    /// use `tool_call_hook` with a ToolCallHook implementation.
    pub fn before_tool<F, Fut, E>(self, hook: F) -> Self
    where
        F: FnMut(rig_core::completion::message::ToolCall) -> Fut + Send + 'a,
        Fut: std::future::Future<Output = Result<ToolDecision, E>> + Send,
        E: std::fmt::Debug,
    {
        self.tool_call_hook(CallbackHook(hook))
    }

    /// Append a hook for automatic execution, manual execution, and recovery.
    /// Decisions run in registration order until a hook rejects, stops, or fails.
    /// After a durable invocation result, after-hooks run in the same order until one stops.
    pub fn tool_call_hook(mut self, hook: impl ToolCallHook + 'a) -> Self {
        self.core.tool_hooks.push(Box::new(hook));
        self
    }
    pub fn structured<T: JsonSchema>(mut self) -> TurnBuilder<'a, Structured<T>> {
        self.core.submission = Some(submission_tool::<T>());
        TurnBuilder {
            hooks: self.hooks,
            core: self.core,
            mode: PhantomData,
        }
    }
    pub fn manual(mut self) -> ManualTurn<'a, Mode> {
        if !self.hooks.is_empty() {
            let sequence = self.core.conversation.history().len() as u64;
            self.core.conversation.bind_hooks(
                crate::harness::hooks::Hooks::new(self.hooks, sequence),
                None,
            );
        }
        self.core.start_scope();
        ManualTurn {
            core: self.core,
            mode: PhantomData,
        }
    }
}

impl<T> TurnBuilder<'_, Structured<T>> {
    /// Bound response attempts in this structured conversation. Missing, malformed,
    /// mixed and valid submissions each count once per response. Only tool-only
    /// exploration while application tools are offered is excluded, as is compaction.
    /// The last allowed response can still be accepted; a subsequent model call stops
    /// incomplete. Provider retries/fallbacks remain independently budgeted attempts.
    /// This policy starts fresh on each run/resume and is not persisted.
    pub fn submission_attempts(mut self, maximum: usize) -> Self {
        self.core.submission_attempts = Some(ResponseLimit {
            maximum,
            remaining: maximum,
        });
        self
    }
}
