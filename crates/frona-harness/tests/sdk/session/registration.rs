use crate::support::session::IdleModel;

#[tokio::test]
async fn session_builder_appends_registries_and_hooks_in_order() {
    use frona_harness::{
        harness::{Harness, hooks::HarnessHook},
        inference::Model,
        session::SessionError,
        tools::{ToolRegistrationError, ToolRegistry, tool},
    };
    use std::sync::{Arc, Mutex};

    struct OpenHook(&'static str, Arc<Mutex<Vec<&'static str>>>);
    #[async_trait::async_trait]
    impl HarnessHook for OpenHook {
        async fn on_open(
            &mut self,
            _: &frona_harness::harness::hooks::Event<frona_harness::harness::hooks::Opened>,
        ) -> frona_harness::harness::hooks::HookResult {
            self.1.lock().unwrap().push(self.0);
            Ok(())
        }
    }
    let registry = |name: &str| {
        let mut tools = ToolRegistry::default();
        tools
            .register(tool(name, "Get a record", |_: String| async { Ok("done") }).unwrap())
            .unwrap();
        tools
    };
    let harness = Harness::new(Model::from_adapter("test", "test", IdleModel).unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let session = harness
        .session()
        .tools(registry("first"))
        .tool(tool("second", "Get a record", |_: String| async { Ok("done") }).unwrap())
        .tools(registry("third"))
        .hooks(vec![Box::new(OpenHook("first", seen.clone()))])
        .hook(OpenHook("second", seen.clone()))
        .hooks(vec![Box::new(OpenHook("third", seen.clone()))])
        .start()
        .await
        .unwrap();
    assert_eq!(*seen.lock().unwrap(), ["first", "second", "third"]);
    session
        .send("go")
        .await
        .unwrap()
        .wait_until_finished()
        .await
        .unwrap();
    let saved = session.history().await;
    let definitions = &saved.turns[0].context.as_ref().unwrap().tools;
    for name in ["first", "second", "third"] {
        assert!(
            definitions.iter().any(|d| d.name.as_str() == name),
            "missing {name}"
        );
    }
    let duplicate = harness
        .session()
        .tools(registry("first"))
        .tools(registry("first"))
        .start()
        .await;
    assert!(
        matches!(duplicate, Err(SessionError::ToolRegistration(ToolRegistrationError::Duplicate(name))) if name == "first")
    );
}
