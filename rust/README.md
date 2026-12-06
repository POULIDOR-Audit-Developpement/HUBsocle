# rust/ — variante Rust du socle HUBsocle

Workspace Cargo de la variante Rust (plan « Variante Rust du template Hub »).
Crate `hub-client` : contrat Hub en Rust, parité stricte avec
`../backend/hub_socle/` (modules livrés au fil des tâches : config, clock,
logging, registry, m2m, auth, database…).
Crate `app-skeleton` : squelette d'app fine (items démo, miroir canari
`canary-socle`) — la référence de TOUTE app générée par
`INITIALISE.py --backend rust` (une copie tokenisée part en `backend/` de
l'app ; les tests, eux, vivent ici).

## Build & tests

```bash
cd rust
cargo build --offline          # deps déjà dans le Cargo.lock du repo
cargo test --offline -p hub-client
cargo test --offline -p app-skeleton   # squelette (items démo, 7 tests canari)
```

Avant tout push sur le code Rust, `make rust-check` — depuis la racine
HUBsocle — doit être vert. C'est ce que fait le job `rust` de la CI :

```bash
make rust-check      # rust-fmt, puis rust-clippy, puis rust-test
make rust-clippy     # chacune des trois cibles s'utilise aussi seule
```

Sous `-D warnings`, tout avertissement — de clippy comme de rustc — devient
une erreur : la cible échoue au lieu de laisser passer une ligne que personne
ne lit. Un push ne peut donc pas ajouter d'avertissement ; les seules
exceptions sont des `#[allow]` explicites, posés à la main à l'endroit motivé.

Les tests d'intégration `database` (`tests/test_database.rs`) et les tests
CRUD du squelette (`app-skeleton/tests/test_items.rs`, dont le test
2-sessions) exigent un PostgreSQL : **sans `DATABASE_URL`, ils se sautent
silencieusement** (suite verte partout). Pour les lancer :

```bash
# PostgreSQL jetable (aucune base du parc touchée : les tests créent puis
# suppriment leur base hub_client_test_<ns>)
docker run -d --rm --name hub-rust-test-pg \
  -e POSTGRES_PASSWORD=testpw -e POSTGRES_USER=test \
  -p 127.0.0.1:15433:5432 postgres:16-alpine

# NB : le mot de passe de l'URL doit matcher POSTGRES_PASSWORD (testpw).
export DATABASE_URL="postgresql://test:testpw@127.0.0.1:15433/postgres"
cargo test -p hub-client --test test_database

docker stop hub-rust-test-pg   # à la fin
```

Notes :
- `DATABASE_URL` pointe vers une instance PostgreSQL de test jetable ; chaque
  test crée sa propre base et la drop (`WITH (FORCE)`) en fin de test. Un test
  en échec peut laisser une base `hub_client_test_*` : les purger manuellement
  est sans risque.
- Alternative : `HUB_TEST_DATABASE_URL` (même sémantique, priorité à
  `DATABASE_URL`).
- Le cache disque JWKS des tests `auth` est redirigé vers un tmpdir — aucun
  fichier n'est écrit hors conteneur.
