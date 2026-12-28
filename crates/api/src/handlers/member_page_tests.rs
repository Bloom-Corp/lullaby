//! `GET /organizations/:org_id/members` with `limit`, `cursor` and `q`, through the real router.
//!
//! DB-backed: each test returns at once without `LULLABY_TEST_DATABASE_URL`.

use axum::{http::Method, http::StatusCode, Router};
use chrono::{Duration, Utc};
use lullaby_common::{MemberRole, Organization, OrganizationMember, User, UserRole};
use uuid::Uuid;

use crate::handlers::sign_in_experience::tests::{authed, user_with_token};
use crate::test_support::{app_for, test_database_url, test_state, TestResponse};
use crate::AppState;

struct Fx {
    state: AppState,
    app: Router,
    admin_token: String,
    member_token: String,
    org: Uuid,
    /// In the order the list answers: by join time, then user id.
    ids: Vec<Uuid>,
    tag: String,
}

/// An organization with an owner and four members, two of them joined in the same instant.
async fn fx() -> Option<Fx> {
    test_database_url()?;
    let state = test_state().await;
    let app = app_for(state.clone()).await;
    let (_, admin_token) = user_with_token(&state, UserRole::Admin).await;
    let (member, member_token) = user_with_token(&state, UserRole::User).await;
    let tag = Uuid::new_v4().simple().to_string();
    let mut others = Vec::new();
    for name in ["Asha", "Bruno", "Chen %_", ""] {
        let mut user = User::new(
            format!("who{}-{tag}@d{tag}.invalid", others.len()),
            "".into(),
        );
        user.name = (!name.is_empty()).then(|| name.to_string());
        state.storage.users().create(&user).await.unwrap();
        others.push(user.id);
    }
    let org = Organization::new(format!("Page {tag}"), format!("page-{tag}"), others[0]);
    let store = state.storage.organizations();
    store.create_organization(&org).await.unwrap();
    let start = Utc::now() - Duration::days(1);
    // Asha owns it; Bruno and Chen join at the same instant; the signed-in member is last.
    let joins = [
        (others[0], 0, MemberRole::Owner),
        (others[1], 1, MemberRole::Member),
        (others[2], 1, MemberRole::Member),
        (others[3], 2, MemberRole::Member),
        (member.id, 3, MemberRole::Member),
    ];
    for (user, minutes, role) in joins {
        let mut seat = OrganizationMember::new(org.id, user, role);
        seat.joined_at = start + Duration::minutes(minutes);
        store.add_member(&seat).await.unwrap();
    }
    let mut ids = joins.map(|j| j.0).to_vec();
    ids[1..3].sort();
    Some(Fx {
        state,
        app,
        admin_token,
        member_token,
        org: org.id,
        ids,
        tag,
    })
}

impl Fx {
    async fn get(&self, token: &str, query: &str) -> TestResponse {
        let uri = format!("/organizations/{}/members{query}", self.org);
        authed(&self.app, Method::GET, &uri, token, None).await
    }

    /// The user ids of a 200 answer.
    async fn ids(&self, token: &str, query: &str) -> Vec<Uuid> {
        let res = self.get(token, query).await;
        assert_eq!(res.status, StatusCode::OK, "{query}: {}", res.text());
        ids(&res)
    }
}

fn ids(res: &TestResponse) -> Vec<Uuid> {
    res.json()
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["user_id"].as_str().unwrap().parse().unwrap())
        .collect()
}

fn next(res: &TestResponse) -> Option<String> {
    res.headers
        .get("x-next-cursor")
        .map(|v| v.to_str().unwrap().to_string())
}

#[tokio::test(flavor = "multi_thread")]
async fn limit_pages_the_member_list_and_no_limit_answers_it_whole() {
    // DB-backed. Before this the route ignored every parameter and answered the whole list.
    let Some(fx) = fx().await else { return };

    let whole = fx.get(&fx.admin_token, "").await;
    let mut listed = ids(&whole);
    listed[1..3].sort();
    assert_eq!(listed, fx.ids);
    assert_eq!(next(&whole), None);

    let mut seen = Vec::new();
    let mut query = "?limit=2".to_string();
    let mut sizes = Vec::new();
    loop {
        let res = fx.get(&fx.admin_token, &query).await;
        assert_eq!(res.status, StatusCode::OK, "{}", res.text());
        sizes.push(ids(&res).len());
        seen.extend(ids(&res));
        let Some(cursor) = next(&res) else { break };
        query = format!("?limit=2&cursor={cursor}");
    }
    assert_eq!(sizes, [2, 2, 1]);
    assert_eq!(seen, fx.ids, "every member once, in order, across a tie");

    // A page row carries what a row of the whole list carries, contact included.
    let page = fx.get(&fx.admin_token, "?limit=200").await;
    assert_eq!(next(&page), None);
    let row = |res: &TestResponse, id: Uuid| {
        let rows = res.json();
        let found = rows.as_array().unwrap().iter();
        found
            .into_iter()
            .find(|m| m["user_id"] == id.to_string())
            .cloned()
            .unwrap()
    };
    for id in &fx.ids {
        assert_eq!(row(&page, *id), row(&whole, *id));
    }

    for bad in ["?limit=0", "?limit=x", "?limit=2&cursor=nope"] {
        let res = fx.get(&fx.admin_token, bad).await;
        assert_eq!(res.status, StatusCode::BAD_REQUEST, "{bad}: {}", res.text());
    }
    let long = format!("?limit=2&q={}", "a".repeat(101));
    let res = fx.get(&fx.admin_token, &long).await;
    assert_eq!(res.status, StatusCode::BAD_REQUEST, "{}", res.text());
    // Without `limit` the other parameters change nothing.
    assert_eq!(
        fx.ids(&fx.admin_token, "?q=Asha&cursor=nope").await.len(),
        5
    );
    assert_eq!(fx.ids(&fx.admin_token, "?q=a&q=b").await.len(), 5);

    let (_, outsider) = user_with_token(&fx.state, UserRole::User).await;
    let res = fx.get(&outsider, "?limit=2&q=Asha").await;
    assert_eq!(res.status, StatusCode::FORBIDDEN, "{}", res.text());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_search_matches_only_what_the_caller_is_shown() {
    // DB-backed.
    let Some(fx) = fx().await else { return };
    let tag = &fx.tag;
    let asha = vec![fx.ids[0]];
    for token in [&fx.admin_token, &fx.member_token] {
        assert_eq!(fx.ids(token, "?limit=50&q=ash").await, asha);
        // A wildcard is a letter like any other.
        assert_eq!(fx.ids(token, "?limit=50&q=%25_").await.len(), 1);
        assert_eq!(
            fx.ids(token, &format!("?limit=50&q={}", fx.ids[0])).await,
            asha
        );
        // The domain is in the masked address every member sees.
        let domain = format!("?limit=50&q=%40d{tag}");
        assert_eq!(fx.ids(token, &domain).await.len(), 4);
    }
    // The full address is shown to a platform admin only, so only their search reads it: a
    // member must not learn whose address an organization holds by guessing it.
    let address = format!("?limit=50&q=who1-{tag}");
    assert_eq!(fx.ids(&fx.admin_token, &address).await.len(), 1);
    assert!(fx.ids(&fx.member_token, &address).await.is_empty());

    // The next page of a search is a search.
    let res = fx
        .get(&fx.member_token, &format!("?limit=3&q=%40d{tag}"))
        .await;
    let cursor = next(&res).expect("four match");
    let rest = fx
        .get(
            &fx.member_token,
            &format!("?limit=3&q=%40d{tag}&cursor={cursor}"),
        )
        .await;
    assert_eq!(ids(&rest).len(), 1);
    assert_eq!(next(&rest), None);
}
