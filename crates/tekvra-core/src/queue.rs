//! Bounded per-session message queue for `Next` input submitted while a turn runs.
//!
//! The queue is pure session state: it owns ordering, the held flag, and the size bounds, and
//! mints stable `q_<uuidv7 simple>` ids. The session router mutates it; the turn runner drains
//! one non-held prompt per turn boundary. `held` is session-life state and is never persisted.

use tekvra_protocol::{PermissionMode, QUEUE_MAX_ITEM_BYTES, QUEUE_MAX_ITEMS, QueuedPrompt};
use uuid::Uuid;

/// Why a [`MessageQueue`] operation was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueError {
    /// Prompt text is empty or whitespace-only.
    EmptyText,
    /// Prompt text exceeds [`QUEUE_MAX_ITEM_BYTES`].
    TextTooLarge {
        /// Submitted UTF-8 byte length.
        bytes: usize,
        /// Rejected limit.
        limit: usize,
    },
    /// The queue already holds [`QUEUE_MAX_ITEMS`] prompts.
    Full {
        /// Rejected limit.
        limit: usize,
    },
    /// No prompt with this id is queued (already sent, removed, or stale).
    UnknownId(String),
}

impl std::fmt::Display for QueueError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyText => f.write_str("prompt text cannot be empty"),
            Self::TextTooLarge { bytes, limit } => write!(
                f,
                "prompt is {bytes} bytes; the queue limit is {limit} bytes per prompt"
            ),
            Self::Full { limit } => {
                write!(f, "the message queue already holds {limit} prompts")
            }
            Self::UnknownId(id) => write!(f, "queued prompt `{id}` is no longer queued"),
        }
    }
}

impl std::error::Error for QueueError {}

/// Ordered, bounded queue of user prompts waiting behind the active turn.
#[derive(Debug, Default)]
pub struct MessageQueue {
    items: Vec<QueuedPrompt>,
}

impl MessageQueue {
    /// Creates an empty queue.
    #[must_use]
    pub const fn new() -> Self {
        Self { items: Vec::new() }
    }

    /// Restores a persisted snapshot, preserving ids and order.
    ///
    /// `held` is not persisted, so callers that restore a previous session mark every prompt
    /// held themselves before exposing the queue.
    #[must_use]
    pub fn restore(items: Vec<QueuedPrompt>) -> Self {
        Self { items }
    }

    /// Number of queued prompts.
    #[must_use]
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Whether the queue holds no prompts.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Clones the ordered snapshot hosts render and publish.
    #[must_use]
    pub fn snapshot(&self) -> Vec<QueuedPrompt> {
        self.items.clone()
    }

    /// Appends `text` in `mode`, returning the minted `q_<uuidv7 simple>` id.
    ///
    /// Refused when the text is empty/whitespace-only, exceeds [`QUEUE_MAX_ITEM_BYTES`], or the
    /// queue already holds [`QUEUE_MAX_ITEMS`] prompts.
    ///
    /// # Errors
    /// Returns [`QueueError`] for a bound violation.
    pub fn add(
        &mut self,
        text: impl Into<String>,
        mode: PermissionMode,
    ) -> Result<String, QueueError> {
        let text = text.into();
        validate_text(&text)?;
        if self.items.len() >= QUEUE_MAX_ITEMS {
            return Err(QueueError::Full {
                limit: QUEUE_MAX_ITEMS,
            });
        }
        let id = format!("q_{}", Uuid::now_v7().simple());
        self.items.push(QueuedPrompt {
            id: id.clone(),
            text,
            mode,
            held: false,
        });
        Ok(id)
    }

    /// Replaces the text of the queued prompt `id`.
    ///
    /// # Errors
    /// Returns [`QueueError::UnknownId`] when the prompt is no longer queued, or a size error
    /// when the replacement text is empty or oversized.
    pub fn edit(&mut self, id: &str, text: impl Into<String>) -> Result<(), QueueError> {
        let text = text.into();
        validate_text(&text)?;
        let item = self.item_mut(id)?;
        item.text = text;
        Ok(())
    }

    /// Moves the queued prompt `id` to `position`, clamped to the queue bounds.
    ///
    /// # Errors
    /// Returns [`QueueError::UnknownId`] when the prompt is no longer queued.
    pub fn move_to(&mut self, id: &str, position: u32) -> Result<(), QueueError> {
        let from = self.position(id)?;
        let to = (position as usize).min(self.items.len().saturating_sub(1));
        if from != to {
            let item = self.items.remove(from);
            self.items.insert(to, item);
        }
        Ok(())
    }

    /// Removes the queued prompt `id`.
    ///
    /// # Errors
    /// Returns [`QueueError::UnknownId`] when the prompt is no longer queued.
    pub fn remove(&mut self, id: &str) -> Result<(), QueueError> {
        let position = self.position(id)?;
        self.items.remove(position);
        Ok(())
    }

    /// Sets the held flag of the queued prompt `id`.
    ///
    /// # Errors
    /// Returns [`QueueError::UnknownId`] when the prompt is no longer queued.
    pub fn set_held(&mut self, id: &str, held: bool) -> Result<(), QueueError> {
        let item = self.item_mut(id)?;
        item.held = held;
        Ok(())
    }

    /// Clears the held flag on every held prompt, returning how many were released.
    pub fn release_held(&mut self) -> usize {
        let mut released = 0;
        for item in &mut self.items {
            if item.held {
                item.held = false;
                released += 1;
            }
        }
        released
    }

    /// Sends the queued prompt `id` now.
    ///
    /// Idle (`false`): removes and returns the prompt so the caller can run it immediately.
    /// Running (`true`): clears its held flag and moves it to the front, and returns `None`.
    ///
    /// # Errors
    /// Returns [`QueueError::UnknownId`] when the prompt is no longer queued.
    pub fn send_now(&mut self, id: &str, idle: bool) -> Result<Option<QueuedPrompt>, QueueError> {
        let position = self.position(id)?;
        let mut item = self.items.remove(position);
        item.held = false;
        if idle {
            Ok(Some(item))
        } else {
            self.items.insert(0, item);
            Ok(None)
        }
    }

    /// Removes and returns the first prompt with `held == false`, leaving the rest in order.
    #[must_use]
    pub fn pop_due(&mut self) -> Option<QueuedPrompt> {
        let position = self.items.iter().position(|item| !item.held)?;
        Some(self.items.remove(position))
    }

    /// Marks every prompt held, returning how many were newly held.
    pub fn hold_all(&mut self) -> usize {
        let mut newly_held = 0;
        for item in &mut self.items {
            if !item.held {
                item.held = true;
                newly_held += 1;
            }
        }
        newly_held
    }

    /// Puts a prompt that was popped but refused back at the front, held.
    pub(crate) fn requeue_front_held(&mut self, item: QueuedPrompt) {
        let mut item = item;
        item.held = true;
        self.items.insert(0, item);
    }

    fn position(&self, id: &str) -> Result<usize, QueueError> {
        self.items
            .iter()
            .position(|item| item.id == id)
            .ok_or_else(|| QueueError::UnknownId(id.to_string()))
    }

    fn item_mut(&mut self, id: &str) -> Result<&mut QueuedPrompt, QueueError> {
        let position = self.position(id)?;
        Ok(&mut self.items[position])
    }
}

fn validate_text(text: &str) -> Result<(), QueueError> {
    if text.trim().is_empty() {
        return Err(QueueError::EmptyText);
    }
    if text.len() > QUEUE_MAX_ITEM_BYTES {
        return Err(QueueError::TextTooLarge {
            bytes: text.len(),
            limit: QUEUE_MAX_ITEM_BYTES,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MODE: PermissionMode = PermissionMode::Build;

    fn queue_with(texts: &[&str]) -> MessageQueue {
        let mut queue = MessageQueue::new();
        for text in texts {
            queue.add(*text, MODE).expect("add");
        }
        queue
    }

    fn texts(queue: &MessageQueue) -> Vec<String> {
        queue.snapshot().into_iter().map(|item| item.text).collect()
    }

    #[test]
    fn add_mints_simple_uuidv7_ids_and_preserves_order() {
        let mut queue = MessageQueue::new();
        assert!(queue.is_empty());
        let a = queue.add("A", MODE).expect("add A");
        let b = queue.add("B", PermissionMode::Plan).expect("add B");
        assert!(a.starts_with("q_"));
        assert_eq!(a.len(), 34, "q_ + 32 hex digits");
        assert_ne!(a, b);
        assert_eq!(queue.len(), 2);
        let snapshot = queue.snapshot();
        assert_eq!(snapshot[0].text, "A");
        assert_eq!(snapshot[0].mode, MODE);
        assert!(!snapshot[0].held);
        assert_eq!(snapshot[1].mode, PermissionMode::Plan);
        assert_eq!(snapshot[0].id, a);
        assert_eq!(snapshot[1].id, b);
    }

    #[test]
    fn add_refuses_empty_oversize_and_full_bounds() {
        let mut queue = MessageQueue::new();
        assert_eq!(queue.add("   \n", MODE), Err(QueueError::EmptyText));

        let at_limit = "x".repeat(QUEUE_MAX_ITEM_BYTES);
        queue.add(at_limit.clone(), MODE).expect("exact limit");
        let over = "x".repeat(QUEUE_MAX_ITEM_BYTES + 1);
        assert_eq!(
            queue.add(over.clone(), MODE),
            Err(QueueError::TextTooLarge {
                bytes: QUEUE_MAX_ITEM_BYTES + 1,
                limit: QUEUE_MAX_ITEM_BYTES,
            })
        );

        let mut full = MessageQueue::new();
        for index in 0..QUEUE_MAX_ITEMS {
            full.add(format!("p{index}"), MODE).expect("within bound");
        }
        assert_eq!(
            full.add("one too many", MODE),
            Err(QueueError::Full {
                limit: QUEUE_MAX_ITEMS
            })
        );
        assert_eq!(full.len(), QUEUE_MAX_ITEMS);
    }

    #[test]
    fn edit_validates_text_and_unknown_ids() {
        let mut queue = queue_with(&["A", "B"]);
        let id = queue.snapshot()[0].id.clone();
        queue.edit(&id, "A edited").expect("edit");
        assert_eq!(texts(&queue), vec!["A edited".to_string(), "B".to_string()]);
        assert_eq!(queue.edit(&id, "  "), Err(QueueError::EmptyText));
        let over = "y".repeat(QUEUE_MAX_ITEM_BYTES + 1);
        assert!(matches!(
            queue.edit(&id, over),
            Err(QueueError::TextTooLarge { .. })
        ));
        assert_eq!(
            queue.edit("q_missing", "nope"),
            Err(QueueError::UnknownId("q_missing".to_string()))
        );
        // A refused edit leaves the previous text untouched.
        assert_eq!(texts(&queue)[0], "A edited");
    }

    #[test]
    fn move_to_reorders_and_clamps_to_the_bounds() {
        let mut queue = queue_with(&["A", "B", "C"]);
        let ids: Vec<String> = queue.snapshot().into_iter().map(|item| item.id).collect();
        queue.move_to(&ids[2], 0).expect("move C to front");
        assert_eq!(texts(&queue), vec!["C", "A", "B"]);
        queue.move_to(&ids[0], 99).expect("clamp to end");
        assert_eq!(texts(&queue), vec!["C", "B", "A"]);
        let snapshot = queue.snapshot();
        assert_eq!(snapshot[0].id, ids[2]);
        assert_eq!(
            queue.move_to("q_missing", 0),
            Err(QueueError::UnknownId("q_missing".to_string()))
        );
    }

    #[test]
    fn remove_and_set_held_touch_only_the_target() {
        let mut queue = queue_with(&["A", "B", "C"]);
        let ids: Vec<String> = queue.snapshot().into_iter().map(|item| item.id).collect();
        queue.set_held(&ids[1], true).expect("hold B");
        assert!(queue.snapshot()[1].held);
        queue.set_held(&ids[1], false).expect("release B");
        assert!(!queue.snapshot()[1].held);

        queue.remove(&ids[1]).expect("remove B");
        assert_eq!(texts(&queue), vec!["A", "C"]);
        assert_eq!(
            queue.remove(&ids[1]),
            Err(QueueError::UnknownId(ids[1].clone()))
        );
        assert_eq!(
            queue.set_held("q_missing", true),
            Err(QueueError::UnknownId("q_missing".to_string()))
        );
    }

    #[test]
    fn release_held_reports_released_and_hold_all_reports_newly_held() {
        let mut queue = queue_with(&["A", "B", "C"]);
        let ids: Vec<String> = queue.snapshot().into_iter().map(|item| item.id).collect();
        queue.set_held(&ids[0], true).expect("hold A");
        queue.set_held(&ids[2], true).expect("hold C");
        assert_eq!(queue.release_held(), 2);
        assert_eq!(queue.release_held(), 0);
        assert!(queue.snapshot().iter().all(|item| !item.held));

        assert_eq!(queue.hold_all(), 3);
        assert_eq!(
            queue.hold_all(),
            0,
            "already-held prompts are not recounted"
        );
        assert!(queue.snapshot().iter().all(|item| item.held));
    }

    #[test]
    fn send_now_removes_when_idle_and_fronts_when_running() {
        let mut queue = queue_with(&["A", "B", "C"]);
        let ids: Vec<String> = queue.snapshot().into_iter().map(|item| item.id).collect();
        queue.set_held(&ids[1], true).expect("hold B");

        let sent = queue
            .send_now(&ids[1], true)
            .expect("idle send")
            .expect("removed prompt");
        assert_eq!(sent.text, "B");
        assert!(!sent.held);
        assert_eq!(texts(&queue), vec!["A", "C"]);

        queue.set_held(&ids[2], true).expect("hold C");
        assert_eq!(queue.send_now(&ids[2], false).expect("running send"), None);
        let snapshot = queue.snapshot();
        assert_eq!(snapshot[0].id, ids[2]);
        assert!(!snapshot[0].held, "running send clears held");
        assert_eq!(texts(&queue), vec!["C", "A"]);

        assert_eq!(
            queue.send_now("q_missing", true),
            Err(QueueError::UnknownId("q_missing".to_string()))
        );
    }

    #[test]
    fn pop_due_skips_held_prompts_and_keeps_order() {
        let mut queue = queue_with(&["A", "B", "C"]);
        let ids: Vec<String> = queue.snapshot().into_iter().map(|item| item.id).collect();
        queue.set_held(&ids[0], true).expect("hold A");
        queue.set_held(&ids[1], true).expect("hold B");
        assert_eq!(
            queue.pop_due().expect("C is due").text,
            "C",
            "first non-held prompt drains"
        );
        assert!(queue.pop_due().is_none());
        assert_eq!(queue.len(), 2);
    }

    #[test]
    fn requeue_front_held_marks_held_and_restores_the_front() {
        let mut queue = queue_with(&["A"]);
        let item = queue.pop_due().expect("pop A");
        queue.requeue_front_held(item);
        let snapshot = queue.snapshot();
        assert_eq!(snapshot[0].text, "A");
        assert!(snapshot[0].held);
        assert_eq!(texts(&queue), vec!["A"]);
        assert!(queue.pop_due().is_none(), "requeued prompt must not drain");
    }

    #[test]
    fn restore_preserves_ids_and_order() {
        let snapshot = queue_with(&["A", "B"]).snapshot();
        let mut restored = MessageQueue::restore(snapshot.clone());
        for item in &mut restored.items {
            item.held = true;
        }
        let after = restored.snapshot();
        assert_eq!(after, snapshot_with_held(&snapshot, true));
        assert!(restored.pop_due().is_none());
    }

    fn snapshot_with_held(items: &[QueuedPrompt], held: bool) -> Vec<QueuedPrompt> {
        items
            .iter()
            .cloned()
            .map(|mut item| {
                item.held = held;
                item
            })
            .collect()
    }
}
