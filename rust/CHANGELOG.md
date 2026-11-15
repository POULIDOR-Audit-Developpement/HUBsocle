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
- Workspace Cargo `HUBsocle/rust/` (membre `hub-client` ; `app-skeleton` suivi en Task 10).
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
