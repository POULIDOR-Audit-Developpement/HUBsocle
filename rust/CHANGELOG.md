# CHANGELOG — HUBsocle rust (workspace)

Évolutions de la variante Rust du socle (crate `hub-client`, puis squelette
`app-skeleton`). Format Keep a Changelog, versioning SemVer.
`rust/VERSION` = source de vérité.

Matrice de compatibilité (socle Python ↔ hub-client Rust) :

| socle | hub-client |
|---|---|
| socle 2.36.x | hub-client 0.1.0 |

## [0.1.0] - 2026-11-15

### Fixed
- **Dialecte items = app générée (fix « s.map is not a function »)** :
  `app-skeleton` réaligné sur le template INITIALISE v2 (BACKEND_ROUTES_ITEMS /
  BACKEND_MIGRATION) — table `app_items` (id uuid4, name, owner, created_at),
  require_role(USER) sur 4 handlers, liste = tableau nu cloisonné owner
  (created_at DESC), 422 « Nom trop long : n caractères (maximum m) » +
  string_too_short sur name vide, messages byte-exact (« Item introuvable »,
  « Action réservée au propriétaire », « Item supprimé »), PAS de PUT ; le
  frontend généré (App.jsx : items.map, POST {name}, DELETE {id}) consomme
  exactement ce contrat.
- `init_logging` : whitelist des niveaux valides (`error|warn|info|debug|trace|off`,
  casse-insensible) avant construction du `EnvFilter` — un niveau invalide
  (ex. `LOG_LEVEL=INF0`) retombe sur `INFO` au lieu de produire un filtre
  silencieux (parité `_resolve_level`, review round 1).

### Added
- Workspace Cargo `HUBsocle/rust/` (membres `hub-client` + `app-skeleton`).
- `app-skeleton` : squelette d'app fine (miroir canari `canary-socle`) —
  CRUD `/api/items` démo sur table `items` (miroir `models_core.Item`) :
  list paginé (`page>=1`, `per_page` 1..=100, défaut 20) avec visibilité
  anon=publics / auth=publics+siens / admin=tout, POST 201 gated
  `require_role(USER)` avec garde `ITEMS_MAX_NAME_LENGTH` (Config, défaut
  120) → 422, GET `{id}` 404 propre, PUT/DELETE owner|admin (DELETE → 200
  `{message}` puis 404) ; `main.rs` usage piné ruling G4 (register en fond,
  serve immédiat, SIGTERM → `send(true)` + `stop_lifespan`, workers
  `APP_WORKERS`) ; 7 tests miroir canari (`test_items.rs`, dont le
  2-sessions sur deux Pools indépendants).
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
  401/403/404 (resync + re-register avec cooldowns), push `depends.yaml`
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
  en fond, serve immédiat, time-sync, SIGTERM propre, workers `APP_WORKERS`)
  — parité `routes/core.py` + `app.py::create_app` (hors `cert_sync`, v1).

> **Filet de parité** : la suite de contrat backend-agnostique
> `HUBsocle/tests/contract/` (cible `make test-contract`, HTTP noir contre
> les apps générées) est le filet de parité socle ↔ hub-client — **à relancer
> à chaque release socle** (matrice ci-dessus).
