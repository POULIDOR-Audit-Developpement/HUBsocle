// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

//! État applicatif partagé — parité `app.state` FastAPI + singletons socle.
//!
//! Assemblage (équivalent `create_app` + lifespan Python) :
//! - [`AppState::build`] : config → pool PostgreSQL (best-effort : si
//!   `POSTGRES_HOST` résout, connexion vérifiée au boot avec repli paresseux
//!   en mode dégradé — sinon pool paresseux direct) → HubClock (singleton
//!   partagé, aligné sur l'heure Hub par la boucle time-sync) → HubAuth
//!   ([`HubAuth::new_arc`] : reconnexion en tâche de fond) → Registry →
//!   M2M → OutboxService (auth provider = M2M, sink outbox branché sur M2M
//!   via [`M2M::set_sink`] — le cycle M2M ↔ outbox est la parité exacte des
//!   singletons Python immortels) ;
//! - [`AppState::with_pool`] : variante d'injection (tests / harness avec
//!   base déjà connectée).

use std::net::ToSocketAddrs;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Instant;

use sqlx::postgres::PgPool;
use tracing::{info, warn};

use crate::auth::HubAuth;
use crate::clock::HubClock;
use crate::config::Config;
use crate::database;
use crate::m2m::M2M;
use crate::outbox::OutboxService;
use crate::registry::Registry;

/// État applicatif complet partagé par les handlers (équivalent `app.state`).
pub struct AppState {
    pub cfg: Arc<Config>,
    /// Horloge « heure du Hub » (singleton du process — la boucle time-sync
    /// aligne le même singleton que les logs).
    pub clock: Arc<HubClock>,
    pub auth: Arc<HubAuth>,
    pub m2m: Arc<M2M>,
    pub registry: Arc<Registry>,
    pub pool: PgPool,
    pub outbox: Arc<OutboxService>,
    /// Instant monotonic du démarrage (`uptime_seconds` des routes health).
    pub started_at: Instant,
    /// Enregistré auprès du Hub (posé par [`crate::app::run_lifespan`]) —
    /// parité `app.state.is_registered`.
    pub is_registered: AtomicBool,
    /// Fallback du compteur de services découverts (posé au boot si
    /// IS_SHARED) — parité `app.state.discovered_services_count`.
    pub discovered_services_count: std::sync::atomic::AtomicU32,
}

impl AppState {
    /// Assemblage complet avec connexion PostgreSQL best-effort : si
    /// `POSTGRES_HOST` résout, la connexion est vérifiée au boot (échec →
    /// avertissement + repli sur pool paresseux, mode dégradé — parité du
    /// lifespan Python qui log l'erreur et continue) ; si l'hôte ne résout
    /// pas (tests, conteneur sans DB), pool paresseux direct.
    pub async fn build(cfg: Arc<Config>) -> Result<Arc<AppState>, StateError> {
        let pool = if resolves(&cfg.postgres_host, cfg.postgres_port) {
            match database::connect(&cfg).await {
                Ok(pool) => {
                    info!(
                        "✅ Connexion PostgreSQL vérifiée ({}:{})",
                        cfg.postgres_host, cfg.postgres_port
                    );
                    pool
                }
                Err(err) => {
                    warn!(
                        "⚠️ Connexion PostgreSQL échouée ({err}) — pool paresseux, \
                         routes DB en erreur jusqu'à ce que la base réponde (mode dégradé)"
                    );
                    database::connect_lazy(&cfg)
                }
            }
        } else {
            info!(
                "ℹ️ POSTGRES_HOST {} non résolvable — pool paresseux (les requêtes \
                 DB tenteront de se connecter à l'usage)",
                cfg.postgres_host
            );
            database::connect_lazy(&cfg)
        };
        Ok(Self::assemble(cfg, pool, None, None))
    }

    /// Variante d'injection (tests, harness avec base déjà connectée).
    pub fn with_pool(cfg: Arc<Config>, pool: PgPool) -> Arc<AppState> {
        Self::assemble(cfg, pool, None, None)
    }

    /// Variante d'injection avec cache disque JWKS redirigé (tests :
    /// tmpdir — zéro écriture dans l'arbre source ; convention G3).
    pub fn with_pool_and_jwks_cache(
        cfg: Arc<Config>,
        pool: PgPool,
        cache_path: PathBuf,
    ) -> Arc<AppState> {
        Self::assemble(cfg, pool, Some(cache_path), None)
    }

    /// Variante d'injection totalement isolée (tests) : pool fourni +
    /// dossier storage du registry redirigé (credentials `.hub_credentials`
    /// et lock de register — aucun état résiduel partagé entre runs, le
    /// fallback `/tmp` global ne doit jamais influencer un test) + cache
    /// JWKS redirigé.
    pub fn with_pool_isolated(
        cfg: Arc<Config>,
        pool: PgPool,
        registry_storage: PathBuf,
        jwks_cache: PathBuf,
    ) -> Arc<AppState> {
        Self::assemble(cfg, pool, Some(jwks_cache), Some(registry_storage))
    }

    fn assemble(
        cfg: Arc<Config>,
        pool: PgPool,
        jwks_cache: Option<PathBuf>,
        registry_storage: Option<PathBuf>,
    ) -> Arc<AppState> {
        // Singleton partagé : la boucle time-sync aligne LE même objet que
        // les logs (parité HubClock.shared()).
        let clock = HubClock::shared();
        let auth = match jwks_cache {
            Some(path) => HubAuth::new_arc_with_cache_path(cfg.clone(), path),
            None => HubAuth::new_arc(cfg.clone()),
        };
        let mut registry_builder = Registry::new(cfg.clone());
        if let Some(storage) = registry_storage {
            registry_builder = registry_builder.with_storage_dir(storage);
        }
        let registry = Arc::new(registry_builder);
        let m2m = Arc::new(M2M::new(cfg.clone(), registry.clone()));
        // Le outbox régénère son auth M2M à la livraison (parité
        // _outbox_auth_provider) ; réciproquement M2M garantit ses écritures
        // via le outbox (set_sink — cycle assumé, singletons process).
        let provider: Arc<dyn crate::m2m::AuthProvider> = m2m.clone();
        let outbox = Arc::new(OutboxService::new(pool.clone(), provider));
        m2m.set_sink(outbox.clone());
        Arc::new(AppState {
            cfg,
            clock,
            auth,
            m2m,
            registry,
            pool,
            outbox,
            started_at: Instant::now(),
            is_registered: AtomicBool::new(false),
            discovered_services_count: std::sync::atomic::AtomicU32::new(0),
        })
    }
}

/// Erreur d'assemblage (réservée : l'assemblage actuel est best-effort et
/// ne bloque jamais le boot — parité lifespan Python).
#[derive(Debug, thiserror::Error)]
pub enum StateError {
    #[error("assemblage : {0}")]
    Assembly(String),
}

/// `POSTGRES_HOST` résout-il ? (best-effort : erreur = non résolvable)
fn resolves(host: &str, port: u16) -> bool {
    (host, port).to_socket_addrs().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_resolves_rejects_invalid_host() {
        // .invalid est garanti NXDOMAIN (RFC 2606) — chemin test.
        assert!(!resolves("postgres.invalid", 5432));
        // localhost résout (ou échoue proprement → bool).
        let _ = resolves("localhost", 5432);
    }
}
