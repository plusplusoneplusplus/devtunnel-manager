//! The decisions the Dev Tunnels sidecar makes, as plain functions proved with
//! [Verus](https://github.com/verus-lang/verus) for all inputs: how long to wait before
//! reconnecting, when a token needs renewal, and which tunnel references are valid.
//! `README.md` lists what is proved and what is assumed.

#![forbid(unsafe_code)]
// Verus knows the plain forms; clippy's shorter ones have no specification.
#![allow(
    clippy::implicit_saturating_add,
    clippy::len_zero,
    clippy::manual_range_contains
)]

pub mod retry;
pub mod tunnel_ref;

#[cfg(test)]
mod tests;
