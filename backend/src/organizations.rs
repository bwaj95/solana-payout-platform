use axum::{
    Json, Router,
    extract::{Path, Query, State, rejection::QueryRejection},
    http::StatusCode,
    routing::get,
};
use bigdecimal::BigDecimal;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool};

use crate::{
    AppState,
    auth::AuthenticatedWallet,
    domain::{
        INITIAL_OWNER_ROLES, INITIALIZE_ORGANIZATION_INSTRUCTION, LifecycleStatus,
        RECONCILE_TRANSACTION_SUBMISSION_JOB, ROLE_OWNER,
    },
    error::AppError,
};

const DEFAULT_ORGANIZATION_PAGE_SIZE: u32 = 20;
const MAX_ORGANIZATION_PAGE_SIZE: u32 = 100;

#[derive(Debug)]
pub struct OrganizationRow {
    organization_id: BigDecimal,
    name: String,
    status: String,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OrganizationResponse {
    organization_id: String,
    name: String,
    status: String,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ListOrganizationsQuery {
    limit: Option<u32>,
    cursor: Option<u64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OrganizationsListResponse {
    organizations: Vec<OrganizationResponse>,
    next_cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateOrganizationRequest {
    name: String,
    owner_display_name: String,
    owner_external_reference: Option<String>,
}

// FromRow: database row → internal Rust database struct.
// From: internal Rust struct → API response struct.
// Serialize: API response struct → JSON.
impl From<OrganizationRow> for OrganizationResponse {
    fn from(row: OrganizationRow) -> Self {
        Self {
            organization_id: row.organization_id.to_string(),
            name: row.name,
            status: row.status,
            created_at: row.created_at,
            updated_at: row.updated_at,
        }
    }
}

#[derive(Debug)]
pub struct OrganizationChainAccountRow {
    cluster: String,
    program_id: String,
    organization_pda: String,
    creator_wallet: String,
    owner_member_pda: String,
    paused: bool,
    bump: i16, //bump uses i16 because PostgreSQL has no unsigned u8; the database constraint still guarantees 0..=255
    observed_slot: i64,
    observed_commitment: String,
    first_observed_at: DateTime<Utc>,
    last_synced_at: DateTime<Utc>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OrganizationChainAccountResponse {
    cluster: String,
    program_id: String,
    organization_pda: String,
    creator_wallet: String,
    owner_member_pda: String,
    paused: bool,
    bump: i16,
    observed_slot: i64,
    observed_commitment: String,
    first_observed_at: DateTime<Utc>,
    last_synced_at: DateTime<Utc>,
}

impl From<OrganizationChainAccountRow> for OrganizationChainAccountResponse {
    fn from(row: OrganizationChainAccountRow) -> Self {
        Self {
            cluster: row.cluster,
            program_id: row.program_id,
            organization_pda: row.organization_pda,
            creator_wallet: row.creator_wallet,
            owner_member_pda: row.owner_member_pda,
            paused: row.paused,
            bump: row.bump,
            observed_slot: row.observed_slot,
            observed_commitment: row.observed_commitment,
            first_observed_at: row.first_observed_at,
            last_synced_at: row.last_synced_at,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LatestSubmissionResponse {
    submission_status: String,
    transaction_signature: String,

    // None if the submission exists but its expected job is missing.
    reconciliation_status: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializationDetailResponse {
    owner_member_id: String, // i dont like why this owner_member_id is here
    latest_submission: Option<LatestSubmissionResponse>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OrganizationDetailResponse {
    organization: OrganizationResponse,
    chain_account: Option<OrganizationChainAccountResponse>,
    initialization_detail: InitializationDetailResponse,
}

#[derive(Debug)]
struct InitializationDetailRow {
    /*
     * The query starts from the bootstrap owner member.
     * This exists even before any initialization submission.
     */
    owner_member_id: BigDecimal,

    /*
     * LEFT JOIN: no initialization attempt may exist yet.
     * submission_id tells us whether the submission row exists.
     */
    submission_id: Option<i64>,
    submission_status: Option<String>,
    transaction_signature: Option<String>,

    /*
     * LEFT JOIN: preserve the submission if its expected job is missing.
     */
    reconciliation_job_id: Option<i64>,
    reconciliation_status: Option<String>,
}

#[derive(Debug)]
struct OrganizationMemberRow {
    organization_id: BigDecimal,
    member_id: BigDecimal,
    display_name: String,
    external_reference: Option<String>,
    requested_authorized_wallet: String,
    requested_roles: i32,
    lifecycle_status: String,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OrganizationMemberResponse {
    organization_id: String,
    member_id: String,
    display_name: String,
    external_reference: Option<String>,
    requested_authorized_wallet: String,
    requested_roles: i32,
    lifecycle_status: String,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

impl From<OrganizationMemberRow> for OrganizationMemberResponse {
    fn from(row: OrganizationMemberRow) -> Self {
        Self {
            organization_id: row.organization_id.to_string(),
            member_id: row.member_id.to_string(),
            display_name: row.display_name,
            external_reference: row.external_reference,
            requested_authorized_wallet: row.requested_authorized_wallet,
            requested_roles: row.requested_roles,
            lifecycle_status: row.lifecycle_status,
            created_at: row.created_at,
            updated_at: row.updated_at,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CreateOrganizationResponse {
    organization: OrganizationResponse,
    owner_member: OrganizationMemberResponse,
}

// organizations router
pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/api/v1/organizations",
            get(list_organizations).post(create_organization),
        )
        .route(
            "/api/v1/organizations/{organization_id}",
            get(get_organization),
        )
}

async fn list_organizations(
    authenticated_wallet: AuthenticatedWallet,
    State(state): State<AppState>,
    query: Result<Query<ListOrganizationsQuery>, QueryRejection>,
) -> Result<Json<OrganizationsListResponse>, AppError> {
    let Query(query) = query.map_err(|_| AppError::InvalidOrganizationPagination)?;
    let limit = query.limit.unwrap_or(DEFAULT_ORGANIZATION_PAGE_SIZE);

    if !(1..=MAX_ORGANIZATION_PAGE_SIZE).contains(&limit) {
        return Err(AppError::InvalidOrganizationPagination);
    }

    let page_size = limit as usize;

    /*
     * Fetch one extra authorized organization.
     *
     * Example:
     * - Client requests 20.
     * - Database returns at most 21.
     * - If 21 exist, another page exists.
     */
    let fetch_limit = i64::from(limit) + 1;

    let mut rows = list_visible_organizations(
        &state.db,
        &authenticated_wallet.wallet_address,
        &state.solana.cluster,
        &state.solana.program_id,
        query.cursor,
        fetch_limit,
    )
    .await?;

    let has_more = rows.len() > page_size;

    rows.truncate(page_size);

    let next_cursor = if has_more {
        rows.last().map(|row| row.organization_id.to_string())
    } else {
        None
    };

    let organizations = rows.into_iter().map(OrganizationResponse::from).collect();

    Ok(Json(OrganizationsListResponse {
        organizations,
        next_cursor,
    }))
}

async fn create_organization(
    authenticated_wallet: AuthenticatedWallet,
    State(state): State<AppState>,
    Json(request): Json<CreateOrganizationRequest>,
) -> Result<(StatusCode, Json<CreateOrganizationResponse>), AppError> {
    let organization_name = request.name.trim().to_owned();

    if organization_name.is_empty() || organization_name.chars().count() > 120 {
        return Err(AppError::InvalidOrganizationName);
    }

    let owner_display_name = request.owner_display_name.trim().to_owned();

    if owner_display_name.is_empty() || owner_display_name.chars().count() > 120 {
        return Err(AppError::InvalidMemberDisplayName);
    }
    let owner_external_reference = match request.owner_external_reference {
        None => None,

        Some(value) => {
            let value = value.trim().to_owned();

            if value.is_empty() || value.chars().count() > 120 {
                return Err(AppError::InvalidMemberExternalReference);
            }

            Some(value)
        }
    };

    // Atomically create the Organization and the Owner Member in a single transaction
    let mut transaction = state.db.begin().await?;

    let organization: OrganizationRow =
        insert_organization(&mut transaction, &organization_name).await?;

    let owner_member: OrganizationMemberRow = insert_owner_member(
        &mut transaction,
        &organization.organization_id,
        &owner_display_name,
        owner_external_reference.as_deref(),
        &authenticated_wallet.wallet_address,
    )
    .await?;

    transaction.commit().await?;

    let organization = OrganizationResponse::from(organization);
    let owner_member = OrganizationMemberResponse::from(owner_member);

    let response = Json(CreateOrganizationResponse {
        organization,
        owner_member,
    });

    Ok((StatusCode::CREATED, response))
}

async fn get_organization(
    authenticated_wallet: AuthenticatedWallet,
    State(state): State<AppState>,
    Path(organization_id): Path<u64>,
) -> Result<Json<OrganizationDetailResponse>, AppError> {
    let mut transaction = state
        .db
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .await?;

    /*
     * Fetch the organization only if this wallet may read it.
     *
     * A nonexistent organization and an inaccessible organization both
     * produce None. We intentionally return the same 404 response.
     */
    let organization = fetch_organization(
        &mut transaction,
        organization_id,
        &authenticated_wallet.wallet_address,
        &state.solana.cluster,
        &state.solana.program_id,
    )
    .await?
    .ok_or(AppError::OrganizationNotFound)?;

    let chain_account = fetch_organization_chain_accounts(
        &mut transaction,
        organization_id,
        &state.solana.cluster,
        &state.solana.program_id,
    )
    .await?
    .map(OrganizationChainAccountResponse::from);

    // fetch initializaiton details using join query here
    let initialization_detail_row = fetch_submission_initialization(
        &mut transaction,
        organization_id,
        INITIALIZE_ORGANIZATION_INSTRUCTION,
        &state.solana.cluster,
        &state.solana.program_id,
    )
    .await?;

    let owner_member_id = initialization_detail_row.owner_member_id.to_string();

    /*
     * A missing job is represented by both fields being None.
     * An existing job must have a status.
     */
    let reconciliation_status = match (
        initialization_detail_row.reconciliation_job_id,
        initialization_detail_row.reconciliation_status,
    ) {
        (None, None) => None,

        (Some(_), Some(status)) => Some(status),

        _ => {
            return Err(AppError::InconsistentInitializationState(
                "reconciliation job ID and status disagree",
            ));
        }
    };

    /*
     * No submission is a normal state for a draft.
     *
     * An existing reported submission must have its status and signature.
     * Move those individual fields into the response, not the entire row.
     */
    let latest_submission = match initialization_detail_row.submission_id {
        None => None,

        Some(_) => {
            let submission_status = initialization_detail_row.submission_status.ok_or(
                AppError::InconsistentInitializationState("submission exists without a status"),
            )?;

            let transaction_signature = initialization_detail_row.transaction_signature.ok_or(
                AppError::InconsistentInitializationState(
                    "reported initialization submission has no signature",
                ),
            )?;

            Some(LatestSubmissionResponse {
                submission_status,
                transaction_signature,
                reconciliation_status,
            })
        }
    };

    let initialization_detail = InitializationDetailResponse {
        owner_member_id,
        latest_submission,
    };

    /*
     * Explicitly finish the shared read snapshot before returning.
     */
    transaction.commit().await?;

    let response = OrganizationDetailResponse {
        organization: OrganizationResponse::from(organization),
        chain_account,
        initialization_detail,
    };

    Ok(Json(response))
}

// Database Functions

async fn list_visible_organizations(
    pool: &PgPool,
    wallet_address: &str,
    cluster: &str,
    program_id: &str,
    cursor: Option<u64>,
    fetch_limit: i64,
) -> Result<Vec<OrganizationRow>, sqlx::Error> {
    let cursor = cursor.map(BigDecimal::from);

    /*
     * There are two ways to qualify:
     *
     * 1. Bootstrap access:
     *    The organization and owner member are draft/provisioning,
     *    and the authenticated wallet owns that application owner record.
     *
     * 2. Active membership:
     *    The organization and application member are active, and a finalized
     *    projection identifies this wallet as an active on-chain member.
     *
     * This only reads PostgreSQL. It does not contact Solana.
     */

    sqlx::query_as!(
        OrganizationRow,
        r#"
        SELECT
            o.organization_id,
            o.name,
            o.status,
            o.created_at,
            o.updated_at
        FROM organizations AS o
        WHERE o.organization_id > COALESCE($8::NUMERIC, -1::NUMERIC)
        AND EXISTS (
            SELECT 1
            FROM organization_members AS m
            WHERE m.organization_id = o.organization_id
            AND (
                    (
                        o.status IN ($4, $5)
                        AND m.lifecycle_status IN ($4, $5)
                        AND (m.requested_roles & $7) <> 0
                        AND m.requested_authorized_wallet = $1
                    )
                    OR
                    (
                        o.status = $6
                        AND m.lifecycle_status = $6
                        AND EXISTS (
                            SELECT 1
                            FROM member_chain_accounts as chain
                            WHERE chain.organization_id = m.organization_id
                            AND chain.member_id = m.member_id
                            AND chain.cluster = $2
                            AND chain.program_id = $3
                            AND chain.authorized_wallet = $1
                            AND chain.active = TRUE
                            AND chain.observed_commitment = 'finalized'
                        )
                    )
            )
        )
        ORDER BY o.organization_id
        LIMIT $9
        "#,
        wallet_address,
        cluster,
        program_id,
        LifecycleStatus::Draft.as_str(),
        LifecycleStatus::Provisioning.as_str(),
        LifecycleStatus::Active.as_str(),
        ROLE_OWNER,
        cursor,
        fetch_limit,
    )
    .fetch_all(pool)
    .await
}

async fn insert_organization(
    connection: &mut PgConnection,
    name: &str,
) -> Result<OrganizationRow, sqlx::Error> {
    sqlx::query_as!(
        OrganizationRow,
        r#"
        INSERT INTO organizations (
            name,
            status
        )
        VALUES (
            $1,
            $2
        )
        RETURNING
            organization_id,
            name,
            status,
            created_at,
            updated_at
        "#,
        name,
        LifecycleStatus::Draft.as_str()
    )
    .fetch_one(connection)
    .await
}

async fn fetch_organization(
    connection: &mut PgConnection,
    organization_id: u64,
    wallet_address: &str,
    cluster: &str,
    program_id: &str,
) -> Result<Option<OrganizationRow>, sqlx::Error> {
    let organization_id = BigDecimal::from(organization_id);

    /*
     * The first seven parameters have the same meaning as in the list query.
     * Parameter eight restricts this query to exactly the requested ID.
     *
     * fetch_optional returns:
     * - Some(row): the organization exists and this wallet may read it.
     * - None: it does not exist, or this wallet may not read it.
     */
    sqlx::query_as!(
        OrganizationRow,
        r#"
        SELECT
            o.organization_id,
            o.name,
            o.status,
            o.created_at,
            o.updated_at
        FROM organizations AS o
        WHERE organization_id = $8
        AND EXISTS (
            SELECT 1
            FROM organization_members as m
            WHERE m.organization_id = o.organization_id
            AND (
                    (
                        o.status IN ($4, $5)
                        AND m.lifecycle_status IN ($4, $5)
                        AND (m.requested_roles & $7) <> 0
                        AND m.requested_authorized_wallet = $1
                    )
                    OR
                    (
                        o.status = $6
                        AND m.lifecycle_status = $6
                        AND EXISTS (
                            SELECT 1
                            FROM member_chain_accounts as chain
                            WHERE chain.organization_id = m.organization_id
                            AND chain.member_id = m.member_id
                            AND chain.cluster = $2
                            AND chain.program_id = $3
                            AND chain.authorized_wallet = $1
                            AND chain.active = TRUE
                            AND chain.observed_commitment = 'finalized'
                        )
                    )
            )
        )
        "#,
        wallet_address,
        cluster,
        program_id,
        LifecycleStatus::Draft.as_str(),
        LifecycleStatus::Provisioning.as_str(),
        LifecycleStatus::Active.as_str(),
        ROLE_OWNER,
        organization_id,
    )
    .fetch_optional(connection)
    .await
}

async fn fetch_organization_chain_accounts(
    connection: &mut PgConnection,
    organization_id: u64,
    cluster: &str,
    program_id: &str,
) -> Result<Option<OrganizationChainAccountRow>, sqlx::Error> {
    let organization_id = BigDecimal::from(organization_id);

    sqlx::query_as!(
        OrganizationChainAccountRow,
        r#"
        SELECT
            cluster,
            program_id,
            organization_pda,
            creator_wallet,
            owner_member_pda,
            paused,
            bump,
            observed_slot,
            observed_commitment,
            first_observed_at,
            last_synced_at
        FROM organization_chain_accounts
        WHERE organization_id = $1
            AND cluster = $2
            AND program_id = $3
        "#,
        organization_id,
        cluster,
        program_id,
    )
    .fetch_optional(connection)
    .await
}

async fn insert_owner_member(
    connection: &mut PgConnection,
    organization_id: &BigDecimal,
    display_name: &str,
    external_reference: Option<&str>,
    authorized_wallet: &str,
) -> Result<OrganizationMemberRow, sqlx::Error> {
    sqlx::query_as!(
        OrganizationMemberRow,
        r#"
        INSERT INTO organization_members (
            organization_id,
            display_name,
            external_reference,
            requested_authorized_wallet,
            requested_roles,
            lifecycle_status
        )
        VALUES (
            $1,
            $2,
            $3,
            $4,
            $5,
            $6
        )
        RETURNING
            organization_id,
            member_id,
            display_name,
            external_reference,
            requested_authorized_wallet,
            requested_roles,
            lifecycle_status,
            created_at,
            updated_at
        "#,
        organization_id,
        display_name,
        external_reference,
        authorized_wallet,
        INITIAL_OWNER_ROLES,
        LifecycleStatus::Draft.as_str()
    )
    .fetch_one(connection)
    .await
}

async fn fetch_submission_initialization(
    connection: &mut PgConnection,
    organization_id: u64,
    instruction: &str,
    cluster: &str,
    program_id: &str,
) -> Result<InitializationDetailRow, sqlx::Error> {
    let organization_id = BigDecimal::from(organization_id);

    sqlx::query_as!(
        InitializationDetailRow,
        r#"
        WITH latest_submission AS (
            SELECT
                submission_id,
                status,
                transaction_signature
            FROM transaction_submissions
            WHERE organization_id = $1
              AND instruction_name = $3
              AND cluster = $4
              AND program_id = $5
            ORDER BY submission_id DESC
            LIMIT 1
        )
        SELECT
            m.member_id AS owner_member_id,
            s.submission_id AS "submission_id?",
            s.status AS "submission_status?",
            s.transaction_signature AS "transaction_signature?",
            j.job_id AS "reconciliation_job_id?",
            j.status AS "reconciliation_status?"
        FROM organization_members AS m
        LEFT JOIN latest_submission AS s
            ON TRUE
        LEFT JOIN jobs AS j
            ON j.submission_id = s.submission_id
            AND j.job_type = $6
        WHERE m.organization_id = $1
          AND (m.requested_roles & $2) <> 0
        ORDER BY j.job_id DESC NULLS LAST
        LIMIT 1
        "#,
        organization_id,
        ROLE_OWNER,
        instruction,
        cluster,
        program_id,
        RECONCILE_TRANSACTION_SUBMISSION_JOB,
    )
    .fetch_one(connection)
    .await
}
