// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

//! Horloge de référence du parc : heure du Hub maintenue par offset.
//!
//! Parité : `hub_socle/logging_config.py::HubClock` — offset = epoch_hub −
//! epoch_local, mesuré lors de la synchro (point médian request/réponse pour
//! absorber la latence réseau). Tant qu'aucune synchro n'a réussi, offset nul
//! → heure locale UTC (convention parc : UTC strict).
//!
//! Différences Rust assumées :
//! - mesures en millisecondes entières (`apply_epoch_ms(epoch_ms,
//!   t_before_ms, t_after_ms)`, signature du plan) ;
//! - état interne sous `Mutex` : le singleton [`HubClock::shared`] est
//!   immuable côté appelant (`Arc`), la mutation passe par `&self` ;
//! - [`HubClock::new`] public pour les tests — équivalent du
//!   `HubClock.reset()` Python sans état global à réinitialiser.

use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use chrono::{DateTime, Utc};

#[derive(Debug)]
struct ClockState {
    offset_seconds: f64,
    last_sync: Option<Instant>,
}

/// Horloge « heure du Hub » : offset appliqué à l'horloge locale UTC.
#[derive(Debug)]
pub struct HubClock {
    state: Mutex<ClockState>,
}

static SHARED: OnceLock<Arc<HubClock>> = OnceLock::new();

impl HubClock {
    /// Horloge neuve, offset nul (heure locale UTC).
    pub fn new() -> HubClock {
        HubClock {
            state: Mutex::new(ClockState {
                offset_seconds: 0.0,
                last_sync: None,
            }),
        }
    }

    /// Singleton partagé du process (créé au premier appel).
    /// Parité : `HubClock.shared()` (classe Python).
    pub fn shared() -> Arc<HubClock> {
        SHARED.get_or_init(|| Arc::new(HubClock::new())).clone()
    }

    /// Applique un `epoch_ms` du Hub, mesuré entre `t_before_ms` et
    /// `t_after_ms` (epochs locaux en ms, pris juste avant/après la requête).
    /// Le point médian absorbe la latence réseau. Retourne l'offset appliqué
    /// en secondes. Parité : `HubClock.apply_epoch_ms` (mesures Python en
    /// secondes flottantes, ici en millisecondes entières).
    pub fn apply_epoch_ms(&self, epoch_ms: i64, t_before_ms: i64, t_after_ms: i64) -> f64 {
        let hub_epoch_s = epoch_ms as f64 / 1000.0;
        let local_mid_s = (t_before_ms + t_after_ms) as f64 / 2000.0;
        let mut state = self.state.lock().expect("HubClock: mutex empoisonné");
        state.offset_seconds = hub_epoch_s - local_mid_s;
        state.last_sync = Some(Instant::now());
        state.offset_seconds
    }

    /// Offset courant (secondes). Parité : `HubClock.offset_seconds`.
    pub fn offset_seconds(&self) -> f64 {
        self.state
            .lock()
            .expect("HubClock: mutex empoisonné")
            .offset_seconds
    }

    /// True si au moins une synchro Hub a réussi.
    /// Parité : `HubClock.synced`.
    pub fn synced(&self) -> bool {
        self.state
            .lock()
            .expect("HubClock: mutex empoisonné")
            .last_sync
            .is_some()
    }

    /// Secondes (monotonic) depuis la dernière synchro réussie.
    /// Parité : `HubClock.age_seconds`.
    pub fn age_seconds(&self) -> Option<f64> {
        self.state
            .lock()
            .expect("HubClock: mutex empoisonné")
            .last_sync
            .map(|t| t.elapsed().as_secs_f64())
    }

    /// Heure « du Hub » estimée (UTC, timezone-aware).
    /// Parité : `HubClock.now_utc`.
    pub fn now_utc(&self) -> DateTime<Utc> {
        let offset_seconds = self.offset_seconds();
        Utc::now() + chrono::Duration::milliseconds((offset_seconds * 1000.0).round() as i64)
    }
}

impl Default for HubClock {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_impl_matches_new() {
        let a = HubClock::default();
        assert_eq!(a.offset_seconds(), 0.0);
        assert!(!a.synced());
    }
}
