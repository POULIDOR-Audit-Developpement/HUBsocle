// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

//! Test app-level du lifespan — ruling fix I2 : `run_lifespan` ne doit
//! JAMAIS attendre le register (Hub down = le serveur démarre quand même,
//! parité « l'app reste up » spec §6 / Review Focus 1) : le register tourne
//! en tâche de fond détachée, `is_registered` flippé à son succès, et
//! l'arrêt (shutdown watch) l'abort sans hang.
//!
//! Aucune DB requise (POSTGRES_HOST non résolvable → pool paresseux ; les
//! migrations loggent leur échec et continuent — best-effort parité).

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::request::Request;
use axum::http::StatusCode;
use axum::Router;
use serde_json::Value;
use tower::ServiceExt;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, ResponseTemplate};

use hub_client::app::{create_router, run_lifespan, stop_lifespan};
use hub_client::config::Config;
use hub_client::database;
use hub_client::state::AppState;

fn config_hub_down(server: &MockServer) -> Arc<Config> {
    let uri = server.uri();
    let rest = uri.strip_prefix("http://").expect("uri http://");
    let (host, port) = rest.rsplit_once(':').expect("host:port");
    let map: BTreeMap<String, String> = [
        ("APP_SLUG", "mon-app"),
        ("HUB_INTERNAL_HOST", host),
        ("HUB_API_PORT", port),
        ("HUB_HOST", "10.0.0.1"),
        ("APP_HOST", "10.0.0.42"),
        ("POSTGRES_HOST", "postgres.invalid"), // non résolvable → pool paresseux
    ]
    .iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    Arc::new(Config::from_map(&map))
}

/// State totalement isolé : pool paresseux (aucune DB), storage du registry
/// ET cache JWKS en tmpdirs — le fallback `/tmp` global (credentials
/// résiduelles d'anciens runs) ne doit JAMAIS influencer ce test.
fn state_hub_down_isolated(server: &MockServer) -> Arc<AppState> {
    let cfg = config_hub_down(server);
    let pool = database::connect_lazy(&cfg);
    let tmp = tempfile::tempdir().expect("tmpdir").keep();
    AppState::with_pool_isolated(cfg, pool, tmp.join("storage"), tmp.join("jwks.json"))
}

#[tokio::test]
async fn test_lifespan_returns_immediately_and_serves_health_hub_down() {
    // Hub simulé qui répond 500 à TOUT : register, JWKS, /api/system/time.
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;

    let state = state_hub_down_isolated(&server);

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);

    // RULING : run_lifespan ne doit PAS attendre le register (Hub en 500 →
    // la boucle de register backoff tournerait indéfiniment) — retour en
    // moins de 5 s avec les JoinHandles de fond.
    let started = std::time::Instant::now();
    let handles = tokio::time::timeout(
        Duration::from_secs(5),
        run_lifespan(state.clone(), shutdown_rx),
    )
    .await
    .expect("run_lifespan doit retourner immédiatement (register en tâche de fond)");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "retour du lifespan : {:?}",
        started.elapsed()
    );
    assert_eq!(
        handles.len(),
        2,
        "register fond + boucle time-sync attendus en JoinHandles"
    );

    // Le routeur (futur serveur T10) répond PENDANT que le Hub est down :
    // /api/health 200, mode dégradé, non enregistré.
    let router = create_router(state.clone(), Router::new());
    let request = Request::builder()
        .uri("/api/health")
        .body(Body::empty())
        .expect("requête health");
    let response = router.oneshot(request).await.expect("réponse in-process");
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 65_536)
        .await
        .expect("corps health");
    let json: Value = serde_json::from_slice(&body).expect("health JSON");
    assert_eq!(json["status"], "healthy");
    assert_eq!(json["hub_connected"], false, "Hub down → non enregistré");
    assert!(
        !state.is_registered.load(Ordering::Relaxed),
        "register en échec : le flag ne doit pas flippé"
    );

    // Arrêt gracieux : abort du register en fond + join des boucles sans hang.
    shutdown_tx.send(true).expect("signal shutdown");
    tokio::time::timeout(Duration::from_secs(5), stop_lifespan(&state, handles))
        .await
        .expect("stop_lifespan gracieux en moins de 5 s (abort register fond)");
    assert!(
        !state.is_registered.load(Ordering::Relaxed),
        "après arrêt : toujours non enregistré (register n'a jamais réussi)"
    );
}
