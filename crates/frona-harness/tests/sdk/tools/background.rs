use frona_harness::tools::{ManagedToolControl, ToolExecutionError, ToolExecutions};
use frona_harness::{
    harness::{
        budget::{BudgetLimits, DefaultBudget},
        execution::ExecutionStop,
    },
    tools::{Tool, ToolError, ToolOutput, tool},
};
use serde_json::Value;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

fn control() -> ManagedToolControl {
    ManagedToolControl {
        budget: Arc::new(DefaultBudget::default()),
        cancellation: CancellationToken::new(),
        report: None,
        action: None,
    }
}

fn held(entered: Arc<Notify>, release: Arc<Notify>, count: Arc<AtomicUsize>) -> Box<dyn Tool> {
    Box::new(
        tool("held", "wait for release", move |_: Value| {
            let (entered, release, count) = (entered.clone(), release.clone(), count.clone());
            async move {
                count.fetch_add(1, Ordering::SeqCst);
                entered.notify_one();
                release.notified().await;
                Ok(ToolOutput::text("done"))
            }
        })
        .unwrap(),
    )
}

#[tokio::test]
async fn executions_outlive_waiters_and_keep_their_slot() {
    let manager = ToolExecutions::new(1.try_into().unwrap());
    let count = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let start = |id: &str, control| {
        manager.start(
            id.into(),
            format!("provider-{id}"),
            held(entered.clone(), release.clone(), count.clone()),
            Value::Null,
            control,
        )
    };
    start("first", control()).unwrap();
    entered.notified().await;
    {
        let waiter = manager.wait("first");
        tokio::pin!(waiter);
        assert!(futures::poll!(&mut waiter).is_pending());
    }
    assert!(matches!(
        start("first", control()),
        Err(ToolExecutionError::Duplicate)
    ));
    let second = control();
    let cancel = second.cancellation.clone();
    start("second", second).unwrap();
    tokio::task::yield_now().await;
    assert_eq!(count.load(Ordering::SeqCst), 1);
    assert!(!manager.forget_completed("first"));
    release.notify_one();
    entered.notified().await;
    cancel.cancel();
    let cancelled = manager.wait("second").await.unwrap();
    assert!(matches!(
        &*cancelled,
        Err(ToolError::Stop(ExecutionStop::Cancelled(_)))
    ));
    let first = manager.wait("first").await.unwrap();
    assert_eq!(
        first.as_ref().as_ref().unwrap(),
        &frona_harness::tools::ToolOutcome::Finished(ToolOutput::text("done"))
    );
    assert!(Arc::ptr_eq(&first, &manager.wait("first").await.unwrap()));
    assert_eq!(count.load(Ordering::SeqCst), 2);
    assert!(manager.forget_completed("first"));
    assert!(matches!(
        manager.wait("other").await,
        Err(ToolExecutionError::Unavailable)
    ));
}

#[tokio::test]
async fn managed_execution_preserves_typed_budget_refusal_and_tool_failure() {
    let manager = ToolExecutions::new(1.try_into().unwrap());
    let mut denied = control();
    denied.budget = Arc::new(DefaultBudget::new(BudgetLimits {
        tool_calls: Some(0),
        ..Default::default()
    }));
    for (id, controls) in [("denied", denied), ("failed", control())] {
        let fail = tool("fail", "return an error", |_: Value| async {
            Err::<ToolOutput, _>(ToolError::failed("test failure"))
        })
        .unwrap();
        manager
            .start(
                id.into(),
                "provider".into(),
                Box::new(fail),
                Value::Null,
                controls,
            )
            .unwrap();
    }
    assert!(matches!(
        &*manager.wait("denied").await.unwrap(),
        Err(ToolError::Stop(ExecutionStop::BudgetExhausted(_)))
    ));
    assert!(matches!(
        &*manager.wait("failed").await.unwrap(),
        Err(ToolError::Failed(_))
    ));
}

#[allow(dead_code)]
use crate::support::ownership;

#[tokio::test]
async fn owned_registration_survives_the_originating_run_and_another_run_observes_completion() {
    use frona_harness::{harness::Harness, tools::ToolRegistry};
    let manager = Arc::new(ToolExecutions::new(1.try_into().unwrap()));
    let release = Arc::new(Notify::new());
    let executions = Arc::new(AtomicUsize::new(0));
    let harness = Harness::new(ownership::model("ok"));
    {
        let mut registry = ToolRegistry::default();
        let worker_release = release.clone();
        let worker_count = executions.clone();
        registry
            .register(
                tool("compile", "compile once", move |_: Value| {
                    let (release, count) = (worker_release.clone(), worker_count.clone());
                    async move {
                        count.fetch_add(1, Ordering::SeqCst);
                        release.notified().await;
                        Ok(ToolOutput::text("compiled"))
                    }
                })
                .unwrap(),
            )
            .unwrap();
        let mut worker = registry.owned_instance("compile");
        let manager = manager.clone();
        registry
            .register(
                tool("observe", "submit compilation", move |_: Value| {
                    let worker = worker.take().unwrap();
                    let result = manager.start(
                        "compile-1".into(),
                        "provider-1".into(),
                        worker,
                        Value::Null,
                        control(),
                    );
                    async move {
                        result.map_err(ToolError::failed)?;
                        Ok(ToolOutput::text("compile-1"))
                    }
                })
                .unwrap(),
            )
            .unwrap();
        assert_eq!(harness.run("start").tools(registry).await.unwrap(), "ok");
    }
    release.notify_one();
    let observed = Arc::new(AtomicUsize::new(0));
    let observations = observed.clone();
    let lookup = tool("observe", "observe compilation", move |_: Value| {
        let (manager, observations) = (manager.clone(), observations.clone());
        async move {
            let value = manager.wait("compile-1").await.map_err(ToolError::failed)?;
            assert_eq!(
                value.as_ref().as_ref().unwrap(),
                &frona_harness::tools::ToolOutcome::Finished(ToolOutput::text("compiled"))
            );
            observations.fetch_add(1, Ordering::SeqCst);
            Ok(ToolOutput::text("observed"))
        }
    })
    .unwrap();
    assert_eq!(harness.run("lookup").tool(lookup).await.unwrap(), "ok");
    assert_eq!(observed.load(Ordering::SeqCst), 1);
    assert_eq!(executions.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn worker_panic_preserves_a_terminal_stop_for_later_waiters() {
    let manager = ToolExecutions::new(1.try_into().unwrap());
    let failing = tool("panic", "exercise worker failure", |_: Value| async {
        panic!("fixture failure");
        #[allow(unreachable_code)]
        Ok(ToolOutput::text("unexpected"))
    })
    .unwrap();
    manager
        .start(
            "panic-id".into(),
            "call".into(),
            Box::new(failing),
            Value::Null,
            control(),
        )
        .unwrap();
    let result = manager.wait("panic-id").await.unwrap();
    assert!(matches!(
        &*result,
        Err(ToolError::Stop(ExecutionStop::Stopped(_)))
    ));
    assert!(Arc::ptr_eq(
        &result,
        &manager.wait("panic-id").await.unwrap()
    ));
}

#[tokio::test]
async fn steering_or_timeout_yields_one_ordered_result_per_invocation() {
    use frona_harness::tools::ToolWait;
    use std::time::Duration;
    let manager = ToolExecutions::new(1.try_into().unwrap());
    let count = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let start = |id: &str| {
        manager
            .start(
                id.into(),
                format!("provider-{id}"),
                held(entered.clone(), release.clone(), count.clone()),
                Value::Null,
                control(),
            )
            .unwrap()
    };
    start("fast");
    entered.notified().await;
    release.notify_one();
    manager.wait("fast").await.unwrap();
    start("slow");
    entered.notified().await;
    start("queued");
    let ids = ["slow", "fast", "queued"].map(String::from);
    let steer = CancellationToken::new();
    let wait = manager.wait_batch(&ids, Duration::from_secs(60), &steer);
    tokio::pin!(wait);
    assert!(futures::poll!(&mut wait).is_pending());
    steer.cancel();
    for outcomes in [
        wait.await.unwrap(),
        manager
            .wait_batch(&ids, Duration::ZERO, &CancellationToken::new())
            .await
            .unwrap(),
    ] {
        assert!(
            matches!(outcomes.as_slice(), [ToolWait::Running(a), ToolWait::Finished(_), ToolWait::Running(b)] if a == "slow" && b == "queued")
        );
    }
    release.notify_one();
    entered.notified().await;
    release.notify_one();
    let outcomes = manager
        .wait_batch(&ids, Duration::from_secs(60), &CancellationToken::new())
        .await
        .unwrap();
    assert!(outcomes.iter().all(|o| matches!(o, ToolWait::Finished(_))));
    let race = manager
        .wait_batch(&ids, Duration::ZERO, &steer)
        .await
        .unwrap();
    assert!(race.iter().all(|o| matches!(o, ToolWait::Finished(_))));
    assert_eq!(count.load(Ordering::SeqCst), 3);
}

#[tokio::test(start_paused = true)]
async fn lone_execution_only_yields_to_steering_or_completion() {
    use frona_harness::tools::ToolWait;
    use std::time::Duration;
    let manager = ToolExecutions::new(1.try_into().unwrap());
    let release = Arc::new(Notify::new());
    manager
        .start(
            "compiler".into(),
            "call".into(),
            held(Arc::default(), release.clone(), Arc::default()),
            Value::Null,
            control(),
        )
        .unwrap();
    let ids = ["compiler".to_owned()];
    for steer_first in [true, false] {
        let steer = CancellationToken::new();
        let wait = manager.wait_batch(&ids, Duration::ZERO, &steer);
        tokio::pin!(wait);
        assert!(futures::poll!(&mut wait).is_pending());
        tokio::time::advance(Duration::from_secs(90)).await;
        assert!(futures::poll!(&mut wait).is_pending());
        if steer_first {
            steer.cancel();
            assert!(matches!(&wait.await.unwrap()[0], ToolWait::Running(id) if id == "compiler"));
        } else {
            release.notify_one();
            assert!(matches!(&wait.await.unwrap()[0], ToolWait::Finished(_)));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn batch_grace_starts_at_first_completion_even_after_a_long_wait() {
    use frona_harness::{
        conversation::Conversation,
        inference::{ModelOutput, UsageReport},
        tools::ManagedToolCall,
    };
    use rig_core::completion::{
        AssistantContent,
        message::{ToolCall, ToolFunction},
    };
    use std::time::Duration;
    let manager = ToolExecutions::new(1.try_into().unwrap());
    let entered = Arc::new(Notify::new());
    let released = Arc::new(Notify::new());
    let count = Arc::new(AtomicUsize::new(0));
    let output = ModelOutput::new(
        ["p1", "p2"]
            .into_iter()
            .map(|id| {
                AssistantContent::ToolCall(ToolCall::from_wire(
                    id,
                    ToolFunction::new("held".try_into().unwrap(), serde_json::json!({})),
                ))
            })
            .collect(),
        UsageReport::Unavailable,
    );
    let make_tool = || held(entered.clone(), released.clone(), count.clone());
    let mut conversation = Conversation::new("build");
    let actions = conversation
        .record_response(output, vec![make_tool().definition().clone()])
        .await
        .unwrap()
        .actions;
    let calls = actions
        .iter()
        .zip(["e1", "e2"])
        .map(|(action, id)| ManagedToolCall {
            action,
            id: id.into(),
            tool: make_tool(),
        })
        .collect();
    let steer = CancellationToken::new();
    {
        let batch = manager.execute_managed_tools(
            &mut conversation,
            calls,
            control(),
            Duration::from_secs(5),
            &steer,
        );
        tokio::pin!(batch);
        assert!(futures::poll!(&mut batch).is_pending());
        tokio::select! { _ = entered.notified() => (), _ = &mut batch => panic!("batch finished early") }
        tokio::time::advance(Duration::from_secs(90)).await;
        assert!(futures::poll!(&mut batch).is_pending());
        released.notify_one();
        manager.wait("e1").await.unwrap();
        assert!(futures::poll!(&mut batch).is_pending());
        tokio::time::advance(Duration::from_millis(4999)).await;
        assert!(futures::poll!(&mut batch).is_pending());
        tokio::time::advance(Duration::from_millis(1)).await;
        assert_eq!(batch.await.unwrap().len(), 2);
    }
    let history = conversation.request_messages().unwrap();
    let rig_core::completion::Message::User { content } = history.last().unwrap() else {
        panic!("missing tool results");
    };
    for (item, (provider_id, execution_id)) in content.iter().zip([("p1", "e1"), ("p2", "e2")]) {
        let rig_core::message::UserContent::ToolResult(output) = item else {
            panic!("expected tool result")
        };
        assert_eq!(output.call.wire(), provider_id);
        let frona_harness::tools::ToolContent::Text(text) = &output.content[0] else {
            panic!("missing execution handle")
        };
        if execution_id == "e1" {
            assert_eq!(text.text, "done");
        } else {
            let value: Value = serde_json::from_str(&text.text).unwrap();
            assert_eq!(
                value,
                serde_json::json!({"status":"running","execution_id":execution_id})
            );
        }
    }
    assert_eq!(count.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn invalid_ids_prevent_effects_and_budget_refusal_drains_admitted_calls() {
    use frona_harness::{
        conversation::Conversation,
        inference::{ModelOutput, UsageReport},
        tools::ManagedToolCall,
    };
    use rig_core::completion::{
        AssistantContent,
        message::{ToolCall, ToolFunction},
    };
    for (ids, limit, existing) in [
        (["a", "a"], 2, false),
        (["a", "b"], 2, true),
        (["a", "b"], 1, false),
    ] {
        let manager = ToolExecutions::new(1.try_into().unwrap());
        let count = Arc::new(AtomicUsize::new(0));
        let make_tool = || {
            let count = count.clone();
            Box::new(
                tool("held", "count executions", move |_: Value| {
                    count.fetch_add(1, Ordering::SeqCst);
                    async { Ok(ToolOutput::text("ok")) }
                })
                .unwrap(),
            ) as Box<dyn Tool>
        };
        if existing {
            let done = tool("other", "complete", |_: Value| async {
                Ok(ToolOutput::text("old"))
            })
            .unwrap();
            manager
                .start(
                    "b".into(),
                    "old".into(),
                    Box::new(done),
                    Value::Null,
                    control(),
                )
                .unwrap();
            manager.wait("b").await.unwrap();
        }
        let output = ModelOutput::new(
            ["p1", "p2"]
                .map(|id| {
                    AssistantContent::ToolCall(ToolCall::from_wire(
                        id,
                        ToolFunction::new("held".try_into().unwrap(), serde_json::json!({})),
                    ))
                })
                .into(),
            UsageReport::Unavailable,
        );
        let mut conversation = Conversation::new("build");
        let actions = conversation
            .record_response(output, vec![make_tool().definition().clone()])
            .await
            .unwrap()
            .actions;
        let mut controls = control();
        controls.budget = Arc::new(DefaultBudget::new(BudgetLimits {
            tool_calls: Some(limit),
            ..Default::default()
        }));
        let calls = actions
            .iter()
            .zip(ids)
            .map(|(action, id)| ManagedToolCall {
                action,
                id: id.into(),
                tool: make_tool(),
            })
            .collect();
        assert!(
            manager
                .execute_managed_tools(
                    &mut conversation,
                    calls,
                    controls,
                    std::time::Duration::ZERO,
                    &CancellationToken::new()
                )
                .await
                .is_err()
        );
        assert_eq!(count.load(Ordering::SeqCst), usize::from(limit == 1));
        assert!(matches!(
            manager.wait("a").await,
            Err(ToolExecutionError::Unavailable)
        ));
        assert_eq!(manager.wait("b").await.is_ok(), existing);
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn cancelling_an_execution_reaps_the_child_and_preserves_the_result_for_wait() {
    let manager = ToolExecutions::new(1.try_into().unwrap());
    let (pid_tx, mut pid_rx) = tokio::sync::mpsc::channel(1);
    let compiler = tool("compile", "child process", move |_: Value| {
        let pid_tx = pid_tx.clone();
        async move {
            let mut process = tokio::process::Command::new("sleep")
                .arg("60")
                .kill_on_drop(true)
                .spawn()
                .map_err(ToolError::failed)?;
            pid_tx.send(process.id().unwrap()).await.unwrap();
            process.wait().await.map_err(ToolError::failed)?;
            Ok("done")
        }
    })
    .unwrap();
    manager
        .start(
            "build".into(),
            "call".into(),
            Box::new(compiler),
            Value::Null,
            control(),
        )
        .unwrap();
    let pid = pid_rx.recv().await.unwrap();
    assert!(manager.cancel("build").unwrap());
    assert!(manager.cancel("build").unwrap());
    let result = manager.wait("build").await.unwrap();
    assert!(matches!(
        &*result,
        Err(ToolError::Stop(ExecutionStop::Cancelled(_)))
    ));
    assert!(!manager.cancel("build").unwrap());
    assert!(matches!(
        manager.cancel("other"),
        Err(ToolExecutionError::Unavailable)
    ));
    let status = std::path::PathBuf::from(format!("/proc/{pid}"));
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while status.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}
