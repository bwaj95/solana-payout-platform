use std::error::Error;

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode},
};
use bigdecimal::BigDecimal;
use ed25519_dalek::{Signer, SigningKey};
use payout_backend::{AppState, build_router};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

type TestResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

const ORGANIZATIONS_PATH: &str = "/api/v1/organizations";

const PROGRAM_ID: &str = "5SWH7YmBC7Tiri1MQLDbnWc1yTn3QqYBC1g9H3mZgbhv";

/*
 * Use the real application router with the isolated database supplied by SQLx.
 *
 * These tests do not need a running API process or reconciliation worker.
 * The RPC URL deliberately points to an unused local port: these read/auth
 * paths should never need to contact Solana.
 */
fn test_app(pool: PgPool) -> Router {
    let state = AppState::new(
        pool,
        "devnet".to_owned(),
        "http://127.0.0.1:1".to_owned(),
        PROGRAM_ID.to_owned(),
    );

    build_router(state)
}

/*
 * Construct an HTTP request, pass it directly through Axum, and decode
 * the JSON response.
 *
 * This exercises routing, extractors, handlers and response serialization,
 * rather than calling a database helper directly.
 */
async fn send_json(
    app: &Router,
    method: Method,
    path: &str,
    access_token: Option<&str>,
    body: Option<Value>,
    expected_status: StatusCode,
) -> TestResult<Value> {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("accept", "application/json");

    if let Some(access_token) = access_token {
        request = request.header("authorization", format!("Bearer {access_token}"));
    }

    let request_body = match body {
        Some(body) => {
            request = request.header("content-type", "application/json");

            Body::from(serde_json::to_vec(&body)?)
        }

        None => Body::empty(),
    };

    let response = app.clone().oneshot(request.body(request_body)?).await?;

    let status = response.status();
    let response_bytes = to_bytes(response.into_body(), 1024 * 1024).await?;

    assert_eq!(status, expected_status, "unexpected HTTP status for {path}");

    Ok(serde_json::from_slice(&response_bytes)?)
}

/*
 * Create a temporary wallet and authenticate through the real challenge flow.
 *
 * The key and access token remain in test memory. No local wallet file,
 * real SOL, or Solana RPC is involved.
 */
async fn authenticate_wallet(app: &Router) -> TestResult<String> {
    let secret_key = rand::random::<[u8; 32]>();
    let signing_key = SigningKey::from_bytes(&secret_key);

    let wallet_address = bs58::encode(signing_key.verifying_key().to_bytes()).into_string();

    let challenge = send_json(
        app,
        Method::POST,
        "/api/v1/auth/challenge",
        None,
        Some(json!({
            "walletAddress": wallet_address,
        })),
        StatusCode::CREATED,
    )
    .await?;

    let message = challenge["message"]
        .as_str()
        .expect("challenge must contain its message");

    let signature = signing_key.sign(message.as_bytes());

    let session = send_json(
        app,
        Method::POST,
        "/api/v1/auth/verify",
        None,
        Some(json!({
            "challengeId": challenge["challengeId"],
            "walletAddress": wallet_address,
            "signature": bs58::encode(signature.to_bytes()).into_string(),
        })),
        StatusCode::OK,
    )
    .await?;

    assert_eq!(
        session["walletAddress"].as_str(),
        Some(wallet_address.as_str())
    );

    Ok(session["accessToken"]
        .as_str()
        .expect("successful authentication must return an access token")
        .to_owned())
}

async fn create_organization(app: &Router, access_token: &str, name: &str) -> TestResult<String> {
    let response = send_json(
        app,
        Method::POST,
        ORGANIZATIONS_PATH,
        Some(access_token),
        Some(json!({
            "name": name,
            "ownerDisplayName": "Test Owner",
        })),
        StatusCode::CREATED,
    )
    .await?;

    assert_eq!(response["organization"]["status"], "draft");
    assert_eq!(response["ownerMember"]["lifecycleStatus"], "draft");

    Ok(response["organization"]["organizationId"]
        .as_str()
        .expect("organization ID must be a string")
        .to_owned())
}

fn organization_ids(response: &Value) -> Vec<String> {
    response["organizations"]
        .as_array()
        .expect("list response must contain an organizations array")
        .iter()
        .map(|organization| {
            organization["organizationId"]
                .as_str()
                .expect("organization ID must be a string")
                .to_owned()
        })
        .collect()
}

#[sqlx::test(migrations = "../migrations")]
async fn organization_reads_require_authentication(pool: PgPool) -> TestResult<()> {
    let app = test_app(pool);

    for path in [ORGANIZATIONS_PATH, "/api/v1/organizations/1"] {
        let response = send_json(
            &app,
            Method::GET,
            path,
            None,
            None,
            StatusCode::UNAUTHORIZED,
        )
        .await?;

        assert_eq!(response["error"]["code"], "missing_authentication_token");

        let response = send_json(
            &app,
            Method::GET,
            path,
            Some("not-a-valid-session-token"),
            None,
            StatusCode::UNAUTHORIZED,
        )
        .await?;

        assert_eq!(response["error"]["code"], "invalid_authentication_token");
    }

    Ok(())
}

#[sqlx::test(migrations = "../migrations")]
async fn draft_owner_can_read_but_another_wallet_cannot(pool: PgPool) -> TestResult<()> {
    let app = test_app(pool);

    let owner_token = authenticate_wallet(&app).await?;
    let outsider_token = authenticate_wallet(&app).await?;

    let organization_id = create_organization(&app, &owner_token, "Owner Treasury").await?;

    let path = format!("{ORGANIZATIONS_PATH}/{organization_id}");

    let detail = send_json(
        &app,
        Method::GET,
        &path,
        Some(&owner_token),
        None,
        StatusCode::OK,
    )
    .await?;

    assert_eq!(
        detail["organization"]["organizationId"].as_str(),
        Some(organization_id.as_str())
    );
    assert_eq!(detail["organization"]["status"], "draft");

    /*
     * Check presence as well as null:
     * indexing a missing JSON field also produces Value::Null.
     */
    assert_eq!(detail.get("chainAccount"), Some(&Value::Null));
    assert!(detail.get("chainAccounts").is_none());

    let forbidden_detail = send_json(
        &app,
        Method::GET,
        &path,
        Some(&outsider_token),
        None,
        StatusCode::NOT_FOUND,
    )
    .await?;

    assert_eq!(forbidden_detail["error"]["code"], "organization_not_found");

    let nonexistent_detail = send_json(
        &app,
        Method::GET,
        "/api/v1/organizations/18446744073709551615",
        Some(&outsider_token),
        None,
        StatusCode::NOT_FOUND,
    )
    .await?;

    assert_eq!(
        nonexistent_detail["error"]["code"],
        forbidden_detail["error"]["code"]
    );

    let outsider_list = send_json(
        &app,
        Method::GET,
        ORGANIZATIONS_PATH,
        Some(&outsider_token),
        None,
        StatusCode::OK,
    )
    .await?;

    assert!(organization_ids(&outsider_list).is_empty());
    assert_eq!(outsider_list.get("nextCursor"), Some(&Value::Null));
    assert!(outsider_list.get("items").is_none());

    Ok(())
}

#[sqlx::test(migrations = "../migrations")]
async fn cursor_pagination_returns_only_visible_rows_without_skipping(
    pool: PgPool,
) -> TestResult<()> {
    let app = test_app(pool);

    let alice_token = authenticate_wallet(&app).await?;
    let bob_token = authenticate_wallet(&app).await?;

    /*
     * Interleave ownership:
     *
     * Alice organization
     * Bob organization
     * Alice organization
     * Bob organization
     * Alice organization
     *
     * Alice's page size must count only organizations visible to Alice.
     */
    let first_id = create_organization(&app, &alice_token, "Alice First").await?;

    create_organization(&app, &bob_token, "Bob First").await?;

    let second_id = create_organization(&app, &alice_token, "Alice Second").await?;

    create_organization(&app, &bob_token, "Bob Second").await?;

    let third_id = create_organization(&app, &alice_token, "Alice Third").await?;

    let first_page = send_json(
        &app,
        Method::GET,
        "/api/v1/organizations?limit=2",
        Some(&alice_token),
        None,
        StatusCode::OK,
    )
    .await?;

    assert_eq!(
        organization_ids(&first_page),
        vec![first_id.clone(), second_id.clone()]
    );

    /*
     * The cursor must reference the last returned row, not the extra row
     * fetched to detect another page.
     */
    assert_eq!(first_page["nextCursor"].as_str(), Some(second_id.as_str()));

    let cursor = first_page["nextCursor"]
        .as_str()
        .expect("a further page must have a cursor");

    let second_path = format!("{ORGANIZATIONS_PATH}?limit=2&cursor={cursor}");

    let second_page = send_json(
        &app,
        Method::GET,
        &second_path,
        Some(&alice_token),
        None,
        StatusCode::OK,
    )
    .await?;

    assert_eq!(organization_ids(&second_page), vec![third_id.clone()]);
    assert_eq!(second_page.get("nextCursor"), Some(&Value::Null));

    let empty_path = format!("{ORGANIZATIONS_PATH}?limit=2&cursor={third_id}");

    let empty_page = send_json(
        &app,
        Method::GET,
        &empty_path,
        Some(&alice_token),
        None,
        StatusCode::OK,
    )
    .await?;

    assert!(organization_ids(&empty_page).is_empty());
    assert_eq!(empty_page.get("nextCursor"), Some(&Value::Null));

    /*
     * Exactly filling a page does not prove another page exists.
     * Only the extra row can establish that.
     */
    let exact_page = send_json(
        &app,
        Method::GET,
        "/api/v1/organizations?limit=3",
        Some(&alice_token),
        None,
        StatusCode::OK,
    )
    .await?;

    assert_eq!(
        organization_ids(&exact_page),
        vec![first_id, second_id, third_id]
    );
    assert_eq!(exact_page.get("nextCursor"), Some(&Value::Null));

    Ok(())
}

#[sqlx::test(migrations = "../migrations")]
async fn pagination_rejects_invalid_parameters_and_accepts_boundaries(
    pool: PgPool,
) -> TestResult<()> {
    let app = test_app(pool);
    let token = authenticate_wallet(&app).await?;

    for query in [
        "?limit=0",
        "?limit=101",
        "?limit=-1",
        "?limit=abc",
        "?limit=4294967296",
        "?limit=2&limit=3",
        "?cursor=-1",
        "?cursor=abc",
        "?cursor=",
        "?cursor=18446744073709551616",
        "?afterOrganizationId=1",
    ] {
        let path = format!("{ORGANIZATIONS_PATH}{query}");

        let response = send_json(
            &app,
            Method::GET,
            &path,
            Some(&token),
            None,
            StatusCode::BAD_REQUEST,
        )
        .await?;

        assert_eq!(
            response["error"]["code"], "invalid_organization_pagination",
            "unexpected error code for {path}"
        );
    }

    /*
     * This wallet owns no organizations, so all valid requests return
     * an empty page. The maximum u64 cursor must not overflow an i64.
     */
    for query in [
        "",
        "?limit=1",
        "?limit=100",
        "?cursor=0",
        "?cursor=18446744073709551615",
    ] {
        let path = format!("{ORGANIZATIONS_PATH}{query}");

        let response =
            send_json(&app, Method::GET, &path, Some(&token), None, StatusCode::OK).await?;

        assert!(organization_ids(&response).is_empty());
        assert_eq!(response.get("nextCursor"), Some(&Value::Null));
    }

    Ok(())
}

async fn wallet_address_for_session(app: &Router, access_token: &str) -> TestResult<String> {
    let response = send_json(
        app,
        Method::GET,
        "/api/v1/auth/me",
        Some(access_token),
        None,
        StatusCode::OK,
    )
    .await?;

    Ok(response["walletAddress"]
        .as_str()
        .expect("authenticated session must identify its wallet")
        .to_owned())
}

/*
 * Generate syntactically valid Solana addresses for synthetic projections.
 *
 * These are not claimed to be correctly derived PDAs. These tests exercise
 * database-backed read authorization, not the account-validation pipeline.
 */
fn test_public_key() -> String {
    bs58::encode(rand::random::<[u8; 32]>()).into_string()
}

/*
 * Change the application lifecycle state for a test organization and its owner.
 *
 * Both changes commit together before an HTTP request observes the fixture.
 * This helper operates only on the isolated database provided by SQLx.
 */
async fn set_fixture_lifecycle(
    pool: &PgPool,
    organization_id: &str,
    organization_status: &str,
    owner_member_status: &str,
) -> TestResult<()> {
    let organization_id = organization_id.parse::<BigDecimal>()?;
    let mut transaction = pool.begin().await?;

    sqlx::query(
        r#"
        UPDATE organizations
        SET status = $2
        WHERE organization_id = $1
        "#,
    )
    .bind(&organization_id)
    .bind(organization_status)
    .execute(&mut *transaction)
    .await?;

    sqlx::query(
        r#"
        UPDATE organization_members
        SET lifecycle_status = $2
        WHERE organization_id = $1
          AND (requested_roles & 1) <> 0
        "#,
    )
    .bind(&organization_id)
    .bind(owner_member_status)
    .execute(&mut *transaction)
    .await?;

    transaction.commit().await?;

    Ok(())
}

/*
 * Insert the two projection records consumed by the organization read policy.
 *
 * The organization projection is inserted first because the member projection
 * references its organization/deployment/PDA identity through a foreign key.
 *
 * MemberWallet projection data is not needed by this read policy.
 */
async fn insert_owner_projection_fixture(
    pool: &PgPool,
    organization_id: &str,
    owner_wallet: &str,
    cluster: &str,
    program_id: &str,
    commitment: &str,
) -> TestResult<()> {
    let organization_id = organization_id.parse::<BigDecimal>()?;
    let organization_pda = test_public_key();
    let owner_member_pda = test_public_key();

    let mut transaction = pool.begin().await?;

    let owner_member_id = sqlx::query_scalar::<_, BigDecimal>(
        r#"
        SELECT member_id
        FROM organization_members
        WHERE organization_id = $1
          AND (requested_roles & 1) <> 0
        "#,
    )
    .bind(&organization_id)
    .fetch_one(&mut *transaction)
    .await?;

    sqlx::query(
        r#"
        INSERT INTO organization_chain_accounts (
            organization_id,
            cluster,
            program_id,
            organization_pda,
            creator_wallet,
            owner_member_pda,
            paused,
            bump,
            observed_slot,
            observed_commitment
        )
        VALUES (
            $1, $2, $3, $4, $5, $6,
            FALSE, 255, 1000, $7
        )
        "#,
    )
    .bind(&organization_id)
    .bind(cluster)
    .bind(program_id)
    .bind(&organization_pda)
    .bind(owner_wallet)
    .bind(&owner_member_pda)
    .bind(commitment)
    .execute(&mut *transaction)
    .await?;

    sqlx::query(
        r#"
        INSERT INTO member_chain_accounts (
            organization_id,
            member_id,
            cluster,
            program_id,
            organization_pda,
            member_pda,
            authorized_wallet,
            authorization_revision,
            roles,
            active,
            bump,
            observed_slot,
            observed_commitment
        )
        VALUES (
            $1, $2, $3, $4, $5, $6, $7,
            1, 3, TRUE, 255, 1000, $8
        )
        "#,
    )
    .bind(&organization_id)
    .bind(&owner_member_id)
    .bind(cluster)
    .bind(program_id)
    .bind(&organization_pda)
    .bind(&owner_member_pda)
    .bind(owner_wallet)
    .bind(commitment)
    .execute(&mut *transaction)
    .await?;

    transaction.commit().await?;

    Ok(())
}

/*
 * Exercise both read routes for the same permission decision.
 *
 * Each test below creates very few organizations, so its organization will
 * appear in the first list page if access is granted.
 */
async fn assert_organization_visibility(
    app: &Router,
    access_token: &str,
    organization_id: &str,
    visible: bool,
) -> TestResult<Value> {
    let path = format!("{ORGANIZATIONS_PATH}/{organization_id}");

    let expected_status = if visible {
        StatusCode::OK
    } else {
        StatusCode::NOT_FOUND
    };

    let detail = send_json(
        app,
        Method::GET,
        &path,
        Some(access_token),
        None,
        expected_status,
    )
    .await?;

    if !visible {
        assert_eq!(detail["error"]["code"], "organization_not_found");
    }

    let listing = send_json(
        app,
        Method::GET,
        ORGANIZATIONS_PATH,
        Some(access_token),
        None,
        StatusCode::OK,
    )
    .await?;

    let listed = organization_ids(&listing)
        .iter()
        .any(|id| id.as_str() == organization_id);

    assert_eq!(
        listed, visible,
        "unexpected list visibility for organization {organization_id}"
    );

    Ok(detail)
}

#[sqlx::test(migrations = "../migrations")]
async fn provisioning_access_is_limited_to_the_bootstrap_owner(pool: PgPool) -> TestResult<()> {
    let app = test_app(pool.clone());

    let owner_token = authenticate_wallet(&app).await?;
    let approver_token = authenticate_wallet(&app).await?;
    let approver_wallet = wallet_address_for_session(&app, &approver_token).await?;

    let organization_id = create_organization(&app, &owner_token, "Provisioning Treasury").await?;

    set_fixture_lifecycle(&pool, &organization_id, "provisioning", "provisioning").await?;

    /*
     * A requested approver is an application member, but does not qualify
     * for the special bootstrap-owner access rule.
     */
    let numeric_id = organization_id.parse::<BigDecimal>()?;

    sqlx::query(
        r#"
        INSERT INTO organization_members (
            organization_id,
            display_name,
            requested_authorized_wallet,
            requested_roles,
            lifecycle_status
        )
        VALUES ($1, 'Draft approver', $2, $3, 'draft')
        "#,
    )
    .bind(&numeric_id)
    .bind(&approver_wallet)
    .bind(1_i32 << 3)
    .execute(&pool)
    .await?;

    let detail = assert_organization_visibility(&app, &owner_token, &organization_id, true).await?;

    assert_eq!(detail["organization"]["status"], "provisioning");
    assert_eq!(detail.get("chainAccount"), Some(&Value::Null));

    assert_organization_visibility(&app, &approver_token, &organization_id, false).await?;

    /*
     * Even the owner loses bootstrap access if its application member
     * record is archived.
     */
    set_fixture_lifecycle(&pool, &organization_id, "provisioning", "archived").await?;

    assert_organization_visibility(&app, &owner_token, &organization_id, false).await?;

    Ok(())
}

#[sqlx::test(migrations = "../migrations")]
async fn active_access_requires_a_finalized_member_projection(pool: PgPool) -> TestResult<()> {
    let app = test_app(pool.clone());

    let token = authenticate_wallet(&app).await?;
    let wallet = wallet_address_for_session(&app, &token).await?;

    let organization_id = create_organization(&app, &token, "Active Treasury").await?;

    set_fixture_lifecycle(&pool, &organization_id, "active", "active").await?;

    /*
     * Application status and requested wallet alone are not enough.
     */
    assert_organization_visibility(&app, &token, &organization_id, false).await?;

    insert_owner_projection_fixture(
        &pool,
        &organization_id,
        &wallet,
        "devnet",
        PROGRAM_ID,
        "confirmed",
    )
    .await?;

    /*
     * A confirmed-only membership projection does not satisfy our
     * finalized read-authorization policy.
     */
    assert_organization_visibility(&app, &token, &organization_id, false).await?;

    let numeric_id = organization_id.parse::<BigDecimal>()?;
    let mut transaction = pool.begin().await?;

    sqlx::query(
        r#"
        UPDATE organization_chain_accounts
        SET observed_commitment = 'finalized'
        WHERE organization_id = $1
        "#,
    )
    .bind(&numeric_id)
    .execute(&mut *transaction)
    .await?;

    sqlx::query(
        r#"
        UPDATE member_chain_accounts
        SET observed_commitment = 'finalized'
        WHERE organization_id = $1
        "#,
    )
    .bind(&numeric_id)
    .execute(&mut *transaction)
    .await?;

    transaction.commit().await?;

    let detail = assert_organization_visibility(&app, &token, &organization_id, true).await?;

    assert!(detail["chainAccount"].is_object());
    assert_eq!(detail["chainAccount"]["cluster"], "devnet");
    assert_eq!(detail["chainAccount"]["programId"], PROGRAM_ID);
    assert_eq!(detail["chainAccount"]["observedCommitment"], "finalized");

    Ok(())
}

#[sqlx::test(migrations = "../migrations")]
async fn active_access_follows_the_projected_wallet_not_the_requested_wallet(
    pool: PgPool,
) -> TestResult<()> {
    let app = test_app(pool.clone());

    let old_token = authenticate_wallet(&app).await?;
    let new_token = authenticate_wallet(&app).await?;

    let old_wallet = wallet_address_for_session(&app, &old_token).await?;
    let new_wallet = wallet_address_for_session(&app, &new_token).await?;

    let organization_id = create_organization(&app, &old_token, "Rotated Wallet Treasury").await?;

    set_fixture_lifecycle(&pool, &organization_id, "active", "active").await?;

    insert_owner_projection_fixture(
        &pool,
        &organization_id,
        &old_wallet,
        "devnet",
        PROGRAM_ID,
        "finalized",
    )
    .await?;

    assert_organization_visibility(&app, &old_token, &organization_id, true).await?;

    assert_organization_visibility(&app, &new_token, &organization_id, false).await?;

    /*
     * Simulate the membership projection AFTER a verified wallet rotation.
     *
     * Intentionally leave requested_authorized_wallet unchanged. The active
     * read path must follow the projected wallet, not the original request.
     *
     * This does not test execution/reconciliation of the rotation itself.
     */
    let numeric_id = organization_id.parse::<BigDecimal>()?;

    sqlx::query(
        r#"
        UPDATE member_chain_accounts
        SET
            authorized_wallet = $2,
            authorization_revision = authorization_revision + 1
        WHERE organization_id = $1
          AND cluster = 'devnet'
          AND program_id = $3
        "#,
    )
    .bind(&numeric_id)
    .bind(&new_wallet)
    .bind(PROGRAM_ID)
    .execute(&pool)
    .await?;

    assert_organization_visibility(&app, &old_token, &organization_id, false).await?;

    let detail = assert_organization_visibility(&app, &new_token, &organization_id, true).await?;

    /*
     * The immutable creator wallet is historical identity—not a permanent
     * bypass of the current membership authorization rule.
     */
    assert_eq!(
        detail["chainAccount"]["creatorWallet"].as_str(),
        Some(old_wallet.as_str())
    );

    Ok(())
}

#[sqlx::test(migrations = "../migrations")]
async fn active_access_is_revoked_by_inactive_or_archived_records(pool: PgPool) -> TestResult<()> {
    let app = test_app(pool.clone());

    let token = authenticate_wallet(&app).await?;
    let wallet = wallet_address_for_session(&app, &token).await?;

    let organization_id = create_organization(&app, &token, "Revocation Treasury").await?;

    set_fixture_lifecycle(&pool, &organization_id, "active", "active").await?;

    insert_owner_projection_fixture(
        &pool,
        &organization_id,
        &wallet,
        "devnet",
        PROGRAM_ID,
        "finalized",
    )
    .await?;

    assert_organization_visibility(&app, &token, &organization_id, true).await?;

    let numeric_id = organization_id.parse::<BigDecimal>()?;

    sqlx::query(
        r#"
        UPDATE member_chain_accounts
        SET active = FALSE
        WHERE organization_id = $1
        "#,
    )
    .bind(&numeric_id)
    .execute(&pool)
    .await?;

    assert_organization_visibility(&app, &token, &organization_id, false).await?;

    sqlx::query(
        r#"
        UPDATE member_chain_accounts
        SET active = TRUE
        WHERE organization_id = $1
        "#,
    )
    .bind(&numeric_id)
    .execute(&pool)
    .await?;

    /*
     * A locally archived member is denied even when its chain projection
     * still says active.
     */
    set_fixture_lifecycle(&pool, &organization_id, "active", "archived").await?;

    assert_organization_visibility(&app, &token, &organization_id, false).await?;

    /*
     * An archived organization is also denied, independently of the
     * member's active state.
     */
    set_fixture_lifecycle(&pool, &organization_id, "archived", "active").await?;

    assert_organization_visibility(&app, &token, &organization_id, false).await?;

    /*
     * Restore both application records to show that the valid projection
     * still grants access when neither application record blocks it.
     */
    set_fixture_lifecycle(&pool, &organization_id, "active", "active").await?;

    assert_organization_visibility(&app, &token, &organization_id, true).await?;

    Ok(())
}

#[sqlx::test(migrations = "../migrations")]
async fn projection_access_and_response_are_scoped_to_the_current_deployment(
    pool: PgPool,
) -> TestResult<()> {
    let app = test_app(pool.clone());

    let token = authenticate_wallet(&app).await?;
    let wallet = wallet_address_for_session(&app, &token).await?;

    let organization_id = create_organization(&app, &token, "Deployment Scoped Treasury").await?;

    set_fixture_lifecycle(&pool, &organization_id, "active", "active").await?;

    /*
     * Same program, wrong cluster.
     */
    insert_owner_projection_fixture(
        &pool,
        &organization_id,
        &wallet,
        "testnet",
        PROGRAM_ID,
        "finalized",
    )
    .await?;

    assert_organization_visibility(&app, &token, &organization_id, false).await?;

    /*
     * Correct cluster, wrong program.
     */
    let other_program_id = test_public_key();

    insert_owner_projection_fixture(
        &pool,
        &organization_id,
        &wallet,
        "devnet",
        &other_program_id,
        "finalized",
    )
    .await?;

    assert_organization_visibility(&app, &token, &organization_id, false).await?;

    /*
     * Finally add the deployment actually served by this API.
     *
     * Three deployment projections now exist for this organization,
     * but the response must return only the current deployment.
     */
    insert_owner_projection_fixture(
        &pool,
        &organization_id,
        &wallet,
        "devnet",
        PROGRAM_ID,
        "finalized",
    )
    .await?;

    let detail = assert_organization_visibility(&app, &token, &organization_id, true).await?;

    assert!(detail["chainAccount"].is_object());
    assert_eq!(detail["chainAccount"]["cluster"], "devnet");
    assert_eq!(detail["chainAccount"]["programId"], PROGRAM_ID);
    assert!(detail.get("chainAccounts").is_none());

    Ok(())
}

/*
 * Insert a synthetic reported initialization attempt.
 *
 * This is test-fixture setup, not the production reporting flow.
 * It deliberately does not enqueue a reconciliation job, allowing tests
 * to exercise the unexpected "submission exists, job missing" case.
 *
 * Everything happens inside SQLx's isolated test database.
 * No transaction is submitted to Solana.
 */
async fn insert_initialization_read_submission(
    pool: &PgPool,
    organization_id: &str,
) -> TestResult<(i64, String)> {
    let organization_id = organization_id.parse::<BigDecimal>()?;
    let signature = bs58::encode(rand::random::<[u8; 64]>()).into_string();

    let submission_id = sqlx::query_scalar::<_, i64>(
        r#"
        INSERT INTO transaction_submissions (
            organization_id,
            cluster,
            program_id,
            instruction_name,
            signer_wallet,
            entity_key,
            request_payload,
            transaction_signature,
            last_valid_block_height,
            status,
            submitted_at
        )
        SELECT
            m.organization_id,
            'devnet',
            $2,
            'initialize_organization',
            m.requested_authorized_wallet,
            jsonb_build_object(
                'organization_id', m.organization_id::TEXT
            ),
            jsonb_build_object(
                'organization_id', m.organization_id::TEXT,
                'owner_member_id', m.member_id::TEXT
            ),
            $3,
            1000000,
            'submitted',
            now()
        FROM organization_members AS m
        WHERE m.organization_id = $1
          AND (m.requested_roles & 1) <> 0
        RETURNING submission_id
        "#,
    )
    .bind(&organization_id)
    .bind(PROGRAM_ID)
    .bind(&signature)
    .fetch_one(pool)
    .await?;

    Ok((submission_id, signature))
}

#[sqlx::test(migrations = "../migrations")]
async fn draft_initialization_details_include_owner_without_submission(
    pool: PgPool,
) -> TestResult<()> {
    let app = test_app(pool.clone());
    let token = authenticate_wallet(&app).await?;

    let organization_id = create_organization(&app, &token, "Draft initialization").await?;

    let numeric_id = organization_id.parse::<BigDecimal>()?;

    let owner_member_id = sqlx::query_scalar::<_, BigDecimal>(
        r#"
        SELECT member_id
        FROM organization_members
        WHERE organization_id = $1
          AND (requested_roles & 1) <> 0
        "#,
    )
    .bind(&numeric_id)
    .fetch_one(&pool)
    .await?;

    let path = format!("{ORGANIZATIONS_PATH}/{organization_id}");

    let detail = send_json(&app, Method::GET, &path, Some(&token), None, StatusCode::OK).await?;

    let initialization = detail
        .get("initializationDetail")
        .expect("detail response must contain initializationDetail");

    assert!(initialization.is_object());

    assert_eq!(
        initialization["ownerMemberId"],
        json!(owner_member_id.to_string())
    );

    // Check field presence too: a missing field must not pass as null.
    assert_eq!(initialization.get("latestSubmission"), Some(&Value::Null));

    assert_eq!(detail.get("chainAccount"), Some(&Value::Null));

    Ok(())
}

#[sqlx::test(migrations = "../migrations")]
async fn latest_initialization_submission_is_preserved_when_job_is_missing(
    pool: PgPool,
) -> TestResult<()> {
    let app = test_app(pool.clone());
    let token = authenticate_wallet(&app).await?;

    let organization_id = create_organization(&app, &token, "Latest initialization").await?;

    set_fixture_lifecycle(&pool, &organization_id, "provisioning", "provisioning").await?;

    let (older_id, older_signature) =
        insert_initialization_read_submission(&pool, &organization_id).await?;

    // Only the older attempt has a reconciliation job.
    sqlx::query(
        r#"
        INSERT INTO jobs (
            organization_id,
            submission_id,
            job_type
        )
        SELECT
            organization_id,
            submission_id,
            'reconcile_transaction_submission'
        FROM transaction_submissions
        WHERE submission_id = $1
        "#,
    )
    .bind(older_id)
    .execute(&pool)
    .await?;

    let (newer_id, newer_signature) =
        insert_initialization_read_submission(&pool, &organization_id).await?;

    assert!(newer_id > older_id);
    assert_ne!(newer_signature, older_signature);

    /*
     * Touch the older attempt after creating the newer one.
     * "Latest attempt" must follow submission_id, not updated_at.
     */
    sqlx::query(
        r#"
        UPDATE transaction_submissions
        SET last_checked_at = now()
        WHERE submission_id = $1
        "#,
    )
    .bind(older_id)
    .execute(&pool)
    .await?;

    let path = format!("{ORGANIZATIONS_PATH}/{organization_id}");

    let detail = send_json(&app, Method::GET, &path, Some(&token), None, StatusCode::OK).await?;

    let latest = &detail["initializationDetail"]["latestSubmission"];

    assert!(latest.is_object());
    assert_eq!(latest["submissionStatus"], "submitted");
    assert_eq!(
        latest["transactionSignature"].as_str(),
        Some(newer_signature.as_str())
    );

    assert_eq!(latest.get("reconciliationStatus"), Some(&Value::Null));

    Ok(())
}

#[sqlx::test(migrations = "../migrations")]
async fn initialization_details_return_only_the_reconciliation_job_status(
    pool: PgPool,
) -> TestResult<()> {
    let app = test_app(pool.clone());
    let token = authenticate_wallet(&app).await?;

    let organization_id = create_organization(&app, &token, "Reconciliation status").await?;

    set_fixture_lifecycle(&pool, &organization_id, "provisioning", "provisioning").await?;

    let (submission_id, signature) =
        insert_initialization_read_submission(&pool, &organization_id).await?;

    sqlx::query(
        r#"
        INSERT INTO jobs (
            organization_id,
            submission_id,
            job_type,
            status,
            attempts,
            max_attempts,
            completed_at,
            last_error
        )
        SELECT
            organization_id,
            submission_id,
            'reconcile_transaction_submission',
            'dead',
            30,
            30,
            now(),
            'test-only internal diagnostic'
        FROM transaction_submissions
        WHERE submission_id = $1
        "#,
    )
    .bind(submission_id)
    .execute(&pool)
    .await?;

    /*
     * Insert a newer job for the same submission, but a different type.
     * Without the job_type filter, its queued status could be selected.
     */
    sqlx::query(
        r#"
        INSERT INTO jobs (
            organization_id,
            submission_id,
            job_type
        )
        SELECT
            organization_id,
            submission_id,
            'other_test_job'
        FROM transaction_submissions
        WHERE submission_id = $1
        "#,
    )
    .bind(submission_id)
    .execute(&pool)
    .await?;

    let path = format!("{ORGANIZATIONS_PATH}/{organization_id}");

    let detail = send_json(&app, Method::GET, &path, Some(&token), None, StatusCode::OK).await?;

    let latest = &detail["initializationDetail"]["latestSubmission"];

    assert_eq!(
        latest["transactionSignature"].as_str(),
        Some(signature.as_str())
    );

    // A dead reconciliation job does not prove transaction failure.
    assert_eq!(latest["submissionStatus"], "submitted");
    assert_eq!(latest["reconciliationStatus"], "dead");

    // Internal job diagnostics are not part of this public response.
    assert!(latest.get("lastError").is_none());
    assert!(!detail.to_string().contains("test-only internal diagnostic"));

    Ok(())
}

#[sqlx::test(migrations = "../migrations")]
async fn initialization_submission_lookup_is_scoped_to_organization_and_deployment(
    pool: PgPool,
) -> TestResult<()> {
    let app = test_app(pool.clone());
    let token = authenticate_wallet(&app).await?;

    let organization_id = create_organization(&app, &token, "Target organization").await?;

    let other_organization_id = create_organization(&app, &token, "Other organization").await?;

    set_fixture_lifecycle(&pool, &organization_id, "provisioning", "provisioning").await?;

    let (expected_id, expected_signature) =
        insert_initialization_read_submission(&pool, &organization_id).await?;

    let other_program_id = test_public_key();
    let path = format!("{ORGANIZATIONS_PATH}/{organization_id}");

    /*
     * Each case differs from the requested initialization scope in
     * exactly one dimension.
     *
     * The wallet owns both organizations. Authorization to read both
     * does not mean their initialization histories can be mixed.
     */
    let unrelated_cases = [
        (
            other_organization_id.as_str(),
            "devnet",
            PROGRAM_ID,
            "initialize_organization",
        ),
        (
            organization_id.as_str(),
            "testnet",
            PROGRAM_ID,
            "initialize_organization",
        ),
        (
            organization_id.as_str(),
            "devnet",
            other_program_id.as_str(),
            "initialize_organization",
        ),
        (
            organization_id.as_str(),
            "devnet",
            PROGRAM_ID,
            "other_test_instruction",
        ),
    ];

    for (fixture_organization_id, cluster, program_id, instruction_name) in unrelated_cases {
        let (unrelated_id, _) =
            insert_initialization_read_submission(&pool, fixture_organization_id).await?;

        assert!(
            unrelated_id > expected_id,
            "the unrelated attempt must be newer"
        );

        /*
         * Adjust this synthetic attempt to represent the current case.
         * This modifies only the isolated test database.
         */
        sqlx::query(
            r#"
            UPDATE transaction_submissions
            SET
                cluster = $2,
                program_id = $3,
                instruction_name = $4
            WHERE submission_id = $1
            "#,
        )
        .bind(unrelated_id)
        .bind(cluster)
        .bind(program_id)
        .bind(instruction_name)
        .execute(&pool)
        .await?;

        let detail =
            send_json(&app, Method::GET, &path, Some(&token), None, StatusCode::OK).await?;

        let latest = &detail["initializationDetail"]["latestSubmission"];

        assert_eq!(
            latest["transactionSignature"].as_str(),
            Some(expected_signature.as_str()),
            "wrong submission after inserting attempt for \
             organization={fixture_organization_id}, \
             cluster={cluster}, program={program_id}, \
             instruction={instruction_name}"
        );

        assert_eq!(latest["submissionStatus"], "submitted");

        assert_eq!(latest.get("reconciliationStatus"), Some(&Value::Null));
    }

    Ok(())
}

#[sqlx::test(migrations = "../migrations")]
async fn completed_initialization_details_are_returned_with_finalized_projection(
    pool: PgPool,
) -> TestResult<()> {
    let app = test_app(pool.clone());
    let token = authenticate_wallet(&app).await?;
    let wallet = wallet_address_for_session(&app, &token).await?;

    let organization_id = create_organization(&app, &token, "Completed initialization").await?;

    let numeric_id = organization_id.parse::<BigDecimal>()?;

    let owner_member_id = sqlx::query_scalar::<_, BigDecimal>(
        r#"
        SELECT member_id
        FROM organization_members
        WHERE organization_id = $1
          AND (requested_roles & 1) <> 0
        "#,
    )
    .bind(&numeric_id)
    .fetch_one(&pool)
    .await?;

    let (submission_id, signature) =
        insert_initialization_read_submission(&pool, &organization_id).await?;

    /*
     * Prepare the finalized projections required by the active-member
     * read policy. These are synthetic fixtures, not RPC observations.
     */
    insert_owner_projection_fixture(
        &pool,
        &organization_id,
        &wallet,
        "devnet",
        PROGRAM_ID,
        "finalized",
    )
    .await?;

    set_fixture_lifecycle(&pool, &organization_id, "active", "active").await?;

    sqlx::query(
        r#"
        UPDATE transaction_submissions
        SET
            status = 'finalized',
            confirmed_slot = 1000,
            observed_commitment = 'finalized',
            last_checked_at = now(),
            confirmed_at = now(),
            finalized_at = now()
        WHERE submission_id = $1
        "#,
    )
    .bind(submission_id)
    .execute(&pool)
    .await?;

    sqlx::query(
        r#"
        INSERT INTO jobs (
            organization_id,
            submission_id,
            job_type,
            status,
            attempts,
            max_attempts,
            completed_at
        )
        SELECT
            organization_id,
            submission_id,
            'reconcile_transaction_submission',
            'succeeded',
            1,
            30,
            now()
        FROM transaction_submissions
        WHERE submission_id = $1
        "#,
    )
    .bind(submission_id)
    .execute(&pool)
    .await?;

    let path = format!("{ORGANIZATIONS_PATH}/{organization_id}");

    let detail = send_json(&app, Method::GET, &path, Some(&token), None, StatusCode::OK).await?;

    assert_eq!(
        detail["organization"]["organizationId"].as_str(),
        Some(organization_id.as_str())
    );
    assert_eq!(detail["organization"]["status"], "active");

    let chain_account = &detail["chainAccount"];

    assert!(chain_account.is_object());
    assert_eq!(chain_account["cluster"], "devnet");
    assert_eq!(chain_account["programId"], PROGRAM_ID);
    assert_eq!(chain_account["observedCommitment"], "finalized");

    let initialization = &detail["initializationDetail"];

    assert_eq!(
        initialization["ownerMemberId"],
        json!(owner_member_id.to_string())
    );

    let latest = &initialization["latestSubmission"];

    assert!(latest.is_object());
    assert_eq!(latest["submissionStatus"], "finalized");
    assert_eq!(
        latest["transactionSignature"].as_str(),
        Some(signature.as_str())
    );
    assert_eq!(latest["reconciliationStatus"], "succeeded");

    Ok(())
}

/*
 * Deliberately break the owner-role invariant in an isolated test database.
 *
 * Normal creation inserts the organization and owner atomically.
 * This test does not suggest otherwise.
 *
 * An active member remains authorized through its finalized projection.
 * If the required owner summary is missing, return an internal error
 * instead of incorrectly treating the organization as nonexistent.
 */
#[sqlx::test(migrations = "../migrations")]
async fn authorized_organization_without_owner_returns_an_internal_error(
    pool: PgPool,
) -> TestResult<()> {
    let app = test_app(pool.clone());

    let token = authenticate_wallet(&app).await?;
    let outsider_token = authenticate_wallet(&app).await?;
    let wallet = wallet_address_for_session(&app, &token).await?;

    let organization_id = create_organization(&app, &token, "Owner invariant").await?;

    insert_owner_projection_fixture(
        &pool,
        &organization_id,
        &wallet,
        "devnet",
        PROGRAM_ID,
        "finalized",
    )
    .await?;

    set_fixture_lifecycle(&pool, &organization_id, "active", "active").await?;

    let path = format!("{ORGANIZATIONS_PATH}/{organization_id}");

    // Establish that this is initially a valid, accessible organization.
    send_json(&app, Method::GET, &path, Some(&token), None, StatusCode::OK).await?;

    let numeric_id = organization_id.parse::<BigDecimal>()?;

    /*
     * Remove only the application member's OWNER bit.
     *
     * The member row and finalized membership projection remain.
     * Active-member authorization does not require the OWNER role.
     *
     * Initial roles 3 become 2, so the nonzero-role constraint remains valid.
     */
    let changed = sqlx::query(
        r#"
        UPDATE organization_members
        SET requested_roles = requested_roles & ~1
        WHERE organization_id = $1
          AND (requested_roles & 1) <> 0
        "#,
    )
    .bind(&numeric_id)
    .execute(&pool)
    .await?;

    assert_eq!(changed.rows_affected(), 1);

    let detail = send_json(
        &app,
        Method::GET,
        &path,
        Some(&token),
        None,
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await?;

    assert_eq!(detail["error"]["code"], "inconsistent_initialization_state");

    /*
     * An outsider still receives 404.
     * Internal inconsistencies must not bypass the access restriction.
     */
    let denied = send_json(
        &app,
        Method::GET,
        &path,
        Some(&outsider_token),
        None,
        StatusCode::NOT_FOUND,
    )
    .await?;

    assert_eq!(denied["error"]["code"], "organization_not_found");

    Ok(())
}

/*
 * The normal enqueue workflow deduplicates reconciliation jobs.
 * However, the schema permits multiple jobs for one submission.
 *
 * Verify our explicit read policy: return the matching reconciliation
 * job with the largest job_id.
 */
#[sqlx::test(migrations = "../migrations")]
async fn initialization_details_choose_the_latest_matching_reconciliation_job(
    pool: PgPool,
) -> TestResult<()> {
    let app = test_app(pool.clone());
    let token = authenticate_wallet(&app).await?;

    let organization_id = create_organization(&app, &token, "Latest matching job").await?;

    let numeric_id = organization_id.parse::<BigDecimal>()?;

    let (submission_id, signature) =
        insert_initialization_read_submission(&pool, &organization_id).await?;

    // An older matching job has already exhausted its attempt budget.
    let older_job_id = sqlx::query_scalar::<_, i64>(
        r#"
        INSERT INTO jobs (
            organization_id,
            submission_id,
            job_type,
            status,
            attempts,
            max_attempts,
            completed_at
        )
        VALUES (
            $1,
            $2,
            'reconcile_transaction_submission',
            'dead',
            1,
            1,
            now()
        )
        RETURNING job_id
        "#,
    )
    .bind(&numeric_id)
    .bind(submission_id)
    .fetch_one(&pool)
    .await?;

    // A newer matching job is queued.
    let newer_job_id = sqlx::query_scalar::<_, i64>(
        r#"
        INSERT INTO jobs (
            organization_id,
            submission_id,
            job_type
        )
        VALUES (
            $1,
            $2,
            'reconcile_transaction_submission'
        )
        RETURNING job_id
        "#,
    )
    .bind(&numeric_id)
    .bind(submission_id)
    .fetch_one(&pool)
    .await?;

    assert!(newer_job_id > older_job_id);

    let path = format!("{ORGANIZATIONS_PATH}/{organization_id}");

    let detail = send_json(&app, Method::GET, &path, Some(&token), None, StatusCode::OK).await?;

    let latest = &detail["initializationDetail"]["latestSubmission"];

    assert_eq!(
        latest["transactionSignature"].as_str(),
        Some(signature.as_str())
    );

    assert_eq!(latest["submissionStatus"], "submitted");

    // Return the newer job's status, not the older job's dead status.
    assert_eq!(latest["reconciliationStatus"], "queued");

    Ok(())
}
