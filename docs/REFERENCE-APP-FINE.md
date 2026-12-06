# RÉFÉRENCE — App fine sur socle (pattern INITIALISE v2)

> Document de référence vivant : le pattern validé en production par l'app pilote
> **`exemple-app`** et durci par le **canari `canary-socle`** (socle 2.22.5,
> commit `bdb44d9`, 2026-09-10 ; **re-créé à jour du socle 2.29.0** le 2026-10-30 —
> `APPS/canary-socle`, module `validation/` 12 checks + banc E2E
> `scripts/banc/banc_canary.py`, exit code CI). Toute nouvelle app fine doit
> respecter ce pattern. Le générateur `INITIALISE.py` (racine HUBsocle) produit
> une app conforme clé en main.

**Sources de vérité** (ne jamais modifier, uniquement lire/copier) :
- l'app pilote socle-native en production (`exemple-app`, dépôt privé)
- `HUBapp_TEMPLATE_base` — infra copiable (Makefile, scripts, ACTIONS, hub_mcp, docs, .opencode, nginx…)
- `HUBsocle/backend/tests/test_create_app.py` — pattern de tests hermétiques

---

## 1. Arborescence d'une app fine

```
mon-app/
├── VERSION                      # 0.1.0 au scaffold
├── CHANGELOG.md                 # header + [0.1.0] - date / ⚡ Création
├── hub-app.yaml                 # certificat Hub (schéma hub.poulidor/v1) — catalogue « Apps GitHub »,
│                                #   ajout par l'UI Hub ; metadata.repository à renseigner après création du dépôt GitHub
├── depends.yaml                 # dépendances inter-apps (depends_on: []) — poussé au Hub au register,
│                                #   voyage dans l'image (COPY depends.yaml /app/depends.yaml)
├── .env.example                 # identité (APP_SLUG/NAME/DESCRIPTION), ports, subnet,
│                                # APP_SOCLE_VERSION, champs métier (ex ITEMS_MAX_NAME_LENGTH)
├── docker-compose.yml           # durci (cf. §6) — additional_contexts socle, volumes slug-based,
│                                #   contexte de build = racine de l'app (les deux backends)
├── docker-compose.https.yml     # verbatim template — chargé par `make up` dès que HTTPS_ENABLED != false
├── Dockerfile.backend           # FROM poulidor/socle-api:${SOCLE_VERSION} + COPY backend/ + VERSION + depends.yaml
├── Dockerfile.frontend          # COPY --from=socle /frontend /socle/frontend AVANT npm install
├── nginx.conf / nginx-ssl.conf / security-headers.conf / Makefile / opencode.json
├── .dockerignore / .gitignore   # + ligne `socle` (symlink dev)
├── scripts/                     # update_env.py, bump_version.py, generate-ssl.sh… (jamais init_new_app.*)
├── ACTIONS/{LINUX,PYTHON,WINDOWS}/   # sans les wrappers INITIALISE.* ni leurs tests test_init_* (jamais recopiés)
├── hub_mcp/  docs/  .github/instructions/  .opencode/
├── ssl/.gitkeep                 # OBLIGATOIRE sinon Docker crée ssl/ en root:root (bind mount)
├── socle -> ../../HUBsocle      # symlink dev (os.path.relpath, gitignore)
│                                 #   NB : exemple pour une app dans APPS/ ;
│                                 #   le chemin est calculé par l'outil
│                                 #   (os.path.relpath), jamais en dur
├── backend/                     # MINCE — aucune copie du socle
│   ├── main.py                  # register_settings_extra AVANT imports de routes + create_app
│   ├── models.py                # Base = hub_socle.models_core.Base (même registry que database.Base)
│   ├── schemas.py               # Pydantic v2 (from_attributes)
│   ├── routes/{__init__,items}.py
│   ├── migrations/001_create_items.sql   # table app_items (PAS "items", cf. §2)
│   ├── pytest.ini               # verbatim template (backend Python uniquement)
│   └── tests/{conftest.py, test_items.py}
└── frontend/                    # MINCE
    ├── package.json             # "@poulidor/hub-socle": "file:../socle/frontend"
    ├── vite.config.js           # preserveSymlinks: true, proxy /api + /hub
    ├── index.html               # 3 liens /design-system/current (HUBCSS)
    ├── docker-entrypoint.sh     # verbatim template
    ├── scripts/                 # verbatim template — lint-classes.mjs (`make lint-classes`, script npm lint:classes), verify-ui.mjs
    ├── public/design-system/current/   # copié du template (HUBCSS)
    └── src/{main.jsx, App.jsx, styles/index.css}
```

**Règle** : le backend ne contient AUCUN module socle (config/database/hub_auth…) —
tout vient de l'image `poulidor/socle-api`. Le frontend ne copie aucun composant
socle — tout vient du paquet npm `@poulidor/hub-socle`.

## 2. Ordre d'init backend (socle ≥ 2.22.4 — ticket C2)

`backend/main.py` :

```python
from hub_socle import create_app, register_settings_extra

# Enregistrer les champs Settings métier AVANT d'importer les routes
# (elles capturent settings = get_settings() au niveau module).
register_settings_extra({
    "ITEMS_MAX_NAME_LENGTH": (int, 120),
})

from routes.items import router as items_router  # noqa: E402

app = create_app(routers=[items_router])
```

**Pourquoi cet ordre** : un module de route qui fait `settings = get_settings()`
au niveau module fige l'objet Settings au premier import. Si le champ métier
n'est pas encore enregistré, la capture est « stale » → `AttributeError` au
runtime. `register_settings_extra` (API publique depuis 2.22.4) doit donc être
appelé **avant** tout import de routes. Les tests `test_create_app.py::
test_register_settings_extra_before_module_capture` et
`test_stale_capture_fixed_by_early_registration` verrouillent ce contrat.

**Item démo du socle** : `create_app` monte toujours le CRUD démo
`hub_socle.routes.items` (table `items`, Integer pk, title/is_public) — avant
les routers métier. Une app qui définit son propre `/api/items` doit : nommer
sa table autrement (`app_items`) et vider le router démo **avant**
`create_app` :

```python
from hub_socle.routes.items import router as _demo_items_router

# Vider le CRUD démo du socle AVANT create_app (include_router ne monte
# alors plus rien) — robuste toutes versions FastAPI.
_demo_items_router.routes.clear()

app = create_app(routers=[items_router])
```

> ⚠️ L'ancien pattern « filtre `app.router.routes[:]` APRÈS `create_app` »
> (test `endpoint.__module__`) est un **no-op depuis fastapi 0.141 /
> starlette 1.x** (image socle-api ≥ 2.23.0) : les `include_router` y sont
> représentés par des objets `_IncludedRouter` paresseux sans attribut
> `endpoint` — le démo restait monté et **masquait le CRUD métier** (contrat
> `title` répondu à la place de `name`). Ne plus utiliser.

### Migrations SQL de l'app : auto-appliquées, pas de migration_hooks

Le socle applique **automatiquement** les migrations de l'app depuis
`/app/migrations` (fusion triée socle `090+` + app `001-08x`, table de suivi
`schema_migrations` **partagée**) : une app migrée depuis le fork retrouve ses
versions déjà appliquées — continuité sans rejeu.

- **Ne PAS passer des fichiers SQL aux `migration_hooks`** : les hooks
  tournent AVANT `init_db()` — un `ALTER TABLE` y échoue sur base neuve
  (tables non encore créées). Les fichiers `.sql` restent dans
  `backend/migrations/`, point final.
- **Seeds / migrations de données** → `lifespan_extra` : enveloppant le
  `yield`, ce lifespan tourne APRÈS `init_db()` / `apply_migrations()`, donc
  sur des tables existantes (pattern `business_lifespan` de
  exemple-app 0.17.0).
- **Tâche asyncio métier** (scheduler, worker, sync périodique) : même
  emplacement — `create_task` dans `lifespan_extra`, `cancel` + `await` au
  `finally` (patterns `business_lifespan` de exemple-app 0.5.0 et
  `hub_sync` périodique de mon-app 0.22.0).

## 3. Commits explicites en fin de handler d'écriture (socle ≥ 2.22.5)

Le teardown de la dépendance `get_db` (FastAPI ≥ 0.106) s'exécute **après**
l'envoi de la réponse : son commit intervient trop tard pour un client qui
enchaîne écriture → lecture (observé en prod sur l'app pilote 1.4.0 : POST 201 → PUT
immédiat → 404).

**Règle** : `await db.commit()` en **dernière instruction** de chaque handler
d'écriture (le teardown reste en filet). Test obligatoire dans chaque app :
le **test 2-sessions** (cf. §7) qui prouve la visibilité immédiate.

**Apps migrées depuis le fork** : auditer les handlers d'écriture — l'ancien
`get_db` fork commitait au teardown AVANT la réponse (FastAPI < 0.106), les
handlers utilisaient donc `db.flush()` sans `commit`. Portés tels quels, les
écritures deviennent invisibles avec l'override `get_db` des tests (qui ne
committe pas) : symptômes en cascade — POST puis POST-doublon renvoie 201 au
lieu de 409, DELETE puis GET renvoie 200. Corriger systématiquement
`flush()` → `commit()` (miroir exemple-app 0.17.0, 8 handlers).

**Gros métier (95+ sites flush, ex. exemple-app 0.22.0)** : la correction
site par site est disproportionnée en une passe. Stratégie proportionnée
assumée : préserver le comportement fork (commit au teardown socle) pour la
majorité des handlers, corriger **le handler porté par le canari
2-sessions** (preuve §3), faire committer l'override `get_db` des tests à la
sortie de requête, et documenter la dette §3 restante au CHANGELOG pour
généralisation progressive.

## 4. Herméticité des tests

`backend/tests/conftest.py` — l'env est positionné **AVANT tout import**
(settings évalués au 1er import), par **écrasement** (jamais `setdefault`,
sinon un env atelier — ex. `APP_SLUG=exemple-app-ws` — fuirait dans les tests) :

```python
import os, tempfile
os.environ["UPLOADS_DIR"] = tempfile.mkdtemp(prefix="app_uploads_")  # AVANT les imports
os.environ["APP_SLUG"] = "mon-app"          # écrasé, jamais setdefault
os.environ["ENABLE_DEMO_ENDPOINTS"] = "false"
os.environ["HUB_HOST"] = os.environ["HUB_INTERNAL_HOST"] = "127.0.0.1"
os.environ["HUB_API_PORT"] = os.environ["POSTGRES_PORT"] = "1"
os.environ["POSTGRES_HOST"] = "127.0.0.1"

import models                                # enregistre les modèles métier sur Base
from hub_socle.database import Base, get_db
```

- Client HTTP : `app.router.lifespan_context(app)` exécute le **vrai** lifespan
  ASGI (httpx `ASGITransport` ne l'exécute pas) — pattern `test_create_app.py`.
- Auth mockée : `patch("hub_socle.auth.hub_auth")` avec `decode_token` MagicMock.
- Le lifespan socle est conçu pour tourner en mode dégradé sans Hub ni DB
  (hosts hors-ligne 127.0.0.1:1).

## 5. Distribution front (file: + additional_contexts)

1. `package.json` : `"@poulidor/hub-socle": "file:../socle/frontend"`.
2. `vite.config.js` : **`resolve.preserveSymlinks: true`** — sans ça, les peer
   deps du socle (react, lucide-react, @tanstack/react-query) ne se résolvent
   pas depuis les node_modules de l'app hôte (build cassé : 2 react).
3. `Dockerfile.frontend` : `COPY --from=socle /frontend /socle/frontend`
   **AVANT** `npm install` (réifie la dep file: au build Docker).
4. `docker-compose.yml` (service frontend) :
   ```yaml
   additional_contexts:
     socle: ../../HUBsocle   # chemin CALCULÉ relatif au target (os.path.relpath), jamais deviné
   ```
5. Arbre providers (`main.jsx`) : `ErrorBoundary > ConfigProvider >
   AuthProvider > QueryClientProvider` — tout importé de `@poulidor/hub-socle`
   (index.js exporte ErrorBoundary/LoginPrompt/MessageBanner/queryClient…).
6. Design : liens `/design-system/current/*` (HUBCSS) dans `index.html`.
   Pas de tailwind dans l'app générée.
   La zone authentifiée de `App.jsx` suit la recette canonique HUBCSS (HOW2USE § Canonical Recipe : `hub-container` > en-tête de page > un seul `hub-toolbar` > `hub-panel hub-panel--padded`), en **classes du design system uniquement — aucun style en ligne** (le build remet les éléments nus à zéro : page déstylée) ; `make lint-classes` contrôle que chaque classe existe dans le build.
7. **Contrat CSS des composants socle (socle ≥ 2.39.0)** : les composants
   JSX du paquet émettent des classes applicatives (`message-banner*`,
   `btn`, `login-prompt`, `data-*`, m2m/tests…) qui ne sont PAS dans le
   build HUBCSS. L'app importe la feuille du socle dans `main.jsx` :

   ```js
   import '@poulidor/hub-socle/styles.css'
   ```

   (après les liens design-system de `index.html`, avant son propre
   `styles/app.css`). Historique : avant 2.39.0 ce CSS n'existait nulle
   part — la purge `715946f` du template (oct. 2026) l'avait retiré en
   supposant les composants migrés `hub-*`, jamais portée → boutons et
   bandeau de messagerie non stylés dans les apps (corrigé template
   2.39.2 + exemple-app 0.4.1 par duplication ; les vagues
   `migrate-app-template` pourront dédupliquer en important ce fichier).
8. **Plancher toolchain (docker ≥ 29 / buildx ≥ 0.37.2)** : builder le frontend
   d'une app fine exige **compose ≥ 5.7.0** — buildx ≥ 0.37.2 enforce les
   entitlements `fs.read` (CVE-2026-93325 / GHSA-gwr2-q96m-6682) sur les
   contexts `socle:` et le `dockerfile:` hors contexte, et compose ≥ 5.7.0
   (PR #14325) est la première version à accorder lui-même ces grants.
   L'installeur du parc contrôle ce plancher après install ; remède manuel :
   `apt-get install --only-upgrade docker-compose-plugin` (repo Docker).

## 6. Docker compose durci

- **Volumes** : `name: ${APP_SLUG}-postgres-data` / `${APP_SLUG}-uploads-data`
  (slug-based, jamais de nom de dossier implicite).
- **Contexte de build = racine de l'app (les deux backends)** : `build.context: .`,
  `dockerfile: Dockerfile.backend` — parité template ; `depends.yaml` (racine) voyage
  dans l'image via `COPY depends.yaml /app/depends.yaml`. En Rust les `COPY` sont
  préfixées `backend/` et le `.dockerignore` racine exclut `backend/target/`.
- **Build api** : `SOCLE_VERSION=${APP_SOCLE_VERSION:?}` (échoue si .env régressé) ;
  `Dockerfile.backend` = `FROM poulidor/socle-api:${SOCLE_VERSION}` + `COPY backend/ /app/` + `COPY VERSION /app/VERSION` + `COPY depends.yaml /app/depends.yaml`.
- **Réseau** : `subnet: ${APP_SUBNET:?}` épinglé (pool 10.50.0.0/16) — le pool
  Docker par défaut est saturé et retombe sur 192.168.16.0/20 (conflit VPN).
- **Durcissement audit #21** : `no-new-privileges`, `cap_drop: ALL`
  (`NET_BIND_SERVICE` seulement pour nginx, caps fichiers pour postgres).
- **Piège ssl/** : monter `./ssl:/app/ssl` sans `ssl/.gitkeep` → Docker crée le
  dossier en `root:root` avant le premier commit. Toujours créer `ssl/.gitkeep`.
- **`.env` AVANT compose** : les `:?` exigent un `.env` complet — les NEXT STEPS du
  générateur passent par `make sync-env && make up` (`.env` créé depuis `.env.example`,
  ports/subnet alloués, build, démarrage) puis `make health` ;
  `python3 scripts/update_env.py` (depuis `.env.example`) reste la brique manuelle,
  AVANT `docker compose config/build`.

## 7. Jeu de tests minimal d'une app fine (7 tests, miroir canari)

1. `test_health_exposes_socle_version` — health 200, `socle_version` littéral.
2. `test_create_item_visible_by_independent_session` — **2-sessions** : handler
   appelé directement avec session A (SQLite **fichier** tmp — jamais `:memory:`,
   `StaticPool` partagerait une connexion et masquerait la course), lecture
   immédiate par session B indépendante → écriture visible (preuve du commit
   explicite, miroir `test_commit_visibility.py` de l'app pilote).
3. `test_create_item_via_api_201` — POST 201 + visible en liste.
4. `test_list_items_filtered_by_owner` — cloisonnement owner == token sub.
5. `test_create_item_name_too_long_422` — garde `ITEMS_MAX_NAME_LENGTH` lue
   via `get_settings()` → 422, message contient la limite.
6. `test_get_unknown_item_404` — 404 propre « Item introuvable ».
7. `test_delete_item_then_404` — DELETE 200 puis GET 404.

## 8. Pièges connus (payés une fois, ne pas repayer)

| Piège | Symptôme | Parade |
|---|---|---|
| **Item démo du socle** (`hub_socle.models_core.Item`, table `items`, router `/api/items` monté AVANT les routers métier) | `InvalidRequestError: Table 'items' is already defined` au 1er import ; sinon CRUD métier masqué par le démo | modèle métier sur table `app_items` + router démo **vidé avant `create_app`** (`_demo_items_router.routes.clear()`) |
| `register_settings_extra` après import routes | `AttributeError` sur champ métier | ordre d'init §2 |
| Pas de commit explicite | écriture invisible juste après la réponse (404 en cascade) | §3 + test 2-sessions |
| `preserveSymlinks` absent | build vite cassé (doublon react) | §5.2 |
| `COPY --from=socle` après npm install | dep `file:../socle/frontend` introuvable au build | §5.3 |
| `additional_contexts` relatif codé en dur | build cassé si l'app n'est pas dans `POULIDOR/APPS/` | calculer `os.path.relpath` |
| Volumes sans `name:` slug-based | collisions de volumes entre apps | §6 |
| `ssl/` sans `.gitkeep` | dossier root:root créé par Docker | §6 |
| `.env` créé après compose | `:?` en erreur | `update_env.py` d'abord |
| SQLite `:memory:` dans le test 2-sessions | la course n'est jamais détectée | fichier tmp (§7.2) |
| conftest avec `setdefault` | fuite d'env atelier dans les tests | écrasement (§4) |
| Endpoint approve Hub | `POST /api/apps/{slug}/approve` **exige** `{"approve": true}` ; assignments via clé `assignments` | cf. HUB_base |
| **Volumes d'une app MIGRÉE** (noms historiques) | `APP_SLUG=monapp` ≠ volumes existants `mon-app-*` → suivre le pattern `${APP_SLUG}-*` crée des volumes **vides** au redéploiement (perte prod) | préserver les noms explicites existants dans le compose (anti-collision déjà assurée), déviation commentée |
| **APP_SLUG réel ≠ slug déduit du fork** | un fork avec `hub_app_slug` legacy (normalisation underscores→tirets) enregistre peut-être un autre slug que `APP_SLUG` | lire le slug réel : `GET /api/health` de l'app en prod AVANT d'écrire la config |
| **flush() sans commit dans les handlers fork** | écritures invisibles (teardown socle après la réponse + override de test sans commit) | auditer et corriger `flush()` → `commit()` (§3) |
| **Slugs de services M2M renommés** (suffixe `-v3`/env : `mon-app` → `mon-app-v3`) | lookup exact muet → appels M2M silencieusement inopérants | résoudre via `hub_client.resolve_service_slug()` avant chaque appel (config de base sans suffixe) + **sonde M2M réelle dans le conteneur** avant clôture |
| **Mocks de tests métier fork** (`patch("services.x.hub_client")` locaux) | `resolve_service_slug` absent du mock → `TypeError: object MagicMock can't be used in 'await'` en masse | chaque mock local : `resolve_service_slug = AsyncMock(return_value=None)` ; slugs assertés via les **constantes du module**, jamais en littéral |
| **`USER appuser` du socle persiste dans les layers** | le `RUN chown` de l'app tourne en appuser : échec silencieux (`\|\| true`) → `/app/storage` copié du contexte reste root → `Permission denied` sur credentials/JWKS au boot (exemple-app 0.5.1) | `USER root` autour du chown, retour `USER appuser` après |
| **Seeds de tests : `flush` sans commit** | sessions indépendantes (SQLite fichier) : la donnée seedée est invisible des sessions API → 404 en cascade (fork : StaticPool `:memory:` partageait la connexion) | `flush` → `commit` dans les fixtures de seed |
| **Instance `hub_client` réelle dans les tests** | les modules avec `from hub_socle.hub_client import hub_client` gardent la référence **instance** : le patch du module ne les atteint pas → register/token réels pendant les tests (exemple-app 0.22.0) | capturer l'instance au chargement du conftest (`_REAL = _module.hub_client` AVANT tout patch), muter ses méthodes (AsyncMock) avec sauvegarde/restauration `_credentials` inclus |
| **Champs Settings classés « morts » à tort** | un usage runtime `settings.X` dans un module évalué au niveau module → 500 `AttributeError: Settings has no attribute` (exemple-app `M2M_*TIMEOUT` : agrégation d'un endpoint lent) | verdict « mort » = grep des usages runtime `settings.X` sur TOUT le backend, pas seulement les imports ; champs vivants → `register_settings_extra` |
| **Helper app-side avec `async_session_maker` autonome** | pointe la DB settings → cassé dans les tests (ConnectError 127.0.0.1:1) et masque l'override `get_db` (exemple-app `service_slugs`) | passer la session de requête en paramètre (`get_service_slugs(db)`, `resolve_service_slug(db, ...)`) |
| **`make test-docker` avec `-n auto`** | OOM 512 Mo du conteneur → exit 137 (exemple-app 0.5.1) | `XDIST_DOCKER_WORKERS ?= 2` dans le Makefile de l'app |
| **Bump socle sans `scripts/sync_version.py`** | `hub_socle/__version.py` (incrusté par `hubctl socle build`) reste en retard → l'app affiche un `socle_version` faux (2.30.2→2.30.4 payés) | `python3 scripts/sync_version.py` APRÈS chaque bump VERSION du socle, AVANT le build image |
| **Volumes d'une app MIGRÉE** (noms historiques) | `APP_SLUG=monapp` ≠ volumes existants `mon-app-*` → suivre le pattern `${APP_SLUG}-*` crée des volumes **vides** au redéploiement (perte prod) | préserver les noms explicites existants dans le compose (anti-collision déjà assurée), déviation commentée |
| **APP_SLUG réel ≠ slug déduit du fork** | un fork avec `hub_app_slug` legacy (normalisation underscores→tirets) enregistre peut-être un autre slug que `APP_SLUG` | lire le slug réel : `GET /api/health` de l'app en prod AVANT d'écrire la config |
| **flush() sans commit dans les handlers fork** | écritures invisibles (teardown socle après la réponse + override de test sans commit) | auditer et corriger `flush()` → `commit()` (§3) |
| **Slugs de services M2M renommés** (suffixe `-v3`/env : `mon-app` → `mon-app-v3`) | lookup exact muet → appels M2M silencieusement inopérants | résoudre via `hub_client.resolve_service_slug()` avant chaque appel (config de base sans suffixe) + **sonde M2M réelle dans le conteneur** avant clôture |
| **Mocks de tests métier fork** (`patch("services.x.hub_client")` locaux) | `resolve_service_slug` absent du mock → `TypeError: object MagicMock can't be used in 'await'` en masse | chaque mock local : `resolve_service_slug = AsyncMock(return_value=None)` ; slugs assertés via les **constantes du module**, jamais en littéral |
| **Ports v2 hors pool d'allocation du Hub** (API 9000-9499, frontend 4200-4699 par pas de 2 — `HUB_base/hub/app/config.py`) | `make sync-env` → HTTP 409 « conflit d'allocation : ports pris ou divergents », aucune écriture du `.env` — l'app ne démarre pas (template ≥ 2.40.4 réconcilie les ports du `.env` auprès du Hub) | les plages de détection du v2 vivent dans le pool (`API_PORT_RANGE` / `FRONT_PORT_RANGE`) ; un `--api-port`/`--frontend-port` explicite doit y rester aussi (labo 03/12/2026) |
| **Port frontend impair** (sweep port par port, ou `--frontend-port` impair) | `make sync-env` → HTTP 409 `PortAllocationConflict` (« port frontend souhaité impair — attribution par pas de 2, frontend+1 réservé au HTTPS ») ; exige aussi HTTPS = P+1 ≤ 4699 | le sweep frontend du v2 va au pas de 2 sur des candidats pairs ≤ 4698 (`find_free_port`, `block=2`) — parité allocateur Hub ; un `--frontend-port` explicite doit être pair et ≤ 4698 ; les ports des apps voisines sont lus dans `.env` ET `.env.example` (P+1 réservé si le HTTPS n'y est pas déclaré) |

## 9. Variante Rust (`--backend rust`)

Depuis INITIALISE v2, le générateur produit **deux backends** — `python`
(défaut, socle FastAPI) et `rust` (crate axum consommant la crate
`hub-client`, miroir `HUBsocle/rust/app-skeleton`). Génération — point
d'entrée recommandé, depuis la racine POULIDOR (git init + commit 0.1.0,
ports détectés libres dans le pool d'allocation du Hub) :

```bash
bash scripts/create_app.sh mon-outil --backend rust [--name "Mon Outil"]
```

Équivalent direct (sans le routeur du méta-repo) :

```bash
python HUBsocle/INITIALISE.py --name "Mon Outil" --slug mon-outil \
    --backend rust --target ../APPS/mon-outil
```

Puis `make sync-env && make up` puis `make health` (les NEXT STEPS affichés
en fin de génération).

### Ce qui est identique au backend Python

- **Manifestes Hub** (racine, les deux backends) : `hub-app.yaml` (schéma
  `hub.poulidor/v1` — catalogue « Apps GitHub » / ajout par l'UI Hub ;
  `metadata.repository` à renseigner après création du dépôt GitHub) et
  `depends.yaml` (dépendances inter-apps, embarqué dans l'image :
  contexte de build = racine, `COPY depends.yaml /app/depends.yaml`).
- **Infra** : compose durci (audit #21), nginx, scripts, `ACTIONS/`,
  `hub_mcp/`, `.opencode/` — copiés tels quels (jamais les wrappers
  `INITIALISE.*` ni `init_new_app.*`, ni les tests du template `test_init_*`
  qui importent `INITIALISE` — orphelins : ils cassaient la collecte de tout
  `pytest` lancé à la racine de l'app) ; postgres et migrations SQL
  identiques (même format, auto-appliquées, table `schema_migrations`
  partagée avec le socle).
- **Frontend** : React strictement identique (`@poulidor/hub-socle` + HUBCSS,
  AuthContext, SSE via proxy `/hub/`) — le backend Rust est un resource
  server JWKS, aucun flux d'auth réécrit.
- **Contrat Hub** (crate `hub-client`, parité stricte `hub_socle` ; versions
  appariées dans la matrice de compatibilité) :
  register (lock fichier flock, credentials 0600, self-heal 401/404, 403
  « SA désactivé » → credentials conservées + cooldown (plafond 300 s) +
  re-sonde M2M (cadence 15 s) jusqu'au premier 200, puis re-poussée de
  l'état déclaré (is_shared, dépendances, découverte) ; impasse des
  identifiants M2M orphelins (jeton 401 puis ré-inscription refusée) →
  coupe-circuit : cooldown 15 s → 1 800 s (paliers croissants, gigue
  ± 20 %), levé au premier jeton 200, un seul `ERROR` par épisode puis
  `DEBUG` ; un fichier d'identifiants corrigé est adopté localement en
  15 s, quel que soit le palier ;
  bootstrap token strict, push `depends.yaml` — no-op si absent), validation
  JWT RS256 + `exp` avec les messages 401/403 Python exacts, M2M (mint +
  cache, discovery, piggyback), outbox (worker livraison garantie),
  backup/restore **format coffre identique** (`data.json` + `files/`, upsert
  `ON CONFLICT`) — `hubctl vault` couvre une app Rust sans modification.
- **Distribution** : la crate `hub-client` est EMBARQUÉE
  (`backend/hub-client/`, dependency path + `Cargo.lock` committé, build
  reproductible) — pas d'image base Rust partagée ; `Dockerfile.backend`
  multi-stage (`rust:1-slim` builder → `bookworm-slim` runtime, binaire
  strippé, healthcheck, limite 512 Mo), contexte de build = racine de l'app
  (parité template : `COPY` préfixées `backend/`, `depends.yaml` embarqué ;
  le `.dockerignore` racine exclut `backend/target/`) ; Makefile identique, patché backend
  (`make sync-env` appelle `scripts/sync_hub_client.py` qui aligne
  `APP_HUB_CLIENT_VERSION` sur la crate embarquée) ; `.env` spécifiques :
  `BACKEND_KIND=rust`, `APP_HUB_CLIENT_VERSION`, `APP_SOCLE_TARGET`.
- **Tests** : `make test` → `cargo test` (miroir `HUBsocle/rust/app-skeleton` ;
  l'image runtime ne contient pas de toolchain de test — pas de pytest
  Docker, pas de couverture v1).

### Différences et limites v1

- **Arbre backend** : une crate (`Cargo.toml`, `src/`, `migrations/`,
  `hub-client/`) — ni `main.py`, ni `pytest.ini`, ni `tests/` Python ; pas
  de `.dockerignore` dans `backend/` (contexte de build = racine).
- **Pas de `cert_sync`** : la boucle `hub_socle.cert_sync` du socle Python
  n'a pas d'équivalent Rust (lifespan : register en fond, re-sonde M2M après
  register, time-sync, outbox).
- **Pas de runner de validation canari** : le module `validation/` du canari
  (20 checks + banc E2E) n'existe pas côté Rust — la vérification passe par
  la suite de contrat (ci-dessous) et `verify-feature`.
- **CRUD démo divergent** : le squelette Rust porte la garde métier
  `ITEMS_MAX_NAME_LENGTH` (Config extra, défaut 120 → 422) **absente du
  router démo `hub_socle.routes.items`** (socle Python, contrat
  PaginatedResponse) — les deux « dialectes » items coexistent, la suite de
  contrat les détecte (skips à message actionnable, jamais de faux verts).

### Filet de parité : suite de contrat + matrice

La suite backend-agnostique `HUBsocle/tests/contract/` vise les **apps
générées / squelettes** (HTTP noir), pas la lib socle. Usage :

```bash
cd HUBsocle
export CONTRACT_BASE_URL=http://localhost:46901   # app cible
export CONTRACT_ADMIN_TOKEN=<jeton admin Hub>     # CONTRACT_USER_TOKEN optionnel (tests 403)
make test-contract
```

Sans env, la cible skippe gracieusement (exit 0 + procédure d'acquisition
des jetons affichée). Alignement socle ↔ hub-client : matrice de
compatibilité `HUBsocle/rust/CHANGELOG.md`, tenue à jour à chaque release —
**relancer la suite de contrat à chaque release socle**. La mise à
jour d'une app Rust ne passe pas par `migrate-app-to-socle` (exclusion
non-Python conservée) mais par `scripts/sync_hub_client.py` + matrice.
