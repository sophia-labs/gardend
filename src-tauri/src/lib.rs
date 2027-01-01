//! A thin shell over `garden-app` (and `garden-engine` below it): the public face, the modules `tests/` and the `gardend`
//! example reach through `garden_lib::`.
#![recursion_limit = "512"]

pub use garden_app::{
    app_runtime, conversation_archive, crdt_engine, observatory, self_update, storage_format,
};
pub use garden_app::{headless, selfhost};
