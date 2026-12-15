/// Tracks whether live catalog metadata is current with the session message count.
#[derive(Default)]
pub struct WorkProvenance {
    message_count: usize,
}

impl WorkProvenance {
    pub fn matches_message_count(&self, count: usize) -> bool {
        self.message_count == count
    }

    pub fn from_message_count(message_count: usize) -> Self {
        Self {
            message_count,
        }
    }

    pub fn observe(&mut self, message_count: usize) {
        self.message_count = message_count;
    }
}
