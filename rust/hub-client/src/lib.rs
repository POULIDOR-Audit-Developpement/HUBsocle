// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

//! `hub-client` — contrat Hub en Rust, parité stricte avec le socle Python
//! `HUBsocle/backend/hub_socle/`.
//!
//! Crate incrémentale : les modules sont déclarés au fil des tâches du plan
//! « Variante Rust du template Hub » (registry, M2M, auth, etc. suivront).

pub mod clock;
pub mod config;
pub mod logging;
pub mod registry;
