//! Cancellation-safe limits for active work and a bounded waiting queue.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

#[derive(Debug)]
pub struct Admission {
  active: Arc<Semaphore>,
  waiting: Semaphore,
}

impl Admission {
  pub fn new(active: usize, waiting: usize) -> Self {
    Self {
      active: Arc::new(Semaphore::new(active.clamp(1, Semaphore::MAX_PERMITS))),
      waiting: Semaphore::new(waiting.min(Semaphore::MAX_PERMITS)),
    }
  }

  pub fn available(&self) -> usize {
    self.active.available_permits()
  }

  pub async fn acquire(&self, wait: Duration) -> Option<OwnedSemaphorePermit> {
    if let Ok(permit) = Arc::clone(&self.active).try_acquire_owned() {
      return Some(permit);
    }
    let _waiting = self.waiting.try_acquire().ok()?;
    tokio::time::timeout(wait, Arc::clone(&self.active).acquire_owned())
      .await
      .ok()?
      .ok()
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[tokio::test]
  async fn configured_waiting_room_drains_a_burst() -> Result<(), &'static str> {
    let gate = Admission::new(2, 4);
    let first = gate
      .acquire(Duration::ZERO)
      .await
      .ok_or("first active slot")?;
    let second = gate
      .acquire(Duration::ZERO)
      .await
      .ok_or("second active slot")?;
    let mut waiting = Vec::new();
    for _ in 0..4 {
      let mut request = Box::pin(gate.acquire(Duration::from_secs(5)));
      assert!(
        std::future::poll_fn(|cx| {
          use std::future::Future;
          std::task::Poll::Ready(request.as_mut().poll(cx).is_pending())
        })
        .await
      );
      waiting.push(request);
    }

    assert!(gate.acquire(Duration::ZERO).await.is_none());
    drop((first, second));
    for request in waiting {
      assert!(request.await.is_some());
    }
    assert_eq!(gate.available(), 2);
    Ok(())
  }

  #[tokio::test]
  async fn bounds_waiters_and_releases_cancelled_requests() -> Result<(), &'static str> {
    let gate = Admission::new(1, 1);
    let held = gate.acquire(Duration::ZERO).await.ok_or("active slot")?;
    let mut waiting = Box::pin(gate.acquire(Duration::from_secs(5)));
    assert!(
      std::future::poll_fn(|cx| {
        use std::future::Future;
        std::task::Poll::Ready(waiting.as_mut().poll(cx).is_pending())
      })
      .await
    );
    assert!(gate.acquire(Duration::from_secs(5)).await.is_none());
    drop(waiting);
    assert!(gate.acquire(Duration::from_millis(1)).await.is_none());
    drop(held);
    assert!(gate.acquire(Duration::ZERO).await.is_some());
    Ok(())
  }
}
