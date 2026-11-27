//! Isolated Linux account-preview contract fixture.
//!
//! This crate is not a dependency or Cargo feature of `kelp-desktop`. Its
//! synthetic signing keys, HTTP endpoints, and tests must never become an
//! authentication configuration for a distributable Kelp application.

#![cfg(target_os = "linux")]

pub mod auth;
pub mod session;

#[cfg(test)]
mod inference_boundary;
#[cfg(test)]
mod stream_boundary;
