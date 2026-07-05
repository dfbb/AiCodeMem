//! Web module: Bearer-token auth, CSRF guards, REST API handlers, axum server.
pub mod auth;
pub mod guard;
pub mod routes;
pub mod runtime;
pub mod server;
pub mod static_assets;

pub use runtime::WebRuntime;
pub use server::serve;
