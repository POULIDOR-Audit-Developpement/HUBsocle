// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

//! Tests de parité registry ↔ socle Python (`hub_socle/hub_client.py`).
//!
//! Hub simulé in-process via wiremock (jamais de Hub réel) ; storage injecté
//! dans un dossier temporaire par test ; horloge injectable (MockClock) pour
//! la boucle register — aucun sleep réel > 1 s.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use hub_client::config::Config;
use hub_client::registry::{Clock, MockClock, Registry, RegistryError};

/// Construit une map env de test (résolution contrôleur, cf. test_config.rs).
fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// Config pointant vers le serveur wiremock (hub_api_internal_url = mock).
fn test_config(server_uri: &str, extra: &[(&str, &str)]) -> Config {
    let rest = server_uri.strip_prefix("http://").expect("uri http://");
    let (host, port) = rest.rsplit_once(':').expect("host:port");
    let mut pairs = vec![
        ("APP_SLUG", "mon-app"),
        ("APP_NAME", "Mon Application"),
        ("HUB_INTERNAL_HOST", host),
        ("HUB_API_PORT", port),
        ("APP_HOST", "10.0.0.42"),
    ];
    pairs.extend_from_slice(extra);
    Config::from_map(&map(&pairs))
}

fn registry_for(cfg: Config, storage: &Path) -> Registry {
    Registry::new(Arc::new(cfg)).with_storage_dir(storage.to_path_buf())
}

fn register_ok_template(client_id: &str, client_secret: &str, is_new: bool) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "is_new": is_new,
        "credentials": {"client_id": client_id, "client_secret": client_secret},
    }))
}

async fn mount_register(server: &MockServer, responder: impl Respond + 'static) {
    Mock::given(method("POST"))
        .and(path("/api/apps/register"))
        .respond_with(responder)
        .mount(server)
        .await;
}

/// Répondeur séquentiel : templates dans l'ordre, puis `tail` indéfiniment.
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
    fn respond(&self, _request: &Request) -> ResponseTemplate {
        let n = self.counter.fetch_add(1, Ordering::SeqCst);
        self.templates
            .get(n)
            .cloned()
            .unwrap_or_else(|| self.tail.clone())
    }
}

async fn mount_regenerate(server: &MockServer, template: ResponseTemplate) {
    Mock::given(method("POST"))
        .and(path("/api/apps/me/regenerate-secret"))
        .respond_with(template)
        .mount(server)
        .await;
}

async fn mount_token(server: &MockServer, template: ResponseTemplate) {
    Mock::given(method("POST"))
        .and(path("/api/auth/token"))
        .respond_with(template)
        .mount(server)
        .await;
}

async fn received(server: &MockServer) -> Vec<Request> {
    server
        .received_requests()
        .await
        .expect("requêtes enregistrées")
}

/// Requêtes filtrées par chemin (le mint pré-register POST /api/auth/token
/// s'ajoute aux requêtes quand des credentials locales existent — parité).
async fn received_at(server: &MockServer, path_name: &str) -> Vec<Request> {
    received(server)
        .await
        .into_iter()
        .filter(|r| r.url.path() == path_name)
        .collect()
}

fn write_credentials_file(storage: &Path, content: &str) -> PathBuf {
    let file = storage.join(".hub_credentials");
    fs::write(&file, content).expect("écrire credentials préexistantes");
    file
}

/// Inode d'un fichier (sonde « remplacement atomique » : rename → nouvelle
/// inode, troncature en place → même inode).
fn inode_of(path: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(path).expect("metadata inode").ino()
}

fn iso_now_plus(mock: &MockClock, minutes: i64) -> String {
    (mock.now_utc() + chrono::Duration::minutes(minutes))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string()
}

fn fixed_epoch() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
        .expect("epoch fixe")
        .with_timezone(&Utc)
}

// ---------------------------------------------------------------------------
// Register : écriture credentials 0600 + payload exact
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_register_writes_credentials_0600() {
    let server = MockServer::start().await;
    mount_register(
        &server,
        ResponseTemplate::new(200).set_body_json(json!({
            "is_new": true,
            "credentials": {"client_id": "cid-123", "client_secret": "sec-456"},
        })),
    )
    .await;

    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = test_config(&server.uri(), &[]);
    let registry = registry_for(cfg.clone(), dir.path());

    let creds = registry.register().await.expect("register doit réussir");
    assert_eq!(creds.client_id, "cid-123");
    assert_eq!(creds.client_secret, "sec-456");
    // credentials() reflète l'état en mémoire
    let cached = registry.credentials().expect("credentials en mémoire");
    assert_eq!(cached.client_id, "cid-123");
    assert_eq!(cached.client_secret, "sec-456");

    // Fichier partagé : mode 0600 + 3 lignes id/secret/version
    let file = dir.path().join(".hub_credentials");
    let mode = fs::metadata(&file).expect("metadata").permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "credentials en mode 0600");
    let content = fs::read_to_string(&file).expect("lire credentials");
    assert_eq!(
        content,
        format!("cid-123\nsec-456\n{}", cfg.app_version()),
        "3 lignes : client_id\\nclient_secret\\nversion"
    );
}

#[tokio::test]
async fn test_register_payload_exact_order() {
    let server = MockServer::start().await;
    mount_register(&server, register_ok_template("cid", "sec", true)).await;

    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = test_config(&server.uri(), &[]);
    let registry = registry_for(cfg.clone(), dir.path());
    registry.register().await.expect("register ok");

    let requests = received(&server).await;
    assert_eq!(requests.len(), 1, "un seul POST register");
    let req = &requests[0];
    assert_eq!(req.url.path(), "/api/apps/register");

    let body: Value = serde_json::from_slice(&req.body).expect("body json");
    // Ordre EXACT des champs (serde_json preserve_order) — contrainte plan.
    let keys: Vec<&String> = body.as_object().expect("objet").keys().collect();
    assert_eq!(
        keys,
        vec![
            &"slug".to_string(),
            &"name".to_string(),
            &"description".to_string(),
            &"api_port".to_string(),
            &"frontend_port".to_string(),
            &"is_shared".to_string(),
            &"version".to_string(),
            &"custom_host".to_string(),
        ]
    );
    assert_eq!(body["slug"], "mon-app");
    assert_eq!(body["name"], "Mon Application");
    assert_eq!(body["api_port"], 9045);
    assert_eq!(body["frontend_port"], 4250);
    assert_eq!(body["is_shared"], false);
    assert_eq!(body["version"], cfg.app_version());
    assert_eq!(body["custom_host"], "10.0.0.42");
}

#[tokio::test]
async fn test_register_payload_with_https_port() {
    let server = MockServer::start().await;
    mount_register(&server, register_ok_template("cid", "sec", true)).await;

    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = test_config(
        &server.uri(),
        &[("HTTPS_ENABLED", "true"), ("FRONTEND_HTTPS_PORT", "4251")],
    );
    let registry = registry_for(cfg, dir.path());
    registry.register().await.expect("register ok");

    let body: Value = serde_json::from_slice(&received(&server).await[0].body).expect("body json");
    let keys: Vec<&String> = body.as_object().expect("objet").keys().collect();
    assert_eq!(keys.len(), 9, "champ frontend_https_port ajouté en dernier");
    assert_eq!(keys.last().unwrap().as_str(), "frontend_https_port");
    assert_eq!(body["frontend_https_port"], 4251);
}

// ---------------------------------------------------------------------------
// Task 1 — écritures atomiques (tmp+rename) : credentials + aucun résidu tmp
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_save_credentials_atomic_0600() {
    // Squelette du plan adapté au harness : `save_credentials_to_file` est une
    // méthode privée de Registry → déclenchée via register() (wiremock).
    let server = MockServer::start().await;
    mount_register(&server, register_ok_template("cid", "sec", false)).await;

    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = test_config(&server.uri(), &[]);
    let registry = registry_for(cfg.clone(), dir.path());
    registry.register().await.expect("register ok");

    let path = dir.path().join(".hub_credentials");
    assert_eq!(
        fs::read_to_string(&path).expect("lire credentials"),
        format!("cid\nsec\n{}", cfg.app_version()),
        "3 lignes : client_id\\nclient_secret\\nversion"
    );
    #[cfg(unix)]
    {
        let mode = fs::metadata(&path).expect("metadata").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let leftovers: Vec<String> = fs::read_dir(dir.path())
        .expect("lire dir")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.contains(".tmp."))
        .collect();
    assert!(
        leftovers.is_empty(),
        "pas de fichier .tmp.<pid> résiduel : {leftovers:?}"
    );
}

#[tokio::test]
async fn test_save_credentials_replaces_file_atomically() {
    // Fenêtre non atomique interdite : la réécriture doit REMPLACER l'entrée
    // (rename, nouvelle inode) et non tronquer le fichier en place — sinon un
    // lecteur concurrent (autre instance sur le volume partagé) peut lire un
    // contenu moitié-écrit ou déchiré.
    let server = MockServer::start().await;
    mount_register(&server, register_ok_template("cid-2", "sec-2", false)).await;

    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = test_config(&server.uri(), &[]);
    write_credentials_file(dir.path(), "old-cid\nold-sec\n1.2.2");
    let path = dir.path().join(".hub_credentials");
    let inode_before = inode_of(&path);

    let registry = registry_for(cfg.clone(), dir.path());
    registry.register().await.expect("re-register (version ≠)");

    assert_eq!(
        fs::read_to_string(&path).expect("lire credentials"),
        format!("cid-2\nsec-2\n{}", cfg.app_version())
    );
    assert_ne!(
        inode_of(&path),
        inode_before,
        "remplacement atomique attendu (tmp+rename) — le fichier ne doit \
         jamais être tronqué en place"
    );
}

// ---------------------------------------------------------------------------
// Task 2 — surcharge env HUB_CLIENT_STORAGE_DIR du dossier storage de base
// ---------------------------------------------------------------------------

#[test]
fn test_resolve_storage_base_env_override() {
    // Helper pur testé en séquence dans un SEUL thread (pas de serial_test) :
    // aucun autre test ne lit cette variable, donc aucune course d'env.
    std::env::set_var("HUB_CLIENT_STORAGE_DIR", "/tmp/hub-test-x");
    assert_eq!(
        hub_client::registry::resolve_storage_base(),
        PathBuf::from("/tmp/hub-test-x"),
        "env défini et non vide → surcharge"
    );
    std::env::remove_var("HUB_CLIENT_STORAGE_DIR");
    assert_eq!(
        hub_client::registry::resolve_storage_base(),
        PathBuf::from("/app/storage"),
        "env absent → défaut conteneur inchangé"
    );
    // Parité `or` Python : unset OU vide → défaut.
    std::env::set_var("HUB_CLIENT_STORAGE_DIR", "");
    assert_eq!(
        hub_client::registry::resolve_storage_base(),
        PathBuf::from("/app/storage"),
        "env vide → défaut conteneur inchangé"
    );
    std::env::remove_var("HUB_CLIENT_STORAGE_DIR");
}

// ---------------------------------------------------------------------------
// Self-heal : chaîne complète 409 / 200-sans-secret (I1, parité L588-604)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_register_409_trusted_reregister_recovers() {
    // Chaîne Python : 409 au register → re-register TRUSTED (`_recover_credentials`)
    // → 200 avec secret → credentials écrites ; regenerate-secret NON appelé.
    let server = MockServer::start().await;
    mount_register(
        &server,
        SeqResponder::new(
            vec![ResponseTemplate::new(409)],
            register_ok_template("cid-healed", "sec-healed", false),
        ),
    )
    .await;

    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = test_config(&server.uri(), &[]);
    let registry = registry_for(cfg.clone(), dir.path());

    let creds = registry.register().await.expect("409 → chaîne trusted ok");
    assert_eq!(creds.client_id, "cid-healed");
    assert_eq!(creds.client_secret, "sec-healed");

    let content = fs::read_to_string(dir.path().join(".hub_credentials")).expect("lire");
    assert_eq!(
        content,
        format!("cid-healed\nsec-healed\n{}", cfg.app_version())
    );

    assert_eq!(
        received_at(&server, "/api/apps/register").await.len(),
        2,
        "register initial (409) + re-register trusted"
    );
    assert_eq!(
        received_at(&server, "/api/apps/me/regenerate-secret")
            .await
            .len(),
        0,
        "regenerate-secret non appelé quand le trusted réussit"
    );
}

#[tokio::test]
async fn test_register_409_trusted_without_secret_falls_back_to_regenerate() {
    // Chaîne Python : 409 → trusted re-register répond 200 SANS secret (Hub
    // legacy sans rotation) → fallback legacy regenerate-secret.
    let server = MockServer::start().await;
    mount_register(
        &server,
        SeqResponder::new(
            vec![ResponseTemplate::new(409)],
            ResponseTemplate::new(200).set_body_json(json!({
                "is_new": false,
                "credentials": {"client_id": "cid-existing"},
            })),
        ),
    )
    .await;
    mount_regenerate(
        &server,
        ResponseTemplate::new(200).set_body_json(json!({
            "credentials": {"client_id": "cid-existing", "client_secret": "sec-new"},
        })),
    )
    .await;

    let dir = tempfile::tempdir().expect("tempdir");
    let registry = registry_for(test_config(&server.uri(), &[]), dir.path());

    let creds = registry
        .register()
        .await
        .expect("chaîne complète → fallback legacy ok");
    assert_eq!(creds.client_id, "cid-existing");
    assert_eq!(creds.client_secret, "sec-new");

    assert_eq!(received_at(&server, "/api/apps/register").await.len(), 2);
    assert_eq!(
        received_at(&server, "/api/apps/me/regenerate-secret")
            .await
            .len(),
        1,
        "fallback legacy après trusted sans rotation de secret"
    );
}

#[tokio::test]
async fn test_register_200_without_secret_falls_back() {
    // 200-sans-secret → chaîne trusted (2ᵉ register, même réponse legacy) →
    // fallback regenerate-secret → credentials récupérées.
    let server = MockServer::start().await;
    mount_register(
        &server,
        ResponseTemplate::new(200).set_body_json(json!({
            "is_new": false,
            "credentials": {"client_id": "cid-existing"},
        })),
    )
    .await;
    mount_regenerate(
        &server,
        ResponseTemplate::new(200).set_body_json(json!({
            "credentials": {"client_id": "cid-existing", "client_secret": "sec-new"},
        })),
    )
    .await;

    let dir = tempfile::tempdir().expect("tempdir");
    let registry = registry_for(test_config(&server.uri(), &[]), dir.path());

    let creds = registry
        .register()
        .await
        .expect("200 sans secret → récupération ok");
    assert_eq!(creds.client_id, "cid-existing");
    assert_eq!(creds.client_secret, "sec-new");
    assert_eq!(
        received_at(&server, "/api/apps/register").await.len(),
        2,
        "register initial + re-register trusted avant le fallback"
    );
    assert_eq!(
        received_at(&server, "/api/apps/me/regenerate-secret")
            .await
            .len(),
        1
    );
}

#[tokio::test]
async fn test_regenerate_sends_x_client_id_when_credentials_known() {
    // Chaîne complète avec credentials connues (version ≠) : 409 au register →
    // trusted 200-sans-secret → fallback regenerate avec X-Slug + X-Client-ID.
    let server = MockServer::start().await;
    mount_register(
        &server,
        SeqResponder::new(
            vec![ResponseTemplate::new(409)],
            ResponseTemplate::new(200).set_body_json(json!({
                "is_new": false,
                "credentials": {"client_id": "old-cid"},
            })),
        ),
    )
    .await;
    mount_regenerate(
        &server,
        ResponseTemplate::new(200).set_body_json(json!({
            "credentials": {"client_id": "cid-regen", "client_secret": "sec-regen"},
        })),
    )
    .await;

    let dir = tempfile::tempdir().expect("tempdir");
    write_credentials_file(dir.path(), "old-cid\nold-sec\n1.2.2");
    let registry = registry_for(test_config(&server.uri(), &[]), dir.path());

    let creds = registry
        .register()
        .await
        .expect("chaîne complète → regenerate fallback ok");
    assert_eq!(creds.client_id, "cid-regen");

    let regen_requests = received_at(&server, "/api/apps/me/regenerate-secret").await;
    assert_eq!(regen_requests.len(), 1, "un POST regenerate-secret");
    let regen = &regen_requests[0];
    let client_id = regen
        .headers
        .get("x-client-id")
        .and_then(|v| v.to_str().ok())
        .expect("header X-Client-ID");
    assert_eq!(client_id, "old-cid", "X-Client-ID = credentials connues");
}

// ---------------------------------------------------------------------------
// Restart même version : réutilisation sans re-register
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_restart_same_version_reuses_credentials() {
    let server = MockServer::start().await;
    // Aucune route montée : tout appel réseau échouerait le test via received().
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = test_config(&server.uri(), &[]);
    write_credentials_file(
        dir.path(),
        &format!("cid-cached\nsec-cached\n{}", cfg.app_version()),
    );
    let registry = registry_for(cfg, dir.path());

    let creds = registry
        .register()
        .await
        .expect("credentials en cache réutilisées");
    assert_eq!(creds.client_id, "cid-cached");
    assert_eq!(creds.client_secret, "sec-cached");

    let requests = received(&server).await;
    assert!(
        requests.is_empty(),
        "AUCUN POST register quand la version est inchangée (reçu {:?})",
        requests
            .iter()
            .map(|r| r.url.path().to_string())
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn test_version_mismatch_reregisters() {
    let server = MockServer::start().await;
    // Mint SA pré-register possible (credentials en cache) → mode enforced.
    mount_token(
        &server,
        ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "tok-rot",
            "expires_at": iso_now_plus(&MockClock::new(fixed_epoch()), 30),
        })),
    )
    .await;
    mount_register(&server, register_ok_template("cid-2", "sec-2", false)).await;

    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = test_config(&server.uri(), &[]);
    write_credentials_file(dir.path(), "old-cid\nold-sec\n1.2.2");
    let registry = registry_for(cfg.clone(), dir.path());

    let creds = registry
        .register()
        .await
        .expect("version ≠ → re-register complet");
    assert_eq!(creds.client_id, "cid-2");
    assert_eq!(creds.client_secret, "sec-2");

    // Fichier mis à jour avec la version courante.
    let content = fs::read_to_string(dir.path().join(".hub_credentials")).expect("lire");
    assert_eq!(content, format!("cid-2\nsec-2\n{}", cfg.app_version()));

    let registers = received_at(&server, "/api/apps/register").await;
    assert_eq!(registers.len(), 1, "un POST register (rotation)");
    // Parité enforced : le re-register porte le token SA minté.
    let auth = registers[0]
        .headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .expect("Authorization");
    assert_eq!(auth, "Bearer tok-rot");
}

#[tokio::test]
async fn test_legacy_2_line_file_reregisters() {
    // Fichier legacy 2 lignes (version absente) → traité comme version ≠.
    let server = MockServer::start().await;
    mount_register(&server, register_ok_template("cid-new", "sec-new", false)).await;

    let dir = tempfile::tempdir().expect("tempdir");
    write_credentials_file(dir.path(), "legacy-cid\nlegacy-sec");
    let registry = registry_for(test_config(&server.uri(), &[]), dir.path());

    let creds = registry.register().await.expect("re-register sur legacy");
    assert_eq!(creds.client_id, "cid-new");
    assert_eq!(
        received_at(&server, "/api/apps/register").await.len(),
        1,
        "re-register déclenché"
    );
}

// ---------------------------------------------------------------------------
// Task 3 — resync sous flock : adoption du fichier partagé sans réseau
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_recover_adopts_fresher_shared_credentials() {
    // Storage partagé : nos credentials A sont chargées, puis une autre
    // instance (worker) a resync avant nous → le fichier contient B.
    // recover_credentials() doit ADOPTER B sans AUCUN appel réseau (le
    // re-register ré-émettrait un secret et invaliderait l'autre instance).
    let server = MockServer::start().await;
    // Aucune route montée : tout POST qui passerait le filet échouerait le test.
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = test_config(&server.uri(), &[]);
    write_credentials_file(dir.path(), &format!("cid-a\nsec-a\n{}", cfg.app_version()));
    let registry = registry_for(cfg.clone(), dir.path());
    registry.register().await.expect("cache-hit register (A)");

    // L'autre instance a réécrit le fichier partagé (credentials B).
    let shared = dir.path().join(".hub_credentials");
    fs::write(&shared, format!("cid-b\nsec-b\n{}", cfg.app_version()))
        .expect("réécrire fichier partagé (B)");

    let creds = registry
        .recover_credentials()
        .await
        .expect("adoption du fichier partagé");
    assert_eq!(creds.client_id, "cid-b", "credentials B adoptées");
    assert_eq!(creds.client_secret, "sec-b");
    let cached = registry.credentials().expect("état mémoire");
    assert_eq!(cached.client_id, "cid-b", "mémoire mise à jour vers B");
    assert_eq!(cached.client_secret, "sec-b");

    assert!(
        received(&server).await.is_empty(),
        "AUCUN appel réseau lors d'une adoption (reçu {:?})",
        received(&server)
            .await
            .iter()
            .map(|r| r.url.path().to_string())
            .collect::<Vec<_>>()
    );
    // Fichier intact (adoption sans réécriture).
    assert_eq!(
        fs::read_to_string(&shared).expect("lire fichier partagé"),
        format!("cid-b\nsec-b\n{}", cfg.app_version())
    );
}

#[tokio::test]
async fn test_recover_rotates_when_file_unchanged() {
    // Fichier = mémoire = A (secret périmé partout) → chaîne actuelle :
    // re-register → credentials mises à jour depuis la réponse (non-régression).
    let server = MockServer::start().await;
    mount_token(
        &server,
        ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "tok-recover",
            "expires_at": iso_now_plus(&MockClock::new(fixed_epoch()), 30),
        })),
    )
    .await;
    mount_register(&server, register_ok_template("cid-new", "sec-new", false)).await;

    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = test_config(&server.uri(), &[]);
    write_credentials_file(dir.path(), &format!("cid-a\nsec-a\n{}", cfg.app_version()));
    let registry = registry_for(cfg.clone(), dir.path());
    registry.register().await.expect("cache-hit register (A)");

    let creds = registry
        .recover_credentials()
        .await
        .expect("rotation sur fichier inchangé");
    assert_eq!(creds.client_id, "cid-new");
    assert_eq!(creds.client_secret, "sec-new");

    assert_eq!(
        received_at(&server, "/api/apps/register").await.len(),
        1,
        "exactement 1 POST register (chaîne actuelle)"
    );
    assert_eq!(
        fs::read_to_string(dir.path().join(".hub_credentials")).expect("lire"),
        format!("cid-new\nsec-new\n{}", cfg.app_version()),
        "credentials mises à jour dans le fichier"
    );
}

// ---------------------------------------------------------------------------
// Task 4 — register idempotent : header + secret_rotated:false
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_register_sends_idempotent_header() {
    // Chaque POST register porte X-Hub-Register-Idempotent: 1 — un Hub récent
    // répond alors sans rotation quand la preuve M2M est valide.
    let server = MockServer::start().await;
    mount_register(&server, register_ok_template("cid", "sec", true)).await;

    let dir = tempfile::tempdir().expect("tempdir");
    let registry = registry_for(test_config(&server.uri(), &[]), dir.path());
    registry.register().await.expect("register ok");

    let req = &received_at(&server, "/api/apps/register").await[0];
    let marker = req
        .headers
        .get("x-hub-register-idempotent")
        .and_then(|v| v.to_str().ok())
        .expect("header X-Hub-Register-Idempotent présent");
    assert_eq!(marker, "1");
}

#[tokio::test]
async fn test_register_unchanged_keeps_credentials() {
    // Hub récent, identité prouvée (token SA valide) → 200 avec
    // `secret_rotated:false` SANS secret : conserver les credentials mémoire,
    // AUCUN save, AUCUNE chaîne de récupération (ni re-register, ni
    // regenerate-secret).
    let server = MockServer::start().await;
    mount_token(
        &server,
        ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "tok-idem",
            "expires_at": iso_now_plus(&MockClock::new(fixed_epoch()), 30),
        })),
    )
    .await;
    mount_register(
        &server,
        // Contrat Hub réel (Task 6) — chemin idempotent : `secret_rotated`
        // TOP-LEVEL, `credentials` réduit au seul `client_id` (sans secret).
        ResponseTemplate::new(200).set_body_json(json!({
            "message": "register idempotent — secret conservé",
            "application": {"slug": "mon-app"},
            "credentials": {"client_id": "sa-mon-app"},
            "is_new": false,
            "pending_approval": false,
            "secret_rotated": false,
        })),
    )
    .await;

    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = test_config(&server.uri(), &[]);
    // Credentials locales connues, version ≠ → re-register (le Hub répond
    // idempotent au lieu de faire tourner le secret).
    write_credentials_file(dir.path(), "old-cid\nold-sec\n1.2.2");
    let registry = registry_for(cfg.clone(), dir.path());

    let creds = registry
        .register()
        .await
        .expect("register idempotent → succès");
    assert_eq!(creds.client_id, "old-cid", "credentials mémoire conservées");
    assert_eq!(creds.client_secret, "old-sec");

    // Fichier intact : AUCUN save.
    assert_eq!(
        fs::read_to_string(dir.path().join(".hub_credentials")).expect("lire"),
        "old-cid\nold-sec\n1.2.2",
        "fichier credentials inchangé"
    );
    // Exactement 1 POST register, AUCUN regenerate-secret derrière.
    assert_eq!(
        received_at(&server, "/api/apps/register").await.len(),
        1,
        "aucune chaîne de récupération derrière le register idempotent"
    );
    assert_eq!(
        received_at(&server, "/api/apps/me/regenerate-secret")
            .await
            .len(),
        0
    );
}

#[tokio::test]
async fn test_register_secret_rotated_true_saves_credentials() {
    // Contrat Hub réel (Task 6), chemin ROTATION (Hub legacy sans token
    // valide, force-replace, T1…) : le marqueur a été envoyé mais le Hub répond
    // `secret_rotated: true` AVEC un client_secret frais dans `credentials`
    // → credentials fraîches à sauvegarder (branche save inchangée).
    let server = MockServer::start().await;
    mount_token(
        &server,
        ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "tok-rotated",
            "expires_at": iso_now_plus(&MockClock::new(fixed_epoch()), 30),
        })),
    )
    .await;
    mount_register(
        &server,
        ResponseTemplate::new(200).set_body_json(json!({
            "message": "app reconnectée — secret régénéré",
            "application": {"slug": "mon-app"},
            "credentials": {
                "client_id": "cid-rotated",
                "client_secret": "sec-rotated",
            },
            "is_new": false,
            "pending_approval": false,
            "secret_rotated": true,
        })),
    )
    .await;

    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = test_config(&server.uri(), &[]);
    write_credentials_file(dir.path(), "old-cid\nold-sec\n1.2.2");
    let registry = registry_for(cfg.clone(), dir.path());

    let creds = registry
        .register()
        .await
        .expect("secret_rotated:true → credentials fraîches");
    assert_eq!(creds.client_id, "cid-rotated");
    assert_eq!(creds.client_secret, "sec-rotated");
    assert_eq!(
        fs::read_to_string(dir.path().join(".hub_credentials")).expect("lire"),
        format!("cid-rotated\nsec-rotated\n{}", cfg.app_version()),
        "credentials fraîches sauvegardées malgré le marqueur"
    );
    assert_eq!(
        received_at(&server, "/api/apps/me/regenerate-secret")
            .await
            .len(),
        0
    );
}

#[tokio::test]
async fn test_register_full_response_saves_credentials() {
    // Vieux Hub : 200 avec client_id + client_secret (pas de flag) →
    // credentials sauvegardées dans le fichier (branche actuelle préservée).
    let server = MockServer::start().await;
    mount_token(
        &server,
        ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "tok-old-hub",
            "expires_at": iso_now_plus(&MockClock::new(fixed_epoch()), 30),
        })),
    )
    .await;
    mount_register(
        &server,
        register_ok_template("cid-old-hub", "sec-old-hub", false),
    )
    .await;

    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = test_config(&server.uri(), &[]);
    write_credentials_file(dir.path(), "old-cid\nold-sec\n1.2.2");
    let registry = registry_for(cfg.clone(), dir.path());

    let creds = registry
        .register()
        .await
        .expect("rotation vieux Hub → credentials complètes");
    assert_eq!(creds.client_id, "cid-old-hub");
    assert_eq!(creds.client_secret, "sec-old-hub");
    assert_eq!(
        fs::read_to_string(dir.path().join(".hub_credentials")).expect("lire"),
        format!("cid-old-hub\nsec-old-hub\n{}", cfg.app_version()),
        "credentials complètes sauvegardées (compat vieux Hub)"
    );
}

#[tokio::test]
async fn test_recover_idempotent_keeps_credentials() {
    // Le POST register du self-heal (`recover_credentials`) porte aussi le
    // marqueur : 409 → re-register trusted → 200 secret_rotated:false →
    // credentials conservées, aucune rotation, aucun fallback regenerate.
    let server = MockServer::start().await;
    mount_token(
        &server,
        ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "tok-trusted",
            "expires_at": iso_now_plus(&MockClock::new(fixed_epoch()), 30),
        })),
    )
    .await;
    mount_register(
        &server,
        SeqResponder::new(
            vec![ResponseTemplate::new(409)],
            // Contrat Hub réel (Task 6) — trusted idempotent : `secret_rotated`
            // TOP-LEVEL, `credentials` réduit au seul `client_id`.
            ResponseTemplate::new(200).set_body_json(json!({
                "message": "register idempotent — secret conservé",
                "application": {"slug": "mon-app"},
                "credentials": {"client_id": "sa-mon-app"},
                "is_new": false,
                "pending_approval": false,
                "secret_rotated": false,
            })),
        ),
    )
    .await;

    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = test_config(&server.uri(), &[]);
    write_credentials_file(dir.path(), "old-cid\nold-sec\n1.2.2");
    let registry = registry_for(cfg, dir.path());

    let creds = registry
        .register()
        .await
        .expect("chaîne 409 → trusted idempotent → succès");
    assert_eq!(creds.client_id, "old-cid", "credentials mémoire conservées");
    assert_eq!(creds.client_secret, "old-sec");
    assert_eq!(
        fs::read_to_string(dir.path().join(".hub_credentials")).expect("lire"),
        "old-cid\nold-sec\n1.2.2",
        "fichier intact (aucun save)"
    );
    assert_eq!(
        received_at(&server, "/api/apps/register").await.len(),
        2,
        "register initial (409) + re-register trusted, rien de plus"
    );
    assert_eq!(
        received_at(&server, "/api/apps/me/regenerate-secret")
            .await
            .len(),
        0,
        "aucun fallback legacy derrière un trusted idempotent"
    );
}

// ---------------------------------------------------------------------------
// Hub down : register → Err, boucle re-planifie, aucun panic
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_register_hub_down_app_stays_up() {
    let server = MockServer::start().await;
    mount_register(&server, ResponseTemplate::new(500)).await;

    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = test_config(&server.uri(), &[]);
    let clock = Arc::new(MockClock::new(fixed_epoch()));
    let registry = Arc::new(
        Registry::new(Arc::new(cfg))
            .with_storage_dir(dir.path().to_path_buf())
            .with_clock(clock.clone()),
    );

    // register() direct : 500 → Err (l'app reste up, pas de panic)
    let err = registry.register().await.expect_err("500 → RegistryError");
    assert!(
        matches!(err, RegistryError::RegisterFailed { status: 500 }),
        "erreur register : {err:?}"
    );

    // Boucle de fond : re-planifie avec backoff 1/2/4… cap 60 s, shutdown propre.
    let (tx, rx) = tokio::sync::watch::channel(false);
    let loop_registry = registry.clone();
    let handle = tokio::spawn(async move {
        loop_registry.run_register_loop(rx).await;
    });

    // Attendre au moins 2 tentatives ré-planifiées (poll, micro-sleeps réels).
    let mut attempts = 0;
    for _ in 0..30 {
        tokio::time::sleep(Duration::from_millis(30)).await;
        attempts = received(&server).await.len();
        if attempts >= 2 {
            break;
        }
    }
    assert!(
        attempts >= 2,
        "la boucle re-planifie après échec ({attempts} tentatives)"
    );

    // Backoff 1/2/4 s (horloge virtuelle — aucun sleep réel).
    let sleeps = clock.recorded_sleeps();
    assert!(
        sleeps.len() >= 3,
        "backoffs enregistrés : {:?}",
        sleeps.iter().map(|d| d.as_secs()).collect::<Vec<_>>()
    );
    assert_eq!(sleeps[0], Duration::from_secs(1));
    assert_eq!(sleeps[1], Duration::from_secs(2));
    assert_eq!(sleeps[2], Duration::from_secs(4));

    tx.send(true).expect("envoyer shutdown");
    let joined = tokio::time::timeout(Duration::from_secs(2), handle).await;
    assert!(
        joined.is_ok(),
        "la boucle s'arrête au shutdown (aucun blocage)"
    );
    assert!(
        joined.unwrap().is_ok(),
        "aucun panic dans la boucle register"
    );
}

// ---------------------------------------------------------------------------
// push_depends : depends.yaml → POST /api/apps/dependencies
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_push_depends_payload() {
    let server = MockServer::start().await;
    mount_token(
        &server,
        ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "tok-deps",
            "expires_at": iso_now_plus(&MockClock::new(fixed_epoch()), 30),
        })),
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/api/apps/dependencies"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true})))
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = test_config(&server.uri(), &[]);
    // App déjà enregistrée (credentials en cache, version courante).
    write_credentials_file(dir.path(), &format!("cid\nsec\n{}", cfg.app_version()));
    let registry = registry_for(cfg, dir.path());
    registry.register().await.expect("cache-hit register");

    let depends = dir.path().join("depends.yaml");
    fs::write(&depends, "depends_on:\n  - slug: x\n    note: n\n").expect("écrire depends.yaml");

    registry
        .push_depends(&depends)
        .await
        .expect("push_depends ok");

    let requests = received(&server).await;
    let paths: Vec<&str> = requests.iter().map(|r| r.url.path()).collect();
    assert!(
        paths.contains(&"/api/apps/dependencies"),
        "POST dependencies attendu, reçu {paths:?}"
    );
    let deps_req = requests
        .iter()
        .find(|r| r.url.path() == "/api/apps/dependencies")
        .expect("requête dependencies");
    let body: Value = serde_json::from_slice(&deps_req.body).expect("body json");
    assert_eq!(
        body,
        json!({"depends_on": [{"slug": "x", "note": "n"}]}),
        "payload depends exact"
    );
    let auth = deps_req
        .headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .expect("Authorization");
    assert_eq!(auth, "Bearer tok-deps");
    let slug = deps_req
        .headers
        .get("x-slug")
        .and_then(|v| v.to_str().ok())
        .expect("X-Slug");
    assert_eq!(slug, "mon-app");
}

#[tokio::test]
async fn test_push_depends_missing_file_is_noop() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = test_config(&server.uri(), &[]);
    write_credentials_file(dir.path(), &format!("cid\nsec\n{}", cfg.app_version()));
    let registry = registry_for(cfg, dir.path());
    registry.register().await.expect("cache-hit register");

    registry
        .push_depends(&dir.path().join("absent.yaml"))
        .await
        .expect("fichier absent → no-op Ok");
    assert!(
        received(&server).await.is_empty(),
        "aucun appel réseau sans depends.yaml (parité _load_depends_yaml)"
    );
}
