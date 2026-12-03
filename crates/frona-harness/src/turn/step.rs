//! One provider response and its ordered transcript actions.
use crate::{
    conversation::{Conversation, ConversationError, ResponseActions},
    harness::{
        execution::ExecutionControl,
        progress::{Progress, ProgressPublisher},
    },
    inference::{
        Model, ModelError, ModelRequest, model::InvocationOutput, observation::Observations,
        provider::StreamToken,
    },
};

pub(super) fn streams_tokens(
    model: &Model<'_>,
    publisher: &ProgressPublisher,
    stream: bool,
) -> bool {
    stream && publisher.has_subscribers() && model.capabilities().streaming
}

pub(crate) enum StepError {
    Model(ModelError),
    Record(ConversationError),
}

/// Record exactly one model response before either driver chooses the next action.
pub(crate) async fn model_step(
    conversation: &mut Conversation,
    model: &Model<'_>,
    request: ModelRequest,
    execution: ExecutionControl<'_>,
    publisher: ProgressPublisher,
    observations: Observations<'_>,
) -> Result<ResponseActions, StepError> {
    let offered = request.tools.clone();
    let output = invoke_observed(model, request, execution, publisher, true, observations)
        .await
        .map_err(StepError::Model)?;
    conversation
        .record_response_from(output.output, offered, Some(output.origin))
        .await
        .map_err(StepError::Record)
}

pub(super) async fn invoke_observed(
    model: &Model<'_>,
    request: ModelRequest,
    execution: ExecutionControl<'_>,
    publisher: ProgressPublisher,
    stream: bool,
    observations: Observations<'_>,
) -> Result<InvocationOutput, ModelError> {
    if streams_tokens(model, &publisher, stream) {
        // Drive both futures here: borrowed adapters need no spawned task,
        // and an undrained public receiver cannot backpressure this channel.
        const TOKEN_BUFFER: usize = 16;
        let (tokens, mut receiver) = tokio::sync::mpsc::channel(TOKEN_BUFFER);
        let invocation = model.invoke_with_origin(
            request,
            Some(tokens.clone()),
            observations.after_progress(&tokens),
            execution,
        );
        tokio::pin!(invocation);
        let emit = |token| {
            publisher.emit(|| match token {
                StreamToken::Text(text) => Progress::Text {
                    model: model.config().as_str(),
                    text,
                },
                StreamToken::Reasoning(text) => Progress::Reasoning {
                    model: model.config().as_str(),
                    text,
                },
            })
        };
        let mut open = true;
        let result = loop {
            tokio::select! {
                biased;
                result = &mut invocation => break result,
                token = receiver.recv(), if open => match token {
                    Some(token) => emit(token),
                    None => open = false,
                },
            }
        };
        receiver.close();
        // A custom adapter may retain cloned senders after returning. Never
        // wait for them, or let post-return producers extend this drain.
        for _ in 0..TOKEN_BUFFER {
            match receiver.try_recv() {
                Ok(token) => emit(token),
                Err(_) => break,
            }
        }
        result
    } else {
        model
            .invoke_with_origin(request, None, observations, execution)
            .await
    }
}
