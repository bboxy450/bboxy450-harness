// Copyright 2026 Boxy (bboxy450) and contributors.
// SPDX-License-Identifier: LicenseRef-bboxy450-Software-License-1.0-Draft
// Project: bboxy450-harness — https://github.com/bboxy450/bboxy450-harness
// License: https://github.com/bboxy450/bboxy450-harness/blob/main/LICENSE
// Credit copied/adapted/translated reuse accurately; independent inspiration credit requested.
// Policy: https://github.com/bboxy450/bboxy450-harness/blob/main/ATTRIBUTION.md

#![allow(clippy::disallowed_methods)] // IO modules; GUI frame modules deny this lint.

//! One core, one event log, and protocol consumers for every face.

pub mod dream;
mod interrupt;
pub mod protocol;
pub mod vcs;

pub mod capability;
pub mod decision;
pub mod process;
pub mod redact;
pub mod runtime;
pub mod store;

pub mod onboarding;
pub mod provider;

pub mod plugin;
pub mod policy;

pub mod tools;

pub mod gateway;

#[cfg(feature = "acp-agent")]
pub mod backend;
pub mod engine;
pub mod import;

pub mod frontends;

pub mod context;

pub mod mcp;
pub mod python_execute;
pub mod screen;
