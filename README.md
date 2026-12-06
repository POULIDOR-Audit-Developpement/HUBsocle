# HUBsocle — Socle versionné des applications POULIDOR

![version](https://img.shields.io/badge/version-2.40.2-blue)

Code de base **mutualisé et versionné** des apps du parc : au lieu de forker
indéfiniment le template, les applications s'appuient sur un socle commun — paquet pip
`hub-socle` côté backend, paquet npm `@poulidor/hub-socle` côté frontend, et des images
Docker de base construites en local. Chaque app déclare la version de socle qu'elle
utilise ; `hubctl` surveille le drift de la flotte.

**Stack :** FastAPI + SQLAlchemy 2 async (pip) · React 18 + TanStack Query (npm) ·
Images `python:3.11-slim` / `nginx:alpine` durci

---

## Ce que contient le socle

### Backend — paquet pip `hub-socle` (`backend/`)

- **Factory `create_app()`** : une app FastAPI complète en quelques lignes (CORS,
  routes core, docs, gestion d'erreurs, lifespan).
- **Auth Hub intégrée** (`auth.py`) : vérification JWT/JWKS, rôles Viewer → Admin.
- **Client Hub résilient** (`hub_client.py`) : auth M2M avec self-heal des credentials,
  appels inter-apps, `call_discovered_service` (réponses `json | bytes | stream`).
- **Modules transverses** : outbox (livraison garantie), `hub_transfert` opt-in
  (upload chunké / download streaming), catalogue M2M, storage, cert_sync, migrations SQL.
- **Routes prêtes à l'emploi** : core, docs, backup/restore, hub_data, items CRUD,
  M2M, préférences utilisateur.

### Frontend — paquet npm `@poulidor/hub-socle` (`frontend/`)

Source JS servie tel quel (pas de build) : `AuthProvider`/`useAuth`, `ConfigProvider`,
`queryClient` + `useApiQuery`/`useApiMutation`, `formatApiError`, et composants
`MessageBanner`, `MessageArchive`, `LoginPrompt`, `ErrorBoundary`, `DataTable`, `Header`,
`TokenCard`…

### Images de base (`images/`)

| Image | Base | Rôle |
|---|---|---|
| `poulidor/socle-api` | python:3.11-slim (multi-stage, wheel hub-socle) | API d'une app |
| `poulidor/socle-web` | nginx:alpine non-root + SSL | Frontend d'une app |

## Place dans le parc

```mermaid
flowchart LR
    SOCLE["HUBsocle"] -->|"hubctl socle build"| IMG["poulidor/socle-api<br/>poulidor/socle-web"]
    IMG -->|"FROM<br/>APP_SOCLE_VERSION"| APP["Applications fines<br/>(INITIALISE v2)"]
    APP -->|"JWT · M2M"| HUB["Hub (HUB_base)"]
    TEMPLATE["HUBapp_TEMPLATE_base"] -.->|"apps existantes<br/>(forks)"| APP
```

- Les **apps existantes** restent des forks de
  [`HUBapp-template`](https://github.com/poulidor-hub/HUBapp-template)
  ; les nouvelles apps naîtront « fines » via `INITIALISE.py` v2.
- Une app déclare sa version via `APP_SOCLE_VERSION` dans son `.env`
  (`FROM poulidor/socle-api:${APP_SOCLE_VERSION}` dans son Dockerfile).
- `./hubctl socle status` affiche la version de socle de chaque app et signale le drift
  ; `./hubctl socle build [--force]` reconstruit les images **en local, offline-first,
  aucun registre requis** (cf. [Hubctl](https://github.com/poulidor-hub/hubctl)).

## Démarrage

### Build des images (sur station)

```bash
./hubctl socle build           # construit socle-api + socle-web taguées <VERSION>
./hubctl socle build --force   # sans cache
```

### Tests backend

```bash
pip install -e backend[dev]
cd backend && python -m pytest -q     # 28 fichiers de tests
```

### Tests Rust

```bash
make rust-check     # rustfmt, clippy (-D warnings) puis tests du workspace rust/
```

### Utiliser le socle dans une app (frontend)

```js
import { AuthProvider, useApiQuery, MessageBanner } from '@poulidor/hub-socle';
```

## Mise à jour

Le socle est consommé par les déploiements via le méta-repo
[POULIDOR](https://github.com/poulidor-hub/POULIDOR) (sous-module) : la mise à jour
d'un déploiement passe par sa racine —

```bash
git fetch upstream
git merge --ff-only upstream/main
git submodule update --init --recursive
```

— ce dépôt public étant en lecture seule pour les clients (GitHub le garantit).

## CI

- **`test.yml`** (push/PR sur `main`) : pytest backend, job `rust` (rustfmt, clippy
  sous `-D warnings`, tests du workspace), build des deux images Docker,
  vérification de cohérence des versions (`frontend/package.json` == `VERSION`).
- **`publish.yml`** (tags `v*`) : publication `ghcr.io` (socle-api, socle-web) + wheel
  attachée à la GitHub Release.

## Versionnage

`VERSION` fait foi (actuellement 2.40.1), synchronisée vers `hub_socle/__version.py` et
`frontend/package.json` par `scripts/sync_version.py` (job CI `version-sync`).
Historique : [`CHANGELOG.md`](CHANGELOG.md).

## Pour aller plus loin

- [`docs/REFERENCE-APP-FINE.md`](docs/REFERENCE-APP-FINE.md) — anatomie d'une app « fine »
- [`INITIALISE.py`](INITIALISE.py) — générateur d'app à partir du socle
- Spec d'origine : (voir la documentation interne du parc, non publiée)

## Suite de contrat backend-agnostique (`make test-contract`)

`tests/contract/` est une suite **HTTP noir** qui prouve la parité d'API entre le
socle Python et la variante Rust (`--backend rust`) : mêmes shapes, mêmes messages,
mêmes codes HTTP contre N'IMPORTE QUELLE app fine sur socle (canari Python ou canari
Rust). Elle s'exécute depuis la racine HUBsocle :

```bash
export CONTRACT_BASE_URL=http://localhost:46901     # app cible (canary-rust)
export CONTRACT_ADMIN_TOKEN=<jeton Hub, rôle admin SUR l'app cible>
export CONTRACT_USER_TOKEN=<jeton sans rôle, optionnel — tests 403>
make test-contract
```

Acquisition du jeton : `POST /api/auth/token` (grant_type=password) sur le Hub, puis
assignation du rôle applicatif (`POST /api/users/{id}/apps`, pattern banc
`APPS/canary-socle/scripts/banc/`). Sans ces variables, la cible **skip
gracieusement** avec la procédure actionnable. Groupes : `core` (health/version/
config/me/outbox), `authz` (401/403/rôles), `backup` (estimate → backup → download →
restore round-trip → list → delete), `items` (détection du dialecte : contrat démo
socle PaginatedResponse/PUT côté variante Rust, contrat métier app_items côté
canari Python — skips documentés, jamais de faux verts).

---

Projet interne — POULIDOR Audit & Développement.
