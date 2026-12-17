//! Idempotency key claiming, ported from
//! `apps/api/src/lib/idempotency.ts` (`claimIdempotencyKey`) and the
//! `redisIdempotency` module of `apps/api/src/service/defaults.ts`: an
//! atomic Redis `SET key "1" EX <ttl> NX` scoped by team, claiming each key
//! for 24 hours. Used by the crawl endpoint's `x-idempotency-key` handling
//! (`routes/shared.ts` responds 409 `"Idempotency key already used"` when a
//! claim fails).

use firecrawl_types::Config;
use redis::aio::ConnectionManager;
use uuid::Uuid;

use crate::error::QueueError;

/// Expiration for claimed keys: 24 hours
/// (`DEFAULT_IDEMPOTENCY_TTL_SECONDS` in `service/defaults.ts`).
pub const DEFAULT_IDEMPOTENCY_TTL_SECONDS: u64 = 24 * 60 * 60;

/// Fallback Redis URL when `REDIS_URL` is unset.
const DEFAULT_REDIS_URL: &str = "redis://127.0.0.1:6379";

/// Redis-backed idempotency claims. The connection manager is cheaply
/// cloneable and reconnects on its own.
#[derive(Clone)]
pub struct IdempotencyStore {
  conn: ConnectionManager,
  ttl_seconds: u64,
}

impl std::fmt::Debug for IdempotencyStore {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("IdempotencyStore")
      .field("ttl_seconds", &self.ttl_seconds)
      .finish()
  }
}

impl IdempotencyStore {
  /// Connects against `config.redis_url` with the default 24-hour TTL.
  pub async fn connect(config: &Config) -> Result<Self, QueueError> {
    Self::connect_with_ttl(config, DEFAULT_IDEMPOTENCY_TTL_SECONDS).await
  }

  /// Connects with an explicit claim TTL, like the original's
  /// `RedisIdempotencyOptions.ttlSeconds`.
  pub async fn connect_with_ttl(config: &Config, ttl_seconds: u64) -> Result<Self, QueueError> {
    let url = config
      .redis_url
      .clone()
      .unwrap_or_else(|| DEFAULT_REDIS_URL.to_string());
    let conn = crate::connect_redis(&url).await?;
    Ok(Self { conn, ttl_seconds })
  }

  /// The claim TTL in seconds.
  pub const fn ttl_seconds(&self) -> u64 {
    self.ttl_seconds
  }

  /// Atomically claims `key` for `team_id`: `SET idempotency:{team}:{key}
  /// "1" EX <ttl> NX`. Returns `false` when the key was already claimed.
  /// Ported from `redisIdempotency().claim` — the original requires
  /// `REDIS_URL` and throws `"REDIS_URL is not configured"` otherwise; the
  /// port falls back to local Redis like the rest of the queue layer.
  pub async fn claim(&self, key: &str, team_id: &str) -> Result<bool, QueueError> {
    let redis_key = format!("idempotency:{team_id}:{key}");
    let mut conn = self.conn.clone();
    let result: Option<String> = redis::cmd("SET")
      .arg(redis_key)
      .arg("1")
      .arg("EX")
      .arg(self.ttl_seconds)
      .arg("NX")
      .query_async(&mut conn)
      .await?;
    Ok(result.as_deref() == Some("OK"))
  }

  /// Validates an `x-idempotency-key` header value (must be a UUID, like the
  /// original's `isUuid` check) and claims it. Returns `false` for malformed
  /// or duplicate keys — the caller answers 409/400 accordingly, exactly
  /// like `claimIdempotencyKey` in `lib/idempotency.ts`.
  pub async fn claim_idempotency_key(
    &self,
    raw_key: &str,
    team_id: &str,
  ) -> Result<bool, QueueError> {
    if Uuid::parse_str(raw_key).is_err() {
      tracing::debug!("Invalid idempotency key provided in the request headers.");
      return Ok(false);
    }
    self.claim(raw_key, team_id).await
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn default_ttl_matches_the_original() {
    assert_eq!(DEFAULT_IDEMPOTENCY_TTL_SECONDS, 24 * 60 * 60);
  }

  #[test]
  fn uuid_check_accepts_only_uuids() {
    // The middleware path validates before claiming; exercise the same check.
    assert!(Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").is_ok());
    assert!(Uuid::parse_str("01894c61-4b8f-7b3b-8f9e-2a6f9d1c3a55").is_ok());
    assert!(Uuid::parse_str("not-a-uuid").is_err());
    assert!(Uuid::parse_str("").is_err());
  }
}

#[cfg(all(test, feature = "integration"))]
mod integration_tests {
  use super::*;

  fn config() -> Config {
    let mut config = Config::from_env();
    if config.redis_url.is_none() {
      config.redis_url = Some("redis://127.0.0.1:6379".to_string());
    }
    config
  }

  #[tokio::test]
  async fn claims_a_key_exactly_once() {
    let store = IdempotencyStore::connect(&config()).await.expect("connect");
    let key = Uuid::new_v4().to_string();
    assert!(store.claim(&key, "team-test").await.expect("first claim"));
    assert!(!store.claim(&key, "team-test").await.expect("second claim"));
    // Keys are scoped by team.
    assert!(store.claim(&key, "team-other").await.expect("other team"));
  }

  #[tokio::test]
  async fn claim_idempotency_key_rejects_malformed_keys() {
    let store = IdempotencyStore::connect(&config()).await.expect("connect");
    assert!(
      !store
        .claim_idempotency_key("not-a-uuid", "team-test")
        .await
        .expect("malformed key")
    );
    let key = Uuid::new_v4().to_string();
    assert!(
      store
        .claim_idempotency_key(&key, "team-test")
        .await
        .expect("valid key")
    );
    assert!(
      !store
        .claim_idempotency_key(&key, "team-test")
        .await
        .expect("duplicate key")
    );
  }
}
