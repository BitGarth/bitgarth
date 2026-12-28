//! Task scheduling for background jobs.
//!
//! User transaction monitoring eligibility is based on "open user DB" status.
//! An "open user DB" means the user database has been initialized with a valid
//! `UserDbOpenMode` (encrypted with DEK, unencrypted dev, or plaintext test).
//! For encrypted databases, this implies the DEK is available in memory and
//! the database is unlocked.

pub(crate) mod automatic_sync;
mod eligibility_refresh;
mod jobs;
mod paired_jobs;

pub(crate) use jobs::sync::TransactionFetchPolicy;
#[cfg(feature = "server")]
pub(crate) use jobs::sync::approximate_account_unsynced_count;
#[cfg(feature = "server")]
pub(crate) use jobs::sync::integrations::etherscan::map_etherscan_transactions;
#[cfg(feature = "server")]
pub(crate) use jobs::sync::integrations::unfinished_backfill_state;
#[cfg(feature = "server")]
pub(crate) use jobs::sync::run_manual_sync_control;
use paired_jobs::{ClientJobLease, PairedSyncRuns};
#[cfg(any(
    all(not(test), not(feature = "desktop")),
    all(test, not(bitgarth_db_unit_only))
))]
pub(crate) use paired_jobs::{client_sync_status, with_paired_job_authority};

use self::automatic_sync::{
    AutomaticSyncDecision, AutomaticSyncEligibility, AutomaticSyncEnqueueReason,
    AutomaticSyncFreshnessSummary, AutomaticSyncKeepScheduledReason, AutomaticSyncSkipReason,
    automatic_sync_block_state, automatic_sync_decision, automatic_sync_eligibility,
    is_automatic_sync_suppressed, summarize_automatic_sync_freshness,
};
use self::jobs::inactive_user_cleanup::{
    INACTIVE_USER_CLEANUP_INTERVAL, InactiveUserCleanupParams,
};
use self::jobs::price_history::{PriceHistoryReconciliationParams, SharedPriceHistorySummary};
use self::jobs::session_cleanup::{SESSION_CLEANUP_INTERVAL, SessionCleanupParams};
#[cfg(all(test, not(bitgarth_db_unit_only)))]
use self::jobs::sync::{
    UserTransactionMonitorScheduleReason, UserTransactionMonitorScheduleUrgency,
};
use self::jobs::trace_cleanup::{TRACE_CLEANUP_INTERVAL, TraceCleanupParams};
use self::jobs::user_transaction_monitor::{
    USER_TRANSACTION_MONITOR_INTERVAL, UserTransactionMonitorScheduleHint,
};
use crate::auth::session;
use crate::channel::Channel;
use crate::db::{
    list_open_user_db_users, load_account_ids_with_pending_txs, load_account_sync_snapshots,
};
use crate::models::UserId;
use crate::transactions::{
    SyncIntegrationId, TransactionSyncEvent, TransactionSyncRunId, TransactionSyncScope,
};
use dioxus::logger::tracing;
use jiff::Timestamp;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock, RwLock};
use std::thread;
use std::time::Instant as StdInstant;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::time::{Duration, Instant, MissedTickBehavior};

pub(crate) use self::jobs::price_history::PriceHistoryReconciliationReason;
pub(crate) use self::jobs::raw_ingestion_executor;
pub(crate) use self::jobs::user_transaction_monitor::UserTransactionMonitorError;
pub(crate) use self::jobs::user_transaction_monitor::UserTransactionMonitorParams;

const MANAGER_CHANNEL_CAPACITY: usize = 256;
const MANAGER_LOOP_TICK: Duration = Duration::from_secs(1);
const USER_SYNC_EVENT_CHANNEL_CAPACITY: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum JobId {
    SessionCleanup,
    TraceCleanup,
    InactiveUserCleanup,
    UserTransactionMonitor,
    PriceHistoryReconciliation,
    SharedPriceHistory,
}

impl std::fmt::Display for JobId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JobId::SessionCleanup => write!(f, "SessionCleanup"),
            JobId::TraceCleanup => write!(f, "TraceCleanup"),
            JobId::InactiveUserCleanup => write!(f, "InactiveUserCleanup"),
            JobId::UserTransactionMonitor => write!(f, "UserTransactionMonitor"),
            JobId::SharedPriceHistory => write!(f, "SharedPriceHistory"),
            JobId::PriceHistoryReconciliation => write!(f, "PriceHistoryReconciliation"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum JobKey {
    App { job_id: JobId },
    User { job_id: JobId, user_id: UserId },
}

impl JobKey {
    const fn app(job_id: JobId) -> Self {
        JobKey::App { job_id }
    }

    const fn job_id(self) -> JobId {
        match self {
            JobKey::App { job_id } => job_id,
            JobKey::User { job_id, .. } => job_id,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TriggerSource {
    Schedule,
    ManualInternal,
    AutoAdd,
    AutoUpgrade,
    AutoSessionRestore,
    AutoFreshness,
}

impl std::fmt::Display for TriggerSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TriggerSource::Schedule => write!(f, "Schedule"),
            TriggerSource::ManualInternal => write!(f, "ManualInternal"),
            TriggerSource::AutoAdd => write!(f, "AutoAdd"),
            TriggerSource::AutoUpgrade => write!(f, "AutoUpgrade"),
            TriggerSource::AutoSessionRestore => write!(f, "AutoSessionRestore"),
            TriggerSource::AutoFreshness => write!(f, "AutoFreshness"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TriggerParams {
    SessionCleanup(SessionCleanupParams),
    TraceCleanup(TraceCleanupParams),
    InactiveUserCleanup(InactiveUserCleanupParams),
    UserTransactionMonitor(UserTransactionMonitorParams),
    PriceHistoryReconciliation(PriceHistoryReconciliationParams),
    SharedPriceHistory,
}

impl TriggerParams {
    fn for_scheduled_job(job_id: JobId) -> Self {
        match job_id {
            JobId::SessionCleanup => TriggerParams::SessionCleanup(SessionCleanupParams),
            JobId::TraceCleanup => TriggerParams::TraceCleanup(TraceCleanupParams {
                retention: jobs::trace_cleanup::TRACE_RETENTION_HOURS,
            }),
            JobId::InactiveUserCleanup => {
                TriggerParams::InactiveUserCleanup(InactiveUserCleanupParams::default())
            }
            JobId::UserTransactionMonitor => {
                TriggerParams::UserTransactionMonitor(UserTransactionMonitorParams {
                    run_id: TransactionSyncRunId::new(),
                    scope: TransactionSyncScope::User,
                })
            }
            JobId::SharedPriceHistory => TriggerParams::SharedPriceHistory,
            JobId::PriceHistoryReconciliation => {
                unreachable!("price history reconciliation is not scheduled")
            }
        }
    }

    fn matches_job(self, job_id: JobId) -> bool {
        matches!(
            (job_id, self),
            (JobId::SharedPriceHistory, TriggerParams::SharedPriceHistory)
                | (JobId::SessionCleanup, TriggerParams::SessionCleanup(_))
                | (JobId::TraceCleanup, TriggerParams::TraceCleanup(_))
                | (
                    JobId::InactiveUserCleanup,
                    TriggerParams::InactiveUserCleanup(_)
                )
                | (
                    JobId::UserTransactionMonitor,
                    TriggerParams::UserTransactionMonitor(_)
                )
                | (
                    JobId::PriceHistoryReconciliation,
                    TriggerParams::PriceHistoryReconciliation(_)
                )
        )
    }
}

fn transaction_sync_run_id_for_params(params: TriggerParams) -> Option<TransactionSyncRunId> {
    match params {
        TriggerParams::UserTransactionMonitor(params) => Some(params.run_id),
        TriggerParams::SessionCleanup(_)
        | TriggerParams::TraceCleanup(_)
        | TriggerParams::InactiveUserCleanup(_)
        | TriggerParams::SharedPriceHistory
        | TriggerParams::PriceHistoryReconciliation(_) => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TriggerRequest {
    pub(crate) key: JobKey,
    pub(crate) source: TriggerSource,
    pub(crate) params: TriggerParams,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TriggerEnqueueResult {
    AcceptedStarted {
        run_id: Option<TransactionSyncRunId>,
    },
    AcceptedQueued {
        run_id: Option<TransactionSyncRunId>,
    },
    RejectedInvalidKey,
    RejectedShuttingDown,
}

#[derive(Debug)]
pub(crate) enum TaskStartupError {
    StartupLockPoisoned,
    ThreadSpawn(String),
    RuntimeBuild(String),
    StartupSignalReceive(String),
    AlreadyStarted,
}

impl std::fmt::Display for TaskStartupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TaskStartupError::StartupLockPoisoned => {
                write!(f, "Task startup lock was poisoned")
            }
            TaskStartupError::ThreadSpawn(err) => write!(f, "Failed to spawn task thread: {err}"),
            TaskStartupError::RuntimeBuild(err) => {
                write!(f, "Failed to build task runtime: {err}")
            }
            TaskStartupError::StartupSignalReceive(err) => {
                write!(f, "Failed to receive startup signal: {err}")
            }
            TaskStartupError::AlreadyStarted => write!(f, "Task manager was already started"),
        }
    }
}

impl std::error::Error for TaskStartupError {}

#[derive(Clone, Copy, Debug)]
struct JobDefinition {
    interval: Duration,
    scheduled: bool,
}

#[derive(Clone, Copy, Debug)]
struct JobState {
    definition: JobDefinition,
    running: bool,
    pending: Option<TriggerRequest>,
    next_due_at: Instant,
}

#[derive(Clone, Copy, Debug)]
struct TriggerTransition {
    should_start_now: bool,
    running_after: bool,
    pending_after: Option<TriggerRequest>,
    enqueue_result: TriggerEnqueueResult,
}

fn canonicalize_pending_request(request: TriggerRequest) -> TriggerRequest {
    match request.params {
        TriggerParams::UserTransactionMonitor(params) => TriggerRequest {
            params: TriggerParams::UserTransactionMonitor(UserTransactionMonitorParams {
                run_id: params.run_id,
                scope: TransactionSyncScope::User,
            }),
            ..request
        },
        TriggerParams::SessionCleanup(_)
        | TriggerParams::TraceCleanup(_)
        | TriggerParams::InactiveUserCleanup(_)
        | TriggerParams::SharedPriceHistory
        | TriggerParams::PriceHistoryReconciliation(_) => request,
    }
}

fn compute_trigger_transition(
    running: bool,
    pending: Option<TriggerRequest>,
    request: TriggerRequest,
) -> TriggerTransition {
    if running {
        let pending_request = canonicalize_pending_request(pending.unwrap_or(request));
        return TriggerTransition {
            should_start_now: false,
            running_after: true,
            pending_after: Some(pending_request),
            enqueue_result: TriggerEnqueueResult::AcceptedQueued {
                run_id: transaction_sync_run_id_for_params(pending_request.params),
            },
        };
    }

    TriggerTransition {
        should_start_now: true,
        running_after: true,
        pending_after: None,
        enqueue_result: TriggerEnqueueResult::AcceptedStarted {
            run_id: transaction_sync_run_id_for_params(request.params),
        },
    }
}

enum ManagerCommand {
    Enqueue {
        request: TriggerRequest,
        lease: Option<ClientJobLease>,
        result_tx: oneshot::Sender<TriggerEnqueueResult>,
    },
    #[cfg(any(
        all(not(test), not(feature = "desktop")),
        all(test, not(bitgarth_db_unit_only))
    ))]
    ClientSyncStatus {
        user_id: UserId,
        run_id: TransactionSyncRunId,
        reply: oneshot::Sender<Option<paired_jobs::ClientSyncStatus>>,
    },
    JobCompleted(JobCompletion),
    Shutdown {
        result_tx: oneshot::Sender<()>,
    },
}

#[derive(Clone, Debug)]
enum JobReport {
    Summary(String),
    WalletSync(
        Option<UserTransactionMonitorScheduleHint>,
        crate::transactions::AggregateSyncResult,
    ),
    SharedPrices(Result<SharedPriceHistorySummary, SharedPriceHistorySummary>),
}

#[derive(Clone, Debug)]
struct JobCompletion {
    request: TriggerRequest,
    result: Result<JobReport, &'static str>,
    elapsed: Duration,
}

struct TaskManager {
    command_tx: mpsc::Sender<ManagerCommand>,
    command_rx: mpsc::Receiver<ManagerCommand>,
    jobs: HashMap<JobKey, JobState>,
    eligibility_refresh: eligibility_refresh::EligibilityRefresh,
    pending_client_leases: HashMap<JobKey, ClientJobLease>,
    client_runs: PairedSyncRuns,
    shutting_down: bool,
    shutdown_result: Option<oneshot::Sender<()>>,
}

fn users_eligible_for_transaction_monitoring(
    open_user_ids: HashSet<UserId>,
    logged_in_user_ids: HashSet<UserId>,
) -> HashSet<UserId> {
    open_user_ids
        .union(&logged_in_user_ids)
        .copied()
        .filter(|user_id| {
            matches!(
                automatic_sync_eligibility(
                    open_user_ids.contains(user_id),
                    logged_in_user_ids.contains(user_id)
                ),
                AutomaticSyncEligibility::Eligible
            )
        })
        .collect()
}

fn automatic_sync_freshness_summary(
    user_id: UserId,
    now_utc: Timestamp,
) -> Result<AutomaticSyncFreshnessSummary, String> {
    let account_snapshots = load_account_sync_snapshots(user_id)
        .map_err(|err| format!("load_account_sync_snapshots failed: {err}"))?;
    let pending_account_ids = load_account_ids_with_pending_txs(user_id)
        .map_err(|err| format!("load_account_ids_with_pending_txs failed: {err}"))?;
    let unfinished_integrations =
        self::jobs::sync::unfinished_sync_integrations_for_user(user_id, now_utc)
            .map_err(|err| format!("unfinished_sync_integrations_for_user failed: {err}"))?;

    let mut summary =
        summarize_automatic_sync_freshness(now_utc, &account_snapshots, &pending_account_ids);
    summary.add_unfinished_work(&unfinished_integrations);
    Ok(summary)
}

fn automatic_sync_request(user_id: UserId, source: TriggerSource) -> TriggerRequest {
    TriggerRequest {
        key: JobKey::User {
            job_id: JobId::UserTransactionMonitor,
            user_id,
        },
        source,
        params: TriggerParams::UserTransactionMonitor(UserTransactionMonitorParams {
            run_id: TransactionSyncRunId::new(),
            scope: TransactionSyncScope::User,
        }),
    }
}

fn price_history_request(
    user_id: UserId,
    source: TriggerSource,
    reason: PriceHistoryReconciliationReason,
) -> TriggerRequest {
    TriggerRequest {
        key: JobKey::User {
            job_id: JobId::PriceHistoryReconciliation,
            user_id,
        },
        source,
        params: TriggerParams::PriceHistoryReconciliation(PriceHistoryReconciliationParams {
            reason,
        }),
    }
}

fn blocked_integrations_for_summary(
    user_id: UserId,
    summary: &AutomaticSyncFreshnessSummary,
    now: Instant,
) -> HashSet<SyncIntegrationId> {
    if summary.stale_integrations().is_empty() {
        return HashSet::new();
    }

    self::jobs::sync::blocked_integrations_for_user(
        user_id,
        now.into(),
        summary.stale_integrations(),
    )
}

fn automatic_sync_decision_for_user(
    user_id: UserId,
    now: Instant,
    now_utc: Timestamp,
) -> AutomaticSyncDecision {
    if is_automatic_sync_suppressed(crate::sync_control::sync_control_mode()) {
        return AutomaticSyncDecision::Skip {
            reason: AutomaticSyncSkipReason::DisabledBySyncControl,
        };
    }

    let freshness = match automatic_sync_freshness_summary(user_id, now_utc) {
        Ok(summary) => summary,
        Err(_) => {
            tracing::warn!("tasks: failed to inspect automatic sync freshness");
            return AutomaticSyncDecision::KeepScheduled {
                reason: AutomaticSyncKeepScheduledReason::InspectionFailed,
                next_due_in: USER_TRANSACTION_MONITOR_INTERVAL.as_duration(),
            };
        }
    };

    let blocked_integrations = blocked_integrations_for_summary(user_id, &freshness, now);
    let blocked_retry_in = self::jobs::sync::earliest_rate_limit_unblock_for_integrations_public(
        user_id,
        now.into(),
        freshness.stale_integrations(),
    )
    .map(|blocked_until| blocked_until.saturating_duration_since(now.into()));
    let block_state =
        automatic_sync_block_state(&freshness, &blocked_integrations, blocked_retry_in);
    automatic_sync_decision(AutomaticSyncEligibility::Eligible, &freshness, block_state)
}

fn register_scheduled_app_job(
    jobs: &mut HashMap<JobKey, JobState>,
    job_id: JobId,
    interval: Duration,
    first_run_delay: Duration,
    now: Instant,
    now_utc: Timestamp,
) {
    let key = JobKey::app(job_id);
    jobs.insert(
        key,
        JobState {
            definition: JobDefinition {
                interval,
                scheduled: true,
            },
            running: false,
            pending: None,
            next_due_at: now + first_run_delay,
        },
    );
    log_job_registration(key, interval, Some(first_run_delay), now_utc);
}

fn register_static_app_jobs(
    jobs: &mut HashMap<JobKey, JobState>,
    channel: Channel,
    now: Instant,
    now_utc: Timestamp,
) {
    register_scheduled_app_job(
        jobs,
        JobId::SessionCleanup,
        SESSION_CLEANUP_INTERVAL.as_duration(),
        SESSION_CLEANUP_INTERVAL.as_duration(),
        now,
        now_utc,
    );
    register_scheduled_app_job(
        jobs,
        JobId::TraceCleanup,
        TRACE_CLEANUP_INTERVAL.as_duration(),
        TRACE_CLEANUP_INTERVAL.as_duration(),
        now,
        now_utc,
    );

    register_scheduled_app_job(
        jobs,
        JobId::SharedPriceHistory,
        Duration::from_secs(60),
        // Collect right after startup instead of a minute later.
        Duration::ZERO,
        now,
        now_utc,
    );
    if channel == Channel::Hosted {
        register_scheduled_app_job(
            jobs,
            JobId::InactiveUserCleanup,
            INACTIVE_USER_CLEANUP_INTERVAL.as_duration(),
            INACTIVE_USER_CLEANUP_INTERVAL.as_duration(),
            now,
            now_utc,
        );
    }
}

impl TaskManager {
    fn new(
        command_tx: mpsc::Sender<ManagerCommand>,
        command_rx: mpsc::Receiver<ManagerCommand>,
    ) -> Self {
        let now = Instant::now();
        let now_utc = Timestamp::now();
        let mut jobs = HashMap::new();
        register_static_app_jobs(&mut jobs, crate::channel::channel(), now, now_utc);

        Self {
            command_tx,
            command_rx,
            jobs,
            pending_client_leases: HashMap::new(),
            client_runs: PairedSyncRuns::default(),
            eligibility_refresh: eligibility_refresh::EligibilityRefresh::default(),
            shutting_down: false,
            shutdown_result: None,
        }
    }

    async fn run(mut self) {
        tracing::info!("tasks: task manager loop started");
        let mut ticker = tokio::time::interval(MANAGER_LOOP_TICK);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let period = Duration::from_secs(60);
        let mut lookup_reports = tokio::time::interval_at(Instant::now() + period, period);
        lookup_reports.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            if self.shutting_down && self.jobs.values().all(|state| !state.running) {
                if let Some(result_tx) = self.shutdown_result.take() {
                    let _ = result_tx.send(());
                }
                break;
            }
            tokio::select! {
                _ = ticker.tick(), if !self.shutting_down && !TASK_MANAGER_SHUTTING_DOWN.load(Ordering::Acquire) => {
                    self.handle_schedule_tick();
                }
                _ = lookup_reports.tick() => crate::services::interactive_lookups::flush_summary(),
                maybe_command = self.command_rx.recv() => {
                    let Some(command) = maybe_command else {
                        tracing::warn!("tasks: manager command channel closed, task manager loop stopping");
                        break;
                    };
                    self.handle_command(command);
                }
            }
        }
    }

    fn insert_user_transaction_job_if_missing(
        &mut self,
        user_id: UserId,
        now: Instant,
        now_utc: Timestamp,
    ) -> bool {
        let key = JobKey::User {
            job_id: JobId::UserTransactionMonitor,
            user_id,
        };
        if self.jobs.contains_key(&key) {
            return false;
        }

        let interval = USER_TRANSACTION_MONITOR_INTERVAL.as_duration();
        self.jobs.insert(
            key,
            JobState {
                definition: JobDefinition {
                    interval,
                    scheduled: true,
                },
                running: false,
                pending: None,
                next_due_at: now + interval,
            },
        );
        log_job_registration(key, interval, Some(interval), now_utc);
        true
    }

    fn insert_price_history_reconciliation_job_if_missing(
        &mut self,
        user_id: UserId,
        now: Instant,
        now_utc: Timestamp,
    ) -> bool {
        let key = JobKey::User {
            job_id: JobId::PriceHistoryReconciliation,
            user_id,
        };
        if self.jobs.contains_key(&key) {
            return false;
        }

        let interval = USER_TRANSACTION_MONITOR_INTERVAL.as_duration();
        self.jobs.insert(
            key,
            JobState {
                definition: JobDefinition {
                    interval,
                    scheduled: false,
                },
                running: false,
                pending: None,
                next_due_at: now + interval,
            },
        );
        log_job_registration(key, interval, None, now_utc);
        true
    }

    fn sync_user_transaction_jobs(
        &mut self,
        now: Instant,
        now_utc: Timestamp,
    ) -> Vec<TriggerRequest> {
        self.sync_user_transaction_jobs_with(
            now,
            now_utc,
            || list_open_user_db_users().map_err(|error| error.to_string()),
            || {
                session::list_users_with_unexpired_sessions_at(now_utc)
                    .map_err(|error| error.to_string())
            },
        )
    }

    fn sync_user_transaction_jobs_with(
        &mut self,
        now: Instant,
        now_utc: Timestamp,
        load_open: impl FnOnce() -> Result<Vec<UserId>, String>,
        load_sessions: impl FnOnce() -> Result<Vec<UserId>, String>,
    ) -> Vec<TriggerRequest> {
        if !self.eligibility_refresh.ready(now) {
            return Vec::new();
        }

        let open_user_ids: HashSet<UserId> = match load_open() {
            Ok(users) => users.into_iter().collect(),
            Err(_) => {
                if let Some(attempts) = self.eligibility_refresh.failed(now) {
                    tracing::warn!(
                        source = "open-user-databases",
                        attempts,
                        "tasks: transaction monitor eligibility refresh failed"
                    );
                }
                return Vec::new();
            }
        };

        let logged_in_user_ids: HashSet<UserId> = match load_sessions() {
            Ok(users) => users.into_iter().collect(),
            Err(_) => {
                if let Some(attempts) = self.eligibility_refresh.failed(now) {
                    tracing::warn!(
                        source = "unexpired-sessions",
                        attempts,
                        "tasks: transaction monitor eligibility refresh failed"
                    );
                }
                return Vec::new();
            }
        };

        if self.eligibility_refresh.recovered() {
            tracing::info!("tasks: transaction monitor eligibility refresh recovered");
        }

        let eligible_users =
            users_eligible_for_transaction_monitoring(open_user_ids, logged_in_user_ids);
        let mut automatic_requests = Vec::new();

        for user_id in &eligible_users {
            let inserted = self.insert_user_transaction_job_if_missing(*user_id, now, now_utc);
            if !inserted {
                continue;
            }

            let key = JobKey::User {
                job_id: JobId::UserTransactionMonitor,
                user_id: *user_id,
            };
            let decision = automatic_sync_decision_for_user(*user_id, now, now_utc);
            match decision {
                AutomaticSyncDecision::EnqueueNow {
                    reason:
                        AutomaticSyncEnqueueReason::UrgentWork
                        | AutomaticSyncEnqueueReason::StaleWork
                        | AutomaticSyncEnqueueReason::UnfinishedHistory,
                } => {
                    automatic_requests.push(automatic_sync_request(
                        *user_id,
                        TriggerSource::AutoSessionRestore,
                    ));
                }
                AutomaticSyncDecision::KeepScheduled {
                    reason:
                        AutomaticSyncKeepScheduledReason::FreshUntilNextWindow
                        | AutomaticSyncKeepScheduledReason::BlockedUntilRetry
                        | AutomaticSyncKeepScheduledReason::InspectionFailed,
                    next_due_in,
                } => {
                    if let Some(state) = self.jobs.get_mut(&key) {
                        state.next_due_at = now + next_due_in;
                    }
                }
                AutomaticSyncDecision::Skip { .. } => {}
            }
            tracing::debug!(source = %TriggerSource::AutoSessionRestore, ?decision, "tasks: automatic sync decision");
        }

        self.jobs.retain(|key, state| match key {
            JobKey::User {
                job_id: JobId::UserTransactionMonitor,
                user_id,
            } => eligible_users.contains(user_id) || state.running || state.pending.is_some(),
            _ => true,
        });
        automatic_requests
    }

    fn ensure_dynamic_job_exists(&mut self, key: JobKey) -> bool {
        if self.jobs.contains_key(&key) {
            return true;
        }

        let now = Instant::now();
        let now_utc = Timestamp::now();
        match key {
            JobKey::User {
                job_id: JobId::UserTransactionMonitor,
                user_id,
            } => {
                self.insert_user_transaction_job_if_missing(user_id, now, now_utc);
                self.jobs.contains_key(&key)
            }
            JobKey::User {
                job_id: JobId::PriceHistoryReconciliation,
                user_id,
            } => {
                self.insert_price_history_reconciliation_job_if_missing(user_id, now, now_utc);
                self.jobs.contains_key(&key)
            }
            _ => false,
        }
    }

    fn handle_schedule_tick(&mut self) {
        let now = Instant::now();
        self.client_runs.prune(now);
        let now_utc = Timestamp::now();
        let automatic_requests = self.sync_user_transaction_jobs(now, now_utc);
        for request in automatic_requests {
            let _ = self.apply_trigger(request);
        }
        let mut due_requests = Vec::new();
        let due_keys = self
            .jobs
            .iter()
            .filter_map(|(key, state)| {
                (state.definition.scheduled && now >= state.next_due_at).then_some(*key)
            })
            .collect::<Vec<_>>();

        for key in due_keys {
            let Some(state) = self.jobs.get_mut(&key) else {
                continue;
            };

            state.next_due_at = now + state.definition.interval;

            match key {
                JobKey::User {
                    job_id: JobId::UserTransactionMonitor,
                    user_id,
                } => {
                    let decision = automatic_sync_decision_for_user(user_id, now, now_utc);
                    match decision {
                        AutomaticSyncDecision::EnqueueNow {
                            reason:
                                AutomaticSyncEnqueueReason::UrgentWork
                                | AutomaticSyncEnqueueReason::StaleWork
                                | AutomaticSyncEnqueueReason::UnfinishedHistory,
                        } => {
                            due_requests.push(automatic_sync_request(
                                user_id,
                                TriggerSource::AutoFreshness,
                            ));
                        }
                        AutomaticSyncDecision::KeepScheduled {
                            reason:
                                AutomaticSyncKeepScheduledReason::FreshUntilNextWindow
                                | AutomaticSyncKeepScheduledReason::BlockedUntilRetry
                                | AutomaticSyncKeepScheduledReason::InspectionFailed,
                            next_due_in,
                        } => {
                            state.next_due_at = now + next_due_in;
                        }
                        AutomaticSyncDecision::Skip { .. } => {}
                    }
                    tracing::debug!(source = %TriggerSource::AutoFreshness, ?decision, "tasks: automatic sync decision");
                }
                JobKey::App { .. } | JobKey::User { .. } => {
                    due_requests.push(TriggerRequest {
                        key,
                        source: TriggerSource::Schedule,
                        params: TriggerParams::for_scheduled_job(key.job_id()),
                    });
                }
            }
        }

        for request in due_requests {
            let _ = self.apply_trigger(request);
        }
    }

    fn handle_command(&mut self, command: ManagerCommand) {
        match command {
            ManagerCommand::Enqueue {
                request,
                lease,
                result_tx,
            } => {
                let result = self.apply_trigger_with_lease(request, lease);
                let _ = result_tx.send(result);
            }
            #[cfg(any(
                all(not(test), not(feature = "desktop")),
                all(test, not(bitgarth_db_unit_only))
            ))]
            ManagerCommand::ClientSyncStatus {
                user_id,
                run_id,
                reply,
            } => {
                let _ = reply.send(self.client_runs.get(user_id, run_id));
            }
            ManagerCommand::JobCompleted(completion) => {
                self.handle_job_completion(completion);
            }
            ManagerCommand::Shutdown { result_tx } => {
                self.shutting_down = true;
                for state in self.jobs.values_mut() {
                    state.pending = None;
                }
                self.pending_client_leases.clear();
                self.shutdown_result = Some(result_tx);
            }
        }
    }

    fn apply_trigger(&mut self, request: TriggerRequest) -> TriggerEnqueueResult {
        self.apply_trigger_with_lease(request, None)
    }

    fn apply_trigger_with_lease(
        &mut self,
        request: TriggerRequest,
        lease: Option<ClientJobLease>,
    ) -> TriggerEnqueueResult {
        if self.shutting_down || TASK_MANAGER_SHUTTING_DOWN.load(Ordering::Acquire) {
            return TriggerEnqueueResult::RejectedShuttingDown;
        }
        if !self.ensure_dynamic_job_exists(request.key) {
            return TriggerEnqueueResult::RejectedInvalidKey;
        }

        let Some(state) = self.jobs.get_mut(&request.key) else {
            return TriggerEnqueueResult::RejectedInvalidKey;
        };

        if !request.params.matches_job(request.key.job_id()) {
            return TriggerEnqueueResult::RejectedInvalidKey;
        }

        let was_running = state.running;
        let had_pending = state.pending.is_some();
        let transition = compute_trigger_transition(state.running, state.pending, request);
        state.running = transition.running_after;
        state.pending = transition.pending_after;

        if was_running
            && let TriggerEnqueueResult::AcceptedQueued {
                run_id: Some(run_id),
            } = transition.enqueue_result
        {
            tracing::debug!(
                job_id = %request.key.job_id(),
                run_id = %run_id,
                pending_action = if had_pending { "coalesced" } else { "created" },
                "tasks: trigger queued into canonical pending rerun"
            );
        }

        if let Some(lease) = lease {
            if let JobKey::User { user_id, .. } = request.key {
                self.client_runs
                    .register(user_id, transition.enqueue_result);
            }
            // Coalesced requests share the original pending run and one authorized lease.
            self.pending_client_leases
                .entry(request.key)
                .or_insert(lease);
        }
        if transition.should_start_now {
            self.start_job_run(request);
        }

        transition.enqueue_result
    }

    fn handle_job_completion(&mut self, completion: JobCompletion) {
        let Some(state) = self.jobs.get_mut(&completion.request.key) else {
            log_unknown_job_completion_key(completion.request.key);
            return;
        };

        state.running = false;

        let job_id = completion.request.key.job_id();
        let duration_ms = completion.elapsed.as_millis();
        if let (JobKey::User { user_id, .. }, Some(run_id)) = (
            completion.request.key,
            transaction_sync_run_id_for_params(completion.request.params),
        ) {
            let result = match &completion.result {
                Ok(JobReport::WalletSync(_, result)) => *result,
                _ => crate::transactions::AggregateSyncResult::Failure,
            };
            self.client_runs.complete(user_id, run_id, result);
        }
        match completion.result {
            Ok(JobReport::WalletSync(hint, _)) => {
                apply_completion_schedule_hint(
                    state,
                    completion.request.key,
                    hint,
                    Instant::now(),
                    Timestamp::now(),
                );
            }
            Ok(JobReport::SharedPrices(result)) => {
                let (Ok(summary) | Err(summary)) = &result;
                if let Some(retry_at) = summary.retry_at {
                    schedule_shared_retry(
                        state,
                        retry_at,
                        summary.reason == "paced",
                        Instant::now(),
                        Timestamp::now(),
                    );
                }
                log_shared_price_history(result, duration_ms);
            }
            Ok(JobReport::Summary(summary)) => {
                tracing::info!(%job_id, %summary, duration_ms, "tasks: job completed");
            }
            Err(failure_kind) => {
                let run_id = transaction_sync_run_id_for_params(completion.request.params);
                tracing::error!(%job_id, run_id = run_id.as_ref().map(tracing::field::display), failure_kind, duration_ms, "tasks: job failed");
            }
        }

        if let Some(pending) = state.pending.take()
            && !self.shutting_down
            && !TASK_MANAGER_SHUTTING_DOWN.load(Ordering::Acquire)
        {
            state.running = true;
            self.start_job_run(pending);
        }
    }

    fn start_job_run(&mut self, request: TriggerRequest) {
        let lease = self.pending_client_leases.remove(&request.key);
        if let (JobKey::User { user_id, .. }, Some(run_id)) = (
            request.key,
            transaction_sync_run_id_for_params(request.params),
        ) {
            self.client_runs.start(user_id, run_id);
        }
        let command_tx = self.command_tx.clone();
        tokio::spawn(async move {
            run_job_and_report_completion(request, lease, command_tx).await;
        });
    }
}

fn apply_completion_schedule_hint(
    state: &mut JobState,
    key: JobKey,
    next_due_hint: Option<UserTransactionMonitorScheduleHint>,
    now: Instant,
    now_utc: Timestamp,
) {
    let Some(next_due_hint) = next_due_hint else {
        return;
    };

    state.next_due_at = now + next_due_hint.interval;
    log_job_rescheduled(key, next_due_hint, now_utc);
}

/// Starts the next run once a provider backoff ends, so a fixed tick that lands
/// just before the deadline doesn't waste a run.
fn schedule_shared_retry(
    state: &mut JobState,
    retry_at: i64,
    paced: bool,
    now: Instant,
    now_utc: Timestamp,
) {
    let wait_ms = retry_at
        .saturating_mul(1000)
        .saturating_sub(now_utc.as_millisecond());
    let due = now + Duration::from_millis(u64::try_from(wait_ms).unwrap_or(0));
    state.next_due_at = if paced {
        due
    } else {
        state.next_due_at.max(due)
    };
}

fn execute_job(request: TriggerRequest, paired: bool) -> Result<JobReport, &'static str> {
    match (request.key, request.params) {
        (
            JobKey::App {
                job_id: JobId::SharedPriceHistory,
            },
            TriggerParams::SharedPriceHistory,
        ) => Ok(JobReport::SharedPrices(
            jobs::price_history::run_shared_price_history(),
        )),
        (
            JobKey::App {
                job_id: JobId::SessionCleanup,
            },
            TriggerParams::SessionCleanup(params),
        ) => jobs::session_cleanup::run(params)
            .map(|summary| JobReport::Summary(format!("{summary:?}")))
            .map_err(|err| match err {
                jobs::session_cleanup::SessionCleanupError::Auth(_) => "session_expiry",
                jobs::session_cleanup::SessionCleanupError::Database(_) => "database",
                jobs::session_cleanup::SessionCleanupError::Capability(_) => "capability_shutdown",
            }),
        (
            JobKey::App {
                job_id: JobId::TraceCleanup,
            },
            TriggerParams::TraceCleanup(params),
        ) => jobs::trace_cleanup::run(params)
            .map(|summary| JobReport::Summary(format!("{summary:?}")))
            .map_err(|err| match err {
                jobs::trace_cleanup::TraceCleanupError::ProjectPath(_) => "project_path",
                jobs::trace_cleanup::TraceCleanupError::ReadUsersRoot { .. } => "read_directory",
            }),
        (
            JobKey::App {
                job_id: JobId::InactiveUserCleanup,
            },
            TriggerParams::InactiveUserCleanup(params),
        ) => jobs::inactive_user_cleanup::run(params)
            .map(|summary| JobReport::Summary(format!("{summary:?}")))
            .map_err(|err| match err {
                jobs::inactive_user_cleanup::InactiveUserCleanupError::Db(_) => "database",
                jobs::inactive_user_cleanup::InactiveUserCleanupError::Auth(_) => "session_cleanup",
                jobs::inactive_user_cleanup::InactiveUserCleanupError::Lifecycle(_) => "lifecycle",
                jobs::inactive_user_cleanup::InactiveUserCleanupError::Io { .. } => "filesystem",
            }),
        (
            JobKey::User {
                job_id: JobId::UserTransactionMonitor,
                user_id,
            },
            TriggerParams::UserTransactionMonitor(params),
        ) => Ok(
            match jobs::user_transaction_monitor::run(user_id, request.source, params, paired) {
                Ok((summary, outcome)) => {
                    JobReport::WalletSync(Some(summary.schedule_hint), outcome)
                }
                // The wallet worker already logged its terminal failure with the run ID.
                Err(_) => {
                    JobReport::WalletSync(None, crate::transactions::AggregateSyncResult::Failure)
                }
            },
        ),
        (
            JobKey::User {
                job_id: JobId::PriceHistoryReconciliation,
                user_id,
            },
            TriggerParams::PriceHistoryReconciliation(params),
        ) => jobs::price_history::run_price_history_reconciliation(user_id, params)
            .map(JobReport::Summary)
            .map_err(|_| "price_reconciliation"),
        _ => Err("mismatched_job_parameters"),
    }
}

async fn run_job_and_report_completion(
    request: TriggerRequest,
    lease: Option<ClientJobLease>,
    command_tx: mpsc::Sender<ManagerCommand>,
) {
    log_job_started(request);

    let started_at = StdInstant::now();
    let result = tokio::task::spawn_blocking(move || {
        #[cfg(any(feature = "dev-config", test))]
        let _runtime = lease.as_ref().and_then(ClientJobLease::enter_runtime);
        execute_job(request, lease.is_some())
    })
    .await
    .map_err(|_| "worker_join")
    .and_then(|inner| inner);
    let elapsed = started_at.elapsed();

    let completion = JobCompletion {
        request,
        result,
        elapsed,
    };
    let _ = command_tx
        .send(ManagerCommand::JobCompleted(completion))
        .await;
}

fn next_run_at_utc(now_utc: Timestamp, interval: Duration) -> Option<Timestamp> {
    jiff::SignedDuration::try_from(interval)
        .ok()
        .and_then(|delta| now_utc.checked_add(delta).ok())
}

fn log_job_registration(
    key: JobKey,
    interval: Duration,
    first_run_delay: Option<Duration>,
    now_utc: Timestamp,
) {
    let next_run_at_utc = first_run_delay.and_then(|delay| next_run_at_utc(now_utc, delay));
    tracing::debug!(
        job_id = %key.job_id(), interval_seconds = interval.as_secs(), ?next_run_at_utc,
        "tasks: registered background job"
    );
}

fn log_job_rescheduled(
    key: JobKey,
    next_due_hint: UserTransactionMonitorScheduleHint,
    now_utc: Timestamp,
) {
    tracing::debug!(
        job_id = %key.job_id(),
        next_run_at_utc = ?next_due_hint.next_due_at_utc(now_utc),
        "tasks: background job rescheduled"
    );
}

fn log_job_started(request: TriggerRequest) {
    let run_id = transaction_sync_run_id_for_params(request.params);
    tracing::debug!(
        job_id = %request.key.job_id(),
        run_id = run_id.as_ref().map(tracing::field::display),
        "tasks: job started"
    );
}

fn log_shared_price_history(
    result: Result<SharedPriceHistorySummary, SharedPriceHistorySummary>,
    duration_ms: u128,
) {
    // Use the same allowlisted fields even when a later step fails after a commit.
    macro_rules! report {
        ($level:expr, $summary:ident) => {{
            let retry_at = $summary
                .retry_at
                .and_then(|ts| Timestamp::from_second(ts).ok());
            tracing::event!(
                $level,
                provider = "coingecko",
                reason = $summary.reason,
                requests_attempted = $summary.requests_attempted,
                requests_succeeded = $summary.requests_succeeded,
                provider_failures = $summary.provider_failures,
                history_limit_responses = $summary.history_limit_responses,
                rows_written = $summary.rows_written,
                retry_at_utc = retry_at.as_ref().map(tracing::field::display),
                duration_ms,
                "shared price history run"
            )
        }};
    }
    match result {
        Ok(summary) if summary.requests_attempted == 0 => report!(tracing::Level::DEBUG, summary),
        Ok(summary) if summary.provider_failures > 0 => report!(tracing::Level::WARN, summary),
        Ok(summary) => report!(tracing::Level::INFO, summary),
        Err(summary) => report!(tracing::Level::ERROR, summary),
    }
}

fn log_unknown_job_completion_key(key: JobKey) {
    tracing::warn!(job_id = %key.job_id(), "tasks: job completion received for unknown key");
}

fn user_sync_event_senders()
-> &'static RwLock<HashMap<UserId, broadcast::Sender<TransactionSyncEvent>>> {
    static SENDERS: OnceLock<RwLock<HashMap<UserId, broadcast::Sender<TransactionSyncEvent>>>> =
        OnceLock::new();
    SENDERS.get_or_init(|| RwLock::new(HashMap::new()))
}

fn user_sync_event_sender(user_id: UserId) -> Option<broadcast::Sender<TransactionSyncEvent>> {
    let senders = user_sync_event_senders();
    let mut write_guard = match senders.write() {
        Ok(guard) => guard,
        Err(_) => {
            tracing::error!("tasks: user sync event sender lock poisoned");
            return None;
        }
    };

    let sender = write_guard.entry(user_id).or_insert_with(|| {
        let (sender, _) = broadcast::channel(USER_SYNC_EVENT_CHANNEL_CAPACITY);
        sender
    });
    Some(sender.clone())
}

fn should_warn_transaction_sync_publish_send_failure(active_receiver_count: usize) -> bool {
    active_receiver_count > 0
}

pub(crate) fn publish_transaction_sync_event(user_id: UserId, event: TransactionSyncEvent) {
    let event_name = event.event_name();
    let run_id = event.run_id;
    let run_id_display = run_id.map(|id| id.to_string()).unwrap_or_default();
    let Some(sender) = user_sync_event_sender(user_id) else {
        tracing::error!(
            event = event_name,
            run_id = %run_id_display,
            "tasks: failed to publish transaction sync event (sender unavailable)"
        );
        return;
    };

    let active_receiver_count = sender.receiver_count();
    if !should_warn_transaction_sync_publish_send_failure(active_receiver_count) {
        tracing::debug!(
            event = event_name,
            run_id = %run_id_display,
            "tasks: skipped transaction sync event publish because no receivers are subscribed"
        );
        return;
    }

    match sender.send(event) {
        Ok(receiver_count) => {
            tracing::debug!(
                event = event_name,
                run_id = %run_id_display,
                receiver_count,
                "tasks: published transaction sync event"
            );
        }
        Err(_) => {
            let active_receiver_count = sender.receiver_count();
            if should_warn_transaction_sync_publish_send_failure(active_receiver_count) {
                tracing::warn!(
                    event = event_name,
                    run_id = %run_id_display,
                    active_receiver_count,
                    "tasks: failed to publish transaction sync event"
                );
            } else {
                tracing::debug!(
                    event = event_name,
                    run_id = %run_id_display,
                    "tasks: skipped transaction sync event publish because receivers disconnected"
                );
            }
        }
    }
}

#[cfg(all(feature = "server", any(test, not(feature = "desktop"))))]
pub(crate) fn subscribe_transaction_sync_events(
    user_id: UserId,
) -> Result<broadcast::Receiver<TransactionSyncEvent>, String> {
    user_sync_event_sender(user_id)
        .map(|sender| sender.subscribe())
        .ok_or_else(|| "unable to subscribe to transaction sync events".to_string())
}

static STARTUP_LOCK: Mutex<()> = Mutex::new(());
static TASK_MANAGER_COMMAND_TX: OnceLock<mpsc::Sender<ManagerCommand>> = OnceLock::new();
static TASK_MANAGER_THREAD_HANDLE: OnceLock<Mutex<Option<thread::JoinHandle<()>>>> =
    OnceLock::new();
static TASK_MANAGER_SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);

fn spawn_task_manager_thread(
    manager: TaskManager,
) -> Result<thread::JoinHandle<()>, TaskStartupError> {
    let (startup_tx, startup_rx) = std::sync::mpsc::channel();
    let thread_handle = thread::Builder::new()
        .name("bitgarth-task-manager".to_string())
        .spawn(move || {
            match tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
            {
                Ok(runtime) => {
                    let _ = startup_tx.send(Ok::<(), TaskStartupError>(()));
                    runtime.block_on(manager.run());
                }
                Err(err) => {
                    let _ = startup_tx.send(Err(TaskStartupError::RuntimeBuild(err.to_string())));
                }
            }
        })
        .map_err(|err| TaskStartupError::ThreadSpawn(err.to_string()))?;

    match startup_rx.recv() {
        Ok(Ok(())) => Ok(thread_handle),
        Ok(Err(err)) => Err(err),
        Err(err) => Err(TaskStartupError::StartupSignalReceive(err.to_string())),
    }
}

pub(crate) fn ensure_started() -> Result<(), TaskStartupError> {
    if TASK_MANAGER_COMMAND_TX.get().is_some() {
        return Ok(());
    }

    let _startup_guard = STARTUP_LOCK
        .lock()
        .map_err(|_| TaskStartupError::StartupLockPoisoned)?;
    if TASK_MANAGER_COMMAND_TX.get().is_some() {
        return Ok(());
    }

    let (command_tx, command_rx) = mpsc::channel(MANAGER_CHANNEL_CAPACITY);
    let manager = TaskManager::new(command_tx.clone(), command_rx);

    #[cfg(not(test))]
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(manager.run());
    } else {
        let thread_handle = spawn_task_manager_thread(manager)?;
        let _ = TASK_MANAGER_THREAD_HANDLE.set(Mutex::new(Some(thread_handle)));
    }

    #[cfg(test)]
    {
        // Current-thread test runtimes are dropped between tests. Keep the task manager on its
        // own runtime thread in tests so the global sender stays usable for the full suite.
        let thread_handle = spawn_task_manager_thread(manager)?;
        let _ = TASK_MANAGER_THREAD_HANDLE.set(Mutex::new(Some(thread_handle)));
    }

    TASK_MANAGER_COMMAND_TX
        .set(command_tx)
        .map_err(|_| TaskStartupError::AlreadyStarted)?;
    tracing::info!("tasks: task manager started");
    Ok(())
}

pub(crate) async fn enqueue_trigger(request: TriggerRequest) -> TriggerEnqueueResult {
    if TASK_MANAGER_SHUTTING_DOWN.load(Ordering::Acquire) {
        return TriggerEnqueueResult::RejectedShuttingDown;
    }
    let Some(command_tx) = TASK_MANAGER_COMMAND_TX.get() else {
        return TriggerEnqueueResult::RejectedShuttingDown;
    };

    let Ok(lease) = ClientJobLease::for_request(request.key) else {
        return TriggerEnqueueResult::RejectedInvalidKey;
    };
    let (result_tx, result_rx) = oneshot::channel();
    let send_result = command_tx
        .send(ManagerCommand::Enqueue {
            request,
            lease,
            result_tx,
        })
        .await;
    if send_result.is_err() {
        return TriggerEnqueueResult::RejectedShuttingDown;
    }

    match result_rx.await {
        Ok(result) => result,
        Err(_) => TriggerEnqueueResult::RejectedShuttingDown,
    }
}

pub(crate) async fn shutdown() -> Result<(), &'static str> {
    TASK_MANAGER_SHUTTING_DOWN.store(true, Ordering::Release);
    let command_tx = TASK_MANAGER_COMMAND_TX
        .get()
        .ok_or("task manager was not started")?;
    let (result_tx, result_rx) = oneshot::channel();
    command_tx
        .send(ManagerCommand::Shutdown { result_tx })
        .await
        .map_err(|_| "task manager stopped before shutdown")?;
    result_rx
        .await
        .map_err(|_| "task manager stopped before jobs drained")
}

pub(crate) fn join_task_manager_thread() -> Result<(), &'static str> {
    if let Some(handle) = TASK_MANAGER_THREAD_HANDLE
        .get()
        .ok_or("task manager thread missing")?
        .lock()
        .map_err(|_| "task manager thread lock poisoned")?
        .take()
    {
        handle.join().map_err(|_| "task manager thread panicked")?;
    }
    Ok(())
}

pub(crate) async fn enqueue_shared_price_history() -> TriggerEnqueueResult {
    enqueue_trigger(TriggerRequest {
        key: JobKey::app(JobId::SharedPriceHistory),
        source: TriggerSource::ManualInternal,
        params: TriggerParams::SharedPriceHistory,
    })
    .await
}

pub(crate) async fn enqueue_price_history_reconciliation(
    user_id: UserId,
    reason: PriceHistoryReconciliationReason,
) -> TriggerEnqueueResult {
    enqueue_trigger(price_history_request(
        user_id,
        TriggerSource::ManualInternal,
        reason,
    ))
    .await
}

#[cfg(all(test, not(bitgarth_db_unit_only)))]
mod tests {
    use super::*;

    fn user_sync_key(user_id: UserId) -> JobKey {
        JobKey::User {
            job_id: JobId::UserTransactionMonitor,
            user_id,
        }
    }

    fn make_user_sync_job_state(now: Instant) -> JobState {
        let interval = USER_TRANSACTION_MONITOR_INTERVAL.as_duration();
        JobState {
            definition: JobDefinition {
                interval,
                scheduled: true,
            },
            running: false,
            pending: None,
            next_due_at: now + interval,
        }
    }

    fn session_request(source: TriggerSource) -> TriggerRequest {
        TriggerRequest {
            key: JobKey::app(JobId::SessionCleanup),
            source,
            params: TriggerParams::SessionCleanup(SessionCleanupParams),
        }
    }

    fn user_sync_request(
        user_id: UserId,
        run_id: TransactionSyncRunId,
        scope: TransactionSyncScope,
    ) -> TriggerRequest {
        TriggerRequest {
            key: user_sync_key(user_id),
            source: TriggerSource::ManualInternal,
            params: TriggerParams::UserTransactionMonitor(UserTransactionMonitorParams {
                run_id,
                scope,
            }),
        }
    }

    #[test]
    fn compute_trigger_transition_starts_when_not_running() {
        let request = session_request(TriggerSource::ManualInternal);
        let transition = compute_trigger_transition(false, None, request);

        assert!(transition.should_start_now);
        assert!(transition.running_after);
        assert!(transition.pending_after.is_none());
        assert_eq!(
            transition.enqueue_result,
            TriggerEnqueueResult::AcceptedStarted { run_id: None }
        );
    }

    #[tokio::test]
    async fn shutdown_rejects_new_work_and_waits_for_running_job() {
        let (command_tx, command_rx) = mpsc::channel(MANAGER_CHANNEL_CAPACITY);
        let mut manager = TaskManager::new(command_tx.clone(), command_rx);
        let request = session_request(TriggerSource::ManualInternal);
        let key = request.key;
        let state = manager.jobs.get_mut(&key).expect("session job exists");
        state.running = true;
        state.pending = Some(request);
        let runner = tokio::spawn(manager.run());

        let (shutdown_tx, mut shutdown_rx) = oneshot::channel();
        command_tx
            .send(ManagerCommand::Shutdown {
                result_tx: shutdown_tx,
            })
            .await
            .expect("shutdown command accepted");
        let (enqueue_tx, enqueue_rx) = oneshot::channel();
        command_tx
            .send(ManagerCommand::Enqueue {
                request,
                lease: None,
                result_tx: enqueue_tx,
            })
            .await
            .expect("enqueue command accepted");
        assert_eq!(
            enqueue_rx.await.expect("enqueue answered"),
            TriggerEnqueueResult::RejectedShuttingDown
        );
        assert!(shutdown_rx.try_recv().is_err());

        command_tx
            .send(ManagerCommand::JobCompleted(JobCompletion {
                request,
                result: Err("finished"),
                elapsed: Duration::ZERO,
            }))
            .await
            .expect("completion accepted");
        tokio::time::timeout(Duration::from_secs(1), shutdown_rx)
            .await
            .expect("shutdown should finish")
            .expect("shutdown acknowledged");
        runner.await.expect("manager should exit");
    }

    #[test]
    fn compute_trigger_transition_promotes_first_queued_sync_request_to_user_scope() {
        let user_id = UserId::new();
        let queued_run_id = TransactionSyncRunId::new();
        let request = user_sync_request(
            user_id,
            queued_run_id,
            TransactionSyncScope::Account {
                account_id: crate::wallets::DigitalAssetAccountId::new(),
            },
        );
        let transition = compute_trigger_transition(true, None, request);

        assert!(!transition.should_start_now);
        assert!(transition.running_after);
        assert_eq!(
            transition.pending_after,
            Some(user_sync_request(
                user_id,
                queued_run_id,
                TransactionSyncScope::User,
            ))
        );
        assert_eq!(
            transition.enqueue_result,
            TriggerEnqueueResult::AcceptedQueued {
                run_id: Some(queued_run_id),
            }
        );
    }

    #[test]
    fn compute_trigger_transition_reuses_existing_pending_sync_run_id_when_running() {
        let user_id = UserId::new();
        let existing_run_id = TransactionSyncRunId::new();
        let existing = user_sync_request(user_id, existing_run_id, TransactionSyncScope::User);
        let newest = user_sync_request(
            user_id,
            TransactionSyncRunId::new(),
            TransactionSyncScope::Address {
                address_id: crate::wallets::DigitalAssetAddressId::new(),
            },
        );
        let transition = compute_trigger_transition(true, Some(existing), newest);

        assert!(!transition.should_start_now);
        assert!(transition.running_after);
        assert_eq!(transition.pending_after, Some(existing));
        assert_eq!(
            transition.enqueue_result,
            TriggerEnqueueResult::AcceptedQueued {
                run_id: Some(existing_run_id),
            }
        );
    }

    #[test]
    fn price_history_request_queues_when_job_is_running() {
        let user_id = UserId::new();
        let request = price_history_request(
            user_id,
            TriggerSource::ManualInternal,
            jobs::price_history::PriceHistoryReconciliationReason::Login,
        );

        let transition = compute_trigger_transition(true, None, request);

        assert!(!transition.should_start_now);
        assert!(transition.running_after);
        assert!(matches!(
            transition.enqueue_result,
            TriggerEnqueueResult::AcceptedQueued { .. }
        ));
    }

    #[tokio::test]
    async fn price_history_dynamic_job_is_not_started_by_schedule_tick() {
        crate::db::enable_test_mode();
        crate::db::reset_test_db();
        let (command_tx, command_rx) = mpsc::channel(MANAGER_CHANNEL_CAPACITY);
        let mut manager = TaskManager::new(command_tx, command_rx);
        let user_id = UserId::new();
        let now = Instant::now();
        let key = JobKey::User {
            job_id: JobId::PriceHistoryReconciliation,
            user_id,
        };
        manager.insert_price_history_reconciliation_job_if_missing(user_id, now, Timestamp::now());
        manager
            .jobs
            .get_mut(&key)
            .expect("price history job should be registered")
            .next_due_at = now;

        manager.handle_schedule_tick();

        let state = manager
            .jobs
            .get(&key)
            .expect("price history job should remain registered");
        assert!(!state.running);
        assert!(state.pending.is_none());
    }

    #[test]
    fn trigger_params_must_match_job_id() {
        assert!(
            TriggerParams::SessionCleanup(SessionCleanupParams).matches_job(JobId::SessionCleanup)
        );
        assert!(
            !TriggerParams::SessionCleanup(SessionCleanupParams).matches_job(JobId::TraceCleanup)
        );
        assert!(
            TriggerParams::UserTransactionMonitor(UserTransactionMonitorParams {
                run_id: TransactionSyncRunId::new(),
                scope: TransactionSyncScope::User,
            })
            .matches_job(JobId::UserTransactionMonitor)
        );
    }

    #[test]
    fn static_app_jobs_include_inactive_cleanup_only_on_hosted_channel() {
        let now = Instant::now();
        let now_utc = Timestamp::now();
        let mut hosted_jobs = HashMap::new();
        register_static_app_jobs(&mut hosted_jobs, Channel::Hosted, now, now_utc);

        assert!(hosted_jobs.contains_key(&JobKey::app(JobId::SessionCleanup)));
        assert!(hosted_jobs.contains_key(&JobKey::app(JobId::TraceCleanup)));
        assert!(hosted_jobs.contains_key(&JobKey::app(JobId::InactiveUserCleanup)));

        let mut docker_jobs = HashMap::new();
        register_static_app_jobs(&mut docker_jobs, Channel::Docker, now, now_utc);

        let shared = &docker_jobs[&JobKey::app(JobId::SharedPriceHistory)];
        assert!(shared.definition.scheduled);
        assert_eq!(shared.next_due_at, now);
        assert_eq!(shared.definition.interval, Duration::from_secs(60));
        assert!(docker_jobs.contains_key(&JobKey::app(JobId::SessionCleanup)));
        assert!(docker_jobs.contains_key(&JobKey::app(JobId::TraceCleanup)));
        assert!(!docker_jobs.contains_key(&JobKey::app(JobId::InactiveUserCleanup)));
    }

    #[test]
    fn inactive_cleanup_trigger_params_match_only_inactive_cleanup_job() {
        assert!(
            TriggerParams::InactiveUserCleanup(InactiveUserCleanupParams::default())
                .matches_job(JobId::InactiveUserCleanup)
        );
        assert!(
            !TriggerParams::InactiveUserCleanup(InactiveUserCleanupParams::default())
                .matches_job(JobId::SessionCleanup)
        );
    }

    #[test]
    fn job_key_hash_distinguishes_users_for_future_user_jobs() {
        let user_a = UserId::new();
        let user_b = UserId::new();
        let key_a = user_sync_key(user_a);
        let key_b = user_sync_key(user_b);

        assert_ne!(key_a, key_b);
    }

    #[test]
    fn transaction_sync_publish_send_failure_only_warns_with_active_receivers() {
        assert!(!should_warn_transaction_sync_publish_send_failure(0));
        assert!(should_warn_transaction_sync_publish_send_failure(1));
    }

    #[test]
    fn apply_trigger_reuses_canonical_pending_sync_run_id() {
        let (command_tx, command_rx) = mpsc::channel(MANAGER_CHANNEL_CAPACITY);
        let mut manager = TaskManager::new(command_tx, command_rx);
        let now = Instant::now();
        let user_id = UserId::new();
        let key = user_sync_key(user_id);
        manager.jobs.insert(
            key,
            JobState {
                running: true,
                ..make_user_sync_job_state(now)
            },
        );

        let first_run_id = TransactionSyncRunId::new();
        let first_result = manager.apply_trigger(user_sync_request(
            user_id,
            first_run_id,
            TransactionSyncScope::Account {
                account_id: crate::wallets::DigitalAssetAccountId::new(),
            },
        ));
        let second_result = manager.apply_trigger(user_sync_request(
            user_id,
            TransactionSyncRunId::new(),
            TransactionSyncScope::Address {
                address_id: crate::wallets::DigitalAssetAddressId::new(),
            },
        ));

        assert_eq!(
            first_result,
            TriggerEnqueueResult::AcceptedQueued {
                run_id: Some(first_run_id),
            }
        );
        assert_eq!(
            second_result,
            TriggerEnqueueResult::AcceptedQueued {
                run_id: Some(first_run_id),
            }
        );
        assert_eq!(
            manager.jobs.get(&key).and_then(|state| state.pending),
            Some(user_sync_request(
                user_id,
                first_run_id,
                TransactionSyncScope::User,
            ))
        );
    }

    #[test]
    fn apply_completion_schedule_hint_shortens_next_due_for_unfinished_work() {
        let now = Instant::now();
        let mut state = make_user_sync_job_state(now);

        apply_completion_schedule_hint(
            &mut state,
            user_sync_key(UserId::new()),
            Some(UserTransactionMonitorScheduleHint {
                interval: Duration::from_secs(60),
                urgency: UserTransactionMonitorScheduleUrgency::High,
                reason: UserTransactionMonitorScheduleReason::UnfinishedWork,
            }),
            now,
            Timestamp::now(),
        );

        assert_eq!(state.next_due_at, now + Duration::from_secs(60));
    }

    #[test]
    fn defer_until_retry_at_moves_next_run_to_backoff_end_only_when_later() {
        let now = Instant::now();
        let now_utc = Timestamp::from_millisecond(1_000_500).expect("valid timestamp");
        let mut state = make_user_sync_job_state(now);
        state.next_due_at = now + Duration::from_secs(60);

        schedule_shared_retry(&mut state, 1_062, false, now, now_utc);
        assert_eq!(state.next_due_at, now + Duration::from_millis(61_500));

        schedule_shared_retry(&mut state, 1_010, false, now, now_utc);
        assert_eq!(state.next_due_at, now + Duration::from_millis(61_500));

        schedule_shared_retry(&mut state, 1_013, true, now, now_utc);
        assert_eq!(state.next_due_at, now + Duration::from_millis(12_500));
    }

    #[test]
    fn apply_completion_schedule_hint_delays_next_due_for_idle_user() {
        let now = Instant::now();
        let mut state = make_user_sync_job_state(now);

        apply_completion_schedule_hint(
            &mut state,
            user_sync_key(UserId::new()),
            Some(UserTransactionMonitorScheduleHint {
                interval: Duration::from_secs(900),
                urgency: UserTransactionMonitorScheduleUrgency::Low,
                reason: UserTransactionMonitorScheduleReason::Idle,
            }),
            now,
            Timestamp::now(),
        );

        assert_eq!(state.next_due_at, now + Duration::from_secs(900));
    }

    #[test]
    fn users_eligible_for_transaction_monitoring_uses_open_and_logged_in_intersection() {
        let open_user_a = UserId::new();
        let open_user_b = UserId::new();
        let logged_in_user_b = open_user_b;
        let logged_in_user_c = UserId::new();

        let open_users = HashSet::from([open_user_a, open_user_b]);
        let logged_in_users = HashSet::from([logged_in_user_b, logged_in_user_c]);

        let eligible = users_eligible_for_transaction_monitoring(open_users, logged_in_users);
        assert_eq!(eligible, HashSet::from([open_user_b]));
    }

    #[test]
    fn eligibility_session_failure_preserves_job_membership() {
        let (command_tx, command_rx) = mpsc::channel(MANAGER_CHANNEL_CAPACITY);
        let mut manager = TaskManager::new(command_tx, command_rx);
        let now = Instant::now();
        let user_id = UserId::new();
        let other_user_id = UserId::new();
        manager
            .jobs
            .insert(user_sync_key(user_id), make_user_sync_job_state(now));
        let original_keys: HashSet<_> = manager.jobs.keys().copied().collect();

        let requests = manager.sync_user_transaction_jobs_with(
            now,
            Timestamp::UNIX_EPOCH,
            || Ok(vec![user_id, other_user_id]),
            || Err("session lookup failed".to_owned()),
        );

        assert!(requests.is_empty());
        assert!(manager.jobs.contains_key(&user_sync_key(user_id)));
        assert_eq!(
            manager.jobs.keys().copied().collect::<HashSet<_>>(),
            original_keys
        );
    }

    #[test]
    fn eligibility_open_failure_skips_sessions_and_both_loaders_during_cooldown() {
        use std::cell::Cell;

        let (command_tx, command_rx) = mpsc::channel(MANAGER_CHANNEL_CAPACITY);
        let mut manager = TaskManager::new(command_tx, command_rx);
        let now = Instant::now();
        let user_id = UserId::new();
        manager
            .jobs
            .insert(user_sync_key(user_id), make_user_sync_job_state(now));
        let open_calls = Cell::new(0);
        let session_calls = Cell::new(0);

        let requests = manager.sync_user_transaction_jobs_with(
            now,
            Timestamp::UNIX_EPOCH,
            || {
                open_calls.set(open_calls.get() + 1);
                Err("open lookup failed".to_owned())
            },
            || {
                session_calls.set(session_calls.get() + 1);
                Ok(vec![user_id])
            },
        );
        assert!(requests.is_empty());
        assert_eq!((open_calls.get(), session_calls.get()), (1, 0));
        assert!(manager.jobs.contains_key(&user_sync_key(user_id)));

        let requests = manager.sync_user_transaction_jobs_with(
            now + Duration::from_secs(29),
            Timestamp::UNIX_EPOCH,
            || {
                open_calls.set(open_calls.get() + 1);
                Ok(Vec::new())
            },
            || {
                session_calls.set(session_calls.get() + 1);
                Ok(Vec::new())
            },
        );
        assert!(requests.is_empty());
        assert_eq!((open_calls.get(), session_calls.get()), (1, 0));
        assert!(manager.jobs.contains_key(&user_sync_key(user_id)));
    }

    #[test]
    fn eligibility_source_change_keeps_the_warning_episode() {
        let (command_tx, command_rx) = mpsc::channel(MANAGER_CHANNEL_CAPACITY);
        let mut manager = TaskManager::new(command_tx, command_rx);
        let now = Instant::now();
        manager.sync_user_transaction_jobs_with(
            now,
            Timestamp::UNIX_EPOCH,
            || Err("open lookup failed".to_owned()),
            || Ok(Vec::new()),
        );
        manager.sync_user_transaction_jobs_with(
            now + Duration::from_secs(30),
            Timestamp::UNIX_EPOCH,
            || Ok(Vec::new()),
            || Err("session lookup failed".to_owned()),
        );

        assert!(
            !manager
                .eligibility_refresh
                .ready(now + Duration::from_secs(59))
        );
        assert_eq!(
            manager
                .eligibility_refresh
                .failed(now + Duration::from_secs(299)),
            None
        );
        assert_eq!(
            manager
                .eligibility_refresh
                .failed(now + Duration::from_secs(300)),
            Some(4)
        );
    }

    #[test]
    fn eligibility_recovery_prunes_only_idle_ineligible_jobs() {
        let (command_tx, command_rx) = mpsc::channel(MANAGER_CHANNEL_CAPACITY);
        let mut manager = TaskManager::new(command_tx, command_rx);
        let now = Instant::now();
        let idle_user = UserId::new();
        let running_user = UserId::new();
        let pending_user = UserId::new();
        for user_id in [idle_user, running_user, pending_user] {
            let mut state = make_user_sync_job_state(now);
            state.running = user_id == running_user;
            state.pending = (user_id == pending_user).then(|| {
                user_sync_request(
                    user_id,
                    TransactionSyncRunId::new(),
                    TransactionSyncScope::User,
                )
            });
            manager.jobs.insert(user_sync_key(user_id), state);
        }
        for (seconds, open_fails) in [(0, true), (30, false)] {
            let requests = manager.sync_user_transaction_jobs_with(
                now + Duration::from_secs(seconds),
                Timestamp::UNIX_EPOCH,
                || {
                    if open_fails {
                        Err("open lookup failed".to_owned())
                    } else {
                        Ok(Vec::new())
                    }
                },
                || Err("session lookup failed".to_owned()),
            );
            assert!(requests.is_empty());
            assert!(manager.jobs.contains_key(&user_sync_key(idle_user)));
        }

        let requests = manager.sync_user_transaction_jobs_with(
            now + Duration::from_secs(60),
            Timestamp::UNIX_EPOCH,
            || Ok(Vec::new()),
            || Ok(Vec::new()),
        );
        assert!(requests.is_empty());
        assert!(!manager.jobs.contains_key(&user_sync_key(idle_user)));
        assert!(manager.jobs.contains_key(&user_sync_key(running_user)));
        assert!(manager.jobs.contains_key(&user_sync_key(pending_user)));
        assert!(
            manager
                .jobs
                .contains_key(&JobKey::app(JobId::SessionCleanup))
        );
        assert!(!manager.eligibility_refresh.recovered());
        assert!(
            manager
                .eligibility_refresh
                .ready(now + Duration::from_secs(60))
        );
    }

    #[test]
    fn display_values_are_human_readable() {
        assert_eq!(
            JobId::UserTransactionMonitor.to_string(),
            "UserTransactionMonitor"
        );
        assert_eq!(TriggerSource::ManualInternal.to_string(), "ManualInternal");
        assert_eq!(TriggerSource::AutoAdd.to_string(), "AutoAdd");
        assert_eq!(TriggerSource::AutoUpgrade.to_string(), "AutoUpgrade");
        assert_eq!(
            TriggerSource::AutoSessionRestore.to_string(),
            "AutoSessionRestore"
        );
        assert_eq!(TriggerSource::AutoFreshness.to_string(), "AutoFreshness");
    }

    #[test]
    fn transaction_sync_run_id_for_params_returns_sync_run_id() {
        let run_id = TransactionSyncRunId::new();
        let params = TriggerParams::UserTransactionMonitor(UserTransactionMonitorParams {
            run_id,
            scope: TransactionSyncScope::User,
        });

        assert_eq!(transaction_sync_run_id_for_params(params), Some(run_id));
        assert_eq!(
            transaction_sync_run_id_for_params(TriggerParams::SessionCleanup(SessionCleanupParams)),
            None
        );
    }
}
