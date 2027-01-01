//! Admission and execution control for externally submitted SPARQL.
//!
//! The Oxigraph API is synchronous and CPU/storage intensive. Running it
//! directly inside an Axum or MCP async handler pins a Tokio worker, while
//! allowing every request to enter simultaneously turns one expensive query
//! into a cell-wide OOM event. This module is the external boundary:
//!
//! - one process-wide semaphore bounds query + update concurrency;
//! - queries receive a server-clamped deadline and materialization ceiling;
//! - Oxigraph's real `CancellationToken` is fired on deadline or future drop;
//! - blocking evaluation runs on Tokio's blocking executor;
//! - a graph lease spans seed/open/evaluate/collect, fencing graph deletion,
//!   restore/swap, and persistence teardown. A query takes the shared
//!   lifecycle lease (it does not queue behind CRDT writers); only a seed walk,
//!   which writes the store, escalates to the hot-write lease.
//!
//! Update EXECUTION deliberately has no advertised deadline yet. Oxigraph
//! 0.5.9 propagates its cancellation token through query-pattern updates, but
//! does not consult it while executing pure INSERT DATA / DELETE DATA / CLEAR /
//! LOAD operations. Returning "timed out" while one of those operations keeps
//! running and later commits would be false and dangerous. Updates still cross
//! the shared semaphore, blocking executor, and graph lifecycle lease here.
//! What they do have is a deadline to START (the default query timeout): an
//! update that cannot get a permit and the graph lease in time is refused with
//! a capacity error before it has done anything, instead of queueing without
//! bound behind slow queries.

use crate::app_runtime::AppHandle;
use crate::app_runtime::Manager;
use crate::{
    app_error::{AppError, AppResult},
    crdt_engine::persistence_coordinator::{
        GraphPersistenceCoordinator, HotWriteLease, SharedLease,
    },
    rdf_query_service::SparqlQueryResult,
    rdf_service::{
        evaluate_seeded_query, run_sparql_query_service_controlled,
        run_sparql_query_service_shared, run_sparql_update_service, MutationResult, SparqlInput,
        SparqlUpdateInput,
    },
};
use oxigraph::sparql::CancellationToken;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

const CONCURRENCY_ENV: &str = "GARDEN_SPARQL_MAX_CONCURRENCY";
const DEFAULT_TIMEOUT_ENV: &str = "GARDEN_SPARQL_DEFAULT_TIMEOUT_MS";
const MAX_TIMEOUT_ENV: &str = "GARDEN_SPARQL_MAX_TIMEOUT_MS";

/// The floor and ceiling of the machine-sized default (O8): half the CPUs,
/// never fewer than 2 (the former fixed value) nor more than 4. An explicit
/// `GARDEN_SPARQL_MAX_CONCURRENCY` still wins.
const DEFAULT_CONCURRENCY: usize = 2;
const MAX_DEFAULT_CONCURRENCY: usize = 4;
const DEFAULT_TIMEOUT_MS: u64 = 30_000;
const MAX_TIMEOUT_MS: u64 = 120_000;
const MIN_TIMEOUT_MS: u64 = 100;

#[derive(Debug, Clone, Default)]
pub struct ExternalSparqlOptions {
    pub timeout_ms: Option<u64>,
    pub max_rows: Option<usize>,
    /// The `next` of a truncated SELECT page (`sparql_cursor`).
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffectiveQueryLimits {
    pub timeout: Duration,
    pub max_rows: usize,
}

pub struct SparqlAdmission {
    permits: Arc<Semaphore>,
    concurrency: usize,
    default_timeout: Duration,
    max_timeout: Duration,
}

impl SparqlAdmission {
    pub fn from_env() -> Self {
        let concurrency = positive_env_usize(CONCURRENCY_ENV).unwrap_or_else(default_concurrency);
        let max_timeout_ms = positive_env_u64(MAX_TIMEOUT_ENV)
            .unwrap_or(MAX_TIMEOUT_MS)
            .max(MIN_TIMEOUT_MS);
        let default_timeout_ms = positive_env_u64(DEFAULT_TIMEOUT_ENV)
            .unwrap_or(DEFAULT_TIMEOUT_MS)
            .clamp(MIN_TIMEOUT_MS, max_timeout_ms);
        Self::new(
            concurrency,
            Duration::from_millis(default_timeout_ms),
            Duration::from_millis(max_timeout_ms),
        )
    }

    fn new(concurrency: usize, default_timeout: Duration, max_timeout: Duration) -> Self {
        let concurrency = concurrency.clamp(1, Semaphore::MAX_PERMITS);
        let max_timeout = max_timeout.max(Duration::from_millis(MIN_TIMEOUT_MS));
        let default_timeout = default_timeout
            .max(Duration::from_millis(MIN_TIMEOUT_MS))
            .min(max_timeout);
        Self {
            permits: Arc::new(Semaphore::new(concurrency)),
            concurrency,
            default_timeout,
            max_timeout,
        }
    }

    pub fn effective_query_limits(&self, requested: ExternalSparqlOptions) -> EffectiveQueryLimits {
        let timeout = requested
            .timeout_ms
            .map(Duration::from_millis)
            .unwrap_or(self.default_timeout)
            .max(Duration::from_millis(MIN_TIMEOUT_MS))
            .min(self.max_timeout);
        let server_max_rows = crate::rdf_query_service::sparql_server_max_rows().max(1);
        let max_rows = requested
            .max_rows
            .unwrap_or(server_max_rows)
            .max(1)
            .min(server_max_rows);
        // A public-mode visitor's query (or a service's, made for one) gets
        // the lower public ceilings (`public.json` `sparql`).
        match crate::public_request::current_sparql_ceiling() {
            Some(ceiling) => EffectiveQueryLimits {
                timeout: timeout.min(ceiling.timeout),
                max_rows: max_rows.min(ceiling.max_rows),
            },
            None => EffectiveQueryLimits { timeout, max_rows },
        }
    }

    async fn acquire_before(
        &self,
        deadline: tokio::time::Instant,
    ) -> AppResult<OwnedSemaphorePermit> {
        match tokio::time::timeout_at(deadline, Arc::clone(&self.permits).acquire_owned()).await {
            Ok(Ok(permit)) => Ok(permit),
            Ok(Err(_)) => Err(AppError::internal("SPARQL admission semaphore closed")),
            Err(_) => Err(AppError::capacity(format!(
                "SPARQL admission deadline elapsed while {} operation(s) occupied the executor",
                self.concurrency
            ))),
        }
    }

    /// How long an update may wait to START (a permit, then the graph lease).
    /// The deadline ends when the update begins: Oxigraph 0.5.9 cannot cancel a
    /// pure INSERT DATA / DELETE DATA / CLEAR / LOAD, so a running update is
    /// never reported as timed out; it is either refused here, before any work,
    /// or it completes.
    fn update_start_deadline(&self) -> tokio::time::Instant {
        tokio::time::Instant::now() + self.default_timeout
    }
}

/// The fixed workspace overview queries run under the same admission and
/// cancellation rules as external SPARQL. Only user data contributes to the
/// overview. In particular, named ledger, seed and projection graphs are
/// excluded even when the caller is the owner.
pub async fn run_workspace_query(
    app: AppHandle,
    input: SparqlInput,
) -> AppResult<SparqlQueryResult> {
    let hidden = visitor_hidden_graphs(&app, &input.graph_id).await?;
    run_admitted_graph_read(
        app,
        input.graph_id.clone(),
        ExternalSparqlOptions::default(),
        move |store, max_rows, cancellation| {
            crate::rdf_query_service::execute_sparql_query_inner_hiding(
                store,
                &input.query,
                Some(max_rows.max(1)),
                None,
                Some(cancellation),
                hidden.as_deref().unwrap_or_default(),
                Some(&input.graph_id),
            )
            .map_err(AppError::rdf)
        },
    )
    .await
}

/// Workspace counts use a single pass over the visible graph ranges under
/// the same visitor mask, read lease, deadline and cancellation as SPARQL.
pub async fn count_workspace_resources(
    app: AppHandle,
    graph_id: String,
) -> AppResult<(usize, usize)> {
    let hidden = visitor_hidden_graphs(&app, &graph_id).await?;
    run_admitted_graph_read(
        app,
        graph_id.clone(),
        ExternalSparqlOptions::default(),
        move |store, _, cancellation| {
            crate::rdf_query_service::workspace_resource_counts(
                store,
                &graph_id,
                hidden.as_deref().unwrap_or_default(),
                &cancellation,
            )
            .map_err(AppError::rdf)
        },
    )
    .await
}

// Keep Some(empty) distinct from None. The former is still a public visitor.
async fn visitor_hidden_graphs(app: &AppHandle, graph_id: &str) -> AppResult<Option<Vec<String>>> {
    if crate::public_request::current_public_request().is_some() {
        crate::visitor_fence::hidden_graphs_for_public(app, graph_id)
            .await
            .map(Some)
            .map_err(AppError::storage)
    } else {
        Ok(None)
    }
}

/// Runs an external query without pinning the async runtime.
///
/// Deadline expiry cancels Oxigraph and then waits for the blocking worker to
/// observe cancellation before reporting 504. Dropping this future (for
/// example, because an HTTP client disconnected) also fires the token; the
/// blocking worker retains the semaphore + graph lease until it really exits.
pub async fn run_external_sparql_query(
    app: AppHandle,
    input: SparqlInput,
    requested: ExternalSparqlOptions,
) -> AppResult<SparqlQueryResult> {
    // A public request does not see what is in the Trash (W6, sealed exam C1).
    let hidden_graphs = visitor_hidden_graphs(&app, &input.graph_id).await?;
    // Paging (`sparql_cursor`): a cursor is verified before admission; the
    // page size is the cursor's, never above this caller's ceiling.
    let fingerprint = crate::sparql_cursor::query_fingerprint(
        &input.graph_id,
        &input.query,
        hidden_graphs.as_deref().unwrap_or_default(),
    );
    let page = requested
        .cursor
        .as_deref()
        .map(|cursor| crate::sparql_cursor::open(cursor, &input.graph_id, &fingerprint))
        .transpose()?;
    let requested = ExternalSparqlOptions {
        max_rows: requested
            .max_rows
            .or(page.as_ref().map(|page| page.page_size)),
        ..requested
    };
    let graph_id = input.graph_id.clone();
    let page_offset = page.as_ref().map(|page| page.offset);
    let worker_hidden = hidden_graphs;
    let (mut result, revision, page_size) = run_admitted_graph_read(
        app,
        graph_id.clone(),
        requested,
        move |store, max_rows, cancellation| {
            let (result, revision) = evaluate_seeded_query(
                store,
                &input,
                max_rows,
                page.as_ref(),
                cancellation,
                worker_hidden.as_deref(),
            )?;
            Ok((result, revision, max_rows))
        },
    )
    .await?;
    result.offset = page_offset;
    if result.truncated && result.result_type == "solutions" {
        if let Some(revision) = revision.as_deref() {
            result.next = Some(crate::sparql_cursor::mint(
                &graph_id,
                &fingerprint,
                page_offset.unwrap_or(0) + result.rows.len(),
                page_size,
                revision,
            ));
        }
    }
    Ok(result)
}

/// Shared scheduling for the native and SPARQL Protocol readers. Both consume
/// the same permit through serialization of their result values. The callback
/// runs once, only after the seed is current, and returns an owned reply.
/// Callers must authorize and bind the graph and enforce any visitor mask.
pub(crate) async fn run_admitted_graph_read<T: Send + 'static>(
    app: AppHandle,
    graph_id: String,
    requested: ExternalSparqlOptions,
    read: impl Fn(&oxigraph::store::Store, usize, CancellationToken) -> AppResult<T>
        + Send
        + Sync
        + 'static,
) -> AppResult<T> {
    let admission = app
        .try_state::<SparqlAdmission>()
        .ok_or_else(|| AppError::internal("SPARQL admission state is not installed"))?;
    let limits = admission.effective_query_limits(requested);
    let read = Arc::new(read);
    let started = Instant::now();
    let deadline = tokio::time::Instant::now() + limits.timeout;
    // A query only reads, so it takes the SHARED lifecycle lease: it still
    // fences graph deletion, restore and swap, but it neither waits for nor
    // blocks the hot-write holder (every CRDT apply). The seed walk writes the
    // store, so when the seed markers are stale (a document was saved since
    // the last query) the shared attempt reports it before writing anything,
    // and the query retakes the hot-write lease and walks, as before.
    let mut escalate = false;
    loop {
        let permit = admission.acquire_before(deadline).await?;
        let lease_started = crate::telemetry::timer();
        let lease = acquire_query_lease(&app, &graph_id, deadline, escalate).await?;
        record_query_lease(escalate, lease_started);
        let cancellation = CancellationToken::new();
        let mut cancel_on_drop = CancelOnDrop::new(cancellation.clone());
        let worker_cancellation = cancellation.clone();
        let worker_app = app.clone();
        let worker_graph = graph_id.clone();
        let worker_read = Arc::clone(&read);
        let max_rows = limits.max_rows;

        let mut worker = tokio::task::spawn_blocking(crate::telemetry::blocking(move || {
            let _permit = permit;
            match lease {
                QueryLease::Shared(shared) => {
                    let _shared = shared;
                    run_sparql_query_service_shared(
                        worker_app,
                        &worker_graph,
                        worker_cancellation,
                        |store, token| worker_read(store, max_rows, token),
                    )
                }
                QueryLease::HotWrite(graph_lease) => {
                    let result = run_sparql_query_service_controlled(
                        worker_app,
                        &worker_graph,
                        worker_cancellation,
                        |store, token| worker_read(store, max_rows, token),
                    );
                    if result.is_ok() {
                        if let Some(graph_lease) = graph_lease.as_ref() {
                            graph_lease.declare_rdf_writes_self_tracked();
                        }
                    }
                    let _graph_lease = graph_lease;
                    result.map(Some)
                }
            }
        }));

        match tokio::time::timeout_at(deadline, &mut worker).await {
            Ok(joined) => {
                cancel_on_drop.disarm();
                let Some(result) = joined.map_err(join_error)?? else {
                    // The shared attempt found the seed stale and wrote
                    // nothing; its permit and lease are released.
                    escalate = true;
                    continue;
                };
                return Ok(result);
            }
            Err(_) => {
                cancellation.cancel();
                // Do not detach a still-running engine and call that a timeout.
                // The permit + graph lease remain inside the worker until actual
                // Oxigraph cancellation has unwound the iterator.
                let _ = worker.await.map_err(join_error)?;
                cancel_on_drop.disarm();
                return Err(AppError::deadline(format!(
                    "SPARQL query exceeded the server deadline of {} ms (elapsed {} ms) and was cancelled",
                    limits.timeout.as_millis(),
                    started.elapsed().as_millis()
                )));
            }
        }
    }
}

/// The graph lease a query runs under.
enum QueryLease {
    /// Shared lifecycle lease: reads only, never walks the seed.
    Shared(Option<SharedLease>),
    /// Hot-write lease: the seed walk may write the store.
    HotWrite(Option<HotWriteLease>),
}

async fn acquire_query_lease(
    app: &AppHandle,
    graph_id: &str,
    deadline: tokio::time::Instant,
    hot_write: bool,
) -> AppResult<QueryLease> {
    if hot_write {
        return acquire_graph_lease_before(app, graph_id, deadline, "SPARQL admission")
            .await
            .map(QueryLease::HotWrite);
    }
    match app.try_state::<GraphPersistenceCoordinator>() {
        Some(coordinator) => {
            match tokio::time::timeout_at(deadline, coordinator.acquire_lifecycle_shared(graph_id))
                .await
            {
                Ok(lease) => lease
                    .map(|lease| QueryLease::Shared(Some(lease)))
                    .map_err(AppError::storage),
                Err(_) => Err(AppError::capacity(format!(
                    "SPARQL admission deadline elapsed waiting for graph lifecycle lease {graph_id}"
                ))),
            }
        }
        None => Ok(QueryLease::Shared(None)),
    }
}

/// Telemetry only: which lease a query took and how long it waited. Costs a
/// branch when telemetry is off (`timer()` is `None`); records no query text.
fn record_query_lease(hot_write: bool, started: Option<Instant>) {
    if started.is_some() {
        let kind = if hot_write { "hot_write" } else { "shared" };
        let span = tracing::info_span!(target: "gardend_otel", "sparql.lease",
            sophia.sparql.lease.kind = kind,
            sophia.sparql.lease.wait_ms = crate::telemetry::elapsed_ms(started));
        drop(span);
    }
}

/// Runs an external update on the blocking executor under bounded admission
/// and the graph lifecycle lease.
///
/// No deadline is accepted here until every Oxigraph update operation is
/// cooperatively cancellable. This function awaits the real commit/failure,
/// so a 200 response is truthful.
///
/// Callers record it as an authored write through `sparql_authored_update::run_external_sparql_update`.
pub async fn run_external_sparql_update_unrecorded(
    app: AppHandle,
    input: SparqlUpdateInput,
) -> AppResult<MutationResult> {
    crate::restore_guard::require_no_active_restore(&app, &input.graph_id)
        .map_err(AppError::conflict)?;
    let admission = app
        .try_state::<SparqlAdmission>()
        .ok_or_else(|| AppError::internal("SPARQL admission state is not installed"))?;
    let start_deadline = admission.update_start_deadline();
    let permit = admission.acquire_before(start_deadline).await?;
    let graph_lease =
        acquire_graph_lease_before(&app, &input.graph_id, start_deadline, "SPARQL admission")
            .await?;
    // Close the race in which restore engages its guard while this update is
    // waiting for either admission or the graph lease. If this check wins,
    // the worker retains the graph lease and finishes before restore can
    // enter; if restore's guard wins, this update is rejected instead of
    // applying to freshly restored state.
    crate::restore_guard::require_no_active_restore(&app, &input.graph_id)
        .map_err(AppError::conflict)?;
    let worker_app = app.clone();
    tokio::task::spawn_blocking(crate::telemetry::blocking(move || {
        let _permit = permit;
        let _graph_lease = graph_lease;
        run_sparql_update_service(worker_app, input)
    }))
    .await
    .map_err(join_error)?
}

/// Runs an external statement load (the `rdf_load` tool, `POST /api/rdf/load`,
/// the RDF file import) on the blocking executor under the graph lifecycle
/// lease, as [`run_external_sparql_update_unrecorded`] runs an update.
///
/// A load is a write to the graph's store. Without the lease it ran beside a
/// lifecycle-exclusive holder (duplicate, archive export, restore) and its
/// statements could land in the middle of that holder's read. With it, a load
/// waits for the holder, and is refused before any work when the update start
/// deadline passes first, as an update is. It takes no evaluation permit: a
/// load evaluates no query.
///
/// Callers record it as an authored write, as they did
/// (`source_sync::record_authored_write`).
pub async fn run_external_rdf_load(
    app: AppHandle,
    options: crate::rdf_service::RdfLoadOptions,
    input: crate::rdf_service::RdfLoadInput,
) -> AppResult<crate::rdf_service::RdfLoadReceipt> {
    let deadline = app
        .try_state::<SparqlAdmission>()
        .map(|admission| admission.update_start_deadline());
    let graph_lease = match deadline {
        Some(deadline) => {
            acquire_graph_lease_before(&app, &input.graph_id, deadline, "RDF load").await?
        }
        None => acquire_graph_lease(&app, &input.graph_id).await?,
    };
    tokio::task::spawn_blocking(crate::telemetry::blocking(move || {
        let _graph_lease = graph_lease;
        options.load(app, input)
    }))
    .await
    .map_err(|error| AppError::internal(format!("RDF load blocking worker failed: {error}")))?
}

async fn acquire_graph_lease_before(
    app: &AppHandle,
    graph_id: &str,
    deadline: tokio::time::Instant,
    who: &str,
) -> AppResult<Option<crate::crdt_engine::persistence_coordinator::HotWriteLease>> {
    match tokio::time::timeout_at(deadline, acquire_graph_lease(app, graph_id)).await {
        Ok(result) => result,
        Err(_) => Err(AppError::capacity(format!(
            "{who} deadline elapsed waiting for graph lifecycle lease {graph_id}"
        ))),
    }
}

async fn acquire_graph_lease(
    app: &AppHandle,
    graph_id: &str,
) -> AppResult<Option<crate::crdt_engine::persistence_coordinator::HotWriteLease>> {
    match app.try_state::<GraphPersistenceCoordinator>() {
        Some(coordinator) => coordinator
            .acquire_hot_write(graph_id)
            .await
            .map(Some)
            .map_err(AppError::storage),
        None => Ok(None),
    }
}

fn join_error(error: tokio::task::JoinError) -> AppError {
    AppError::internal(format!("SPARQL blocking worker failed: {error}"))
}

/// Permits sized to the machine: `ncpu / 2`, clamped to `2..=4`. A query is one
/// CPU-bound blocking thread, so permits beyond half the cores only trade
/// queueing for contention with the async runtime.
pub fn concurrency_for_cpus(ncpu: usize) -> usize {
    (ncpu / 2).clamp(DEFAULT_CONCURRENCY, MAX_DEFAULT_CONCURRENCY)
}

fn default_concurrency() -> usize {
    concurrency_for_cpus(
        std::thread::available_parallelism()
            .map(|cpus| cpus.get())
            .unwrap_or(DEFAULT_CONCURRENCY),
    )
}

fn positive_env_usize(name: &str) -> Option<usize> {
    std::env::var(name)
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|value| *value > 0)
}

fn positive_env_u64(name: &str) -> Option<u64> {
    std::env::var(name)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|value| *value > 0)
}

struct CancelOnDrop {
    cancellation: CancellationToken,
    armed: bool,
}

impl CancelOnDrop {
    fn new(cancellation: CancellationToken) -> Self {
        Self {
            cancellation,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.cancellation.cancel();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_limits_are_server_clamped() {
        let admission = SparqlAdmission::new(2, Duration::from_secs(5), Duration::from_secs(10));
        let server_max_rows = crate::rdf_query_service::sparql_server_max_rows();
        assert_eq!(
            SparqlAdmission::new(usize::MAX, Duration::from_secs(5), Duration::from_secs(10))
                .concurrency,
            Semaphore::MAX_PERMITS
        );

        assert_eq!(
            admission.effective_query_limits(ExternalSparqlOptions::default()),
            EffectiveQueryLimits {
                timeout: Duration::from_secs(5),
                max_rows: server_max_rows,
            }
        );
        assert_eq!(
            admission.effective_query_limits(ExternalSparqlOptions {
                timeout_ms: Some(99_000),
                max_rows: Some(server_max_rows.saturating_mul(2)),
                cursor: None,
            }),
            EffectiveQueryLimits {
                timeout: Duration::from_secs(10),
                max_rows: server_max_rows,
            }
        );
        assert_eq!(
            admission.effective_query_limits(ExternalSparqlOptions {
                timeout_ms: Some(0),
                max_rows: Some(0),
                cursor: None,
            }),
            EffectiveQueryLimits {
                timeout: Duration::from_millis(MIN_TIMEOUT_MS),
                max_rows: 1,
            }
        );
    }

    #[test]
    fn dropping_guard_fires_real_oxigraph_token() {
        let token = CancellationToken::new();
        {
            let _guard = CancelOnDrop::new(token.clone());
            assert!(!token.is_cancelled());
        }
        assert!(token.is_cancelled());
    }

    #[test]
    fn default_permits_follow_the_machine_and_stay_in_bounds() {
        assert_eq!(concurrency_for_cpus(1), 2);
        assert_eq!(
            concurrency_for_cpus(4),
            2,
            "a 4 vCPU box keeps the former 2"
        );
        assert_eq!(concurrency_for_cpus(6), 3);
        assert_eq!(concurrency_for_cpus(16), 4);
        assert_eq!(concurrency_for_cpus(256), 4);
        assert!(default_concurrency() >= 2);
    }

    #[tokio::test]
    async fn an_update_that_cannot_start_in_time_is_refused_before_it_runs() {
        let admission = SparqlAdmission::new(1, Duration::from_millis(150), Duration::from_secs(1));
        let _slow_query = admission
            .acquire_before(admission.update_start_deadline())
            .await
            .unwrap();
        let started = Instant::now();
        let refused = admission
            .acquire_before(admission.update_start_deadline())
            .await;
        assert!(
            matches!(refused, Err(error) if error.kind() == crate::app_error::AppErrorKind::Capacity)
        );
        assert!(started.elapsed() < Duration::from_secs(2), "bounded wait");
    }

    #[tokio::test]
    async fn shared_semaphore_bounds_queries_and_updates() {
        let admission = SparqlAdmission::new(1, Duration::from_secs(1), Duration::from_secs(1));
        let first = admission
            .acquire_before(tokio::time::Instant::now() + Duration::from_secs(1))
            .await
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_millis(25);
        let blocked = admission.acquire_before(deadline).await;
        assert!(
            matches!(blocked, Err(error) if error.kind() == crate::app_error::AppErrorKind::Capacity)
        );
        drop(first);
        admission
            .acquire_before(tokio::time::Instant::now() + Duration::from_secs(1))
            .await
            .unwrap();
    }
}
