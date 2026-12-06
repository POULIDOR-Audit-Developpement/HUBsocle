## [2.48.1] - 6 décembre 2026

### ⚡ Clippy dans la chaîne d'outils Rust — `make rust-check` vert avant tout push
- **Toolchain** : `rust/rust-toolchain.toml` établit la chaîne stable avec `rustfmt` et
  `clippy` comme composants requis (chaîne stable roulante, hors ligne d'abord : rustup ne
  télécharge que s'il manque un composant).
- **CI** : nouveau job `rust` dans `.github/workflows/test.yml` — `cargo fmt --all --check`,
  `cargo clippy --workspace --all-targets --locked -- -D warnings`, puis
  `cargo test --workspace --locked`. Aucun avertissement Clippy ne passe plus inaperçu. Le
  code Rust du socle n'était testé nulle part en CI jusqu'ici.
- **Cibles make** : `rust-fmt`, `rust-clippy`, `rust-test`, et `rust-check` qui enchaîne les
  trois (une sonde non conforme sort bien en erreur).
- **39 avertissements corrigés** dans la caisse `hub-client` et le squelette, sans aucun
  changement de comportement : 32 par `cargo clippy --fix` (déréférencements explicites,
  écritures idiomatiques, clones sur copie, plages, fermetures inutiles…), 7 à la main.
  Trois dérogations locales et justifiées en commentaire : `too_many_arguments` sur
  `GuaranteeSink::enqueue` (trait public, parité un à un avec le socle Python) et
  `result_large_err` sur les deux helpers du squelette d'items.
- **Documentation** : `rust/README.md`, `CONTRIBUTING.md` et `README.md` — `make rust-check`
  doit être vert avant tout push sur du code Rust.
- Dérivés de version resynchronisés (`hub_socle/__version.py`, `frontend/package.json`).
- Filets : crate hub-client **189 passed**, squelette 9, inchangés ; code Python non touché.

## [2.48.0] - 6 décembre 2026

### ⚡ M2M : l'épisode d'impasse se conclut pareil sur toutes les voies — un seul ERROR informatif, un seul armement
- **Root cause** : le coupe-circuit de la 2.47.0 ne concluait l'impasse que sur la voie du
  mint. Un épisode commencé par un appel applicatif (jeton M2M en cache, Hub qui refuse
  l'appel en `401`) journalisait « Resync échoué, abandon de l'appel » sans armer ni relancer
  la boucle, et posait le drapeau de déduplication : l'opérateur voyait un `ERROR` muet puis
  silence. Le message d'épisode n'annonçait ni cause ni délai, sa cause était codée en dur
  (fausse dans trois cas), et deux appels simultanés comptaient deux strikes.
- `hub_client` : conclusion unique d'un resync en échec, appelée depuis le mint, les sites
  d'appel et le module de transfert — garde de course (secret remplacé en vol : rien n'est
  armé ni journalisé), pas de ré-armement sous cooldown actif, message unique informatif,
  hooks de relance (y compris sur la voie 404).
- **Message d'épisode** : `❌ Resync échoué — jeton M2M refusé (401), <cause> ; nouvelle
  tentative dans <délai armé>s`, avec quatre causes réelles : ré-inscription refusée par le
  Hub (identifiants M2M orphelins), ignorée (dernière tentative il y a moins de 30 s),
  impossible (Hub injoignable ou erreur réseau), en échec (statut inattendu). Le délai
  annoncé est le délai armé, gigue comprise.
- **Resync ignoré après un 401 d'appel** : rien n'est conclu — un 401 d'appel ne dit rien
  des identifiants M2M (jeton utilisateur périmé) ; seul un resync tenté et en échec est une
  preuve d'impasse. Le mint reste la seule autorité.
- Capture du secret **avant** le mint (parité Rust) : plus d'épisode fantôme quand une
  adoption arrive pendant un mint en vol.
- `app.py` : le hook de relance est retiré dans un `finally` du lifespan (un démarrage qui
  lève laissait le hook inscrit).
- **Parité stricte crate `hub-client` 0.4.0** (voir `rust/CHANGELOG.md`) : même conclusion,
  même message, mêmes règles.
- `docs/REFERENCE-APP-FINE.md` : le contrat Hub mentionne le coupe-circuit et l'adoption
  locale ; les numéros de version de la caisse sont retirés au profit de la matrice de
  compatibilité.
- Dérivés de version resynchronisés (`hub_socle/__version.py`, `frontend/package.json`).
- Filets : tests backend **502 passed** (+20), crate hub-client **189 passed** (+16),
  squelette 9 passed. Revue de branche par un relecteur indépendant (0 critique,
  2 importants corrigés avant fusion).
- Suivis non bloquants : branche « max tentatives atteint » (Python : `ERROR` brut ;
  Rust : cause dédiée) ; `M2mError::MaxResyncAttempts` conservée mais plus jamais
  construite ; pas de test déterministe du service découvert sous cooldown ; verrou latent
  antérieur dans `_recover_credentials` sur la séquence 404 puis 409 ; `cargo clippy` non
  exécuté (absent de la toolchain).

## [2.47.0] - 6 décembre 2026

### ⚡ M2M : coupe-circuit de l'impasse des identifiants orphelins — fin du martèlement toutes les 15 s
- **Root cause** : une app qui détient des identifiants M2M refusés (jeton `401`) et dont la
  ré-inscription est refusée (`401`, compte propriétaire présent) repartait toutes les 15 s,
  indéfiniment, avec un `ERROR` par tour. Aucune garde ne s'appliquait sur ce chemin : le
  cooldown de resync de 30 s n'était posé qu'en cas de succès, `MAX_RESYNC_ATTEMPTS` ne
  comptait que les réussites, et la boucle de reconnexion restait au premier palier dès que
  des identifiants existaient en mémoire. Incident du 06/12/2026 : ≈ 730 erreurs 401 par
  heure côté Hub, 98 % d'une seule app.
- `hub_client.get_m2m_token` (branche 401) : cooldown exponentiel 15 s → 1 800 s (paliers
  15, 30, 60, 120, 300, 600, 1 200, 1 800), gigue de ± 20 %, compteur `_m2m_401_strikes`
  distinct des strikes 403 mais cooldown partagé (`_m2m_cooldown_until`), remis à zéro au
  premier jeton 200.
- `hub_client._auto_resync` : pose l'horodatage de tentative aussi sur un échec, et rend
  `False` sans réseau pendant le cooldown M2M — les appelants directs ne contournent plus
  le coupe-circuit.
- **Adoption locale** `HubClient.adopt_shared_credentials_if_changed()` : relecture du
  fichier partagé (aucun réseau, aucun verrou) ; adopte un secret différent ou une mémoire
  vide, lève le cooldown, remet les compteurs à zéro. Appelée à chaque tick de la boucle de
  reconnexion et dans `get_m2m_token` pendant le cooldown : un fichier d'identifiants
  corrigé (ex. poussé par le Hub) est adopté en 15 s, quel que soit le palier.
- `app.hub_reconnection_loop` : période fixe de 15 s pour une app enregistrée, limitée à
  cette relecture locale ; relancée par un hook quand le coupe-circuit s'arme (elle ne
  tournait qu'au démarrage) ; `register()` reste appelé quand l'adoption remplit une mémoire
  vide ; `unregister_dead_end_hook` à l'arrêt de l'app (un hook restait inscrit par
  lifespan).
- **Journal** : un seul `ERROR` par épisode d'impasse (`_log_dead_end`), puis `DEBUG` ;
  réarmé au premier jeton 200 et à l'adoption.
- **Parité stricte crate `hub-client` 0.3.0** (voir `rust/CHANGELOG.md`) : mêmes paliers,
  `M2M::auto_resync` gardé, adoption locale, veille locale de 15 s après le premier jeton
  qui retente le mint à l'échéance du coupe-circuit, journal dédupliqué.
- Dérivés de version resynchronisés (`hub_socle/__version.py`, `frontend/package.json`).
- Filets : tests backend **482 passed** (+22), crate hub-client **173 passed** (+26),
  squelette 9 passed. Revue de branche par un relecteur indépendant (0 critique,
  2 importants corrigés avant fusion).
- Suivis non bloquants ouverts en revue de branche : message d'échec muet après un épisode
  (le 403, lui, annonce sa reprise) ; course entre une adoption et une récupération en vol
  (guérison en 30 s au plus) ; retrait du hook hors d'un `finally` ; `Registry::auto_resync`
  public court-circuite le coupe-circuit ; documentation de référence des apps fines à
  aligner sur le coupe-circuit 401 ; `cargo clippy` non exécuté (absent de la toolchain).

## [2.46.0] - 4 décembre 2026

### ⚡ AuthContext : `renewFromHub()` — re-délivrance silencieuse du token via le lancement HUB
- **Nouvelle API `useAuth().renewFromHub()`** : renouvelle le jeton via `POST /api/auth/apps/{slug}/launch` (le Hub délivre un access token frais **et** un refresh token dédié) — même contrat qu'un clic sur l'icône de l'app dans le catalogue.
- **À l'expiration du token**, le contexte tente désormais `renewFromHub()` **avant** `logout()` (repli inchangé) : la session OIDC du Hub vit ~8 h, `logout()` la tuait « pour de bon » et fermait la fenêtre en plein travail (jetons d'app à 30 min, lancement sans refresh). Porté de l'app Contrôle-TG (prod 04/12/2026), où le mécanisme alimente aussi les longs traitements (captures de centaines de pages Philia).
- Le useEffect « décodage du token » est déplacé après les définitions `logout`/`renewFromHub` qu'il référence dans ses deps (TDZ « Cannot access before initialization » au premier render — régression 05a2aff déjà payée côté app pilote).
- **Dette assumée** : aucun runner de tests JS au socle (pas de vitest) — validation par le build de l'app consommatrice et la recette fonctionnelle ; première pierre d'un futur vitest socle.
- Dérivés resynchronisés (`hub_socle/__version.py`, `frontend/package.json`).

## [2.45.2] - 4 décembre 2026

### 🐛 Correctifs
- **Pin `opentelemetry-api==1.45.3`** : dep transitive flottante de fastapi (`>=1.44.0`) — otel-api **1.46.0** a passé `version`/`logger_provider` en keyword-only sur `opentelemetry._logs.get_logger` → `TypeError` à **chaque requête** (middleware telemetry de fastapi), avec fastapi 0.162.4 comme 0.165.1. Une app du parc rebuildée le 04/12/2026 a servi 500 sur `/`, `/api/health` et `/docs` dès le boot (Hub « hors ligne ») ; les images construites avant la sortie d'otel 1.46 (1.45.3 figé dans l'image) étaient saines. Le pin garantit que tout build du socle et toute env de dev résolvent la stack qualifiée ; toute montée d'otel = release socle explicite.

## [2.45.1] - 3 décembre 2026

### ⚡ INITIALISE v2 : coquille applicative conforme HUBCSS, `make up` (HTTPS) et `make lint-classes` opérationnels
- **Coquille `App.jsx`** : la zone authentifiée (styles en ligne, boutons et champs nus — constaté en capture réelle après login SSO) est réécrite en classes du design system (`hub-page-header`, `hub-panel hub-panel--padded`, un seul `hub-toolbar`, `hub-input`, `hub-button`, `hub-alert`, `hub-table`, `hub-empty-state`, `hub-skeleton`) — plus aucun style en ligne ; 30 classes, aucune fantôme au lint.
- `docker-compose.https.yml` et `frontend/scripts/` copiés dans les apps générées, script npm `lint:classes` : `make up` fonctionne dès qu'on active `HTTPS_ENABLED`, `make lint-classes` tourne (les deux backends).
- Filets : `tests/test_initialise_{v2,rust}.py` **44 passed** (+4) ; labo VM : app Rust (HTTPS activé) rendue et stylée HUBCSS après login SSO, contre-épreuve `global.css` bloqué concluante.

## [2.45.0] - 3 décembre 2026

### ⚡ INITIALISE v2 : apps déployables via l'UI Hub (`hub-app.yaml` + `depends.yaml`) et démarrables par `make sync-env`
- **Constat** (audit templates du 03/12/2026, labo VM) : les apps générées par v2 (python **et** rust) naissaient sans `hub-app.yaml` (invisibles du catalogue « Apps GitHub », ajout refusé 422 par le Hub) ni `depends.yaml` (dépendances jamais déclarées) ; `make sync-env` échouait en **409** (ports détectés hors du pool d'allocation du Hub depuis le template 2.40.4) ; la sortie embarquait les wrappers `INITIALISE.*` du template (piège), un `MAJ.sh` fantôme et des restes Python dans un backend Rust.
- `hub-app.yaml` généré à la racine (schéma `hub.poulidor/v1`, name/description entre guillemets doubles YAML, `spec.type: business`, `healthCheck: /api/health`) ; `metadata.repository` renseigné quand `--github ORG` crée le dépôt. Bornes du contrat Hub : `--name` 1-100, `--description` ≤ 300 caractères — refus avant tout effet de bord.
- `depends.yaml` généré (copie fidèle du template) et **dans l'image** : `COPY depends.yaml /app/depends.yaml` dans les deux Dockerfiles. Contexte de build Rust passé de `./backend` à la racine de l'app (parité template) : `COPY` sources préfixées `backend/`, `.dockerignore` racine complété avec `backend/target/`.
- Plages de détection des ports dans le **pool d'allocation du Hub** : API 9000-9499, frontend 4200-4698 **pairs uniquement** (l'allocateur du Hub refuse un souhait impair), HTTPS = port + 1 ; ports déclarés par les apps voisines lus dans `APPS/*/.env` **et** `.env.example` (deux apps générées d'affilée recevaient les mêmes ports) — fin du 409 au `make sync-env`.
- Sortie propre : plus de wrappers `INITIALISE.*` / `ACTIONS/*/INITIALISE.*` / `scripts/init_new_app.*`, ni des tests orphelins `test_init_*` qui l'importent ; `backend/pytest.ini` copié en python seulement ; NEXT STEPS → `make sync-env && make up`. `test_python_mode_unchanged` (comparaison stricte à l'historique git) remplacé par des assertions ciblées.
- Point d'entrée côté parc : `bash scripts/create_app.sh <slug> --backend rust` (méta ≥ 0.91.0). `docs/REFERENCE-APP-FINE.md` à jour (arbre généré, §8, §9).
- Filets : `tests/test_initialise_{v2,rust}.py` **40 passed** (+21) ; labo VM (parc réel, Hub 3.123.0) : `create_app.sh --backend rust` → manifeste validé par le parseur du Hub, `make sync-env` alloue les ports, boot, approbation, rétablissement M2M 60 s sans intervention.

## [2.44.0] - 3 décembre 2026

### ⚡ M2M : fin du deadlock post-approbation sur Hub strict (403 « SA désactivé »)
- **Root cause** : sur un Hub strict, une app nouvelle s'enregistre en `pending` avec un service account inactif ; son premier mint M2M répond `403 « Service account désactivé »`. Le handler purgeait les credentials puis réinscrivait l'app — or le Hub refuse une réinscription sans jeton du propriétaire (`401 Token M2M requis pour réinscrire cette application`) : credentials perdues sans voie de retour, canal M2M mort **même après approbation admin** (le Hub ne fait pas tourner le secret à l'approbation). Reproduit en labo VM sur les deux backends (audit templates du 03/12/2026).
- `hub_client.get_m2m_token` (branche 403) : credentials **conservées**, **aucune réinscription**, cooldown exponentiel `60·2^(n-1)` posé dès le premier refus — plafond abaissé à **300 s** (rétablissement ≤ 5 min après une approbation différée ; 1 mint / 5 min par app en attente, très en-deçà du rate-limit Hub), levé au premier mint 200.
- Nouvel état `HubClient.is_m2m_unavailable` (posé sur 403/401, levé sur 200) : `/api/health` (`hub_connected`) et `/api/health/detailed` (`status`, `hub.connected`) = enregistré **ET** canal M2M non refusé — fin du faux vert d'une app enregistrée dont le mint est refusé.
- Reprise automatique après approbation : sonde M2M au boot pour toute app enregistrée (`_boot_m2m_probe`, sans condition `IS_SHARED`) ; `hub_reconnection_loop` re-sonde le mint à cadence 15 s. Au premier 200 après un refus, l'état déclaré est **repoussé** (nouvelle API publique `HubClient.sync_declared_state()` : `depends.yaml` + `is_shared`) — il avait échoué au register parce que le mint était refusé. `_push_deps_to_hub` ne loggue plus un succès quand l'appel échoue.
- **Parité stricte crate `hub-client` 0.2.0** (voir `rust/CHANGELOG.md`) : même handler 403, `M2M::is_m2m_unavailable()`, `hub_connected` véridique, `M2M::wait_until_ready` (cadence 15 s, abort immédiat au shutdown via la nouvelle variante publique `M2mError::Shutdown`), re-poussée de l'état déclaré après rétablissement.
- Dérivés de version resynchronisés (`backend/hub_socle/__version.py` et `frontend/package.json` étaient restés à 2.42.1).
- Filets : tests backend **460 passed** (+14), crate **147 passed** (+9) ; harness fresh-install du méta-repo : nouveau check `app-m2m-connected` (sonde M2M réelle app→Hub après approbation — 23/23 avec le correctif, échoue sans).
- Suivis non bloquants ouverts en revue de branche : état déclaré non rejoué après un échec transient (5xx) du mint au boot ; régime 401 persistant sans backoff ; flag non posé sur 5xx/429/injoignable ; concurrence au mint.

## [2.43.1] - 30 novembre 2026
### 📣 Pour les utilisateurs
- **Déconnexion forcée et changements de permissions à nouveau effectifs** : depuis la refonte du flux SSE côté Hub (3.122.0), les applications du socle recevaient bien les événements `force_logout` et `user_permissions_changed` mais ne réagissaient plus — les payloads identifient désormais le destinataire par `user_id` (fin de l'username dans les payloads, assainissement). La session d'un utilisateur désactivé/renommé est de nouveau fermée automatiquement, et le token est rafraîchi quand ses permissions changent.

### ⚡ Technique
- `frontend/src/context/AuthContext.jsx` : les gardes `data.data?.username === user.sub` (mortes depuis la refonte — le JWT `sub` est l'username, le payload ne porte plus que le `user_id` numérique) sont remplacées par une garde d'appartenance `isForCurrentUser()` : comparaison du `user_id` du payload avec l'id renvoyé par `/api/auth/me` du Hub (fetch une fois au montage de l'effet SSE). Fallback permissif si l'id local est inconnu (fetch échoué) : le ciblage serveur `send_to_user` reste la source de vérité, l'événement reçu ne peut concerner que l'utilisateur du stream.

## [2.43.0] - 30 novembre 2026
### 📣 Pour les utilisateurs
- **Plus de re-login à l'approbation d'une application** : l'approbation d'une app par un administrateur ne provoque plus de reconnexion générale des sessions connectées.
- **Interface plus fluide** : les mises à jour temps réel ne provoquent plus de re-rendus en cascade de l'interface (notamment sur bureaux distants/RDS).

### ⚡ SSE : fin du refresh token global + mémoïsation AuthContext
- `frontend/src/context/AuthContext.jsx` : suppression du `refreshAccessToken()` global déclenché par les événements `apps_updated` (approved/created) — il provoquait une reconnexion SSE chez tous les clients à chaque approbation d'app.
- Mémoïsation (`useMemo`, 17 deps exhaustives vérifiées) de la `value` du provider `AuthContext` : les 11 consommateurs de `useAuth()` ne se re-rendent plus en cascade à chaque événement sans rapport.
- API `useAuth()` inchangée (aucun changement breaking pour les apps du socle) ; branches `user_message`/`force_logout`/`user_permissions_changed` inchangées (le transport devient ciblé côté Hub — release HUB_base 3.122.0).

## [2.42.1] - 29 novembre 2026
### 🛡️ Reconnexion SSE recovery-aware + rattrapage du refresh proactif (storm 401 incident du 29/11)
- `frontend/src/context/AuthContext.jsx` — SSE `onerror` : ne plus replanifier
  `connectSSE` avec le token JWT figé dans la closure (après un redémarrage
  hub-api : 714 échecs 401/h pendant 3 h). Chaque reprise (`recover`, 10 s)
  re-lecte le token stocké : adoption s'il a été roté par un autre onglet,
  `refreshAccessToken()` AVANT reconnexion s'il est expiré, re-login via le
  Hub s'il est absent, nouvelle tentative recovery 30 s tant que le Hub reste
  injoignable (au lieu du storm 401).
- Refresh proactif pré-expiration : le succès silencieux avalait les échecs
  réseau — en échec transitoire, rattrapage de retry dans 30 s (l'expiration
  sans retry alimentait le storm). En échec définitif (refresh token révoqué),
  la purge déjà faite par le refresh stoppe la boucle de rattrapage.
- Garde `recoveryAborted` : une reprise recovery asynchrone ne replanifie
  jamais de connexion après démontage de l'effet (logout concurrent, refresh
  par un autre chemin) ; dep array de l'effet SSE complétée (+`login`).
- Copie du correctif validé côté atelier (branche `fix/sse-reconnexion`,
  commits adb5f8e/8fbe87c) ; les apps fines ramassent le fix à leur prochain
  build (le socle distribue ses sources via `@poulidor/hub-socle`).

## [2.42.0] - 29 novembre 2026
### ✨ Shell frontend généré complet — Header version/dark mode/déconnexion (parité template)
- `INITIALISE.py` — `FRONTEND_APP_JSX` (variantes python ET rust, gabarits
  partagés) : l'app générée embarque désormais le `Header` socle — badge
  version (`VITE_APP_VERSION`), statut Hub (`/api/health/detailed`), toggle
  dark mode persisté (`data-theme` + localStorage), Connexion/Déconnexion —
  plus `MessageArchive` en flottant aux côtés de `MessageBanner` (SSE).
  Parité avec `HUBapp_TEMPLATE_base/routes/root.jsx` ; recette canonique
  HUBCSS `hub-shell > header > hub-container` (HOW2USE.md).
- `FRONTEND_MAIN_JSX` : import du contrat CSS des composants socle
  (`@poulidor/hub-socle/styles.css`, REFERENCE-APP-FINE.md §5.7) placé
  avant le CSS applicatif — sans lui, Header/MessageBanner s'affichent nus.
- `FRONTEND_INDEX_CSS` : barre du header global stylée app-side (hors
  périmètre HUBCSS) — surface, ombre `--shadow-hub`, répartition,
  empilement mobile ≤768px ; tokens `--hub-*` uniquement. Early-return
  `config.loaded` sur la classe `.loading`.
- Démo items : bordure de liste en `var(--hub-color-border)` (l'hex en dur
  était invisible en dark mode).
- Tests : `test_python_mode_unchanged` exclut consciemment les 3 fichiers
  du shell (drift intentionnel, commentaire in situ) ; nouveau
  `test_generated_front_shell` asserte le contrat shell complet pour les
  deux variantes (suite : 19 passed).
## [2.41.0] - 28 novembre 2026
### 🛡️ Backoff d'enregistrement Hub + log 401 unique (incident atelier zombie)
- `hub_socle/app.py` — `hub_reconnection_loop` : le retry fixe 15 s devient un
  backoff plafonné `_BACKOFF_STEPS = (15, 30, 60, 120, 300)` (nouvelle constante
  module) ; le compteur d'échecs repart de zéro dès que `is_registered` redevient
  vrai (la sortie en succès de la boucle repart donc du palier minimal).
- `hub_socle/hub_client.py` — `_do_register` : le 401 de réinscription
  (« Token M2M requis pour réinscrire cette application ») n'est plus loggé ERROR
  qu'**une seule fois** (flag module `_register_401_logged`), les répétitions
  passent en DEBUG avec le même message ; le flag est réarmé à chaque register 200.
  Les autres statuts d'erreur conservent le log ERROR historique.
- Contexte : incident du 28/11/2026 — un atelier recyclé (fiche fantôme au
  registre, ni cache `storage/.hub_credentials` ni M2M_* en env) martelait
  `POST /api/apps/register` toutes les 15 s → 3 270 401 dans l'audit Hub. Le
  remède racine (purge registre + garde création) est côté HUB_base/hubctl ;
  ce changement amortit tout échec résiduel (défense en profondeur, design
  2026-11-28 §4).
- Les apps existantes du parc prendront ce comportement aux prochaines vagues
  de montée de socle (aucune migration d'app dans cette tâche).
- Tests : `tests/test_register_backoff.py` (séquence de backoff + plafond,
  reset sur succès, 401 loggé une fois, réarmement du flag) — suite socle
  complète : 446 passed.

## [2.40.4] - 27 novembre 2026
### 📚 Doc : plancher compose ≥ 5.7.0 pour builder les apps fines (REFERENCE-APP-FINE §5)
- `docs/REFERENCE-APP-FINE.md` §5, nouveau point 8 « Plancher toolchain » : docker ≥ 29 /
  buildx ≥ 0.37.2 impose **compose ≥ 5.7.0** pour builder le frontend d'une app fine
  (entitlements `fs.read` — CVE-2026-93325 / GHSA-gwr2-q96m-6682, sur les contexts
  `socle:` et le `dockerfile:` hors contexte ; compose ≥ 5.7.0 accorde lui-même ces grants).
- L'installeur du parc contrôle ce plancher ; remède manuel documenté :
  `apt-get install --only-upgrade docker-compose-plugin` (repo Docker).
- Doc seule : aucun changement du runtime, des images ni des templates.

## [2.40.3] - 27 novembre 2026
### ⚡ Builds apt silencieux (DEBIAN_FRONTEND=noninteractive)
- `images/api/Dockerfile` : `ENV DEBIAN_FRONTEND=noninteractive` dans les deux stages
  (builder + final), chacun avant son premier `RUN apt-get` — l'ENV n'étant pas persistante
  entre stages. Sans elle, chaque `apt-get install` du build émet des lignes
  « debconf: unable to initialize frontend: Dialog » (27 lignes au build baseline) :
  l'export DEBIAN_FRONTEND du script d'installation n'entre pas dans docker build
  (convention `HUB_base/hub/Dockerfile:8-11` — HUB_base non modifié).
- `INITIALISE.py` : même ENV dans le template `DOCKERFILE_BACKEND_RUST` (stage runtime,
  avant le `RUN apt-get update`) ; le builder Rust (cargo) n'a pas d'apt-get. Rien sur
  `images/web` ni les templates front (Alpine/apk, non concernés).
- Vérifié : rebuild avec 0 ligne `debconf:` (baseline 27), image fonctionnelle (boot API OK),
  app jetable générée via `INITIALISE.py --backend rust` porte l'ENV dans `Dockerfile.backend` ;
  tests socle : 460 passed, 32 skipped.
## [2.40.2] - 26 novembre 2026
### ⚡ README public mis à jour — URLs voisines vers poulidor-hub, section Mise à jour du déploiement
- URLs des dépôts voisins vers les dépôts publics poulidor-hub (HUBapp-template, hubctl) ;
  badge et mentions de version du README alignés sur `VERSION` (2.40.1).
- Ajout de la section Mise à jour : la mise à jour d'un déploiement passe par la racine du
  méta-repo POULIDOR (`git fetch upstream` + `merge --ff-only` +
  `git submodule update --init --recursive`), ce dépôt public étant en lecture seule
  pour les clients.
- Aucune modification du runtime.
## [2.40.1] - 25 novembre 2026
### ⚡ Neutralisation open source : valeurs d'exemple dans le code, les tests et la documentation
- Valeurs réelles (adresses IP, noms d'hôtes, identifiants de clients, slugs d'applications
  privées) remplacées par des valeurs d'exemple (32 fichiers). Aucune valeur du parc ne
  subsiste dans les fichiers suivis (garde `oss-guard` du méta-repo ; exceptions documentées
  dans `.oss-guard-allow` pour les références fonctionnelles volontairement conservées).
- Aucune modification fonctionnelle du runtime ; tests : 442 passed.
## [2.40.0] - 24 novembre 2026

### 📣 Pour les utilisateurs

- **Corrigé** : les applications lançant plusieurs instances (API + workers) ne s'invalident plus
  mutuellement leurs identifiants au démarrage — fini les fausses alertes d'erreur au boot.
- **Amélioré** : la réinscription d'une application qui prouve son identité ne régénère plus son
  secret inutilement ; les mises à jour de version/URL s'appliquent sans rotation.

### ⚡ registry multi-instances : parité Rust/Python anti-course d'identité

- hub-client (Rust) : écritures atomiques (tmp+rename, 0600 posé à la création) du fichier
  credentials et du cache JWKS ; tmp unique inter-conteneurs `.tmp.<pid>.<uuid4>`, purge du
  résidu sur tout échec (open/write/rename).
- hub-client (Rust) : `resolve_storage_base()` + env `HUB_CLIENT_STORAGE_DIR` (défaut
  `/app/storage` inchangé — apps mono-instance non affectées).
- hub-client (Rust) : `recover_credentials` sous flock fichier avec adoption du fichier partagé
  (secret fichier ≠ mémoire → adoption sans réseau ; suppression de la ré-émission croisée au
  boot N instances) ; skip du flock en cascade register (anti auto-deadlock, flag
  `register_in_progress`).
- hub-client (Rust) : register idempotent — `REGISTER_IDEMPOTENT_HEADER = "X-Hub-Register-Idempotent"`
  envoyé sur chaque POST register (y compris resync) ; réponse `secret_rotated:false` top-level
  → conservation des credentials (aucun save, aucun recover/regenerate).
- hub_socle (Python) : parité stricte des 5 points ci-dessus ; flock resync déporté hors event
  loop (`asyncio.to_thread`) ; `_sync_state_to_hub` skippé sur le chemin « inchangé » ;
  cooldown extrait `_RESYNC_COOLDOWN_SECONDS = 30` (ex-30 codé en dur).
- Tests : 139 Rust (wiremock — inode-probe d'atomicité, contention event loop calibrée, adoption
  fichier partagé, branches idempotentes) + 442 Python verts.

## [2.39.0] - 21 novembre 2026

### ⚡ styles.css livré avec le socle — contrat CSS explicite des composants frontend

- Nouveau `frontend/src/styles.css` (export `@poulidor/hub-socle/styles.css`) :
  définit TOUTES les classes émises par les composants JSX du paquet
  (panneaux `.card`, boutons `.btn*`, `.role-*`/`.category-badge`,
  `login-prompt`, `error-boundary`, `user-info*`, familles tests/token/
  m2m, extras `data-*`, `message-banner*`/`message-archive*`,
  `demo-form*`, header socle, `sr-only` + responsive). Tokens `--hub-*`
  uniquement, dark mode automatique, pas de reset global — le shell
  applicatif (layout, sidebar) reste du ressort de l'app.
- **Pourquoi** : ces classes n'étaient définies nulle part — la purge
  `715946f` du template (oct. 2026) les avait retirées en supposant une
  migration `hub-*` jamais portée dans le socle → boutons de login et
  bandeau de messagerie non stylés dans les apps (corrigé en dupliquant
  dans template 2.39.2 + exemple-app 0.4.1 ; les vagues
  `migrate-app-template` pourront dédupliquer via cet import).
- Contrat documenté : `docs/REFERENCE-APP-FINE.md` §5.7 — l'app importe
  `import '@poulidor/hub-socle/styles.css'` dans `main.jsx` (après les
  liens design-system, avant son propre app.css). L'hypothèse fautive
  « composants stylés via HUBCSS uniquement » est corrigée.
- Vérifié : parse esbuild OK, couverture 100 % des classes émises
  (styles.css + build HUBCSS), rendu de contrôle LoginPrompt +
  MessageBanner avec uniquement global.css + styles.css.

## [2.38.0] - 18 novembre 2026

### ⚡ Header app paramétrable — fin du titre « Template App - Hub Auth »

- `ConfigContext` : consommation de `app_name` servi par `GET /api/config`
  (nouveau champ `appName`) + sync `document.title` en défense en profondeur
  contre un dist/ périmé.
- `Header` : prop optionnelle `title` (override) et fallback
  `appName` → `appSlug` → `Hub App`, à la place du libellé template codé en
  dur (l.28 depuis la création du composant).
- Toutes les apps fines (template, mon-app, …) affichent leur nom réel sans
  fork du composant ; les apps à Header forké (exemple-app-1, exemple-app-2) ne sont
  pas impactées.

## [2.37.2] - 18 novembre 2026

### 📣 Pour les utilisateurs
- **Amélioré** : quand le renouvellement automatique des certificats HTTPS
  échoue (droits insuffisants sur le dossier ssl/ partagé), les logs
  expliquent désormais la panne et son remède au lieu d'un traceback
  cryptique toutes les 6 heures.

### ⚡ Fix cert_sync — diagnostic explicite ssl/ non inscriptible

- `sync_certs_once()` intercepte `PermissionError` (mkdir, lecture via
  `_same_content`, écriture) et appelle `_log_ssl_not_writable()` :
  UID courant, répertoire, propriétaire/mode constatés et remède (chown
  côté hôte ou restart backend — le socle-entrypoint répare les volumes).
  Retour False, pas de reload nginx (rien n'a été écrit). Avant : traceback
  générique repris toutes les 6h par `cert_sync_loop`, lien « volume
  partagé → propriété » invisible. Cause racine de l'incident : certs
  générés en root par l'entrypoint frontend dans le bind partagé
  (server.key root:root 0600) — corrigé côté app dans exemple-app 1.63.1.
- Tests : +2 dans `backend/tests/test_cert_sync.py` (échec write, échec
  read) — 7/7 sur le fichier, suite backend 422 verte.

## [2.37.1] - 16 novembre 2026

### ⚡ Fix générateur `--backend rust`

- `INITIALISE.py` (`BACKEND_RUST_CARGO_TOML`) : la dépendance `uuid`
  (features v4) manquait au Cargo.toml des apps rust générées — le squelette
  items utilise `Uuid::new_v4()` pour les ids `VARCHAR(36)` → E0433
  (« cannot find module or crate `uuid` ») au premier `docker compose build`.
  Ajout en miroir de `rust/app-skeleton/Cargo.toml` (régression introduite
  par 2.37.0 avec la dialecte items uuid4 ; détectée au premier bench du
  labo perf, contournée sur canary-rust par sync manuelle).
# CHANGELOG — HUBsocle

Toutes les évolutions du socle applicatif POULIDOR.
Format Keep a Changelog, versioning SemVer. VERSION = source de vérité.

## [2.37.0] - 16 novembre 2026

### ⚡ Variante Rust du template (`--backend rust`)

- **`rust/` — workspace Cargo `hub-client` 0.1.0** : contrat Hub réimplémenté
  en Rust avec parité ligne-à-ligne du socle 2.36.x — `config` (env identiques),
  `clock`/`logging` (horloge Hub + format logs), `registry` (register, lock
  flock, credentials 0600, self-heal 401/403/404, chaîne 409 complète),
  `m2m` (mint, cache 2 min/28 min, discovery TTL 60 s, guarantee sink),
  `auth` (JWKS 30 min → disque 7 j → PEM 1 h, RS256+exp, rôles, extracteur),
  `database` (sqlx + runner migrations, 090/091 outbox embarqués),
  `outbox` (SKIP LOCKED, backoff 30·2^n, rétentions 7/30 j),
  `core`/`app` (routes core + create_router, serve immédiat, register en fond),
  `backup` (8 endpoints, format coffre 3.0, upsert ON CONFLICT, markers
  `__type__`, sync-to/from-hub).
- **`rust/app-skeleton`** : squelette d'app générée — items au dialecte du
  générateur (table `app_items`, champ `name`, liste = tableau nu owner-
  cloisonné, 4 endpoints sans PUT, garde ITEMS_MAX_NAME_LENGTH 422).
- **`INITIALISE.py` : flag `--backend rust`** (défaut python inchangé) —
  Dockerfile multi-stage (pattern dataplane, WORKDIR /app), compose durci
  + passthrough `APP_SOCLE_TARGET`, `.env` BACKEND_KIND/APP_HUB_CLIENT_VERSION/
  APP_SOCLE_TARGET, Makefile patché (sync-env → sync_hub_client.py, test →
  cargo test), crate hub-client embarquée par copie.
- **`tests/contract/` + `make test-contract`** : suite de contrat HTTP noir
  backend-agnostique — verte contre canary-rust ET canary-socle
  (32 passed / 0 skipped) ; filet de parité à relancer à chaque release socle.
- **Docs** : REFERENCE-APP-FINE §9 (variante Rust), `rust/CHANGELOG.md`
  (matrice hub-client 0.1.0 ↔ socle 2.36.x) ; skill parc create-hub-app
  `--backend` (côté méta-repo).
- HUBsocle Python, Hub, hubctl et coffre **inchangés**. Limites v1 :
  pas de cert_sync, pas de runner validation 20-checks côté Rust.


## [2.36.1] - 15 novembre 2026

### ⚡ Fix sécurité : headers de sécurité nginx effectivement envoyés (include factorisé)

- **Bug latent** : une `location` nginx définissant le moindre `add_header` hérite d'AUCUN `add_header` du bloc `server` → les locations de cache perdaient les 5 headers de sécurité sur toutes les réponses HTML/assets.
- **Fix** (2 endroits) : image `socle-web` — snippet `images/web/nginx/security-headers.conf` (COPY `/etc/nginx/templates/` dans le Dockerfile) inclus au niveau `server` + chaque location à `add_header` propre ; `INITIALISE.py` — `"security-headers.conf"` ajouté à `INFRA_FILES` (copié depuis HUBapp_TEMPLATE_base, warning+skip si absent) et `COPY` ajouté au `DOCKERFILE_FRONTEND` embarqué. Syntaxe INITIALISE.py validée (ast.parse).
- **Vérification** : conteneurs jetables nginx:alpine HTTP (:18080) + SSL (:18443) — 5 headers + Cache-Control sur `/`, `/index.html`, `/app.js`. Le push main déclenche la CI de publication de l'image socle-web (workflows GitHub) — attendu, pas une action à faire.

## [2.36.0] - 14 novembre 2026

### 📣 Pour les utilisateurs
- **Ajouté** : les applications basées sur ce socle connaissent désormais automatiquement les préférences de l'utilisateur connecté (secteurs gérés et secteur principal, configurés dans le portail) — sans aucun appel réseau supplémentaire. Prérequis pour les filtrages par secteur à venir dans les apps.

### Added
- **`TokenPayload.tags` / `TokenPayload.tags_primary`** : nouveaux champs optionnels (`None` par défaut) peuplés depuis les claims JWT `tags` / `tags_primary` émis par le Hub — extraction tolérante (claim absent sur tokens anciens, ou type inattendu → `None`, jamais d'erreur ; validation clé par clé, copie défensive).
- **Dépendance `get_current_user_tags()`** : retourne `(tags, tags_primary)` du token courant, utilisable par toute route FastAPI des apps sans appel réseau au Hub.

## [2.35.3] - 14 novembre 2026

### 📣 Pour les utilisateurs
- **Amélioré** : les applications basées sur le socle sollicitent moins le Hub (statut vérifié toutes les minutes au lieu de toutes les 15 secondes) — contribue à des ouvertures plus fluides aux heures de pointe.

### Changed
- Header : polling du statut Hub `/api/health/detailed` 15 s → 60 s (`refetchInterval: 60000`, `staleTime: 45_000`) — réduit par 4 la charge permanente par onglet ouvert sur le hub-api (1 worker) en heure de pointe.
- Schéma de réponse `/api/health/detailed` inchangé (consommateurs monitoring préservés).
- Test d'amortissement verrouillant le comportement : 3 polls rapprochés → 1 seul appel live de découverte + ≤ 1 mint M2M (mock au boundary HTTP, cache réel `hub_client` exercé) ; expiration re-déclenche exactement 1 live call avec données fraîches servies. Suite backend : 410 passed.

## [2.35.2] - 14 novembre 2026

### Fixed

- **Register authentifié (mode enforced)** — `_do_register()` et
  `_recover_credentials()` postaient toujours à `/api/apps/register` SANS
  header `Authorization` : `access_token` n'existe pas dans les credentials
  chargés du fichier (client_id/secret/version) et n'était minté qu'APRÈS
  le register. Le Hub journalisait `legacy_reregistration` et laissait
  l'app en `m2m_enforcement_mode=compat` — constat 14/11/2026 : les 32 apps
  du parc en compat, aucune en enforced (cas déclencheur : exemple-app).
  Nouveau helper `_mint_access_token()` (grant client_credentials, zéro
  récursion register contrairement à `get_m2m_token()`, token en cache
  réutilisé, fallback silencieux si le mint échoue — register sans token,
  toléré en compat) + attachement du Bearer dans les deux voies. La
  première inscription d'une app neuve reste sans token (création SA) ;
  toute réinscription (montée de version, self-healing) devient
  authentifiée → bascule `compat → enforced` côté Hub. Tests :
  `test_hub_client_register_token.py` (5 cas, dont fallback mint 401).

## [2.35.1] - 12 novembre 2026

### Changed

- **`INITIALISE.py`** (générateur d'app fine) : le message d'échec compose
  `APP_SOCLE_VERSION manquant` pointe désormais vers `make update-env`
  (fusion `.env.example` → `.env`, qui crée les clés manquantes) au lieu
  du texte vague « complète le .env » — `make sync-env` n'aligne qu'une
  clé déjà présente, il n'en crée jamais (retour d'intégration station
  2026-11-11 : apps legacy bloquées au rebuild post-socle 2.35.0).
  Les nouveaux scaffolds embarquent le bon hint ; les apps existantes le
  recevront à la prochaine vague `migrate-app-template`.

## [2.35.0] - 11 novembre 2026

### Added

- **`authenticate_websocket(token, min_role="admin")`** (`hub_socle.auth`) —
  authentification WebSocket par token en query param (pas de header
  Authorization sur un WS navigateur — pattern SSE du Hub), sémantique
  fail-closed identique à `require_role` : ValueError sur rôle inconnu,
  401 token absent/invalide, 403 rôle insuffisant. Porté d'exemple-app
  (dictée vocale, 5 tests).
- **Piggyback utilisateur** (`hub_socle.hub_client`) — ContextVar
  `HUB_USER_TOKEN` + `user_token_context(token)` ; `call_hub_endpoint(...,
  _auth_token=None)` résout : explicite > ContextVar > M2M. Une action
  utilisateur ne part jamais en service account à l'insu, une action
  service n'usurpe jamais un utilisateur. Porté d'exemple-app (outils agent,
  3 tests de précédence).
- **`MaskTokenQueryParamFilter`** (`hub_socle.logging_config`) — masque
  `token=<valeur>` → `token=***` dans les messages `uvicorn.access` /
  `uvicorn.error` : une WS authentifiée par JWT en query param n'apparaît
  plus en clair dans les logs conteneur. Branché par `setup_logging`
  (idempotent, 6 tests).
- **Fix front `useApiQuery` / `useApiMutation`** — la forme imbriquée
  documentée (`queryOptions:` / `mutationOptions:`) tombait dans le
  rest-spread et n'était JAMAIS appliquée (polling `refetchInterval`
  inopérant, `onSuccess` de vidage de saisie jamais appelé). Merge
  nested+flat, flat prioritaire en collision. Porté d'exemple-app.
- **Pont CustomEvent `open-message-archive`** (`MessageArchive`) — l'app
  hôte peut ouvrir le panneau d'archive (entrées de type « Messages ») ;
  comportement par défaut inchangé sans l'événement.
- **Dep runtime `faster-whisper>=1.0.3,<2.0`** — dictée vocale (métier
  exemple-app). Offline-first : une app fine ne fait AUCUN pip install au
  build ; ctranslate2 requiert libgomp1 dans l'image.

## [2.34.12] - 10 novembre 2026

### Added

- **Deps métier apps fines (offline-first, vague 6)** — `shapely`
  (polygones GeoJSON secteurs/communes, exemple-app
  `backend/matching/` : union/intersections de périmètres). Bornes
  `>=2.0.0,<3.0` ; wheel manylinux : libgeos embarquée, aucune lib
  système ajoutée à l'image. Rappel offline-first : une app fine ne
  fait AUCUN pip install au build — toute dep demandée par une app
  migre en runtime du socle.

## [2.34.11] - 10 novembre 2026

### Fixed

- **sync_version oublié au bump 2.34.10** — `backend/hub_socle/__version.py`
  et `frontend/package.json` régénérés depuis VERSION (`scripts/sync_version.py`).
  Toute image `poulidor/socle-api:2.34.10` construite rapportait
  `socle_version: 2.34.9` (constaté côté exemple-app : `/api/health`
  affichait 2.34.9 sur un pin `APP_SOCLE_VERSION=2.34.10`). Rappel du piège
  migrate-app-to-socle : sync_version.py APRÈS chaque bump VERSION, AVANT
  `hubctl socle build` (déjà payé 2.30.2→2.30.4, re-payé ici).
- Au passage : entrée 2.34.10 replacée sous le header du CHANGELOG (elle
  avait été insérée avant `# CHANGELOG — HUBsocle` lors du bump précédent).

## [2.34.10] - 10 novembre 2026

### Changed

- **Pin exact de la stack web** — `fastapi==0.162.4`, `starlette==1.10.0`
  (starlette désormais dépendance directe déclarée). Décision parc 10/11/2026
  (incident exemple-app 1.14.1) : la fourchette large
  `fastapi>=0.109.0,<1.0` faisait résoudre une version différente à chaque
  build d'image (2.34.8 → 0.162.2, 2.34.9 → 0.162.4) alors que le comportement
  d'inclusion des routers a changé entre les deux (`_IncludedRouter` lazy,
  `.path` non matérialisé sur `app.routes`) — les apps et les envs de test
  hôtes divergeaient silencieusement de la prod. fastapi 0.162.4 ne borne
  starlette qu'en bas (`>=0.46.0`) → starlette épinglé explicitement à la
  version qualifiée de l'image. Toute montée de fastapi/starlette = release
  socle explicite, qualifiée par la suite de tests.

## [2.34.9] - 10 novembre 2026

### Added

- **Deps métier apps fines (offline-first, vague 5)** — `xlwt`
  (export XLS Excel 97-2003 d'une app fine, mon-app).
  Bornes = requirements.txt qualifié de l'app fork source
  (`xlwt>=1.3.0,<2.0`, à côté de `xlrd` lecture). Rappel offline-first :
  une app fine ne fait AUCUN pip install au build — toute dep demandée par
  une app migre en runtime du socle.

## [2.34.8] - 10 novembre 2026

### Added

- **Deps métier apps fines (offline-first, vague 4)** — `reportlab`
  (génération PDF courriers devis/contrat, exemple-app). L'app utilisait
  `PyPDF2` (obsolète) → imports migrés vers `pypdf` (déjà socle). Bornes =
  requirements.txt qualifié de l'app fork source. Rappel offline-first :
  une app fine ne fait AUCUN pip install au build — toute dep demandée par
  une app migre en runtime du socle.

## [2.34.7] - 10 novembre 2026

### Added

- **Deps métier apps fines (offline-first, vague 3)** — `Pillow` +
  `Jinja2` + `weasyprint` (reçus PDF d'exemple-app ; libs système
  Pango/Cairo/fontes ajoutées à l'image `poulidor/socle-api`) et
  `redis[hiredis]` + `deepdiff` (cache L2 partagé / SSE delta — cadrage
  mon-app). Bornes = requirements.txt qualifiés des apps forks
  sources. Rappel offline-first : une app fine ne fait AUCUN pip install
  au build — toute dep demandée par une app migre en runtime du socle.

## [2.34.6] - 10 novembre 2026

### Added

- **Deps métier apps fines (offline-first, vague 2)** — `numpy` +
  `scipy>=1.13,<1.18` (pin kstest du profilage) + `odfpy` (exemple-app,
  datasets & génération anonymisée) et `pypdf` (fusion PDF à l'envoi,
  mon-app). Bornes = requirements.txt qualifiés des apps forks
  sources. Rappel offline-first : une app fine ne fait AUCUN pip install au
  build — toute dep demandée par une app migre en runtime du socle.

## [2.34.5] - 10 novembre 2026

### Added

- **Deps métier apps fines (offline-first, vague B8)** — `extract-msg`
  (parsing des .msg pour la preview des pièces dépositoire scanner —
  exemple-app) et `lxml` (préservation de la structure DOCX au
  remplacement de balises — mon-app, document_generator). Bornes =
  requirements.txt qualifiés des apps forks sources. Rappel offline-first :
  une app fine ne fait AUCUN pip install au build — toute dep demandée par
  une app migre en runtime du socle.

## [2.34.4] - 10 novembre 2026

### Fixed

- **M2M : cooldown long entre cycles applicatifs après 403 persistants** —
  incident 09-10/11/2026 : atelier non approuvé → SA désactivé → chaque
  `get_m2m_token()` faisait 3 réinscriptions + 4 mints (403 systématique),
  et le cycle applicatif suivant (sync toutes les 2 min) repartait de
  zéro, sans aucun état entre les invocations. Côté hub : 2019
  réinscriptions legacy + 2523×403 + 257×429 en 2h35. Désormais, après
  une série complète de resync en échec 403, un **cooldown persistant**
  bloque tout appel réseau (mint ET register) pendant un délai
  exponentiel entre cycles (60 s, 120 s, … plafonné à 30 min, strikes++),
  levé au premier mint 200 (rétablissement). Comportement nominal
  inchangé (premier 403 → resync immédiat). Tests : +2
  (`test_hub_client_403_cooldown.py`), suite backend 392 vert.

## [2.34.3] - 9 novembre 2026

### Fixed

- **Outbox : les GET ne partent jamais en file** — la garantie outbox ne
  couvre désormais que les écritures. Incident 09/11/2026 : une erreur
  réseau passagère sur un `GET /api/messages/m2m/sync` a enfilé le message
  en outbox, mais le replay (`url` + `method` + `payload` uniquement) ne
  transporte pas les query params → le GET rejoué arrivait sans le
  paramètre requis → 422 en boucle (backoff 30 s×2^n) puis dead letter,
  avec une erreur dans l'audit du Hub à chaque tentative (10 au total par
  message). Un GET en échec (5xx ou RequestError) est désormais loggé en
  warning et l'appelant refetch au prochain cycle applicatif — appliqué
  aux 4 sites d'enqueue (`call_discovered_service` ×2, `call_hub_endpoint`
  ×2). Tests : +5 dans `test_hub_client_outbox_get.py` (GET 5xx/erreur
  réseau sans outbox sur les 2 wrappers, invariant POST toujours en
  outbox) — suite backend 390 vert.

## [2.34.2] - 9 novembre 2026

### Fixed

- **Front : bandeau de messages non-lus** — `AuthContext` normalise la
  réponse de `GET /api/messages/me` du Hub, qui est **paginée**
  (`{messages, total, page, page_size}`) et non une liste brute :
  `(msgData || []).filter` levait un TypeError à chaque chargement authentifié
  (`Messages: impossible de charger les messages` en console sur toutes les
  apps fines), et le bandeau `MessageBanner` ne se peuplait jamais.
  Compat liste brute conservée. Détecté par l'E2E prod d'exemple-app 1.1.2.

## [2.34.1] - 9 novembre 2026

### Fixed

- **Splitter SQL des migrations conscient des blocs dollar-quoted** (`_split_sql_statements`, machine à états normal/in_string/in_dollar) : un `CREATE FUNCTION` plpgsql n'est plus tronqué au premier `;` de son corps (asyncpg « unterminated dollar-quoted string », migration jamais appliquée et re-jouée en échec à chaque boot — exposé par la migration full-text `005` de exemple-app, première migration plpgsql app-side du parc). Un `$$` dans une chaîne quotée n'ouvre pas de bloc ; un `$$` interne à un tag `$fn$` n'ouvre pas de bloc fantôme. 4 tests TDD (`TestDollarQuotedBlocks`), suite socle 385 verte.

## [2.34.0] - 6 novembre 2026

### Added

- Dep runtime **`python-docx>=1.1.0,<2.0`** (deps métier d'apps fines, offline-first) — requis par le rendu Word d'exemple-app (`document_generator.py`, `from docx import Document`), embarqué dans l'image `poulidor/socle-api` (aucun `pip install` possible au build d'une app fine)
- Test garde `test_app_fine_deps.py` : `python-docx` ajouté à `REQUIRED_RUNTIME_DEPS` + test d'import fonctionnel

### Fixed

- Dérive d'ancres versions : `hub_socle/__version.py` et `frontend/package.json` (2.33.1) resynchronisés sur `VERSION` (2.34.0) via `scripts/sync_version.py` (oubli de relance après un bump antérieur)

## [2.33.3] - 4 novembre 2026

### ⚡ Scrub open source (noms d'apps privées → génériques)

| Élément | Détail |
|---------|--------|
| **docs/code/tests** | 20 fichiers : noms d'applications privées remplacés par des valeurs génériques (`app-exemple`, `app-exemple-d`, `mon-api`…) — commentaires, docstrings, fixtures de tests, `INITIALISE.py`, Dockerfile |
| **storage/** | `hub_jwks_cache.json` détracké (cache runtime, se régénère au boot) + `storage/` gitigné |
| **README** | renvoi spec interne neutralisé, badge/footer à jour |
| **Community files** | `SECURITY.md` + `CONTRIBUTING.md` ajoutés |
| **Tests** | 380 passed après renommage |

## [2.33.2] - 4 novembre 2026

### ⚡ Licence open source AGPLv3 + en-têtes SPDX

- Ajout de `LICENSE` (**GNU AGPLv3**) — le dépôt n'avait aucune licence ; le socle devient publiable en open source
- En-têtes SPDX (`AGPL-3.0-or-later` + copyright POULIDOR Audit & Développement) sur les **103 fichiers sources** (backend, frontend, outils)
- `.gitignore` : exclusion `.worktrees/` (worktrees d'agents, convention parc)

## [2.33.1] - 2 novembre 2026

### ⚡ Storage — save_bytes_at_path (restauration à chemin exact)

- **`StorageManager.save_bytes_at_path(data, relative_path)`** : écriture
  de bytes à un chemin relatif exact sous base_path (sous-dossiers compris),
  sans structure owner/category — la restauration de backup réécrit les
  fichiers métier à leur emplacement d'origine. Gardes anti-traversée
  doubles. Porté d'exemple-app (générique), TDD 6 cas.

## [2.33.0] - 1er novembre 2026

### ✨ Feature — deps métier apps fines + peerDeps React 19 (migration exemple-app, vague B8)

- **Dependencies runtime** : `sqlmodel`, `pandas`, `openpyxl`, `xlrd`, `typer`,
  `passlib[bcrypt]`, `bcrypt` embarqués dans l'image runtime — offline-first,
  une app fine ne pip installe pas au build (leçon 2.30.4). Bornes basses =
  versions qualifiées par la suite de tests d'exemple-app (1 419 verts).
  Recouvrement partiel avec l'extra `[datagen]` (pandas/openpyxl désormais
  en core) : l'extra reste utile pour numpy/scipy/odfpy.
- **peerDeps front** : `react`, `react-dom`, `@tanstack/react-query`,
  `lucide-react` passent en bornes basses (`>=18.2.0`, `>=5.62.0`,
  `>=0.460.0`) — un caret `^18.2.0` rejetait React 19 (ERESOLVE) au
  `npm install` des apps existantes migrées (exemple-app : React 19.2,
  lucide 0.562).
- Tests : `backend/tests/test_app_fine_deps.py` (8 cas — deps déclarées +
  bornes peers).

## [2.32.0] - 1er novembre 2026

### ✨ Feature — probe storage + extra `datagen` (upstream exemple-app, vague B8)

- **`hub_client._select_storage_dir`** : probe d'écriture réelle du répertoire
  storage (création d'un fichier temporaire au lieu du seul `mkdir`) — un
  répertoire existant mais non accessible en écriture passait l'import puis
  lâchait `PermissionError` au premier `open()` du lock (cas conteneur :
  `/app/storage` appuser, tests en root sans `CAP_DAC_OVERRIDE` effectif).
  Fallback `/tmp` inchangé ; test porté d'exemple-app 0.5.3 (3 cas).
- **Extra `[datagen]`** : stack data (pandas, numpy, scipy <1.18 — pin kstest
  du profiler, openpyxl, odfpy) déclarée en `optional-dependencies` du
  pyproject et **embarquée dans l'image runtime** (`images/api/Dockerfile`,
  liste extraite par tomllib côté builder) : offline-first, une app fine ne
  peut pas pip installer au build — leçon 2.30.4 appliquée (runtime, jamais
  optional non installé). Utilisateurs cibles : exemple-app (masking,
  synthesis, profiler), règle de parc `data-generate`.

## [2.31.0] - 1er novembre 2026

### ✨ Feature — extras de backup (`register_backup_extra_files`)

- **`register_backup_extra_files([{path, arcname, required}])`** (exporté par
  `hub_socle`) : l'app déclare des fichiers utiles hors DB et hors uploads
  (cas exemple-app : `/app/storage/coverage_state.json`). Validation stricte à
  l'enregistrement : arcname sans traversal/dupliqué (`[A-Za-z0-9._-]`),
  path obligatoire — `ValueError` sinon.
- **Backup** : chaque extra existant est streamé dans le ZIP sous
  `extra/<arcname>` (chunks 1 Mo, RAM bornée) ; listé dans
  `metadata.extra_files` (arcname, path, size_bytes). Un extra `required`
  absent → échec 500 AVANT toute écriture du ZIP ; optionnel absent → ignoré
  (log info). Réponse `POST /backup` enrichie (`extra_files_count`).
- **Estimate** : clé `extra_files` (`arcname`, `path`, `exists`, `size_bytes`).
- **Restore** : chaque `extra/<arcname>` du ZIP est réécrit à son path
  d'origine (mkdir -p + écriture atomique tmp+`os.replace`), cible résolue
  via les metadata du backup ; échec → `warnings`, jamais d'exception ;
  extra inconnu des metadata → warning. Réponse enrichie
  (`extra_files_restored`).
- **Contrat** : `_build_backup_zip_sync` retourne désormais
  `(files_added, extras_added)` (tuple) — appelants internes et tests
  streaming mis à jour.

## [2.30.7] - 1er novembre 2026

### ✨ Features — visibilité migrations + diagnostic M2M

- **`GET /api/migrations`** (admin) : liste le contenu de `schema_migrations`
  (version, filename, applied_at) — visibilité directe de l'état des migrations
  d'une app fine (socle 090+ et métier 001-08x), notamment après une montée de
  version du socle (roll des pins `APP_SOCLE_VERSION`).
- **Migration `091_outbox_index_target_slug.sql`** : index `outbox(target_slug)`
  pour le diagnostic M2M « qui appelle quel slug » (incident slugs renommés :
  lookup exact muet → appels silencieusement inopérants). Additif, idempotent,
  ne touche pas au schéma existant.

### 🧪 Banc de confiance parc

Première montée de socle testée en rollout sur l'ensemble des apps fines
(canary-socle d'abord, puis les 6 autres, vérifications entre chaque).

## [2.30.6] - 1er novembre 2026

### 📄 Docs — REX migrations exemple-app 0.5.x + mon-app 0.22.0 (REFERENCE-APP-FINE)

Capitalisation des migrations app fine exemple-app et mon-app (vague B8) :

- **§2** : pattern tâche asyncio métier (scheduler/worker/sync périodique) —
  `create_task` dans `lifespan_extra`, `cancel` + `await` au `finally`.
- **§3** : stratégie proportionnée pour les gros métiers (95+ sites flush) —
  comportement fork préservé + override de test committant + canari porte le
  1ᵉʳ handler + dette documentée.
- **§8 (8 nouveaux pièges)** : `USER appuser` du socle persiste dans les
  layers (chown silencieux en échec) ; seeds de tests `flush`→`commit` ;
  instance `hub_client` réelle à neutraliser dans le conftest (référence
  directe des modules) ; champs Settings « morts » à revérifier par usage
  runtime ; helper app-side avec session autonome ; `make test-docker`
  `-n auto` = OOM 512M ; bump socle sans `sync_version.py` (image avec
  `__version.py` en retard).

## [2.30.5] - 1er novembre 2026
## [2.30.5] - 1er novembre 2026

### ⚡ Upstream exemple-app — CatchExceptionsMiddleware + cors_methods (pré-requis migration app fine)

Porté d'exemple-app 0.21.3 (upstream vague B8, avant sa migration app fine) :

- **`hub_socle/middlewares.py`** : `CatchExceptionsMiddleware` — une exception
  non gérée renvoie un **500 JSON** retraversé par CORS (en-têtes présents).
  Ajouté PAR DÉFAUT par `create_app`, positionné plus **interne** que
  CORSMiddleware (ordre inversé = 500 sans en-têtes, masquée côté navigateur
  comme « CORS Missing Allow Origin »). Test `tests/test_middlewares.py`.
- **`create_app(cors_methods=...)`** : personnalise `allow_methods` du
  CORSMiddleware (défaut inchangé GET/POST/PUT/DELETE/OPTIONS) — une app qui
  expose du PATCH passe sa liste (exemple-app : toggle de visibilité).

Suite socle : 346 passed (331 + 5 portés). Aucun changement pour les apps
existantes sans PATCH ni test sur le format 500 brut.

## [2.30.4] - 31 octobre 2026
## [2.30.4] - 31 octobre 2026

### 📦 Outils de test embarqués dans l'image runtime (make test-docker des apps fines)

Les deps de test (`pytest`, `pytest-asyncio`, `pytest-cov`, `pytest-xdist`,
`respx`) passent des optional-dependencies `dev` aux **dependencies runtime** :
`make test-docker` des apps fines exécute pytest DANS le conteneur api
(environnement fidèle à la prod), et l'offline-first interdit tout
`pip install` au build d'une app fine. La section `dev` du `pyproject` est
supprimée (l'install editable du socle apporte tout). Gap détecté par la
migration `exemple-app` — le canari avait la même cible cassée. Coût image :
~6 Mo.

## [2.30.3] - 31 octobre 2026

### 📦 Upstream deps — croniter + respx + pytest-xdist (pré-requis migration exemple-app)

Ajout de dépendances au paquet `hub-socle` portées par l'app `exemple-app` 0.4.2
(upstream vague B8, avant sa migration app fine) :

- **Runtime** : `croniter>=2.0.0,<4.0` — parsing/évaluation des cron du
  scheduler métier (pattern `scheduler_loop`, réutilisable par toute app fine
  avec des tâches planifiées).
- **Dev** : `pytest-xdist>=3.6.0,<4.0` (parallélisation `make test`),
  `respx>=0.21.0` (mock httpx des fetchers M2M).

Aucun changement de code — image reconstruite pour intégrer les deps.

## [2.30.2] - 31 octobre 2026

### 📄 Docs — retour d'expérience migration exemple-app (REFERENCE-APP-FINE)

Capitalisation de la migration app fine exemple-app 0.17.0 (vague B8) :

- **§2 (nouveau)** : « Migrations SQL de l'app : auto-appliquées, pas de
  migration_hooks » — le socle applique `/app/migrations` (fusion triée,
  `schema_migrations` partagée → continuité fork) ; les hooks tournent AVANT
  `init_db` (un ALTER y échoue sur base neuve) ; seeds → `lifespan_extra`.
- **§3** : audit `flush()` sans `commit()` pour les handlers fork (teardown
  socle après la réponse — écritures invisibles avec l'override de test).
- **§8 (5 nouveaux pièges)** : volumes d'une app migrée (préserver les noms
  historiques explicites), `APP_SLUG` réel ≠ slug déduit du fork (lire
  `/api/health`), `flush()` sans commit, slugs M2M renommés
  (`resolve_service_slug` + sonde réelle), mocks de tests métier
  (`resolve_service_slug` AsyncMock + constantes, pas de littéraux).

## [2.30.1] - 31 octobre 2026

### 📄 Hygiène de release — lap de version + rattrapages CHANGELOG
- **Lap de version corrigé** : la release docs (initialement bumpée 2.29.4,
  e904786) partait d'une branche créée avant la sortie de 2.30.0 → VERSION
  était redescendue à 2.29.4 sur main (régression). Réalignée en 2.30.1.
- Rattrapage CHANGELOG : la release **2.30.0** (78c5e96) avait été mergée sans
  entrée → entrée rétroactive ci-dessous ; idem pour **2.29.2** (8527efb),
  entrée rétroactive ajoutée plus bas.
- Badge de version du README resté en 2.25.0 (dérive) → aligné sur la version
  courante.

## [2.30.0] - 31 octobre 2026

### ✨ INITIALISE --github / --adopt (intégration GitHub du template)
- `INITIALISE --github <org>` : création du repo distant + push du clone.
- `INITIALISE --adopt` : reprendre un clone template existant.
- (Entrée rétroactive — release mergée sans CHANGELOG.)

## [2.29.3] - 31 octobre 2026

### ⚡ Restauration silencieuse de session + auto-SSO au boot (frontend)
- AuthContext : au démarrage, refresh silencieux du refresh_token stocké quand l'access token est expiré — plus d'écran « Se connecter via le Hub » affiché alors que la session est valide (cas nominal après lancement depuis le Hub, qui fournit access_token + refresh_token).
- Sans aucun token local : auto-SSO vers le Hub — retour immédiat avec token si une session dashboard existe, sinon écran de login du Hub (comportement SSO standard). Garde-fous anti-boucle : une seule tentative par onglet (sessionStorage), jamais si le retour portait ?error=, jamais si le Hub est injoignable (sonde /api/health/detailed de l'app).
- refreshAccessToken(quiet=True) : échec 401 en restauration → purge locale SANS redirection logout (l'ancien comportement éjectait vers le Hub avec ?action=logout).
- Nouveaux états exposés restoring / ssoChecking : les apps affichent « Connexion au Hub... » pendant le boot d'auth, aucun flash de l'écran de connexion. Le garde SSO est levé dès qu'une session est établie.
- Banc : validé sur mon-app + Hub réel (auto-SSO, anti-boucle, chaîne refresh mort → purge → SSO, retour sans token → écran de connexion direct).

## [2.29.2] - 31 octobre 2026

### ⚡ Backup sync-from-hub : JSON body (422 Hub)
- `sync_from_hub` (routes/backup.py) appelait `call_hub_endpoint` avec
  `data=` : le body partait en form-encoded et le Hub répondait **422**.
  Corrigé en `json=` (+ test de régression `test_backup_sync_from_hub.py`).
- Trouvé par le canari canary-socle (commit 8527efb, mergé sans entrée
  CHANGELOG à l'époque — voir [2.29.4]).

## [2.29.1] - 30 octobre 2026

### 📄 Docs (release docs-only)

- `docs/REFERENCE-APP-FINE.md` : le canari `canary-socle` existe de nouveau,
  à jour du socle — `APPS/canary-socle` (module `validation/` 12 checks,
  banc E2E `scripts/banc/`, exit code CI, E2E 9 pass / 3 warn attendus).
  Le pin des apps reste 2.29.0 (aucun changement de code socle ; image
  2.29.1 reconstruite à la prochaine release utile).

## [2.29.0] - 30 octobre 2026

### ⚡ Upstream des extensions d'exemple-app + mon-app (pré-requis vague B8-1)

Les deux apps de la première vague de migration app fine portaient des
correctifs/extensions génériques — elles vivent désormais au socle, chacune
avec ses tests portés (suite 323 → 342).

- **Restore clear_existing FK-safe** (`routes/backup.py`) : phase de vidage
  en ordre topologique INVERSE avec savepoint par DELETE — un parent
  supprimé avant ses enfants ne viole plus la FK et n'abort plus la
  transaction PostgreSQL entière (bugs exemple-app 06/09 et
  mon-app 24/10). `fk_deps` calculé une seule fois avant le clear
  et réutilisé pour l'ordre d'import.
- **`require_role_or_service(min_role)`** (`auth.py`) : endpoints accessibles
  aux users avec le rôle requis ET aux service accounts M2M. Fail-closed
  (ValueError sur rôle inconnu).
- **Claim JWT `roles`** (`TokenPayload.roles`) + `is_service_account()`
  étendu : type de token, claim global `service_account`, ou rôle app
  littéral `service` (port exemple-app).
- **`hub_client.resolve_service_slug(base_slug)`** : résolution des slugs
  suffixés par environnement (`mon-app` → `mon-app-lab` en lab),
  préférence au suffixe de APP_SLUG, cache — sans elle les syncs
  inter-apps sont silencieusement inopérants en lab (port mon-app).
- **Credentials M2M depuis l'env** (`hub_client` + `config`) : fallback
  `M2M_CLIENT_ID`/`M2M_CLIENT_SECRET` quand aucun fichier credentials —
  version inconnue → register complet au premier boot (port exemple-app).

---

## [2.28.0] - 30 octobre 2026

### ⚡ Absorption des durcissements du template HUBapp (phase A de la conversion app fine)

Le template (2.34.0) portait des correctifs que le socle n'avait pas — ils
vivent désormais en un seul exemplaire, dans le socle. Chaque absorption est
livrée avec ses tests (portés du template) : suite 256 → 312 tests.

- **Auth JWKS durcie** (`auth.py`) : cache local `{kid: PEM}` alimenté par
  les fetchs asynchrones — `decode_token()` ne fait JAMAIS de réseau (fin du
  fetch urllib bloquant dans la boucle asyncio à chaque kid inconnu) ;
  `initialize()`/`refresh_jwks_cache()` via `asyncio.to_thread` + verrou
  anti-stampede ; `_decode_token_resilient()` (refresh hors boucle + 1 seul
  retry, 401 propre en échec) ; `require_role()` fail-closed (`ValueError`
  sur rôle inconnu — une typo n'autorise plus tout le monde). Nouvelle
  exception `JWKSKeyUnknownError`.
- **Migrations strictes** (`database.py`) : splitter SQL conscient des
  chaînes quotées et des apostrophes dans les commentaires (bug 2.30.2 que
  le `sql.split(';')` réintroduisait) ; une migration partiellement échouée
  n'est PLUS marquée appliquée (log ERROR, re-jouée au boot — idempotence
  exigée) ; `apply_migrations(migrations_dir=..., engine=...)` injectable
  pour les tests ; multi-dossiers socle 090+ / app 001-08x conservé.
- **Storage confiné** (`storage.py`) : `_get_file_path` résout et refuse
  toute sortie de `base_path` (owner/category dégénérés refusés) ;
  `_sanitize_path` neutralise les `..` consécutifs ; `delete_file` confiné
  (une traversée `../` ne supprime plus hors storage) ; `import_file` lit
  la source en `aiofiles` (plus aucun `open()` bloquant).
- **Outbox crash-safe** (`outbox.py`) : le claim `in_progress` pose un
  heartbeat `next_retry_at` (+600 s) — un message interrompu par un
  crash/restart est REPRIS au lieu d'être perdu ; `FOR UPDATE SKIP LOCKED`
  (deux workers ne prennent plus le même message, PostgreSQL) ; fix dead
  code dans `cleanup_old_messages` (log inatteignable après `return`).
- **hub_client** : le fichier credentials passe à 3 lignes (version de
  l'app au dernier enregistrement effectif) — `register()` détecte une
  montée de version et refait un enregistrement complet (rotation M2M) ;
  fichier legacy 2 lignes toléré (version inconnue → ré-enregistrement).
  Ancres `depends.yaml` élargies conservées.
- **Backup download en streaming** (`routes/backup.py`) : `FileResponse`
  depuis le disque via `resolve_path` — le ZIP n'est plus chargé en RAM
  (`BytesIO` → OOM sur gros backups).
- **Allowlist IA `m2m_share`** (nouveau module + `m2m_share.yaml.example`) :
  `build_app_catalog(..., base_dir=...)` annote `shared: True` + bloc `ia`
  sur les endpoints déclarés — défaut fermé (sans YAML, rien n'est
  partagé), garde anti-fuite (path password|secret|credential|token
  refusé), `klass_effective` dérivé du verbe. Câblé dans l'endpoint
  `/api/m2m/catalog` : `base_dir` résolu depuis le cwd de l'app
  (`resolve_base_dir(cwd/main.py)` — jamais le package socle, installé en
  site-packages). Fusion avec les apports
  socle conservés : `EXCLUDED_PREFIXES` (`/api/admin`, `/api/dispatch/admin`)
  et `_extract_request_body` multipart/form-data.
- **Entrypoint** : `/app/DATA` ajouté à la liste des volumes réparés
  (opt-in root + fail-fast inchangés, gardes `[-d]` → apps sans DATA
  inchangées).
- **Pydantic v2** : `SettingsConfigDict`/`ConfigDict` (fin des `class
  Config` dépréciés, retraits prévus en pydantic v3).

Décisions de gouvernance associées (30/10/2026) : allowlist IA au socle ;
auth durcie absorbée en 2.28.0 avec banc de qualification exemple-app
obligatoire avant merge ; politique migrations = stricte ; outbox multi-
workers absorbé sous pin `sqlalchemy>=2.0.25,<2.1` (maintenu).

---

## [2.27.0] - 14 octobre 2026

### ⚡ Setting BACKUP_INCLUDE_FILES — exclure les binaires du backup (apps stockage)

- **Nouveau setting** `BACKUP_INCLUDE_FILES: bool = True` (Settings) :
  `false` exclut les binaires du volume du backup ZIP — celui-ci ne
  contient alors que la base (data.json : toutes les tables, dont
  `uploaded_files` avec les **chemins**). Cible : les apps STOCKAGE de
  fichiers (exemple-app, 26 Go admissibles) dont la donnée primaire
  est le volume lui-même — l'inclure dans le ZIP est redondant et
  inopérant. Défaut `True` inchangé : rétrocompatibilité totale des
  autres apps (le restore d'une app embarque ses documents).
- **Estimate aligné** : `files_size`/`files_count` à zéro quand exclus —
  l'estimation reflète le contenu réel du backup.
- **Restore** : aucune modification nécessaire — l'absence du dossier
  `files/` dans le ZIP restaure 0 fichier sans erreur (comportement
  existant vérifié).
- **Tests** : +2 (exclusion avec chemins conservés dans data.json ;
  défaut True inchangé) — suite complète **256 passed**.

---

## [2.26.0] - 14 octobre 2026

### ⚡ Backport template : backup/restore en streaming disque + auto-réparation volumes root (opt-in)

- **Backup ZIP en streaming disque** : fin du `io.BytesIO` (ZIP entier en
  RAM, OOM au-delà de ~150 Mo de données) — data.json écrit sur DISQUE
  table par table, lignes par batchs (`yield_per`, batch 1000) ; ZIP écrit
  sur disque (data.json copié par chunks 1 Mo, binaires streamés par le
  compresseur) ; stockage final par copie de chunks. **Format du backup
  inchangé** (data.json `{metadata, data}`) — contrat préservé. Interface
  `StorageManager` étendue de `resolve_path(relative_path)` et
  `import_file(src_path, filename, owner, category)` — alignée sur le
  template (gardes anti-traversée identiques à `read_file`).
- **Restore en streaming** : l'upload est streamé vers un fichier
  temporaire (chunks 8 Mo) et ZipFile lit depuis le disque — plus jamais
  le ZIP entier en RAM. Nettoyage garanti via `finally`.
- **Auto-réparation des volumes root (opt-in)** : gosu installé dans
  socle-api ; l'entrypoint gère un démarrage root (répare le propriétaire
  des volumes storage/uploads/data/certs → appuser, puis drop de
  privilèges **fail-fast** : refuse de tourner en root si
  SETUID/SETGID absents). **RÉTROCOMPATIBLE** : `USER appuser` conservé
  par défaut — les apps existantes ne changent pas. Opt-in par app :
  compose `user: "0"` + `cap_add: [CHOWN, SETUID, SETGID]` (pattern
  template ; incident exemple-app 2026-08-22 — PermissionError volumes
  root sans réparation possible en mode strict).
- **Pin SQLAlchemy <2.1** : la borne large `<3.0` résout désormais vers
  SA 2.1.x au build, qui casse le test outbox de concurrence (AsyncSession
  partagée, 3 ids uniques/10). Épinglé `>=2.0.25,<2.1` jusqu'à
  qualification SA 2.1 (drift constaté au build — cf. exemple-app
  1.7.0, pin identique côté app).
- **Tests** : +9 tests streaming (portage `test_backup_streaming.py` du
  template), fixtures backup/restore complétées (`resolve_path` /
  `import_file` réels adossés à un tmp dir) ; suite complète **254 passed**.
- Motivation : exemple-app (26 Go cumulés admissibles — backup RAM →
  OOM au prochain backup_all du coffre ; volumes root sans réparation).

---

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

- **Module `hub_transfert` (opt-in)** : client du service partagé de transfert de fichiers —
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
  (2026-09-13) sur `exemple-app-1`, `exemple-app-2` et `exemple-app-3`.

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
