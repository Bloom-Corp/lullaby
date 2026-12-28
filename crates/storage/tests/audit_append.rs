//! DB-backed tests for how one audit row is appended: the head lock never waits for the client,
//! the SQL builds the same hash input the verifier builds, and writers that waited for the head
//! chain to what the previous writer committed.
//!
//! Runs only when `LULLABY_TEST_DATABASE_URL` points at a database whose name starts with
//! `lullaby_test_`; otherwise every test is a no-op. Each test makes its own database next to
//! that one (the chain is one global sequence, and these tests start from an empty chain and
//! move it into the future), so its role needs `CREATEDB`.

mod support;

use std::str::FromStr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use support::test_url;

use chrono::{DateTime, Utc};
use lullaby_common::audit::{key, AuditActor, AuditActorType, AuditEvent, AuditTarget};
use lullaby_storage::audit::ChainReport;
use lullaby_storage::{AuditStore, Storage};
use serde_json::json;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Notify;
use uuid::Uuid;

/// A database of this test's own, dropped by [`Scratch::drop_database`].
struct Scratch {
    url: String,
    name: String,
    admin: PgPool,
    storage: Storage,
}

impl Scratch {
    async fn new(base: &str, tag: &str) -> Self {
        let admin = PgPool::connect(base).await.unwrap();
        let (head, query) = base.split_once('?').unwrap_or((base, ""));
        let (server, db) = head.rsplit_once('/').unwrap();
        let name = format!("{db}_{tag}");
        assert!(name.len() <= 63, "database name too long: {name}");
        sqlx::query(&format!("DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)"))
            .execute(&admin)
            .await
            .unwrap();
        sqlx::query(&format!("CREATE DATABASE \"{name}\""))
            .execute(&admin)
            .await
            .unwrap();
        let url = format!("{server}/{name}?{query}");
        let storage = Storage::connect(&url, &lullaby_common::config::DatabaseConfig::default())
            .await
            .unwrap();
        Scratch {
            url,
            name,
            admin,
            storage,
        }
    }

    async fn verify(&self) -> ChainReport {
        let report = self.storage.audit().verify_chain(None, None).await.unwrap();
        assert!(report.ok, "chain should verify: {report:?}");
        let head = (report.checked > 0).then_some(true);
        assert_eq!(report.head_matches, head, "{report:?}");
        report
    }

    async fn drop_database(self) {
        sqlx::query(&format!("DROP DATABASE \"{}\" WITH (FORCE)", self.name))
            .execute(&self.admin)
            .await
            .unwrap();
    }
}

fn event() -> AuditEvent {
    AuditEvent::new(key::SESSION_REVOKED)
        .actor(AuditActor::new(
            AuditActorType::User,
            Uuid::new_v4().to_string(),
        ))
        .target(AuditTarget::new("user", Uuid::new_v4()))
}

fn at(rfc3339: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(rfc3339)
        .unwrap()
        .with_timezone(&Utc)
}

/// The verifier rebuilds each row's canonical JSON in Rust from the stored row, so a hash it
/// accepts is one the SQL built over the same bytes.
#[tokio::test(flavor = "multi_thread")]
async fn appended_rows_hash_the_same_bytes_the_verifier_builds() {
    let Some(url) = test_url() else { return };
    let db = Scratch::new(&url, "bytes").await;
    let audit = db.storage.audit();
    let nasty = "q\" b\\ n\n t\t c\u{1} d\u{7f} é e\u{301} \u{2028} 🦀 मराठी \
                 \"timestamp\":\"2000-01-01T00:00:00.000000Z\" %s $1 '";

    let mut events = Vec::new();
    // The first row of an empty chain, with every optional column empty.
    events.push(AuditEvent::new(key::SESSION_REVOKED));
    events.push(
        event()
            .org(Uuid::new_v4())
            .context_from(Some(nasty), Some(nasty), Some(nasty))
            .error(nasty)
            .metadata(json!({"timestamp": nasty, nasty: [null, true, 1.5, 0.1,
                u64::MAX, i64::MIN, {}, []], "é": {"z": "", "a": null}})),
    );
    events.push(event().metadata(json!({})));
    events.push(event().metadata(json!(null)));
    let mut detailed = event().context_from(Some(""), Some(""), None);
    detailed.details = Some(nasty.to_string());
    events.push(detailed);
    // Past timestamps (an empty head would keep them; here the floor moves them), the
    // microsecond edges, and timestamps far enough ahead that the head floors the rest. Each
    // is later than the one before, so it is stored as given.
    for t in [
        "1969-12-31T23:59:59.999999Z",
        "2999-01-01T00:00:00Z",
        "2999-01-01T00:00:00.000001Z",
        "2999-12-31T23:59:59.999999Z",
        "9999-12-31T23:59:59.999999Z",
    ] {
        let mut e = event();
        e.timestamp = at(t);
        events.push(e);
    }
    // Floored past year 9999, where the year is written with a sign.
    events.push(event());
    events.push(event());

    for e in &events {
        audit.record_event(e).await.unwrap();
    }
    let report = db.verify().await;
    assert_eq!(report.checked, events.len() as u64);
    db.drop_database().await;
}

/// An empty chain keeps the event's own time, also one before 1970 or before year 1.
#[tokio::test(flavor = "multi_thread")]
async fn the_first_row_of_an_empty_chain_keeps_its_time() {
    let Some(url) = test_url() else { return };
    for (tag, micros) in [
        ("old", -1_i64),
        ("bc", -62_200_000_000_000_001_i64),
        ("zero", -62_167_219_200_000_000_i64),
    ] {
        let db = Scratch::new(&url, tag).await;
        let mut first = event();
        first.timestamp = DateTime::from_timestamp_micros(micros).unwrap();
        db.storage.audit().record_event(&first).await.unwrap();
        db.storage.audit().record_event(&event()).await.unwrap();
        assert_eq!(db.verify().await.checked, 2);
        db.drop_database().await;
    }
}

/// 32 writers start while another transaction holds the head, so each takes its snapshot before
/// the head moves. Each must hash what it reads after the wait, or the chain forks.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn writers_that_waited_for_the_head_chain_to_the_committed_row() {
    let Some(url) = test_url() else { return };
    let db = Scratch::new(&url, "waiters").await;
    let pool = PgPoolOptions::new()
        .max_connections(33)
        .connect(&db.url)
        .await
        .unwrap();
    let audit = Arc::new(AuditStore::new(pool.clone()).with_chain_lock_timeout_secs(60));
    audit.record_event(&event()).await.unwrap();

    let mut held = pool.begin().await.unwrap();
    audit.record_event_in(&mut held, &event()).await.unwrap();
    let writers: Vec<_> = (0..32)
        .map(|_| {
            let audit = Arc::clone(&audit);
            tokio::spawn(async move { audit.record_event(&event()).await })
        })
        .collect();
    loop {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity \
             WHERE datname = $1 AND wait_event_type = 'Lock'",
        )
        .bind(&db.name)
        .fetch_one(&db.admin)
        .await
        .unwrap();
        if waiting == 32 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    held.commit().await.unwrap();
    for w in writers {
        w.await.unwrap().unwrap();
    }
    assert_eq!(db.verify().await.checked, 34);
    db.drop_database().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_write_that_times_out_on_the_head_stores_nothing() {
    let Some(url) = test_url() else { return };
    let db = Scratch::new(&url, "timeout").await;
    let pool = PgPool::connect(&db.url).await.unwrap();
    let audit = AuditStore::new(pool.clone()).with_chain_lock_timeout_secs(1);
    let mut held = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM audit_chain_head WHERE id FOR UPDATE")
        .execute(&mut *held)
        .await
        .unwrap();
    let error = audit.record_event(&event()).await.unwrap_err().to_string();
    assert!(error.contains("lock timeout"), "{error}");
    held.rollback().await.unwrap();
    assert_eq!(db.verify().await.checked, 0);
    db.drop_database().await;
}

/// A TCP proxy to PostgreSQL that can stop delivering what the client sends, keeping the
/// connection open: a node or network path that vanishes without closing its sockets.
struct Proxy {
    port: u16,
    /// Client messages still delivered before the freeze.
    budget: Arc<AtomicUsize>,
    frozen: Arc<Notify>,
    accept: tokio::task::JoinHandle<()>,
}

impl Proxy {
    async fn new(host: String, port: u16) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local = listener.local_addr().unwrap().port();
        let budget = Arc::new(AtomicUsize::new(usize::MAX));
        let frozen = Arc::new(Notify::new());
        let (b, f) = (Arc::clone(&budget), Arc::clone(&frozen));
        let accept = tokio::spawn(async move {
            // Dropped, and every connection with it, when the accept task is aborted.
            let mut pipes = tokio::task::JoinSet::new();
            loop {
                let (client, _) = listener.accept().await.unwrap();
                let server = tokio::net::TcpStream::connect((host.as_str(), port))
                    .await
                    .unwrap();
                let (b, f) = (Arc::clone(&b), Arc::clone(&f));
                pipes.spawn(async move {
                    let (mut from_client, mut to_client) = client.into_split();
                    let (mut from_server, mut to_server) = server.into_split();
                    let up = async {
                        let mut buf = vec![0; 65536];
                        loop {
                            let n = from_client.read(&mut buf).await.unwrap_or(0);
                            if n == 0 {
                                break;
                            }
                            let left = b.load(Ordering::SeqCst);
                            if left == 0 {
                                f.notify_one();
                                std::future::pending::<()>().await;
                            }
                            if left != usize::MAX {
                                b.store(left - 1, Ordering::SeqCst);
                            }
                            if to_server.write_all(&buf[..n]).await.is_err() {
                                break;
                            }
                        }
                    };
                    let down = tokio::io::copy(&mut from_server, &mut to_client);
                    tokio::select! { _ = up => {}, _ = down => {} }
                });
            }
        });
        Proxy {
            port: local,
            budget,
            frozen,
            accept,
        }
    }
}

/// Wherever an audit write is when its connection stops delivering, other replicas keep
/// writing: the server never holds the chain head while it waits for the client.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_vanished_connection_does_not_keep_the_chain_head_locked() {
    let Some(url) = test_url() else { return };
    let db = Scratch::new(&url, "vanish").await;
    let options = PgConnectOptions::from_str(&db.url).unwrap();
    let healthy_pool = PgPool::connect(&db.url).await.unwrap();
    let healthy = AuditStore::new(healthy_pool).with_chain_lock_timeout_secs(1);

    // Freeze after the write's first message, then after its second, and so on until the
    // whole write gets through.
    for delivered in 0..16 {
        let proxy = Proxy::new(options.get_host().to_string(), options.get_port()).await;
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .test_before_acquire(false)
            .connect_with(
                options
                    .clone()
                    .host("127.0.0.1")
                    .port(proxy.port)
                    .ssl_mode(sqlx::postgres::PgSslMode::Disable),
            )
            .await
            .unwrap();
        let store = AuditStore::new(pool);
        // Prepare the statements first, as a running server has.
        store.record_event(&event()).await.unwrap();
        proxy.budget.store(delivered, Ordering::SeqCst);
        let write = tokio::spawn(async move { store.record_event(&event()).await });
        let mut write = std::pin::pin!(write);
        let finished = tokio::select! {
            _ = proxy.frozen.notified() => false,
            done = &mut write => { done.unwrap().unwrap(); true }
        };

        let other = healthy.record_event(&event()).await;
        assert!(
            other.is_ok(),
            "frozen after {delivered} messages, another writer was blocked: {other:?}"
        );
        write.abort();
        proxy.accept.abort();
        if finished {
            assert!(delivered >= 1, "the write sent nothing");
            db.verify().await;
            db.drop_database().await;
            return;
        }
    }
    panic!("the write never finished");
}
