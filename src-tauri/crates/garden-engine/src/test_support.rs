//! The managed state of an app handle, and the harness that tests of every crate above the engine build their handles
//! from.
//!
//! `register_managed_state` and `HeadlessReadiness` are production code: `tauri_runtime::setup_core` (in `garden-app`)
//! calls the first, and `wait_for_headless_readiness` waits on the second. They sit here, beside the harness, because the
//! harness must register exactly the state production registers, and the engine is the lowest crate that can name all of
//! it. The three harness functions exist only when the engine is compiled for a test, or with the `test-support`
//! feature (which `garden-app`'s dev-dependency turns on, and no shipped build does).

use crate::app_runtime::{AppHandle, Manager};
use crate::{
    active_documents::ActiveDocumentRegistry, cell_graph_boundary::CellGraphBoundary,
    crdt_queue::CrdtOperationQueue, restore_guard::RestoreGuardState,
};

/// One cell's boot readiness: completed once with the result of the headless bootstrap, awaited by `wait`.
#[cfg(not(feature = "desktop"))]
#[derive(Default)]
pub struct HeadlessReadiness {
    pub result: std::sync::Mutex<Option<Result<(), String>>>,
    pub changed: tokio::sync::Notify,
}

#[cfg(not(feature = "desktop"))]
impl HeadlessReadiness {
    pub fn complete(&self, result: Result<(), String>) {
        *self
            .result
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(result);
        self.changed.notify_waiters();
    }

    pub async fn wait(&self) -> Result<(), String> {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if let Some(result) = self
                .result
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
            {
                return result;
            }
            changed.await;
        }
    }
}

pub fn register_managed_state(handle: &AppHandle, cell_graph: std::sync::Arc<CellGraphBoundary>) {
    handle.manage(cell_graph);
    let lifecycle = std::sync::Arc::new(crate::cell_lifecycle::CellLifecycle::new());
    crate::cell_lifecycle::install_process_lifecycle(&lifecycle);
    handle.manage(lifecycle);
    handle.manage(CrdtOperationQueue::default());
    handle.manage(ActiveDocumentRegistry::default());
    handle.manage(std::sync::Arc::new(RestoreGuardState::default()));
    handle.manage(crate::crdt_engine::rooms::RoomRegistry::default());
    #[cfg(not(feature = "desktop"))]
    handle.manage(std::sync::Arc::new(HeadlessReadiness::default()));
    handle.manage(
        crate::crdt_engine::persistence_coordinator::GraphPersistenceCoordinator::default(),
    );
    handle.manage(crate::sparql_admission::SparqlAdmission::from_env());
}

/// Test-only: build an isolated native headless app handle for tests.
///
/// `with_state=true` also registers the CRDT queue + room registry so
/// `enqueue_crdt_operation` drains through the in-process executor.
#[cfg(all(any(test, feature = "test-support"), feature = "headless"))]
pub fn build_mock_app_for_tests(with_state: bool) -> AppHandle {
    let app = crate::app_runtime::App::new();
    let handle = app.handle().clone();
    if with_state {
        register_managed_state(
            &handle,
            std::sync::Arc::new(CellGraphBoundary::for_test(None)),
        );
    }
    handle
}

#[cfg(all(any(test, feature = "test-support"), feature = "headless"))]
pub fn build_mock_cell_app_for_tests(
    owner_graph_id: &str,
    owner_principal: &str,
    graph_generation: u64,
) -> AppHandle {
    let app = crate::app_runtime::App::new();
    let handle = app.handle().clone();
    register_managed_state(
        &handle,
        std::sync::Arc::new(CellGraphBoundary::for_test_binding(
            owner_graph_id,
            owner_principal,
            graph_generation,
        )),
    );
    handle
}

/// Test-only: the ONE process-wide mutex for headless tests that set
/// `GARDEN_PROFILE_DIR` (a process-global env var) and write into a shared graph
/// dir. A per-module mutex is insufficient — different test modules would hold
/// different mutexes and still race the env var. Every such test must lock THIS
/// mutex so their profiles cannot stomp each other.
#[cfg(all(any(test, feature = "test-support"), feature = "headless"))]
pub fn profile_env_serial() -> &'static std::sync::Mutex<()> {
    static T: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    T.get_or_init(|| std::sync::Mutex::new(()))
}
