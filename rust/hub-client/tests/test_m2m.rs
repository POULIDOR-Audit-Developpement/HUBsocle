// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

//! Tests de parité M2M ↔ socle Python (`hub_socle/hub_client.py`) :
//! mint/cache token, resync 401, cooldown 403 borné, discovery 60 s,
//! call_discovered_service (X-Slug, outbox écritures), piggyback utilisateur.
//!
//! Hub simulé in-process (wiremock), horloge virtuelle (MockClock) pour les
//! cooldowns — aucun sleep réel > 1 s.

use std::collections::BTreeMap;
use std::fs;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use hub_client::config::Config;
use hub_client::m2m::{
    user_token_context, GuaranteeSink, M2mError, MultipartUpload, ResponseFormat, M2M,
    M2M_REPROBE_INTERVAL_S,
};
use hub_client::registry::{Clock, MockClock, Registry, RegistryError};

fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn test_config(server_uri: &str) -> Config {
    let rest = server_uri.strip_prefix("http://").expect("uri http://");
    let (host, port) = rest.rsplit_once(':').expect("host:port");
    Config::from_map(&map(&[
        ("APP_SLUG", "mon-app"),
        ("HUB_INTERNAL_HOST", host),
        ("HUB_API_PORT", port),
        ("APP_HOST", "10.0.0.42"),
    ]))
}

fn fixed_epoch() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
        .expect("epoch fixe")
        .with_timezone(&Utc)
}

fn iso_now_plus(clock: &MockClock, minutes: i64) -> String {
    (clock.now_utc() + chrono::Duration::minutes(minutes))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string()
}

fn token_ok(clock: &MockClock, token: &str, expires_in_min: i64) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "access_token": token,
        "expires_at": iso_now_plus(clock, expires_in_min),
    }))
}

// -- répondeur séquentiel ----------------------------------------------------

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

async fn mount_seq(server: &MockServer, verb: &str, route: &str, responder: SeqResponder) {
    Mock::given(method(verb))
        .and(path(route))
        .respond_with(responder)
        .mount(server)
        .await;
}

async fn received_at(server: &MockServer, route: &str) -> Vec<Request> {
    server
        .received_requests()
        .await
        .expect("requêtes enregistrées")
        .into_iter()
        .filter(|r| r.url.path() == route)
        .collect()
}

// -- capture des journaux (parité caplog) ---------------------------------------

/// Tampon partagé des lignes émises par le subscriber de capture.
#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Capture des événements `tracing` du thread courant (parité `caplog`) :
/// `#[tokio::test]` est mono-thread, tout ce que le test attend émet donc
/// ici. Ligne : `<LEVEL> <cible>: <message>` (DEBUG inclus).
struct LogCapture {
    buffer: LogBuffer,
    _guard: tracing::subscriber::DefaultGuard,
}

impl LogCapture {
    fn start() -> LogCapture {
        let buffer = LogBuffer::default();
        let writer = {
            let buffer = buffer.clone();
            move || buffer.clone()
        };
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .without_time()
            .with_writer(writer)
            .finish();
        LogCapture {
            buffer,
            _guard: tracing::subscriber::set_default(subscriber),
        }
    }

    /// Lignes capturées au niveau `level` et contenant `needle`.
    fn lines(&self, level: tracing::Level, needle: &str) -> Vec<String> {
        let bytes = self
            .buffer
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        String::from_utf8_lossy(&bytes)
            .lines()
            .filter(|line| line.starts_with(&format!("{level} ")) && line.contains(needle))
            .map(str::to_string)
            .collect()
    }

    /// Messages capturés au niveau `level` et contenant `needle` — le message
    /// seul, sans le préfixe `<LEVEL> <cible>: ` de la ligne.
    fn messages(&self, level: tracing::Level, needle: &str) -> Vec<String> {
        self.lines(level, needle)
            .into_iter()
            .map(|line| {
                line.split_once(": ")
                    .map(|(_, message)| message.to_string())
                    .unwrap_or(line)
            })
            .collect()
    }
}

// -- sink outbox de test -------------------------------------------------------

#[derive(Debug, Clone)]
struct SinkRecord {
    target_url: String,
    method: String,
    #[allow(dead_code)] // champ de parité outbox (l'app ne passe pas de headers)
    headers: Option<Value>,
    payload: Option<Value>,
    target_slug: Option<String>,
    auth_context: Option<Value>,
    max_retries: i32,
}

#[derive(Clone, Default)]
struct MockSink {
    records: Arc<Mutex<Vec<SinkRecord>>>,
}

impl MockSink {
    fn snapshot(&self) -> Vec<SinkRecord> {
        self.records
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

#[async_trait]
impl GuaranteeSink for MockSink {
    async fn enqueue(
        &self,
        target_url: String,
        method: String,
        headers: Option<Value>,
        payload: Option<Value>,
        target_slug: Option<String>,
        auth_context: Option<Value>,
        max_retries: i32,
    ) -> i64 {
        let mut records = self
            .records
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        records.push(SinkRecord {
            target_url,
            method,
            headers,
            payload,
            target_slug,
            auth_context,
            max_retries,
        });
        (records.len() as i64) * 10
    }
}

// -- setup ---------------------------------------------------------------------

struct Setup {
    m2m: Arc<M2M>,
    registry: Arc<Registry>,
    clock: Arc<MockClock>,
    sink: MockSink,
    dir: PathBuf,
    _dir: tempfile::TempDir,
}

/// Horloge virtuelle à gigue forcée (parité `_apply_jitter` borné) : même
/// temps virtuel que [`MockClock`], [`Clock::jitter_factor`] fixé.
struct JitterClock {
    inner: Arc<MockClock>,
    factor: f64,
}

impl Clock for JitterClock {
    fn now_utc(&self) -> DateTime<Utc> {
        self.inner.now_utc()
    }

    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        self.inner.sleep(duration)
    }

    fn jitter_factor(&self) -> f64 {
        self.factor
    }
}

/// Horloge virtuelle d'échanges si lents que chaque backoff de retry
/// franchit le throttle de resync (30 s) : chaque [`Clock::sleep`] avance
/// l'horloge de 31 s, quoi qu'il lui soit demandé. Sert à atteindre la
/// branche « max tentatives de resync » (trois récupérations réussies, chacune
/// suivie d'un jeton refusé).
struct SlowHubClock {
    inner: Arc<MockClock>,
}

impl Clock for SlowHubClock {
    fn now_utc(&self) -> DateTime<Utc> {
        self.inner.now_utc()
    }

    fn sleep(&self, _duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        self.inner.sleep(Duration::from_secs(31))
    }
}

/// Horloge virtuelle « suspendante » pour les boucles sans fin : `now` n'avance
/// que sur [`ManualClock::advance`], et [`Clock::sleep`] rend réellement la
/// main au runtime jusqu'à ce que l'horloge atteigne l'échéance (le
/// [`MockClock`], au sleep instantané, ferait tourner une boucle sans appel
/// réseau à vide). [`ManualClock::wait_sleeps`] attend que `n` sleep aient été
/// demandés : l'instant exact où la boucle se met en attente.
struct ManualClock {
    inner: Arc<MockClock>,
    /// Compteur de réveils : avancé par `advance`, attendu par les sleepers.
    wakeups: tokio::sync::watch::Sender<u64>,
    /// Compteur de sleep demandés (synchronisation test ↔ boucle).
    sleep_calls: tokio::sync::watch::Sender<u64>,
    sleeps: Mutex<Vec<Duration>>,
}

impl ManualClock {
    fn new(inner: Arc<MockClock>) -> ManualClock {
        ManualClock {
            inner,
            wakeups: tokio::sync::watch::channel(0).0,
            sleep_calls: tokio::sync::watch::channel(0).0,
            sleeps: Mutex::new(Vec::new()),
        }
    }

    /// Avance l'horloge virtuelle et réveille les sleepers.
    fn advance(&self, duration: Duration) {
        self.inner.advance(duration);
        self.wakeups.send_modify(|n| *n += 1);
    }

    /// Attend que `n` appels à [`Clock::sleep`] aient été faits.
    async fn wait_sleeps(&self, n: u64) {
        let mut calls = self.sleep_calls.subscribe();
        while *calls.borrow_and_update() < n {
            if calls.changed().await.is_err() {
                return;
            }
        }
    }

    /// Durées demandées à [`Clock::sleep`], dans l'ordre.
    fn requested_sleeps(&self) -> Vec<Duration> {
        self.sleeps
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl Clock for ManualClock {
    fn now_utc(&self) -> DateTime<Utc> {
        self.inner.now_utc()
    }

    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        let mut wakeups = self.wakeups.subscribe();
        let inner = self.inner.clone();
        let deadline =
            inner.now_utc() + chrono::Duration::milliseconds(duration.as_millis() as i64);
        self.sleeps
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(duration);
        self.sleep_calls.send_modify(|n| *n += 1);
        Box::pin(async move {
            while inner.now_utc() < deadline {
                // À chaque réveil, l'horloge décide : échéance atteinte ou non.
                if wakeups.changed().await.is_err() {
                    return;
                }
            }
        })
    }
}

/// M2M avec credentials pré-chargées (fichier version courante → cache-hit
/// register : aucun appel réseau avant le mint).
async fn setup(server: &MockServer) -> Setup {
    setup_with(server, true, None).await
}

/// `credentials = false` : app jamais enregistrée (aucun fichier
/// `.hub_credentials`, mémoire vide). `jitter = Some(f)` : horloge virtuelle à
/// gigue forcée `f` — [`Setup::clock`] reste le `MockClock` sous-jacent.
async fn setup_with(server: &MockServer, credentials: bool, jitter: Option<f64>) -> Setup {
    let mock = Arc::new(MockClock::new(fixed_epoch()));
    let clock: Arc<dyn Clock> = match jitter {
        Some(factor) => Arc::new(JitterClock {
            inner: mock.clone(),
            factor,
        }),
        None => mock.clone(),
    };
    setup_with_clock(server, credentials, clock, mock).await
}

/// `clock` : horloge injectée dans Registry et M2M ; `clock_mock` : le
/// [`MockClock`] exposé par [`Setup::clock`] (`advance`, `recorded_sleeps`).
async fn setup_with_clock(
    server: &MockServer,
    credentials: bool,
    clock: Arc<dyn Clock>,
    clock_mock: Arc<MockClock>,
) -> Setup {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = test_config(&server.uri());
    if credentials {
        fs::write(
            dir.path().join(".hub_credentials"),
            format!("cid-1\nsec-1\n{}", cfg.app_version()),
        )
        .expect("credentials préchargées");
    }
    let registry = Arc::new(
        Registry::new(Arc::new(cfg.clone()))
            .with_storage_dir(dir.path().to_path_buf())
            .with_clock(clock.clone()),
    );
    let sink = MockSink::default();
    let m2m = Arc::new(
        M2M::new(Arc::new(cfg), registry.clone())
            .with_sink(Arc::new(sink.clone()))
            .with_clock(clock),
    );
    Setup {
        m2m,
        registry,
        clock: clock_mock,
        sink,
        dir: dir.path().to_path_buf(),
        _dir: dir,
    }
}

// ---------------------------------------------------------------------------
// Token : cache marge 2 min / fallback 28 min
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_token_cached_until_margin() {
    let server = MockServer::start().await;
    let s = setup(&server).await;
    mount_seq(
        &server,
        "POST",
        "/api/auth/token",
        SeqResponder::new(
            vec![
                token_ok(&s.clock, "tok-a", 30),
                token_ok(&s.clock, "tok-b", 30),
            ],
            token_ok(&s.clock, "tok-tail", 30),
        ),
    )
    .await;

    assert_eq!(s.m2m.get_token().await.expect("token 1"), "tok-a");
    assert_eq!(s.m2m.get_token().await.expect("token caché"), "tok-a");
    // Marge 2 min : valide jusqu'à expiration - 2 min (T0+28min).
    s.clock.advance(Duration::from_secs(27 * 60));
    assert_eq!(
        s.m2m.get_token().await.expect("token encore caché (marge)"),
        "tok-a"
    );
    assert_eq!(received_at(&server, "/api/auth/token").await.len(), 1);

    // Au-delà de la marge → nouveau mint.
    s.clock.advance(Duration::from_secs(2 * 60));
    assert_eq!(
        s.m2m.get_token().await.expect("re-mint après marge"),
        "tok-b"
    );
    assert_eq!(received_at(&server, "/api/auth/token").await.len(), 2);
}

#[tokio::test]
async fn test_token_fallback_28min() {
    let server = MockServer::start().await;
    let s = setup(&server).await;
    // Réponse SANS expires_at → fallback now + 28 min.
    mount_seq(
        &server,
        "POST",
        "/api/auth/token",
        SeqResponder::new(
            vec![ResponseTemplate::new(200).set_body_json(json!({"access_token": "tok-x"}))],
            token_ok(&s.clock, "tok-y", 30),
        ),
    )
    .await;

    assert_eq!(s.m2m.get_token().await.expect("token 1"), "tok-x");
    // Fallback 28 min − marge 2 min = cache effectif 26 min (parité Python).
    s.clock.advance(Duration::from_secs(25 * 60));
    assert_eq!(
        s.m2m
            .get_token()
            .await
            .expect("encore dans le fallback 28 min"),
        "tok-x"
    );
    assert_eq!(received_at(&server, "/api/auth/token").await.len(), 1);

    s.clock.advance(Duration::from_secs(2 * 60)); // T0+27min > 26min
    assert_eq!(
        s.m2m.get_token().await.expect("re-mint après fallback"),
        "tok-y"
    );
    assert_eq!(received_at(&server, "/api/auth/token").await.len(), 2);
}

// ---------------------------------------------------------------------------
// 401 → resync (cooldown 30 s) → retry backoff 2^n
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_401_triggers_resync_then_retry() {
    let server = MockServer::start().await;
    let s = setup(&server).await;

    // Séquence des mints :
    // 1. get_token#1 → 200 tok-a (expires T0+1min : jamais caché, marge 2 min)
    // 2. get_token#2 → 401 → auto_resync
    // 3.    recover_credentials interne mint → 200 tok-recover (register porté)
    // 4.    retry get_token(1) après backoff 1 s → tail 401 → auto_resync
    //       refusée (cooldown 30 s) → Err, SANS nouveau register.
    mount_seq(
        &server,
        "POST",
        "/api/auth/token",
        SeqResponder::new(
            vec![
                token_ok(&s.clock, "tok-a", 1),
                ResponseTemplate::new(401),
                token_ok(&s.clock, "tok-recover", 1),
            ],
            ResponseTemplate::new(401),
        ),
    )
    .await;
    mount_seq(
        &server,
        "POST",
        "/api/apps/register",
        SeqResponder::new(
            vec![ResponseTemplate::new(200).set_body_json(json!({
                "is_new": false,
                "credentials": {"client_id": "cid-healed", "client_secret": "sec-healed"},
            }))],
            ResponseTemplate::new(200).set_body_json(json!({
                "is_new": false,
                "credentials": {"client_id": "cid-healed", "client_secret": "sec-healed"},
            })),
        ),
    )
    .await;

    // 1er mint OK.
    assert_eq!(s.m2m.get_token().await.expect("token initial"), "tok-a");

    // 2e demande → 401 → resync → retry → 401 → resync ignoré (cooldown
    // 30 s) : le coupe-circuit est armé, l'appel rend son échéance.
    let err = s.m2m.get_token().await.expect_err("chaîne 401 bornée");
    assert!(
        matches!(err, M2mError::CooldownUntil { .. }),
        "erreur attendue CooldownUntil, obtenu {err:?}"
    );

    let token_hits = received_at(&server, "/api/auth/token").await.len();
    assert_eq!(
        token_hits, 4,
        "mint initial + 401 + mint resync + retry mint"
    );
    let registers = received_at(&server, "/api/apps/register").await;
    assert_eq!(
        registers.len(),
        1,
        "UN SEUL register (2e resync bloquée cooldown 30 s)"
    );
    // Parité enforced : le register trusted porte le token minté au passage.
    let auth = registers[0]
        .headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .expect("Authorization sur register trusted");
    assert_eq!(auth, "Bearer tok-recover");

    // Backoff du retry = 1 s (2^0) sur l'horloge virtuelle.
    assert_eq!(s.clock.recorded_sleeps(), vec![Duration::from_secs(1)]);
}

#[tokio::test]
async fn test_throttled_resync_arms_cooldown_and_returns_cooldown_until() {
    // Resync « throttlé » : le jeton est refusé 401 alors que le throttle de
    // resync de 30 s est encore actif (une récupération vient de réussir, le
    // jeton reste refusé). Le coupe-circuit s'arme tout de même : un cooldown
    // est actif à l'issue de l'appel, c'est donc `CooldownUntil` — la cause
    // première de l'échec des prochains appels — et non `ResyncFailed`,
    // réservé à l'absence de cooldown.
    let server = MockServer::start().await;
    let s = setup(&server).await;
    // Jetons : refus, refus du mint SA de la récupération, refus du retry.
    mount_seq(
        &server,
        "POST",
        "/api/auth/token",
        SeqResponder::new(vec![], ResponseTemplate::new(401)),
    )
    .await;
    // Une ré-inscription acceptée (récupération) : c'est elle qui pose
    // l'horodatage du throttle de 30 s.
    mount_seq(
        &server,
        "POST",
        "/api/apps/register",
        SeqResponder::new(
            vec![ResponseTemplate::new(200).set_body_json(json!({
                "is_new": false,
                "credentials": {"client_id": "cid-healed", "client_secret": "sec-healed"},
            }))],
            ResponseTemplate::new(401),
        ),
    )
    .await;

    let err = s
        .m2m
        .get_token()
        .await
        .expect_err("401 puis resync ignoré (throttle 30 s)");
    assert!(
        matches!(err, M2mError::CooldownUntil { .. }),
        "attendu CooldownUntil, obtenu {err:?}"
    );
    assert_eq!(
        remaining_secs(&s, err),
        15,
        "coupe-circuit armé au palier 1, et c'est lui que rend l'appel"
    );
    assert_eq!(
        received_at(&server, "/api/apps/register").await.len(),
        1,
        "resync ignoré : pas de seconde ré-inscription"
    );
    assert_eq!(
        s.clock.recorded_sleeps(),
        vec![Duration::from_secs(1)],
        "un seul backoff de retry"
    );
    assert!(
        s.m2m.is_m2m_unavailable(),
        "le jeton est refusé : la santé doit le refléter"
    );
}

// ---------------------------------------------------------------------------
// 403 « SA désactivé » (Hub strict, app pending) : credentials conservées,
// zéro réinscription, cooldown 60·2^(n-1) cap 300 s dès le premier refus
// ---------------------------------------------------------------------------

// 403 « SA désactivé » (Hub strict, app pending) : credentials CONSERVÉES, zéro
// réinscription (le Hub répondrait 401 « jeton absent »), cooldown 60·2^(n-1) cap 300 s.
#[tokio::test]
async fn test_m2m_403_cooldown_bounded() {
    let server = MockServer::start().await;
    let s = setup(&server).await;
    mount_seq(
        &server,
        "POST",
        "/api/auth/token",
        SeqResponder::new(vec![], ResponseTemplate::new(403)),
    )
    .await;
    mount_seq(
        &server,
        "POST",
        "/api/apps/register",
        SeqResponder::new(
            vec![],
            ResponseTemplate::new(401).set_body_json(
                json!({"detail": "Token M2M requis pour réinscrire cette application"}),
            ),
        ),
    )
    .await;

    let err = s.m2m.get_token().await.expect_err("403 série 1");
    assert!(matches!(err, M2mError::CooldownUntil { .. }), "{err:?}");
    assert_eq!(
        received_at(&server, "/api/apps/register").await.len(),
        0,
        "403 SA désactivé : aucune réinscription"
    );
    assert_eq!(
        received_at(&server, "/api/auth/token").await.len(),
        1,
        "un seul mint par cycle"
    );
    assert!(
        s.dir.join(".hub_credentials").exists(),
        "credentials conservées sur 403"
    );
    assert!(
        s.m2m.is_m2m_unavailable(),
        "mint refusé → la santé doit le refléter"
    );

    s.clock.advance(Duration::from_secs(61)); // strike 2 → 120 s
    assert!(matches!(
        s.m2m.get_token().await.expect_err("403 série 2"),
        M2mError::CooldownUntil { .. }
    ));
    s.clock.advance(Duration::from_secs(121)); // strike 3 → 240 s
    assert!(matches!(
        s.m2m.get_token().await.expect_err("403 série 3"),
        M2mError::CooldownUntil { .. }
    ));
    s.clock.advance(Duration::from_secs(301)); // strike 4 → plafond 300 s
    let err4 = s.m2m.get_token().await.expect_err("403 série 4");
    assert!(matches!(err4, M2mError::CooldownUntil { .. }));
    let until = match err4 {
        M2mError::CooldownUntil { until } => until,
        other => unreachable!("{other:?}"),
    };
    assert!(
        (until - s.clock.now_utc()).num_seconds() <= 300,
        "plafond 300 s"
    );
    assert_eq!(received_at(&server, "/api/auth/token").await.len(), 4);
    assert_eq!(received_at(&server, "/api/apps/register").await.len(), 0);
    assert!(
        s.clock.recorded_sleeps().is_empty(),
        "plus de backoff intra-série : {:?}",
        s.clock.recorded_sleeps()
    );
}

#[tokio::test]
async fn test_403_then_approval_recovers_token() {
    let server = MockServer::start().await;
    let s = setup(&server).await;
    let before = fs::read_to_string(s.dir.join(".hub_credentials")).unwrap();
    // 1 refus (app pending) puis approbation : 200 indéfini (même corps que test_token_cached_until_margin).
    mount_seq(
        &server,
        "POST",
        "/api/auth/token",
        SeqResponder::new(
            vec![ResponseTemplate::new(403)],
            ResponseTemplate::new(200).set_body_json(json!({"access_token": "tok-ok"})),
        ),
    )
    .await;
    mount_seq(
        &server,
        "POST",
        "/api/apps/register",
        SeqResponder::new(vec![], ResponseTemplate::new(401)),
    )
    .await;

    assert!(matches!(
        s.m2m.get_token().await.expect_err("app pending"),
        M2mError::CooldownUntil { .. }
    ));
    assert!(s.m2m.is_m2m_unavailable());
    s.clock.advance(Duration::from_secs(61)); // approbation admin + fin du cooldown
    assert_eq!(
        s.m2m
            .get_token()
            .await
            .expect("app approuvée : le secret conservé doit minter"),
        "tok-ok"
    );
    assert!(!s.m2m.is_m2m_unavailable());
    assert_eq!(received_at(&server, "/api/apps/register").await.len(), 0);
    assert_eq!(
        fs::read_to_string(s.dir.join(".hub_credentials")).unwrap(),
        before,
        "fichier credentials intact"
    );
}

#[tokio::test]
async fn test_401_invalid_secret_flags_m2m_unavailable() {
    // Mêmes répondeurs que test_401_triggers_resync_then_retry (token 401,
    // register 200 de récupération) : 1er mint OK, puis chaîne 401 bornée.
    let server = MockServer::start().await;
    let s = setup(&server).await;
    mount_seq(
        &server,
        "POST",
        "/api/auth/token",
        SeqResponder::new(
            vec![
                token_ok(&s.clock, "tok-a", 1),
                ResponseTemplate::new(401),
                token_ok(&s.clock, "tok-recover", 1),
            ],
            ResponseTemplate::new(401),
        ),
    )
    .await;
    let recovered = ResponseTemplate::new(200).set_body_json(json!({
        "is_new": false,
        "credentials": {"client_id": "cid-healed", "client_secret": "sec-healed"},
    }));
    mount_seq(
        &server,
        "POST",
        "/api/apps/register",
        SeqResponder::new(vec![recovered.clone()], recovered),
    )
    .await;

    assert_eq!(s.m2m.get_token().await.expect("token initial"), "tok-a");
    assert!(
        !s.m2m.is_m2m_unavailable(),
        "mint 200 → canal M2M disponible"
    );
    let _ = s.m2m.get_token().await;
    assert!(
        s.m2m.is_m2m_unavailable(),
        "secret invalide → canal M2M indisponible"
    );
}

// ---------------------------------------------------------------------------
// Coupe-circuit 401 — impasse « jeton 401 puis ré-inscription 401 » :
// cooldown 15 s → 1800 s (parité _M2M_401_BACKOFF_STEPS_S), un seul ERROR
// par épisode, tout remis à zéro au premier jeton 200
// ---------------------------------------------------------------------------

/// Hub en impasse : le jeton est toujours refusé (401 « Identifiants service
/// account invalides ») et la ré-inscription sans jeton aussi (401 « Token M2M
/// requis pour réinscrire cette application ») — incident du 06/12/2026.
async fn dead_end_mocks(server: &MockServer) {
    mount_seq(
        server,
        "POST",
        "/api/auth/token",
        SeqResponder::new(vec![], ResponseTemplate::new(401)),
    )
    .await;
    mount_seq(
        server,
        "POST",
        "/api/apps/register",
        SeqResponder::new(
            vec![],
            ResponseTemplate::new(401).set_body_json(
                json!({"detail": "Token M2M requis pour réinscrire cette application"}),
            ),
        ),
    )
    .await;
}

/// Échéance portée par une erreur `CooldownUntil` (panique sur tout autre
/// variant : le message porte la fausse réponse).
fn cooldown_until(err: M2mError) -> DateTime<Utc> {
    match err {
        M2mError::CooldownUntil { until } => until,
        other => unreachable!("{other:?}"),
    }
}

/// Secondes restant avant l'échéance du cooldown annoncé par `err`.
fn remaining_secs(s: &Setup, err: M2mError) -> i64 {
    (cooldown_until(err) - s.clock.now_utc()).num_seconds()
}

#[tokio::test]
async fn test_401_dead_end_cooldown_follows_steps() {
    let server = MockServer::start().await;
    let s = setup(&server).await;
    dead_end_mocks(&server).await;
    let mut durations = vec![];
    for _ in 0..9 {
        let err = s.m2m.get_token().await.expect_err("impasse");
        durations.push(remaining_secs(&s, err));
        s.clock.advance(Duration::from_secs(1801)); // le temps passe
    }
    assert_eq!(durations, vec![15, 30, 60, 120, 300, 600, 1200, 1800, 1800]);
    assert_eq!(
        received_at(&server, "/api/auth/token").await.len(),
        18,
        "2 mints par cycle"
    );
    assert_eq!(
        received_at(&server, "/api/apps/register").await.len(),
        9,
        "1 ré-inscription par cycle"
    );
}

#[tokio::test]
async fn test_401_dead_end_logs_error_once() {
    let server = MockServer::start().await;
    let s = setup(&server).await;
    dead_end_mocks(&server).await;
    assert!(!s.m2m.dead_end_logged());
    let logs = LogCapture::start();
    for _ in 0..3 {
        let _ = s.m2m.get_token().await;
        s.clock.advance(Duration::from_secs(1801));
    }
    assert!(
        s.m2m.dead_end_logged(),
        "le drapeau est posé au premier ERROR, pas répété"
    );
    assert_eq!(received_at(&server, "/api/apps/register").await.len(), 3);
    // Parité caplog (`test_dead_end_logs_error_once_then_debug`) : un seul
    // ERROR pour la signature d'impasse, les répétitions en DEBUG.
    assert_eq!(
        logs.lines(tracing::Level::ERROR, "Resync échoué").len(),
        1,
        "un seul ERROR par épisode : {:?}",
        logs.lines(tracing::Level::ERROR, "Resync échoué")
    );
    assert_eq!(
        logs.lines(tracing::Level::DEBUG, "Resync échoué").len(),
        2,
        "les répétitions passent en DEBUG"
    );
    // Le 401 de ré-inscription vu par le registry n'ajoute pas un ERROR par
    // tentative : la signature est portée par `m2m`, une fois.
    assert!(
        logs.lines(
            tracing::Level::ERROR,
            "Impossible de récupérer les credentials"
        )
        .is_empty(),
        "le 401 de recover_credentials ne doit pas se journaliser en ERROR"
    );
    assert_eq!(
        logs.lines(
            tracing::Level::DEBUG,
            "Impossible de récupérer les credentials"
        )
        .len(),
        3,
        "chaque tentative de ré-inscription refusée reste tracée en DEBUG"
    );
}

#[tokio::test]
async fn test_401_dead_end_error_announces_cause_and_delay_before_next_try() {
    // Parité `test_dead_end_error_announces_cause_and_delay_before_next_try` :
    // l'ERROR d'épisode dit sa cause (jeton M2M refusé 401, ré-inscription
    // refusée : identifiants orphelins) et le délai avant la nouvelle
    // tentative — celui du palier réellement armé. Gigue neutre : 15 s au
    // premier épisode, puis 30 s et 60 s pour les répétitions, en DEBUG.
    let server = MockServer::start().await;
    let s = setup(&server).await;
    dead_end_mocks(&server).await;
    let logs = LogCapture::start();
    for _ in 0..3 {
        let _ = s.m2m.get_token().await;
        s.clock.advance(Duration::from_secs(1801));
    }
    let episode = |level| logs.lines(level, "Resync échoué");
    assert_eq!(episode(tracing::Level::ERROR).len(), 1, "un seul ERROR");
    assert_eq!(
        episode(tracing::Level::DEBUG).len(),
        2,
        "les répétitions en DEBUG"
    );
    let first = &episode(tracing::Level::ERROR)[0];
    assert!(first.contains("401"), "la cause : {first}");
    assert!(
        first.contains("ré-inscription refusée"),
        "la cause : {first}"
    );
    assert!(
        first.contains("nouvelle tentative dans 15s"),
        "le délai armé : {first}"
    );
    let debugs = episode(tracing::Level::DEBUG);
    assert!(
        debugs[0].contains("nouvelle tentative dans 30s"),
        "le délai de SA répétition : {}",
        debugs[0]
    );
    assert!(
        debugs[1].contains("nouvelle tentative dans 60s"),
        "le délai de SA répétition : {}",
        debugs[1]
    );
}

#[tokio::test]
async fn test_401_dead_end_error_announces_jittered_delay() {
    // Le délai annoncé est celui du palier réellement armé, gigue comprise :
    // 15 s × 1,2 → 18 s, 15 s × 0,8 → 12 s.
    for (factor, expected) in [(1.2, "18s"), (0.8, "12s")] {
        let server = MockServer::start().await;
        let s = setup_with(&server, true, Some(factor)).await;
        dead_end_mocks(&server).await;
        let logs = LogCapture::start();
        let _ = s.m2m.get_token().await;
        let first = &logs.lines(tracing::Level::ERROR, "Resync échoué")[0];
        assert!(
            first.contains(&format!("nouvelle tentative dans {expected}")),
            "gigue × {factor} : {first}"
        );
    }
}

#[tokio::test]
async fn test_401_dead_end_first_200_resets_strikes() {
    let server = MockServer::start().await;
    let s = setup(&server).await;
    // Impasse, impasse, jeton 200, puis de nouveau l'impasse.
    mount_seq(
        &server,
        "POST",
        "/api/auth/token",
        SeqResponder::new(
            vec![
                ResponseTemplate::new(401),
                ResponseTemplate::new(401),
                ResponseTemplate::new(401),
                ResponseTemplate::new(401),
                token_ok(&s.clock, "tok-ok", 30),
            ],
            ResponseTemplate::new(401),
        ),
    )
    .await;
    mount_seq(
        &server,
        "POST",
        "/api/apps/register",
        SeqResponder::new(vec![], ResponseTemplate::new(401)),
    )
    .await;

    assert_eq!(
        remaining_secs(&s, s.m2m.get_token().await.expect_err("impasse 1")),
        15,
        "strike 1"
    );
    s.clock.advance(Duration::from_secs(1801));
    assert_eq!(
        remaining_secs(&s, s.m2m.get_token().await.expect_err("impasse 2")),
        30,
        "strike 2"
    );
    s.clock.advance(Duration::from_secs(1801));
    assert_eq!(s.m2m.get_token().await.expect("jeton 200"), "tok-ok");
    assert!(!s.m2m.is_m2m_unavailable());

    // Premier jeton 200 : compteur remis à zéro → la prochaine impasse
    // repart au palier 1 (pas 60 s).
    s.clock.advance(Duration::from_secs(30 * 60)); // cache token expiré (marge 2 min)
    assert_eq!(
        remaining_secs(&s, s.m2m.get_token().await.expect_err("impasse 3")),
        15,
        "compteur 401 remis à zéro au premier jeton 200"
    );
}

#[tokio::test]
async fn test_401_dead_end_error_is_rearmed_after_success() {
    let server = MockServer::start().await;
    let s = setup(&server).await;
    // Impasse, jeton 200, puis de nouveau l'impasse : deux épisodes.
    mount_seq(
        &server,
        "POST",
        "/api/auth/token",
        SeqResponder::new(
            vec![
                ResponseTemplate::new(401),
                ResponseTemplate::new(401),
                token_ok(&s.clock, "tok-ok", 30),
                ResponseTemplate::new(401),
                ResponseTemplate::new(401),
            ],
            ResponseTemplate::new(401),
        ),
    )
    .await;
    mount_seq(
        &server,
        "POST",
        "/api/apps/register",
        SeqResponder::new(vec![], ResponseTemplate::new(401)),
    )
    .await;
    let logs = LogCapture::start();

    assert_eq!(
        remaining_secs(&s, s.m2m.get_token().await.expect_err("impasse 1")),
        15
    );
    assert!(s.m2m.dead_end_logged());
    s.clock.advance(Duration::from_secs(1801));
    assert_eq!(s.m2m.get_token().await.expect("jeton 200"), "tok-ok");
    assert!(
        !s.m2m.dead_end_logged(),
        "le mint 200 réarme le journal d'impasse"
    );

    s.clock.advance(Duration::from_secs(28 * 60)); // cache token expiré (marge 2 min)
    assert_eq!(
        remaining_secs(&s, s.m2m.get_token().await.expect_err("impasse 2")),
        15
    );
    assert!(s.m2m.dead_end_logged());
    // Parité caplog (`test_dead_end_error_is_rearmed_after_success`) : un
    // ERROR par épisode, jamais de DEBUG sans ERROR d'abord.
    assert_eq!(
        logs.lines(tracing::Level::ERROR, "Resync échoué").len(),
        2,
        "un nouvel épisode réémet un ERROR"
    );
    assert!(logs
        .lines(tracing::Level::DEBUG, "Resync échoué")
        .is_empty());
}

#[tokio::test]
async fn test_403_during_401_dead_end_shares_cooldown_keeps_counters_apart() {
    let server = MockServer::start().await;
    let s = setup(&server).await;
    // Jeton : impasse (401 ×2), 403, impasse (401 ×2), jeton 200, 403,
    // impasse (401 ×2).
    mount_seq(
        &server,
        "POST",
        "/api/auth/token",
        SeqResponder::new(
            vec![
                ResponseTemplate::new(401),
                ResponseTemplate::new(401),
                ResponseTemplate::new(403),
                ResponseTemplate::new(401),
                ResponseTemplate::new(401),
                token_ok(&s.clock, "tok-ok", 30),
                ResponseTemplate::new(403),
                ResponseTemplate::new(401),
                ResponseTemplate::new(401),
            ],
            ResponseTemplate::new(403),
        ),
    )
    .await;
    mount_seq(
        &server,
        "POST",
        "/api/apps/register",
        SeqResponder::new(vec![], ResponseTemplate::new(401)),
    )
    .await;

    // Impasse 401 : strike 401 = 1 → 15 s (2 mints refusés, 1 ré-inscription refusée).
    assert_eq!(
        remaining_secs(&s, s.m2m.get_token().await.expect_err("impasse 401")),
        15
    );
    assert_eq!(received_at(&server, "/api/apps/register").await.len(), 1);

    // 403 pendant l'impasse : strike 403 = 1 → 60 s (pas 120 : l'impasse 401
    // ne compte pas), aucune ré-inscription.
    s.clock.advance(Duration::from_secs(16));
    let until_403 = cooldown_until(s.m2m.get_token().await.expect_err("403"));
    assert_eq!(
        (until_403 - s.clock.now_utc()).num_seconds(),
        60,
        "le 403 ne compte pas les strikes 401"
    );
    assert_eq!(
        received_at(&server, "/api/apps/register").await.len(),
        1,
        "403 : aucune réinscription"
    );

    // Un seul cooldown pour les deux : tant qu'il est actif, plus aucun appel
    // réseau, quel que soit le motif.
    let until = cooldown_until(s.m2m.get_token().await.expect_err("cooldown du 403"));
    assert_eq!(until, until_403, "cooldown partagé 401/403");
    assert_eq!(received_at(&server, "/api/auth/token").await.len(), 3);

    // Compteurs distincts : l'impasse 401 reprend à SON palier 2 (30 s),
    // ignorant le strike 403.
    s.clock.advance(Duration::from_secs(61));
    assert_eq!(
        remaining_secs(&s, s.m2m.get_token().await.expect_err("impasse 401")),
        30,
        "strike 401 = 2"
    );

    // Premier jeton 200 : tout est remis à zéro.
    s.clock.advance(Duration::from_secs(31));
    assert_eq!(s.m2m.get_token().await.expect("jeton 200"), "tok-ok");
    assert!(!s.m2m.is_m2m_unavailable());

    // Un nouveau 403 repart à 60 s (strike 403 = 1)…
    s.clock.advance(Duration::from_secs(30 * 60)); // cache token expiré (marge 2 min)
    assert_eq!(
        remaining_secs(&s, s.m2m.get_token().await.expect_err("403 après 200")),
        60,
        "strike 403 remis à zéro au premier jeton 200"
    );
    // …et une nouvelle impasse au palier 1 (strike 401 = 1).
    s.clock.advance(Duration::from_secs(61));
    assert_eq!(
        remaining_secs(&s, s.m2m.get_token().await.expect_err("impasse après 200")),
        15,
        "strike 401 remis à zéro au premier jeton 200"
    );
    assert_eq!(
        received_at(&server, "/api/apps/register").await.len(),
        3,
        "une ré-inscription par impasse, jamais sur 403"
    );
}

#[tokio::test]
async fn test_401_dead_end_cooldown_applies_clock_jitter() {
    // Parité `test_apply_jitter_stays_within_20_percent` : un palier de 15 s
    // donne 18 s (× 1,2) ou 12 s (× 0,8) selon la gigue de l'horloge.
    for (factor, expected) in [(1.2, 18), (0.8, 12)] {
        let server = MockServer::start().await;
        let s = setup_with(&server, true, Some(factor)).await;
        dead_end_mocks(&server).await;
        assert_eq!(
            remaining_secs(&s, s.m2m.get_token().await.expect_err("impasse")),
            expected,
            "gigue × {factor}"
        );
    }
}

#[tokio::test]
async fn test_401_dead_end_cooldown_blocks_every_resync_path() {
    let server = MockServer::start().await;
    let s = setup(&server).await;
    dead_end_mocks(&server).await;
    // Appels Hub portant un token explicite (aucun mint) : 401 → resync.
    mount_seq(
        &server,
        "GET",
        "/api/thing",
        SeqResponder::new(vec![], ResponseTemplate::new(401)),
    )
    .await;
    mount_seq(
        &server,
        "POST",
        "/api/blob",
        SeqResponder::new(vec![], ResponseTemplate::new(401)),
    )
    .await;
    let upload = MultipartUpload {
        file_field: "file".to_string(),
        file_name: "backup_x.zip".to_string(),
        file_content_type: "application/zip".to_string(),
        file_bytes: Vec::new(),
        fields: Vec::new(),
    };

    // Impasse : cooldown posé (palier 1), canal M2M indisponible.
    assert_eq!(
        remaining_secs(&s, s.m2m.get_token().await.expect_err("impasse")),
        15
    );
    assert!(s.m2m.is_m2m_unavailable());
    assert_eq!(received_at(&server, "/api/auth/token").await.len(), 2);
    assert_eq!(received_at(&server, "/api/apps/register").await.len(), 1);

    // Cooldown actif : aucun appel réseau.
    assert!(matches!(
        s.m2m.get_token().await.expect_err("cooldown"),
        M2mError::CooldownUntil { .. }
    ));
    assert_eq!(
        received_at(&server, "/api/auth/token").await.len(),
        2,
        "cooldown : pas de mint"
    );

    // 16 s plus tard : le coupe-circuit (15 s) est levé, mais le resync en
    // échec a posé son horodatage — le cooldown de 30 s s'applique enfin.
    // Un mint, aucune ré-inscription ; le compte 401 monte au palier 2, et le
    // cooldown armé (30 s) est rendu comme tel, même sur un resync ignoré.
    s.clock.advance(Duration::from_secs(16));
    let err = s.m2m.get_token().await.expect_err("resync ignoré (30 s)");
    assert!(
        matches!(err, M2mError::CooldownUntil { .. }),
        "resync ignoré mais coupe-circuit armé : {err:?}"
    );
    assert_eq!(remaining_secs(&s, err), 30, "palier 2");
    assert_eq!(received_at(&server, "/api/auth/token").await.len(), 3);
    assert_eq!(
        received_at(&server, "/api/apps/register").await.len(),
        1,
        "resync ignoré : pas de ré-inscription"
    );

    // 31 s plus tard : nouvelle impasse complète, palier 3 (60 s).
    s.clock.advance(Duration::from_secs(31));
    assert_eq!(
        remaining_secs(&s, s.m2m.get_token().await.expect_err("impasse")),
        60
    );
    assert_eq!(received_at(&server, "/api/apps/register").await.len(), 2);

    // 31 s plus tard : le cooldown de resync (30 s) est écoulé, pas le
    // coupe-circuit. Les voies de resync directes (`call_hub_endpoint` et sa
    // variante multipart) restent coupées : aucun mint, aucune ré-inscription.
    s.clock.advance(Duration::from_secs(31));
    let logs = LogCapture::start();
    let call = "/api/thing";
    assert!(s
        .m2m
        .call_hub_endpoint(call, "GET", Duration::from_secs(30), Some("user-tok"), None)
        .await
        .is_none());
    assert!(s
        .m2m
        .call_hub_endpoint_multipart(
            "/api/blob",
            "POST",
            Duration::from_secs(30),
            Some("user-tok"),
            &upload,
        )
        .await
        .is_none());
    assert_eq!(
        received_at(&server, "/api/auth/token").await.len(),
        5,
        "coupe-circuit actif : aucun mint par les voies de resync directes"
    );
    assert_eq!(
        received_at(&server, "/api/apps/register").await.len(),
        2,
        "coupe-circuit actif : aucune ré-inscription par les voies directes"
    );
    assert_eq!(received_at(&server, "/api/thing").await.len(), 1);
    assert_eq!(received_at(&server, "/api/blob").await.len(), 1);
    // Les abandons passent par le journal d'impasse : l'épisode est déjà
    // journalisé en ERROR (première impasse), ils restent en DEBUG.
    assert!(
        logs.lines(tracing::Level::ERROR, "abandon de l'appel Hub")
            .is_empty(),
        "pas de second ERROR dans le même épisode : {:?}",
        logs.lines(tracing::Level::ERROR, "abandon de l'appel Hub")
    );
    assert_eq!(
        logs.lines(tracing::Level::DEBUG, "abandon de l'appel Hub")
            .len(),
        2,
        "chaque abandon reste tracé en DEBUG"
    );
    assert!(matches!(
        s.m2m.get_token().await.expect_err("cooldown"),
        M2mError::CooldownUntil { .. }
    ));
}

#[tokio::test]
async fn test_caller_failure_logs_error_once_per_episode() {
    // Parité `_log_dead_end` côté appelants : les épisodes conclus par
    // `call_hub_endpoint` (JSON et multipart) et `call_discovered_service`
    // partagent le drapeau de déduplication — un seul ERROR informatif par
    // épisode, quel que soit l'appelant, puis DEBUG ; réarmé au mint 200
    // suivant. L'abandon de l'appel lui-même n'est qu'une trace DEBUG.
    let server = MockServer::start().await;
    let s = setup(&server).await;
    mount_app_call_episode(
        &server,
        &s.clock,
        SeqResponder::new(vec![], register_refused()),
    )
    .await;
    let upload = empty_upload();
    let timeout = Duration::from_secs(30);
    let episode_errors = |logs: &LogCapture| logs.messages(tracing::Level::ERROR, "Resync échoué");

    // L'app détient un jeton en cache quand l'épisode commence.
    assert_eq!(s.m2m.get_token().await.expect("jeton en cache"), "tok-ok");
    let logs = LogCapture::start();
    // Deux appels en échec par appelant, dans le même épisode.
    for _ in 0..2 {
        assert!(s
            .m2m
            .call_hub_endpoint("/api/thing", "GET", timeout, Some("user-tok"), None)
            .await
            .is_none());
        assert!(s
            .m2m
            .call_hub_endpoint_multipart("/api/blob", "POST", timeout, Some("user-tok"), &upload)
            .await
            .is_none());
        assert!(s
            .m2m
            .call_discovered_service(
                "svc-a",
                "/api/ping",
                "GET",
                timeout,
                ResponseFormat::Json,
                None,
            )
            .await
            .is_err());
    }
    assert_eq!(
        episode_errors(&logs),
        vec![dead_end_message(CAUSE_REFUSED, 15)],
        "un seul ERROR par épisode, appelants confondus"
    );
    // Les appels à token explicite suivants tombent sur un cooldown déjà
    // armé : leur resync est ignoré, ni strike ni ERROR — une trace DEBUG de
    // non-conclusion. Ceux au service découvert passent par `get_token` :
    // sous cooldown ils s'arrêtent avant même l'appel (`CooldownUntil`),
    // sans conclure — la conclusion par cet appelant est couverte par
    // `test_call_discovered_service_returns_cooldown_until_when_armed`.
    assert!(
        logs.messages(tracing::Level::DEBUG, "Resync échoué — jeton")
            .is_empty(),
        "l'épisode n'est pas répété : {:?}",
        logs.messages(tracing::Level::DEBUG, "Resync échoué — jeton")
    );
    assert_eq!(
        logs.messages(tracing::Level::DEBUG, "Resync ignoré après un 401 d'appel"),
        vec![NOTHING_TO_CONCLUDE.to_string(); 3],
        "chaque appel dont le resync est ignoré laisse sa trace"
    );
    assert_eq!(
        logs.lines(tracing::Level::DEBUG, "Resync échoué, abandon")
            .len(),
        4,
        "chaque appel abandonné laisse sa trace DEBUG"
    );
    assert_eq!(
        received_at(&server, "/api/ping").await.len(),
        0,
        "sous cooldown, l'appel au service découvert s'arrête avant l'appel"
    );
    assert_eq!(
        received_at(&server, "/api/apps/register").await.len(),
        1,
        "un seul resync tenté (les suivants sont ignorés, cooldown 30 s)"
    );

    // Mint 200 : le journal d'impasse est réarmé — le prochain échec d'un
    // appelant se journalise de nouveau en ERROR.
    s.clock.advance(Duration::from_secs(30 * 60)); // cache du jeton expiré
    assert_eq!(s.m2m.get_token().await.expect("jeton 200"), "tok-ok");
    assert!(!s.m2m.dead_end_logged());
    assert!(s
        .m2m
        .call_hub_endpoint("/api/thing", "GET", timeout, Some("user-tok"), None)
        .await
        .is_none());
    assert_eq!(
        episode_errors(&logs).len(),
        2,
        "réarmé après un mint 200 : {:?}",
        episode_errors(&logs)
    );
}

// Chemin « sans identifiants » (app jamais enregistrée) : ré-inscription
// refusée en 401 — parité `_register_401_logged` (socle 2.41.0).

#[tokio::test]
async fn test_register_401_logged_once() {
    // Parité `test_register_401_logged_once` : 401 répété → la 1ʳᵉ occurrence
    // en ERROR, la suivante en DEBUG.
    let server = MockServer::start().await;
    let s = setup_with(&server, false, None).await;
    mount_seq(
        &server,
        "POST",
        "/api/apps/register",
        SeqResponder::new(
            vec![],
            ResponseTemplate::new(401).set_body_json(
                json!({"detail": "Token M2M requis pour réinscrire cette application"}),
            ),
        ),
    )
    .await;
    let logs = LogCapture::start();
    for _ in 0..2 {
        assert!(matches!(
            s.registry.register().await,
            Err(RegistryError::RegisterFailed { status: 401 })
        ));
    }
    let errors = logs.lines(tracing::Level::ERROR, "Échec enregistrement Hub: 401");
    assert_eq!(
        errors.len(),
        1,
        "le 401 de ré-inscription ne doit se journaliser en ERROR qu'une fois : {errors:?}"
    );
    assert_eq!(
        logs.lines(tracing::Level::DEBUG, "Échec enregistrement Hub: 401")
            .len(),
        1,
        "les 401 suivants passent en DEBUG"
    );
}

#[tokio::test]
async fn test_register_success_resets_401_flag() {
    // Parité `test_register_success_resets_401_flag` : un register 200
    // réarme le drapeau — le 401 suivant se journalise de nouveau en ERROR
    // (nouvel incident, nouveau diagnostic lisible).
    let server = MockServer::start().await;
    let s = setup_with(&server, false, None).await;
    mount_seq(
        &server,
        "POST",
        "/api/apps/register",
        SeqResponder::new(
            vec![
                ResponseTemplate::new(401),
                ResponseTemplate::new(200).set_body_json(json!({
                    "is_new": false,
                    "credentials": {"client_id": "cid-9", "client_secret": "sec-9"},
                })),
            ],
            ResponseTemplate::new(401),
        ),
    )
    .await;
    let logs = LogCapture::start();

    assert!(s.registry.register().await.is_err(), "401");
    assert_eq!(
        s.registry
            .register()
            .await
            .expect("register 200")
            .client_secret,
        "sec-9"
    );
    // Mémoire + fichier purgés : la ré-inscription repasse par le réseau.
    s.registry.clear_credentials();
    assert!(s.registry.register().await.is_err(), "401 après succès");

    assert_eq!(
        logs.lines(tracing::Level::ERROR, "Échec enregistrement Hub: 401")
            .len(),
        2,
        "après un succès, un nouveau 401 doit se journaliser en ERROR"
    );
    assert!(logs
        .lines(tracing::Level::DEBUG, "Échec enregistrement Hub: 401")
        .is_empty());
}

// ---------------------------------------------------------------------------
// Relecture locale du fichier partagé — adoption sans réseau, jamais throttlée
// (parité adopt_shared_credentials_if_changed) : une réparation poussée par le
// Hub (annexe A) est adoptée en un tick, quel que soit le palier du coupe-circuit
// ---------------------------------------------------------------------------

/// Champ d'un corps `application/x-www-form-urlencoded` (mint
/// `client_credentials`) — non décodé (secrets de test alphanumériques).
fn form_value(body: &[u8], field: &str) -> Option<String> {
    let body = std::str::from_utf8(body).ok()?;
    body.split('&')
        .find_map(|pair| pair.strip_prefix(&format!("{field}=")))
        .map(str::to_string)
}

/// Secret porté par une requête de mint (`client_secret=…`).
fn sent_secret(req: &Request) -> Option<String> {
    form_value(&req.body, "client_secret")
}

/// Pousse dans le fichier partagé un secret différent de celui en mémoire
/// (`sec-1`) — ce que fait la réparation Hub (annexe A).
fn push_secret(s: &Setup, secret: &str) {
    fs::write(
        s.dir.join(".hub_credentials"),
        format!("cid-1\n{secret}\n0.0.0"),
    )
    .expect("pousse");
}

#[tokio::test]
async fn test_401_dead_end_adopts_pushed_credentials() {
    let server = MockServer::start().await;
    let s = setup(&server).await;
    mount_seq(
        &server,
        "POST",
        "/api/auth/token",
        SeqResponder::new(
            vec![ResponseTemplate::new(401), ResponseTemplate::new(401)],
            token_ok(&s.clock, "tok-ok", 28),
        ),
    )
    .await;
    mount_seq(
        &server,
        "POST",
        "/api/apps/register",
        SeqResponder::new(vec![], ResponseTemplate::new(401)),
    )
    .await;

    assert!(s.m2m.get_token().await.is_err()); // impasse, cooldown posé
    push_secret(&s, "sec-2");
    assert!(s.m2m.adopt_shared_credentials_if_changed().await);
    let token = s.m2m.get_token().await.expect("mint avec le secret adopté");
    assert_eq!(token, "tok-ok");
    let mints = received_at(&server, "/api/auth/token").await;
    assert_eq!(
        sent_secret(mints.last().expect("mint")).as_deref(),
        Some("sec-2"),
        "le mint porte le secret adopté"
    );
    assert_eq!(
        received_at(&server, "/api/apps/register").await.len(),
        1,
        "aucune re-inscription"
    );
}

#[tokio::test]
async fn test_get_token_adopts_during_cooldown_without_tick() {
    // Parité `test_get_m2m_token_adopts_during_cooldown_without_tick` : c'est
    // la garde du cooldown elle-même qui relit le fichier — l'adoption ne
    // dépend pas du tick de la boucle de reconnexion.
    let server = MockServer::start().await;
    let s = setup(&server).await;
    mount_seq(
        &server,
        "POST",
        "/api/auth/token",
        SeqResponder::new(
            vec![ResponseTemplate::new(401), ResponseTemplate::new(401)],
            token_ok(&s.clock, "tok-ok", 28),
        ),
    )
    .await;
    mount_seq(
        &server,
        "POST",
        "/api/apps/register",
        SeqResponder::new(vec![], ResponseTemplate::new(401)),
    )
    .await;

    assert_eq!(
        remaining_secs(&s, s.m2m.get_token().await.expect_err("impasse")),
        15,
        "cooldown posé"
    );
    push_secret(&s, "sec-2");
    assert_eq!(
        s.m2m
            .get_token()
            .await
            .expect("cooldown levé par l'adoption"),
        "tok-ok"
    );
    let mints = received_at(&server, "/api/auth/token").await;
    assert_eq!(
        sent_secret(mints.last().expect("mint")).as_deref(),
        Some("sec-2")
    );
    assert_eq!(
        received_at(&server, "/api/apps/register").await.len(),
        1,
        "aucune re-inscription"
    );
}

#[tokio::test]
async fn test_adopt_is_noop_when_file_unchanged() {
    // Parité `test_adopt_is_noop_when_file_unchanged`, étendue : un fichier
    // inchangé ne lève ni le cooldown ni les compteurs.
    let server = MockServer::start().await;
    let s = setup(&server).await;
    // App saine — credentials chargées en mémoire, comme après le register
    // de démarrage (cache-hit fichier, aucun réseau) : fichier = mémoire →
    // rien à adopter.
    s.registry
        .register()
        .await
        .expect("register : cache-hit fichier");
    assert!(!s.m2m.adopt_shared_credentials_if_changed().await);

    dead_end_mocks(&server).await;
    assert_eq!(
        remaining_secs(&s, s.m2m.get_token().await.expect_err("impasse 1")),
        15
    );
    s.clock.advance(Duration::from_secs(16));
    let _ = s
        .m2m
        .get_token()
        .await
        .expect_err("impasse 2 (resync ignoré)");
    s.clock.advance(Duration::from_secs(31));
    assert_eq!(
        remaining_secs(&s, s.m2m.get_token().await.expect_err("impasse 3")),
        60
    );

    assert!(!s.m2m.adopt_shared_credentials_if_changed().await);
    assert_eq!(
        remaining_secs(&s, s.m2m.get_token().await.expect_err("cooldown conservé")),
        60,
        "sans adoption, le cooldown reste posé"
    );
    // La prochaine impasse continue au palier 4 (120 s), pas au palier 1.
    s.clock.advance(Duration::from_secs(61));
    assert_eq!(
        remaining_secs(&s, s.m2m.get_token().await.expect_err("impasse 4")),
        120,
        "compteur 401 conservé"
    );
}

#[tokio::test]
async fn test_adopted_secret_still_invalid_restarts_at_step_one() {
    // Parité `test_adopted_secret_still_invalid_restarts_at_step_one` : le
    // secret adopté est encore invalide → le cycle repart au palier 1, sans
    // boucle rapide.
    let server = MockServer::start().await;
    let s = setup(&server).await;
    dead_end_mocks(&server).await;
    assert_eq!(
        remaining_secs(&s, s.m2m.get_token().await.expect_err("impasse")),
        15
    );
    assert!(s.m2m.dead_end_logged());

    push_secret(&s, "sec-faux");
    assert!(s.m2m.adopt_shared_credentials_if_changed().await);
    assert!(
        !s.m2m.dead_end_logged(),
        "l'adoption réarme le journal : nouvel épisode"
    );

    // Le secret adopté est refusé : un seul mint (le resync reste ignoré
    // 30 s après l'échec), aucune ré-inscription, cooldown du palier 1.
    let _ = s
        .m2m
        .get_token()
        .await
        .expect_err("secret adopté encore invalide");
    let mints = received_at(&server, "/api/auth/token").await;
    assert_eq!(
        mints.len(),
        3,
        "un seul mint : pas de nouvelle impasse réseau"
    );
    assert_eq!(
        sent_secret(mints.last().expect("mint")).as_deref(),
        Some("sec-faux"),
        "le mint porte le secret adopté"
    );
    assert_eq!(
        remaining_secs(&s, s.m2m.get_token().await.expect_err("cooldown")),
        15,
        "le cycle repart au palier 1"
    );
    assert_eq!(
        received_at(&server, "/api/apps/register").await.len(),
        1,
        "aucune re-inscription"
    );
}

#[tokio::test]
async fn test_adopt_drops_token_cached_with_previous_secret() {
    // L'adoption remplace les credentials (nouvel objet, sans token) : le
    // token en cache, minté avec l'ancien secret, n'est jamais resservi.
    let server = MockServer::start().await;
    let s = setup(&server).await;
    mount_seq(
        &server,
        "POST",
        "/api/auth/token",
        SeqResponder::new(
            vec![token_ok(&s.clock, "tok-old", 30)],
            token_ok(&s.clock, "tok-new", 30),
        ),
    )
    .await;
    assert_eq!(s.m2m.get_token().await.expect("jeton initial"), "tok-old");
    assert_eq!(s.m2m.get_token().await.expect("jeton en cache"), "tok-old");

    push_secret(&s, "sec-2");
    assert!(s.m2m.adopt_shared_credentials_if_changed().await);
    assert_eq!(
        s.m2m.get_token().await.expect("mint avec le secret adopté"),
        "tok-new"
    );
    let mints = received_at(&server, "/api/auth/token").await;
    assert_eq!(mints.len(), 2, "un nouveau mint, pas le cache");
    assert_eq!(
        sent_secret(mints.last().expect("mint")).as_deref(),
        Some("sec-2")
    );
}

#[tokio::test]
async fn test_adopt_resets_403_strikes() {
    // Parité : l'adoption remet aussi à zéro les strikes 403 — un nouveau 403
    // repart à 60 s, même sans jeton 200 entre-temps.
    let server = MockServer::start().await;
    let s = setup(&server).await;
    mount_seq(
        &server,
        "POST",
        "/api/auth/token",
        SeqResponder::new(
            vec![ResponseTemplate::new(403), ResponseTemplate::new(403)],
            ResponseTemplate::new(403),
        ),
    )
    .await;
    mount_seq(
        &server,
        "POST",
        "/api/apps/register",
        SeqResponder::new(vec![], ResponseTemplate::new(401)),
    )
    .await;

    assert_eq!(
        remaining_secs(&s, s.m2m.get_token().await.expect_err("403 #1")),
        60
    );
    s.clock.advance(Duration::from_secs(61));
    assert_eq!(
        remaining_secs(&s, s.m2m.get_token().await.expect_err("403 #2")),
        120
    );

    push_secret(&s, "sec-2");
    assert!(s.m2m.adopt_shared_credentials_if_changed().await);
    assert_eq!(
        remaining_secs(&s, s.m2m.get_token().await.expect_err("403 après adoption")),
        60,
        "strike 403 remis à zéro par l'adoption"
    );
    assert_eq!(received_at(&server, "/api/apps/register").await.len(), 0);
}

#[tokio::test]
async fn test_adopt_fills_empty_memory_without_network() {
    // « Adopte le fichier quand la mémoire est vide » : une app sans
    // identifiants en mémoire (annexe A, cas sans identifiants au
    // démarrage) n'attend plus sa prochaine tentative de ré-inscription pour
    // relire le fichier.
    let server = MockServer::start().await;
    // `setup` écrit le fichier sans charger la mémoire (pas de register).
    let s = setup(&server).await;
    assert!(s.registry.credentials().is_none(), "mémoire vide");
    mount_seq(
        &server,
        "POST",
        "/api/auth/token",
        SeqResponder::new(vec![], token_ok(&s.clock, "tok-ok", 30)),
    )
    .await;

    assert!(s.m2m.adopt_shared_credentials_if_changed().await);
    assert_eq!(s.m2m.get_token().await.expect("mint direct"), "tok-ok");
    assert_eq!(
        received_at(&server, "/api/apps/register").await.len(),
        0,
        "aucune ré-inscription"
    );
}

/// Répondeur unique du `/api/auth/token` pour le scénario « réparation
/// poussée » : le Hub simulé ne reconnaît que `valid_secret`, tout autre
/// secret est refusé (401 « Identifiants service account invalides »). L'état
/// du Hub et le fichier poussé s'accordent par construction — pas de course
/// entre deux maquettes du même chemin (wiremock 0.6 : à priorité égale, la
/// PREMIÈRE maquette montée l'emporte). `valid_secret` est mutable : le test
/// peut faire tourner le secret côté Hub en cours de scénario.
struct SecretGate {
    valid_secret: Arc<Mutex<String>>,
    token: ResponseTemplate,
}

impl Respond for SecretGate {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let valid_secret = self
            .valid_secret
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if form_value(&request.body, "client_secret").as_deref() == Some(valid_secret.as_str()) {
            self.token.clone()
        } else {
            ResponseTemplate::new(401)
                .set_body_json(json!({"detail": "Identifiants service account invalides"}))
        }
    }
}

#[tokio::test]
async fn test_wait_until_ready_adopts_pushed_credentials() {
    let server = MockServer::start().await;
    let s = setup(&server).await;
    // Hub : seul `sec-2` (le secret que la réparation pousse) est accepté ;
    // la ré-inscription sans jeton est toujours refusée.
    Mock::given(method("POST"))
        .and(path("/api/auth/token"))
        .respond_with(SecretGate {
            valid_secret: Arc::new(Mutex::new("sec-2".to_string())),
            token: token_ok(&s.clock, "tok-ok", 28),
        })
        .mount(&server)
        .await;
    mount_seq(
        &server,
        "POST",
        "/api/apps/register",
        SeqResponder::new(vec![], ResponseTemplate::new(401)),
    )
    .await;
    let (_tx, rx) = tokio::sync::watch::channel(false);
    let m2m = s.m2m.clone();
    let wait = tokio::spawn(async move { m2m.wait_until_ready(rx).await });

    // Première impasse : 2 mints refusés + 1 ré-inscription refusée →
    // coupe-circuit armé (palier 1, 15 s).
    tokio::time::timeout(Duration::from_secs(5), async {
        while received_at(&server, "/api/apps/register").await.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("premiere impasse");

    // Le Hub pousse le secret réparé dans le fichier partagé (annexe A) : la
    // boucle le relit à son tick suivant, en plein coupe-circuit.
    push_secret(&s, "sec-2");
    let (token, recovered) = tokio::time::timeout(Duration::from_secs(5), wait)
        .await
        .expect("adoption en 15 s")
        .expect("tâche de re-sonde")
        .expect("Ok");
    assert_eq!(token, "tok-ok");
    assert!(recovered, "un refus a précédé le jeton 200");

    let mints = received_at(&server, "/api/auth/token").await;
    assert_eq!(
        mints
            .iter()
            .filter(|r| sent_secret(r).as_deref() == Some("sec-1"))
            .count(),
        2,
        "après la poussée, plus aucun mint avec l'ancien secret"
    );
    assert_eq!(
        sent_secret(mints.last().expect("mint")).as_deref(),
        Some("sec-2")
    );
    assert_eq!(
        received_at(&server, "/api/apps/register").await.len(),
        1,
        "aucune re-inscription"
    );
    assert_eq!(
        s.clock.recorded_sleeps(),
        vec![Duration::from_secs(15)],
        "adoption au tick suivant : un seul tick d'attente, aucun backoff de retry"
    );
}

// ---------------------------------------------------------------------------
// Veille locale du fichier partagé après le premier jeton 200 : toutes les
// M2M_REPROBE_INTERVAL_S, le fichier est relu — une réparation poussée par le
// Hub est adoptée en 15 s, quel que soit le palier du coupe-circuit
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_watch_adopts_pushed_credentials_within_one_tick() {
    // Aucune maquette : tout appel réseau serait une 404 tracée.
    let server = MockServer::start().await;
    let mock = Arc::new(MockClock::new(fixed_epoch()));
    let manual = Arc::new(ManualClock::new(mock.clone()));
    let s = setup_with_clock(&server, true, manual.clone(), mock).await;
    // Credentials chargées en mémoire, comme après le register de démarrage.
    s.registry
        .register()
        .await
        .expect("register : cache-hit fichier");
    let secret_in_memory = || {
        s.registry
            .credentials()
            .map(|credentials| credentials.client_secret)
    };
    assert_eq!(secret_in_memory().as_deref(), Some("sec-1"));

    let (tx, rx) = tokio::sync::watch::channel(false);
    let m2m = s.m2m.clone();
    let watch = tokio::spawn(async move { m2m.watch_shared_credentials(rx).await });
    // La veille s'est mise en attente jusqu'à son prochain tick.
    manual.wait_sleeps(1).await;
    let tick = Duration::from_secs(M2M_REPROBE_INTERVAL_S);
    assert_eq!(manual.requested_sleeps(), vec![tick], "cadence du tick");

    // Le Hub pousse un secret réparé (annexe A) : rien avant le tick suivant.
    push_secret(&s, "sec-2");
    assert_eq!(
        secret_in_memory().as_deref(),
        Some("sec-1"),
        "pas d'adoption avant le tick"
    );

    // Un tick plus tard : adopté.
    manual.advance(tick);
    manual.wait_sleeps(2).await;
    assert_eq!(
        secret_in_memory().as_deref(),
        Some("sec-2"),
        "adopté en un tick"
    );
    assert_eq!(
        manual.requested_sleeps(),
        vec![tick, tick],
        "un seul tick entre la poussée et l'adoption"
    );
    assert!(
        server
            .received_requests()
            .await
            .expect("requêtes enregistrées")
            .is_empty(),
        "canal sain : la veille ne fait aucun appel réseau"
    );

    // Le shutdown met fin à la veille.
    tx.send(true).expect("shutdown");
    tokio::time::timeout(Duration::from_secs(5), watch)
        .await
        .expect("la veille s'arrête au shutdown")
        .expect("tâche de veille");
    manual.advance(tick);
    tokio::task::yield_now().await;
    assert_eq!(
        manual.requested_sleeps().len(),
        2,
        "plus aucun tick après le shutdown"
    );
}

#[test]
fn test_watch_never_monopolizes_its_runtime() {
    // Horloge de test au sleep instantané (MockClock) : la veille, qui n'a
    // aucun appel réseau pour la suspendre, doit néanmoins rendre la main au
    // runtime à chaque tour — sinon elle monopolise son thread (runtime
    // mono-thread : gel de l'application de test, shutdown compris).
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = test_config("http://127.0.0.1:9");
    let clock = Arc::new(MockClock::new(fixed_epoch()));
    let registry = Arc::new(
        Registry::new(Arc::new(cfg.clone()))
            .with_storage_dir(dir.path().to_path_buf())
            .with_clock(clock.clone()),
    );
    let m2m = M2M::new(Arc::new(cfg), registry).with_clock(clock);
    let (tx, rx) = tokio::sync::watch::channel(false);
    let sentinel_ran = Arc::new(AtomicBool::new(false));
    let watch_returned = Arc::new(AtomicBool::new(false));

    // Thread dédié + runtime mono-thread : la sentinelle ne peut s'exécuter
    // que si la veille rend la main.
    let sentinel = sentinel_ran.clone();
    let returned = watch_returned.clone();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime dédié");
        runtime.block_on(async move {
            tokio::spawn(async move {
                sentinel.store(true, Ordering::SeqCst);
            });
            m2m.watch_shared_credentials(rx).await;
        });
        returned.store(true, Ordering::SeqCst);
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !sentinel_ran.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        sentinel_ran.load(Ordering::SeqCst),
        "la veille doit rendre la main au runtime à chaque tour"
    );

    tx.send(true).expect("shutdown");
    while !watch_returned.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        watch_returned.load(Ordering::SeqCst),
        "le shutdown met fin à la veille"
    );
}

/// Compte les requêtes reçues par le Hub maquetté sur `route`.
async fn hits(server: &MockServer, route: &str) -> usize {
    received_at(server, route).await.len()
}

#[tokio::test]
async fn test_watch_retries_mint_at_cooldown_expiry_without_app_call() {
    // Jeton : 200 au démarrage, puis toujours refusé ; ré-inscription :
    // toujours refusée.
    let server = MockServer::start().await;
    let mock = Arc::new(MockClock::new(fixed_epoch()));
    let manual = Arc::new(ManualClock::new(mock.clone()));
    let s = setup_with_clock(&server, true, manual.clone(), mock).await;
    mount_seq(
        &server,
        "POST",
        "/api/auth/token",
        SeqResponder::new(
            vec![token_ok(&s.clock, "tok-ok", 30)],
            ResponseTemplate::new(401),
        ),
    )
    .await;
    mount_seq(
        &server,
        "POST",
        "/api/apps/register",
        SeqResponder::new(vec![], ResponseTemplate::new(401)),
    )
    .await;
    s.registry
        .register()
        .await
        .expect("register : cache-hit fichier");
    let token = "/api/auth/token";
    let register = "/api/apps/register";
    let tick = Duration::from_secs(M2M_REPROBE_INTERVAL_S);

    // App saine au démarrage.
    assert_eq!(s.m2m.get_token().await.expect("premier jeton"), "tok-ok");
    assert!(!s.m2m.is_m2m_unavailable());
    let (tx, rx) = tokio::sync::watch::channel(false);
    let m2m = s.m2m.clone();
    let watch = tokio::spawn(async move { m2m.watch_shared_credentials(rx).await });
    manual.wait_sleeps(1).await;

    // Impasse tardive (le secret a tourné côté Hub) : premier refus sur un
    // appel applicatif, une fois le cache du jeton expiré.
    manual.advance(Duration::from_secs(30 * 60));
    assert!(
        matches!(
            s.m2m.get_token().await.expect_err("impasse"),
            M2mError::CooldownUntil { .. }
        ),
        "coupe-circuit armé"
    );
    assert!(s.m2m.is_m2m_unavailable());
    assert_eq!(
        hits(&server, token).await,
        3,
        "démarrage + mint + mint de resync"
    );
    assert_eq!(hits(&server, register).await, 1);
    // Tick de la veille à l'instant du refus : cooldown actif, rien.
    manual.wait_sleeps(2).await;
    assert_eq!(hits(&server, token).await, 3);

    // Plus aucun appel applicatif : la veille seule retente, à l'échéance de
    // chaque palier du coupe-circuit.
    // Palier 1 (15 s) écoulé : mint refusé, resync ignoré (30 s) → palier 2.
    manual.advance(tick);
    manual.wait_sleeps(3).await;
    assert_eq!(hits(&server, token).await, 4, "la veille retente le mint");
    assert_eq!(hits(&server, register).await, 1);
    // Palier 2 (30 s) écoulé : impasse complète (2 mints, 1 ré-inscription).
    manual.advance(Duration::from_secs(30));
    manual.wait_sleeps(4).await;
    assert_eq!(hits(&server, token).await, 6);
    assert_eq!(hits(&server, register).await, 2);
    // Palier 3 (60 s) écoulé : 3ᵉ ré-inscription reçue par le Hub.
    manual.advance(Duration::from_secs(60));
    manual.wait_sleeps(5).await;
    assert_eq!(
        hits(&server, register).await,
        3,
        "3 ré-inscriptions, dont 2 par la veille seule"
    );
    assert_eq!(hits(&server, token).await, 8);

    // Aucune boucle rapide : pendant le palier 4 (120 s), chaque tick de la
    // veille reste local.
    for sleeps in 6..=12 {
        manual.advance(tick);
        manual.wait_sleeps(sleeps).await;
        assert_eq!(hits(&server, token).await, 8, "tick {sleeps} : cooldown");
        assert_eq!(hits(&server, register).await, 3, "tick {sleeps} : cooldown");
    }
    manual.advance(tick);
    manual.wait_sleeps(13).await;
    assert_eq!(
        hits(&server, token).await,
        10,
        "échéance du palier 4 : la veille retente"
    );
    assert_eq!(hits(&server, register).await, 4);
    assert!(s.m2m.is_m2m_unavailable(), "toujours en impasse");
    assert!(
        manual.requested_sleeps().iter().all(|sleep| *sleep == tick),
        "un seul essai par tick : {:?}",
        manual.requested_sleeps()
    );

    tx.send(true).expect("shutdown");
    tokio::time::timeout(Duration::from_secs(5), watch)
        .await
        .expect("la veille s'arrête au shutdown")
        .expect("tâche de veille");
}

#[tokio::test]
async fn test_watch_mints_after_push_so_hub_sees_recovery() {
    // Hub : un seul secret reconnu (mutable : rotation en cours de scénario) ;
    // ré-inscription toujours refusée.
    let server = MockServer::start().await;
    let mock = Arc::new(MockClock::new(fixed_epoch()));
    let manual = Arc::new(ManualClock::new(mock.clone()));
    let s = setup_with_clock(&server, true, manual.clone(), mock).await;
    let valid_secret = Arc::new(Mutex::new("sec-1".to_string()));
    Mock::given(method("POST"))
        .and(path("/api/auth/token"))
        .respond_with(SecretGate {
            valid_secret: valid_secret.clone(),
            token: token_ok(&s.clock, "tok-ok", 30),
        })
        .mount(&server)
        .await;
    mount_seq(
        &server,
        "POST",
        "/api/apps/register",
        SeqResponder::new(vec![], ResponseTemplate::new(401)),
    )
    .await;
    s.registry
        .register()
        .await
        .expect("register : cache-hit fichier");
    let token = "/api/auth/token";
    let register = "/api/apps/register";
    let tick = Duration::from_secs(M2M_REPROBE_INTERVAL_S);

    // App saine au démarrage.
    assert_eq!(s.m2m.get_token().await.expect("premier jeton"), "tok-ok");
    let (tx, rx) = tokio::sync::watch::channel(false);
    let m2m = s.m2m.clone();
    let watch = tokio::spawn(async move { m2m.watch_shared_credentials(rx).await });
    manual.wait_sleeps(1).await;

    // Le secret tourne côté Hub : l'app est refusée (premier refus sur un
    // appel applicatif, une fois le cache expiré).
    *valid_secret
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = "sec-2".to_string();
    manual.advance(Duration::from_secs(30 * 60));
    assert!(
        matches!(
            s.m2m.get_token().await.expect_err("impasse"),
            M2mError::CooldownUntil { .. }
        ),
        "coupe-circuit armé"
    );
    manual.wait_sleeps(2).await;

    // Le Hub pousse le secret réparé (annexe A) : au tick suivant la veille
    // adopte ET mint — le Hub voit le rétablissement (`last_used_at`).
    push_secret(&s, "sec-2");
    manual.advance(tick);
    manual.wait_sleeps(3).await;
    let mints = received_at(&server, token).await;
    assert_eq!(
        mints.len(),
        4,
        "démarrage + refus + resync + mint de la veille"
    );
    assert_eq!(
        sent_secret(mints.last().expect("mint")).as_deref(),
        Some("sec-2"),
        "le mint porte le secret poussé"
    );
    assert!(!s.m2m.is_m2m_unavailable(), "canal M2M rétabli");
    assert_eq!(hits(&server, register).await, 1, "aucune ré-inscription");

    // Canal rétabli : la veille ne fait plus aucun appel réseau.
    manual.advance(tick);
    manual.wait_sleeps(4).await;
    assert_eq!(
        hits(&server, token).await,
        4,
        "saine : aucun mint depuis la veille"
    );

    tx.send(true).expect("shutdown");
    tokio::time::timeout(Duration::from_secs(5), watch)
        .await
        .expect("la veille s'arrête au shutdown")
        .expect("tâche de veille");
}

// ---------------------------------------------------------------------------
// Course entre une adoption et une récupération en vol : les identifiants
// stockés changent (fichier partagé adopté par la veille ou par un get_token
// concurrent) pendant le resync déclenché par un 401. Le refus qui arrive
// ensuite porte sur les identifiants d'avant : il n'arme pas le coupe-circuit.
// ---------------------------------------------------------------------------

/// Délai de la réponse de ré-inscription laissée « en vol » par le Hub
/// maquetté : le temps d'agir pendant le resync qu'elle conclut.
const RESYNC_IN_FLIGHT: Duration = Duration::from_millis(800);

/// Attend que le Hub maquetté ait reçu `n` requêtes sur `route` — la réponse
/// de la dernière peut être encore en vol (`set_delay`).
async fn wait_for_hits(server: &MockServer, route: &str, n: usize) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while hits(server, route).await < n {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("requêtes reçues par le Hub");
}

/// L'erreur rendue par `get_token` est le constat explicite de la course.
fn assert_replaced_during_resync(err: M2mError) {
    assert!(
        matches!(
            &err,
            M2mError::ResyncFailed(message)
                if message.contains("identifiants remplacés pendant le resync")
        ),
        "attendu ResyncFailed (identifiants remplacés pendant le resync), obtenu {err:?}"
    );
}

#[tokio::test]
async fn test_401_failure_after_adoption_during_resync_does_not_arm_cooldown() {
    // Le Hub pousse un secret réparé (annexe A) pendant que la ré-inscription
    // déclenchée par un 401 est en vol ; la veille l'adopte ; la
    // ré-inscription finit refusée. Ce refus porte sur les identifiants
    // d'avant : ni coupe-circuit, ni canal indisponible, ni épisode
    // journalisé — le secret adopté n'a jamais été essayé.
    let server = MockServer::start().await;
    let s = setup(&server).await;
    // Hub : seul `sec-2` (le secret poussé) mintera.
    Mock::given(method("POST"))
        .and(path("/api/auth/token"))
        .respond_with(SecretGate {
            valid_secret: Arc::new(Mutex::new("sec-2".to_string())),
            token: token_ok(&s.clock, "tok-ok", 28),
        })
        .mount(&server)
        .await;
    mount_seq(
        &server,
        "POST",
        "/api/apps/register",
        SeqResponder::new(vec![], register_refused_in_flight()),
    )
    .await;
    let logs = LogCapture::start();
    let returned = AtomicBool::new(false);
    // L'appel et l'adoption vivent dans la même tâche de test (le journal
    // capturé est celui du thread courant).
    let call = async {
        let result = s.m2m.get_token().await;
        returned.store(true, Ordering::SeqCst);
        result
    };
    // La ré-inscription est en vol quand le secret réparé est adopté — ce que
    // fait la veille à son tick, ou un get_token concurrent dans la garde du
    // cooldown.
    let adopt = async {
        wait_for_hits(&server, "/api/apps/register", 1).await;
        push_secret(&s, "sec-2");
        assert!(
            s.m2m.adopt_shared_credentials_if_changed().await,
            "adoption pendant le resync en vol"
        );
        assert!(
            !returned.load(Ordering::SeqCst),
            "l'adoption a bien eu lieu pendant le resync, pas après"
        );
    };
    let (result, ()) = tokio::join!(call, adopt);

    assert_replaced_during_resync(result.expect_err("ré-inscription refusée"));
    assert!(
        !s.m2m.is_m2m_unavailable(),
        "le secret adopté n'a pas été essayé : le canal n'est pas déclaré indisponible"
    );
    // Aucun épisode journalisé : le drapeau est posé par le premier ERROR de
    // l'épisode (`dead_end_logged`), et aucune ligne ERROR n'est capturée —
    // la garde ne laisse qu'une trace DEBUG, qui prouve que le journal de
    // l'appel est bien capturé.
    assert!(!s.m2m.dead_end_logged(), "aucun épisode journalisé");
    assert_eq!(
        logs.lines(
            tracing::Level::DEBUG,
            "Identifiants M2M remplacés pendant la récupération"
        )
        .len(),
        1,
        "la garde laisse une trace DEBUG"
    );
    assert!(
        logs.lines(tracing::Level::ERROR, "").is_empty(),
        "aucun ERROR pour un refus portant sur des identifiants périmés : {:?}",
        logs.lines(tracing::Level::ERROR, "")
    );

    // Le cooldown n'est pas armé : l'appel suivant minte avec le secret adopté.
    assert_eq!(
        s.m2m
            .get_token()
            .await
            .expect("cooldown non armé : mint avec le secret adopté"),
        "tok-ok"
    );
    let mints = received_at(&server, "/api/auth/token").await;
    assert_eq!(
        sent_secret(mints.last().expect("mint")).as_deref(),
        Some("sec-2"),
        "le mint porte le secret adopté"
    );
    assert_eq!(
        hits(&server, "/api/apps/register").await,
        1,
        "aucune nouvelle ré-inscription"
    );
}

#[tokio::test]
async fn test_401_failure_after_adoption_during_resync_keeps_401_strikes() {
    // Même course, mais le secret adopté est refusé à son tour : l'impasse
    // qui suit repart au palier 1 (15 s) — la course n'a consommé aucun
    // strike 401.
    let server = MockServer::start().await;
    let s = setup(&server).await;
    mount_seq(
        &server,
        "POST",
        "/api/auth/token",
        SeqResponder::new(vec![], ResponseTemplate::new(401)),
    )
    .await;
    mount_seq(
        &server,
        "POST",
        "/api/apps/register",
        SeqResponder::new(vec![], register_refused_in_flight()),
    )
    .await;
    let call = s.m2m.get_token();
    let adopt = async {
        wait_for_hits(&server, "/api/apps/register", 1).await;
        push_secret(&s, "sec-2");
        assert!(s.m2m.adopt_shared_credentials_if_changed().await);
    };
    // Variante constatée par les deux autres tests : ici, seuls les strikes
    // importent.
    let (result, ()) = tokio::join!(call, adopt);
    let _ = result.expect_err("ré-inscription refusée");

    // Le secret adopté est refusé à son tour (resync ignoré : throttle de
    // 30 s) : premier strike, palier 1.
    s.clock.advance(Duration::from_secs(16));
    let _ = s
        .m2m
        .get_token()
        .await
        .expect_err("impasse sur le secret adopté");
    assert_eq!(
        remaining_secs(
            &s,
            s.m2m.get_token().await.expect_err("cooldown du palier 1")
        ),
        15,
        "la course n'a pas consommé de strike 401"
    );
}

#[tokio::test]
async fn test_401_on_stale_secret_during_adoption_does_not_arm_cooldown() {
    // Variante « mint en vol » : le jeton refusé a été demandé avec
    // l'ancien secret, le nouveau est adopté pendant la requête. Le resync
    // qui suit est ignoré (throttle de 30 s) : même constat — rien à armer,
    // le prochain appel repart du secret adopté.
    let server = MockServer::start().await;
    let s = setup(&server).await;
    // Jetons : impasse (mint, mint SA, ré-inscription refusée), puis le mint en
    // vol avec l'ancien secret, puis 200 pour le secret adopté.
    mount_seq(
        &server,
        "POST",
        "/api/auth/token",
        SeqResponder::new(
            vec![
                ResponseTemplate::new(401),
                ResponseTemplate::new(401),
                ResponseTemplate::new(401).set_delay(RESYNC_IN_FLIGHT),
            ],
            token_ok(&s.clock, "tok-ok", 28),
        ),
    )
    .await;
    mount_seq(
        &server,
        "POST",
        "/api/apps/register",
        SeqResponder::new(
            vec![],
            ResponseTemplate::new(401).set_body_json(
                json!({"detail": "Token M2M requis pour réinscrire cette application"}),
            ),
        ),
    )
    .await;

    // Impasse : coupe-circuit armé (15 s), throttle de resync posé (30 s).
    assert_eq!(
        remaining_secs(&s, s.m2m.get_token().await.expect_err("impasse")),
        15
    );
    assert!(s.m2m.dead_end_logged());

    // 16 s plus tard : le coupe-circuit est levé, pas le throttle. Le mint
    // part avec l'ancien secret ; le Hub pousse le secret réparé pendant la
    // requête, la veille l'adopte.
    s.clock.advance(Duration::from_secs(16));
    let logs = LogCapture::start();
    let call = s.m2m.get_token();
    let adopt = async {
        wait_for_hits(&server, "/api/auth/token", 3).await;
        push_secret(&s, "sec-2");
        assert!(s.m2m.adopt_shared_credentials_if_changed().await);
    };
    let (result, ()) = tokio::join!(call, adopt);
    assert_replaced_during_resync(result.expect_err("jeton refusé sur l'ancien secret"));

    // Aucun épisode : l'adoption a réarmé le journal, la course ne le repose
    // pas. Le drapeau d'indisponibilité, lui, reste celui de l'impasse
    // précédente : c'est le prochain mint qui en décide.
    assert!(
        !s.m2m.dead_end_logged(),
        "pas de nouvel épisode pour un refus sur l'ancien secret"
    );
    assert_eq!(
        logs.lines(
            tracing::Level::DEBUG,
            "Identifiants M2M remplacés pendant la récupération"
        )
        .len(),
        1,
        "la garde laisse une trace DEBUG"
    );
    assert!(
        logs.lines(tracing::Level::ERROR, "").is_empty(),
        "aucun ERROR : {:?}",
        logs.lines(tracing::Level::ERROR, "")
    );
    assert_eq!(
        s.m2m
            .get_token()
            .await
            .expect("cooldown non armé : mint avec le secret adopté"),
        "tok-ok"
    );
    assert!(!s.m2m.is_m2m_unavailable(), "levé au mint 200");
    let mints = received_at(&server, "/api/auth/token").await;
    assert_eq!(
        mints.len(),
        4,
        "impasse (2) + mint en vol + mint du secret adopté"
    );
    assert_eq!(
        sent_secret(mints.last().expect("mint")).as_deref(),
        Some("sec-2")
    );
    assert_eq!(
        hits(&server, "/api/apps/register").await,
        1,
        "resync ignoré : aucune nouvelle ré-inscription"
    );
}

#[tokio::test]
async fn test_404_path_concludes_dead_end() {
    // Parité `test_404_path_fires_dead_end_hooks` : voie 404 (application
    // disparue du Hub) — la récupération purge les identifiants, puis la
    // ré-inscription fraîche est refusée (401). Une mémoire VIDÉE n'est pas
    // une adoption : l'impasse est conclue comme les autres — coupe-circuit
    // armé, ERROR informatif, canal indisponible.
    let server = MockServer::start().await;
    let s = setup(&server).await;
    mount_seq(
        &server,
        "POST",
        "/api/auth/token",
        SeqResponder::new(vec![], ResponseTemplate::new(401)),
    )
    .await;
    // Ré-inscription : 404 (purge), puis 401 à la ré-inscription fraîche.
    mount_seq(
        &server,
        "POST",
        "/api/apps/register",
        SeqResponder::new(
            vec![ResponseTemplate::new(404), ResponseTemplate::new(401)],
            ResponseTemplate::new(401),
        ),
    )
    .await;
    let logs = LogCapture::start();

    let err = s
        .m2m
        .get_token()
        .await
        .expect_err("ré-inscription refusée après la purge");
    assert!(
        matches!(err, M2mError::CooldownUntil { .. }),
        "impasse conclue : cooldown armé rendu par l'appel, obtenu {err:?}"
    );
    assert_eq!(remaining_secs(&s, err), 15, "premier strike, palier 1");
    assert!(
        s.registry.credentials().is_none(),
        "mémoire purgée par la voie 404"
    );
    assert!(
        s.m2m.is_m2m_unavailable(),
        "le canal est déclaré indisponible"
    );
    assert_eq!(
        logs.messages(tracing::Level::ERROR, "Resync échoué"),
        vec![dead_end_message(CAUSE_REFUSED, 15)],
        "un ERROR informatif, comme toute impasse"
    );

    // Sans identifiants, l'appel suivant repart par une inscription.
    assert!(matches!(
        s.m2m.get_token().await,
        Err(M2mError::NotRegistered(_))
    ));
    assert_eq!(
        hits(&server, "/api/apps/register").await,
        3,
        "404, ré-inscription refusée, puis une inscription par l'appel suivant"
    );
}

#[tokio::test]
async fn test_caller_resync_race_does_not_log_episode() {
    // Parité `test_call_hub_endpoint_resync_race_does_not_log_episode` et
    // `test_call_discovered_service_resync_race_does_not_log_episode` : sur
    // un 401 d'appel, un resync qui perd la course contre une adoption ne
    // conclut pas l'épisode — les trois appelants (JSON, multipart, service
    // découvert) ne journalisent rien.
    let server = MockServer::start().await;
    let s = setup(&server).await;
    mount_seq(
        &server,
        "POST",
        "/api/auth/token",
        SeqResponder::new(vec![], token_ok(&s.clock, "tok-ok", 30)),
    )
    .await;
    mount_seq(
        &server,
        "GET",
        "/api/apps/discover",
        SeqResponder::new(
            vec![],
            ResponseTemplate::new(200).set_body_json(json!({
                "shared_services": [{"slug": "svc-a", "api_url": server.uri()}],
            })),
        ),
    )
    .await;
    // Tout appel applicatif est refusé en 401 ; la ré-inscription, en vol,
    // est refusée.
    for (verb, route) in [
        ("GET", "/api/thing"),
        ("POST", "/api/blob"),
        ("GET", "/api/ping"),
    ] {
        mount_seq(
            &server,
            verb,
            route,
            SeqResponder::new(vec![], ResponseTemplate::new(401)),
        )
        .await;
    }
    mount_seq(
        &server,
        "POST",
        "/api/apps/register",
        SeqResponder::new(vec![], register_refused_in_flight()),
    )
    .await;
    let upload = MultipartUpload {
        file_field: "file".to_string(),
        file_name: "backup_x.zip".to_string(),
        file_content_type: "application/zip".to_string(),
        file_bytes: Vec::new(),
        fields: Vec::new(),
    };
    let timeout = Duration::from_secs(30);
    // L'app détient un jeton en cache quand l'épisode commence.
    assert_eq!(s.m2m.get_token().await.expect("jeton en cache"), "tok-ok");
    let logs = LogCapture::start();

    // Un appelant perd la course : le Hub pousse un secret réparé pendant
    // la ré-inscription que son 401 a déclenchée. Le throttle de resync
    // (30 s) est écoulé avant chaque appel.
    async fn losing_race<F: Future>(
        s: &Setup,
        server: &MockServer,
        attempt: usize,
        call: F,
    ) -> F::Output {
        s.clock.advance(Duration::from_secs(31));
        let adopt = async {
            wait_for_hits(server, "/api/apps/register", attempt).await;
            push_secret(&s, &format!("sec-{}", attempt + 1));
            assert!(s.m2m.adopt_shared_credentials_if_changed().await);
        };
        tokio::join!(call, adopt).0
    }
    assert!(losing_race(
        &s,
        &server,
        1,
        s.m2m
            .call_hub_endpoint("/api/thing", "GET", timeout, Some("user-tok"), None),
    )
    .await
    .is_none());
    assert!(losing_race(
        &s,
        &server,
        2,
        s.m2m
            .call_hub_endpoint_multipart("/api/blob", "POST", timeout, Some("user-tok"), &upload),
    )
    .await
    .is_none());
    assert!(losing_race(
        &s,
        &server,
        3,
        s.m2m.call_discovered_service(
            "svc-a",
            "/api/ping",
            "GET",
            timeout,
            ResponseFormat::Json,
            None,
        ),
    )
    .await
    .is_err());
    assert_eq!(hits(&server, "/api/apps/register").await, 3);

    assert!(
        !s.m2m.dead_end_logged(),
        "aucun épisode journalisé pour une course perdue"
    );
    assert!(
        logs.lines(tracing::Level::ERROR, "Resync échoué")
            .is_empty(),
        "aucun épisode en ERROR pour une course perdue : {:?}",
        logs.lines(tracing::Level::ERROR, "Resync échoué")
    );
    assert!(
        logs.lines(tracing::Level::DEBUG, "Resync échoué — jeton")
            .is_empty(),
        "aucun épisode en DEBUG non plus : {:?}",
        logs.lines(tracing::Level::DEBUG, "Resync échoué — jeton")
    );
    // L'abandon de l'appel, lui, reste tracé.
    assert_eq!(
        logs.messages(tracing::Level::DEBUG, "Resync échoué, abandon de l'appel"),
        vec![
            "❌ Resync échoué, abandon de l'appel Hub",
            "❌ Resync échoué, abandon de l'appel Hub (multipart)",
            "❌ Resync échoué, abandon de l'appel",
        ],
        "chaque appel abandonné laisse sa trace DEBUG"
    );
    assert_eq!(
        logs.lines(
            tracing::Level::DEBUG,
            "Identifiants M2M remplacés pendant la récupération"
        )
        .len(),
        3,
        "chaque course perdue laisse sa trace DEBUG"
    );
}

// ---------------------------------------------------------------------------
// Conclusion d'un 401, pour un appel applicatif comme pour un mint : le
// coupe-circuit s'arme, un seul ERROR informatif par épisode (cause réelle du
// resync + délai armé), `CooldownUntil` dès qu'un cooldown est armé.
// ---------------------------------------------------------------------------

/// Libellés de cause du journal d'épisode — parité stricte des libellés du
/// socle Python (`_RESYNC_CAUSES`).
const CAUSE_REFUSED: &str = "ré-inscription refusée par le Hub : identifiants M2M orphelins";
const CAUSE_IGNORED: &str = "ré-inscription ignorée (dernière tentative il y a moins de 30 s)";
const CAUSE_IMPOSSIBLE: &str = "ré-inscription impossible (Hub injoignable ou erreur réseau)";
const CAUSE_FAILED: &str = "ré-inscription en échec (statut inattendu du Hub)";

/// Trace de non-conclusion d'un resync ignoré après un 401 d'appel —
/// parité stricte du socle Python.
const NOTHING_TO_CONCLUDE: &str =
    "⏸️ Resync ignoré après un 401 d'appel — rien à conclure, le prochain mint décide";

/// Message d'épisode : « jeton M2M refusé (401), <cause> ; nouvelle
/// tentative dans Ns ».
fn dead_end_message(cause: &str, delay_s: u64) -> String {
    format!(
        "❌ Resync échoué — jeton M2M refusé (401), {cause} ; \
         nouvelle tentative dans {delay_s}s"
    )
}

/// Ré-inscription refusée par un Hub strict (401 « Token M2M requis pour
/// réinscrire cette application »).
fn register_refused() -> ResponseTemplate {
    ResponseTemplate::new(401)
        .set_body_json(json!({"detail": "Token M2M requis pour réinscrire cette application"}))
}

/// Réponse de ré-inscription laissée « en vol » par le Hub maquetté : le temps
/// d'agir pendant le resync qu'elle conclut.
fn register_refused_in_flight() -> ResponseTemplate {
    register_refused().set_delay(RESYNC_IN_FLIGHT)
}

/// Maquettes d'un épisode commencé par un appel applicatif : le jeton minte
/// (l'app détient un jeton en cache), tout appel applicatif répond 401 ;
/// `register` conclut le resync (`responder`).
async fn mount_app_call_episode(
    server: &MockServer,
    clock: &MockClock,
    responder: impl Respond + 'static,
) {
    mount_seq(
        server,
        "POST",
        "/api/auth/token",
        SeqResponder::new(vec![], token_ok(clock, "tok-ok", 30)),
    )
    .await;
    for (verb, route) in [
        ("GET", "/api/thing"),
        ("POST", "/api/blob"),
        ("GET", "/api/ping"),
    ] {
        mount_seq(
            server,
            verb,
            route,
            SeqResponder::new(vec![], ResponseTemplate::new(401)),
        )
        .await;
    }
    mount_seq(
        server,
        "GET",
        "/api/apps/discover",
        SeqResponder::new(
            vec![],
            ResponseTemplate::new(200).set_body_json(json!({
                "shared_services": [{"slug": "svc-a", "api_url": server.uri()}],
            })),
        ),
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/api/apps/register"))
        .respond_with(responder)
        .mount(server)
        .await;
}

fn empty_upload() -> MultipartUpload {
    MultipartUpload {
        file_field: "file".to_string(),
        file_name: "backup_x.zip".to_string(),
        file_content_type: "application/zip".to_string(),
        file_bytes: Vec::new(),
        fields: Vec::new(),
    }
}

#[tokio::test]
async fn test_caller_dead_end_arms_and_logs_informative_error() {
    // Épisode commencé par un appel applicatif : un 401 d'appel suivi d'une
    // ré-inscription refusée conclut comme un jeton refusé — coupe-circuit
    // armé, un seul ERROR, informatif (cause + délai armé). L'abandon de
    // l'appel n'est plus qu'une trace DEBUG.
    let server = MockServer::start().await;
    let s = setup(&server).await;
    mount_app_call_episode(
        &server,
        &s.clock,
        SeqResponder::new(vec![], register_refused()),
    )
    .await;
    assert_eq!(s.m2m.get_token().await.expect("jeton en cache"), "tok-ok");
    let logs = LogCapture::start();
    let call = "/api/thing";
    let timeout = Duration::from_secs(30);
    assert!(s
        .m2m
        .call_hub_endpoint(call, "GET", timeout, Some("user-tok"), None)
        .await
        .is_none());

    assert_eq!(
        logs.messages(tracing::Level::ERROR, "Resync échoué"),
        vec![dead_end_message(CAUSE_REFUSED, 15)],
        "un seul ERROR, informatif"
    );
    assert_eq!(
        logs.messages(tracing::Level::DEBUG, "abandon de l'appel"),
        vec!["❌ Resync échoué, abandon de l'appel Hub"],
        "l'abandon de l'appel passe en DEBUG"
    );
    // Coupe-circuit armé : plus d'appel réseau, l'échéance est rendue.
    assert_eq!(
        remaining_secs(&s, s.m2m.get_token().await.expect_err("cooldown armé")),
        15
    );
    assert_eq!(hits(&server, "/api/thing").await, 1);
    assert!(s.m2m.is_m2m_unavailable());

    // La répétition ne rajoute ni ERROR ni strike : sous cooldown, le resync
    // de l'appel est ignoré — rien à conclure.
    assert!(s
        .m2m
        .call_hub_endpoint(call, "GET", timeout, Some("user-tok"), None)
        .await
        .is_none());
    assert_eq!(
        logs.messages(tracing::Level::ERROR, "Resync échoué").len(),
        1,
        "toujours un seul ERROR"
    );
    assert!(
        logs.messages(tracing::Level::DEBUG, "Resync échoué — jeton")
            .is_empty(),
        "l'épisode n'est pas répété"
    );
    assert_eq!(
        logs.messages(tracing::Level::DEBUG, "Resync ignoré après un 401 d'appel"),
        vec![NOTHING_TO_CONCLUDE.to_string()],
        "une trace de non-conclusion"
    );
    assert_eq!(
        remaining_secs(&s, s.m2m.get_token().await.expect_err("cooldown")),
        15,
        "pas de second strike : le délai annoncé est resté juste"
    );
}

#[tokio::test]
async fn test_caller_401_with_throttled_resync_does_not_arm() {
    // Parité `test_caller_401_with_ignored_resync_does_not_arm_m2m_breaker` :
    // un 401 d'appel ne prouve rien sur les identifiants M2M (jeton
    // utilisateur en piggyback, jeton refusé par un pair). Quand le resync
    // est IGNORÉ (moins de 30 s depuis la dernière tentative), il n'y a rien
    // à conclure — ni strike, ni ERROR, ni canal indisponible : armer
    // couperait le canal M2M à tort. Seul un resync tenté et en échec conclut
    // sur un appel ; le mint reste l'autorité.
    for (source, piggyback) in [
        ("jeton M2M en cache", false),
        ("jeton utilisateur (piggyback)", true),
    ] {
        let server = MockServer::start().await;
        let s = setup(&server).await;
        // Jetons : mise en cache, récupération, puis deux mints normaux du
        // canal que le refus d'appel n'a pas coupé ; ensuite la vraie impasse.
        mount_seq(
            &server,
            "POST",
            "/api/auth/token",
            SeqResponder::new(
                vec![
                    token_ok(&s.clock, "tok-ok", 30),
                    token_ok(&s.clock, "tok-recover", 30),
                    token_ok(&s.clock, "tok-ok", 30),
                    token_ok(&s.clock, "tok-ok", 30),
                ],
                ResponseTemplate::new(401),
            ),
        )
        .await;
        // Ré-inscription : une récupération réussie — c'est elle qui pose
        // l'horodatage du throttle de 30 s —, puis refusée.
        mount_seq(
            &server,
            "POST",
            "/api/apps/register",
            SeqResponder::new(
                vec![ResponseTemplate::new(200).set_body_json(json!({
                    "is_new": false,
                    "credentials": {"client_id": "cid-healed", "client_secret": "sec-healed"},
                }))],
                register_refused(),
            ),
        )
        .await;
        mount_seq(
            &server,
            "GET",
            "/api/thing",
            SeqResponder::new(vec![], ResponseTemplate::new(401)),
        )
        .await;
        mount_seq(
            &server,
            "GET",
            "/api/apps/discover",
            SeqResponder::new(
                vec![],
                ResponseTemplate::new(200).set_body_json(json!({
                    "shared_services": [{"slug": "svc-a", "api_url": server.uri()}],
                })),
            ),
        )
        .await;
        mount_seq(
            &server,
            "GET",
            "/api/ping",
            SeqResponder::new(vec![], ResponseTemplate::new(401)),
        )
        .await;
        let timeout = Duration::from_secs(30);
        // L'appel applicatif : sans token explicite, il s'authentifie par le
        // jeton utilisateur du contexte (piggyback) s'il y en a un, sinon par
        // le jeton M2M.
        async fn app_call(m2m: &M2M) -> Option<Value> {
            m2m.call_hub_endpoint("/api/thing", "GET", Duration::from_secs(30), None, None)
                .await
        }

        // Jeton M2M en cache, identifiants en mémoire — dans les deux
        // variantes ; l'appel applicatif s'authentifie ensuite par le jeton
        // utilisateur du contexte (piggyback) s'il y en a un.
        assert_eq!(
            s.m2m.get_token().await.expect("jeton M2M en cache"),
            "tok-ok"
        );
        let _guard =
            piggyback.then(|| user_token_context(Some("jeton-utilisateur-perime".to_string())));

        // Un premier appel est refusé : la récupération réussit, et pose
        // l'horodatage des 30 s.
        assert_eq!(
            app_call(&s.m2m).await,
            Some(json!({"error": "", "status_code": 401})),
            "{source} : l'appel reste en échec"
        );
        assert_eq!(
            hits(&server, "/api/apps/register").await,
            1,
            "{source} : une récupération"
        );
        let logs = LogCapture::start();

        // Moins de 30 s après : l'appel est encore refusé, le resync est
        // ignoré — rien à conclure.
        assert!(
            app_call(&s.m2m).await.is_none(),
            "{source} : l'appel reste en échec"
        );
        assert_eq!(
            hits(&server, "/api/apps/register").await,
            1,
            "{source} : aucun resync réseau, le resync est ignoré"
        );
        // Ni strike, ni ERROR, ni canal indisponible.
        assert!(
            !s.m2m.dead_end_logged()
                && !s.m2m.is_m2m_unavailable()
                && logs
                    .lines(tracing::Level::ERROR, "Resync échoué")
                    .is_empty(),
            "{source} : rien à conclure — épisode journalisé : {}, canal indisponible : {}, \
             ERROR : {:?}",
            s.m2m.dead_end_logged(),
            s.m2m.is_m2m_unavailable(),
            logs.lines(tracing::Level::ERROR, "Resync échoué")
        );
        assert!(
            logs.messages(tracing::Level::DEBUG, "Resync échoué — jeton")
                .is_empty(),
            "{source} : aucun épisode, même en DEBUG"
        );
        assert_eq!(
            logs.messages(tracing::Level::DEBUG, "Resync ignoré après un 401 d'appel"),
            vec![NOTHING_TO_CONCLUDE.to_string()],
            "{source} : la trace de non-conclusion"
        );
        drop(_guard);

        // Le service découvert reçoit l'abandon : aucun cooldown n'est armé,
        // c'est une erreur d'abandon et non `CooldownUntil`.
        let err = s
            .m2m
            .call_discovered_service(
                "svc-a",
                "/api/ping",
                "GET",
                timeout,
                ResponseFormat::Json,
                None,
            )
            .await
            .expect_err("resync ignoré");
        assert!(
            matches!(
                &err,
                M2mError::ResyncFailed(message)
                    if message == "resync ignoré après un 401 d'appel (throttle de 30 s)"
            ),
            "{source} : obtenu {err:?}"
        );
        assert!(!s.m2m.is_m2m_unavailable());
        assert_eq!(
            logs.messages(tracing::Level::DEBUG, "Resync ignoré après un 401 d'appel")
                .len(),
            2
        );
        assert_eq!(
            logs.lines(tracing::Level::ERROR, "Resync échoué").len(),
            0,
            "{source} : toujours aucun ERROR"
        );

        // L'appel suivant minte normalement : le canal n'a pas été coupé.
        s.clock.advance(Duration::from_secs(29 * 60)); // cache du jeton expiré (marge 2 min)
        assert_eq!(
            s.m2m.get_token().await.expect("mint normal"),
            "tok-ok",
            "{source}"
        );
        assert_eq!(
            hits(&server, "/api/apps/register").await,
            1,
            "{source} : toujours aucun resync réseau"
        );

        // L'ERROR unique de l'épisode reste disponible pour la vraie impasse,
        // qui repart au palier 1 : aucun strike n'a été consommé.
        s.clock.advance(Duration::from_secs(29 * 60));
        assert_eq!(
            remaining_secs(&s, s.m2m.get_token().await.expect_err("vraie impasse")),
            15,
            "{source} : premier strike"
        );
        assert_eq!(
            logs.messages(tracing::Level::ERROR, "Resync échoué"),
            vec![dead_end_message(CAUSE_REFUSED, 15)],
            "{source} : un seul ERROR, celui de la vraie impasse"
        );
    }
}

#[tokio::test]
async fn test_caller_401_under_active_cooldown_does_not_rearm() {
    // Le resync ignoré vient d'un cooldown M2M déjà armé (garde du
    // coupe-circuit) : l'appel à jeton explicite est abandonné sans rien
    // conclure, le service découvert reçoit `CooldownUntil` — sans nouveau
    // strike ni nouvel ERROR, l'échéance armée est inchangée.
    let server = MockServer::start().await;
    let s = setup(&server).await;
    mount_app_call_episode(
        &server,
        &s.clock,
        SeqResponder::new(vec![], register_refused()),
    )
    .await;
    assert_eq!(s.m2m.get_token().await.expect("jeton en cache"), "tok-ok");
    let timeout = Duration::from_secs(30);
    let logs = LogCapture::start();

    // Un premier appel conclut l'épisode : coupe-circuit armé.
    assert!(s
        .m2m
        .call_hub_endpoint("/api/thing", "GET", timeout, Some("user-tok"), None)
        .await
        .is_none());
    let armed = cooldown_until(s.m2m.get_token().await.expect_err("cooldown armé"));
    assert_eq!((armed - s.clock.now_utc()).num_seconds(), 15);

    // Sous cooldown : le resync de l'appel est ignoré par la garde du
    // coupe-circuit — rien à conclure.
    assert!(s
        .m2m
        .call_hub_endpoint("/api/thing", "GET", timeout, Some("user-tok"), None)
        .await
        .is_none());
    assert_eq!(
        logs.messages(tracing::Level::DEBUG, "Resync ignoré après un 401 d'appel"),
        vec![NOTHING_TO_CONCLUDE.to_string()],
        "une trace de non-conclusion"
    );
    assert!(
        logs.messages(tracing::Level::DEBUG, "Resync échoué — jeton")
            .is_empty(),
        "l'épisode n'est pas répété"
    );
    // Échéance inchangée : pas de second strike. Tout appel dont la
    // résolution passe par `get_token` reçoit ce cooldown — `CooldownUntil`.
    assert_eq!(
        cooldown_until(s.m2m.get_token().await.expect_err("cooldown")),
        armed
    );
    assert_eq!(
        logs.messages(tracing::Level::ERROR, "Resync échoué").len(),
        1,
        "un seul ERROR, celui du premier appel"
    );
    assert_eq!(
        hits(&server, "/api/apps/register").await,
        1,
        "aucun resync réseau sous cooldown"
    );
}

#[tokio::test]
async fn test_error_cause_reflects_resync_outcome() {
    // Le message d'épisode porte la cause réelle de l'échec du resync, et non
    // toujours « ré-inscription refusée ».
    let refused = dead_end_message(CAUSE_REFUSED, 15);

    // Refusée : le Hub répond 401 à la ré-inscription.
    let server = MockServer::start().await;
    let s = setup(&server).await;
    dead_end_mocks(&server).await;
    let logs = LogCapture::start();
    let _ = s.m2m.get_token().await;
    assert_eq!(
        logs.messages(tracing::Level::ERROR, "Resync échoué"),
        vec![refused.clone()],
        "ré-inscription refusée"
    );

    // Ignorée : récupération réussie mais jeton encore refusé au retry —
    // le second resync, une seconde après la première tentative, tombe
    // sous le throttle de 30 s.
    let server = MockServer::start().await;
    let s = setup(&server).await;
    mount_seq(
        &server,
        "POST",
        "/api/auth/token",
        SeqResponder::new(vec![], ResponseTemplate::new(401)),
    )
    .await;
    mount_seq(
        &server,
        "POST",
        "/api/apps/register",
        SeqResponder::new(
            vec![],
            ResponseTemplate::new(200).set_body_json(json!({
                "is_new": false,
                "credentials": {"client_id": "cid-healed", "client_secret": "sec-healed"},
            })),
        ),
    )
    .await;
    let logs = LogCapture::start();
    let _ = s.m2m.get_token().await;
    assert_eq!(
        logs.messages(tracing::Level::ERROR, "Resync échoué"),
        vec![dead_end_message(CAUSE_IGNORED, 15)],
        "ré-inscription ignorée (throttle)"
    );

    // Impossible : le Hub ferme la connexion sur la ré-inscription.
    let server = MockServer::start().await;
    let s = setup(&server).await;
    mount_seq(
        &server,
        "POST",
        "/api/auth/token",
        SeqResponder::new(vec![], ResponseTemplate::new(401)),
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/api/apps/register"))
        .respond_with_err(|_: &Request| {
            std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "connexion réinitialisée par le Hub",
            )
        })
        .mount(&server)
        .await;
    let logs = LogCapture::start();
    let _ = s.m2m.get_token().await;
    assert_eq!(
        logs.messages(tracing::Level::ERROR, "Resync échoué"),
        vec![dead_end_message(CAUSE_IMPOSSIBLE, 15)],
        "Hub injoignable"
    );

    // Échec : le Hub répond un autre statut (503)…
    let server = MockServer::start().await;
    let s = setup(&server).await;
    mount_seq(
        &server,
        "POST",
        "/api/auth/token",
        SeqResponder::new(vec![], ResponseTemplate::new(401)),
    )
    .await;
    mount_seq(
        &server,
        "POST",
        "/api/apps/register",
        SeqResponder::new(vec![], ResponseTemplate::new(503)),
    )
    .await;
    let logs = LogCapture::start();
    let _ = s.m2m.get_token().await;
    assert_eq!(
        logs.messages(tracing::Level::ERROR, "Resync échoué"),
        vec![dead_end_message(CAUSE_FAILED, 15)],
        "statut inattendu"
    );

    // …ou une réponse incohérente (200 illisible).
    let server = MockServer::start().await;
    let s = setup(&server).await;
    mount_seq(
        &server,
        "POST",
        "/api/auth/token",
        SeqResponder::new(vec![], ResponseTemplate::new(401)),
    )
    .await;
    mount_seq(
        &server,
        "POST",
        "/api/apps/register",
        SeqResponder::new(
            vec![],
            ResponseTemplate::new(200).set_body_string("pas-du-json"),
        ),
    )
    .await;
    let logs = LogCapture::start();
    let _ = s.m2m.get_token().await;
    assert_eq!(
        logs.messages(tracing::Level::ERROR, "Resync échoué"),
        vec![dead_end_message(CAUSE_FAILED, 15)],
        "réponse incohérente"
    );
}

#[tokio::test]
async fn test_concurrent_callers_arm_once_and_announce_armed_delay() {
    // Deux appels applicatifs refusés en même temps : leurs resync échouent
    // tous les deux. Le premier arme le coupe-circuit ; le second ne rajoute
    // ni strike ni ERROR, et annonce le délai du cooldown en cours.
    let server = MockServer::start().await;
    let s = setup(&server).await;
    // Jetons : mise en cache, puis refus — le mint est l'autorité en fin
    // de test.
    mount_seq(
        &server,
        "POST",
        "/api/auth/token",
        SeqResponder::new(
            vec![token_ok(&s.clock, "tok-ok", 30)],
            ResponseTemplate::new(401),
        ),
    )
    .await;
    for (verb, route) in [("GET", "/api/thing"), ("POST", "/api/blob")] {
        mount_seq(
            &server,
            verb,
            route,
            SeqResponder::new(vec![], ResponseTemplate::new(401)),
        )
        .await;
    }
    // Ré-inscription refusée, réponse en vol : les deux resync sont tentés.
    mount_seq(
        &server,
        "POST",
        "/api/apps/register",
        SeqResponder::new(vec![], register_refused_in_flight()),
    )
    .await;
    assert_eq!(s.m2m.get_token().await.expect("jeton en cache"), "tok-ok");
    let logs = LogCapture::start();
    let timeout = Duration::from_secs(30);
    let upload = empty_upload();
    let (first, second) = tokio::join!(
        s.m2m
            .call_hub_endpoint("/api/thing", "GET", timeout, Some("user-tok"), None),
        s.m2m
            .call_hub_endpoint_multipart("/api/blob", "POST", timeout, Some("user-tok"), &upload,),
    );
    assert!(first.is_none() && second.is_none());
    assert_eq!(
        hits(&server, "/api/apps/register").await,
        2,
        "les deux resync ont été tentés"
    );

    // Un seul armement : palier 1, un seul ERROR — il annonce le délai
    // réellement armé (15 s, et non les 30 s d'un second strike).
    assert_eq!(
        remaining_secs(&s, s.m2m.get_token().await.expect_err("cooldown armé")),
        15,
        "un seul strike"
    );
    assert_eq!(
        logs.messages(tracing::Level::ERROR, "Resync échoué"),
        vec![dead_end_message(CAUSE_REFUSED, 15)],
        "un seul ERROR, porteur du délai armé"
    );
    // Le second appel ne répète pas l'épisode : ni strike ni nouvel ERROR,
    // une trace DEBUG de non-ré-armement seulement.
    assert!(
        logs.messages(tracing::Level::DEBUG, "Resync échoué — jeton")
            .is_empty(),
        "pas de répétition de l'épisode en DEBUG : {:?}",
        logs.messages(tracing::Level::DEBUG, "Resync échoué — jeton")
    );
    let traces = logs.messages(tracing::Level::DEBUG, "Coupe-circuit M2M déjà armé");
    assert_eq!(traces.len(), 1, "une trace de non-ré-armement : {traces:?}");
    assert!(
        traces[0].starts_with("⏸️ Coupe-circuit M2M déjà armé (jusqu'à ")
            && traces[0].ends_with(") — pas de ré-armement, pas de nouvel ERROR"),
        "trace de non-ré-armement : {}",
        traces[0]
    );

    // Un seul strike initial. À l'échéance du cooldown, un appel applicatif
    // dont le resync est ignoré (throttle de 30 s) n'arme rien : c'est le
    // mint refusé, l'autorité, qui monte au palier 2 (30 s) — pas au palier 3.
    s.clock.advance(Duration::from_secs(16));
    assert!(s
        .m2m
        .call_hub_endpoint("/api/thing", "GET", timeout, Some("user-tok"), None)
        .await
        .is_none());
    assert_eq!(
        s.m2m
            .get_token()
            .await
            .expect("aucun cooldown armé par l'appel ignoré"),
        "tok-ok"
    );
    assert_eq!(
        logs.messages(tracing::Level::ERROR, "Resync échoué").len(),
        1,
        "toujours un seul ERROR"
    );
    s.clock.advance(Duration::from_secs(29 * 60)); // cache du jeton expiré (marge 2 min), throttle écoulé
    assert_eq!(
        remaining_secs(&s, s.m2m.get_token().await.expect_err("mint refusé")),
        30,
        "le second strike arrive ici, pas avant"
    );
}

#[tokio::test]
async fn test_call_discovered_service_returns_cooldown_until_when_armed() {
    // Règle de variante : un cooldown est armé à l'issue de l'appel, c'est
    // lui que rend l'appel — service découvert compris.
    let server = MockServer::start().await;
    let s = setup(&server).await;
    mount_app_call_episode(
        &server,
        &s.clock,
        SeqResponder::new(vec![], register_refused()),
    )
    .await;
    assert_eq!(s.m2m.get_token().await.expect("jeton en cache"), "tok-ok");

    let err = s
        .m2m
        .call_discovered_service(
            "svc-a",
            "/api/ping",
            "GET",
            Duration::from_secs(30),
            ResponseFormat::Json,
            None,
        )
        .await
        .expect_err("401 puis ré-inscription refusée");
    assert!(
        matches!(err, M2mError::CooldownUntil { .. }),
        "CooldownUntil attendu : c'est le cooldown armé que rend l'appel, obtenu {err:?}"
    );
    assert_eq!(remaining_secs(&s, err), 15, "cooldown armé au palier 1");
    assert!(s.m2m.dead_end_logged());
    assert!(s.m2m.is_m2m_unavailable());
}

#[tokio::test]
async fn test_max_attempts_branch_returns_cooldown_until_when_armed() {
    // Trois récupérations réussies, chacune suivie d'un jeton encore refusé
    // (échanges si lents que chaque retry franchit le throttle de resync) :
    // au 4ᵉ refus, plus de resync — le coupe-circuit conclut, et c'est son
    // échéance que rend l'appel.
    let server = MockServer::start().await;
    let mock = Arc::new(MockClock::new(fixed_epoch()));
    let slow = Arc::new(SlowHubClock {
        inner: mock.clone(),
    });
    let s = setup_with_clock(&server, true, slow, mock).await;
    mount_seq(
        &server,
        "POST",
        "/api/auth/token",
        SeqResponder::new(vec![], ResponseTemplate::new(401)),
    )
    .await;
    mount_seq(
        &server,
        "POST",
        "/api/apps/register",
        SeqResponder::new(
            vec![],
            ResponseTemplate::new(200).set_body_json(json!({
                "is_new": false,
                "credentials": {"client_id": "cid-healed", "client_secret": "sec-healed"},
            })),
        ),
    )
    .await;
    let logs = LogCapture::start();

    let err = s.m2m.get_token().await.expect_err("4ᵉ refus");
    assert!(
        matches!(err, M2mError::CooldownUntil { .. }),
        "CooldownUntil attendu : c'est le cooldown armé que rend l'appel, obtenu {err:?}"
    );
    assert_eq!(remaining_secs(&s, err), 15, "cooldown armé au palier 1");
    assert_eq!(
        hits(&server, "/api/apps/register").await,
        3,
        "trois récupérations, plus de resync au 4ᵉ refus"
    );
    assert_eq!(
        hits(&server, "/api/auth/token").await,
        7,
        "quatre refus et trois mints de récupération"
    );
    assert_eq!(
        logs.messages(tracing::Level::ERROR, "Resync échoué"),
        vec![dead_end_message("max tentatives de resync atteint (3)", 15)],
        "un seul ERROR, informatif"
    );
    assert!(s.m2m.is_m2m_unavailable());
}

// ---------------------------------------------------------------------------
// Re-sonde M2M (parité hub_reconnection_loop) : boucle wait_until_ready
// ---------------------------------------------------------------------------

// Re-sonde M2M (parité hub_reconnection_loop) : app pending → approbation → premier mint 200.
#[tokio::test]
async fn test_wait_until_ready_recovers_after_approval() {
    let server = MockServer::start().await;
    let s = setup(&server).await;
    mount_seq(
        &server,
        "POST",
        "/api/auth/token",
        SeqResponder::new(
            vec![ResponseTemplate::new(403), ResponseTemplate::new(403)],
            ResponseTemplate::new(200).set_body_json(json!({"access_token": "tok-ok"})),
        ),
    )
    .await;
    mount_seq(
        &server,
        "POST",
        "/api/apps/register",
        SeqResponder::new(vec![], ResponseTemplate::new(401)),
    )
    .await;
    let (_tx, rx) = tokio::sync::watch::channel(false);

    assert_eq!(
        s.m2m
            .wait_until_ready(rx)
            .await
            .expect("rétabli après approbation"),
        ("tok-ok".to_string(), true)
    );
    assert_eq!(
        received_at(&server, "/api/apps/register").await.len(),
        0,
        "aucune réinscription pendant l'attente"
    );
    assert_eq!(
        received_at(&server, "/api/auth/token").await.len(),
        3,
        "un mint par cooldown expiré"
    );
    let sleeps: Vec<u64> = s
        .clock
        .recorded_sleeps()
        .iter()
        .map(|d| d.as_secs())
        .collect();
    assert_eq!(
        sleeps,
        vec![15; 12],
        "cadence constante 15 s (parité Python) : 4 sleeps jusqu'au cooldown 60 s, 8 jusqu'à 180 s"
    );
    assert!(!s.m2m.is_m2m_unavailable());
}

// Premier mint 200 d'emblée : rien à rejouer (recovered = false).
#[tokio::test]
async fn test_wait_until_ready_reports_no_recovery_when_first_mint_ok() {
    // token → 200 {"access_token": "tok-ok"} d'emblée ; register → 401 (ne doit jamais être appelé).
    let server = MockServer::start().await;
    let s = setup(&server).await;
    mount_seq(
        &server,
        "POST",
        "/api/auth/token",
        SeqResponder::new(
            vec![],
            ResponseTemplate::new(200).set_body_json(json!({"access_token": "tok-ok"})),
        ),
    )
    .await;
    mount_seq(
        &server,
        "POST",
        "/api/apps/register",
        SeqResponder::new(vec![], ResponseTemplate::new(401)),
    )
    .await;
    let (_tx, rx) = tokio::sync::watch::channel(false);
    assert_eq!(
        s.m2m.wait_until_ready(rx).await.expect("ok"),
        ("tok-ok".to_string(), false)
    );
    assert!(s.clock.recorded_sleeps().is_empty());
    assert_eq!(received_at(&server, "/api/apps/register").await.len(), 0);
}

// SIGTERM pendant un mint en cours : arrêt immédiat, sans attendre le timeout HTTP.
#[tokio::test]
async fn test_wait_until_ready_aborts_in_flight_mint_on_shutdown() {
    // token → 403 avec set_delay(Duration::from_secs(8)) ; register → 401.
    let server = MockServer::start().await;
    let s = setup(&server).await;
    mount_seq(
        &server,
        "POST",
        "/api/auth/token",
        SeqResponder::new(
            vec![],
            ResponseTemplate::new(403).set_delay(Duration::from_secs(8)),
        ),
    )
    .await;
    mount_seq(
        &server,
        "POST",
        "/api/apps/register",
        SeqResponder::new(vec![], ResponseTemplate::new(401)),
    )
    .await;
    let (tx, rx) = tokio::sync::watch::channel(false);
    let m2m = s.m2m.clone();
    let handle = tokio::spawn(async move { m2m.wait_until_ready(rx).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    tx.send(true).expect("shutdown");
    let result = tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("arrêt sans attendre le délai du mock")
        .expect("task join");
    assert!(matches!(result, Err(M2mError::Shutdown)), "{result:?}");
}

// ---------------------------------------------------------------------------
// Discovery : clés shared_services|services|apps, cache 60 s, X-Slug
// ---------------------------------------------------------------------------

fn svc_a(clock: &MockClock) -> Value {
    json!({
        "slug": "svc-a",
        "name": "Service A",
        "api_url": "http://10.1.1.1:9001",
        "description": "le service A",
        "ip": "10.1.1.1",
        "api_port": 9001,
        "frontend_port": 9002,
        "frontend_url": "http://10.1.1.1:9002",
        "version": "1.4.2",
        "registered_at": "2026-01-01T00:00:00Z",
        "last_seen": iso_now_plus(clock, 0),
        "is_healthy": true,
        "is_shared": true,
        "status": "online",
    })
}

#[tokio::test]
async fn test_discovery_parses_shared_services_shape() {
    let server = MockServer::start().await;
    let s = setup(&server).await;
    mount_seq(
        &server,
        "POST",
        "/api/auth/token",
        SeqResponder::new(vec![], token_ok(&s.clock, "tok-disc", 30)),
    )
    .await;
    mount_seq(
        &server,
        "GET",
        "/api/apps/discover",
        SeqResponder::new(
            vec![ResponseTemplate::new(200).set_body_json(json!({
                "shared_services": [
                    svc_a(&s.clock),
                    {"slug": "svc-b", "api_url": ""},
                    {"slug": "", "api_url": "http://ignored"}, // sans slug → ignoré
                    {"api_url": "http://ignored2"},            // sans slug → ignoré
                ],
            }))],
            ResponseTemplate::new(500),
        ),
    )
    .await;

    let services = s.m2m.discover().await;
    assert_eq!(services.len(), 2, "les entrées sans slug sont ignorées");
    let a = &services[0];
    assert_eq!(a.slug, "svc-a");
    assert_eq!(a.name, "Service A");
    assert_eq!(a.api_url, "http://10.1.1.1:9001");
    assert_eq!(a.description.as_deref(), Some("le service A"));
    assert_eq!(a.ip.as_deref(), Some("10.1.1.1"));
    assert_eq!(a.api_port, Some(9001));
    assert_eq!(a.frontend_port, Some(9002));
    assert_eq!(a.frontend_url.as_deref(), Some("http://10.1.1.1:9002"));
    assert_eq!(a.version.as_deref(), Some("1.4.2"));
    assert!(a.is_healthy);
    assert!(a.is_shared);
    assert_eq!(a.status.as_deref(), Some("online"));

    // Service minimal : défauts parité (healthy/shared true, status online).
    let b = &services[1];
    assert_eq!(b.slug, "svc-b");
    assert_eq!(b.name, "svc-b");
    assert_eq!(b.api_url, "");
    assert!(b.is_healthy);
    assert!(b.is_shared);
    assert_eq!(b.status.as_deref(), Some("online"));

    // Headers parity : Authorization + X-Slug (app appelante).
    let discover_reqs = received_at(&server, "/api/apps/discover").await;
    assert_eq!(discover_reqs.len(), 1);
    let auth = discover_reqs[0]
        .headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .expect("Authorization");
    assert_eq!(auth, "Bearer tok-disc");
    let slug = discover_reqs[0]
        .headers
        .get("x-slug")
        .and_then(|v| v.to_str().ok())
        .expect("X-Slug");
    assert_eq!(slug, "mon-app");

    // Cache 60 s : 2e appel sans nouvelle requête.
    let cached = s.m2m.discover().await;
    assert_eq!(cached.len(), 2);
    assert_eq!(received_at(&server, "/api/apps/discover").await.len(), 1);
    // Après TTL → refetch (tail 500 → cache conservé retourné).
    s.clock.advance(Duration::from_secs(61));
    let stale = s.m2m.discover().await;
    assert_eq!(stale.len(), 2, "échec discovery → dernier cache conservé");
    assert_eq!(received_at(&server, "/api/apps/discover").await.len(), 2);
}

#[tokio::test]
async fn test_discovery_accepts_services_and_apps_keys() {
    let shapes = [
        (
            "services",
            json!({"services": [{"slug": "s1", "api_url": "http://s1"}]}),
        ),
        (
            "apps",
            json!({"apps": [{"slug": "s1", "api_url": "http://s1"}]}),
        ),
        ("list", json!([{"slug": "s1", "api_url": "http://s1"}])),
    ];
    for (label, shape) in shapes {
        let server = MockServer::start().await;
        let s = setup(&server).await;
        mount_seq(
            &server,
            "POST",
            "/api/auth/token",
            SeqResponder::new(vec![], token_ok(&s.clock, "tok-d", 30)),
        )
        .await;
        mount_seq(
            &server,
            "GET",
            "/api/apps/discover",
            SeqResponder::new(
                vec![ResponseTemplate::new(200).set_body_json(shape)],
                ResponseTemplate::new(500),
            ),
        )
        .await;
        let services = s.m2m.discover().await;
        assert_eq!(services.len(), 1, "clé {label} acceptée");
        assert_eq!(services[0].slug, "s1");
        assert_eq!(services[0].api_url, "http://s1");
    }
}

#[tokio::test]
async fn test_discovery_status_default_offline_when_unhealthy() {
    let server = MockServer::start().await;
    let s = setup(&server).await;
    mount_seq(
        &server,
        "POST",
        "/api/auth/token",
        SeqResponder::new(vec![], token_ok(&s.clock, "tok-d", 30)),
    )
    .await;
    mount_seq(
        &server,
        "GET",
        "/api/apps/discover",
        SeqResponder::new(
            vec![ResponseTemplate::new(200).set_body_json(json!({
                "shared_services": [{"slug": "down", "api_url": "http://d", "is_healthy": false}],
            }))],
            ResponseTemplate::new(500),
        ),
    )
    .await;
    let services = s.m2m.discover().await;
    let svc = &services[0];
    assert!(!svc.is_healthy);
    assert_eq!(
        svc.status.as_deref(),
        Some("offline"),
        "statut dérivé par défaut"
    );
}

// ---------------------------------------------------------------------------
// call_discovered_service : X-Slug, outbox écritures (GET exclu, JSON-only)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_call_discovered_service_sets_x_slug() {
    let server = MockServer::start().await;
    let s = setup(&server).await;
    mount_seq(
        &server,
        "POST",
        "/api/auth/token",
        SeqResponder::new(vec![], token_ok(&s.clock, "tok-cds", 30)),
    )
    .await;
    mount_seq(
        &server,
        "GET",
        "/api/apps/discover",
        SeqResponder::new(
            vec![ResponseTemplate::new(200).set_body_json(json!({
                "shared_services": [
                    {"slug": "svc-a", "api_url": server.uri()},
                ],
            }))],
            ResponseTemplate::new(500),
        ),
    )
    .await;
    mount_seq(
        &server,
        "GET",
        "/api/ping",
        SeqResponder::new(
            vec![ResponseTemplate::new(200).set_body_json(json!({"pong": true}))],
            ResponseTemplate::new(500),
        ),
    )
    .await;

    let response = s
        .m2m
        .call_discovered_service(
            "svc-a",
            "/api/ping",
            "GET",
            Duration::from_secs(30),
            ResponseFormat::Json,
            None,
        )
        .await
        .expect("appel service ok");
    assert_eq!(response.status, 200);
    assert_eq!(response.json, Some(json!({"pong": true})));

    let pings = received_at(&server, "/api/ping").await;
    assert_eq!(pings.len(), 1);
    let slug = pings[0]
        .headers
        .get("x-slug")
        .and_then(|v| v.to_str().ok())
        .expect("X-Slug");
    assert_eq!(slug, "svc-a", "X-Slug = slug du service cible");
    let auth = pings[0]
        .headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .expect("Authorization");
    assert_eq!(auth, "Bearer tok-cds");
    assert!(s.sink.snapshot().is_empty(), "aucun outbox sur un succès");
}

#[tokio::test]
async fn test_5xx_non_get_enqueues_outbox() {
    let server = MockServer::start().await;
    let s = setup(&server).await;
    mount_seq(
        &server,
        "POST",
        "/api/auth/token",
        SeqResponder::new(vec![], token_ok(&s.clock, "tok-5xx", 30)),
    )
    .await;
    mount_seq(
        &server,
        "GET",
        "/api/apps/discover",
        SeqResponder::new(
            vec![ResponseTemplate::new(200).set_body_json(json!({
                "shared_services": [
                    {"slug": "svc-a", "api_url": server.uri()},
                    {"slug": "svc-dead", "api_url": "http://127.0.0.1:9"},
                ],
            }))],
            ResponseTemplate::new(500),
        ),
    )
    .await;
    mount_seq(
        &server,
        "POST",
        "/api/orders",
        SeqResponder::new(vec![], ResponseTemplate::new(500)),
    )
    .await;
    mount_seq(
        &server,
        "GET",
        "/api/orders",
        SeqResponder::new(vec![], ResponseTemplate::new(503)),
    )
    .await;

    let payload = json!({"product_id": 123});

    // 1. POST 5xx + sink → enqueue (garantie outbox sur les écritures).
    let err = s
        .m2m
        .call_discovered_service(
            "svc-a",
            "/api/orders",
            "POST",
            Duration::from_secs(30),
            ResponseFormat::Json,
            Some(payload.clone()),
        )
        .await
        .expect_err("5xx → erreur");
    assert!(
        matches!(err, M2mError::ServiceError { status: 500, .. }),
        "{err:?}"
    );
    let records = s.sink.snapshot();
    assert_eq!(records.len(), 1, "POST 5xx → enqueue outbox");
    let record = &records[0];
    assert_eq!(record.target_url, format!("{}/api/orders", server.uri()));
    assert_eq!(record.method, "POST");
    assert_eq!(record.payload, Some(payload));
    assert_eq!(record.target_slug.as_deref(), Some("svc-a"));
    assert_eq!(
        record.auth_context,
        Some(json!({"type": "m2m", "slug": "svc-a"}))
    );
    assert_eq!(record.max_retries, 10);

    // 2. GET exclu de l'outbox (lecture : l'appelant refetchera).
    let err_get = s
        .m2m
        .call_discovered_service(
            "svc-a",
            "/api/orders",
            "GET",
            Duration::from_secs(30),
            ResponseFormat::Json,
            None,
        )
        .await
        .expect_err("GET 5xx → erreur");
    assert!(
        matches!(err_get, M2mError::ServiceError { status: 503, .. }),
        "{err_get:?}"
    );
    assert_eq!(s.sink.snapshot().len(), 1, "GET jamais en outbox");

    // 3. Format bytes → pas d'outbox (garantie JSON-only).
    let err_bytes = s
        .m2m
        .call_discovered_service(
            "svc-a",
            "/api/orders",
            "POST",
            Duration::from_secs(30),
            ResponseFormat::Bytes,
            None,
        )
        .await
        .expect_err("bytes 5xx → erreur");
    assert!(matches!(
        err_bytes,
        M2mError::ServiceError { status: 500, .. }
    ));
    assert_eq!(s.sink.snapshot().len(), 1, "bytes → pas d'outbox");

    // 4. Erreur réseau (connexion refusée) en POST → outbox.
    let err_net = s
        .m2m
        .call_discovered_service(
            "svc-dead",
            "/api/orders",
            "POST",
            Duration::from_secs(5),
            ResponseFormat::Json,
            Some(json!({"x": 1})),
        )
        .await
        .expect_err("réseau mort → erreur");
    assert!(matches!(err_net, M2mError::Network(_)), "{err_net:?}");
    let records = s.sink.snapshot();
    assert_eq!(records.len(), 2, "erreur réseau écriture → enqueue");
    assert_eq!(records[1].target_slug.as_deref(), Some("svc-dead"));

    // 5. Service inconnu (même après re-découverte) → ServiceNotFound.
    let err_unknown = s
        .m2m
        .call_discovered_service(
            "inconnu",
            "/api/x",
            "POST",
            Duration::from_secs(5),
            ResponseFormat::Json,
            None,
        )
        .await
        .expect_err("service inconnu");
    assert!(matches!(err_unknown, M2mError::ServiceNotFound(_)));
}

#[tokio::test]
async fn test_4xx_does_not_enqueue() {
    // Gate parité hub_client.py L1285 : seuls les 5xx partent en outbox.
    // Un 400/409/422 métier en écriture JSON → erreur, sink JAMAIS appelé.
    let server = MockServer::start().await;
    let s = setup(&server).await;
    mount_seq(
        &server,
        "POST",
        "/api/auth/token",
        SeqResponder::new(vec![], token_ok(&s.clock, "tok-4xx", 30)),
    )
    .await;
    mount_seq(
        &server,
        "GET",
        "/api/apps/discover",
        SeqResponder::new(
            vec![ResponseTemplate::new(200).set_body_json(json!({
                "shared_services": [{"slug": "svc-a", "api_url": server.uri()}],
            }))],
            ResponseTemplate::new(500),
        ),
    )
    .await;
    // 400 puis 409 (métier), tail 400.
    mount_seq(
        &server,
        "POST",
        "/api/orders",
        SeqResponder::new(
            vec![
                ResponseTemplate::new(400).set_body_string("bad payload"),
                ResponseTemplate::new(409).set_body_string("conflict"),
            ],
            ResponseTemplate::new(400),
        ),
    )
    .await;

    let err_400 = s
        .m2m
        .call_discovered_service(
            "svc-a",
            "/api/orders",
            "POST",
            Duration::from_secs(30),
            ResponseFormat::Json,
            Some(json!({"a": 1})),
        )
        .await
        .expect_err("400 → erreur");
    assert!(
        matches!(err_400, M2mError::ServiceError { status: 400, .. }),
        "{err_400:?}"
    );

    let err_409 = s
        .m2m
        .call_discovered_service(
            "svc-a",
            "/api/orders",
            "POST",
            Duration::from_secs(30),
            ResponseFormat::Json,
            Some(json!({"a": 2})),
        )
        .await
        .expect_err("409 → erreur");
    assert!(
        matches!(err_409, M2mError::ServiceError { status: 409, .. }),
        "{err_409:?}"
    );

    assert!(
        s.sink.snapshot().is_empty(),
        "4xx métier jamais en outbox (replay interdit), reçu {:?}",
        s.sink
            .snapshot()
            .iter()
            .map(|r| r.target_url.clone())
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn test_bytes_format_returns_raw_body() {
    let server = MockServer::start().await;
    let s = setup(&server).await;
    mount_seq(
        &server,
        "POST",
        "/api/auth/token",
        SeqResponder::new(vec![], token_ok(&s.clock, "tok-b", 30)),
    )
    .await;
    mount_seq(
        &server,
        "GET",
        "/api/apps/discover",
        SeqResponder::new(
            vec![ResponseTemplate::new(200).set_body_json(json!({
                "shared_services": [{"slug": "svc-a", "api_url": server.uri()}],
            }))],
            ResponseTemplate::new(500),
        ),
    )
    .await;
    mount_seq(
        &server,
        "GET",
        "/api/blob",
        SeqResponder::new(
            vec![ResponseTemplate::new(200).set_body_string("BINAIRES-0x00")],
            ResponseTemplate::new(500),
        ),
    )
    .await;

    let response = s
        .m2m
        .call_discovered_service(
            "svc-a",
            "/api/blob",
            "GET",
            Duration::from_secs(30),
            ResponseFormat::Bytes,
            None,
        )
        .await
        .expect("bytes ok");
    assert_eq!(response.bytes.as_deref(), Some("BINAIRES-0x00".as_bytes()));
    assert_eq!(response.json, None);
}

// ---------------------------------------------------------------------------
// call_hub_endpoint : ordre auth (explicite > ContextVar > M2M), erreurs
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_call_hub_endpoint_auth_order() {
    let server = MockServer::start().await;
    let s = setup(&server).await;
    mount_seq(
        &server,
        "POST",
        "/api/auth/token",
        SeqResponder::new(vec![], token_ok(&s.clock, "tok-m2m", 30)),
    )
    .await;
    // 4 GET : 3 succès puis un 500 (dernière phase).
    mount_seq(
        &server,
        "GET",
        "/api/thing",
        SeqResponder::new(
            vec![
                ResponseTemplate::new(200).set_body_json(json!({"n": 1})),
                ResponseTemplate::new(200).set_body_json(json!({"n": 2})),
                ResponseTemplate::new(200).set_body_json(json!({"n": 3})),
                ResponseTemplate::new(500).set_body_string("boom"),
            ],
            ResponseTemplate::new(500).set_body_string("boom"),
        ),
    )
    .await;
    mount_seq(
        &server,
        "POST",
        "/api/thing",
        SeqResponder::new(vec![], ResponseTemplate::new(502).set_body_string("bad gw")),
    )
    .await;
    mount_seq(
        &server,
        "GET",
        "/api/raw",
        SeqResponder::new(
            vec![ResponseTemplate::new(200).set_body_string("hello")],
            ResponseTemplate::new(500),
        ),
    )
    .await;

    // Phase 1 : token explicite (piggyback paramètre).
    let r1 = s
        .m2m
        .call_hub_endpoint(
            "/api/thing",
            "GET",
            Duration::from_secs(30),
            Some("user-tok-1"),
            None,
        )
        .await
        .expect("200 explicite");
    assert_eq!(r1, json!({"n": 1}));
    assert_eq!(received_at(&server, "/api/auth/token").await.len(), 0);

    // Phase 2 : ContextVar (user_token_context) — le guard reset au drop.
    {
        let _guard = user_token_context(Some("user-tok-2".to_string()));
        let r2 = s
            .m2m
            .call_hub_endpoint("/api/thing", "GET", Duration::from_secs(30), None, None)
            .await
            .expect("200 piggyback");
        assert_eq!(r2, json!({"n": 2}));
    }
    assert_eq!(received_at(&server, "/api/auth/token").await.len(), 0);

    // Phase 3 : sans token ni guard → M2M (mint).
    let r3 = s
        .m2m
        .call_hub_endpoint("/api/thing", "GET", Duration::from_secs(30), None, None)
        .await
        .expect("200 M2M");
    assert_eq!(r3, json!({"n": 3}));
    assert_eq!(received_at(&server, "/api/auth/token").await.len(), 1);

    let things = received_at(&server, "/api/thing").await;
    fn bearer(req: &Request) -> &str {
        req.headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
    }
    let gets: Vec<&Request> = things.iter().filter(|r| r.method == "GET").collect();
    assert_eq!(bearer(gets[0]), "Bearer user-tok-1");
    assert_eq!(bearer(gets[1]), "Bearer user-tok-2");
    assert_eq!(bearer(gets[2]), "Bearer tok-m2m");
    let slug = gets[0]
        .headers
        .get("x-slug")
        .and_then(|v| v.to_str().ok())
        .expect("X-Slug");
    assert_eq!(slug, "mon-app", "X-Slug de l'app appelante");

    // Phase 4 : 500 en GET → erreur dictionnaire, PAS d'outbox (lecture).
    let r4 = s
        .m2m
        .call_hub_endpoint("/api/thing", "GET", Duration::from_secs(30), None, None)
        .await
        .expect("500 GET → dict d'erreur");
    assert_eq!(r4, json!({"error": "boom", "status_code": 500}));
    assert_eq!(s.sink.snapshot().len(), 0, "GET jamais en outbox");

    // Phase 5 : 500 en POST + sink → enqueue target_slug "hub".
    let r5 = s
        .m2m
        .call_hub_endpoint(
            "/api/thing",
            "POST",
            Duration::from_secs(30),
            None,
            Some(json!({"k": 1})),
        )
        .await
        .expect("500 POST → dict d'erreur");
    assert_eq!(r5, json!({"error": "bad gw", "status_code": 502}));
    let records = s.sink.snapshot();
    assert_eq!(records.len(), 1, "POST 5xx → enqueue hub");
    assert_eq!(records[0].target_slug.as_deref(), Some("hub"));
    assert_eq!(
        records[0].auth_context,
        Some(json!({"type": "m2m", "slug": "hub"}))
    );
    assert_eq!(records[0].payload, Some(json!({"k": 1})));
    assert_eq!(records[0].max_retries, 10);

    // Phase 6 : 200 non-JSON → {"success": true, "content": <texte tronqué>}.
    let r6 = s
        .m2m
        .call_hub_endpoint("/api/raw", "GET", Duration::from_secs(30), None, None)
        .await
        .expect("200 non-json");
    assert_eq!(r6, json!({"success": true, "content": "hello"}));
}

#[tokio::test]
async fn test_call_hub_endpoint_body_sent_as_json() {
    let server = MockServer::start().await;
    let s = setup(&server).await;
    mount_seq(
        &server,
        "POST",
        "/api/auth/token",
        SeqResponder::new(vec![], token_ok(&s.clock, "tok-body", 30)),
    )
    .await;
    mount_seq(
        &server,
        "POST",
        "/api/apps/sync-report",
        SeqResponder::new(
            vec![ResponseTemplate::new(200).set_body_json(json!({"ok": true}))],
            ResponseTemplate::new(500),
        ),
    )
    .await;

    let result = s
        .m2m
        .call_hub_endpoint(
            "/api/apps/sync-report",
            "POST",
            Duration::from_secs(30),
            None,
            Some(json!({"target": "svc-a"})),
        )
        .await
        .expect("POST json ok");
    assert_eq!(result, json!({"ok": true}));

    let reqs = received_at(&server, "/api/apps/sync-report").await;
    assert_eq!(reqs.len(), 1);
    let body: Value = serde_json::from_slice(&reqs[0].body).expect("body json");
    assert_eq!(body, json!({"target": "svc-a"}));
}

#[tokio::test]
async fn test_user_token_guard_reset_and_task_isolation() {
    let server = MockServer::start().await;
    let s = setup(&server).await;
    mount_seq(
        &server,
        "POST",
        "/api/auth/token",
        SeqResponder::new(vec![], token_ok(&s.clock, "tok-g", 30)),
    )
    .await;
    mount_seq(
        &server,
        "GET",
        "/api/who",
        SeqResponder::new(
            vec![ResponseTemplate::new(200).set_body_json(json!({"ok": true}))],
            ResponseTemplate::new(500),
        ),
    )
    .await;

    // Guard posé puis droppé → plus aucun piggyback : repli M2M.
    {
        let _guard = user_token_context(Some("ctx-tok".to_string()));
        s.m2m
            .call_hub_endpoint("/api/who", "GET", Duration::from_secs(30), None, None)
            .await
            .expect("appel sous guard");
    }
    s.m2m
        .call_hub_endpoint("/api/who", "GET", Duration::from_secs(30), None, None)
        .await
        .expect("appel après drop du guard (repli M2M)");
    assert_eq!(
        received_at(&server, "/api/auth/token").await.len(),
        1,
        "le mint n'arrive qu'après le drop du guard"
    );
    let whos = received_at(&server, "/api/who").await;
    fn bearer(req: &Request) -> &str {
        req.headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
    }
    assert_eq!(bearer(&whos[0]), "Bearer ctx-tok");
    assert_eq!(bearer(&whos[1]), "Bearer tok-g");

    // Isolation : une tâche fille (tokio::spawn) ne voit PAS le guard du parent.
    {
        let _guard = user_token_context(Some("parent-tok".to_string()));
        let child = tokio::spawn({
            let m2m = s.m2m.clone();
            async move {
                m2m.call_hub_endpoint("/api/who", "GET", Duration::from_secs(30), None, None)
                    .await
            }
        });
        child
            .await
            .expect("tâche fille")
            .expect("appel tâche fille");
    }
    let whos = received_at(&server, "/api/who").await;
    assert_eq!(
        bearer(&whos[2]),
        "Bearer tok-g",
        "la tâche fille retombe sur M2M (ContextVar par tâche)"
    );
}
