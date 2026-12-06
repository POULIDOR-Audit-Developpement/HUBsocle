# CHANGELOG — HUBsocle rust (workspace)

Évolutions de la variante Rust du socle (crate `hub-client`, puis squelette
`app-skeleton`). Format Keep a Changelog, versioning SemVer.
`rust/VERSION` = source de vérité.

Matrice de compatibilité (socle Python ↔ hub-client Rust) :

| socle | hub-client |
|---|---|
| socle 2.36.x – 2.43.x | hub-client 0.1.0 |
| socle 2.44.x | hub-client 0.2.0 |
| socle 2.47.x | hub-client 0.3.0 |
| socle 2.48.0 | hub-client 0.4.0 |
| socle 2.48.1+ | hub-client 0.4.1 |

## [0.4.1] - 6 décembre 2026

### Fixed
- Code passé à Clippy sans changement de comportement : 39 avertissements corrigés
  (déréférencements explicites, écritures idiomatiques, clones sur copie, plages,
  fermetures inutiles, `truncate(false)` explicite sur le fichier de verrou). Deux
  dérogations locales et motivées : `too_many_arguments` sur `GuaranteeSink::enqueue`
  (trait public, parité un à un avec le socle Python).
- La chaîne d'outils du dépôt exige désormais `rustfmt` et `clippy`
  (`rust/rust-toolchain.toml`) ; la CI applique `-D warnings`.

## [0.4.0] - 6 décembre 2026

### Changed
- **Rupture d'API** : `Registry::recover_credentials` devient `pub(crate)` et
  `Registry::auto_resync` est supprimée. Plus aucune voie de resync publique ne passe
  outre le coupe-circuit : la seule entrée est `M2M::get_token` (et les fonctions d'appel),
  gardée par `M2M::auto_resync_attempt`. Un verrou de source empêche toute réouverture.
- **Règle de variante** : `M2mError::CooldownUntil { .. }` dès qu'un cooldown est armé à
  l'issue d'un appel — jeton, garde d'entrée, appels, service découvert, branche « maximum
  de tentatives ». `ResyncFailed` ne reste que pour un resync ignoré après un 401 d'appel
  ou une course perdue contre une adoption. Cette règle remplace la phrase de [0.3.0] qui
  donnait `ResyncFailed` à tout resync ignoré. `M2mError::MaxResyncAttempts` n'est plus
  construite (conservée pour ne pas ajouter de rupture).

### Fixed
- `hub-client::m2m` : conclusion unique d'un resync en échec (`conclude_dead_end`), pour
  un appel applicatif comme pour un jeton. Un épisode commencé par un appel (jeton en
  cache, Hub qui refuse l'appel) journalisait un abandon muet sans armer.
- Journal : l'unique `ERROR` d'un épisode annonce la cause réelle (refusée, ignorée,
  impossible, en échec) et le délai armé ; texte identique au socle Python.
- Course adoption / récupération en vol : un échec sur des identifiants remplacés n'arme
  rien ; un cooldown déjà actif n'est pas ré-armé (plus de double strike sous concurrence).
- Un resync ignoré après un 401 d'appel ne conclut pas l'impasse (parité socle).

## [0.3.0] - 6 décembre 2026

### Fixed
- `hub-client::m2m` : impasse des identifiants M2M (jeton `401`, puis ré-inscription
  refusée `401 « Token M2M requis pour réinscrire cette application »`) — le canal
  martelait le Hub toutes les 15 s, sans état entre deux cycles. Cooldown exponentiel
  15 s → 1 800 s (paliers 15, 30, 60, 120, 300, 600, 1 200, 1 800 ; gigue de ± 20 % par
  `Clock::jitter_factor`, nulle sur `MockClock`), compteur 401 distinct des strikes 403
  mais cooldown partagé, levé au premier mint 200. `M2M::auto_resync` remplace les appels
  directs à `Registry::auto_resync` : plus aucun appelant ne contourne le coupe-circuit.
  `Registry::auto_resync` pose `last_resync_attempt` aussi sur un échec.
- `hub-client::m2m` : journal — un seul `ERROR` par épisode d'impasse (`log_dead_end`,
  observable par `M2M::dead_end_logged()`), puis `DEBUG` ; réarmé au premier mint 200.
- **Changement de variante** : une impasse réelle (resync tenté et refusé) rend
  désormais `M2mError::CooldownUntil { .. }` ; un resync ignoré rend `ResyncFailed` comme
  avant. Aucun appelant du parc ne dépendait de ces variantes.

### Added
- `M2M::adopt_shared_credentials_if_changed()` : relecture locale du fichier partagé
  (aucun réseau) ; adopte un secret différent ou une mémoire vide, lève le cooldown,
  remet les compteurs à zéro, invalide le jeton en cache. Appelée aussi au début de
  `get_token()` pendant le cooldown.
- `M2M::watch_shared_credentials(shutdown)` : veille locale toutes les 15 s, lancée par
  `register_task` après le premier jeton ; retente le mint à l'échéance du coupe-circuit
  quand le canal est indisponible. Parité avec la boucle de reconnexion du socle Python
  2.47.0.

## [0.2.0] - 3 décembre 2026

### Fixed
- `hub-client::m2m` : mint M2M refusé en `403 « Service account désactivé »` (app
  `pending` sur Hub strict, ou SA suspendu) — les credentials sont désormais
  **conservées** et aucune réinscription n'est tentée (le Hub répondait `401
  « Token M2M requis pour réinscrire cette application »` : deadlock, canal M2M
  mort même après approbation admin). Cooldown exponentiel `60·2^(n-1)` (cap
  300 s — rétablissement ≤ 5 min après une approbation différée, 1 mint / 5 min
  par app en attente) posé dès le premier refus, levé au premier mint 200.
  Nouveau `M2M::is_m2m_unavailable()` (posé sur 403/401, levé sur 200).
- `hub-client::app` : après rétablissement M2M (`wait_until_ready` →
  `(token, recovered = true)`), l'état déclaré est repoussé — `is_shared`,
  dépendances, découverte si `IS_SHARED` : il avait échoué au register parce
  que le mint était refusé.
- `hub-client::core` : `/api/health` (`hub_connected`) et `/api/health/detailed`
  (`status`, `hub.connected`) = enregistré ET canal M2M non refusé — fin du
  faux vert d'une app enregistrée dont le mint est refusé.
- `hub-client::app` : après un register réussi, `M2M::wait_until_ready` re-sonde
  le mint à cadence constante 15 s (`M2M_REPROBE_INTERVAL_S`, parité
  `hub_reconnection_loop`) jusqu'au premier 200 — rétablissement automatique
  après approbation ; mint et sleep abortés immédiatement au shutdown
  (`M2mError::Shutdown`). Parité stricte `hub_socle` (même correctif Python).

## [0.1.0] - 2026-11-15

### Fixed
- `init_logging` : whitelist des niveaux valides (`error|warn|info|debug|trace|off`,
  casse-insensible) avant construction du `EnvFilter` — un niveau invalide
  (ex. `LOG_LEVEL=INF0`) retombe sur `INFO` au lieu de produire un filtre
  silencieux (parité `_resolve_level`, review round 1).

### Added
- Workspace Cargo `HUBsocle/rust/` (membres `hub-client` + `app-skeleton`).
- `app-skeleton` : squelette d'app fine — miroir EXACT de la dialecte de
  l'app générée par INITIALISE v2 (template BACKEND_ROUTES_ITEMS /
  BACKEND_MIGRATION / App.jsx ; frontend généré : `items.map`, POST
  `{name}`, DELETE `{id}`) : CRUD `/api/items` sur table `app_items`
  (id VARCHAR(36) uuid4, `name`, owner, created_at), 4 endpoints
  owner-cloisonnés (POST / GET liste / GET {id} / DELETE),
  `require_role(USER)` partout — 401 « Token d'authentification requis »,
  403 « Rôle insuffisant. Requis: user, Actuel: <rôle> » — liste =
  tableau nu `WHERE owner = sub ORDER BY created_at DESC`, garde
  `ITEMS_MAX_NAME_LENGTH` (Config, défaut 120) → 422 « Nom trop long :
  n caractères (maximum m) » + string_too_short sur `name` vide,
  messages byte-exact (« Item introuvable », « Action réservée au
  propriétaire », « Item supprimé »), commit explicite avant réponse
  (test 2-sessions sur deux Pools indépendants), PAS de PUT ; `main.rs`
  usage piné ruling G4 (register en fond, serve immédiat, SIGTERM →
  `send(true)` + `stop_lifespan`, workers `APP_WORKERS`) ; tests miroir
  canari (`test_items.rs`) + suite de contrat backend-agnostique
  (`HUBsocle/tests/contract`, exécutable sur les deux canaris) — non
  embarqués dans l'app générée.
- `hub-client::config` : parité stricte avec `hub_socle.config` — mêmes variables
  d'environnement, mêmes valeurs par défaut, mêmes validators (chaîne vide → `None`,
  ports Hub vides → défauts) ; `app_version()` (chaîne `/app/VERSION` → `./VERSION` →
  `0.0.0`) ; URLs Hub et base de données ; IP locale détectée UDP 8.8.8.8.
- `hub-client::clock` : `HubClock` — heure du Hub maintenue par offset (point médian
  request/réponse `apply_epoch_ms`, mesures en ms), singleton `shared()`, `now_utc()`
  horodaté Hub (parité `logging_config.HubClock`).
- `hub-client::logging` : format ligne socle `<ts> | <LEVEL-8> | <name> | <msg>` avec
  ts ISO 8601 UTC millisecondes à l'heure Hub (`hub_timestamp`), subscriber `tracing`
  (`init_logging`, niveau `LOG_LEVEL`/`INFO`).
- `hub-client::registry` : register au boot — lock fichier `flock`
  (`storage/.hub_register.lock`), credentials `storage/.hub_credentials`
  3 lignes mode 0600, re-register complet si la version de l'app a changé
  (rotation M2M), override `M2M_CLIENT_ID`/`M2M_CLIENT_SECRET`, self-heal
  401/404 (resync + re-register avec cooldowns) ; 403 « SA désactivé » →
  credentials conservées + cooldown (voir [0.2.0]), push `depends.yaml`
  (no-op si absent), support bootstrap token strict (parité `hub_client.py`).
- `hub-client::auth` : `HubAuth` — JWKS fetch + cache (30 min mémoire →
  7 j disque, fallback PEM 1 h), validation RS256 + `exp` uniquement (parité :
  ni `aud` ni `iss`), rotation sur `kid` inconnu (refresh cache + retry),
  messages 401/403 Python exacts (« Token d'authentification requis »,
  « Token invalide: … », « Rôle insuffisant. Requis: X, Actuel: Y ») ;
  extracteur `HubUser` + `RoleLevel` hiérarchique typé (Viewer=1/User=2/
  Manager=3/Admin=4/Service=3, valeur invalide inconstruible) et
  `RoleGuard`/`ServiceAccountGuard` fail-closed (parité `auth.py`).
- `hub-client::m2m` : mint `client_credentials` + cache (marge 2 min,
  fallback d'expiration 28 min), 401 → resync + retry backoff `2^n`,
  403 « SA désactivé » → credentials conservées + cooldown (voir [0.2.0]),
  discovery + `call_discovered_service`, piggyback token utilisateur,
  garantie outbox via `GuaranteeSink` (parité `hub_client.py` +
  `m2m_share.py`).
- `hub-client::outbox` : table `outbox` + worker asynchrone de livraison
  garantie (poll par lot, retry backoff, purge), sink `GuaranteeSink` pour
  les écritures M2M en échec (parité `outbox.py`).
- `hub-client::database` : pool sqlx PostgreSQL (`max_connections=15`,
  `acquire_timeout=30 s`, `test_before_acquire=true`…) + runner de migrations
  SQL custom (`/app/migrations`, table `schema_migrations` **partagée** avec
  le socle, reprise des apps fork) — PAS la feature `migrate` sqlx (parité
  `database.py`).
- `hub-client::backup` : les 8 endpoints `/api/admin/backup|restore` gated
  admin — format coffre 3.0 identique (`data.json` + `files/`, ZIP +
  checksum SHA-256, restore upsert `ON CONFLICT`), compatible `hubctl vault`
  sans modification (parité `routes/backup.py`).
- `hub-client::core` + `app` : `/api/health` (7 champs dont `socle_version`
  littéral), `/api/health/detailed`, `/api/version`, `/api/config`, `/api/me`,
  routes M2M/discovery/outbox/migrations admin ; `app` assemble le routeur
  (ordre de montage socle, CORS + CatchPanic JSON) et le lifespan (register
  en fond, serve immédiat, time-sync, SIGTERM propre, workers `APP_WORKERS`),
  re-sonde M2M après register (voir [0.2.0]) — parité `routes/core.py` +
  `app.py::create_app` (hors `cert_sync`, v1).

> **Filet de parité** : la suite de contrat backend-agnostique
> `HUBsocle/tests/contract/` (cible `make test-contract`, HTTP noir contre
> les apps générées) est le filet de parité socle ↔ hub-client — **à relancer
> à chaque release socle** (matrice ci-dessus).
