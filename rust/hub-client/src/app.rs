// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

//! Assemblage du routeur + lifespan — parité `hub_socle/app.py::create_app`.
//!
//! - [`create_router`] : ordre de montage socle = core → **backup (Task 9,
//!   à insérer ici)** → extra applicatif (items démo d'abord, extras métier
//!   EN DERNIER — le routeur applicatif ordonne son `extra`). Couches (de
//!   l'extérieur vers l'intérieur) : CORS → CatchPanicLayer (la 500 JSON
//!   qu'il produit remonte dans CORS et porte les en-têtes — parité
//!   exemple-app 0.21.3) → Extension(Arc<HubAuth>) pour les extracteurs.
//! - [`run_lifespan`] : **register en tâche de fond** (ruling fix I2 : le
//!   serveur démarre toujours, `is_registered` flippé au succès) → sync
//!   heure initiale si déjà enregistré → auth.initialize → apply_migrations
//!   → discovery si IS_SHARED (si déjà enregistré) → démarrage worker
//!   outbox → boucle time-sync, puis retour immédiat ; la même tâche de
//!   register enchaîne sur la **boucle de re-sonde M2M**
//!   ([`crate::m2m::M2M::wait_until_ready`], parité `hub_reconnection_loop`)
//!   jusqu'au premier mint 200, puis rejoue l'état déclaré si un mint avait
//!   été refusé au passage (parité `sync_declared_state`) ; au premier jeton
//!   200 elle lance la **veille locale du fichier partagé**
//!   ([`crate::m2m::M2M::watch_shared_credentials`], tâche distincte) : le
//!   fichier est relu toutes les 15 s, une réparation poussée par le Hub est
//!   adoptée quel que soit le palier du coupe-circuit, et le mint est retenté
//!   à l'échéance de chaque palier tant que le canal est refusé ; (cert_sync hors
//!   périmètre v1, reconnexion JWKS déléguée à HubAuth).
//! - [`stop_lifespan`] : arrêt des boucles, stop worker, purge outbox
//!   best-effort, fermeture du pool (parité shutdown create_app).
//!
//! Usage squelette (Task 10) :
//!
//! ```ignore
//! let state = AppState::build(cfg).await?;
//! let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
//! let handles = app::run_lifespan(state.clone(), shutdown_rx).await;
//! // … serve(axum::serve(listener, create_router(state, extra))) …
//! // à la réception SIGTERM :
//! shutdown_tx.send(true)?;
//! app::stop_lifespan(&state, handles).await;
//! ```

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use axum::http::header::{self, HeaderValue};
use axum::http::Method;
use axum::{Extension, Router};
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::cors::CorsLayer;
use tracing::{debug, error, info, warn};

use crate::backup;
use crate::config::Config;
use crate::core::core_router;
use crate::database;
use crate::state::AppState;

// ---------------------------------------------------------------------------
// create_router — parité create_app (couches + ordre de montage)
// ---------------------------------------------------------------------------

/// Assemble le routeur complet : socle (core) + extra applicatif. Les layers
/// globaux (Extension auth, CatchPanicLayer, CORS) sont posés ICI — jamais
/// dans l'app consommatrice.
pub fn create_router(state: Arc<AppState>, extra: Router) -> Router {
    // Ordre (parité create_app:244-255) : core → backup (format coffre 3.0,
    // Task 9) → extra applicatif (le routeur applicatif ordonne : items démo
    // d'abord, extras métier EN DERNIER).
    let router = Router::new()
        .merge(core_router(state.clone()))
        .merge(backup::router(state.clone()))
        .merge(extra)
        // Plus interne → plus externe : Extension auth (extracteurs),
        // CatchPanic (500 contenu par CORS), CORS (extérieur).
        .layer(Extension(state.auth.clone()))
        .layer(CatchPanicLayer::new())
        .layer(build_cors_layer(&state.cfg));
    router
}

/// Origines CORS — parité create_app:222-229 : `CORS_ORIGINS` env
/// (séparée par virgules) sinon localhost/127.0.0.1/app_host sur
/// FRONTEND_PORT (http) et FRONTEND_PORT+1 (https). `cors_env` injectable
/// (tests — pas de course sur l'environnement du process).
pub fn cors_origins(cfg: &Config, cors_env: Option<&str>) -> Vec<String> {
    match cors_env.map(str::trim).filter(|v| !v.is_empty()) {
        Some(list) => list
            .split(',')
            .map(str::trim)
            .filter(|o| !o.is_empty())
            .map(str::to_string)
            .collect(),
        None => {
            let frontend_port = cfg.frontend_port;
            let https_port = frontend_port.saturating_add(1);
            let host = cfg.app_host();
            vec![
                format!("http://localhost:{frontend_port}"),
                format!("http://127.0.0.1:{frontend_port}"),
                format!("http://{host}:{frontend_port}"),
                format!("https://localhost:{https_port}"),
                format!("https://127.0.0.1:{https_port}"),
                format!("https://{host}:{https_port}"),
            ]
        }
    }
}

fn build_cors_layer(cfg: &Config) -> CorsLayer {
    let env = std::env::var("CORS_ORIGINS").ok();
    let origins = cors_origins(cfg, env.as_deref());
    let list: Vec<HeaderValue> = origins
        .iter()
        .filter_map(|origin| origin.parse().ok())
        .collect();
    debug!("🌐 CORS : {} origine(s) autorisée(s)", list.len());
    CorsLayer::new()
        .allow_origin(list)
        .allow_credentials(true)
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE])
}

// ---------------------------------------------------------------------------
// Lifespan — parité create_app:147-211 (hors cert_sync, v1)
// ---------------------------------------------------------------------------

/// Séquence de démarrage (parité create_app lifespan, hors register
/// bloquant — fix I2). Le chemin principal n'attend QUE les étapes locales
/// rapides ; register + boucle time-sync tournent en tâches de fond
/// (JoinHandles retournés, à passer à [`stop_lifespan`]). `shutdown` :
/// watch channel partagé avec le serveur (posé à true à la réception
/// SIGTERM — aborte aussi le register en cours).
pub async fn run_lifespan(
    state: Arc<AppState>,
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> Vec<tokio::task::JoinHandle<()>> {
    let cfg = &state.cfg;
    info!(
        "🚀 Démarrage de '{}' (socle {})...",
        cfg.app_slug,
        cfg.app_socle_target.as_deref().unwrap_or("?")
    );

    // 1. Register en TÂCHE DE FOND (fix I2, ruling contrôleur) : le serveur
    //    doit toujours démarrer — Hub down au boot ne bloque plus le
    //    lifespan (parité « l'app reste up » spec §6 ; Python fait une
    //    tentative bloquante + reconnexion fond app.py:151,181, ici la
    //    tentative entière est détachée). La tâche pose `is_registered` au
    //    succès puis pousse l'état déclaré (deps + is_shared, ledger G2),
    //    aligne l'horloge, re-sonde le M2M jusqu'au premier mint 200 (parité
    //    `hub_reconnection_loop`) et rejoue l'état déclaré si un mint avait
    //    été refusé ; au premier jeton 200 elle lance la veille locale du
    //    fichier partagé et la rejoint jusqu'au shutdown ; le shutdown watch
    //    l'abort immédiatement.
    let register_handle = tokio::spawn(register_task(state.clone(), shutdown.clone()));

    // 2. Alignement initial de l'horloge — SEULEMENT si déjà enregistré
    //    (credentials en cache d'un boot précédent, parité Python
    //    post-register-cache) ; sinon la tâche de fond le fera au premier
    //    succès. Best-effort : échec → fallback heure locale UTC.
    if state.registry.credentials().is_some() {
        sync_hub_time(&state).await;
    }

    // 3. Auth (warm-up JWKS, best-effort — Hub down = ok).
    if let Err(err) = state.auth.initialize().await {
        warn!("⚠️ Initialize auth en échec (mode dégradé): {err}");
    }

    // 4. Migrations (dossiers fusionnés : crate socle 090+ + app 001-08x).
    //    HUB_CLIENT_MIGRATIONS_DIR surcharge le dossier crate (deployments :
    //    CARGO_MANIFEST_DIR est un chemin de BUILD, absent au runtime).
    let crate_migrations = std::env::var("HUB_CLIENT_MIGRATIONS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"));
    let dirs = vec![crate_migrations, PathBuf::from("/app/migrations")];
    match database::apply_migrations(&state.pool, dirs).await {
        Ok(applied) => {
            info!("✅ Base de données initialisée ({applied} migration(s) appliquée(s))")
        }
        Err(err) => error!("❌ Erreur init DB: {err}"),
    }

    // 5. Discovery des services partagés (mode IS_SHARED, fallback boot) —
    //    uniquement si déjà enregistré (parité : Hub injoignable →
    //    discovered_count 0, re-servi au boot suivant).
    if state.registry.credentials().is_some() && cfg.is_shared {
        let services = state.m2m.discover().await;
        let count = services.len() as u32;
        info!("🔍 {count} service(s) découvert(s) au démarrage");
        state
            .discovered_services_count
            .store(count, Ordering::Relaxed);
    }

    // 6. Outbox worker (livraison garantie, auth M2M régénérée par message).
    state
        .outbox
        .clone()
        .start_worker(&tokio::runtime::Handle::current());

    // 7. Boucle de resynchro heure Hub (HUB_TIME_SYNC_INTERVAL, min 30 s —
    // parité hub_time_sync_loop).
    let time_handle = tokio::spawn(time_sync_loop(state.clone(), shutdown));

    vec![register_handle, time_handle]
}

/// Tâche de register de fond (fix I2) : boucle de register jusqu'au succès
/// ou shutdown ; le `select` garantit l'abort IMMÉDIAT même pendant une
/// tentative réseau en cours. Au succès : pose `is_registered`, pousse
/// l'état déclaré (deps + is_shared — parité `_sync_state_to_hub`) et
/// aligne l'horloge (parité post-register de app.py:151-157), puis boucle de
/// re-sonde M2M ([`crate::m2m::M2M::wait_until_ready`] — parité
/// `hub_reconnection_loop`) : retente le mint jusqu'au premier 200 (app
/// `pending` approuvée entretemps, SA réactivé, Hub revenu). Elle vit dans
/// cette tâche, sans `JoinHandle` supplémentaire ; arrêtée par le shutdown.
///
/// Au premier jeton 200, une fois l'état déclaré rejoué, la tâche lance la
/// **veille locale du fichier partagé**
/// ([`crate::m2m::M2M::watch_shared_credentials`] — parité du tick de
/// `hub_reconnection_loop`) : tâche `tokio::spawn` distincte, donc lancée
/// sans retarder le register ni le rejoué, et que le démarrage n'attend pas
/// (cette tâche de fond n'est rejointe qu'à l'arrêt, par
/// [`stop_lifespan`]). Sa `JoinHandle` est attendue ici : l'arrêt reste
/// propre, la veille s'arrête avec les autres boucles. Canal M2M refusé plus
/// tard (secret tourné, impasse) : la veille retente le mint à l'échéance de
/// chaque palier du coupe-circuit, sans appel applicatif.
///
/// Si un mint a été refusé avant ce 200 (`recovered`), la poussée faite au
/// register était partie sans token : l'état déclaré (deps + is_shared) est
/// **rejoué**, suivi de la découverte si IS_SHARED — parité de
/// `sync_declared_state()` à la transition refus → succès. Limite : `recovered`
/// ne reflète que les refus vus par la boucle (403/401 y reportent leur échec
/// via le cooldown) ; un échec transient de la première poussée (5xx, Hub
/// injoignable) réparé avant le premier essai de la boucle ne rejoue rien.
/// NB : ce rejoué n'est pas couvert par un test unitaire (`AppState` a une
/// horloge réelle : le cooldown 403 y dure 60 s) ; il est validé en labo
/// (plan, Task 8).
async fn register_task(state: Arc<AppState>, mut shutdown: tokio::sync::watch::Receiver<bool>) {
    tokio::select! {
        _ = state.registry.run_register_loop(shutdown.clone()) => {}
        _ = shutdown.changed() => {
            // Sender droppé ou flag posé pendant une tentative bloquée :
            // abandon immédiat (run_register_loop gère aussi le flag, mais
            // pas l'interruption en cours de requête).
        }
    }
    let registered = state.registry.credentials().is_some();
    if registered {
        state.is_registered.store(true, Ordering::Relaxed);
        info!("✅ Enregistrement Hub réussi — app enregistrée");
        // App en cours d'arrêt : aucune poussée réseau supplémentaire.
        if *shutdown.borrow_and_update() {
            return;
        }
        sync_state_to_hub(&state).await;
        sync_hub_time(&state).await;
        // Boucle de re-sonde M2M (parité hub_reconnection_loop) : retente le
        // mint jusqu'au premier 200 — dans cette tâche, aucune JoinHandle
        // supplémentaire ; arrêtée par le shutdown.
        let mut shutdown_after = shutdown.clone();
        let recovered = match state.m2m.wait_until_ready(shutdown).await {
            Ok((_, recovered)) => recovered,
            Err(err) => {
                debug!("Boucle de re-sonde M2M interrompue : {err}");
                return;
            }
        };
        if recovered {
            // Rétablissement après ≥ 1 mint refusé : la poussée faite au
            // register est partie sans token — depends.yaml + is_shared
            // n'ont jamais été déclarés au Hub. On rejoue l'état déclaré
            // (parité sync_declared_state, transition refus → succès).
            // App en cours d'arrêt : aucune poussée réseau supplémentaire.
            if *shutdown_after.borrow_and_update() {
                return;
            }
            sync_state_to_hub(&state).await;
            if state.cfg.is_shared {
                let count = state.m2m.discover().await.len() as u32;
                info!("🔍 {count} service(s) découvert(s) après rétablissement M2M");
                state
                    .discovered_services_count
                    .store(count, Ordering::Relaxed);
            }
            info!("🔁 État déclaré repoussé après rétablissement M2M");
        }
        // Premier mint 200 d'emblée : l'état a été poussé au register, rien à
        // rejouer. Dans les deux cas le canal M2M est établi.

        // Veille locale du fichier partagé (parité du tick de
        // `hub_reconnection_loop` une fois le canal M2M établi) : tâche
        // distincte, lancée APRÈS le premier jeton 200 et le rejoué — elle ne
        // retarde ni l'un ni l'autre, et le démarrage ne l'attend pas (cette
        // tâche de fond n'est rejointe qu'à l'arrêt). Sa JoinHandle est
        // attendue ici : `stop_lifespan` arrête ainsi la veille avec les
        // autres boucles.
        if *shutdown_after.borrow_and_update() {
            return;
        }
        let m2m = state.m2m.clone();
        let watch = tokio::spawn(async move {
            m2m.watch_shared_credentials(shutdown_after).await;
        });
        let _ = watch.await;
    } else {
        warn!("⚠️ Enregistrement Hub impossible. Mode dégradé.");
    }
}

/// Arrêt propre (parité shutdown create_app) : boucles, worker outbox,
/// purge best-effort (jamais bloquante), fermeture du pool.
pub async fn stop_lifespan(state: &AppState, handles: Vec<tokio::task::JoinHandle<()>>) {
    info!("🛑 Arrêt de l'application...");
    for handle in handles {
        let _ = handle.await;
    }
    state.outbox.stop_worker().await;
    // Purge best-effort (parité shutdown Python — jamais bloquante ;
    // cleanup_old ne renvoie pas d'erreur, il journalise en interne).
    state.outbox.cleanup_old().await;
    state.pool.close().await;
    info!("🛑 Arrêt de l'application terminé");
}

/// Boucle time-sync — parité `hub_time_sync_loop` : intervalle
/// `max(30, HUB_TIME_SYNC_INTERVAL)`, no-op tant que non enregistré.
async fn time_sync_loop(state: Arc<AppState>, mut shutdown: tokio::sync::watch::Receiver<bool>) {
    let interval = std::cmp::max(30, state.cfg.hub_time_sync_interval) as u64;
    loop {
        tokio::select! {
            () = tokio::time::sleep(Duration::from_secs(interval)) => {}
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow_and_update() {
                    break;
                }
            }
        }
        if *shutdown.borrow_and_update() {
            break;
        }
        if state.is_registered.load(Ordering::Relaxed) {
            sync_hub_time(&state).await;
        }
    }
}

/// Sync état déclaré au Hub — parité `_sync_state_to_hub` (chaque succès de
/// register) : depends.yaml si présent + PUT /api/apps/me/shared?is_shared=
/// (le payload de register ne suffit pas : le chemin « credentials en
/// cache » court-circuite ce payload). Best-effort.
async fn sync_state_to_hub(state: &AppState) {
    let depends = PathBuf::from("depends.yaml");
    if depends.is_file() {
        if let Err(err) = state.registry.push_depends(&depends).await {
            warn!("⚠️ Envoi dépendances au hub échoué: {err}");
        }
    }
    let is_shared = state.cfg.is_shared;
    let endpoint = format!("/api/apps/me/shared?is_shared={is_shared}");
    match state
        .m2m
        .call_hub_endpoint(&endpoint, "PUT", Duration::from_secs(10), None, None)
        .await
    {
        Some(result) if result.get("error").is_none() => {
            info!("🔗 État is_shared={is_shared} poussé au hub");
        }
        other => {
            warn!("⚠️ Poussée is_shared au hub échouée: {:?}", other);
        }
    }
}

/// Synchronise l'horloge sur l'heure du Hub — parité `sync_hub_time` :
/// GET /api/system/time (public, sans auth), timeout 5 s, offset mesuré au
/// point médian request/réponse. En cas d'échec, le dernier offset est
/// conservé (fallback heure locale UTC). Retourne le succès.
pub async fn sync_hub_time(state: &AppState) -> bool {
    let url = format!(
        "{}/api/system/time",
        state.cfg.hub_api_internal_url().trim_end_matches('/')
    );
    let t_before = chrono::Utc::now().timestamp_millis();
    let client = match reqwest::Client::builder().use_rustls_tls().build() {
        Ok(client) => client,
        Err(_) => return false,
    };
    let response = match client
        .get(&url)
        .timeout(Duration::from_secs(5))
        .send()
        .await
    {
        Ok(response) => response,
        Err(err) => {
            warn!("⚠️ Sync heure Hub: {err}");
            return false;
        }
    };
    let t_after = chrono::Utc::now().timestamp_millis();
    if response.status().as_u16() != 200 {
        warn!("⚠️ Sync heure Hub: HTTP {}", response.status());
        return false;
    }
    let epoch_ms = match response.json::<serde_json::Value>().await {
        Ok(data) => data.get("epoch_ms").and_then(|v| v.as_i64()).unwrap_or(0),
        Err(_) => 0,
    };
    if epoch_ms <= 0 {
        warn!("⚠️ Sync heure Hub: epoch_ms absent/invalide (Hub trop ancien ?)");
        return false;
    }
    let was_synced = state.clock.synced();
    let offset = state.clock.apply_epoch_ms(epoch_ms, t_before, t_after);
    if !was_synced {
        info!(
            "⏱️ Horodatage des logs aligné sur l'heure du Hub (offset {offset:+.3}s, \
             resynchro toutes les {}s)",
            std::cmp::max(30, state.cfg.hub_time_sync_interval)
        );
    }
    true
}

// ---------------------------------------------------------------------------
// Tests — CORS (logique pure, env injectable)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn cfg_from(pairs: &[(&str, &str)]) -> Config {
        let map: BTreeMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Config::from_map(&map)
    }

    #[test]
    fn test_cors_default_origins_parity() {
        // Parité create_app:222-229 : 6 origines (http sur FRONTEND_PORT,
        // https sur FRONTEND_PORT+1 ; localhost, 127.0.0.1, app_host).
        let cfg = cfg_from(&[("APP_HOST", "10.0.0.42"), ("FRONTEND_PORT", "4250")]);
        assert_eq!(
            cors_origins(&cfg, None),
            vec![
                "http://localhost:4250",
                "http://127.0.0.1:4250",
                "http://10.0.0.42:4250",
                "https://localhost:4251",
                "https://127.0.0.1:4251",
                "https://10.0.0.42:4251",
            ]
        );
    }

    #[test]
    fn test_cors_env_overrides() {
        let cfg = cfg_from(&[("FRONTEND_PORT", "4250")]);
        assert_eq!(
            cors_origins(&cfg, Some("https://a.example, https://b.example")),
            vec!["https://a.example", "https://b.example"]
        );
        // Chaîne vide → défauts socle.
        assert_eq!(cors_origins(&cfg, Some("")).len(), 6);
    }
}
