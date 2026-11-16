// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

//! `hub-client` — contrat Hub en Rust, parité stricte avec le socle Python
//! `HUBsocle/backend/hub_socle/`.
//!
//! Crate incrémentale : les modules sont déclarés au fil des tâches du plan
//! « Variante Rust du template Hub » (registry, M2M, auth, etc. suivront).

pub mod app;
pub mod auth;
pub mod backup;
pub mod clock;
pub mod config;
pub mod core;
pub mod database;
pub mod logging;
pub mod m2m;
pub mod outbox;
pub mod registry;
pub mod state;

/// Services découverts via le Hub (re-export : `registry_discovery::Service`
/// résout aussi à la racine de la crate, cf. interface pinée Task 4).
pub use m2m::registry_discovery;
