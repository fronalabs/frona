//! One stream worker owns each chat mailbox. Admission and the final handoff
//! take the same per-chat lock so an acknowledged follow-up always has a consumer.
use crate::inference::RuntimeControls;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
};
use tokio::sync::Mutex as AsyncMutex;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    Steer,
    Queue,
}

#[derive(Default, Clone)]
pub struct FollowUps(Arc<Mutex<HashMap<String, Weak<AsyncMutex<Mailbox>>>>>);

impl FollowUps {
    pub(crate) fn mailbox(&self, chat_id: &str) -> Arc<AsyncMutex<Mailbox>> {
        let mut chats = self.0.lock().expect("chat mailboxes poisoned");
        if let Some(mailbox) = chats.get(chat_id).and_then(Weak::upgrade) {
            return mailbox;
        }
        chats.retain(|_, mailbox| mailbox.strong_count() > 0);
        let mailbox = Arc::new(AsyncMutex::new(Mailbox::default()));
        chats.insert(chat_id.to_owned(), Arc::downgrade(&mailbox));
        mailbox
    }
}

#[derive(Default)]
pub(crate) struct Mailbox {
    pub active: Option<String>,
    pub controls: RuntimeControls,
}
impl Mailbox {
    pub fn start(&mut self, id: String) {
        self.active = Some(id);
        self.controls = RuntimeControls::default();
    }
    pub fn signal(&self, delivery: Delivery) {
        if delivery == Delivery::Steer {
            self.controls.request_handoff();
        }
    }
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct FollowUp {
    pub request_id: uuid::Uuid,
    pub target: String,
    pub delivery: Delivery,
    pub content: String,
    #[serde(default)]
    pub attachments: Vec<crate::storage::Attachment>,
}
impl FollowUp {
    pub fn response_id(&self) -> String {
        format!("follow-up-{}", self.request_id)
    }
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Receipt {
    pub chat_id: String,
    pub input: FollowUp,
    pub delivered: bool,
}
