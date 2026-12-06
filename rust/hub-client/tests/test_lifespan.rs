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
use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::request::Request;
use axum::http::StatusCode;
use axum::Router;
use serde_json::{json, Value};
use tower::ServiceExt;
use wiremock::matchers::{any, method, path};
use wiremock::{Mock, MockServer, Respond, ResponseTemplate};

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

/// GET in-process sur le routeur socle → corps JSON (statut 200 vérifié).
async fn serve_json(state: &Arc<AppState>, uri: &str) -> Value {
    let router = create_router(state.clone(), Router::new());
    let request = Request::builder()
        .uri(uri)
        .body(Body::empty())
        .expect("requête GET");
    let response = router.oneshot(request).await.expect("réponse in-process");
    assert_eq!(response.status(), StatusCode::OK, "GET {uri}");
    let body = axum::body::to_bytes(response.into_body(), 65_536)
        .await
        .expect("corps lisible");
    serde_json::from_slice(&body).expect("corps JSON")
}

/// App « pending » (register 200, mint 403) : credentials conservées, santé non
/// connectée, et stop_lifespan rend la main malgré la boucle de re-sonde.
#[tokio::test]
async fn test_pending_app_keeps_credentials_and_reports_disconnected() {
    // Hub strict : register accepté (app « pending », SA inactif — forme de
    // test_registry.rs::test_register_full_response_saves_credentials), tout
    // mint refusé en 403 ; le reste → 404 (wiremock : premier mock monté
    // qui matche gagne, sans mock → 404).
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/apps/register"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "is_new": true,
            "secret_rotated": true,
            "credentials": {"client_id": "cid-1", "client_secret": "sec-1"},
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/auth/token"))
        .respond_with(ResponseTemplate::new(403))
        .mount(&server)
        .await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;

    // State isolé, construit inline (state_hub_down_isolated fait .keep()
    // sans rendre le chemin) : le test doit relire `storage/.hub_credentials`.
    let cfg = config_hub_down(&server);
    let pool = database::connect_lazy(&cfg);
    let tmp = tempfile::tempdir().expect("tmpdir").keep();
    let state = AppState::with_pool_isolated(cfg, pool, tmp.join("storage"), tmp.join("jwks.json"));

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let handles = run_lifespan(state.clone(), shutdown_rx).await;
    assert_eq!(
        handles.len(),
        2,
        "register fond + boucle time-sync attendus en JoinHandles (inchangé)"
    );

    // Attendre ≤ 5 s (poll 100 ms) l'état stable « enregistrée ET mint refusé »
    // (403 SA désactivé) : is_registered est posé AVANT le premier mint, il
    // faut donc aussi attendre son refus pour lire une santé signifiante.
    let mut pending = false;
    for _ in 0..50 {
        if state.is_registered.load(Ordering::Relaxed) && state.m2m.is_m2m_unavailable() {
            pending = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        pending,
        "l'app doit être enregistrée avec un mint refusé (register 200, token 403)"
    );

    assert!(
        tmp.join("storage/.hub_credentials").exists(),
        "403 SA désactivé : credentials conservées"
    );
    let health = serve_json(&state, "/api/health").await;
    assert_eq!(health["hub_connected"], false);
    let detailed = serve_json(&state, "/api/health/detailed").await;
    assert_eq!(detailed["status"], "degraded");

    // SIGTERM pendant la boucle de re-sonde : arrêt propre, sans hang.
    shutdown_tx.send(true).expect("shutdown");
    tokio::time::timeout(Duration::from_secs(5), stop_lifespan(&state, handles))
        .await
        .expect("arrêt sans hang");
}

/// Répondeur séquentiel (même pattern que test_m2m.rs / test_registry.rs) :
/// templates dans l'ordre, puis `tail` indéfiniment.
struct SeqResponder {
    counter: AtomicUsize,
    templates: Vec<ResponseTemplate>,
    tail: ResponseTemplate,
}

impl SeqResponder {
    fn new(templates: Vec<ResponseTemplate>, tail: ResponseTemplate) -> Self {
        Self {
            counter: AtomicUsize::new(0),
            templates,
            tail,
        }
    }
}

impl Respond for SeqResponder {
    fn respond(&self, _request: &wiremock::Request) -> ResponseTemplate {
        let n = self.counter.fetch_add(1, Ordering::SeqCst);
        self.templates
            .get(n)
            .cloned()
            .unwrap_or_else(|| self.tail.clone())
    }
}

/// Requêtes reçues par le serveur simulé pour un verbe et un chemin donnés.
async fn received(server: &MockServer, verb: &str, route: &str) -> Vec<wiremock::Request> {
    server
        .received_requests()
        .await
        .expect("requêtes enregistrées")
        .into_iter()
        .filter(|r| r.method == verb && r.url.path() == route)
        .collect()
}

/// Rejoué de l'état déclaré dans `register_task` après un échec transient du
/// mint (caractérisation) : la poussée faite juste après le register part sans
/// token quand le mint est en échec — is_shared (et depends.yaml) n'est déclaré
/// au Hub QUE parce que `wait_until_ready` remonte `recovered` et que
/// `register_task` rejoue `sync_state_to_hub`. Sans le bloc de rejoué, aucun
/// PUT `/api/apps/me/shared` n'est jamais émis.
///
/// Pourquoi DEUX 500 : le premier mint est consommé par la première poussée
/// (`sync_state_to_hub`, avant la boucle) ; il faut un second refus pour que la
/// boucle voie un échec (`recovered = true`). Un 500 n'est ni un 403 ni un 401 :
/// pas de cooldown, et le flag `m2m_unavailable` n'est pas posé — l'attente
/// porte donc sur l'effet observable (le PUT reçu), pas sur l'état.
///
/// Durée (~15 s) : entre le refus vu par la boucle et le mint 200, la boucle
/// dort `M2M_REPROBE_INTERVAL_S` sur l'horloge réelle de `AppState`.
#[tokio::test]
async fn test_register_task_replays_declared_state_after_transient_mint_failure() {
    // Hub : register accepté ; mint en échec transient (500) ×2 puis 200 ;
    // le reste → 404.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/apps/register"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "is_new": true,
            "secret_rotated": true,
            "credentials": {"client_id": "cid-1", "client_secret": "sec-1"},
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/auth/token"))
        .respond_with(SeqResponder::new(
            vec![ResponseTemplate::new(500), ResponseTemplate::new(500)],
            ResponseTemplate::new(200).set_body_json(json!({"access_token": "tok-ok"})),
        ))
        .mount(&server)
        .await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;

    // State isolé, construit inline comme le test voisin.
    let cfg = config_hub_down(&server);
    let pool = database::connect_lazy(&cfg);
    let tmp = tempfile::tempdir().expect("tmpdir").keep();
    let state = AppState::with_pool_isolated(cfg, pool, tmp.join("storage"), tmp.join("jwks.json"));

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let handles = run_lifespan(state.clone(), shutdown_rx).await;

    // Attendre (≤ 25 s, poll 100 ms) l'effet observable du rejoué : le PUT
    // is_shared reçu par le Hub.
    let put_seen = tokio::time::timeout(Duration::from_secs(25), async {
        while received(&server, "PUT", "/api/apps/me/shared")
            .await
            .is_empty()
        {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
    assert!(
        put_seen.is_ok(),
        "rejoué attendu ≤ 25 s : aucun PUT /api/apps/me/shared reçu (mints={})",
        received(&server, "POST", "/api/auth/token").await.len()
    );
    assert!(
        state.is_registered.load(Ordering::Relaxed),
        "enregistrée (register 200)"
    );
    assert!(!state.m2m.is_m2m_unavailable(), "rétablissement obtenu");

    // Exactement UN PUT, porté par le token du mint 200 : la première poussée
    // (mint 500) n'a pas pu pousser, seul le rejoué l'émet.
    let puts = received(&server, "PUT", "/api/apps/me/shared").await;
    assert_eq!(
        puts.len(),
        1,
        "exactement UN PUT is_shared, émis par le rejoué"
    );
    let auth = puts[0]
        .headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .expect("Authorization sur le PUT");
    assert_eq!(auth, "Bearer tok-ok", "poussé avec le token du mint 200");
    assert_eq!(puts[0].url.query(), Some("is_shared=false"));
    assert_eq!(
        received(&server, "POST", "/api/auth/token").await.len(),
        3,
        "mint 500 (1ʳᵉ poussée) + mint 500 (vu par la boucle → recovered) + mint 200"
    );

    let health = serve_json(&state, "/api/health").await;
    assert_eq!(health["hub_connected"], true);

    // Arrêt : le rejoué est terminé, aucune tâche ne reste en suspens.
    shutdown_tx.send(true).expect("shutdown");
    tokio::time::timeout(Duration::from_secs(5), stop_lifespan(&state, handles))
        .await
        .expect("arrêt sans hang");
    // Toutes tâches arrêtées : toujours un seul PUT.
    assert_eq!(
        received(&server, "PUT", "/api/apps/me/shared").await.len(),
        1,
        "aucun second PUT après l'arrêt"
    );
}

/// La veille locale du fichier partagé démarre après le premier jeton 200 :
/// un secret poussé par le Hub dans `.hub_credentials` (réparation, annexe A)
/// est adopté en un tick (`M2M_REPROBE_INTERVAL_S` sur l'horloge réelle de
/// `AppState`), sans appel réseau, puis l'arrêt reste propre. Le démarrage
/// n'attend ni le register ni la veille : `run_lifespan` rend toujours ses
/// deux JoinHandles.
///
/// Première poussée pendant que la tâche de register est encore dans sa sync
/// horloge (réponse retardée de 3 s) : la boucle de re-sonde l'adopte à son
/// premier tour, ce qui marque la fin du démarrage M2M. La seconde ne peut
/// alors être adoptée que par la veille — c'est elle qu'on éprouve.
#[tokio::test]
async fn test_lifespan_watches_shared_credentials_after_first_token() {
    // Hub : register accepté, jeton accepté ; l'heure Hub répond en 404 au
    // bout de 3 s ; le reste → 404.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/apps/register"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "is_new": true,
            "secret_rotated": true,
            "credentials": {"client_id": "cid-1", "client_secret": "sec-1"},
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/auth/token"))
        .respond_with(SeqResponder::new(
            vec![],
            ResponseTemplate::new(200).set_body_json(json!({"access_token": "tok-ok"})),
        ))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/system/time"))
        .respond_with(ResponseTemplate::new(404).set_delay(Duration::from_secs(3)))
        .mount(&server)
        .await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;

    // State isolé, construit inline comme les tests voisins.
    let cfg = config_hub_down(&server);
    let pool = database::connect_lazy(&cfg);
    let tmp = tempfile::tempdir().expect("tmpdir").keep();
    let state = AppState::with_pool_isolated(cfg, pool, tmp.join("storage"), tmp.join("jwks.json"));

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let handles = run_lifespan(state.clone(), shutdown_rx).await;
    assert_eq!(
        handles.len(),
        2,
        "register fond + boucle time-sync : la veille n'ajoute pas de JoinHandle"
    );

    // Premier jeton 200 : la poussée de l'état déclaré, juste après, est
    // portée par son token (PUT is_shared reçu).
    tokio::time::timeout(Duration::from_secs(10), async {
        while received(&server, "PUT", "/api/apps/me/shared")
            .await
            .is_empty()
        {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("premier jeton 200 (PUT is_shared porté par son token)");

    // Le Hub pousse un secret dans le fichier partagé (annexe A).
    let file = tmp.join("storage/.hub_credentials");
    let push_secret = |secret: &str| {
        let mut lines: Vec<String> = fs::read_to_string(&file)
            .expect("credentials")
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(
            lines.len(),
            3,
            "3 lignes : client_id, client_secret, version"
        );
        lines[1] = secret.to_string();
        fs::write(&file, lines.join("\n")).expect("pousse");
    };
    let secret_in_memory = || {
        state
            .registry
            .credentials()
            .map(|credentials| credentials.client_secret)
    };
    assert_eq!(secret_in_memory().as_deref(), Some("sec-1"));

    // 1ʳᵉ poussée, pendant la sync horloge retardée : adoptée au démarrage
    // par la boucle de re-sonde (premier jeton porté par le secret d'origine,
    // second par le secret adopté).
    push_secret("sec-2");
    tokio::time::timeout(Duration::from_secs(10), async {
        while secret_in_memory().as_deref() != Some("sec-2") {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("1ʳᵉ poussée adoptée au démarrage");
    let startup_mints = received(&server, "POST", "/api/auth/token").await;
    assert_eq!(startup_mints.len(), 2, "deux mints de démarrage");
    assert!(
        String::from_utf8_lossy(&startup_mints[0].body).contains("client_secret=sec-1")
            && String::from_utf8_lossy(&startup_mints[1].body).contains("client_secret=sec-2"),
        "démarrage : mint au secret d'origine puis au 1ᵉʳ secret poussé"
    );

    // 2ᵉ poussée : le démarrage M2M est terminé, seule la veille relit le
    // fichier. Adoptée en un tick (15 s), sans aucun appel réseau.
    push_secret("sec-3");
    let adopted = tokio::time::timeout(Duration::from_secs(20), async {
        while secret_in_memory().as_deref() != Some("sec-3") {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
    assert!(
        adopted.is_ok(),
        "adoption attendue en un tick (≤ 20 s), secret en mémoire : {:?}",
        secret_in_memory()
    );
    assert_eq!(
        received(&server, "POST", "/api/apps/register").await.len(),
        1,
        "aucune ré-inscription"
    );
    assert_eq!(
        received(&server, "POST", "/api/auth/token").await.len(),
        2,
        "la veille est purement locale : aucun appel réseau"
    );

    // Le mint suivant porte le secret adopté : le token en cache, minté avec
    // l'ancien secret, n'est jamais resservi.
    assert_eq!(state.m2m.get_token().await.expect("mint"), "tok-ok");
    let mints = received(&server, "POST", "/api/auth/token").await;
    assert_eq!(mints.len(), 3, "un seul mint de plus, demandé par le test");
    assert!(
        String::from_utf8_lossy(&mints[2].body).contains("client_secret=sec-3"),
        "le mint porte le secret poussé"
    );

    // Arrêt : la veille s'arrête au shutdown, sans hang.
    shutdown_tx.send(true).expect("shutdown");
    tokio::time::timeout(Duration::from_secs(5), stop_lifespan(&state, handles))
        .await
        .expect("arrêt sans hang");
}
