//! DB-backed test that `user_tenants`, `user_tenant`, `effective_scopes` and `direct_scopes`
//! (the token's `tenants[]` and `active_org.permissions`) answer exactly what the plain join over
//! every seat of a person answers. They look up only the organizations that can contribute; the
//! reference below reads everything, so a missed ancestor, seat or role shows as a difference.
//!
//! The generated deployment has a tree of organizations (some suspended or archived), seats that
//! are active, invited or suspended, template and custom roles (some custom roles deleted again),
//! equal `joined_at` times, and people with 0, 1, 20, 21 and 2,000 memberships besides a few
//! dozen mixed ones.
//!
//! Skipped (each test returns at once) unless `LULLABY_TEST_DATABASE_URL` names a database that
//! starts with `lullaby_test_`; with `LULLABY_REQUIRE_DB=1` a missing database fails.

mod support;

use std::collections::HashMap;
use std::sync::Arc;

use lullaby_common::config::DatabaseConfig;
use lullaby_common::{OrganizationKind, SecretBox};
use lullaby_storage::organizations::{OrganizationStore, UserTenant};
use lullaby_storage::Storage;
use sqlx::postgres::PgPoolOptions;
use sqlx::{Executor, PgPool};
use uuid::Uuid;

/// Every `(organization, user, scope)` of every seat, as one derived table.
const ALL_SCOPES: &str = "SELECT mr.organization_id, mr.user_id, s.name AS scope \
       FROM organization_member_roles mr \
       JOIN organization_role_scopes rs ON rs.org_role_id = mr.role_id \
       JOIN organization_scopes s ON s.id = rs.scope_id \
     UNION \
     SELECT h.organization_id, h.user_id, s.name AS scope \
       FROM organization_member_custom_roles h \
       JOIN organization_custom_role_scopes crs ON crs.custom_role_id = h.custom_role_id \
       JOIN organization_scopes s ON s.id = crs.scope_id";

async fn reference_tenants(pool: &PgPool, user: Uuid, limit: usize) -> (Vec<UserTenant>, bool) {
    let rows: Vec<(Uuid, String, String, String, Vec<String>)> = sqlx::query_as(
        "SELECT o.id, o.kind, o.slug, o.path, \
             COALESCE((SELECT array_agg(r.name ORDER BY r.name) \
                 FROM organization_member_roles mr JOIN roles r ON r.id = mr.role_id \
                 WHERE mr.organization_id = om.organization_id AND mr.user_id = om.user_id), \
                 ARRAY[]::TEXT[]) \
             FROM organization_members om JOIN organizations o ON o.id = om.organization_id \
             WHERE om.user_id = $1 AND om.status = 'active' AND o.status = 'active' \
             ORDER BY om.joined_at, o.id LIMIT $2",
    )
    .bind(user)
    .bind(i64::try_from(limit).unwrap() + 1)
    .fetch_all(pool)
    .await
    .unwrap();
    let truncated = rows.len() > limit;
    let direct: Vec<(Uuid, String)> = sqlx::query_as(&format!(
        "SELECT DISTINCT om.organization_id, ms.scope FROM organization_members om \
             JOIN ({ALL_SCOPES}) ms \
                 ON ms.organization_id = om.organization_id AND ms.user_id = om.user_id \
             WHERE om.user_id = $1 AND om.status = 'active'"
    ))
    .bind(user)
    .fetch_all(pool)
    .await
    .unwrap();
    let mut by_org: HashMap<Uuid, Vec<String>> = HashMap::new();
    for (org, scope) in direct {
        by_org.entry(org).or_default().push(scope);
    }
    let tenants = rows
        .into_iter()
        .take(limit)
        .map(|(id, kind, slug, path, roles)| {
            let mut scopes: Vec<String> = std::iter::once(id)
                .chain(path.split('/').filter_map(|p| Uuid::parse_str(p).ok()))
                .filter_map(|org| by_org.get(&org))
                .flatten()
                .cloned()
                .collect();
            scopes.sort();
            scopes.dedup();
            UserTenant {
                organization_id: id,
                kind: OrganizationKind::parse(&kind).unwrap(),
                slug,
                roles,
                scopes,
            }
        })
        .collect();
    (tenants, truncated)
}

async fn reference_effective(pool: &PgPool, org: Uuid, user: Uuid) -> Vec<String> {
    sqlx::query_scalar(&format!(
        "SELECT DISTINCT ms.scope FROM organization_members om \
             JOIN ({ALL_SCOPES}) ms \
                 ON ms.organization_id = om.organization_id AND ms.user_id = om.user_id \
             WHERE om.user_id = $2 AND om.status = 'active' AND om.organization_id IN ( \
                 SELECT $1::uuid \
                 UNION \
                 SELECT unnest(string_to_array(rtrim(path, '/'), '/'))::uuid \
                     FROM organizations WHERE id = $1 AND path <> '') \
             ORDER BY ms.scope"
    ))
    .bind(org)
    .bind(user)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn reference_direct(pool: &PgPool, org: Uuid, user: Uuid) -> Vec<String> {
    sqlx::query_scalar(&format!(
        "SELECT DISTINCT ms.scope FROM organization_members om \
             JOIN ({ALL_SCOPES}) ms \
                 ON ms.organization_id = om.organization_id AND ms.user_id = om.user_id \
             WHERE om.organization_id = $1 AND om.user_id = $2 AND om.status = 'active' \
             ORDER BY ms.scope"
    ))
    .bind(org)
    .bind(user)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// A small deterministic generator, so a failure repeats.
struct Picks(u64);

impl Picks {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 33) as usize) % n
    }
}

struct Org {
    id: Uuid,
    path: String,
    custom_roles: Vec<Uuid>,
}

/// `INSERT` one organization; the path is the parent's path plus the parent.
async fn add_org(pool: &PgPool, tag: &str, n: usize, parent: Option<&Org>) -> Org {
    let id = Uuid::new_v4();
    let path = parent.map_or_else(String::new, |p| format!("{}{}/", p.path, p.id));
    let kind = ["organization", "department", "team"][path.matches('/').count().min(2)];
    sqlx::query(
        "INSERT INTO organizations (id, name, slug, owner_id, parent_id, path, kind) \
         VALUES ($1, $2, $2, $3, $4, $5, $6)",
    )
    .bind(id)
    .bind(format!("eq-{tag}-{n}"))
    .bind(Uuid::nil())
    .bind(parent.map(|p| p.id))
    .bind(&path)
    .bind(kind)
    .execute(pool)
    .await
    .unwrap();
    Org {
        id,
        path,
        custom_roles: Vec::new(),
    }
}

/// Seat `user` in `org` with picked status, join time and roles.
async fn seat(pool: &PgPool, picks: &mut Picks, org: &Org, user: Uuid, templates: &[Uuid]) {
    let status = [
        "active",
        "active",
        "active",
        "active",
        "invited",
        "suspended",
    ][picks.below(6)];
    // Few distinct times, so the order often falls back to the organization id.
    sqlx::query(
        "INSERT INTO organization_members (organization_id, user_id, status, joined_at) \
         VALUES ($1, $2, $3, timestamptz '2026-01-01' + make_interval(days => $4))",
    )
    .bind(org.id)
    .bind(user)
    .bind(status)
    .bind(i32::try_from(picks.below(4)).unwrap())
    .execute(pool)
    .await
    .unwrap();
    for role in templates {
        if picks.below(3) == 0 {
            sqlx::query(
                "INSERT INTO organization_member_roles (organization_id, user_id, role_id) \
                 VALUES ($1, $2, $3)",
            )
            .bind(org.id)
            .bind(user)
            .bind(role)
            .execute(pool)
            .await
            .unwrap();
        }
    }
    for role in &org.custom_roles {
        if picks.below(2) == 0 {
            sqlx::query(
                "INSERT INTO organization_member_custom_roles \
                     (organization_id, user_id, custom_role_id) VALUES ($1, $2, $3)",
            )
            .bind(org.id)
            .bind(user)
            .bind(role)
            .execute(pool)
            .await
            .unwrap();
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn scopes_match_the_join_over_every_seat() {
    let Some(url) = support::test_url() else {
        return;
    };
    // Applies the migrations.
    Storage::connect(&url, &DatabaseConfig::default())
        .await
        .unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&url)
        .await
        .unwrap();
    // The reference is only fast when planned for its actual user.
    let reference = PgPoolOptions::new()
        .max_connections(1)
        .after_connect(|conn, _| {
            Box::pin(async move {
                conn.execute("SET plan_cache_mode = force_custom_plan")
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await
        .unwrap();
    let store = OrganizationStore::new(pool.clone(), Arc::new(SecretBox::disabled()));
    let mut picks = Picks(7);
    let tag = Uuid::new_v4().simple().to_string();

    let templates: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM roles WHERE org_type = 'organization' ORDER BY name")
            .fetch_all(&pool)
            .await
            .unwrap();
    let scopes: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM organization_scopes ORDER BY name")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert!(!templates.is_empty() && scopes.len() > 4);

    // A tree of 36: 6 roots, 12 children, 18 grandchildren.
    let mut tree: Vec<Org> = Vec::new();
    for n in 0..36 {
        let parent = match n {
            0..=5 => None,
            6..=17 => Some((n - 6) % 6),
            _ => Some(6 + (n - 18) % 12),
        };
        let mut org = add_org(&pool, &tag, n, parent.map(|p| &tree[p])).await;
        for slug in ["first", "second", "third"].iter().take(picks.below(4)) {
            let role: Uuid = sqlx::query_scalar(
                "INSERT INTO organization_custom_roles (organization_id, slug, display_name) \
                 VALUES ($1, $2, $2) RETURNING id",
            )
            .bind(org.id)
            .bind(slug)
            .fetch_one(&pool)
            .await
            .unwrap();
            for _ in 0..3 {
                sqlx::query(
                    "INSERT INTO organization_custom_role_scopes (custom_role_id, scope_id) \
                     VALUES ($1, $2) ON CONFLICT DO NOTHING",
                )
                .bind(role)
                .bind(scopes[picks.below(scopes.len())])
                .execute(&pool)
                .await
                .unwrap();
            }
            org.custom_roles.push(role);
        }
        tree.push(org);
    }

    // Mixed people over the tree, then the fixed membership counts.
    let mut people: Vec<(Uuid, usize)> = Vec::new();
    for n in 0..40 {
        let user = Uuid::new_v4();
        let count = 1 + picks.below(30);
        let start = picks.below(tree.len());
        for k in 0..count {
            seat(
                &pool,
                &mut picks,
                &tree[(start + k) % tree.len()],
                user,
                &templates,
            )
            .await;
        }
        people.push((user, n));
    }
    // Deleted again after they were held.
    for org in &mut tree {
        if org.custom_roles.len() > 1 {
            let role = org.custom_roles.pop().unwrap();
            sqlx::query("DELETE FROM organization_member_custom_roles WHERE custom_role_id = $1")
                .bind(role)
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("DELETE FROM organization_custom_roles WHERE id = $1")
                .bind(role)
                .execute(&pool)
                .await
                .unwrap();
        }
    }
    for (i, org) in tree.iter().enumerate() {
        let status = match i % 9 {
            1 => "archived",
            5 => "suspended",
            _ => continue,
        };
        sqlx::query("UPDATE organizations SET status = $2 WHERE id = $1")
            .bind(org.id)
            .bind(status)
            .execute(&pool)
            .await
            .unwrap();
    }

    // 0, 1, 20 and 21 memberships, all active, in the deepest organizations first so that their
    // ancestors fall outside the returned page or are not seats at all.
    for count in [0usize, 1, 20, 21] {
        let user = Uuid::new_v4();
        for org in tree.iter().rev().take(count) {
            seat(&pool, &mut picks, org, user, &templates).await;
        }
        sqlx::query("UPDATE organization_members SET status = 'active' WHERE user_id = $1")
            .bind(user)
            .execute(&pool)
            .await
            .unwrap();
        people.push((user, count));
    }
    // 2,000 memberships, among them the whole tree, joined last: the ancestors of the listed
    // organizations are far beyond the limit.
    let many = Uuid::new_v4();
    let flat: Vec<Uuid> = sqlx::query_scalar(
        "INSERT INTO organizations (name, slug, owner_id, parent_id, path, kind) \
         SELECT 'eqm-' || $1 || '-' || n, 'eqm-' || $1 || '-' || n, $2, $3, $4, 'department' \
           FROM generate_series(1, 1964) n RETURNING id",
    )
    .bind(&tag)
    .bind(Uuid::nil())
    .bind(tree[0].id)
    .bind(format!("{}/", tree[0].id))
    .fetch_all(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO organization_members (organization_id, user_id, joined_at) \
         SELECT id, $2, timestamptz '2026-01-01' FROM unnest($1::uuid[]) AS id",
    )
    .bind(&flat)
    .bind(many)
    .execute(&pool)
    .await
    .unwrap();
    for org in &tree {
        seat(&pool, &mut picks, org, many, &templates).await;
    }
    sqlx::query(
        "UPDATE organization_members SET joined_at = '2026-06-01' \
                  WHERE user_id = $1 AND organization_id <> ALL($2)",
    )
    .bind(many)
    .bind(&flat)
    .execute(&pool)
    .await
    .unwrap();
    people.push((many, 2000));

    let mut with_scopes = 0;
    let mut inherited = 0;
    for (user, label) in &people {
        for limit in [1usize, 20, 1000] {
            let got = store.user_tenants(*user, limit).await.unwrap();
            let want = reference_tenants(&reference, *user, limit).await;
            assert_eq!(got, want, "user_tenants, person {label}, limit {limit}");
            with_scopes += got.0.iter().filter(|t| !t.scopes.is_empty()).count();
        }
        let (all, _) = reference_tenants(&reference, *user, 20).await;
        let asked: Vec<Uuid> = tree
            .iter()
            .map(|o| o.id)
            .chain(all.iter().take(3).map(|t| t.organization_id))
            .chain(std::iter::once(Uuid::new_v4()))
            .collect();
        for org in asked {
            let effective = store.effective_scopes(org, *user).await.unwrap();
            assert_eq!(
                effective,
                reference_effective(&reference, org, *user).await,
                "effective_scopes, person {label}, organization {org}"
            );
            let direct = store.direct_scopes(org, *user).await.unwrap();
            assert_eq!(
                direct,
                reference_direct(&reference, org, *user).await,
                "direct_scopes, person {label}, organization {org}"
            );
            inherited += usize::from(effective != direct);
            for limit in [1usize, 20, 1000] {
                let one = store.user_tenant(*user, org, limit).await.unwrap();
                let listed = reference_tenants(&reference, *user, limit)
                    .await
                    .0
                    .into_iter()
                    .find(|t| t.organization_id == org);
                assert_eq!(one, listed, "user_tenant, person {label}, limit {limit}");
            }
        }
    }
    // The generated data exercises what it is meant to.
    assert!(
        with_scopes > 200 && inherited > 50,
        "{with_scopes} {inherited}"
    );

    let ids: Vec<Uuid> = flat;
    sqlx::query("DELETE FROM organizations WHERE id = ANY($1)")
        .bind(ids)
        .execute(&pool)
        .await
        .unwrap();
    for org in tree.iter().rev() {
        sqlx::query("DELETE FROM organizations WHERE id = $1")
            .bind(org.id)
            .execute(&pool)
            .await
            .unwrap();
    }
}
