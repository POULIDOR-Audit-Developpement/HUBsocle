# HUBsocle — Socle versionné des applications POULIDOR

![version](https://img.shields.io/badge/version-2.29.4-blue)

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
  [`HUBapp_TEMPLATE_base`](https://github.com/POULIDOR-Audit-Developpement/HUBapp_TEMPLATE_base)
  ; les nouvelles apps naîtront « fines » via `INITIALISE.py` v2.
- Une app déclare sa version via `APP_SOCLE_VERSION` dans son `.env`
  (`FROM poulidor/socle-api:${APP_SOCLE_VERSION}` dans son Dockerfile).
- `./hubctl socle status` affiche la version de socle de chaque app et signale le drift
  ; `./hubctl socle build [--force]` reconstruit les images **en local, offline-first,
  aucun registre requis** (cf. [Hubctl](https://github.com/POULIDOR-Audit-Developpement/Hubctl)).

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

### Utiliser le socle dans une app (frontend)

```js
import { AuthProvider, useApiQuery, MessageBanner } from '@poulidor/hub-socle';
```

## CI

- **`test.yml`** (push/PR sur `main`) : pytest backend, build des deux images Docker,
  vérification de cohérence des versions (`frontend/package.json` == `VERSION`).
- **`publish.yml`** (tags `v*`) : publication `ghcr.io` (socle-api, socle-web) + wheel
  attachée à la GitHub Release.

## Versionnage

`VERSION` fait foi (actuellement 2.25.0), synchronisée vers `hub_socle/__version.py` et
`frontend/package.json` par `scripts/sync_version.py` (job CI `version-sync`).
Historique : [`CHANGELOG.md`](CHANGELOG.md).

## Pour aller plus loin

- [`docs/REFERENCE-APP-FINE.md`](docs/REFERENCE-APP-FINE.md) — anatomie d'une app « fine »
- [`INITIALISE.py`](INITIALISE.py) — générateur d'app à partir du socle
- Spec d'origine : `POULIDOR/docs/superpowers/specs/2026-09-09-socle-versionne-design.md`

---

Projet interne — POULIDOR Audit & Développement.
