//! Queue registration for admin adapters. Callbacks run outside the lock so
//! an adapter can register another queue without blocking other adapters.
use std::sync::{Arc, Mutex};
pub type Binder<T> = Arc<dyn Fn(Arc<T>) + Send + Sync>;

struct Entries<T> {
  queues: Vec<Arc<T>>,
  binders: Vec<Binder<T>>,
}

pub struct QueueRegistry<T>(Mutex<Entries<T>>);
impl<T> std::fmt::Debug for QueueRegistry<T> {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    let state = self.0.lock().unwrap_or_else(|e| e.into_inner());
    f.debug_struct("QueueRegistry")
      .field("queues", &state.queues.len())
      .field("adapters", &state.binders.len())
      .finish()
  }
}
impl<T> Default for QueueRegistry<T> {
  fn default() -> Self {
    Self(Mutex::new(Entries {
      queues: Vec::new(),
      binders: Vec::new(),
    }))
  }
}
impl<T> QueueRegistry<T> {
  pub fn register(&self, queue: Arc<T>) {
    let binders = {
      let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
      if state.queues.iter().any(|item| Arc::ptr_eq(item, &queue)) {
        return;
      }
      state.queues.push(queue.clone());
      state.binders.clone()
    };
    for binder in binders {
      binder(queue.clone());
    }
  }
  pub fn bind(&self, binder: Binder<T>) {
    let queues = {
      let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
      state.binders.push(binder.clone());
      state.queues.clone()
    };
    for queue in queues {
      binder(queue);
    }
  }
  pub fn queues(&self) -> Vec<Arc<T>> {
    self
      .0
      .lock()
      .unwrap_or_else(|e| e.into_inner())
      .queues
      .clone()
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::sync::atomic::{AtomicUsize, Ordering};

  #[test]
  fn includes_early_and_late_registrations_once_per_queue_identity() {
    let registry = QueueRegistry::<usize>::default();
    let first = Arc::new(7);
    let observed = Arc::new(AtomicUsize::new(0));
    registry.register(first.clone());
    let counter = observed.clone();
    registry.bind(Arc::new(move |q| {
      counter.fetch_add(*q, Ordering::Relaxed);
    }));
    registry.register(first);
    registry.register(Arc::new(7));
    assert_eq!(observed.load(Ordering::Relaxed), 14);
    assert_eq!(registry.queues().len(), 2);
  }
}
