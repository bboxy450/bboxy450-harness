// Copyright 2026 Boxy (bboxy450) and contributors.
// SPDX-License-Identifier: LicenseRef-bboxy450-Software-License-1.0-Draft
// Project: bboxy450-harness — https://github.com/bboxy450/bboxy450-harness
// License: https://github.com/bboxy450/bboxy450-harness/blob/main/LICENSE
// Credit copied/adapted/translated reuse accurately; independent inspiration credit requested.
// Policy: https://github.com/bboxy450/bboxy450-harness/blob/main/ATTRIBUTION.md

//! GUI face. The model and gateway bridge also build without a UI backend.
pub mod anim;
#[cfg(feature = "embedded")]
pub mod assets;
pub mod bridge;
pub mod budget;
pub mod chat_scroll;
#[cfg(feature = "embedded")]
pub mod layout_checks;
pub mod model;
pub mod options;
#[cfg(feature = "embedded")]
pub mod smoke;
#[cfg(feature = "embedded")]
pub mod view;
#[cfg(feature = "standalone")]
pub mod window;

#[cfg(feature = "embedded")]
pub mod rich;

#[cfg(feature = "embedded")]
pub mod chrome;
#[cfg(feature = "embedded")]
pub mod editor;
#[cfg(feature = "embedded")]
pub mod face;
#[cfg(feature = "embedded")]
pub mod menu;
#[cfg(feature = "embedded")]
pub mod stream_motion;
pub mod zoom;

#[cfg(feature = "embedded")]
pub mod attachments;

#[cfg(feature = "embedded")]
pub mod setup;
