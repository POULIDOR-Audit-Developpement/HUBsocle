// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

//! Tests horloge Hub + logging format socle (parité `logging_config.py`).
//!
//! Tests sans réseau : les instants sont injectés en millisecondes et le
//! détecteur d'IP n'émet aucun paquet (connect() UDP d'interface seulement).

use std::sync::Arc;

use chrono::{Duration, TimeZone, Utc};

use hub_client::clock::HubClock;
use hub_client::logging::hub_timestamp;

/// Vérifie `^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z$` sans la crate
/// `regex` (hors deps du groupe).
fn assert_iso_hub_timestamp(s: &str) {
    assert_eq!(s.len(), 24, "longueur attendue 24, obtenu {s:?}");
    for (i, b) in s.bytes().enumerate() {
        match i {
            4 | 7 => assert_eq!(b, b'-', "séparateur date attendu en {i} : {s:?}"),
            10 => assert_eq!(b, b'T', "séparateur T attendu en {i} : {s:?}"),
            13 | 16 => assert_eq!(b, b':', "deux-points attendus en {i} : {s:?}"),
            19 => assert_eq!(b, b'.', "point décimal attendu en {i} : {s:?}"),
            23 => assert_eq!(b, b'Z', "suffixe Z attendu en {i} : {s:?}"),
            _ => assert!(b.is_ascii_digit(), "chiffre attendu en {i} : {s:?}"),
        }
    }
}

#[test]
fn test_timestamp_format() {
    // Exemple de la doc Python (logging_config.py:19)
    let dt = Utc.with_ymd_and_hms(2026, 10, 4, 12, 34, 56).unwrap() + Duration::milliseconds(789);
    assert_eq!(hub_timestamp(dt), "2026-10-04T12:34:56.789Z");
    assert_iso_hub_timestamp(&hub_timestamp(dt));
    // Heure courante : même forme ISO socle
    assert_iso_hub_timestamp(&hub_timestamp(Utc::now()));
}

#[test]
fn test_timestamp_millis_truncation() {
    // Parité : microsecond // 1000 (HubTimeFormatter.formatTime)
    let dt =
        Utc.with_ymd_and_hms(2026, 10, 4, 12, 34, 56).unwrap() + Duration::microseconds(789_999);
    assert_eq!(hub_timestamp(dt), "2026-10-04T12:34:56.789Z");
}

#[test]
fn test_offset_midpoint() {
    // Hub = +120 s, before/after symétriques → offset 120.0
    let clock = HubClock::new();
    let local_ms = 1_000_000i64; // 1000.0 s
    let offset = clock.apply_epoch_ms(local_ms + 120_000, local_ms, local_ms);
    assert_eq!(offset, 120.0);
    assert_eq!(clock.offset_seconds(), 120.0);
    assert!(clock.synced());
    assert!(clock.age_seconds().unwrap() < 1.0);
}

#[test]
fn test_offset_midpoint_asymmetric() {
    // Le point médian absorbe la latence : mesure entre 1000.0 s et 1002.0 s
    // → milieu 1001.0 s ; hub annonce 1061.0 s → offset +60.0
    let clock = HubClock::new();
    let offset = clock.apply_epoch_ms(1_061_000, 1_000_000, 1_002_000);
    assert_eq!(offset, 60.0);
}

#[test]
fn test_negative_offset() {
    // Hub en retard sur l'horloge locale → offset négatif
    let clock = HubClock::new();
    let offset = clock.apply_epoch_ms(940_000, 1_000_000, 1_000_000);
    assert_eq!(offset, -60.0);
    assert_eq!(clock.offset_seconds(), -60.0);
}

#[test]
fn test_default_offset_zero_and_fallback_local_utc() {
    // Tant qu'aucune synchro n'a réussi : offset 0 → heure locale UTC
    let clock = HubClock::new();
    assert_eq!(clock.offset_seconds(), 0.0);
    assert!(!clock.synced());
    assert_eq!(clock.age_seconds(), None);
    let delta_ms = (clock.now_utc() - Utc::now()).num_milliseconds();
    assert!(delta_ms.abs() < 2000, "delta={delta_ms} ms, attendu ~0");
}

#[test]
fn test_now_utc_applies_offset() {
    let clock = HubClock::new();
    clock.apply_epoch_ms(1_120_000, 1_000_000, 1_000_000); // +120 s
    let delta_ms = (clock.now_utc() - Utc::now()).num_milliseconds();
    let expected = clock.offset_seconds() * 1000.0; // 120_000 ms
    assert!(
        (delta_ms as f64 - expected).abs() < 1500.0,
        "delta={delta_ms} ms, attendu ~{expected} ms"
    );
}

#[test]
fn test_shared_singleton() {
    let a = HubClock::shared();
    let b = HubClock::shared();
    assert!(Arc::ptr_eq(&a, &b));
}
