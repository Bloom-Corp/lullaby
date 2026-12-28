//! `GET /organizations` carries the caller's own seat, so the account center needs no member
//! list to show it: the seat must agree with what `/members` and `/scopes` answer, and the number
//! of statements must not grow with the number of organizations.
//!
//! DB-backed: each test returns at once when `LULLABY_TEST_DATABASE_URL` is unset.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::http::{Method, StatusCode};
use lullaby_common::config::CacheConfig;
use lullaby_common::{MemberRole, MemberStatus, Organization, OrganizationMember, UserRole};
use serde_json::{json, Value};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};
use uuid::Uuid;

use crate::handlers::sign_in_experience::tests::{authed, user_with_token};
use crate::test_support::{
    app_for, browser_session, cookie_request, schema_url, test_database_url, test_state,
    test_state_in_schema, TestResponse, TEST_ORIGIN,
};
use crate::AppState;

/// Counts the statements sqlx logs on this thread.
struct Statements(Arc<AtomicUsize>);

impl Subscriber for Statements {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.target() == "sqlx::query"
    }
    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }
    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn event(&self, _: &Event<'_>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

async fn get(app: &axum::Router, uri: &str, token: &str) -> TestResponse {
    authed(app, Method::GET, uri, token, None).await
}

/// A new organization (under `parent`) where `user` holds a seat.
async fn seat(
    state: &AppState,
    owner: Uuid,
    parent: Option<Uuid>,
    user: Uuid,
    role: MemberRole,
    status: MemberStatus,
) -> Uuid {
    let store = state.storage.organizations();
    let slug = format!("mine-{}", Uuid::new_v4().simple());
    let org = Organization::new(slug.clone(), slug, owner);
    let id = org.id;
    match parent {
        Some(parent) => drop(store.create_child(parent, &org).await.unwrap()),
        None => store.create_organization(&org).await.unwrap(),
    }
    let mut member = OrganizationMember::new(id, user, role);
    member.status = status;
    store.add_member(&member).await.unwrap();
    id
}

fn item(list: &Value, org: Uuid) -> &Value {
    list.as_array()
        .unwrap()
        .iter()
        .find(|o| o["id"] == json!(org))
        .unwrap_or_else(|| panic!("{org} is not listed in {list}"))
}

#[tokio::test]
async fn each_item_carries_the_seat_the_members_and_scopes_routes_answer() {
    if test_database_url().is_none() {
        return;
    }
    let state = test_state().await;
    let app = app_for(state.clone()).await;
    let (owner, _) = user_with_token(&state, UserRole::User).await;
    let (caller, token) = user_with_token(&state, UserRole::User).await;
    use MemberRole::{Admin, Member};
    use MemberStatus::{Active, Invited, Suspended};

    let parent = seat(&state, owner.id, None, caller.id, Admin, Active).await;
    // Its own seat is a plain one; the admin scopes come down from the parent.
    let child = seat(&state, owner.id, Some(parent), caller.id, Member, Active).await;
    let plain = seat(&state, owner.id, None, caller.id, Member, Active).await;
    let suspended = seat(&state, owner.id, None, caller.id, Admin, Suspended).await;
    let invited = seat(&state, owner.id, None, caller.id, Member, Invited).await;
    // A suspended seat under an organization the caller administers: still nothing.
    let shut = seat(&state, owner.id, Some(parent), caller.id, Member, Suspended).await;

    let res = get(&app, "/organizations", &token).await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text());
    let list = res.json();
    assert_eq!(list.as_array().unwrap().len(), 6, "{list}");

    for org in [parent, child, plain] {
        let mine = item(&list, org);
        let members = get(&app, &format!("/organizations/{org}/members"), &token).await;
        assert_eq!(members.status, StatusCode::OK, "{}", members.text());
        let row = members.json()[0].clone();
        assert_eq!(mine["my_status"], row["status"], "{mine}");
        assert_eq!(mine["my_roles"], row["roles"], "{mine}");
        let scopes = get(&app, &format!("/organizations/{org}/scopes"), &token).await;
        assert_eq!(mine["my_scopes"], scopes.json()["my_scopes"], "{mine}");
    }
    assert_eq!(item(&list, plain)["my_roles"], json!(["member"]));
    let inherited = &item(&list, child)["my_scopes"];
    assert!(
        inherited
            .as_array()
            .unwrap()
            .contains(&json!("org:members:write")),
        "{inherited}"
    );

    // An archived organization is not listed at all.
    let archived = seat(&state, owner.id, None, caller.id, Member, Active).await;
    let store = state.storage.organizations();
    store
        .archive_organization(archived, owner.id)
        .await
        .unwrap();
    let res = get(&app, "/organizations", &token).await;
    let ids: Vec<Value> = res
        .json()
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["id"].clone())
        .collect();
    assert_eq!(ids.len(), 6, "{ids:?}");
    assert!(!ids.contains(&json!(archived)), "{ids:?}");

    // A seat that may not read the member list learns nothing about itself from the list either.
    for org in [suspended, invited, shut] {
        let members = get(&app, &format!("/organizations/{org}/members"), &token).await;
        assert_eq!(members.status, StatusCode::FORBIDDEN, "{}", members.text());
        let mine = item(&list, org);
        for field in ["my_status", "my_roles", "my_scopes"] {
            assert!(mine.get(field).is_none(), "{field} in {mine}");
        }
    }
}

#[tokio::test]
async fn the_list_reads_the_same_number_of_statements_for_one_organization_and_many() {
    if test_database_url().is_none() {
        return;
    }
    let state = test_state().await;
    let app = app_for(state.clone()).await;
    let (owner, _) = user_with_token(&state, UserRole::User).await;
    let (caller, token) = user_with_token(&state, UserRole::User).await;
    let add = || {
        seat(
            &state,
            owner.id,
            None,
            caller.id,
            MemberRole::Member,
            MemberStatus::Active,
        )
    };

    let count = Arc::new(AtomicUsize::new(0));
    // With a single scoped subscriber, tracing caches a call site first reached on another test's
    // thread as disabled for good; a second live one makes it ask them all.
    let _second = tracing::Dispatch::new(Statements(Default::default()));
    let _guard = tracing::subscriber::set_default(Statements(count.clone()));
    let statements = || async {
        let before = count.load(Ordering::SeqCst);
        let res = get(&app, "/organizations", &token).await;
        assert_eq!(res.status, StatusCode::OK, "{}", res.text());
        count.load(Ordering::SeqCst) - before
    };

    add().await;
    statements().await; // the first request may warm a cache
    let one = statements().await;
    for _ in 0..5 {
        add().await;
    }
    let six = statements().await;
    assert!(one > 0, "no statement was seen");
    assert_eq!(six, one, "statements grew with the number of organizations");
}

/// A bound session lists its own organization alone, with the seat `/members` and `/scopes`
/// answer it (a parent's scopes included), and never opens another organization's sealed SSO
/// configuration: one that no key opens any more must not fail the list.
#[tokio::test]
async fn a_bound_session_reads_its_own_organization_alone() {
    // A schema of its own: the unopenable row must not reach tests that list every organization.
    let cache = lullaby_storage::CacheStore::connect(&CacheConfig {
        enabled: false,
        ..CacheConfig::default()
    })
    .await;
    let Some(state) = test_state_in_schema("my_organizations_test", cache, |_| {}).await else {
        return;
    };
    let app = app_for(state.clone()).await;
    let (owner, _) = user_with_token(&state, UserRole::User).await;
    let (caller, token) = user_with_token(&state, UserRole::User).await;
    use MemberRole::{Admin, Member};
    use MemberStatus::Active;

    let parent = seat(&state, owner.id, None, caller.id, Admin, Active).await;
    let child = seat(&state, owner.id, Some(parent), caller.id, Member, Active).await;
    let other = seat(&state, owner.id, None, caller.id, Member, Active).await;
    let pool = sqlx::PgPool::connect(&schema_url("my_organizations_test").await.unwrap())
        .await
        .unwrap();
    let seal = |config: Option<Value>| {
        sqlx::query("UPDATE organizations SET sso_config = $2 WHERE id = $1")
            .bind(other)
            .bind(config)
            .execute(&pool)
    };
    seal(Some(
        json!({ "client_secret": "v1.gone.AAAAAAAAAAAAAAAA.AAAAAAAAAAAAAAAAAAAAAAAA" }),
    ))
    .await
    .unwrap();

    // The row really cannot be opened: a session that may see it fails on it.
    let res = get(&app, "/organizations", &token).await;
    assert_eq!(
        res.status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "{}",
        res.text()
    );

    // `bind_session` works on the default schema only.
    let (cookie, session) = browser_session(&state, &caller).await;
    sqlx::query("UPDATE sessions SET sso_org_id = $2 WHERE id = $1")
        .bind(session)
        .bind(child)
        .execute(&pool)
        .await
        .unwrap();
    let call = |uri: String| {
        let (app, cookie) = (&app, &cookie);
        async move { cookie_request(app, Method::GET, &uri, cookie, Some(TEST_ORIGIN), None).await }
    };

    let res = call("/organizations".into()).await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text());
    let list = res.json();
    assert_eq!(list.as_array().unwrap().len(), 1, "{list}");
    let mine = item(&list, child);
    let members = call(format!("/organizations/{child}/members")).await;
    assert_eq!(members.status, StatusCode::OK, "{}", members.text());
    let rows = members.json();
    let row = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["user_id"] == json!(caller.id))
        .unwrap();
    assert_eq!(mine["my_status"], row["status"], "{mine}");
    assert_eq!(mine["my_roles"], row["roles"], "{mine}");
    let scopes = call(format!("/organizations/{child}/scopes")).await;
    assert_eq!(mine["my_scopes"], scopes.json()["my_scopes"], "{mine}");
    assert!(
        mine["my_scopes"]
            .as_array()
            .unwrap()
            .contains(&json!("org:members:write")),
        "the parent's scopes: {mine}"
    );
    seal(None).await.unwrap();
}
