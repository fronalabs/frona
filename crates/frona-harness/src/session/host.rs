//! Host-selected model, tools and allowance for an accepted turn.
use super::*;

impl Session {
    pub(super) async fn prepare(&self, turn: &SavedTurn) -> Result<PreparedInput, SessionError> {
        let mut prepared = if let Some(host) = &self.inner.host {
            let predecessor = self.inner.history.read(|h| {
                h.turns.iter().find_map(|candidate| {
                    matches!(&candidate.state, TurnState::Redirected { to } if *to == turn.id)
                        .then(|| candidate.id.clone())
                })
            });
            match host
                .prepare(TurnPreparation {
                    session: self.id(),
                    turn,
                    predecessor: predecessor.as_deref(),
                    assistant_message_id: &turn.response_id(self.id()),
                })
                .await?
            {
                PreparedInput::Model(prepared) => *prepared,
                reply if turn.context.is_none() => return Ok(reply),
                _ => {
                    return Err(SessionError::Conflict(
                        "host returned a command for an active model turn".into(),
                    ));
                }
            }
        } else {
            PreparedTurn::with_registry(
                self.inner.model.clone(),
                self.inner.tools.clone(),
                Arc::new(DefaultBudget::default()),
            )
            .await
        };
        if let Some(frozen) = &turn.context {
            if prepared.context.binding != frozen.binding {
                return Err(SessionError::Conflict(format!(
                    "cannot rebind saved turn {} to {}",
                    frozen.binding, prepared.context.binding
                )));
            }
            prepared.context = frozen.clone();
            return Ok(PreparedInput::Model(Box::new(prepared)));
        }
        let tools = &mut prepared.context.tools;
        if prepared.model.capabilities().tools && prepared.execution_controls {
            for (name, description) in [
                ("wait", "Retrieve an exposed execution result."),
                ("cancel", "Request cancellation of an exposed execution."),
            ] {
                if tools.iter().any(|d| d.name.as_str() == name) {
                    return Err(SessionError::Conflict(format!(
                        "session tool name {name} is reserved"
                    )));
                }
                tools.push(rig_core::completion::request::ToolDefinition {
                    name: name.try_into().expect("valid builtin name"),
                    description: description.into(),
                    parameters: serde_json::json!({
                        "type": "object",
                        "properties": {"id": {"type": "string"}},
                        "required": ["id"],
                        "additionalProperties": false
                    }),
                    annotations: Default::default(),
                });
            }
        }
        Ok(PreparedInput::Model(Box::new(prepared)))
    }
}

/// Host policy for a single accepted input. The predecessor is the immediate
/// redirected turn, so budgets can follow an entire redirect chain.
pub struct TurnPreparation<'a> {
    pub session: Uuid,
    pub turn: &'a SavedTurn,
    pub predecessor: Option<&'a str>,
    pub assistant_message_id: &'a str,
}

#[async_trait::async_trait]
pub trait TurnHost: Send + Sync {
    async fn prepare(&self, input: TurnPreparation<'_>) -> Result<PreparedInput, SessionError>;

    /// Adapt native history to the host's model-facing representation.
    fn project_request(&self, _request: &mut crate::inference::ModelRequest) {}

    /// Recheck live permissions before admitting an offered invocation.
    async fn authorize(
        &self,
        _session: Uuid,
        _turn: &str,
        _proposal: &rig_core::completion::message::ToolCall,
    ) -> Result<bool, SessionError> {
        Ok(true)
    }
}

pub enum PreparedInput {
    Model(Box<PreparedTurn>),
    /// A silent host command creates no assistant row or provider response.
    CommandHandled {
        command: String,
    },
    /// Applications may handle a command during idempotent turn preparation.
    Reply {
        text: String,
        command: Option<String>,
    },
}

pub struct PreparedTurn {
    /// Synchronous per-turn progress delivery, ordered before the response commits.
    pub on_progress: Option<crate::harness::progress::ProgressListener>,
    pub execution_controls: bool,
    /// Number of provider responses allowed to propose tools before a final text request.
    pub tool_round_limit: Option<usize>,
    pub model: Model<'static>,
    pub budget: Arc<dyn Budget>,
    pub context: PreparedContext,
    pub tools: Arc<Mutex<ToolRegistry<'static>>>,
    pub observer: Option<Arc<dyn crate::inference::observation::InferenceObserver>>,
}

impl PreparedTurn {
    /// Bind owned tool implementations and a caller-selected allowance for this input.
    pub fn new(
        model: Model<'static>,
        tools: ToolRegistry<'static>,
        budget: Arc<dyn Budget>,
    ) -> Self {
        let definitions = tools.definitions().cloned().collect();
        Self::from_definitions(model, Arc::new(Mutex::new(tools)), definitions, budget)
    }

    async fn with_registry(
        model: Model<'static>,
        tools: Arc<Mutex<ToolRegistry<'static>>>,
        budget: Arc<dyn Budget>,
    ) -> Self {
        let definitions = tools.lock().await.definitions().cloned().collect();
        Self::from_definitions(model, tools, definitions, budget)
    }

    fn from_definitions(
        model: Model<'static>,
        tools: Arc<Mutex<ToolRegistry<'static>>>,
        definitions: Vec<rig_core::completion::request::ToolDefinition>,
        budget: Arc<dyn Budget>,
    ) -> Self {
        let context = PreparedContext {
            summary: None,
            binding: model.config().as_str(),
            instructions: String::new(),
            tools: definitions,
            schema: None,
            max_tokens: None,
            temperature: None,
        };
        Self {
            on_progress: None,
            execution_controls: true,
            tool_round_limit: None,
            model,
            budget,
            tools,
            observer: None,
            context,
        }
    }
}
