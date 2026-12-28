//! Dragonfly/Redis cache layer for lullaby.
//!
//! Provides fast ephemeral storage for rate limiting, WebAuthn challenges,
//! OTP state, and session caching. Falls back gracefully when unavailable.
//!
//! A circuit breaker keeps a lost cache from slowing every request: a command that times out or
//! loses its connection drops that connection, every later command fails at once, and one
//! background task reconnects. The one exception: after a connection was closed (not after a
//! timeout), commands wait up to `CLOSED_WAIT` for the first reconnect attempt, because a healthy
//! cache closes connections too (idle timeout, restart, failover, `CLIENT KILL`).

use lullaby_common::{CacheConfig, Error, Result};
use redis::aio::MultiplexedConnection;
use redis::{AsyncCommands, AsyncConnectionConfig, RedisError, RedisResult};
use std::future::Future;
use std::sync::{Arc, PoisonError, RwLock, Weak};
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// The capped set of last-seen times of [`CacheStore::recent_add`]. `KEYS[1]` is the sorted set;
/// `ARGV` is the member, now (whole seconds), the span in seconds and the cap. It drops members
/// last seen at or before `now - span`, moves a present member's time forward (never back), adds a
/// new one while the set holds fewer than `cap`, keeps the key for `span` and returns its size.
/// Every key it touches is `KEYS[1]`.
pub const RECENT_ADD_SCRIPT: &str = r#"
local now = tonumber(ARGV[2])
local span = tonumber(ARGV[3])
redis.call('ZREMRANGEBYSCORE', KEYS[1], '-inf', now - span)
local seen = redis.call('ZSCORE', KEYS[1], ARGV[1])
if seen then
  if tonumber(seen) < now then
    redis.call('ZADD', KEYS[1], now, ARGV[1])
  end
elseif redis.call('ZCARD', KEYS[1]) < tonumber(ARGV[4]) then
  redis.call('ZADD', KEYS[1], now, ARGV[1])
end
redis.call('EXPIRE', KEYS[1], span)
return redis.call('ZCARD', KEYS[1])
"#;

/// One connection attempt, including the protocol handshake.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// One command. No caller uses a blocking command, so a reply later than this means the
/// connection is lost, and the caller's fallback is better than waiting. It is well above what a
/// slow but working cache takes, so that one is left alone.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(1);
/// The whole first connect at boot (`BOOT_ATTEMPTS` attempts and the pauses between them).
const BOOT_CONNECT_BUDGET: Duration = Duration::from_secs(10);
const BOOT_ATTEMPTS: u32 = 3;
const BOOT_PAUSE: Duration = Duration::from_millis(500);
/// Retry pauses while nothing has answered since boot.
const RECONNECT_FIRST_DELAY: Duration = Duration::from_secs(5);
const RECONNECT_MAX_DELAY: Duration = Duration::from_secs(60);
/// Retry pauses after a working connection was lost: short, so recovery is noticed quickly.
const PROBE_FIRST_PAUSE: Duration = Duration::from_millis(100);
const PROBE_MAX_PAUSE: Duration = Duration::from_secs(1);
/// How long after a closed connection commands wait for the first attempt to replace it. Counted
/// from the loss, not per command. It covers connect, setup and `PING` to a healthy cache over a
/// network; an attempt that fails releases the waiters sooner.
const CLOSED_WAIT: Duration = Duration::from_millis(500);
/// How often a continuing outage is logged.
const OUTAGE_LOG_EVERY: Duration = Duration::from_secs(60);
const NOT_CONNECTED: &str = "Cache is not connected";

/// The connection, as the circuit breaker sees it.
enum Link {
    /// Disabled, or nothing has answered since boot. Methods answer as for an empty cache
    /// (`set_if_absent` is an error).
    Never,
    /// The breaker is closed. `epoch` tells this connection's failures from those of one already
    /// replaced.
    Up {
        client: redis::Client,
        conn: MultiplexedConnection,
        epoch: u64,
        since: Instant,
        /// The connection this one replaced died as soon as it was made.
        replaced_young: bool,
    },
    /// The breaker is open: the connection was lost and `reconnect` is replacing it. Every method
    /// is an error at once, as a command that timed out is, except while `first_attempt` is set.
    Lost { first_attempt: Option<FirstAttempt> },
}

/// The first attempt to replace a closed connection, which commands wait for.
#[derive(Clone)]
struct FirstAttempt {
    /// Its sender is dropped once the attempt has set the link.
    done: watch::Receiver<()>,
    until: tokio::time::Instant,
}

/// The link at one moment, without its lock.
enum Now {
    Never,
    Up(MultiplexedConnection, u64),
    Replacing(FirstAttempt),
    Lost,
}

impl Link {
    fn up(
        client: redis::Client,
        conn: MultiplexedConnection,
        epoch: u64,
        replaced_young: bool,
    ) -> Self {
        Self::Up {
            client,
            conn,
            epoch,
            since: Instant::now(),
            replaced_young,
        }
    }
}

/// Replace the link. The lock is only ever held to read or swap it, never across an `await`.
fn set_link(slot: &RwLock<Link>, link: Link) {
    *slot.write().unwrap_or_else(PoisonError::into_inner) = link;
}

async fn connect_once(client: &redis::Client) -> RedisResult<MultiplexedConnection> {
    let config = AsyncConnectionConfig::new().set_connection_timeout(CONNECT_TIMEOUT);
    client
        .get_multiplexed_async_connection_with_config(&config)
        .await
}

async fn try_connect(client: &redis::Client) -> std::result::Result<MultiplexedConnection, String> {
    let attempts = async {
        let mut attempt = 1;
        loop {
            match connect_once(client).await {
                Ok(conn) => return Ok(conn),
                Err(e) if attempt >= BOOT_ATTEMPTS => return Err(e.to_string()),
                Err(_) => tokio::time::sleep(BOOT_PAUSE).await,
            }
            attempt += 1;
        }
    };
    tokio::time::timeout(BOOT_CONNECT_BUDGET, attempts)
        .await
        .unwrap_or_else(|_| {
            Err(format!(
                "no answer within {}s",
                BOOT_CONNECT_BUDGET.as_secs()
            ))
        })
}

/// A new connection that answers `PING` in time.
async fn probe(client: &redis::Client) -> std::result::Result<MultiplexedConnection, String> {
    let mut conn = connect_once(client).await.map_err(|e| e.to_string())?;
    let ping = redis::cmd("PING");
    match tokio::time::timeout(COMMAND_TIMEOUT, ping.query_async::<()>(&mut conn)).await {
        Ok(Ok(())) => Ok(conn),
        // An ACL user without `PING` still got an answer.
        Ok(Err(e)) if e.code() == Some("NOPERM") => Ok(conn),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("PING timed out".to_string()),
    }
}

/// The one background task of an open breaker: connect, `PING`, swap the connection in. It ends
/// then, or when the store is gone. `first_attempt` is held while commands may be waiting; `young`
/// and `flapping` say that the lost connection, and also the one before it, died as soon as made.
async fn reconnect(
    slot: Weak<RwLock<Link>>,
    client: redis::Client,
    epoch: u64,
    young: bool,
    flapping: bool,
    mut first_attempt: Option<watch::Sender<()>>,
) {
    // A cache that answers `PING` but drops commands must not cause a reconnect loop. One
    // connection that dies young is replaced at once; a second in a row is not.
    if flapping {
        tokio::time::sleep(PROBE_MAX_PAUSE).await;
    }
    let started = Instant::now();
    let mut logged: Option<Instant> = None;
    let mut pause = PROBE_FIRST_PAUSE;
    while slot.strong_count() > 0 {
        match probe(&client).await {
            Ok(conn) => {
                if let Some(slot) = slot.upgrade() {
                    set_link(&slot, Link::up(client, conn, epoch, young));
                    tracing::info!(
                        after_ms = started.elapsed().as_millis() as u64,
                        "Reconnected to the cache"
                    );
                }
                return;
            }
            Err(e) => {
                // Release whoever waits for this attempt: from here on, commands fail at once.
                if let Some(done) = first_attempt.take() {
                    if let Some(slot) = slot.upgrade() {
                        set_link(
                            &slot,
                            Link::Lost {
                                first_attempt: None,
                            },
                        );
                    }
                    drop(done);
                }
                if logged.is_none_or(|at| at.elapsed() >= OUTAGE_LOG_EVERY) {
                    tracing::warn!(error = %e, "Cache still unavailable");
                    logged = Some(Instant::now());
                }
                tokio::time::sleep(pause).await;
                pause = (pause * 2).min(PROBE_MAX_PAUSE);
            }
        }
    }
}

fn failed(what: &str, why: impl std::fmt::Display) -> Error {
    Error::Storage(format!("Cache {what} failed: {why}"))
}

/// True when `e` says the connection is no good, not that the cache refused the command.
fn connection_lost(e: &RedisError) -> bool {
    e.is_io_error() || e.is_unrecoverable_error()
}

/// Cache store backed by Dragonfly/Redis.
///
/// All methods are async and return `Result`. Callers should treat cache
/// failures as non-fatal — fall back to PostgreSQL `temp_data` table.
///
/// A command waits at most `COMMAND_TIMEOUT`, and a timed-out write may still have been applied.
/// After a lost connection every method, on every clone, is an error at once until the background
/// reconnect succeeds; after a closed one, methods first wait up to `CLOSED_WAIT` for it.
#[derive(Clone)]
pub struct CacheStore {
    link: Arc<RwLock<Link>>,
    default_ttl: u64,
}

impl CacheStore {
    /// Connect to Dragonfly/Redis. Returns a CacheStore even if connection fails
    /// (methods will return errors, callers fall back to PostgreSQL).
    pub async fn connect(config: &CacheConfig) -> Self {
        if !config.enabled {
            tracing::info!("Cache layer disabled — using PostgreSQL for temp data");
            return Self {
                link: Arc::new(RwLock::new(Link::Never)),
                default_ttl: config.default_ttl_secs,
            };
        }

        // Dragonfly speaks the Redis protocol, so REDIS_URL works as well.
        let url = ["DRAGONFLY_URL", "REDIS_URL"]
            .iter()
            .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
            .unwrap_or_else(|| config.url.clone());

        if url.is_empty() {
            tracing::warn!("Cache enabled but no URL configured — falling back to PostgreSQL");
            return Self {
                link: Arc::new(RwLock::new(Link::Never)),
                default_ttl: config.default_ttl_secs,
            };
        }

        Self::connect_url(&url, config.default_ttl_secs).await
    }

    /// Connect to `url` without ever waiting on it for long. Each attempt and each command time
    /// out (`CONNECT_TIMEOUT`, `COMMAND_TIMEOUT`), so a cache that accepts the connection but
    /// never answers cannot hang boot or a request. When the first attempt fails, the store starts
    /// unavailable (callers fall back to PostgreSQL or in-process counters) and a background task
    /// keeps trying, with a growing pause up to `RECONNECT_MAX_DELAY`, until it connects.
    ///
    /// Found 5 Nov 2026: a production Dragonfly restart left Lullaby stuck at boot in
    /// `ConnectionManager::new`, so every replacement container was killed by its health check
    /// and sign-in answered 502 for about eight minutes.
    pub async fn connect_url(url: &str, default_ttl: u64) -> Self {
        let store = Self {
            link: Arc::new(RwLock::new(Link::Never)),
            default_ttl,
        };
        let client = match redis::Client::open(url) {
            Ok(client) => client,
            Err(e) => {
                tracing::error!("Invalid cache URL: {} — falling back to PostgreSQL", e);
                return store;
            }
        };
        match try_connect(&client).await {
            Ok(conn) => {
                tracing::info!("Connected to Dragonfly/Redis cache");
                set_link(&store.link, Link::up(client, conn, 0, false));
            }
            Err(e) => {
                tracing::error!(
                    "Failed to connect to cache: {} — falling back to PostgreSQL and retrying in the background",
                    e
                );
                let slot = store.link.clone();
                tokio::spawn(async move {
                    let mut delay = RECONNECT_FIRST_DELAY;
                    loop {
                        tokio::time::sleep(delay).await;
                        match try_connect(&client).await {
                            Ok(conn) => {
                                set_link(&slot, Link::up(client, conn, 0, false));
                                tracing::info!(
                                    "Connected to Dragonfly/Redis cache (background retry)"
                                );
                                return;
                            }
                            Err(e) => {
                                tracing::warn!(error = %e, retry_in_secs = delay.as_secs(), "cache still unavailable");
                                delay = (delay * 2).min(RECONNECT_MAX_DELAY);
                            }
                        }
                    }
                });
            }
        }
        store
    }

    fn now(&self) -> Now {
        match &*self.link.read().unwrap_or_else(PoisonError::into_inner) {
            Link::Never => Now::Never,
            Link::Up { conn, epoch, .. } => Now::Up(conn.clone(), *epoch),
            Link::Lost {
                first_attempt: Some(attempt),
            } if attempt.until > tokio::time::Instant::now() => Now::Replacing(attempt.clone()),
            Link::Lost { .. } => Now::Lost,
        }
    }

    /// The link, after waiting out the first attempt to replace a closed connection. Never
    /// `Replacing`, and never more than one wait.
    async fn settled(&self) -> Now {
        match self.now() {
            Now::Replacing(mut attempt) => {
                // Ends when the sender is dropped or at `until`; the link says which.
                let _ = tokio::time::timeout_at(attempt.until, attempt.done.changed()).await;
                match self.now() {
                    Now::Replacing(_) => Now::Lost,
                    now => now,
                }
            }
            now => now,
        }
    }

    /// Run one command through the circuit breaker. `Ok(None)`: no cache has connected. After a
    /// lost connection this is an error without any I/O (after a closed one, see `settled`). The
    /// command itself is sent once, never again.
    async fn run<T, F>(
        &self,
        what: &str,
        command: impl FnOnce(MultiplexedConnection) -> F,
    ) -> Result<Option<T>>
    where
        F: Future<Output = RedisResult<T>>,
    {
        let (conn, epoch) = match self.settled().await {
            Now::Never => return Ok(None),
            Now::Up(conn, epoch) => (conn, epoch),
            Now::Replacing(_) | Now::Lost => return Err(failed(what, NOT_CONNECTED)),
        };
        match tokio::time::timeout(COMMAND_TIMEOUT, command(conn)).await {
            Ok(Ok(value)) => Ok(Some(value)),
            Ok(Err(e)) => {
                if connection_lost(&e) {
                    self.open_breaker(epoch, &e.to_string(), e.is_connection_dropped());
                }
                Err(failed(what, e))
            }
            Err(_) => {
                self.open_breaker(epoch, "timed out", false);
                Err(failed(what, "timed out"))
            }
        }
    }

    /// Drop connection `epoch` and start the one task that replaces it. Several commands in flight
    /// on it can fail together; only the first of them finds it still in place. `closed`: the
    /// connection was closed rather than silent, so commands wait for the first attempt.
    fn open_breaker(&self, epoch: u64, why: &str, closed: bool) {
        let mut link = self.link.write().unwrap_or_else(PoisonError::into_inner);
        if !matches!(&*link, Link::Up { epoch: current, .. } if *current == epoch) {
            return;
        }
        let lost = Link::Lost {
            first_attempt: None,
        };
        let Link::Up {
            client,
            since,
            replaced_young,
            ..
        } = std::mem::replace(&mut *link, lost)
        else {
            return;
        };
        let young = since.elapsed() < PROBE_MAX_PAUSE;
        let flapping = young && replaced_young;
        let mut sender = None;
        if closed && !flapping {
            let (tx, done) = watch::channel(());
            let until = tokio::time::Instant::now() + CLOSED_WAIT;
            *link = Link::Lost {
                first_attempt: Some(FirstAttempt { done, until }),
            };
            sender = Some(tx);
        }
        drop(link);
        tracing::warn!(error = %why, "Cache connection lost; reconnecting");
        tokio::spawn(reconnect(
            Arc::downgrade(&self.link),
            client,
            epoch + 1,
            young,
            flapping,
            sender,
        ));
    }

    /// Check if cache is connected and available. Callers refuse on `false`, so this waits for a
    /// closed connection to be replaced as a command does.
    pub async fn is_available(&self) -> bool {
        matches!(self.settled().await, Now::Up(..))
    }

    /// Store a value with TTL (seconds). Returns Ok(true) if stored in cache.
    pub async fn set(&self, key: &str, value: &str, ttl_secs: u64) -> Result<bool> {
        let ttl = if ttl_secs == 0 {
            self.default_ttl
        } else {
            ttl_secs
        };

        let stored = self
            .run("set", |mut conn| async move {
                conn.set_ex::<_, _, ()>(key, value, ttl).await
            })
            .await?;
        Ok(stored.is_some())
    }

    /// Store `value` under `key` for `ttl_secs` only when the key is not set (`SET NX EX`), in
    /// one atomic command. `Ok(true)`: this call set it. `Ok(false)`: it already existed.
    ///
    /// Unlike [`CacheStore::set`], a missing connection is an error, not `Ok(false)`: callers use
    /// this to claim something exactly once, and "no cache" must not look like "already
    /// claimed" or like "claimed".
    pub async fn set_if_absent(&self, key: &str, value: &str, ttl_secs: u64) -> Result<bool> {
        let reply = self
            .run("set_if_absent", |mut conn| async move {
                redis::cmd("SET")
                    .arg(key)
                    .arg(value)
                    .arg("NX")
                    .arg("EX")
                    .arg(ttl_secs.max(1))
                    .query_async::<Option<String>>(&mut conn)
                    .await
            })
            .await?;
        match reply {
            Some(reply) => Ok(reply.is_some()),
            None => Err(Error::Storage(NOT_CONNECTED.to_string())),
        }
    }

    /// Get a value by key. Returns None if not found or cache unavailable.
    pub async fn get(&self, key: &str) -> Result<Option<String>> {
        let value = self
            .run("get", |mut conn| async move {
                conn.get::<_, Option<String>>(key).await
            })
            .await?;
        Ok(value.flatten())
    }

    /// Delete a key. Returns Ok(true) if deleted from cache.
    pub async fn delete(&self, key: &str) -> Result<bool> {
        let deleted = self
            .run(
                "delete",
                |mut conn| async move { conn.del::<_, i64>(key).await },
            )
            .await?;
        Ok(deleted.is_some_and(|n| n > 0))
    }

    /// Check if a key exists.
    pub async fn exists(&self, key: &str) -> Result<bool> {
        let exists = self
            .run("exists", |mut conn| async move {
                conn.exists::<_, bool>(key).await
            })
            .await?;
        Ok(exists.unwrap_or(false))
    }

    /// Increment a counter with TTL (for rate limiting).
    /// Returns the new count after increment.
    pub async fn incr_with_ttl(&self, key: &str, ttl_secs: u64) -> Result<Option<u64>> {
        // INCR + EXPIRE in a pipeline for atomicity
        let reply = self
            .run("incr", |mut conn| async move {
                redis::pipe()
                    .atomic()
                    .incr(key, 1u64)
                    .expire(key, ttl_secs as i64)
                    .query_async::<(u64, bool)>(&mut conn)
                    .await
            })
            .await?;
        Ok(reply.map(|(count, _)| count))
    }

    /// Add `by` to the counter at `key` and set its TTL, atomically; the counter afterwards.
    /// `Ok(None)`: no cache connected.
    pub async fn incr_by_with_ttl(&self, key: &str, by: u64, ttl_secs: u64) -> Result<Option<u64>> {
        let reply = self
            .run("incr", |mut conn| async move {
                redis::pipe()
                    .atomic()
                    .incr(key, by)
                    .expire(key, ttl_secs as i64)
                    .query_async::<(u64, bool)>(&mut conn)
                    .await
            })
            .await?;
        Ok(reply.map(|(count, _)| count))
    }

    /// Take `by` back off the counter at `key` (a refused charge). A counter that is gone stays
    /// gone. `Ok(None)`: no cache connected.
    pub async fn decr_by(&self, key: &str, by: u64) -> Result<Option<()>> {
        let reply = self
            .run("decr", |mut conn| async move {
                redis::cmd("DECRBY")
                    .arg(key)
                    .arg(by)
                    .query_async::<i64>(&mut conn)
                    .await
            })
            .await?;
        Ok(reply.map(|_| ()))
    }

    /// Count `member` as seen at `now` in the set at `key`, and return how many distinct members
    /// were seen in the last `span` seconds (`now - span` excluded). A member already in the set is
    /// not counted twice; a new member while the set holds `cap` is not added (the size stays
    /// `cap`, so the caller reads "at least cap"). Members older than the span are dropped first, so
    /// the count is exact and the key never outgrows the cap. `Ok(None)`: no cache connected.
    ///
    /// One `EVAL` over one key, declared in `KEYS[1]` (Dragonfly refuses a script that builds its
    /// keys inside), so the check and the write cannot interleave with another caller's.
    pub async fn recent_add(
        &self,
        key: &str,
        member: &str,
        now: u64,
        span: u64,
        cap: u64,
    ) -> Result<Option<u64>> {
        self.run("recent_add", |mut conn| async move {
            redis::Script::new(RECENT_ADD_SCRIPT)
                .key(key)
                .arg(member)
                .arg(now)
                .arg(span.max(1))
                .arg(cap)
                .invoke_async::<u64>(&mut conn)
                .await
        })
        .await
    }

    /// How many members of the set at `key` were seen in the last `span` seconds before `now`
    /// (`ZCOUNT`), 0 when it does not exist. `Ok(None)`: no cache connected. The read side of
    /// [`CacheStore::recent_add`].
    pub async fn recent_count(&self, key: &str, now: u64, span: u64) -> Result<Option<u64>> {
        self.run("recent_count", |mut conn| async move {
            redis::cmd("ZCOUNT")
                .arg(key)
                .arg(format!("({}", now.saturating_sub(span)))
                .arg("+inf")
                .query_async::<u64>(&mut conn)
                .await
        })
        .await
    }

    /// The counters at `first` and `second` in one round trip (`MGET`), 0 for one that does not
    /// exist. `Ok(None)`: no cache connected.
    pub async fn get_counts(&self, first: &str, second: &str) -> Result<Option<(u64, u64)>> {
        let counts = self
            .run("get_counts", |mut conn| async move {
                redis::cmd("MGET")
                    .arg(first)
                    .arg(second)
                    .query_async::<(Option<u64>, Option<u64>)>(&mut conn)
                    .await
            })
            .await?;
        Ok(counts.map(|(a, b)| (a.unwrap_or(0), b.unwrap_or(0))))
    }

    /// Get current count for a rate limit key without incrementing.
    pub async fn get_count(&self, key: &str) -> Result<Option<u64>> {
        let count = self
            .run("get_count", |mut conn| async move {
                conn.get::<_, Option<u64>>(key).await
            })
            .await?;
        Ok(count.flatten())
    }

    /// Get TTL remaining for a key (seconds). Returns None if key doesn't exist.
    pub async fn ttl(&self, key: &str) -> Result<Option<i64>> {
        let ttl = self
            .run(
                "ttl",
                |mut conn| async move { conn.ttl::<_, i64>(key).await },
            )
            .await?;
        Ok(ttl.filter(|ttl| *ttl >= 0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::SeqCst};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A server that accepts the connection and never answers (the 5 Nov 2026 hang): connect
    /// gives up within its budget and the store starts unavailable instead of blocking boot.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_cache_that_never_answers_does_not_hang_connect() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                held.push(socket); // keep it open, say nothing
            }
        });
        let started = Instant::now();
        let store = tokio::time::timeout(
            Duration::from_secs(20),
            CacheStore::connect_url(&format!("redis://{addr}"), 60),
        )
        .await
        .expect("connect must not hang on a silent cache");
        assert!(!store.is_available().await);
        assert!(started.elapsed() <= BOOT_CONNECT_BUDGET + Duration::from_secs(2));
    }

    /// The cache is down at boot and comes up later: the background retry connects without a
    /// restart. Skipped when no `redis-server` binary is on PATH.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_cache_that_comes_up_after_boot_is_picked_up() {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let store = CacheStore::connect_url(&format!("redis://127.0.0.1:{port}"), 60).await;
        assert!(!store.is_available().await, "nothing listens yet");

        let Ok(mut child) = std::process::Command::new("redis-server")
            .args(["--port", &port.to_string(), "--bind", "127.0.0.1"])
            .args(["--save", "", "--appendonly", "no"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        else {
            eprintln!("skipped: no redis-server binary on PATH");
            return;
        };
        let deadline = Instant::now() + RECONNECT_FIRST_DELAY + Duration::from_secs(15);
        while !store.is_available().await && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        let up = store.is_available().await;
        let wrote = if up {
            store
                .set("cache_reconnect_test", "1", 30)
                .await
                .unwrap_or(false)
        } else {
            false
        };
        let _ = child.kill();
        let _ = child.wait();
        assert!(up, "the background retry did not connect");
        assert!(wrote, "the reconnected store does not write");
    }

    /// A stand-in cache that speaks just enough of the protocol, with switchable faults.
    #[derive(Default)]
    struct Fake {
        accepted: AtomicUsize,
        /// Connections numbered below this never answer again: a socket that died silently.
        stale_below: AtomicUsize,
        /// No connection answers: a frozen or unreachable cache.
        silent: AtomicBool,
        /// Every connection is closed at its next command: the cache process is gone.
        closing: AtomicBool,
        /// Connections numbered below this are closed at their next command, in front of a
        /// healthy cache: an idle cut, a failover, `CLIENT KILL`.
        closed_below: AtomicUsize,
        delay_ms: AtomicU64,
    }

    impl Fake {
        async fn start() -> (Arc<Self>, CacheStore) {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let fake = Arc::new(Self::default());
            let server = fake.clone();
            tokio::spawn(async move {
                while let Ok((socket, _)) = listener.accept().await {
                    let n = server.accepted.fetch_add(1, SeqCst);
                    tokio::spawn(server.clone().serve(socket, n));
                }
            });
            let store = CacheStore::connect_url(&format!("redis://{addr}"), 60).await;
            assert!(store.is_available().await);
            (fake, store)
        }

        async fn serve(self: Arc<Self>, mut socket: tokio::net::TcpStream, n: usize) {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let Ok(read @ 1..) = socket.read(&mut chunk).await else {
                    return;
                };
                if self.closing.load(SeqCst) || n < self.closed_below.load(SeqCst) {
                    return;
                }
                buf.extend_from_slice(&chunk[..read]);
                let mut replies = String::new();
                while let Some((command, used)) = parse(&buf) {
                    buf.drain(..used);
                    replies.push_str(match command[0].as_str() {
                        "PING" => "+PONG\r\n",
                        "GET" if command[1] == "refused" => "-WRONGTYPE not a string\r\n",
                        "GET" => "$-1\r\n",
                        _ => "+OK\r\n",
                    });
                }
                if self.silent.load(SeqCst) || n < self.stale_below.load(SeqCst) {
                    continue;
                }
                tokio::time::sleep(Duration::from_millis(self.delay_ms.load(SeqCst))).await;
                if socket.write_all(replies.as_bytes()).await.is_err() {
                    return;
                }
            }
        }
    }

    /// One command (an array of bulk strings) off the front of `buf`, and its length.
    fn parse(buf: &[u8]) -> Option<(Vec<String>, usize)> {
        let text = std::str::from_utf8(buf).ok()?;
        let mut lines = text.split_inclusive("\r\n").filter(|l| l.ends_with("\r\n"));
        let header = lines.next()?;
        let mut used = header.len();
        let count: usize = header.strip_prefix('*')?.trim_end().parse().ok()?;
        let mut command = Vec::with_capacity(count);
        for _ in 0..count {
            let length = lines.next()?;
            let value = lines.next()?;
            used += length.len() + value.len();
            command.push(value.trim_end().to_string());
        }
        Some((command, used))
    }

    async fn wait_until_available(store: &CacheStore) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !store.is_available().await {
            assert!(Instant::now() < deadline, "the breaker did not close");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// A cache that stops answering costs one deadline. After that every method is an error at
    /// once (never the empty-cache answer), one task probes, and no request waits for it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_silent_cache_fails_fast_after_one_deadline() {
        let (fake, store) = Fake::start().await;
        fake.silent.store(true, SeqCst);

        let started = Instant::now();
        let in_flight: Vec<_> = (0..32)
            .map(|_| {
                let store = store.clone();
                tokio::spawn(async move { store.get("k").await })
            })
            .collect();
        for call in in_flight {
            assert!(call.await.unwrap().is_err());
        }
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?} for the first calls",
            started.elapsed()
        );

        let open = Instant::now();
        for _ in 0..20 {
            assert!(store.set("k", "v", 60).await.is_err());
            assert!(store.set_if_absent("k", "v", 60).await.is_err());
            assert!(store.get("k").await.is_err());
            assert!(store.delete("k").await.is_err());
            assert!(store.exists("k").await.is_err());
            assert!(store.incr_with_ttl("k", 60).await.is_err());
            assert!(store.incr_by_with_ttl("k", 2, 60).await.is_err());
            assert!(store.decr_by("k", 1).await.is_err());
            assert!(store.recent_add("k", "m", 100, 60, 5).await.is_err());
            assert!(store.recent_count("k", 100, 60).await.is_err());
            assert!(store.get_counts("k", "l").await.is_err());
            assert!(store.get_count("k").await.is_err());
            assert!(store.ttl("k").await.is_err());
        }
        assert!(
            open.elapsed() < Duration::from_secs(1),
            "{:?} for 260 calls with the breaker open",
            open.elapsed()
        );
        assert!(!store.is_available().await);
        // The first connection and at most one probe per deadline since: no reconnect herd.
        assert!(fake.accepted.load(SeqCst) <= 3, "{:?}", fake.accepted);

        fake.silent.store(false, SeqCst);
        wait_until_available(&store).await;
        assert_eq!(store.get("k").await.unwrap(), None);
    }

    /// A connection that dies silently in front of a healthy cache is replaced.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_stale_connection_is_replaced() {
        let (fake, store) = Fake::start().await;
        fake.stale_below.store(1, SeqCst);

        assert!(store.set("k", "v", 60).await.is_err());
        wait_until_available(&store).await;
        assert!(store.set("k", "v", 60).await.unwrap());
        assert_eq!(fake.accepted.load(SeqCst), 2);
    }

    /// A closed connection opens the breaker without waiting for a deadline, and the cache's
    /// return closes it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_closed_connection_opens_the_breaker_until_the_cache_is_back() {
        let (fake, store) = Fake::start().await;
        fake.closing.store(true, SeqCst);

        let started = Instant::now();
        assert!(store.get("k").await.is_err());
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(!store.is_available().await);

        fake.closing.store(false, SeqCst);
        wait_until_available(&store).await;
        assert_eq!(store.get("k").await.unwrap(), None);
    }

    /// A healthy cache that closes one connection costs the command that finds out, and nothing
    /// else: the next ones wait the few round trips of the replacement.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_closed_connection_to_a_healthy_cache_fails_only_the_command_that_finds_it() {
        let (fake, store) = Fake::start().await;
        fake.delay_ms.store(5, SeqCst);
        fake.closed_below.store(1, SeqCst);

        assert!(store.set("k", "v", 60).await.is_err());
        assert!(store.is_available().await);
        let in_flight: Vec<_> = (0..8)
            .map(|_| {
                let store = store.clone();
                tokio::spawn(async move { store.set("k", "v", 60).await })
            })
            .collect();
        for call in in_flight {
            assert!(call.await.unwrap().unwrap());
        }
        assert_eq!(fake.accepted.load(SeqCst), 2);

        // A second connection in a row that dies as soon as it is made: a cache that drops
        // commands. Nothing waits for it, and it is not remade at once.
        fake.closed_below.store(2, SeqCst);
        assert!(store.set("k", "v", 60).await.is_err());
        let started = Instant::now();
        assert!(store.set("k", "v", 60).await.is_err());
        assert!(started.elapsed() < CLOSED_WAIT, "{:?}", started.elapsed());
        assert_eq!(fake.accepted.load(SeqCst), 2);
        wait_until_available(&store).await;
        assert!(store.set("k", "v", 60).await.unwrap());
    }

    /// Waiting for a replacement is bounded from the loss, and only the first attempt is waited
    /// for: a closed connection in front of a silent cache.
    #[tokio::test(flavor = "multi_thread")]
    async fn waiting_for_a_replacement_is_bounded() {
        let (fake, store) = Fake::start().await;
        fake.closed_below.store(1, SeqCst);
        fake.silent.store(true, SeqCst);

        assert!(store.get("k").await.is_err());
        let started = Instant::now();
        assert!(store.get("k").await.is_err());
        assert!(
            started.elapsed() < CLOSED_WAIT + Duration::from_millis(400),
            "{:?}",
            started.elapsed()
        );
        let after = Instant::now();
        for _ in 0..50 {
            assert!(store.get("k").await.is_err());
        }
        assert!(
            after.elapsed() < Duration::from_millis(400),
            "{:?}",
            after.elapsed()
        );
    }

    /// Slow but working, and an error reply, leave the connection alone.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_slow_or_refusing_cache_keeps_its_connection() {
        let (fake, store) = Fake::start().await;
        assert!(store.get("refused").await.is_err());
        assert!(store.is_available().await);

        fake.delay_ms.store(300, SeqCst);
        for _ in 0..3 {
            assert!(store.set("k", "v", 60).await.unwrap());
        }
        assert!(store.is_available().await);
        assert_eq!(fake.accepted.load(SeqCst), 1);
    }
}
