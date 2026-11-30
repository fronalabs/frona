use crate::support::session::IdleModel;

#[tokio::test]
async fn event_cursor_replays_changes_since_the_snapshot_and_detects_lag() {
    use frona_harness::{
        harness::{Harness, hooks::CursorError},
        inference::Model,
    };
    let session = Harness::new(Model::from_adapter("test", "test", IdleModel).unwrap())
        .session()
        .start()
        .await
        .unwrap();
    let snapshot = session.history().await;
    let turn = session.send("go").await.unwrap();
    turn.wait_until_finished().await.unwrap();
    let mut feed = session.events(snapshot.next_event_sequence);
    let mut reconstructed = snapshot.clone();
    let through = session.history().await.next_event_sequence;
    while reconstructed.next_event_sequence < through {
        reconstructed.apply(&feed.next().await.unwrap()).unwrap();
    }
    assert_eq!(reconstructed.turns[0].state, turn.status().await.unwrap());
    let mut slow = session.events(snapshot.next_event_sequence);
    for _ in 0..48 {
        session
            .send("go")
            .await
            .unwrap()
            .wait_until_finished()
            .await
            .unwrap();
    }
    assert!(matches!(slow.next().await, Err(CursorError::Expired(_))));
}
