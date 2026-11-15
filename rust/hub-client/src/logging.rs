// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

//! Configuration de logging centralisée — horodatée à l'heure du Hub.
//!
//! Parité : `hub_socle/logging_config.py` — convention parc (règle 10) :
//! UTC strict, horodatage sourcé de [`crate::clock::HubClock`] (autorité
//! temps du parc, offset rafraîchi via l'endpoint `/api/system/time` du Hub).
//! Fallback : tant qu'aucune synchro n'a réussi, l'horloge locale UTC est
//! utilisée.
//!
//! Format de ligne (identique au socle) :
//!
//! ```text
//! 2026-10-04T12:34:56.789Z | INFO     | app.hub_client | message
//! ```
//!
//! Différence Rust assumée : niveaux `tracing` (`WARN`, 4 caractères) au
//! lieu de `logging` Python (`WARNING`) — colonne `LEVEL-8` alignée à gauche
//! à 8 caractères dans les deux cas.

use std::fmt;

use chrono::{DateTime, Utc};
use tracing::{Event, Subscriber};
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::EnvFilter;

use crate::clock::HubClock;

/// Horodatage socle : `%Y-%m-%dT%H:%M:%S.mmmZ` (UTC, millisecondes).
/// Parité : `HubTimeFormatter.formatTime` (millisecondes = microsecondes //
/// 1000, troncature).
pub fn hub_timestamp(dt: DateTime<Utc>) -> String {
    format!(
        "{}.{:03}Z",
        dt.format("%Y-%m-%dT%H:%M:%S"),
        dt.timestamp_subsec_millis()
    )
}

/// Ligne de log socle : `<ts> | <LEVEL-8> | <name> | <msg>`.
/// Parité : `LOG_FORMAT = "%(asctime)s | %(levelname)-8s | %(name)s | %(message)s"`.
fn format_line(ts: &str, level8: &str, name: &str, message: &str) -> String {
    format!("{} | {:<8} | {} | {}", ts, level8, name, message)
}

/// Formatter tracing reproduisant le format ligne socle.
struct SocleFormat;

impl<S, N> FormatEvent<S, N> for SocleFormat
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        let meta = event.metadata();
        // Timestamp sourcé de l'horloge Hub (fallback : heure locale UTC).
        let ts = hub_timestamp(HubClock::shared().now_utc());
        // Préambule `<ts> | <LEVEL-8> | <name> | ` puis message (champs
        // structurés tracing, usage : tracing::info!("message")).
        write!(
            writer,
            "{}",
            format_line(&ts, &format!("{:<8}", meta.level()), meta.target(), "")
        )?;
        ctx.format_fields(writer.by_ref(), event)?;
        writeln!(writer)
    }
}

/// Configure le subscriber global `tracing` avec le format ligne socle
/// (stdout). Niveau : argument explicite > `LOG_LEVEL` (env) > `INFO` —
/// parité `_resolve_level` ; niveau invalide → `INFO`. Idempotent :
/// ré-appeler ne remplace pas un subscriber déjà posé (`try_init`).
pub fn init_logging(level: &str) {
    let directive = if level.trim().is_empty() {
        std::env::var("LOG_LEVEL").unwrap_or_else(|_| "info".to_string())
    } else {
        level.trim().to_string()
    };
    let filter = EnvFilter::try_new(directive).unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .event_format(SocleFormat)
        // Format custom : aucune couleur émise (avec_ansi n'expose pas sur ce
        // builder) — logs conteneur propres, parité lignes plates Python.
        .with_writer(std::io::stdout)
        .try_init();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_line_parite_socle() {
        // Colonne LEVEL-8 : "INFO" (4) + 4 espaces = 8, alignée à gauche
        // (parité `%(levelname)-8s`).
        let line = format_line(
            "2026-10-04T12:34:56.789Z",
            "INFO",
            "app.hub_client",
            "message",
        );
        assert_eq!(
            line,
            "2026-10-04T12:34:56.789Z | INFO     | app.hub_client | message"
        );
    }

    #[test]
    fn test_level_padding_8() {
        assert_eq!(format!("{:<8}", "INFO"), "INFO    ");
        assert_eq!(format!("{:<8}", "WARN"), "WARN    ");
        assert_eq!(format!("{:<8}", "ERROR").len(), 8);
        assert_eq!(format!("{:<8}", "DEBUG").len(), 8);
        assert_eq!(format!("{:<8}", "TRACE").len(), 8);
    }
}
