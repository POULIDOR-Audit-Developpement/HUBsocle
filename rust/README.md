# rust/ — variante Rust du socle HUBsocle

Workspace Cargo de la variante Rust (plan « Variante Rust du template Hub »).
Crate `hub-client` : contrat Hub en Rust, parité stricte avec
`../backend/hub_socle/` (modules livrés au fil des tâches : config, clock,
logging, registry, m2m, auth, database…).

## Build & tests

```bash
cd rust
cargo build --offline          # deps déjà dans le Cargo.lock du repo
cargo test --offline -p hub-client
```

Les tests d'intégration `database` (`tests/test_database.rs`) exigent un
PostgreSQL : **sans `DATABASE_URL`, ils se sautent silencieusement** (suite
verte partout). Pour les lancer :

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
