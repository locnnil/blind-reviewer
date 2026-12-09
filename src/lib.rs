//! Host orchestrator for the blind implement/review loop.
//!
//! Two coding agents run in separate Workshop projects: the implementer
//! (helping "Alex") and the reviewer (helping "Sam"). Neither knows the other
//! is a tool. This crate moves sanitized patches one way and rendered reviews
//! the other, decides whose turn it is, and escalates to the operator when the
//! loop stalls. See `blind-review-loop.md` for the design.

pub mod agent;
pub mod backlog;
pub mod config;
pub mod error;
pub mod exec;
pub mod git;
pub mod glob;
pub mod orchestrator;
pub mod patch;
pub mod pin;
pub mod prompt;
pub mod review;
pub mod sanitize;
pub mod scan;
pub mod setup;
pub mod sha256;
pub mod state;
pub mod ticket;
pub mod util;
pub mod workshop;
