//! Typed state slots on `GlobalContext` for subsystems that live in crates above `refact-lsp`.
//!
//! Core cannot name those subsystems' state types, so it keeps one slot per type instead of a
//! field: the owning crate asks for its `T` and gets the context's single instance, created with
//! `T::default()` on first use.

use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

#[derive(Default)]
pub struct Slots {
    slots: Mutex<HashMap<TypeId, Arc<dyn Any + Send + Sync>>>,
}

impl Slots {
    /// This context's `T`, created on first use.
    pub fn get_or_default<T: Default + Send + Sync + 'static>(&self) -> Arc<T> {
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        slots
            .entry(TypeId::of::<T>())
            .or_insert_with(|| Arc::new(T::default()))
            .clone()
            .downcast::<T>()
            .unwrap_or_else(|_| unreachable!("a slot holds the type it is keyed by"))
    }

    /// This context's `T`, if something created it.
    pub fn get<T: Send + Sync + 'static>(&self) -> Option<Arc<T>> {
        let slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        slots.get(&TypeId::of::<T>()).cloned().map(|slot| {
            slot.downcast::<T>()
                .unwrap_or_else(|_| unreachable!("a slot holds the type it is keyed by"))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct Counter(AtomicUsize);

    #[derive(Default)]
    struct Other(AtomicUsize);

    #[test]
    fn one_instance_per_type_and_context() {
        let slots = Slots::default();
        assert!(slots.get::<Counter>().is_none());
        slots
            .get_or_default::<Counter>()
            .0
            .fetch_add(1, Ordering::SeqCst);
        slots
            .get_or_default::<Counter>()
            .0
            .fetch_add(1, Ordering::SeqCst);
        assert_eq!(slots.get::<Counter>().unwrap().0.load(Ordering::SeqCst), 2);
        assert_eq!(slots.get_or_default::<Other>().0.load(Ordering::SeqCst), 0);
        assert!(Slots::default().get::<Counter>().is_none());
    }
}
