# CHANGELOG — HUBsocle

Toutes les évolutions du socle applicatif POULIDOR.
Format Keep a Changelog, versioning SemVer. VERSION = source de vérité.

## [2.25.2] - 4 octobre 2026

### ⚡ Logging horodaté à l'heure du Hub dans le socle

- **`hub_socle/logging_config.py`** (nouveau) : `setup_logging()` (root +
  loggers uvicorn, format parc `2026-10-04T12:34:56.789Z | LEVEL | logger |
  message`, ISO 8601 UTC règle n°10), `HubClock` (offset heure hub − heure
  locale, `apply_epoch_ms` au point médian, fallback UTC local),
  `HubTimeFormatter`. Niveau via `LOG_LEVEL` (défaut INFO). Idempotent.
- **`hub_client.sync_hub_time()`** : synchro `GET /api/system/time`
  (`epoch_ms`, public) — INFO au premier succès, DEBUG ensuite, WARNING en
  échec (offset conservé).
- **`create_app(setup_logging=True)`** (nouveau paramètre) : configure le
  logging horodaté pour toute l'app consommatrice ; opt-out explicite via
  `setup_logging=False`. Sync immédiate en lifespan après register +
  boucle de fond `hub_time_sync_loop` (`HUB_TIME_SYNC_INTERVAL`, défaut
  300 s, tâche annulée au shutdown).
- **`config.py`** : `HUB_TIME_SYNC_INTERVAL: int = 300`.
- **Tests** : `tests/test_logging_config.py` (14 tests — clock, format,
  setup, create_app défaut/opt-out, sync mockée). Suite complète :
  246 passed.

## [2.25.1] - 17 septembre 2026

### ⚡ Documentation — refonte du README

- **Réécrit** : le README (9 lignes) devient une porte d'entrée complète — socle backend
  `hub-socle` (factory `create_app`, hub_client, outbox, hub_transfert), frontend
  `@poulidor/hub-socle` (exports réels), images `poulidor/socle-api`/`socle-web`, place
  dans le parc (Mermaid), build offline (`hubctl socle build`), drift `APP_SOCLE_VERSION`,
  CI (`test.yml`, `publish.yml`), tests backend, versionnage.
- Exemple d'import npm corrigé (entrée principale `@poulidor/hub-socle`, pas `/context`).

## [2.25.0] - 13 septembre 2026

### ⚡ Ajouté : catalogue M2M — exclusions par préfixes + description multipart

- **`EXCLUDED_PREFIXES`** (module `m2m_catalog`) : les routes sous un préfixe
  exclu (défaut : `/api/admin`, `/api/dispatch/admin`) sortent du catalogue
  M2M — match par segment complet (`/api/admin/x` exclu, `/api/administrator`
  préservé). `EXCLUDED_PATHS` reste en match exact (inchangé).
- **`_extract_request_body` multipart** : les endpoints `multipart/form-data`
  (upload de fichiers) sont désormais décrits dans le catalogue —
  `content_type: "multipart/form-data"` + liste des `fields` (type `binary`
  pour les fichiers). Forme de retour étendue avec le champ `fields`
  (`None` pour JSON — inchangé fonctionnellement pour JSON).
- Tests : exclusion par préfixe (pseudo-préfixe non masqué), multipart,
  non-régression JSON.

## [2.24.0] - 13 septembre 2026

### ⚡ Ajouté : socle — hub_transfert opt-in + M2M binaire (miroir template)

- **Module `hub_transfert` (opt-in)** : client du service partagé `exemple-app` —
  `upload_file` (push flux + upload chunké au-dessus de 50 Mo), `download_file`
  (streaming), `list_flux`, `transfer_status`, `wait_transfer`. Désactivé par
  défaut (`HUB_TRANSFERT_ENABLED=false`), erreurs `HubTransfertError`/`HubTransfertDisabledError`.
- **`call_discovered_service` : support binaire** — nouveaux paramètres keyword-only
  `timeout` (défaut 30 s, inchangé) et `response_format` (`json`|`bytes`|`stream` —
  le mode `stream` retourne la Response httpx avec corps chargé en mémoire ;
  pour les très gros fichiers, utiliser `hub_transfert.download_file` qui streame
  réellement — défaut `json` = comportement antérieur). Outbox désactivée en modes
  binaires (JSON-only).
- Tests : `backend/tests/test_hub_transfert.py`, `backend/tests/test_hub_client_binary.py`.

## [2.23.4] - 14 septembre 2026

### ⚡ Corrigé : restore — colonnes jsonb/json rejetées par asyncpg

- `_import_table_data` passait aux requêtes les dict/list reconstruits par
  `_deserialize_value` (contenu JSON des colonnes jsonb) : asyncpg exige une
  **chaîne JSON** pour ces types → DataError
  « invalid input for query argument $N: {} » → ligne rejetée,
  « importés: 0 » rapporté en succès par le restore.
- **Corrigé** : nouvelle `_normalize_db_value()` (dict/list → `json.dumps`,
  scalaires inchangés) branchée sur chaque valeur importée.
- **Tests** : `backend/tests/test_backup_jsonb_values.py` — 7 tests
  (dict/list/`{}` sérialisés, scalaires/datetimes/Decimal/bytes inchangés,
  wiring `_import_table_data` vérifié par capture des params driver) ;
  suite complète **203 passed**.
- Détecté en conditions réelles par les tests de transfert des bancs
  (2026-09-13) sur `exemple-app`, `exemple-app`, `exemple-app`.

## [2.23.3] - 12 septembre 2026

### ⚡ Corrigé : discovery hub_data en 500 sur les 3 endpoints

- `/api/hub/data/tables`, `/columns` et `/values` utilisaient
  `async with get_db()` — or `get_db()` est une **dépendance FastAPI**
  (async generator `yield session`), pas un context manager async :
  `TypeError: 'async_generator' object does not support the asynchronous
  context manager protocol` → 500 systématique, après la garde admin
  (les dépendances sont résolues avant le handler, d'où 500 et non 403).
- **Corrigé** : session injectée via `db: AsyncSession = Depends(get_db)`
  (pattern des autres routes : backup.py, items.py) et introspection via
  `await conn.run_sync(...)` sur la Connection SQLAlchemy (le raw DBAPI
  connection n'expose pas `run_sync`).
- Détecté en conditions réelles par le socle-check du Hub (contrôle
  discovery, v3.53.0) sur l'app `controle-socle`.
- **Tests** : `backend/tests/test_hub_data.py` — 5 tests (tables, flux
  complet tables→columns→values, garde 403 non-admin, 404 table inconnue,
  400 identifiant SQL invalide) ; suite complète **196 passed**.

---

## [2.23.2] - 10 septembre 2026

### ⚡ Vague de fixes issue de la campagne de banc (24✅/0❌/4⚠️)

- **Corrigé (AN-3)** : `IS_SHARED` est désormais propagé au Hub à CHAQUE register
  réussi (y compris credentials en cache) via `_sync_state_to_hub()` —
  précédemment le flag n'était envoyé qu'au premier enregistrement.
- **Corrigé** : deadlock flock ré-entrant dans le cascade 403 de
  `get_m2m_token` (register dans un register — event loop figée).
- **Corrigé (AN-4)** : liste backups triée `created_at` desc, metadata relues
  du data.json (created_by/checksum/includes_files cohérents), ZIP illisible
  → dégradé au lieu de 500.
- **Corrigé (AN-5)** : `/api/health/detailed` reflète le `discovered_count`
  LIVE (plus la valeur figée au démarrage ; fallback sur le state + WARNING).
- **Corrigé (AN-7)** : restore — les erreurs nested par table sont agrégées
  et surfacées dans la réponse (log WARNING + `errors_detail`), sémantique
  200/continue conservée.
- **Corrigé** : template INITIALISE v2 — erreurs front formatées
  (`formatApiError`) au lieu de `[object Object]`.
- **Tests** : conftest hermétique (la suite ne parle plus au vrai Hub du LAN)
  — 191 tests.

## [2.23.1] - 10 septembre 2026

### ⚡ INITIALISE v2 — 2 fixes attrapés par le test réel de génération

- **Corrigé** : imports nommés pour ErrorBoundary/LoginPrompt/MessageBanner
  dans le frontend généré — les imports par défaut cassaient `npm run build`
  (`index.js` exporte en named).
- **Corrigé** : retrait des routes démo AVANT `create_app` — le filtre
  post-create était no-op sur fastapi ≥0.141 (`_IncludedRouter`) et masquait
  le CRUD métier `/api/items` au runtime (le test réel de génération a
  remplacé le smoke initial comme filet).
- **Tests** : 188 + validation réelle régénérée.

## [2.23.0] - 10 septembre 2026

### ⚡ INITIALISE v2 — générateur d'apps fines (phase 3)

- **Ajouté** : `HUBsocle/INITIALISE.py` — génère une app fine nouvelle en une
  commande (pattern canari/pilote embarqué) : backend `create_app()` avec
  `register_settings_extra` **avant** l'import des routes, CRUD d'exemple avec
  **commits explicites**, migration 001, tests hermétiques (2-sessions),
  frontend `@poulidor/hub-socle` (`file:` + `additional_contexts` calculé),
  compose durci volumes slug-based, `.env`/`.env.example` identité +
  `APP_SOCLE_VERSION`, git init + commit 0.1.0, next steps affichés.
- **Ajouté** : auto-détection ports libres (réserve front+1 pour HTTPS, ports
  déclarés des APPS/* exclus) et subnet libre ; `--template-root`,
  `--target`, `--no-symlink`.
- **Ajouté** : `docs/REFERENCE-APP-FINE.md` — documentation vivante du pattern
  (référence INITIALISE v2).
- **Corrigé** : assemblage `.gitignore` après copie infra (le symlink dev
  `socle` n'est jamais commité).

## [2.22.5] - 10 septembre 2026

### ⚡ Ticket get_db — commit explicite en fin des handlers d'écriture

- **Corrigé** : race de visibilité pour les clients automatisés — `get_db`
  commite en teardown (après envoi de la réponse) ; un client enchaînant
  écriture→lecture plus vite que le commit lisait l'état pré-commit (observé
  en prod : session d'upload créée puis « inexistante » au chunk suivant).
- **Modifié** : `await db.commit()` en fin de chaque handler mutateur du socle
  (preferences PUT + lazy-create GET, items POST/PUT/DELETE, test_data) —
  point de commit unique avant réponse, atomicité préservée.
- **Documenté** : convention dans la docstring `get_db` (le teardown reste en
  filet de sécurité, double commit no-op). Handlers sans mutation db injectée
  vérifiés (backup commite dans restore, outbox service commite en interne).
- **Tests** : visibilité 2-sessions indépendantes sur handlers réels (SQLite
  fichier) — 182 tests.

## [2.22.4] - 10 septembre 2026

### ⚡ register_settings_extra public — enregistrement avant l'import des routes

- **Ajouté** : `hub_socle.register_settings_extra({...})` public et ré-entrant :
  l'app enregistre ses champs Settings **avant d'importer ses modules métier**
  qui capturent `settings = get_settings()` au niveau module (sinon l'instance
  capturée manque les champs — AttributeError à l'exécution, constaté sur le
  pilote en atelier).
- **Modifié** : `create_app(settings_extra=...)` réutilise ce mécanisme unique
  (idempotent) — comportement des appelants existants inchangé. 179 tests.

## [2.22.3] - 9 septembre 2026

### ⚡ Ticket C2 — settings_extra lit l'env et le .env

- **Corrigé** : `create_app(settings_extra={"NAME": (type, defaut)})` enregistre
  désormais les champs via `FieldInfo` + `model_rebuild(force=True)`
  (`pydantic.fields.FieldInfo` — l'import top-level n'existe plus en 2.12) :
  les valeurs d'environnement **et du `.env`** alimentent les champs dynamiques
  (avant : défauts silencieux — prouvé pendant le pilote).
- **Note** : une instance Settings capturée avant l'enregistrement (module-level)
  lève désormais `AttributeError` explicite sur un champ extra au lieu de rendre
  un défaut silencieux — aucun appelant socle concerné.

## [2.22.2] - 9 septembre 2026

### ⚡ Fix CI de publication GHCR

- **Corrigé** : tags GHCR en minuscules (`ghcr.io/poulidor-audit-developpement/...`)
  — `github.repository_owner` contient des majuscules, GHCR refuse (`repository
  name must be lowercase`), le run `publish` de `v2.22.1` a échoué.
- Contenu socle identique à 2.22.1 (fix CI uniquement).

## [2.22.1] - 9 septembre 2026

### ⚡ services_overrides storage câblé (promesse §5.2 de la spec socle)

- **Corrigé** : `create_app(services_overrides={"storage": impl})` remplace
  désormais réellement `hub_socle.storage.storage_manager` (setattr module +
  registre `services.py`) — le paramètre était absent de la factory et le
  registre orphelin.
- **Modifié** : `routes/backup.py` résout `storage_manager` à l'appel via un
  proxy lazy — les 8 sites d'usage inchangés, l'implémentation injectée est
  servie (cas d'usage : storage custom exemple-app, upload chunké/zip).
- **Tests** : 4 nouveaux (injection, registre, route backup bout-en-bout sur
  `/api/admin/backup/estimate`, défaut préservé) — suite 175/0.

## [2.22.0] - 2026-09-09

### Added
- Création du socle : extraction de HUBapp_TEMPLATE_base 2.21.x.
- Factory backend `create_app()` (routers/middlewares/lifespan/migration hooks métier).
- Paquet frontend `@poulidor/hub-socle`.
- Images de base `poulidor/socle-api`, `poulidor/socle-web`.
- Pipeline offline-first : `hubctl socle build` / `hubctl socle status`.
- Compatibilité : HUB_base >= 3.50.3 (testé).
