# CHANGELOG — HUBsocle

Toutes les évolutions du socle applicatif POULIDOR.
Format Keep a Changelog, versioning SemVer. VERSION = source de vérité.

## [2.22.0] - 2026-09-09

### Added
- Création du socle : extraction de HUBapp_TEMPLATE_base 2.21.x.
- Factory backend `create_app()` (routers/middlewares/lifespan/migration hooks métier).
- Paquet frontend `@poulidor/hub-socle`.
- Images de base `poulidor/socle-api`, `poulidor/socle-web`.
- Pipeline offline-first : `hubctl socle build` / `hubctl socle status`.
- Compatibilité : HUB_base >= 3.50.3 (testé).
