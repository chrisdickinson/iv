//! A conversation's inbox: what arrives for the model while it works.
//!
//! Detached jobs post how they ended, and a UI posts what the user types
//! while the conversation runs. The Facilitator drains the inbox at each
//! turn boundary, before it asks the provider for the next message, and the
//! conversation can't quiesce while the inbox holds anything or a job is
//! open: it waits for the next arrival instead.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use tokio::sync::Notify;

use crate::jobs::{self, Job, Outcome};

/// Something for the model.
#[derive(Debug)]
pub enum Item {
    /// What the user said while the conversation ran.
    User(String),
    /// How a detached job ended.
    JobEnded(Arc<Job>, Outcome),
}

#[derive(Debug, Default)]
pub struct Inbox {
    items: Mutex<VecDeque<Item>>,
    /// One waiter, the Facilitator; a permit left by a post with nobody
    /// waiting wakes the next wait, which then finds the item.
    arrived: Notify,
}

impl Inbox {
    pub fn post(&self, item: Item) {
        self.lock().push_back(item);
        self.arrived.notify_one();
    }

    /// Posts what the user said.
    pub fn say(&self, text: impl Into<String>) {
        self.post(Item::User(text.into()));
    }

    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    /// Removes the notice of job `id`, e.g. once `job_wait` has returned
    /// how it ended.
    pub(crate) fn withdraw(&self, id: &str) {
        self.lock()
            .retain(|item| !matches!(item, Item::JobEnded(job, _) if job.id == id));
    }

    /// Takes everything, as the messages to put before the next turn: each
    /// thing the user said, in order, and the jobs that ended between them
    /// as one notice.
    pub fn drain(&self) -> Vec<String> {
        let items: Vec<Item> = self.lock().drain(..).collect();
        let mut messages = Vec::new();
        let mut ended = Vec::new();
        for item in items {
            match item {
                Item::JobEnded(job, outcome) => ended.push((job, outcome)),
                Item::User(text) => {
                    messages.extend(jobs::notice(&std::mem::take(&mut ended)));
                    messages.push(text);
                }
            }
        }
        messages.extend(jobs::notice(&ended));
        messages
    }

    /// Waits until the inbox holds something.
    pub async fn arrival(&self) {
        while self.is_empty() {
            self.arrived.notified().await;
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, VecDeque<Item>> {
        self.items
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn test_user_messages_keep_their_place() {
        let inbox = Inbox::default();
        inbox.say("first");
        inbox.say("second");
        assert_eq!(inbox.drain(), ["first", "second"]);
        assert!(inbox.is_empty());
    }

    #[tokio::test]
    async fn test_a_post_before_the_wait_isnt_missed() {
        let inbox = Arc::new(Inbox::default());
        inbox.say("early");
        tokio::time::timeout(Duration::from_secs(1), inbox.arrival())
            .await
            .unwrap();
        let later = {
            let inbox = inbox.clone();
            tokio::spawn(async move { inbox.arrival().await })
        };
        inbox.drain();
        tokio::task::yield_now().await;
        assert!(!later.is_finished());
        inbox.say("late");
        tokio::time::timeout(Duration::from_secs(1), later)
            .await
            .unwrap()
            .unwrap();
    }
}
