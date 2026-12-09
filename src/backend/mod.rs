// Copyright 2026 Boxy (bboxy450) and contributors.
// SPDX-License-Identifier: LicenseRef-bboxy450-Software-License-1.0-Draft
// Project: bboxy450-harness — https://github.com/bboxy450/bboxy450-harness
// License: https://github.com/bboxy450/bboxy450-harness/blob/main/LICENSE
// Credit copied/adapted/translated reuse accurately; independent inspiration credit requested.
// Policy: https://github.com/bboxy450/bboxy450-harness/blob/main/ATTRIBUTION.md

//! Session backends other than the engine: each replaces the session actor behind the
//! same Gateway, so every face renders it unchanged.
#[cfg(feature = "acp-agent")]
pub mod acp_agent;
#[cfg(feature = "acp-agent")]
mod acp_permissions;
