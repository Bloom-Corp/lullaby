//! A SCIM write reads and writes through its own transaction's connection. A request that asks the
//! pool for a second one while it holds a row or address lock stalls every request once enough of
//! them wait for that lock: the waiters hold all the connections and the holder never gets another.
//! A pool of **one** makes that certain with a single request.

use axum::http::{Method, StatusCode};
use chrono::{Duration, Utc};
use serde_json::{json, Value};

use super::middleware_tests::{directory_in, Fx};
use crate::test_support::{app_for, test_database_url, test_state_with_redis, TestResponse};

const PATCH_OP: &str = "urn:ietf:params:scim:api:messages:2.0:PatchOp";

async fn fx_with_one_connection() -> Option<Fx> {
    test_database_url()?;
    let (state, redis) = test_state_with_redis(|c| {
        c.security.scim_enabled = true;
        c.database.max_connections = 1;
        c.database.acquire_timeout_secs = 5;
    })
    .await?;
    let (org, dir, token) = directory_in(&state).await;
    let app = app_for(state.clone()).await;
    Some(Fx {
        state,
        app,
        org,
        dir,
        token,
        _redis: redis,
    })
}

fn user_doc(user_name: &str, work: &str, active: bool) -> Value {
    json!({
        "schemas": ["urn:ietf:params:scim:schemas:core:2.0:User"],
        "userName": user_name,
        "active": active,
        "emails": [{"type": "work", "value": work, "primary": true}],
    })
}

fn patch_of(op: &str, path: &str, value: Value) -> Value {
    json!({"schemas": [PATCH_OP], "Operations": [{"op": op, "path": path, "value": value}]})
}

#[track_caller]
fn expect(failed: &mut Vec<String>, step: &str, res: &TestResponse, status: StatusCode) {
    if res.status != status {
        failed.push(format!("{step}: {}", res.status));
    }
}

fn id_of(res: &TestResponse) -> String {
    res.json()["id"].as_str().unwrap_or_default().to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn every_scim_write_needs_only_its_own_connection() {
    let Some(f) = fx_with_one_connection().await else {
        return;
    };
    f.approve_domain().await;
    let mut failed = Vec::new();

    // Matching runs for a person stored while the directory only observes, and again for a change
    // to them; the worker matches them once the directory is authoritative.
    let waiting = f.email("waiting");
    let res = f.post_user(user_doc("waiting", &waiting, true)).await;
    expect(&mut failed, "observing POST", &res, StatusCode::CREATED);
    let waiting_id = id_of(&res);
    let res = f
        .write(
            Method::PATCH,
            &format!("/Users/{waiting_id}"),
            Some(patch_of("replace", "displayName", json!("W"))),
        )
        .await;
    expect(&mut failed, "PATCH of no account", &res, StatusCode::OK);
    f.set_state("authoritative").await;
    for row in f
        .state
        .storage
        .scim()
        .claim_due(Utc::now() + Duration::seconds(1), 100, Some(f.dir.id))
        .await
        .unwrap()
    {
        if let Err(e) = crate::scim_worker::recompute_for_tests(&f.state, &row).await {
            failed.push(format!("worker: {e}"));
        }
    }

    // A new account, then its deactivation, reactivation and deletion.
    let address = f.email("new");
    let res = f.post_user(user_doc("new", &address, true)).await;
    expect(&mut failed, "POST creating", &res, StatusCode::CREATED);
    let user = id_of(&res);
    for (step, active) in [("deactivate", false), ("reactivate", true)] {
        let res = f
            .write(
                Method::PATCH,
                &format!("/Users/{user}"),
                Some(patch_of("replace", "active", json!(active))),
            )
            .await;
        expect(&mut failed, step, &res, StatusCode::OK);
    }
    let res = f
        .write(
            Method::PUT,
            &format!("/Users/{user}"),
            Some(user_doc("new", &address, true)),
        )
        .await;
    expect(&mut failed, "PUT user", &res, StatusCode::OK);

    // Accounts that already exist: one somebody else holds verified, and one this organization
    // manages (the account a deleted directory user leaves behind).
    let held = f.email("held");
    f.account(&held, true).await;
    let res = f.post_user(user_doc("held", &held, true)).await;
    expect(&mut failed, "POST of a held", &res, StatusCode::CREATED);
    let res = f
        .write(Method::DELETE, &format!("/Users/{user}"), None)
        .await;
    expect(&mut failed, "DELETE user", &res, StatusCode::NO_CONTENT);
    let res = f.post_user(user_doc("new-again", &address, true)).await;
    expect(&mut failed, "POST of managed", &res, StatusCode::CREATED);
    let user = id_of(&res);

    // Groups.
    let res = f
        .write(
            Method::POST,
            "/Groups",
            Some(json!({"displayName": "G", "members": [{"value": user}]})),
        )
        .await;
    expect(&mut failed, "POST group", &res, StatusCode::CREATED);
    let group = id_of(&res);
    let path = format!("/Groups/{group}");
    let add = patch_of("add", "members", json!([{"value": waiting_id}]));
    let res = f.write(Method::PATCH, &path, Some(add)).await;
    expect(&mut failed, "PATCH group", &res, StatusCode::OK);
    let res = f
        .write(Method::PUT, &path, Some(json!({"displayName": "H"})))
        .await;
    expect(&mut failed, "PUT group", &res, StatusCode::OK);
    let res = f.write(Method::DELETE, &path, None).await;
    expect(&mut failed, "DELETE group", &res, StatusCode::NO_CONTENT);

    assert!(
        failed.is_empty(),
        "these writes took a second connection: {failed:#?}"
    );
    f.done().await;
}
