//! `local_service_host` in the app: the engine's, plus the child-process entry the supervision tests re-run THIS test binary
//! as. A test binary runs only its own tests, so `local_service_host::child::child_main` must exist in the app's binary too.

pub use garden_engine::local_service_host::*;

#[cfg(all(test, feature = "headless"))]
pub mod child {
    pub use garden_engine::local_service_host::child::*;

    /// The entry point of the re-run test binary (the engine's runs in the engine's binary; this one in the app's).
    #[test]
    #[ignore = "a child process of the supervision tests, not a test of its own"]
    fn child_main() {
        run_child_role()
    }
}
