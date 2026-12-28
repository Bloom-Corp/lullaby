//! How many `webhook_deliveries` rows it takes to claim and record one organization delivery.
//! The delivery history and the waiting backlog must not be read for it, also while the
//! planner's statistics still say that nothing is waiting (the state right after a burst).
//!
//! Counts rows visited (`pg_stat_user_tables`), not time. The tables live in a schema of their
//! own, so no other test's rows or statements are counted.
//!
//! Runs only when `LULLABY_TEST_DATABASE_URL` points at a `lullaby_test_*` database; otherwise it
//! is a no-op. Needs PostgreSQL 15 or later (`pg_stat_force_next_flush`), and returns on older.

mod support;

use std::sync::Arc;

use lullaby_common::config::DatabaseConfig;
use lullaby_common::SecretBox;
use lullaby_storage::test_db::{ensure_schema, url_in_schema};
use lullaby_storage::webhooks::{AttemptOutcome, DeliveryState, WebhookStore};
use lullaby_storage::Storage;
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use uuid::Uuid;

const SCHEMA: &str = "webhook_claim_reads";
const HISTORY: i64 = 3000;
const BACKLOG: i64 = 300;
const ORG_HOOKS: i64 = 2000;

/// Rows of `webhook_deliveries` visited so far by sequential and index scans. `pool` must hold one
/// connection: it is that connection's counters that are flushed before they are read.
async fn rows_read(pool: &PgPool) -> i64 {
    sqlx::query("SELECT pg_stat_force_next_flush()")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query_scalar(
        "SELECT (seq_tup_read + COALESCE(idx_tup_fetch, 0))::bigint FROM pg_stat_user_tables \
          WHERE relid = 'webhook_deliveries'::regclass",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The same for `webhooks`.
async fn webhooks_read(pool: &PgPool) -> i64 {
    sqlx::query("SELECT pg_stat_force_next_flush()")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query_scalar(
        "SELECT (seq_tup_read + COALESCE(idx_tup_fetch, 0))::bigint FROM pg_stat_user_tables \
          WHERE relid = 'webhooks'::regclass",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Scans so far of the two indexes on waiting rows. A statement that names one delivery must go
/// by the primary key: through one of these it walks the whole backlog, which `rows_read` does
/// not see when the id is a column of the index.
async fn waiting_index_scans(pool: &PgPool) -> i64 {
    sqlx::query("SELECT pg_stat_force_next_flush()")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query_scalar(
        "SELECT COALESCE(SUM(idx_scan), 0)::bigint FROM pg_stat_user_indexes \
          WHERE relid = 'webhook_deliveries'::regclass AND indexrelname IN \
                ('idx_webhook_deliveries_due', 'idx_webhook_deliveries_hook_pending')",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

/// `count` deliveries of `hook`, one millisecond apart, the first `age` old.
async fn deliveries(pool: &PgPool, hook: Uuid, status: &str, age: &str, count: i64) {
    sqlx::query(
        "INSERT INTO webhook_deliveries (webhook_id, event_type, payload, status, \
             next_attempt_at, created_at) \
         SELECT $1, 'User.SignedIn', '{}', $2, \
                CASE WHEN $2 = 'pending' \
                     THEN NOW() - $3::interval + g * INTERVAL '1 ms' END, \
                NOW() - $3::interval + g * INTERVAL '1 ms' \
           FROM generate_series(1, $4) g",
    )
    .bind(hook)
    .bind(status)
    .bind(age)
    .bind(count)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn claim_and_record_do_not_read_the_history_or_the_backlog() {
    let Some(base) = support::test_url() else {
        return;
    };
    ensure_schema(&base, SCHEMA).await.unwrap();
    let url = url_in_schema(&base, SCHEMA);
    Storage::connect(&url, &DatabaseConfig::default())
        .await
        .unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .unwrap();
    let version: i32 = sqlx::query_scalar("SELECT current_setting('server_version_num')::int")
        .fetch_one(&pool)
        .await
        .unwrap();
    if version < 150_000 {
        return;
    }
    for statement in [
        "DELETE FROM webhooks",
        "TRUNCATE webhook_deliveries",
        "ALTER TABLE webhook_deliveries SET (autovacuum_enabled = false)",
    ] {
        sqlx::query(statement).execute(&pool).await.unwrap();
    }
    let (org, hook) = (Uuid::new_v4(), Uuid::new_v4());
    sqlx::query(
        "INSERT INTO organizations (id, name, slug, path, owner_id) VALUES ($1, $2, $2, $3, $1)",
    )
    .bind(org)
    .bind(format!("claim-reads-{}", org.simple()))
    .bind(format!("/{org}/"))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO webhooks (id, url, secret, events, enabled, created_by, organization_id) \
         VALUES ($1, 'https://hooks.example.invalid/org', 'test-secret', '[]', TRUE, $1, $2)",
    )
    .bind(hook)
    .bind(org)
    .execute(&pool)
    .await
    .unwrap();

    // Statistics taken while nothing waits, then a burst: what autoanalyze leaves behind.
    deliveries(&pool, hook, "delivered", "2 days", HISTORY).await;
    sqlx::query("VACUUM ANALYZE webhook_deliveries")
        .execute(&pool)
        .await
        .unwrap();
    deliveries(&pool, hook, "pending", "1 hour", BACKLOG).await;
    let oldest: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM webhook_deliveries WHERE status = 'pending' \
          ORDER BY next_attempt_at, id LIMIT 2",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let store = WebhookStore::new(pool.clone(), Arc::new(SecretBox::disabled()));
    let delivered = AttemptOutcome::Delivered {
        status_code: 200,
        response_body: String::new(),
    };

    // A pass also runs two statements this test is not about, which may each look at the rows
    // that wait (platform deliveries, inactive organizations). The organization claim adds a
    // few rows to that, not the backlog again and not the history.
    let pass = 2 * BACKLOG + 20;

    let before = rows_read(&pool).await;
    let claims = store.claim_due(10, Some(hook)).await.unwrap();
    let claimed = rows_read(&pool).await - before;
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0].id, oldest[0], "the oldest waiting delivery");
    assert!(claimed < pass, "claiming read {claimed} delivery rows");

    let before = rows_read(&pool).await;
    assert!(store.claim_due(10, Some(hook)).await.unwrap().is_empty());
    let in_flight = rows_read(&pool).await - before;
    assert!(
        in_flight < pass,
        "a pass with one in flight read {in_flight} delivery rows"
    );

    let scans = waiting_index_scans(&pool).await;
    let before = rows_read(&pool).await;
    let state = store.record_attempt(&claims[0], &delivered).await.unwrap();
    let recorded = rows_read(&pool).await - before;
    assert_eq!(state, DeliveryState::Delivered);
    assert!(recorded < 5, "recording a success read {recorded} rows");
    assert_eq!(waiting_index_scans(&pool).await, scans, "record by id");

    let scans = waiting_index_scans(&pool).await;
    let before = rows_read(&pool).await;
    let claim = store.claim_one(oldest[1]).await.unwrap().unwrap();
    let one = rows_read(&pool).await - before;
    assert!(one < 20, "claiming one by id read {one} delivery rows");
    assert_eq!(waiting_index_scans(&pool).await, scans, "claim by id");

    let failed = AttemptOutcome::Failed {
        status_code: Some(500),
        response_body: None,
        error: "receiver answered 500".to_string(),
    };
    let scans = waiting_index_scans(&pool).await;
    let before = rows_read(&pool).await;
    let state = store.record_attempt(&claim, &failed).await.unwrap();
    let recorded = rows_read(&pool).await - before;
    assert!(matches!(state, DeliveryState::Retrying { .. }), "{state:?}");
    assert!(recorded < 5, "recording a failure read {recorded} rows");
    assert_eq!(
        waiting_index_scans(&pool).await,
        scans,
        "record a failure by id"
    );

    // The same burst on a platform webhook: a pass takes `limit` rows in due order instead of
    // fetching and sorting the whole backlog.
    for statement in ["DELETE FROM webhooks", "TRUNCATE webhook_deliveries"] {
        sqlx::query(statement).execute(&pool).await.unwrap();
    }
    let hook = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO webhooks (id, url, secret, events, enabled, created_by) \
         VALUES ($1, 'https://hooks.example.invalid/platform', 'test-secret', '[]', TRUE, $1)",
    )
    .bind(hook)
    .execute(&pool)
    .await
    .unwrap();
    deliveries(&pool, hook, "delivered", "2 days", HISTORY).await;
    sqlx::query("VACUUM ANALYZE webhook_deliveries")
        .execute(&pool)
        .await
        .unwrap();
    deliveries(&pool, hook, "pending", "1 hour", BACKLOG).await;
    let before = rows_read(&pool).await;
    assert_eq!(store.claim_due(10, None).await.unwrap().len(), 10);
    let claimed = rows_read(&pool).await - before;
    // The inactive-organization statement may look at every waiting row once; the claim itself
    // must not do so again.
    assert!(
        claimed < BACKLOG + BACKLOG / 2,
        "claiming 10 platform deliveries read {claimed} rows"
    );

    // The worker's claim: a few entries per webhook, and nothing for one that is at its cap.
    let before = rows_read(&pool).await;
    let claims = store
        .claim_platform_due(100, 5, &[], Some(hook))
        .await
        .unwrap();
    let claimed = rows_read(&pool).await - before;
    assert_eq!(claims.len(), 5);
    assert!(
        claimed < 30,
        "claiming 5 of one webhook read {claimed} rows"
    );
    let before = rows_read(&pool).await;
    assert!(store
        .claim_platform_due(100, 5, &[(hook, 5)], Some(hook))
        .await
        .unwrap()
        .is_empty());
    let full = rows_read(&pool).await - before;
    assert!(full < 5, "a webhook at its cap cost {full} rows");

    // The webhook with the fewest in flight goes first, whatever waits longest.
    let newer = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO webhooks (id, url, secret, events, enabled, created_by) \
         VALUES ($1, 'https://hooks.example.invalid/newer', 'test-secret', '[]', TRUE, $1)",
    )
    .bind(newer)
    .execute(&pool)
    .await
    .unwrap();
    deliveries(&pool, newer, "pending", "1 minute", 3).await;
    let claims = store
        .claim_platform_due(3, 25, &[(hook, 2)], None)
        .await
        .unwrap();
    let of_newer = claims.iter().filter(|c| c.webhook_id == newer).count();
    assert_eq!(
        (claims.len(), of_newer),
        (3, 2),
        "turns: 1, 2 newer; 3 both"
    );

    // Organizations' webhooks, however many, are not read to find the platform's.
    sqlx::query(
        "INSERT INTO webhooks (url, secret, events, enabled, created_by, organization_id) \
         SELECT 'https://hooks.example.invalid/org', 'test-secret', '[]', TRUE, $1, $1 \
           FROM generate_series(1, $2)",
    )
    .bind(org)
    .bind(ORG_HOOKS)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("VACUUM ANALYZE webhooks")
        .execute(&pool)
        .await
        .unwrap();
    let before = webhooks_read(&pool).await;
    let claims = store.claim_platform_due(5, 5, &[], None).await.unwrap();
    let read = webhooks_read(&pool).await - before;
    assert_eq!(claims.len(), 5);
    assert!(
        read < 50,
        "a platform claim read {read} webhooks beside {ORG_HOOKS} of organizations"
    );

    sqlx::query("DELETE FROM webhooks")
        .execute(&pool)
        .await
        .unwrap();
}
