//! Shared domain types, configuration and error model for **EdgeWasm-Runtime**.
//!
//! This crate is dependency-light by design: every other crate
//! (`edgewasm-runtime`, `edgewasm-gateway`, `edgewasm-cli`) builds on the
//! vocabulary defined here so each subsystem can be reasoned about and tested
//! in isolation.
//!
//! | module     | responsibility                                              |
//! |------------|-------------------------------------------------------------|
//! | [`error`]  | canonical, machine-readable error taxonomy                  |
//! | [`types`]  | domain types: function identity, invocation req/resp        |
//! | [`version`]| single source of truth for version strings                  |

pub mod error;
pub mod types;
pub mod version;
