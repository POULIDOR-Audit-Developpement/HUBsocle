// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

//! Point d'entrée du squelette d'app fine Rust — usage piné (ruling G4) :
//!
//! 1. `AppState::build` (pool best-effort, mode dégradé si Hub down) ;
//! 2. `run_lifespan(state, shutdown_rx)` — register en TÂCHE DE FOND, le
//!    serveur démarre toujours (fix I2) ;
//! 3. **serve IMMÉDIAT** `axum::serve(listener, create_router(state,
//!    items_router(state)))` — l'app répond dès le bind, le register
//!    continue en arrière-plan ;
//! 4. à SIGTERM/SIGINT : `shutdown_tx.send(true)` (aborte le register en
//!    cours) → axum termine les requêtes en vol → `stop_lifespan` (join des
//!    handles, stop worker outbox, purge, fermeture du pool).
//!
//! Écoute : `0.0.0.0:8000` (healthcheck compose `curl
//! http://localhost:8000/api/health`, mapping compose `${API_PORT}:8000`).

use std::sync::Arc;

use tokio::net::TcpListener;
use tokio::sync::watch;
use tracing::{error, info, warn};

use app_skeleton::items::items_router;
use hub_client::app::{create_router, run_lifespan, stop_lifespan};
use hub_client::config::Config;
use hub_client::logging::init_logging;
use hub_client::state::AppState;

/// Port d'écoute du conteneur (défaut 8000 — convention socle/API_PORT).
const BIND_ADDR: &str = "0.0.0.0:8000";

fn main() {
    // Workers du runtime : APP_WORKERS (défaut num_cpus, parité
    // Config.app_workers / uvicorn workers). Équivalent `#[tokio::main]`
    // mais compte de workers DYNAMIQUE (l'attribut n'accepte qu'un
    // littéral) — séquence de démarrage identique.
    let workers = std::env::var("APP_WORKERS")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|workers| *workers > 0)
        .unwrap_or_else(num_cpus::get);
    init_logging("");
    info!("🦀 Runtime tokio démarré ({workers} worker(s))");
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .build()
        .expect("runtime tokio")
        .block_on(run());
}

async fn run() {
    // 1. Config + état (pool best-effort — DB absente au boot = mode
    //    dégradé, les routes DB répondront 500 jusqu'à ce qu'elle revienne).
    let cfg = Arc::new(Config::from_env());
    let state = match AppState::build(cfg).await {
        Ok(state) => state,
        Err(err) => {
            error!("❌ Assemblage AppState impossible : {err}");
            std::process::exit(1);
        }
    };

    // 2. Lifespan (register en fond, migrations, outbox, time-sync).
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let handles = run_lifespan(state.clone(), shutdown_rx).await;

    // 3. Serve IMMÉDIAT (usage piné G4) : le bind précède tout endpoint
    //    bloquant — l'app sert même Hub injoignable.
    let listener = match TcpListener::bind(BIND_ADDR).await {
        Ok(listener) => listener,
        Err(err) => {
            error!("❌ Bind {BIND_ADDR} impossible : {err}");
            std::process::exit(1);
        }
    };
    let router = create_router(state.clone(), items_router(state.clone()));
    info!("🌐 API en écoute sur http://{BIND_ADDR} (serve immédiat)");

    if let Err(err) = axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal(shutdown_tx))
        .await
    {
        error!("❌ Serveur : {err}");
    }

    // 4. Arrêt propre : join des handles (register/time-sync), stop worker
    //    outbox, purge best-effort, fermeture du pool (parité shutdown
    //    create_app Python).
    stop_lifespan(&state, handles).await;
}

/// SIGTERM (docker stop) / SIGINT (Ctrl-C) → `shutdown_tx.send(true)` : le
/// watch channel aborte le register en cours et arrête la boucle time-sync,
/// puis axum::serve termine les requêtes en vol avant son retour.
async fn shutdown_signal(shutdown_tx: watch::Sender<bool>) {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(err) => warn!("⚠️ SIGTERM handler indisponible : {err}"),
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
    info!("🛑 Signal d'arrêt reçu — arrêt gracieux");
    let _ = shutdown_tx.send(true);
}
