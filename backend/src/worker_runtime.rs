use std::{process, time::Duration};

use sqlx::{PgPool, postgres::PgPoolOptions};
use thiserror::Error;
use tokio::{sync::watch, time::Instant};
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use crate::{
    WorkerConfig,
    domain::RECONCILE_TRANSACTION_SUBMISSION_JOB,
    jobs::{
        ClaimedJob, JobFailureDisposition, JobQueueError, LeaseRecoverySummary, claim_next_job,
        record_job_failure, recover_expired_job_leases,
    },
    reconciliation_worker::{
        InitializeOrganizationProcessingError, InitializeOrganizationProcessingResult,
        process_claimed_initialize_organization_job,
    },
    solana_rpc::{SolanaRpcClient, SolanaRpcError},
};

const MAINNET_GENESIS_HASH: &str = "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d";

const DEVNET_GENESIS_HASH: &str = "EtWTRABZaYq6iMfeYKouRu166VU2xqa1wcaWoxPkrZBG";

const TESTNET_GENESIS_HASH: &str = "4uhcVJyU9pJkvQyS88uRDiswHXSCkY3zQawwpjk2NsNY";

fn expected_genesis_hash(cluster: &str) -> Option<&'static str> {
    match cluster {
        "mainnet-beta" => Some(MAINNET_GENESIS_HASH),
        "devnet" => Some(DEVNET_GENESIS_HASH),
        "testnet" => Some(TESTNET_GENESIS_HASH),

        "localnet" => None,

        _ => None,
    }
}

async fn wait_or_shutdown(shutdown: &mut watch::Receiver<bool>, delay: Duration) -> bool {
    if *shutdown.borrow() {
        return true;
    }

    tokio::select! {
        _ = tokio::time::sleep(delay) => false,

        result = shutdown.changed() => {
            match result {
                Ok(()) => return true,
                Err(_) => return false,
            }
        }
    }
}

struct WorkerRuntime {
    config: WorkerConfig,
    database: PgPool,
    rpc: SolanaRpcClient,
    worker_id: String,
}

#[derive(Debug)]
enum WorkerCycleResult {
    Idle,

    /*
     * The processor successfully settled the job. The result tells us
     * whether it was deferred, expired, failed on-chain or finalized
     * successfully.
     */
    Processed {
        job_id: i64,
        result: InitializeOrganizationProcessingResult,
    },

    /*
     * The worker encountered an operational failure and successfully
     * requeued or dead-lettered the job.
     */
    ProcessingFailure {
        job_id: i64,
        disposition: JobFailureDisposition,
    },

    LeaseLost {
        job_id: i64,
    },
}

#[derive(Debug, Error)]
pub enum WorkerRuntimeError {
    #[error(transparent)]
    Database(#[from] sqlx::Error),

    #[error(transparent)]
    Rpc(#[from] SolanaRpcError),

    #[error(transparent)]
    JobQueue(#[from] JobQueueError),

    #[error(
        "configured Solana cluster {configured_cluster} expected genesis hash \
         {expected_genesis_hash}, but the RPC returned {actual_genesis_hash}"
    )]
    ClusterMismatch {
        configured_cluster: String,
        expected_genesis_hash: &'static str,
        actual_genesis_hash: String,
    },
}

impl WorkerRuntime {
    /*
     * Construct the infrastructure owned by this worker process.
     *
     * Construction and readiness validation are kept separate:
     * - initialize creates the dependencies;
     * - verify_dependencies proves that they work and point to the
     *   expected environment.
     */

    async fn initialize(config: WorkerConfig) -> Result<Self, WorkerRuntimeError> {
        let database = PgPoolOptions::new()
            .max_connections(config.database_max_connections)
            .acquire_timeout(Duration::from_secs(5))
            .connect(&config.database_url)
            .await?;

        let rpc = SolanaRpcClient::new(&config.solana_rpc_url, config.rpc_timeout)?;

        let worker_id = format!(
            "reconcile-transaction-submission:{}:{}",
            process::id(),
            Uuid::new_v4()
        );

        Ok(Self {
            config,
            database,
            rpc,
            worker_id,
        })
    }

    async fn verify_dependencies(&self) -> Result<(), WorkerRuntimeError> {
        /*
         * Connecting the pool proves that PostgreSQL accepted a
         * connection. SELECT 1 additionally proves that a connection can
         * be acquired and a query can be executed.
         */
        let database_check = sqlx::query_scalar::<_, i32>("SELECT 1")
            .fetch_one(&self.database)
            .await?;
        assert_eq!(database_check, 1);

        let actual_genesis_hash = self.rpc.get_genesis_hash().await?;

        if let Some(expected_genesis_hash) = expected_genesis_hash(&self.config.solana_cluster)
            && actual_genesis_hash != expected_genesis_hash
        {
            return Err(WorkerRuntimeError::ClusterMismatch {
                configured_cluster: self.config.solana_cluster.clone(),
                expected_genesis_hash,
                actual_genesis_hash,
            });
        }

        info!(
            worker_id = %self.worker_id,
            cluster = %self.config.solana_cluster,
            genesis_hash = %actual_genesis_hash,
            "worker dependencies verified"
        );

        Ok(())
    }

    async fn claim_one_job(
        &self,
        job_type: &'static str,
    ) -> Result<Option<ClaimedJob>, WorkerRuntimeError> {
        let mut transaction = self.database.begin().await?;

        let claimed_job = claim_next_job(
            &mut *transaction,
            &self.worker_id,
            job_type,
            self.config.lease_seconds,
        )
        .await?;

        transaction.commit().await?;

        Ok(claimed_job)
    }

    async fn record_processing_failure(
        &self,
        claimed_job: &ClaimedJob,
        processing_error: &InitializeOrganizationProcessingError,
    ) -> Result<JobFailureDisposition, JobQueueError> {
        let mut transaction = self
            .database
            .begin()
            .await
            .map_err(JobQueueError::Database)?;

        let error_message = processing_error.to_string();

        let disposition = record_job_failure(
            &mut *transaction,
            claimed_job,
            self.config.retry_delay_seconds,
            &error_message,
        )
        .await?;

        transaction
            .commit()
            .await
            .map_err(JobQueueError::Database)?;

        Ok(disposition)
    }

    /*
     * Execute one complete worker cycle:
     *
     * 1. Claim at most one eligible job in a short transaction.
     * 2. Return Idle when no job is available.
     * 3. Process the claimed job without holding the claim transaction.
     * 4. Record operational failure when this process still owns the lease.
     * 5. Perform no stale write after lease loss.
     */
    async fn run_one_cycle(
        &self,
        job_type: &'static str,
    ) -> Result<WorkerCycleResult, WorkerRuntimeError> {
        let claimed_job = self.claim_one_job(&job_type).await?;

        let Some(claimed_job) = claimed_job else {
            debug!(
                worker_id = %self.worker_id,
                job_type = job_type,
                "no eligible job available"
            );

            return Ok(WorkerCycleResult::Idle);
        };

        info!(
            worker_id = %self.worker_id,
            job_id = claimed_job.job_id,
            submission_id = ?claimed_job.submission_id,
            attempt = claimed_job.attempts,
            max_attempts = claimed_job.max_attempts,
            "reconciliation job claimed"
        );

        let processing_result = process_claimed_initialize_organization_job(
            &self.database,
            &self.rpc,
            &self.config.solana_cluster,
            &self.config.solana_program_id,
            &claimed_job,
            self.config.defer_seconds,
        )
        .await;

        match processing_result {
            Ok(result) => {
                info!(
                    worker_id = %self.worker_id,
                    job_id = claimed_job.job_id,
                    result = ?result,
                    "reconciliation job processed"
                );

                return Ok(WorkerCycleResult::Processed {
                    job_id: claimed_job.job_id,
                    result,
                });
            }

            Err(processing_error) if processing_error.is_lease_lost() => {
                warn!(
                    worker_id = %self.worker_id,
                    job_id = claimed_job.job_id,
                    attempt = claimed_job.attempts,
                    error = %processing_error,
                    "job lease was lost during processing"
                );

                Ok(WorkerCycleResult::LeaseLost {
                    job_id: claimed_job.job_id,
                })
            }

            Err(processing_error) => {
                match self
                    .record_processing_failure(&claimed_job, &processing_error)
                    .await
                {
                    Ok(disposition) => {
                        warn!(
                        worker_id = %self.worker_id,
                        job_id = claimed_job.job_id,
                        attempt = claimed_job.attempts,
                        disposition = ?disposition,
                        error = %processing_error,
                        "reconciliation processing failed"
                        );

                        Ok(WorkerCycleResult::ProcessingFailure {
                            job_id: claimed_job.job_id,
                            disposition,
                        })
                    }

                    /*
                     * The lease may have expired after the processing error
                     * but before record_job_failure reached PostgreSQL.
                     */
                    Err(JobQueueError::LeaseLost { .. }) => {
                        warn!(
                            worker_id = %self.worker_id,
                            job_id = claimed_job.job_id,
                            attempt = claimed_job.attempts,
                            processing_error = %processing_error,
                            "processing failed, but lease was lost before failure could be recorded"
                        );

                        Ok(WorkerCycleResult::LeaseLost {
                            job_id: claimed_job.job_id,
                        })
                    }

                    /*
                     * A different queue/database error means the runtime could
                     * not safely complete this cycle. The logical lease remains
                     * the fallback and may later be recovered.
                     */
                    Err(job_queue_error) => Err(WorkerRuntimeError::JobQueue(job_queue_error)),
                }
            }
        }
    }

    async fn run_loop(
        &self,
        job_type: &'static str,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<(), WorkerRuntimeError> {
        let mut next_recovery_at = Instant::now();

        loop {
            /*
             * If shutdown arrived during the previous job, that job has now
             * finished and the loop exits here.
             *
             * Prevent the loop from claiming new job.
             */
            if *shutdown.borrow() {
                break;
            }

            if Instant::now() >= next_recovery_at {
                next_recovery_at = Instant::now() + self.config.recovery_interval;

                match self.recover_expired_leases().await {
                    Ok(summary) => {
                        let recovered_count = summary.requeued + summary.dead;

                        if recovered_count > 0 {
                            info!(
                                worker_id = %self.worker_id,
                                recovered = recovered_count,
                                requeued = summary.requeued,
                                dead = summary.dead,
                                "expired job leases recovered"
                            );
                        } else {
                            debug!(
                                worker_id = %self.worker_id,
                                "no expired job leases found"
                            );
                        }
                    }

                    Err(recovery_error) => {
                        error!(
                            worker_id = %self.worker_id,
                            error = %recovery_error,
                            "expired lease recovery failed"
                        );

                        // backoff due to infra error. shutdown if signal arrives.
                        if wait_or_shutdown(&mut shutdown, self.config.error_backoff).await {
                            break;
                        }
                    }
                }

                // in result case, checking shutdown before proceeding to claim the job.
                if *shutdown.borrow() {
                    break;
                }
            }

            match self.run_one_cycle(job_type).await {
                Ok(WorkerCycleResult::Idle) => {
                    if wait_or_shutdown(&mut shutdown, self.config.poll_interval).await {
                        break;
                    }
                }

                Ok(WorkerCycleResult::Processed { job_id, result }) => {
                    info!(
                        worker_id = %self.worker_id,
                        job_id,
                        result = ?result,
                        "worker cycle processed a job"
                    );
                }

                Ok(WorkerCycleResult::ProcessingFailure {
                    job_id,
                    disposition,
                }) => {
                    warn!(
                        worker_id = %self.worker_id,
                        job_id,
                        disposition = ?disposition,
                        "worker cycle recorded a processing failure"
                    );
                }

                Ok(WorkerCycleResult::LeaseLost { job_id }) => {
                    warn!(
                        worker_id = %self.worker_id,
                        job_id,
                        "worker cycle lost its job lease"
                    );
                }

                /*
                 * The runtime could not safely complete its coordination
                 * work, for example because PostgreSQL was unavailable.
                 *
                 * Wait before trying again to prevent a hot error loop.
                 */
                Err(runtime_error) => {
                    error!(
                        worker_id = %self.worker_id,
                        error = %runtime_error,
                        "worker cycle failed"
                    );

                    if wait_or_shutdown(&mut shutdown, self.config.error_backoff).await {
                        break;
                    }
                }
            }
        }

        Ok(())
    }

    async fn recover_expired_leases(&self) -> Result<LeaseRecoverySummary, WorkerRuntimeError> {
        let mut transaction = self.database.begin().await?;

        let summary = recover_expired_job_leases(
            &mut *transaction,
            self.config.recovery_batch_size,
            self.config.retry_delay_seconds,
        )
        .await?;

        transaction.commit().await?;

        Ok(summary)
    }
}

pub async fn run(config: WorkerConfig) -> Result<(), WorkerRuntimeError> {
    let runtime = WorkerRuntime::initialize(config).await?;

    runtime.verify_dependencies().await?;

    info!(
        worker_id = %runtime.worker_id,
        cluster = %runtime.config.solana_cluster,
        program_id = %runtime.config.solana_program_id,
        "reconciliation worker is ready"
    );

    /*
     * The watch channel stores the latest shutdown state:
     *
     * false = continue processing
     * true  = stop after the current cycle
     */
    let (shutdown_sender, shutdown_receiver) = watch::channel(false);

    /*
     * This independent Tokio task waits for Ctrl+C.
     *
     * Because it runs independently, it can record shutdown while the
     * main worker task is waiting on Solana RPC. It does not cancel that
     * RPC processing; it only changes the shared shutdown state.
     */
    let shutdown_worker_id = runtime.worker_id.clone();

    let shutdown_listener = tokio::spawn(async move {
        match tokio::signal::ctrl_c().await {
            Ok(()) => {
                info!(
                    worker_id = %shutdown_worker_id,
                    "worker shutdown requested"
                );
            }

            Err(signal_error) => {
                error!(
                    worker_id = %shutdown_worker_id,
                    error = %signal_error,
                    "failed to listen for worker shutdown signal"
                );
            }
        }

        /*
         * Even if signal listening fails, request a safe shutdown.
         *
         * send() can fail only when every receiver has already been
         * dropped, which means the worker loop has already ended.
         *
         * Only shutdown_sender is moved into the spawned task.
         * listener task owns shutdown_sender.
         * worker loop owns shutdown_receiver
         */
        let _ = shutdown_sender.send(true);
    });

    let loop_result = runtime
        .run_loop(RECONCILE_TRANSACTION_SUBMISSION_JOB, shutdown_receiver)
        .await?;

    /*
     * The loop normally ends after the listener has sent true, so this
     * task should already be complete. abort() is also safe if the loop
     * ended for some unexpected future reason.
     */
    shutdown_listener.abort();

    /*
     * Awaiting an aborted or completed task releases its task resources.
     * We do not surface its JoinError here because signal-specific
     * failures were already logged inside the listener.
     */
    let _ = shutdown_listener.await;

    /*
     * Stop accepting new pool work and wait for checked-out database
     * connections to be returned.
     */
    runtime.database.close().await;

    info!(
        worker_id = %runtime.worker_id,
        "reconciliation worker stopped"
    );

    Ok(loop_result)
}
