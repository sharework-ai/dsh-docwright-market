//! DB-backed integration tests. `#[sqlx::test]` provisions a scratch
//! Postgres database per test and applies the real migrations
//! (`../../supabase/migrations` — 0000 stubs the GoTrue `auth` schema, a
//! no-op on a live Supabase). These cover the market's own rules: queue
//! dedup, version uniqueness/monotonicity, ownership, content-change
//! requirement, catalog upsert, and the review transition.

use sqlx::PgPool;
use uuid::Uuid;

use super::admin::{mark_reviewed, publish_suite, upsert_published_pack, SubmissionRow};
use super::submissions::check_submission_rules;
use super::suites::{check_suite_rules, enabled_suites, membership_map, SuiteMeta};
use crate::auth::AuthUser;
use crate::error::AppError;
use serde_json::{json, Value};

// Surface the swallowed sqlx errors behind AppError::internal during tests.
static INIT: std::sync::Once = std::sync::Once::new();
pub(crate) fn init_log() {
    INIT.call_once(|| {
        let _ = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::ERROR)
            .try_init();
    });
}

fn user(id: Uuid) -> AuthUser {
    AuthUser { id, email: Some("author@example.invalid".into()) }
}

pub(crate) async fn seed_user(pool: &PgPool, id: Uuid) {
    sqlx::query("insert into auth.users (id, email) values ($1, $2)")
        .bind(id)
        .bind("author@example.invalid")
        .execute(pool)
        .await
        .expect("seed auth user");
}

/// Profiles row with (optionally) a publisher org — submitting requires one.
pub(crate) async fn seed_profile(pool: &PgPool, id: Uuid, org: Option<&str>) {
    sqlx::query("insert into profiles (id, org) values ($1, $2)")
        .bind(id)
        .bind(org)
        .execute(pool)
        .await
        .expect("seed profile");
}

pub(crate) async fn seed_pack(pool: &PgPool, name: &str, version: &str, author_id: Uuid, hash: &str) {
    sqlx::query(
        "insert into packs (name, version, description, tags, author, author_id, license, \
         content_hash, tarball_path, tarball_sha256) \
         values ($1, $2, $3, ARRAY['it']::text[], 'author', $4, 'MIT', $5, 'tarballs/x.tgz', 'sha256:x')",
    )
    .bind(name)
    .bind(version)
    .bind(json!({ "en": "seed", "zh": "种子" }))
    .bind(author_id)
    .bind(hash)
    .execute(pool)
    .await
    .expect("seed pack");
}

pub(crate) async fn seed_submission(
    pool: &PgPool,
    id: Uuid,
    name: &str,
    version: &str,
    uploader: Uuid,
    status: &str,
) {
    sqlx::query(
        "insert into submissions (id, pack_name, version, uploader, status, report) \
         values ($1, $2, $3, $4, $5, $6::jsonb)",
    )
    .bind(id)
    .bind(name)
    .bind(version)
    .bind(uploader)
    .bind(status)
    .bind(r#"{}"#)
    .execute(pool)
    .await
    .expect("seed submission");
}

pub(crate) async fn seed_suite(pool: &PgPool, name: &str, members: &[&str], enabled: bool, author_id: Uuid) {
    sqlx::query(
        "insert into suites (name, version, description, tags, author, author_id, members, enabled) \
         values ($1, '1.0.0', $2::jsonb, ARRAY['it']::text[], 'author', $3, $4::jsonb, $5)",
    )
    .bind(name)
    .bind(r#"{"en":"seed suite","zh":"种子套件"}"#)
    .bind(author_id)
    .bind(serde_json::to_value(members).unwrap())
    .bind(enabled)
    .execute(pool)
    .await
    .expect("seed suite");
}

/// A pack_versions row matching seed_pack's catalog row — the download
/// counter gates on the version history, so counting tests seed this too.
pub(crate) async fn seed_version_row(pool: &PgPool, name: &str, hash: &str) {
    sqlx::query(
        "insert into pack_versions (name, version, description, content_hash, \
         tarball_path, tarball_sha256) values ($1, '0.1.0', '{}'::jsonb, $2, 'tarballs/x.tgz', 'sha256:x')",
    )
    .bind(name)
    .bind(hash)
    .execute(pool)
    .await
    .expect("seed version row");
}

fn suite_meta(name: &str, version: &str, members: &[&str]) -> SuiteMeta {
    SuiteMeta::parse(&json!({
        "name": name,
        "version": version,
        "description": { "en": "a suite", "zh": "套件" },
        "tags": ["it"],
        "members": members,
    }))
    .expect("valid suite meta")
}

fn err_text(error: AppError) -> String {
    error.message
}

#[sqlx::test(migrations = "../supabase/migrations")]
async fn first_submission_passes_all_rules(pool: PgPool) {
    init_log();
    let author = user(Uuid::new_v4());
    check_submission_rules(&pool, &author, "fresh-pack", "0.1.0", "sha256:a")
        .await
        .expect("an empty catalog accepts any first submission");
}

#[sqlx::test(migrations = "../supabase/migrations")]
async fn pending_submission_blocks_the_queue(pool: PgPool) {
    init_log();
    let uploader = Uuid::new_v4();
    seed_user(&pool, uploader).await;
    seed_submission(&pool, Uuid::new_v4(), "busy-pack", "0.1.0", uploader, "pending").await;

    let error = check_submission_rules(&pool, &user(uploader), "busy-pack", "0.2.0", "sha256:b")
        .await
        .expect_err("a pending same-name submission must block");
    assert!(err_text(error).contains("awaiting review"));
}

#[sqlx::test(migrations = "../supabase/migrations")]
async fn reused_version_is_rejected_even_after_review(pool: PgPool) {
    init_log();
    let uploader = Uuid::new_v4();
    seed_user(&pool, uploader).await;
    seed_submission(&pool, Uuid::new_v4(), "old-pack", "0.3.0", uploader, "approved").await;

    let error = check_submission_rules(&pool, &user(uploader), "old-pack", "0.3.0", "sha256:c")
        .await
        .expect_err("a (name, version) pair must be unique forever");
    assert!(err_text(error).contains("bump the version"));
}

#[sqlx::test(migrations = "../supabase/migrations")]
async fn updates_require_the_original_author(pool: PgPool) {
    init_log();
    let owner = Uuid::new_v4();
    let other = Uuid::new_v4();
    seed_user(&pool, owner).await;
    seed_user(&pool, other).await;
    seed_pack(&pool, "owned-pack", "0.1.0", owner, "sha256:a").await;

    let error = check_submission_rules(&pool, &user(other), "owned-pack", "0.2.0", "sha256:b")
        .await
        .expect_err("another account must not update someone else's pack");
    assert!(err_text(error).contains("another account"));
}

#[sqlx::test(migrations = "../supabase/migrations")]
async fn version_must_strictly_increase(pool: PgPool) {
    init_log();
    let owner = Uuid::new_v4();
    seed_user(&pool, owner).await;
    seed_pack(&pool, "stable-pack", "0.2.0", owner, "sha256:a").await;

    let same = check_submission_rules(&pool, &user(owner), "stable-pack", "0.2.0", "sha256:b")
        .await
        .expect_err("same version must not pass");
    assert!(err_text(same).contains("strictly increase"));

    let lower = check_submission_rules(&pool, &user(owner), "stable-pack", "0.1.9", "sha256:b")
        .await
        .expect_err("lower version must not pass");
    assert!(err_text(lower).contains("strictly increase"));

    check_submission_rules(&pool, &user(owner), "stable-pack", "0.3.0", "sha256:b")
        .await
        .expect("higher version passes");
}

#[sqlx::test(migrations = "../supabase/migrations")]
async fn identical_content_is_rejected(pool: PgPool) {
    init_log();
    let owner = Uuid::new_v4();
    seed_user(&pool, owner).await;
    seed_pack(&pool, "frozen-pack", "0.1.0", owner, "sha256:same").await;

    let error = check_submission_rules(&pool, &user(owner), "frozen-pack", "0.2.0", "sha256:same")
        .await
        .expect_err("same content under a bumped version is a no-op upload");
    assert!(err_text(error).contains("identical"));
}

#[sqlx::test(migrations = "../supabase/migrations")]
async fn first_publish_lands_the_catalog_row_and_the_history(pool: PgPool) {
    init_log();
    let uploader = Uuid::new_v4();
    seed_user(&pool, uploader).await;
    seed_profile(&pool, uploader, Some("sharework-ai")).await;
    let sub = SubmissionRow {
        id: Uuid::new_v4(),
        pack_name: "published-pack".into(),
        version: "0.1.0".into(),
        uploader,
        archive_path: Some("archive.tgz".into()),
        report: json!({}),
        tags: Some(vec!["it".into()]),
        author: Some("sharework-ai".into()),
        license: Some("MIT".into()),
        homepage: None,
        kind: "pack".into(),
        suite_meta: None,
    };
    let manifest = json!({
        "description": { "en": "eng", "zh": "中文" },
        "consumes": ["cosmic-func"],
        "languages": ["zh-CN"],
        "requiresTopic": true,
        "artifactPrefix": "CARD",
        "compatibleFrom": "0.0.9",
    });
    upsert_published_pack(&pool, &sub, &manifest, "sha256:h1", true, "tarballs/p-0.1.0.tgz", "sha256:t1", "sharework-ai")
        .await
        .expect("first publish writes the row");

    let row: (String, Value, bool, bool, Vec<String>, String, Option<String>, String, Option<String>, Option<String>) = sqlx::query_as(
        "select version, description, has_function_rules, requires_topic, tags, author, \
         org, status, compatible_from, \
         (select compatible_from from pack_versions where name = 'published-pack' limit 1) \
         from packs where name = 'published-pack'",
    )
    .fetch_one(&pool)
    .await
    .expect("row must exist");
    assert_eq!(row.0, "0.1.0");
    assert_eq!(row.1, json!({ "en": "eng", "zh": "中文" }));
    assert!(row.2, "has_function_rules from the report");
    assert!(row.3, "requiresTopic from the manifest");
    assert_eq!(row.4, vec!["it".to_string()]);
    assert_eq!(row.5, "sharework-ai");
    assert_eq!(row.6.as_deref(), Some("sharework-ai"), "org stamped from the uploader profile");
    assert_eq!(row.7, "active", "new packs start active");
    // compatibleFrom rides the manifest into the catalog AND the history row
    // (the update lane reads the floor of the exact version it installs).
    assert_eq!(row.8.as_deref(), Some("0.0.9"));
    assert_eq!(row.9.as_deref(), Some("0.0.9"));

    // The publish also opened the version history, carrying provenance.
    let (versions, submission_id): (i64, Option<Uuid>) = sqlx::query_as(
        "select count(*), (select submission_id from pack_versions where name = 'published-pack' limit 1) \
         from pack_versions where name = 'published-pack'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(versions, 1);
    assert_eq!(submission_id, Some(sub.id));
}

#[sqlx::test(migrations = "../supabase/migrations")]
async fn update_publish_overwrites_but_keeps_added(pool: PgPool) {
    init_log();
    let uploader = Uuid::new_v4();
    seed_user(&pool, uploader).await;
    let mut sub = SubmissionRow {
        id: Uuid::new_v4(),
        pack_name: "aging-pack".into(),
        version: "0.1.0".into(),
        uploader,
        archive_path: None,
        report: json!({}),
        tags: Some(vec!["it".into()]),
        author: Some("a".into()),
        license: Some("MIT".into()),
        homepage: None,
        kind: "pack".into(),
        suite_meta: None,
    };
    let manifest = json!({ "description": { "en": "v1" }, "consumes": [], "languages": [] });
    upsert_published_pack(&pool, &sub, &manifest, "sha256:v1", false, "tarballs/a-0.1.0.tgz", "sha256:t1", "org-a")
        .await
        .expect("v1 publish");

    let (added, ):(chrono::DateTime<chrono::Utc>, ) =
        sqlx::query_as("select added from packs where name = 'aging-pack'").fetch_one(&pool).await.unwrap();

    sub.version = "0.2.0".into();
    let manifest2 = json!({ "description": { "en": "v2" }, "consumes": [], "languages": [] });
    upsert_published_pack(&pool, &sub, &manifest2, "sha256:v2", true, "tarballs/a-0.2.0.tgz", "sha256:t2", "org-a")
        .await
        .expect("v2 publish overwrites");

    let (version, description, fn_rules, added2, updated): (
        String,
        Value,
        bool,
        chrono::DateTime<chrono::Utc>,
        chrono::DateTime<chrono::Utc>,
    ) = sqlx::query_as(
        "select version, description, has_function_rules, added, updated \
         from packs where name = 'aging-pack'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(version, "0.2.0");
    assert_eq!(description["en"], "v2");
    assert!(fn_rules);
    assert_eq!(added, added2, "added is preserved across updates");
    assert!(updated >= added);

    let (history, old_paths): (i64, i64) = sqlx::query_as(
        "select count(*), count(*) filter (where version = '0.1.0' and tarball_path = 'tarballs/a-0.1.0.tgz') \
         from pack_versions where name = 'aging-pack'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(history, 2, "each publish appends a history row");
    assert_eq!(old_paths, 1, "the old version's tarball path stays intact");
}

#[sqlx::test(migrations = "../supabase/migrations")]
async fn republishing_keeps_a_disabled_pack_disabled(pool: PgPool) {
    init_log();
    let uploader = Uuid::new_v4();
    seed_user(&pool, uploader).await;
    let mut sub = SubmissionRow {
        id: Uuid::new_v4(),
        pack_name: "benched-pack".into(),
        version: "0.1.0".into(),
        uploader,
        archive_path: None,
        report: json!({}),
        tags: Some(vec!["it".into()]),
        author: Some("a".into()),
        license: Some("MIT".into()),
        homepage: None,
        kind: "pack".into(),
        suite_meta: None,
    };
    let manifest = json!({ "description": { "en": "v1" }, "consumes": [], "languages": [] });
    upsert_published_pack(&pool, &sub, &manifest, "sha256:v1", false, "tarballs/b-0.1.0.tgz", "sha256:t1", "org-a")
        .await
        .expect("v1 publish");
    sqlx::query("update packs set status = 'disabled' where name = 'benched-pack'")
        .execute(&pool)
        .await
        .unwrap();

    sub.version = "0.2.0".into();
    let manifest2 = json!({ "description": { "en": "v2" }, "consumes": [], "languages": [] });
    upsert_published_pack(&pool, &sub, &manifest2, "sha256:v2", true, "tarballs/b-0.2.0.tgz", "sha256:t2", "org-a")
        .await
        .expect("v2 publish lands even while disabled");

    let (status, versions): (String, i64) = sqlx::query_as(
        "select p.status, (select count(*) from pack_versions v where v.name = p.name) \
         from packs p where p.name = 'benched-pack'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(status, "disabled", "publishing must not silently re-enable");
    assert_eq!(versions, 2, "history grows even while disabled");
}

#[sqlx::test(migrations = "../supabase/migrations")]
async fn review_transition_stamps_reviewer_and_time(pool: PgPool) {
    init_log();
    let uploader = Uuid::new_v4();
    let reviewer = Uuid::new_v4();
    seed_user(&pool, uploader).await;
    seed_user(&pool, reviewer).await;
    let id = Uuid::new_v4();
    seed_submission(&pool, id, "stamped-pack", "0.1.0", uploader, "pending").await;

    mark_reviewed(&pool, id, "approved", Some("fine"), reviewer)
        .await
        .expect("approve transition");

    let (status, note, reviewed_by, reviewed_at): (
        String,
        Option<String>,
        Option<Uuid>,
        Option<chrono::DateTime<chrono::Utc>>,
    ) = sqlx::query_as(
        "select status, review_note, reviewed_by, reviewed_at from submissions where id = $1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(status, "approved");
    assert_eq!(note.as_deref(), Some("fine"));
    assert_eq!(reviewed_by, Some(reviewer));
    assert!(reviewed_at.is_some(), "reviewed_at is stamped");
}

// ---- read-side handlers, driven directly (no HTTP) --------------------------
// The handlers take State/Arc<AppState> extractors, so tests can call them
// like plain async functions with a hand-built state over the scratch DB.
// Auth-gated writes (submit/review) go through real HTTP in scripts/e2e.sh.

use std::sync::Arc;

use axum::extract::{Path, Query, State};

fn test_state(pool: PgPool) -> Arc<crate::state::AppState> {
    test_state_with(&pool, "http://supabase.invalid")
}

fn test_state_with(pool: &PgPool, supabase_api_url: &str) -> Arc<crate::state::AppState> {
    Arc::new(crate::state::AppState {
        cfg: crate::config::Config {
            listen: "127.0.0.1:0".parse().unwrap(),
            supabase_api_url: supabase_api_url.into(),
            supabase_secret_key: "test".into(),
            supabase_publishable_key: "test".into(),
            supabase_public_url: "http://supabase.invalid".into(),
            database_url: String::new(),
            verifier_url: "http://127.0.0.1:1".into(),
            web_dir: String::new(),
            public_origin: "http://127.0.0.1:8398".into(),
            source_url: "https://example.invalid/repo".into(),
        },
        http: reqwest::Client::new(),
        db: pool.clone(),
        jwks: tokio::sync::Mutex::new(None),
    })
}

async fn seed_full_pack(pool: &PgPool, name: &str) -> Uuid {
    let uploader = Uuid::new_v4();
    seed_user(pool, uploader).await;
    let sub = SubmissionRow {
        id: Uuid::new_v4(),
        pack_name: name.into(),
        version: "0.1.0".into(),
        uploader,
        archive_path: None,
        report: json!({
            "checkOutput": "task-card@0.1.0 ... GREEN",
            "checkedAt": "2026-11-06T00:00:00Z",
            "manifest": {},
        }),
        tags: Some(vec!["it".into()]),
        author: Some("sharework-ai".into()),
        license: Some("MIT".into()),
        homepage: None,
        kind: "pack".into(),
        suite_meta: None,
    };
    let manifest = json!({
        "description": { "en": "eng desc", "zh": "中文描述" },
        "consumes": ["cosmic-func"],
        "languages": ["zh-CN"],
        "requiresTopic": true,
        "artifactPrefix": "CARD",
    });
    upsert_published_pack(pool, &sub, &manifest, "sha256:h", false, &format!("tarballs/{name}-0.1.0.tgz"), "sha256:t", "sharework-ai")
        .await
        .expect("seed publish");
    // The detail page's health sheet comes from the approved submission.
    sqlx::query(
        "insert into submissions (id, pack_name, version, uploader, status, report) \
         values ($1, $2, '0.1.0', $3, 'approved', $4::jsonb)",
    )
    .bind(Uuid::new_v4())
    .bind(name)
    .bind(uploader)
    .bind(
        json!({
            "checkOutput": "task-card@0.1.0 ... GREEN",
            "checkedAt": "2026-11-06T00:00:00Z",
        })
        .to_string(),
    )
    .execute(pool)
    .await
    .expect("seed approved submission");
    uploader
}

#[sqlx::test(migrations = "../supabase/migrations")]
async fn pack_list_and_detail_render_the_catalog(pool: PgPool) {
    init_log();
    let state = test_state(pool);
    seed_full_pack(&state.db, "shown-pack").await;

    let list = super::packs::list(
        State(state.clone()),
        axum::extract::Query(super::packs::ListQuery { q: None }),
    )
    .await
    .unwrap()
    .0;
    let packs = list["packs"].as_array().unwrap();
    assert_eq!(packs.len(), 1);
    assert_eq!(packs[0]["name"], "shown-pack");
    assert_eq!(packs[0]["tarball"], "/tarballs/shown-pack-0.1.0.tgz");

    let detail = super::packs::detail(
        State(state.clone()),
        Path("shown-pack".into()),
    )
    .await
    .unwrap()
    .0;
    assert_eq!(detail["pack"]["name"], "shown-pack");
    assert_eq!(detail["health"], "task-card@0.1.0 ... GREEN");
    assert_eq!(detail["verifiedAt"], "2026-11-06T00:00:00Z");
}

#[sqlx::test(migrations = "../supabase/migrations")]
async fn pack_detail_404s_on_unknown_names(pool: PgPool) {
    init_log();
    let state = test_state(pool);
    let error = super::packs::detail(State(state), Path("ghost".into()))
        .await
        .expect_err("unknown pack must 404");
    assert_eq!(error.status, axum::http::StatusCode::NOT_FOUND);
}

#[sqlx::test(migrations = "../supabase/migrations")]
async fn index_is_format_two_with_org_and_version_history(pool: PgPool) {
    init_log();
    let state = test_state(pool);
    seed_full_pack(&state.db, "idx-pack").await;

    let index = super::packs::index(State(state)).await.unwrap().0;
    assert_eq!(index["format"], 2, "install.mjs keys off the format number");
    assert_eq!(index["origin"], "http://127.0.0.1:8398");
    let pack = &index["packs"][0];
    assert_eq!(pack["name"], "idx-pack");
    assert_eq!(pack["tarball"], "/tarballs/idx-pack-0.1.0.tgz");
    assert_eq!(pack["contentHash"], "sha256:h");
    assert_eq!(pack["tarballSha256"], "sha256:t");
    assert_eq!(pack["org"], "sharework-ai");
    assert_eq!(pack["page"], "/p/idx-pack");
    let versions = pack["versions"].as_array().expect("versions array");
    assert_eq!(versions.len(), 1);
    assert_eq!(versions[0]["version"], "0.1.0");
    assert_eq!(versions[0]["tarball"], "/tarballs/idx-pack-0.1.0.tgz");
    assert_eq!(versions[0]["tarballSha256"], "sha256:t");
    assert_eq!(versions[0]["contentHash"], "sha256:h");
}

#[sqlx::test(migrations = "../supabase/migrations")]
async fn downloads_count_once_per_served_tarball_and_project_everywhere(pool: PgPool) {
    init_log();
    let state = test_state(pool);
    seed_full_pack(&state.db, "dl-count-pack").await;

    // Two served downloads bump BOTH counters: the pack total and the
    // per-version history row. Unknown pairs update nothing (no error).
    super::packs::record_download(&state.db, "dl-count-pack", "0.1.0").await;
    super::packs::record_download(&state.db, "dl-count-pack", "0.1.0").await;
    super::packs::record_download(&state.db, "dl-count-pack", "9.9.9").await;
    let (pack_total, version_total): (i64, i64) = sqlx::query_as(
        "select p.downloads, v.downloads from packs p \
         join pack_versions v on v.name = p.name and v.version = p.version \
         where p.name = 'dl-count-pack'",
    )
    .fetch_one(&state.db)
    .await
    .unwrap();
    assert_eq!(pack_total, 2, "pack total counts served downloads only");
    assert_eq!(version_total, 2, "version history counts served downloads only");

    // List, detail and the machine index all project the counter.
    let list = super::packs::list(
        State(state.clone()),
        axum::extract::Query(super::packs::ListQuery { q: None }),
    )
    .await
    .unwrap()
    .0;
    assert_eq!(list["packs"][0]["downloads"], 2);

    let detail = super::packs::detail(State(state.clone()), Path("dl-count-pack".into()))
        .await
        .unwrap()
        .0;
    assert_eq!(detail["pack"]["downloads"], 2);
    assert_eq!(detail["versions"][0]["downloads"], 2);

    let index = super::packs::index(State(state.clone())).await.unwrap().0;
    assert_eq!(index["packs"][0]["downloads"], 2);
    assert_eq!(index["packs"][0]["versions"][0]["downloads"], 2);
}

#[sqlx::test(migrations = "../supabase/migrations")]
async fn suite_cards_sum_member_downloads(pool: PgPool) {
    init_log();
    let author = Uuid::new_v4();
    seed_user(&pool, author).await;
    // The counter's version row gates the pack total, so seed the version
    // history rows too (seed_pack only lands the catalog projection).
    for (name, hash) in [("member-a", "sha256:a"), ("member-b", "sha256:b")] {
        seed_pack(&pool, name, "0.1.0", author, hash).await;
        seed_version_row(&pool, name, hash).await;
    }
    seed_suite(&pool, "dl-suite", &["member-a", "member-b", "ghost-member"], true, author).await;
    super::packs::record_download(&pool, "member-a", "0.1.0").await;
    super::packs::record_download(&pool, "member-a", "0.1.0").await;
    super::packs::record_download(&pool, "member-b", "0.1.0").await;

    // The suite card carries the sum over its members; members missing from
    // the catalog contribute 0. Member cards carry their own counter.
    let suites = enabled_suites(&pool).await.unwrap();
    assert_eq!(suites.len(), 1);
    assert_eq!(suites[0]["downloads"], 3, "suite downloads sum the members");

    let state = test_state(pool);
    let detail = super::suites::suite_detail(State(state), Path("dl-suite".into()))
        .await
        .unwrap()
        .0;
    assert_eq!(detail["suite"]["downloads"], 3);
    let members = detail["members"].as_array().unwrap();
    assert_eq!(members[0]["name"], "member-a");
    assert_eq!(members[0]["downloads"], 2);
    assert_eq!(members[1]["downloads"], 1);
    assert_eq!(members[2]["name"], "ghost-member");
    assert!(members[2]["downloads"].is_null(), "missing members carry no counter");
}

#[sqlx::test(migrations = "../supabase/migrations")]
async fn catalog_lists_hot_items_first(pool: PgPool) {
    init_log();
    let state = test_state(pool);
    for name in ["hot-b", "hot-a", "cold-c"] {
        seed_full_pack(&state.db, name).await;
    }
    super::packs::record_download(&state.db, "hot-b", "0.1.0").await;
    super::packs::record_download(&state.db, "hot-a", "0.1.0").await;
    super::packs::record_download(&state.db, "hot-a", "0.1.0").await;

    // Packs: downloads desc, name asc on ties (hot-a and hot-b both sit at 2).
    let list = super::packs::list(
        State(state.clone()),
        axum::extract::Query(super::packs::ListQuery { q: None }),
    )
    .await
    .unwrap()
    .0;
    let names: Vec<&str> = list["packs"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["name"].as_str())
        .collect();
    assert_eq!(names, vec!["hot-a", "hot-b", "cold-c"]);

    // Suites follow the same rule on their summed member counters.
    let author = Uuid::new_v4();
    seed_user(&state.db, author).await;
    seed_pack(&state.db, "m-one", "0.1.0", author, "h1").await;
    seed_pack(&state.db, "m-two", "0.1.0", author, "h2").await;
    seed_version_row(&state.db, "m-one", "h1").await;
    seed_version_row(&state.db, "m-two", "h2").await;
    seed_suite(&state.db, "big-suite", &["m-two"], true, author).await;
    seed_suite(&state.db, "small-suite", &["m-one"], true, author).await;
    super::packs::record_download(&state.db, "m-one", "0.1.0").await;
    super::packs::record_download(&state.db, "m-two", "0.1.0").await;
    super::packs::record_download(&state.db, "m-two", "0.1.0").await;

    let suites = enabled_suites(&state.db).await.unwrap();
    let suite_names: Vec<&str> = suites.iter().filter_map(|s| s["name"].as_str()).collect();
    assert_eq!(suite_names, vec!["big-suite", "small-suite"], "suites rank by member downloads");
}

#[sqlx::test(migrations = "../supabase/migrations")]
async fn tarball_route_maps_disabled_to_410_and_unknown_to_404(pool: PgPool) {
    init_log();
    let state = test_state(pool);
    seed_full_pack(&state.db, "dl-pack").await;
    sqlx::query("update packs set status = 'disabled' where name = 'dl-pack'")
        .execute(&state.db)
        .await
        .unwrap();

    // Disabled packs answer 410 before any Storage traffic (this test's
        // Supabase URL is a dead end on purpose — reaching it would 500).
    let gone = super::packs::tarball(
        State(state.clone()),
        Path("dl-pack-0.1.0.tgz".into()),
        Query(super::packs::TarballQuery { preview: None }),
    )
    .await
    .expect_err("disabled pack must not serve bytes");
    assert_eq!(gone.status, axum::http::StatusCode::GONE);

    let miss = super::packs::tarball(
        State(state),
        Path("ghost-9.9.9.tgz".into()),
        Query(super::packs::TarballQuery { preview: None }),
    )
    .await
    .expect_err("unknown tarball must 404");
    assert_eq!(miss.status, axum::http::StatusCode::NOT_FOUND);
}

#[sqlx::test(migrations = "../supabase/migrations")]
async fn disabled_packs_vanish_from_the_public_surface(pool: PgPool) {
    init_log();
    let state = test_state(pool);
    seed_full_pack(&state.db, "quiet-pack").await;
    sqlx::query("update packs set status = 'disabled' where name = 'quiet-pack'")
        .execute(&state.db)
        .await
        .unwrap();

    let list = super::packs::list(
        State(state.clone()),
        axum::extract::Query(super::packs::ListQuery { q: None }),
    )
    .await
    .unwrap()
    .0;
    assert!(list["packs"].as_array().unwrap().is_empty(), "list hides disabled packs");

    let index = super::packs::index(State(state.clone())).await.unwrap().0;
    assert!(index["packs"].as_array().unwrap().is_empty(), "index hides disabled packs");

    let error = super::packs::detail(State(state), Path("quiet-pack".into()))
        .await
        .expect_err("detail hides disabled packs");
    assert_eq!(error.status, axum::http::StatusCode::NOT_FOUND);
}

#[sqlx::test(migrations = "../supabase/migrations")]
async fn detail_lists_versions_newest_first(pool: PgPool) {
    init_log();
    let state = test_state(pool);
    let uploader = seed_full_pack(&state.db, "hist-pack").await;
    let sub = SubmissionRow {
        id: Uuid::new_v4(),
        pack_name: "hist-pack".into(),
        version: "0.2.0".into(),
        uploader,
        archive_path: None,
        report: json!({ "manifest": {} }),
        tags: Some(vec!["it".into()]),
        author: Some("a".into()),
        license: Some("MIT".into()),
        homepage: None,
        kind: "pack".into(),
        suite_meta: None,
    };
    let manifest = json!({ "description": { "en": "v2" }, "consumes": [], "languages": [] });
    upsert_published_pack(&state.db, &sub, &manifest, "sha256:h2", false, "tarballs/hist-pack-0.2.0.tgz", "sha256:t2", "sharework-ai")
        .await
        .expect("v2 publish");

    let detail = super::packs::detail(State(state), Path("hist-pack".into()))
        .await
        .unwrap()
        .0;
    let versions = detail["versions"].as_array().unwrap();
    assert_eq!(versions.len(), 2);
    assert_eq!(versions[0]["version"], "0.2.0", "newest publish first");
    assert_eq!(versions[1]["version"], "0.1.0");
    assert_eq!(versions[1]["tarball"], "/tarballs/hist-pack-0.1.0.tgz");
    assert_eq!(detail["pack"]["version"], "0.2.0", "top level stays latest");
}

// ---- org --------------------------------------------------------------------

#[sqlx::test(migrations = "../supabase/migrations")]
async fn org_change_relabels_only_the_owners_packs(pool: PgPool) {
    init_log();
    let owner = Uuid::new_v4();
    let other = Uuid::new_v4();
    for id in [owner, other] {
        seed_user(&pool, id).await;
    }
    seed_profile(&pool, owner, Some("old-org")).await;
    seed_profile(&pool, other, Some("other-org")).await;
    seed_pack(&pool, "mine-1", "0.1.0", owner, "sha256:a").await;
    seed_pack(&pool, "mine-2", "0.1.0", owner, "sha256:b").await;
    seed_pack(&pool, "theirs", "0.1.0", other, "sha256:c").await;
    // seed_pack leaves org null; give the other author's pack its real org so
    // the "untouched" assertion below means something.
    sqlx::query("update packs set org = 'other-org' where name = 'theirs'")
        .execute(&pool)
        .await
        .unwrap();

    let affected = super::account::apply_org_change(&pool, owner, "new-org")
        .await
        .expect("org change succeeds");
    assert_eq!(affected, 2, "only the owner's packs were relabeled");

    let mine: (Option<String>, Option<String>) = sqlx::query_as(
        "select (select org from packs where name = 'mine-1'), \
                (select org from packs where name = 'theirs')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(mine.0.as_deref(), Some("new-org"));
    assert_eq!(mine.1.as_deref(), Some("other-org"), "another author's packs untouched");

    let profile: (Option<String>,) =
        sqlx::query_as("select org from profiles where id = $1").bind(owner).fetch_one(&pool).await.unwrap();
    assert_eq!(profile.0.as_deref(), Some("new-org"));
}

#[sqlx::test(migrations = "../supabase/migrations")]
async fn org_slugs_are_unique_reserved_and_shape_checked(pool: PgPool) {
    init_log();
    let a = Uuid::new_v4();
    let b = Uuid::new_v4();
    seed_user(&pool, a).await;
    seed_user(&pool, b).await;
    seed_profile(&pool, a, Some("taken-org")).await;

    let taken = super::account::apply_org_change(&pool, b, "taken-org")
        .await
        .expect_err("claiming another account's org must 409");
    assert_eq!(taken.status, axum::http::StatusCode::CONFLICT);

    for bad in ["-leading", "Upper", "with space", "admin", "docwright", "", "way-too-long-this-slug-keeps-going-beyond-the-thirty-nine-char-mark"] {
        let err = super::account::apply_org_change(&pool, b, bad)
            .await
            .expect_err(format!("invalid org {bad:?} must 400").as_str());
        assert_eq!(err.status, axum::http::StatusCode::BAD_REQUEST, "{bad:?}");
    }

    super::account::apply_org_change(&pool, b, "b-org").await.expect("valid org passes");
    // Same account re-setting its own org is a no-op, not a conflict.
    super::account::apply_org_change(&pool, b, "b-org").await.expect("re-set is idempotent");
}

#[sqlx::test(migrations = "../supabase/migrations")]
async fn tarball_route_rejects_malformed_names(pool: PgPool) {
    init_log();
    let state = test_state(pool);
    let error = super::packs::tarball(
        State(state),
        Path("../evil.tgz".into()),
        Query(super::packs::TarballQuery { preview: None }),
    )
    .await
    .expect_err("traversal names must be rejected before the DB lookup");
    assert_eq!(error.status, axum::http::StatusCode::BAD_REQUEST);
}

#[sqlx::test(migrations = "../supabase/migrations")]
async fn auth_gated_routes_reject_missing_and_bogus_tokens(pool: PgPool) {
    init_log();
    // supabase_api_url points at a dead port: both verification paths
    // (JWKS fetch, GoTrue /user fallback) must fail -> 401, never a 5xx.
    let app = crate::build_router(test_state_with(&pool, "http://127.0.0.1:9"), "");

    for path in [
        "/api/submissions/00000000-0000-0000-0000-000000000000",
        "/api/admin/queue",
    ] {
        let response = tower::ServiceExt::oneshot(
            app.clone(),
            axum::http::Request::builder()
                .uri(path)
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(
            response.status(),
            axum::http::StatusCode::UNAUTHORIZED,
            "{path} without a token must 401"
        );
    }

    let response = tower::ServiceExt::oneshot(
        app,
        axum::http::Request::builder()
            .uri("/api/admin/queue")
            .header("authorization", "Bearer not-a-real-jwt")
            .body(axum::body::Body::empty())
            .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::UNAUTHORIZED);
}

// ---------------------------------------------------------------------------
// Suites: form validation, market rules, catalog writes, read-surface filters.

#[sqlx::test(migrations = "../supabase/migrations")]
async fn suite_form_rejects_bad_shapes(_pool: PgPool) {
    init_log();
    let bad = |body: Value| SuiteMeta::parse(&body).expect_err("must fail");
    assert!(bad(json!({ "version": "1.0.0", "description": {"en": "x"}, "tags": ["it"], "members": ["a"] }))
        .message
        .contains("name"));
    assert!(bad(json!({ "name": "Bad_Name", "version": "1.0.0", "description": {"en": "x"}, "tags": ["it"], "members": ["a"] }))
        .message
        .contains("kebab-case"));
    assert!(bad(json!({ "name": "ok-suite", "version": "1.0.0", "description": {"zh": "只有中文"}, "tags": ["it"], "members": ["a"] }))
        .message
        .contains("description.en"));
    assert!(bad(json!({ "name": "ok-suite", "version": "1.0.0", "description": {"en": "x"}, "tags": ["nope"], "members": ["a"] }))
        .message
        .contains("tags"));
    assert!(bad(json!({ "name": "ok-suite", "version": "1.0.0", "description": {"en": "x"}, "tags": ["it"], "members": [] }))
        .message
        .contains("at least one member"));
    assert!(bad(json!({ "name": "ok-suite", "version": "1.0.0", "description": {"en": "x"}, "tags": ["it"], "members": ["a", "a"] }))
        .message
        .contains("duplicate member"));
}

#[sqlx::test(migrations = "../supabase/migrations")]
async fn suite_members_must_exist_and_versions_must_increase(pool: PgPool) {
    init_log();
    let author_id = Uuid::new_v4();
    seed_user(&pool, author_id).await;
    let author = user(author_id);
    seed_pack(&pool, "real-pack", "0.1.0", author_id, "sha256:a").await;

    let error = check_suite_rules(&pool, &suite_meta("s", "1.0.0", &["real-pack", "ghost"]), None)
        .await
        .expect_err("a member outside the packs table must fail");
    assert!(err_text(error).contains("ghost"));

    check_suite_rules(&pool, &suite_meta("s", "1.0.0", &["real-pack"]), None)
        .await
        .expect("existing members pass");

    sqlx::query("insert into suites (name, version, description, tags, author, author_id, members) \
         values ('s', '1.0.0', '{}'::jsonb, ARRAY['it']::text[], 'a', $1, '[]'::jsonb)")
        .bind(author.id)
        .execute(&pool)
        .await
        .unwrap();
    let error = check_suite_rules(&pool, &suite_meta("s", "1.0.0", &["real-pack"]), Some("1.0.0"))
        .await
        .expect_err("edits must bump the version");
    assert!(err_text(error).contains("strictly increase"));
    check_suite_rules(&pool, &suite_meta("s", "1.1.0", &["real-pack"]), Some("1.0.0"))
        .await
        .expect("a higher version passes");
}

async fn suite_submission_row(pool: &PgPool, name: &str, version: &str, uploader: Uuid, meta: Value) -> SubmissionRow {
    let id = Uuid::new_v4();
    sqlx::query(
        "insert into submissions (id, pack_name, version, uploader, kind, report, suite_meta) \
         values ($1, $2, $3, $4, 'suite', '{}'::jsonb, $5)",
    )
    .bind(id)
    .bind(name)
    .bind(version)
    .bind(uploader)
    .bind(meta)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query_as::<_, SubmissionRow>(
        "select id, pack_name, version, uploader, archive_path, report, tags, author, license, \
         homepage, kind, suite_meta from submissions where id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[sqlx::test(migrations = "../supabase/migrations")]
async fn approving_a_suite_submission_upserts_the_catalog(pool: PgPool) {
    init_log();
    let author = Uuid::new_v4();
    seed_user(&pool, author).await;
    seed_pack(&pool, "member-a", "0.1.0", author, "sha256:a").await;

    let meta = json!({
        "name": "cosmic",
        "version": "1.0.0",
        "description": { "en": "cosmic suite", "zh": "宇宙套件" },
        "tags": ["business"],
        "members": ["member-a", "member-b"],
    });
    let sub = suite_submission_row(&pool, "cosmic", "1.0.0", author, meta.clone()).await;
    publish_suite(&pool, &sub).await.expect("approve writes the suite row");

    let (version, members): (String, Value) =
        sqlx::query_as("select version, members from suites where name = 'cosmic'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(version, "1.0.0");
    assert_eq!(members, json!(["member-a", "member-b"]));

    // A resubmission with an updated form overwrites in place (members change).
    let mut meta2 = meta.clone();
    meta2["version"] = json!("1.1.0");
    meta2["members"] = json!(["member-a"]);
    let sub2 = suite_submission_row(&pool, "cosmic", "1.1.0", author, meta2).await;
    publish_suite(&pool, &sub2).await.expect("update overwrites");

    let (members,): (Value,) = sqlx::query_as("select members from suites where name = 'cosmic'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(members, json!(["member-a"]));

    // A deletion submission removes the row entirely.
    let sub3 = suite_submission_row(&pool, "cosmic", "1.1.0-del", author, json!({ "name": "cosmic", "action": "delete" })).await;
    publish_suite(&pool, &sub3).await.expect("delete submission removes");
    let (count,): (i64,) = sqlx::query_as("select count(*) from suites where name = 'cosmic'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

#[sqlx::test(migrations = "../supabase/migrations")]
async fn disabled_suites_vanish_from_the_read_helpers(pool: PgPool) {
    init_log();
    let author = Uuid::new_v4();
    seed_user(&pool, author).await;
    seed_pack(&pool, "member-a", "0.1.0", author, "sha256:a").await;
    seed_pack(&pool, "member-b", "0.2.0", author, "sha256:b").await;
    seed_suite(&pool, "live-suite", &["member-a"], true, author).await;
    seed_suite(&pool, "off-suite", &["member-b"], false, author).await;

    let suites = enabled_suites(&pool).await.unwrap();
    let names: Vec<&str> = suites.iter().filter_map(|s| s["name"].as_str()).collect();
    assert_eq!(names, vec!["live-suite"], "disabled suites are absent");

    let map = membership_map(&pool).await.unwrap();
    assert_eq!(map.get("member-a").unwrap(), &vec!["live-suite".to_string()]);
    assert!(!map.contains_key("member-b"), "disabled suites contribute no membership");
}

/// The suite flag lives on the pack (packs.suite): publishing a suite stamps
/// every member and clears packs that pointed at this suite but are no longer
/// members. Manifest metadata (title/assets/suite) reaches the catalog row
/// through the normal publish path.
#[sqlx::test(migrations = "../supabase/migrations")]
async fn suite_publish_stamps_and_clears_the_pack_flag(pool: PgPool) {
    init_log();
    let author = Uuid::new_v4();
    seed_user(&pool, author).await;
    seed_profile(&pool, author, Some("test-org")).await;
    seed_pack(&pool, "member-a", "0.1.0", author, "sha256:a").await;
    seed_pack(&pool, "member-b", "0.1.0", author, "sha256:b").await;
    seed_pack(&pool, "pushed-out", "0.1.0", author, "sha256:c").await;

    // v1 of the suite includes pushed-out, so the flag lands on all three.
    let v1 = json!({
        "name": "cosmic",
        "version": "1.0.0",
        "description": { "en": "suite", "zh": "套件" },
        "title": { "en": "COSMIC suite", "zh": "COSMIC 套件" },
        "tags": ["business"],
        "members": ["member-a", "member-b", "pushed-out"],
    });
    let sub1 = suite_submission_row(&pool, "cosmic", "1.0.0", author, v1).await;
    publish_suite(&pool, &sub1).await.expect("publish v1");
    let flagged: Vec<(String, Option<String>)> =
        sqlx::query_as("select name, suite from packs order by name").fetch_all(&pool).await.unwrap();
    assert_eq!(
        flagged,
        vec![
            ("member-a".to_string(), Some("test-org/cosmic".to_string())),
            ("member-b".to_string(), Some("test-org/cosmic".to_string())),
            ("pushed-out".to_string(), Some("test-org/cosmic".to_string())),
        ]
    );
    let (title,): (Value,) = sqlx::query_as("select title from suites where name = 'cosmic'")
        .fetch_one(&pool).await.unwrap();
    assert_eq!(title["en"], "COSMIC suite");

    // v2 drops pushed-out: its flag is cleared, the remaining two stay.
    let v2 = json!({
        "name": "cosmic",
        "version": "2.0.0",
        "description": { "en": "suite", "zh": "套件" },
        "tags": ["business"],
        "members": ["member-a", "member-b"],
    });
    let sub2 = suite_submission_row(&pool, "cosmic", "2.0.0", author, v2).await;
    publish_suite(&pool, &sub2).await.expect("publish v2");
    let flagged: Vec<(String, Option<String>)> =
        sqlx::query_as("select name, suite from packs order by name").fetch_all(&pool).await.unwrap();
    assert_eq!(
        flagged,
        vec![
            ("member-a".to_string(), Some("test-org/cosmic".to_string())),
            ("member-b".to_string(), Some("test-org/cosmic".to_string())),
            ("pushed-out".to_string(), None),
        ]
    );
}

/// Manifest metadata carried by a pack (title / assets / declared suite)
/// lands on the catalog row at publish time.
#[sqlx::test(migrations = "../supabase/migrations")]
async fn publish_stores_manifest_title_assets_and_suite(pool: PgPool) {
    init_log();
    let author = Uuid::new_v4();
    seed_user(&pool, author).await;
    let sub = SubmissionRow {
        id: Uuid::new_v4(),
        pack_name: "meta-pack".into(),
        version: "0.1.0".into(),
        uploader: author,
        archive_path: Some("archive.tgz".into()),
        report: json!({}),
        tags: Some(vec!["it".into()]),
        author: Some("org".into()),
        license: Some("MIT".into()),
        homepage: None,
        kind: "pack".into(),
        suite_meta: None,
    };
    let manifest = json!({
        "name": "meta-pack",
        "version": "0.1.0",
        "description": { "en": "d", "zh": "d" },
        "title": { "en": "Meta pack", "zh": "元数据包" },
        "suite": "cosmic",
        "assets": { "icon": "assets/icon.svg", "images": ["assets/a.png"] },
        "consumes": [], "languages": ["zh-CN"],
    });
    upsert_published_pack(&pool, &sub, &manifest, "sha256:h", false, "tarballs/p.tgz", "sha256:t", "org")
        .await
        .expect("publish");
    let (title, suite, assets): (Option<Value>, Option<String>, Option<Value>) =
        sqlx::query_as("select title, suite, assets from packs where name = 'meta-pack'")
            .fetch_one(&pool).await.unwrap();
    assert_eq!(title.as_ref().unwrap()["zh"], "元数据包");
    assert_eq!(suite.as_deref(), Some("org/cosmic"));
    assert_eq!(assets.as_ref().unwrap()["icon"], "assets/icon.svg");
}
