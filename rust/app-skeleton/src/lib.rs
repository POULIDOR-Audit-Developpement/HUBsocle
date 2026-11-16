// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

//! `app-skeleton` — squelette d'app fine Rust (miroir canari).
//!
//! Lib exposant le routeur métier démo ([`items`]) ; le binaire `main.rs`
//! assemble socle + métier (usage piné ruling G4 : register en fond, serve
//! immédiat). INITIALISE v2 `--backend rust` distribue une copie tokenisée
//! de cette crate en `backend/` de l'app générée (tests absents : ils
//! vivent ici, cf. `tests/test_items.rs`).

pub mod items;
