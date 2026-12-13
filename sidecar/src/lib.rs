//! `devtunnel-sidecar`: a standalone Rust implementation of the Microsoft Dev
//! Tunnels client primitives.
//!
//! It talks to the public Dev Tunnels service directly instead of shelling out
//! to the `devtunnel` CLI:
//!
//! - [`auth`]: sign-in with GitHub, Microsoft Entra ID or the Azure CLI, on top of
//!   auth-sdk (OAuth flows, token refresh, OS credential store).
//! - [`store`]: the session file (who is signed in; no secrets).
//! - [`jwt`]: unverified parsing of tunnel access token claims (expiry, scopes).
//! - [`api`]: the tunnel management REST API (tunnels, ports, endpoints, tokens).
//! - [`contracts`]: the JSON data contracts shared with the service.
//! - [`relay`]: hosting and connecting through the relay, with reconnect
//!   (wire protocol from Microsoft's `tunnels` crate).
//!
//! The protocol shapes follow Microsoft's MIT-licensed SDKs in
//! <https://github.com/microsoft/dev-tunnels>.

pub mod api;
pub mod auth;
pub mod contracts;
pub mod error;
pub mod jwt;
pub mod relay;
pub mod store;
pub mod tunnel_ref;
#[cfg(feature = "ui")]
pub mod ui;

pub use error::{Error, Result};

/// User agent sent on every request.
pub const USER_AGENT: &str = concat!("devtunnel-sidecar/", env!("CARGO_PKG_VERSION"));
