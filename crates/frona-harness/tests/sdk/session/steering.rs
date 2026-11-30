use frona_harness::{
    inference::{ModelOutput, UsageReport},
    session::{TurnResult, TurnState},
};
use rig_core::completion::AssistantContent;
use rig_core::completion::message::UserContent;

#[tokio::test]
async fn steers_precede_queued_work_and_own_separate_turns() {
    use std::sync::{Arc, Mutex};
    use tokio::sync::Notify;
    struct Gated {
        entered: Arc<Notify>,
        release: Arc<Notify>,
        requests: Arc<Mutex<Vec<Vec<String>>>>,
    }
    #[async_trait::async_trait]
    impl frona_harness::inference::ModelAdapter for Gated {
        fn capabilities(&self) -> frona_harness::inference::Capabilities {
            frona_harness::inference::Capabilities {
                tools: true,
                ..Default::default()
            }
        }
        async fn generate(
            &self,
            r: frona_harness::inference::ModelRequest,
            _: Option<tokio::sync::mpsc::Sender<frona_harness::inference::provider::StreamToken>>,
        ) -> Result<ModelOutput, frona_harness::inference::InferenceError> {
            let users = r
                .messages
                .iter()
                .filter_map(|m| match m {
                    rig_core::completion::Message::User { content } => Some(
                        content
                            .iter()
                            .filter_map(|part| match part {
                                UserContent::Text(t) => Some(t.text.as_str()),
                                _ => None,
                            })
                            .collect::<String>(),
                    ),
                    _ => None,
                })
                .collect::<Vec<_>>();
            let answer = users.last().unwrap().clone();
            self.requests.lock().unwrap().push(users);
            if answer == "A" {
                self.entered.notify_one();
                self.release.notified().await;
            }
            Ok(ModelOutput::new(
                vec![AssistantContent::text(answer)],
                UsageReport::Unavailable,
            ))
        }
    }
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let requests = Arc::new(Mutex::new(vec![]));
    let harness = frona_harness::harness::Harness::new(
        frona_harness::inference::Model::from_adapter(
            "test",
            "test",
            Gated {
                entered: entered.clone(),
                release: release.clone(),
                requests: requests.clone(),
            },
        )
        .unwrap(),
    );
    let session = harness.session().start().await.unwrap();
    let a = session.send("A").await.unwrap();
    entered.notified().await;
    let b = session.queue("B").await.unwrap();
    let c = session.send("C").await.unwrap();
    let d = session.send("D").await.unwrap();
    release.notify_one();
    assert_eq!(
        a.wait().await.unwrap(),
        TurnResult::Redirected { to: c.id().into() }
    );
    assert_eq!(
        c.wait_until_finished().await.unwrap(),
        TurnState::Redirected { to: d.id().into() }
    );
    assert_eq!(
        d.wait_until_finished().await.unwrap(),
        TurnState::Completed { answer: "D".into() }
    );
    assert_eq!(
        b.wait_until_finished().await.unwrap(),
        TurnState::Completed { answer: "B".into() }
    );
    let history = session.history().await;
    history.restore().await.unwrap();
    assert_eq!(
        *requests.lock().unwrap(),
        vec![vec!["A"], vec!["A", "C", "D"], vec!["A", "C", "D", "B"]]
    );
}

#[tokio::test]
async fn steering_respects_the_budget_selected_by_the_turn_host() {
    use frona_harness::{
        harness::{
            Harness,
            budget::{BudgetLimits, DefaultBudget},
        },
        inference::{Capabilities, Model, ModelAdapter, ModelRequest},
        session::{PreparedInput, PreparedTurn, SessionError, TurnHost, TurnPreparation},
        tools::ToolRegistry,
    };
    use std::sync::Arc;
    use tokio::sync::Notify;
    struct Gate {
        entered: Arc<Notify>,
        release: Arc<Notify>,
    }
    #[async_trait::async_trait]
    impl ModelAdapter for Gate {
        fn capabilities(&self) -> Capabilities {
            Capabilities::default()
        }
        async fn generate(
            &self,
            r: ModelRequest,
            _: Option<tokio::sync::mpsc::Sender<frona_harness::inference::provider::StreamToken>>,
        ) -> Result<ModelOutput, frona_harness::inference::InferenceError> {
            if r.messages.len() == 1 {
                self.entered.notify_one();
                self.release.notified().await;
            }
            Ok(ModelOutput::new(
                vec![AssistantContent::text("ok")],
                UsageReport::Unavailable,
            ))
        }
    }
    struct Policy {
        model: Model<'static>,
        first: DefaultBudget,
        second: DefaultBudget,
    }
    #[async_trait::async_trait]
    impl TurnHost for Policy {
        async fn prepare(&self, turn: TurnPreparation<'_>) -> Result<PreparedInput, SessionError> {
            let budget = if turn.predecessor.is_some() {
                &self.second
            } else {
                &self.first
            };
            Ok(PreparedInput::Model(Box::new(PreparedTurn::new(
                self.model.clone(),
                ToolRegistry::default(),
                Arc::new(budget.clone()),
            ))))
        }
    }
    for shared in [true, false] {
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let model = Model::from_adapter(
            "test",
            "test",
            Gate {
                entered: entered.clone(),
                release: release.clone(),
            },
        )
        .unwrap();
        let first = DefaultBudget::new(BudgetLimits {
            model_attempts: Some(1),
            ..BudgetLimits::unlimited()
        });
        let second = if shared {
            first.clone()
        } else {
            DefaultBudget::new(first.limits())
        };
        let s = Harness::new(model.clone())
            .session()
            .host(Policy {
                model,
                first: first.clone(),
                second: second.clone(),
            })
            .start()
            .await
            .unwrap();
        let a = s.send("A").await.unwrap();
        entered.notified().await;
        let b = s.steer("B").await.unwrap();
        release.notify_one();
        assert_eq!(
            a.wait_until_finished().await.unwrap(),
            TurnState::Redirected { to: b.id().into() }
        );
        let outcome = b.wait_until_finished().await.unwrap();
        if shared {
            assert!(matches!(outcome, TurnState::Failed { .. }));
        } else {
            assert_eq!(
                outcome,
                TurnState::Completed {
                    answer: "ok".into()
                }
            );
        }
        assert_eq!(first.snapshot().model_attempts, 1);
        assert_eq!(second.snapshot().model_attempts, 1);
    }
}
