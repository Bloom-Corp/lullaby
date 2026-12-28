//! The delivery worker as a pool: a receiver that does not answer holds only its own slots, an
//! organization's webhook does not wait for the poll between deliveries, and a queued delivery
//! wakes the worker.
//!
//! The tables live in a schema of their own, so the worker sees only this file's rows; the tests
//! run one at a time.
//!
//! Runs only when `LULLABY_TEST_DATABASE_URL` points at a `lullaby_test_*` database; otherwise
//! each test is a no-op.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use lullaby_common::audit::{key, AuditEvent};
use lullaby_common::config::DatabaseConfig;
use lullaby_common::webhook::HookEvent;
use lullaby_core::webhook::{WebhookService, PLATFORM_IN_FLIGHT_PER_HOOK};
use lullaby_storage::test_db::{
    db_gate, ensure_schema, url_in_schema, Gate, DATABASE_URL_ENV, REQUIRE_DB_ENV,
};
use lullaby_storage::Storage;
use sqlx::PgPool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{watch, Mutex, MutexGuard};
use tokio::task::JoinHandle;
use uuid::Uuid;

const SCHEMA: &str = "webhook_worker";
static SERIAL: Mutex<()> = Mutex::const_new(());

struct Env {
    storage: Arc<Storage>,
    pool: PgPool,
    _serial: MutexGuard<'static, ()>,
}

async fn env() -> Option<Env> {
    let url = std::env::var(DATABASE_URL_ENV).ok();
    let require = std::env::var(REQUIRE_DB_ENV).ok();
    let base = match db_gate(url.as_deref(), require.as_deref()) {
        Gate::Run(url) => url,
        Gate::Skip => return None,
        Gate::Fail(reason) => panic!("{reason}"),
    };
    let serial = SERIAL.lock().await;
    // First the shared schema: migration 1 installs `uuid-ossp` in the first schema of the search
    // path, and on a new database that would be this file's, where no other test finds it.
    Storage::connect(&base, &DatabaseConfig::default())
        .await
        .unwrap();
    ensure_schema(&base, SCHEMA).await.unwrap();
    let url = url_in_schema(&base, SCHEMA);
    let storage = Arc::new(
        Storage::connect(&url, &DatabaseConfig::default())
            .await
            .unwrap(),
    );
    let pool = PgPool::connect(&url).await.unwrap();
    sqlx::query("DELETE FROM webhooks")
        .execute(&pool)
        .await
        .unwrap();
    Some(Env {
        storage,
        pool,
        _serial: serial,
    })
}

/// A receiver on loopback. With `answer`, every request gets `200`; without, it is read and never
/// answered. The counter is the number of connections accepted.
async fn receiver(answer: bool) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/hook", listener.local_addr().unwrap());
    let accepted = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&accepted);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            count.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                // One small request at a time: each read is the next request.
                while matches!(stream.read(&mut buf).await, Ok(n) if n > 0) {
                    if answer
                        && stream
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                            .await
                            .is_err()
                    {
                        break;
                    }
                }
            });
        }
    });
    (url, accepted)
}

async fn hook(env: &Env, url: &str, organization: Option<Uuid>) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO webhooks (id, url, secret, events, enabled, created_by, organization_id) \
         VALUES ($1, $2, 'test-secret', '[]', TRUE, $1, $3)",
    )
    .bind(id)
    .bind(url)
    .bind(organization)
    .execute(&env.pool)
    .await
    .unwrap();
    id
}

/// `count` deliveries of `hook`, due `age` seconds ago.
async fn queue(env: &Env, hook: Uuid, count: i64, age: f64) {
    sqlx::query(
        "INSERT INTO webhook_deliveries (webhook_id, event_type, payload, status, next_attempt_at) \
         SELECT $1, 'User.SignedIn', '{}', 'pending', NOW() - make_interval(secs => $3) \
           FROM generate_series(1, $2)",
    )
    .bind(hook)
    .bind(count)
    .bind(age)
    .execute(&env.pool)
    .await
    .unwrap();
}

/// Deliveries of `hook` that were attempted and recorded, and those delivered.
async fn counts(env: &Env, hook: Uuid) -> (i64, i64) {
    sqlx::query_as(
        "SELECT count(*) FILTER (WHERE attempts > 0), \
                count(*) FILTER (WHERE status = 'delivered') \
           FROM webhook_deliveries WHERE webhook_id = $1",
    )
    .bind(hook)
    .fetch_one(&env.pool)
    .await
    .unwrap()
}

/// Wait up to `limit` for `hook` to have `attempted` recorded attempts; returns how many it has.
async fn attempts_within(env: &Env, hook: Uuid, attempted: i64, limit: Duration) -> i64 {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        let (n, _) = counts(env, hook).await;
        if n >= attempted || tokio::time::Instant::now() >= deadline {
            return n;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn start(env: &Env) -> (watch::Sender<bool>, JoinHandle<()>) {
    let (stop, stopped) = watch::channel(false);
    let worker =
        Arc::new(WebhookService::new(Vec::new())).spawn_worker(Arc::clone(&env.storage), stopped);
    (stop, worker)
}

async fn stop(stop: watch::Sender<bool>, worker: JoinHandle<()>) {
    stop.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(20), worker)
        .await
        .expect("the worker stops after the attempts in flight")
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_receiver_that_does_not_answer_holds_up_only_itself() {
    let Some(env) = env().await else { return };
    let (healthy_url, _) = receiver(true).await;
    let (hung_url, hung_connections) = receiver(false).await;
    let hung = hook(&env, &hung_url, None).await;
    let healthy = hook(&env, &healthy_url, None).await;
    // Everything of the hung webhook is older than anything of the healthy one.
    queue(&env, hung, 80, 120.0).await;
    queue(&env, healthy, 80, 60.0).await;

    let (shutdown, worker) = start(&env);
    // Less than one attempt timeout (10 s): no attempt at the hung receiver has ended yet.
    let done = attempts_within(&env, healthy, 80, Duration::from_secs(8)).await;
    assert_eq!(done, 80, "the healthy webhook waits for the hung one");
    assert_eq!(
        hung_connections.load(Ordering::SeqCst),
        PLATFORM_IN_FLIGHT_PER_HOOK,
        "the hung webhook holds its own slots and no more"
    );

    // Shutdown claims nothing more, and records what was in flight.
    stop(shutdown, worker).await;
    let (recorded, delivered) = counts(&env, hung).await;
    assert_eq!(recorded, PLATFORM_IN_FLIGHT_PER_HOOK as i64);
    assert_eq!(delivered, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_organization_webhook_gets_its_next_delivery_when_one_is_recorded() {
    let Some(env) = env().await else { return };
    let org = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO organizations (id, name, slug, path, owner_id) VALUES ($1, $2, $2, $3, $1)",
    )
    .bind(org)
    .bind(format!("worker-{}", org.simple()))
    .bind(format!("/{org}/"))
    .execute(&env.pool)
    .await
    .unwrap();
    // A loopback address is refused for an organization's webhook before anything is sent, so
    // each attempt ends at once.
    let org_hook = hook(&env, "https://127.0.0.1:9/hook", Some(org)).await;
    queue(&env, org_hook, 30, 60.0).await;

    let (shutdown, worker) = start(&env);
    // At one per 2 s poll this takes a minute.
    let done = attempts_within(&env, org_hook, 30, Duration::from_secs(10)).await;
    stop(shutdown, worker).await;
    assert_eq!(done, 30);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_queued_event_wakes_the_worker() {
    let Some(env) = env().await else { return };
    let (url, _) = receiver(true).await;
    let id = hook(&env, &url, None).await;
    let (shutdown, worker) = start(&env);
    assert!(HookEvent::for_audit_key(key::USER_CREATED).is_some());

    // One after the other: without a wake-up each waits for the next 2 s poll.
    let began = tokio::time::Instant::now();
    for n in 1..=5 {
        env.storage
            .audit()
            .record_event(&AuditEvent::new(key::USER_CREATED))
            .await
            .unwrap();
        let done = attempts_within(&env, id, n, Duration::from_secs(5)).await;
        assert_eq!(done, n);
    }
    let took = began.elapsed();
    stop(shutdown, worker).await;
    assert!(
        took < Duration::from_secs(5),
        "five events took {took:?}: the worker waited for its poll"
    );
}
