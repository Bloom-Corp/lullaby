//! DB-backed tests for the cost of the three scope statements (`user_tenants`,
//! `effective_scopes`, `direct_scopes`):
//!
//! - for a person in many organizations, the seat rows each one reads under the generic plan of
//!   the prepared statement must not grow with the number of those organizations;
//! - for a person with one seat in one of a few large organizations, PostgreSQL must move each one
//!   to the generic plan by itself, not plan it again on every call.
//!
//! The statements are the ones the store itself prepared (read from `pg_prepared_statements` on
//! the store's only connection). What is measured is rows read in a plan and which plan was used,
//! not time.
//!
//! Skipped (each test returns at once) unless `LULLABY_TEST_DATABASE_URL` names a database that
//! starts with `lullaby_test_`; with `LULLABY_REQUIRE_DB=1` a missing database fails.

mod support;

use std::sync::Arc;

use lullaby_common::config::DatabaseConfig;
use lullaby_common::SecretBox;
use lullaby_storage::organizations::OrganizationStore;
use lullaby_storage::Storage;
use serde_json::Value;
use sqlx::postgres::PgPoolOptions;
use sqlx::{PgPool, Row};
use uuid::Uuid;

/// Memberships of the person under test; the token lists at most [`PAGE`] of them.
const MEMBERSHIPS: i32 = 400;
const PAGE: usize = 20;
/// Seats of other people, one in an organization each. Without them the whole table is one
/// person's seats, and on a table that small the planner reads them through the `user_id` index
/// whatever the statement says.
const OTHER_SEATS: i32 = 2000;

/// A deployment of a few large organizations: each person has one seat.
const LARGE_ORGS: i32 = 5;
const SEATS_PER_LARGE_ORG: i32 = 4000;
/// Enough calls for PostgreSQL to have considered the generic plan (after five custom ones).
const CALLS: usize = 12;

/// The tables with one or more rows per seat.
const SEAT_TABLES: [&str; 3] = [
    "organization_members",
    "organization_member_roles",
    "organization_member_custom_roles",
];

/// Rows read from the [`SEAT_TABLES`] by every node of a plan: what a scan returned and what it
/// threw away, times the number of times it ran.
fn seat_rows_read(node: &Value) -> f64 {
    let number = |key: &str| node.get(key).and_then(Value::as_f64).unwrap_or(0.0);
    let scans_seats = node
        .get("Relation Name")
        .and_then(Value::as_str)
        .is_some_and(|table| SEAT_TABLES.contains(&table));
    let own = if scans_seats {
        (number("Actual Rows") + number("Rows Removed by Filter")) * number("Actual Loops")
    } else {
        0.0
    };
    let children = node
        .get("Plans")
        .and_then(Value::as_array)
        .map_or(0.0, |plans| plans.iter().map(seat_rows_read).sum());
    own + children
}

/// The one statement prepared on `pool` that reads custom role holders, run with `args` (SQL
/// literals in parameter order, chosen by parameter type) under the generic plan.
async fn generic_plan_seat_rows(pool: &PgPool, uuids: &[Uuid], array: &[Uuid]) -> f64 {
    let mut conn = pool.acquire().await.unwrap();
    let found = sqlx::query(
        "SELECT name, parameter_types::text[] AS types FROM pg_prepared_statements \
         WHERE statement LIKE '%organization_member_custom_roles%' \
           AND statement NOT LIKE '%pg_prepared_statements%'",
    )
    .fetch_all(&mut *conn)
    .await
    .unwrap();
    assert_eq!(found.len(), 1, "one scope statement");
    let name: String = found[0].get("name");
    let types: Vec<String> = found[0].get("types");
    let mut next = uuids.iter();
    let args: Vec<String> = types
        .iter()
        .map(|t| match t.as_str() {
            "uuid" => format!("'{}'::uuid", next.next().expect("a uuid argument")),
            "uuid[]" => {
                let list: Vec<String> = array.iter().map(Uuid::to_string).collect();
                format!("'{{{}}}'::uuid[]", list.join(","))
            }
            other => panic!("unexpected parameter type {other}"),
        })
        .collect();
    sqlx::raw_sql("SET plan_cache_mode = force_generic_plan")
        .execute(&mut *conn)
        .await
        .unwrap();
    let explain = format!(
        "EXPLAIN (ANALYZE, FORMAT JSON) EXECUTE \"{name}\"({})",
        args.join(", ")
    );
    let row = sqlx::raw_sql(&explain).fetch_one(&mut *conn).await.unwrap();
    let plan: Value = row.get(0);
    sqlx::raw_sql("RESET plan_cache_mode; DEALLOCATE ALL")
        .execute(&mut *conn)
        .await
        .unwrap();
    // sqlx still believes the deallocated statements exist, so this connection is not reused.
    conn.close().await.unwrap();
    seat_rows_read(&plan[0]["Plan"])
}

#[tokio::test(flavor = "multi_thread")]
async fn scope_statements_stay_small_under_a_generic_plan() {
    let Some(url) = support::test_url() else {
        return;
    };
    // Applies the migrations.
    Storage::connect(&url, &DatabaseConfig::default())
        .await
        .unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .unwrap();
    let store = OrganizationStore::new(pool.clone(), Arc::new(SecretBox::disabled()));

    let user = Uuid::new_v4();
    let tag = user.simple().to_string();
    let orgs: Vec<Uuid> = sqlx::query_scalar(
        "INSERT INTO organizations (name, slug, owner_id) \
         SELECT 'Plan ' || n, 'plan-' || $1 || '-' || n, $2 FROM generate_series(1, $3) n \
         RETURNING id",
    )
    .bind(&tag)
    .bind(user)
    .bind(MEMBERSHIPS)
    .fetch_all(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO organization_members (organization_id, user_id, role) \
         SELECT id, $1, 'admin' FROM organizations WHERE owner_id = $1",
    )
    .bind(user)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO organization_member_roles (organization_id, user_id, role_id) \
         SELECT m.organization_id, m.user_id, r.id FROM organization_members m \
           JOIN roles r ON r.name = 'admin' AND r.org_type = 'organization' \
          WHERE m.user_id = $1",
    )
    .bind(user)
    .execute(&pool)
    .await
    .unwrap();

    let others = Uuid::new_v4();
    sqlx::query(
        "WITH org AS ( \
             INSERT INTO organizations (name, slug, owner_id) \
             SELECT 'Other ' || n, 'other-' || $1 || '-' || n, $2 FROM generate_series(1, $3) n \
             RETURNING id), \
         seat AS ( \
             INSERT INTO organization_members (organization_id, user_id, role) \
             SELECT id, gen_random_uuid(), 'admin' FROM org \
             RETURNING organization_id, user_id) \
         INSERT INTO organization_member_roles (organization_id, user_id, role_id) \
         SELECT seat.organization_id, seat.user_id, r.id FROM seat \
           JOIN roles r ON r.name = 'admin' AND r.org_type = 'organization'",
    )
    .bind(others.simple().to_string())
    .bind(others)
    .bind(OTHER_SEATS)
    .execute(&pool)
    .await
    .unwrap();

    // The statistics a large deployment has: many organizations and people, so few seats in
    // each. Set here, so the plans do not depend on when autovacuum last ran.
    for table in [
        "organizations",
        "organization_members",
        "organization_member_roles",
    ] {
        sqlx::raw_sql(&format!("VACUUM ANALYZE {table}"))
            .execute(&pool)
            .await
            .unwrap();
    }

    let (tenants, more) = store.user_tenants(user, PAGE).await.unwrap();
    assert!(more);
    assert_eq!(tenants.len(), PAGE);
    assert!(tenants.iter().all(|t| !t.scopes.is_empty()));
    let page: Vec<Uuid> = tenants.iter().map(|t| t.organization_id).collect();
    let user_tenants = generic_plan_seat_rows(&pool, &[user], &page).await;

    let org = orgs[0];
    assert!(!store.effective_scopes(org, user).await.unwrap().is_empty());
    let effective = generic_plan_seat_rows(&pool, &[org, user], &[org]).await;
    assert!(!store.direct_scopes(org, user).await.unwrap().is_empty());
    let direct = generic_plan_seat_rows(&pool, &[org, user], &[org]).await;

    sqlx::query("DELETE FROM organizations WHERE owner_id IN ($1, $2)")
        .bind(user)
        .bind(others)
        .execute(&pool)
        .await
        .unwrap();

    // A statement that reads every seat reads hundreds of rows here (thousands when it does so
    // once per organization); one that looks up only the seats in question reads two per seat.
    assert!(
        user_tenants <= 3.0 * PAGE as f64 && effective <= 6.0 && direct <= 6.0,
        "seat rows read: user_tenants {user_tenants}, effective_scopes {effective}, \
         direct_scopes {direct}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn scope_statements_are_not_planned_again_with_a_few_large_organizations() {
    let Some(url) = support::test_url() else {
        return;
    };
    // Applies the migrations.
    Storage::connect(&url, &DatabaseConfig::default())
        .await
        .unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .unwrap();
    let store = OrganizationStore::new(pool.clone(), Arc::new(SecretBox::disabled()));

    // The planner's choice depends on the statistics of the whole table, which rows left by other
    // tests would change. Temporary tables of the same names and indexes, seen only by the
    // store's one connection, hold exactly this deployment.
    for table in [
        "organizations",
        "organization_members",
        "organization_member_roles",
        "organization_member_custom_roles",
    ] {
        sqlx::raw_sql(&format!(
            "CREATE TEMPORARY TABLE {table} (LIKE public.{table} INCLUDING ALL)"
        ))
        .execute(&pool)
        .await
        .unwrap();
    }
    let orgs: Vec<Uuid> = sqlx::query_scalar(
        "INSERT INTO organizations (name, slug, owner_id) \
         SELECT 'Large ' || n, 'large-' || n, gen_random_uuid() FROM generate_series(1, $1) n \
         RETURNING id",
    )
    .bind(LARGE_ORGS)
    .fetch_all(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO organization_members (organization_id, user_id, role) \
         SELECT o.id, gen_random_uuid(), 'admin' FROM organizations o, generate_series(1, $1)",
    )
    .bind(SEATS_PER_LARGE_ORG)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO organization_member_roles (organization_id, user_id, role_id) \
         SELECT m.organization_id, m.user_id, r.id FROM organization_members m \
           JOIN roles r ON r.name = 'admin' AND r.org_type = 'organization'",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::raw_sql(
        "ANALYZE organizations; ANALYZE organization_members; ANALYZE organization_member_roles; \
         ANALYZE organization_member_custom_roles",
    )
    .execute(&pool)
    .await
    .unwrap();

    let org = orgs[0];
    let user: Uuid = sqlx::query_scalar(
        "SELECT user_id FROM organization_members WHERE organization_id = $1 LIMIT 1",
    )
    .bind(org)
    .fetch_one(&pool)
    .await
    .unwrap();

    for _ in 0..CALLS {
        let (tenants, _) = store.user_tenants(user, PAGE).await.unwrap();
        assert_eq!(tenants.len(), 1);
        assert!(!tenants[0].scopes.is_empty());
        assert!(!store.effective_scopes(org, user).await.unwrap().is_empty());
        assert!(!store.direct_scopes(org, user).await.unwrap().is_empty());
    }

    let plans: Vec<(String, i64, i64)> = sqlx::query_as(
        "SELECT statement, generic_plans, custom_plans FROM pg_prepared_statements \
         WHERE statement LIKE '%organization_member_custom_roles%' \
           AND statement NOT LIKE '%pg_prepared_statements%'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    // The connection holds the temporary tables, so it is not handed to anyone else.
    pool.close().await;

    assert_eq!(plans.len(), 3, "the three scope statements");
    let planned_again: Vec<_> = plans
        .iter()
        .filter(|(_, generic, _)| *generic == 0)
        .collect();
    assert!(
        planned_again.is_empty(),
        "planned again on every call: {planned_again:#?}"
    );
}
