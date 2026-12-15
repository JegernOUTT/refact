use std::sync::Arc;

use crate::call_validation::ChatMessage;

#[derive(Clone, Default)]
pub(in crate::chat) struct History(Option<Arc<Node>>);

struct Node {
    priority: u64,
    count: usize,
    message: Arc<ChatMessage>,
    left: History,
    right: History,
}

impl History {
    pub(in crate::chat) fn from_slice(messages: &[ChatMessage]) -> Self {
        let mut history = Self::default();
        for message in messages {
            history.insert(history.len(), message);
        }
        history
    }

    pub(in crate::chat) fn len(&self) -> usize {
        self.0.as_ref().map_or(0, |node| node.count)
    }

    pub(in crate::chat) fn insert(&mut self, index: usize, message: &ChatMessage) {
        let (left, right) = self.split(index);
        let middle = Self::new(
            rand::random(),
            Arc::new(message.clone()),
            Self::default(),
            Self::default(),
        );
        *self = left.join(&middle).join(&right);
    }

    pub(in crate::chat) fn replace(&mut self, index: usize, message: &ChatMessage) {
        let (left, rest) = self.split(index);
        let (_, right) = rest.split(1);
        let middle = Self::new(
            rand::random(),
            Arc::new(message.clone()),
            Self::default(),
            Self::default(),
        );
        *self = left.join(&middle).join(&right);
    }

    pub(in crate::chat) fn remove(&mut self, index: usize) {
        let (left, rest) = self.split(index);
        let (_, right) = rest.split(1);
        *self = left.join(&right);
    }

    pub(in crate::chat) fn truncate(&mut self, length: usize) {
        *self = self.split(length).0;
    }

    pub(in crate::chat) fn iter(&self) -> impl Iterator<Item = &ChatMessage> {
        let mut pending = Vec::new();
        let mut next = self.0.as_deref();
        std::iter::from_fn(move || loop {
            if let Some(node) = next {
                pending.push(node);
                next = node.left.0.as_deref();
            } else {
                let node = pending.pop()?;
                next = node.right.0.as_deref();
                return Some(node.message.as_ref());
            }
        })
    }

    fn new(priority: u64, message: Arc<ChatMessage>, left: Self, right: Self) -> Self {
        Self(Some(Arc::new(Node {
            priority,
            count: left.len() + 1 + right.len(),
            message,
            left,
            right,
        })))
    }

    fn split(&self, index: usize) -> (Self, Self) {
        if index == 0 {
            return (Self::default(), self.clone());
        }
        if index >= self.len() {
            return (self.clone(), Self::default());
        }
        let node = self.0.as_ref().unwrap();
        let count_left = node.left.len();
        if index <= count_left {
            let (left, right) = node.left.split(index);
            (
                left,
                Self::new(
                    node.priority,
                    node.message.clone(),
                    right,
                    node.right.clone(),
                ),
            )
        } else {
            let (left, right) = node.right.split(index - count_left - 1);
            (
                Self::new(node.priority, node.message.clone(), node.left.clone(), left),
                right,
            )
        }
    }

    fn join(&self, other: &Self) -> Self {
        let Some(left) = self.0.as_ref() else {
            return other.clone();
        };
        let Some(right) = other.0.as_ref() else {
            return self.clone();
        };
        if left.priority >= right.priority {
            Self::new(
                left.priority,
                left.message.clone(),
                left.left.clone(),
                left.right.join(other),
            )
        } else {
            Self::new(
                right.priority,
                right.message.clone(),
                self.join(&right.left),
                right.right.clone(),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(index: usize) -> ChatMessage {
        ChatMessage::new("user".into(), index.to_string())
    }

    fn texts(history: &History) -> Vec<String> {
        history
            .iter()
            .map(|message| message.content.content_text_only())
            .collect()
    }

    #[test]
    fn old_view_stays_immutable_through_inserts_replaces_and_truncation() {
        let mut live = History::from_slice(&(0..1000).map(message).collect::<Vec<_>>());
        let captured = live.clone();
        live.insert(100, &message(1000));
        live.replace(101, &message(1001));
        live.remove(102);
        live.truncate(200);
        let mut expected = (0..1000).map(|index| index.to_string()).collect::<Vec<_>>();
        assert_eq!(texts(&captured), expected);
        expected.insert(100, "1000".into());
        expected[101] = "1001".into();
        expected.remove(102);
        expected.truncate(200);
        assert_eq!(texts(&live), expected);
    }
}
