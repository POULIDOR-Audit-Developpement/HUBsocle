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
