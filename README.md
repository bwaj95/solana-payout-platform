# Solana Payout Platform

An organization-governed payout protocol for securely paying employees, contractors, contributors, vendors, service providers, and other individual or organizational recipients on Solana.

The platform consists of two Rust components: a conventional HTTP backend that coordinates application workflows and a deployed Anchor program that enforces the settlement rules on-chain.

**Current status:** the Rust API, PostgreSQL job queue, standalone reconciliation worker and authenticated organization-onboarding workflow are implemented. The governed SPL payout rail has been demonstrated end-to-end on Solana Devnet. The remaining product APIs and dashboard are in development.

[Backend implementation](#backend-implementation) · [Current implementation status](#current-implementation-status) · [Devnet deployment](#devnet-deployment) · [Run locally](#run-locally)

## Backend implementation

**Stack:** Rust (2024 edition), Axum, Tokio, SQLx, PostgreSQL, Serde, Reqwest, tracing and Docker Compose. The backend is a separate Cargo package with two executables: an HTTP API and a reconciliation worker.

### Service architecture

```mermaid
flowchart TD
    Client["TypeScript client / wallet signer"] -->|HTTP requests| API["Axum API"]
    Client -->|Signed transactions| Chain["Solana Devnet"]
    API -->|Sessions, organizations, submissions, jobs| DB[("PostgreSQL")]
    Worker["Tokio reconciliation worker"] -->|Claim jobs and settle outcomes| DB
    Worker -->|Verify finalized transactions and accounts| Chain
```

The API records application intent and serves an authorized read model. The wallet signs and submits transactions. A separate worker independently establishes whether the corresponding on-chain state is valid and finalized before activating the database records.

### Implemented HTTP API

| Method | Endpoint | Purpose |
| --- | --- | --- |
| GET | `/health`, `/ready` | Liveness and PostgreSQL readiness |
| POST | `/api/v1/auth/challenge` | Issue an expiring wallet-signature challenge |
| POST | `/api/v1/auth/verify` | Verify the signature and create a session |
| GET | `/api/v1/auth/me` | Retrieve the authenticated session |
| POST | `/api/v1/organizations` | Create an organization and its bootstrap owner atomically |
| GET | `/api/v1/organizations` | List authorized organizations with bounded cursor pagination |
| GET | `/api/v1/organizations/{organization_id}` | Return organization details, chain projection and initialization progress |
| POST | `/api/v1/organizations/{organization_id}/initialization-submissions` | Record an idempotent transaction attempt and enqueue reconciliation |

The [typed TypeScript API client](clients/api/payout-api.ts) provides the request and response contracts used by the onboarding scripts.

### Engineering decisions and reliability

| Concern | Implementation |
| --- | --- |
| Authentication | Expiring, single-use Ed25519 wallet challenges. Row locking makes challenge consumption and session creation atomic. Only a SHA-256 digest of the bearer token is stored. [Code](backend/src/auth.rs) |
| Authorization and data access | Draft and provisioning access belongs to the bootstrap owner. Active organization access is based on finalized membership and the current authorized wallet. Reads are deployment-scoped and paginated. [Code](backend/src/organizations.rs) |
| Database integrity | Versioned PostgreSQL migrations enforce relational invariants. A partial unique index permits at most one owner per organization, including under concurrent writes. [Migrations](migrations/) |
| Idempotent submissions | Recording a transaction attempt, transitioning organization and owner status, and enqueuing a job occur in one database transaction. Repeating an identical submission returns its existing result while conflicting keys are rejected. [Code](backend/src/organization_initialization.rs) |
| Concurrent job processing | Workers claim due jobs using `FOR UPDATE SKIP LOCKED`. Claims run in short transactions. A lease and monotonically increasing attempt number fence stale workers from recording outcomes after a newer worker takes over. Retries, deferred jobs, expired leases and dead-letter states have explicit handling. [Code](backend/src/jobs.rs) |
| External system uncertainty | The reconciliation logic uses typed Solana RPC responses to distinguish pending, confirmed, finalized, failed, expired and inconclusive outcomes. Confirmed evidence is preserved if a subsequent lookup is temporarily missing. The worker validates finalized transaction instructions, signers and expected accounts before settlement. [Processor](backend/src/reconciliation_worker.rs) · [Settlement](backend/src/reconciliation.rs) |
| Worker operations | The standalone Tokio worker polls continuously, verifies its dependencies and cluster at startup, recovers expired leases in bounded batches, backs off on infrastructure failures, emits structured job logs and drains an in-flight job on shutdown. [Runtime](backend/src/worker_runtime.rs) |
| Query efficiency | The organization-detail endpoint now retrieves its authorized read model in a single SQL statement instead of three database reads, preserving access rules and response shape. [Implementation and regression tests](https://github.com/bwaj95/solana-payout-platform/commit/9582a6b5f07171a3af2e7a5e796950428c670e3e) |

### Implemented end-to-end backend workflow

1. Authenticate a wallet by signing a server-generated challenge.
2. Create the organization and owner records in PostgreSQL as drafts.
3. Build and submit the initialization transaction from a TypeScript client. Save the attempt's identity before broadcasting so submission reporting can be resumed.
4. Record the transaction signature and idempotency key through the API. The database transaction creates the reconciliation job and marks the organization as provisioning.
5. The worker claims the job, reconciles the external transaction and validates the finalized program accounts. It atomically records the result and activates the organization and owner only after successful validation.
6. Retrieve the organization through the authenticated API and verify the finalized projection and lifecycle status.

The Devnet integration scripts are [organization onboarding](scripts/devnet-organization-onboarding.ts) and [resumable initialization](scripts/devnet-initialize-organization.ts).

### Backend test coverage

The backend includes unit tests, PostgreSQL integration tests, HTTP handler tests and deterministic RPC fixtures. Representative suites:

| Suite | Scenarios covered |
| --- | --- |
| [Organization API reads](backend/tests/test_organization_reads.rs) | Authentication failures, cross-organization authorization, wallet rotation, inactive membership, cursor bounds, deployment isolation, optional chain data and latest job selection |
| [Job queue](backend/tests/test_jobs.rs) | Concurrent claims, single ownership, retry exhaustion, lease recovery, deferred scheduling and stale-worker fencing |
| [Reconciliation](backend/tests/test_reconciliation_settlement.rs) | Atomic state transitions, rollback, finalized success and failure, stale data, uncertain outcomes and deterministic RPC processing |
| [TypeScript transaction builder](clients/solana/tests/initialize-organization.test.ts) | Organization-initialization transaction construction |

The Anchor/LiteSVM suite below covers the on-chain program separately.

## Current implementation status

| Component | Status |
| --- | --- |
| Rust API and wallet authentication | Implemented |
| Organization creation, authorization, pagination and detail reads | Implemented |
| PostgreSQL-backed idempotent submissions and job queue | Implemented |
| Finalized reconciliation processor and standalone worker | Implemented |
| Authenticated organization onboarding and resumable initialization | Integrated with Devnet scripts |
| Anchor public SPL payout rail | Deployed and working on Devnet |
| Two-of-two governed payment flow | Demonstrated end-to-end |
| Anchor integration suite | 132 passing tests documented below |
| APIs for members, recipients, vaults, policies, payments and approvals | Planned next phase |
| Hosted backend and web dashboard | Planned next phase |
| MagicBlock private settlement rail | Experimental integration in progress |

## Devnet deployment

| Item                   | Value                                                                                                                                                   |
| ---------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Network                | Solana Devnet                                                                                                                                           |
| Program ID             | `5SWH7YmBC7Tiri1MQLDbnWc1yTn3QqYBC1g9H3mZgbhv`                                                                                                          |
| Program Explorer       | [View deployed program](https://explorer.solana.com/address/5SWH7YmBC7Tiri1MQLDbnWc1yTn3QqYBC1g9H3mZgbhv?cluster=devnet)                                |
| Deployment transaction | [rTaA7y...2k8ts](https://explorer.solana.com/tx/rTaA7yUGYv8fwZUV5JWD3joeGpCcDLFY1TAfHWqR4u4y7JdnujY9XdHss3gAiDaNWbeB7REis3kHF1FfZd2k8ts?cluster=devnet) |
| End-to-end execution   | [37i5gB...JtdU](https://explorer.solana.com/tx/37i5gBNoWZDRL812VqFkjhcLz4f4qSW4vSHxuo9NctTNS3kaK5psm2L9cSEVoHQWeENcpSs3C3ZU5R4CePugJtdU?cluster=devnet) |
| Verified payment PDA   | `7vhh2CoWvCT2zhsR6AsyUAgh1FFHueAGLiGsfLRjJUQe`                                                                                                          |

The devnet end-to-end script created a fresh organization, two approvers, an executor, a demo SPL mint and vault, a recipient, a two-of-two policy, and a payment. The second approval reserved the funds atomically; execution transferred 2.5 demo tokens and verified the final `Paid` and `Consumed` states with zero remaining reservation.

![Successful devnet end-to-end payout](docs/devnet-e2e-success.png)

## Anchor test evidence

The deterministic Rust integration suite contains **132 passing tests** across 12 instruction-focused test files. It runs against LiteSVM and covers happy paths, authorization failures, cross-organization substitution, malformed policy and approval witnesses, state-transition safety, reservation accounting, wallet rotation, cancellation, pausing, execution, and vault withdrawals.

The live devnet scripts separately prove that the deployed binary can be invoked and that the complete governed payout flow succeeds on the public network.

![All 132 Rust integration tests passing](docs/all-tests-passing.png)

## Problem and solution

Business payouts require more than a token transfer. A company needs to know who prepared a payment, which policy governed it, who approved it, whether enough funds remain available, which recipient wallet was authorized, and whether a payment can be safely cancelled or executed.

This program models those controls directly on-chain:

- organization-scoped membership and role-based permissions;
- immutable, versioned approval policies;
- approvals bound to exact payment terms and authorization revisions;
- vault reservation accounting before execution;
- recipient wallet rotation with revision invalidation;
- scheduled execution, cancellation, emergency pause, and safe withdrawal;
- events for indexing and audit trails.

## Architecture

![Solana Payout Platform architecture](docs/architecture-overview.svg)

The TypeScript client derives every required PDA and submits explicitly named accounts. Anchor validates declared accounts, while the handlers independently validate dynamic policy and approval witness accounts. The vault PDA owns its canonical token account and signs the final `TransferChecked` CPI with program-derived signer seeds.

### Payment lifecycle

Each state box below shows the two independent state fields stored in the Payment account: `PaymentState` describes the payment's business lifecycle, while `ReservationState` describes what happened to its reserved vault funds.

![Payment and reservation state lifecycle](docs/payment-lifecycle.svg)

Approval and reservation happen atomically when the threshold becomes visible. If the vault lacks available funds, approvals remain recorded and the payment moves to `AwaitingFunds`; an authorized finalizer can retry reservation after funding. Execution consumes the reservation and payment state in the same transaction as the SPL transfer.

## PDA account model

![Solana Payout Platform Accounts](docs/Solana-Payout-Platform-Accounts.png)

All business state is namespaced by the organization PDA.

| Account               | PDA seeds                                                                                 | Purpose                                                                   |
| --------------------- | ----------------------------------------------------------------------------------------- | ------------------------------------------------------------------------- |
| Organization          | `organization`, creator, organization ID                                                  | Root configuration, owner member, pause state                             |
| Member                | `member`, organization, member ID                                                         | Authorized wallet, authorization revision, roles, active state            |
| MemberWallet          | `member_wallet`, organization, authorized wallet                                          | Prevents one wallet from representing multiple members in an organization |
| VaultState            | `vault`, organization, vault ID                                                           | SPL asset, aggregate reservation, active state                            |
| Recipient             | `recipient`, organization, recipient ID                                                   | Current destination wallet and wallet revision                            |
| ApprovalPolicyVersion | `policy`, organization, policy ID, version                                                | Immutable eligible-member set and threshold                               |
| Payment               | `payment`, organization, payment ID                                                       | Frozen payout terms and payment/reservation states                        |
| Approval              | `approval`, organization, payment ID, payment revision, member ID, authorization revision | One member's approval of one exact payment revision                       |

The SPL vault account is the canonical associated token account whose authority is the `VaultState` PDA. Recipient token accounts must also be canonical ATAs for the configured mint and current destination wallet.

## Roles and authorization

Roles are stored as a `u16` bitmask, allowing a member to hold multiple responsibilities:

| Role     | Current responsibility                                                                                        |
| -------- | ------------------------------------------------------------------------------------------------------------- |
| Owner    | Organization ownership identity; assigned only during initialization                                          |
| Admin    | Member, policy, vault, recipient, payment, pause, cancellation, and withdrawal administration where permitted |
| Preparer | Recipient registration and payment creation                                                                   |
| Approver | Payment approval when also listed in the exact policy version                                                 |
| Executor | Finalization and execution of approved payments                                                               |
| Treasury | Withdrawal of unreserved vault funds                                                                          |
| Finance  | Reserved in the current model for later finance workflows                                                     |

Permission is never based on a role bit alone. The supplied Member must be the canonical organization member PDA, be active, contain the required role, and store the transaction signer's wallet. Policy membership is checked separately for approvers.

## Security properties

- **Canonical identity:** PDA seeds, stored bumps, ownership, and organization relationships prevent account substitution.
- **Wallet uniqueness:** `MemberWallet` acts as an organization-scoped wallet index and is created atomically with the Member account.
- **Exact-term approvals:** a domain-separated SHA-256 hash binds organization, payment and recipient revisions, destination, vault, mint, amount, policy, settlement rail, and execution time.
- **Revision invalidation:** payment revisions, member authorization revisions, and recipient wallet revisions prevent stale authority or destination data from being reused.
- **Untrusted witness validation:** every Approval and Member pair supplied through `remaining_accounts` is re-derived, deserialized, relationship-checked, deduplicated, and checked for current validity.
- **Reservation invariant:** approved obligations increase `reserved_total`; execution and cancellation decrease only the affected payment's amount using checked arithmetic.
- **Safe withdrawals:** withdrawals are limited to `vault_balance - reserved_total`, preserving funds committed to approved payments.
- **Atomic settlement:** token transfer, reservation consumption, and payment-state transition succeed or roll back together.
- **Explicit stopping controls:** organization pause blocks risk-increasing operations and execution, while cancellation remains available to release a held reservation.
- **Immutable approval policy:** each payment references one exact policy-version PDA rather than mutable organization-wide policy data.

## Program instructions

| Instruction                 | Authorized actor  | Result                                                                 |
| --------------------------- | ----------------- | ---------------------------------------------------------------------- |
| `initialize_organization`   | Creator           | Atomically creates the organization, owner Member, and wallet index    |
| `create_member`             | Admin             | Creates a role-bearing Member and unique wallet index                  |
| `create_policy_version`     | Admin             | Creates an immutable threshold policy from validated approver Members  |
| `initialize_vault`          | Admin             | Creates an SPL VaultState and its canonical vault ATA                  |
| `register_recipient`        | Admin or Preparer | Registers a destination wallet verified against its canonical ATA      |
| `create_payment`            | Admin or Preparer | Freezes payout terms and creates a pending payment                     |
| `approve_payment`           | Eligible Approver | Records an approval and attempts atomic threshold reservation          |
| `finalize_payment_approval` | Admin or Executor | Revalidates approval witnesses and retries reservation                 |
| `execute_spl_payment`       | Executor          | Transfers tokens and atomically consumes payment and reservation state |
| `cancel_payment`            | Admin             | Cancels a live payment and releases its reservation when held          |
| `rotate_recipient_wallet`   | Admin or Preparer | Replaces the recipient destination and increments its revision         |
| `set_organization_paused`   | Admin             | Activates or clears the organization's emergency stop                  |
| `withdraw_spl_vault_funds`  | Admin or Treasury | Withdraws only liquidity not committed to reservations                 |

## Anchor test coverage

| Test file                          |   Tests | Main coverage                                               |
| ---------------------------------- | ------: | ----------------------------------------------------------- |
| `test_initialize_organization.rs`  |       3 | Atomic initialization, duplicates, rollback                 |
| `test_create_member.rs`            |       7 | Admin authorization, roles, wallet uniqueness               |
| `test_initialize_vault.rs`         |       7 | Vault creation, mint and organization isolation             |
| `test_register_recipient.rs`       |      10 | Identity validation, canonical ATA, authorization           |
| `test_rotate_recipient_wallet.rs`  |      13 | Rotation, recovery, revision invalidation                   |
| `test_create_policy_version.rs`    |       6 | Thresholds, eligible members, immutability                  |
| `test_create_payment.rs`           |      22 | Cross-account relationships, terms, roles, invalid state    |
| `test_approve_payment.rs`          |      19 | Witness validation, threshold, reservation, stale approvals |
| `test_execute_spl_payment.rs`      |      10 | Scheduling, role gates, transfer, replay protection         |
| `test_cancel_payment.rs`           |      12 | State matrix and precise reservation release                |
| `test_set_organization_paused.rs`  |       7 | Emergency pause authorization and behavior                  |
| `test_withdraw_spl_vault_funds.rs` |      16 | Unreserved-balance invariant and destination safety         |
| **Total**                          | **132** | **Happy paths and adversarial cases**                       |

## Run locally

### Tested toolchain

- Rust `1.98.0`
- Solana CLI `3.1.10`
- Anchor CLI `1.0.2`
- Node.js `24.20.0`
- pnpm `11.24.0`

### Install and verify

```bash
pnpm install
anchor build
cargo test -p solana-payout-platform
pnpm exec tsc --noEmit
```

The Anchor tests use LiteSVM and do not require a local validator.

### Run the Rust backend

Install Docker Compose and the SQLx CLI with PostgreSQL support. From the repository root, create `.env` from [the example](.env.example) if it does not already exist, and set the local database credentials and Solana RPC configuration.

```bash
docker compose --env-file .env -f infrastructure/compose.yaml up -d --wait
sqlx migrate run --source migrations
```

The repository includes SQLx offline query metadata. Start the API and worker in separate terminals from the repository root:

```bash
SQLX_OFFLINE=true cargo run -p payout-backend --bin api
```

```bash
SQLX_OFFLINE=true cargo run -p payout-backend --bin reconciliation_worker
```

Check that the API and database are available:

```bash
curl http://127.0.0.1:8080/health
curl http://127.0.0.1:8080/ready
```

Run the backend tests against a migrated development PostgreSQL instance with a database role that can create the SQLx test databases. Stop any running worker using that database before exercising the queue tests.

```bash
SQLX_OFFLINE=true cargo test -p payout-backend
```

The PostgreSQL integration tests require `DATABASE_URL`. Set it to the local development database in `.env` or export it in your shell before running the tests. See [the example environment configuration](.env.example) for the expected variables.

### Run the devnet checks

Configure a funded devnet wallet at `~/.config/solana/id.json`, then run:

```bash
solana config set --url devnet
solana balance

pnpm devnet:smoke
pnpm devnet:e2e
```

`devnet:smoke` verifies program executability and organization initialization. `devnet:e2e` creates isolated demo state and a new demo SPL mint, then executes and verifies the full payout lifecycle. It does not use real USDC or mainnet assets.

## Repository structure

```text
programs/solana-payout-platform/
├── src/instructions/       # Anchor validation and instruction handlers
├── src/state.rs            # PDA accounts and payment state machines
├── src/events.rs           # Audit and indexing events
└── tests/                  # 132 LiteSVM integration tests

backend/
├── src/bin/api.rs          # HTTP server entry point
├── src/bin/reconciliation_worker.rs
├── src/auth.rs             # Wallet challenges, signature verification and sessions
├── src/organizations.rs    # Organization-scoped HTTP APIs and read models
├── src/organization_initialization.rs # Idempotent submission endpoint
├── src/jobs.rs             # PostgreSQL job queue, leases, fencing and recovery
├── src/solana_rpc.rs       # Typed Solana JSON-RPC client
├── src/transaction_validation.rs
├── src/account_validation.rs
├── src/reconciliation.rs   # Atomic reconciliation settlement
├── src/reconciliation_worker.rs # Reconciliation processor
├── src/worker_runtime.rs   # Continuous polling, lease recovery and shutdown
└── tests/                  # HTTP, PostgreSQL, concurrency and reconciliation tests

clients/api/                # Typed HTTP API client
clients/solana/             # IDL, program construction and PDA helpers
migrations/                 # Versioned PostgreSQL schema
infrastructure/             # Local PostgreSQL Docker Compose setup
scripts/                    # Authentication and live devnet flows
docs/                       # Architecture diagrams and test evidence
.sqlx/                      # Offline SQLx compile-time query metadata
```

## Current scope and next phase

The authenticated organization lifecycle and standalone reconciliation worker form the backend foundation. The public settlement rail is already deployed on Devnet. The next steps are to:

1. complete the APIs and reconciliation workflows for members, recipients, vaults, policies, payments and approvals;
2. build the wallet-connected web dashboard;
3. deploy the API, PostgreSQL database, worker and frontend;
4. integrate MagicBlock Private Ephemeral Rollups as a private SPL settlement rail and reconcile outcomes without exposing sensitive payout data.

The private-settlement research and its currently reproducible PER integration issue are documented in the [three-recipient privacy lab](https://github.com/bwaj95/three-recipient-privacy-lab).

## Demo

[Watch the governed devnet payout demonstration](https://www.youtube.com/watch?v=Fo1eSrDH8zQ)

The demonstration creates an organization, two approvers, an executor, an SPL vault, a recipient, and a two-of-two approval policy. It then prepares a payment, records both approvals, reserves the funds, executes the transfer, and verifies the final `Paid` and `Consumed` states.