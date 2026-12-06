# ============================================================
# HUBsocle — Makefile du socle (cible de contrat backend-agnostique)
# ============================================================
# La suite tests/contract/ est du HTTP noir : elle s'adresse à N'IMPORTE
# QUELLE app fine sur socle (canari Python `canary-socle` OU variante
# Rust `canary-rust`) et prouve la parité des shapes d'API (T13).
#
# Variables d'environnement (lues par tests/contract/conftest.py) :
#   CONTRACT_BASE_URL     base de l'app ciblée (ex. http://localhost:46901)
#   CONTRACT_ADMIN_TOKEN  jeton Hub d'un user ayant le rôle admin SUR
#                         l'app ciblée (POST /api/auth/token puis
#                         assignation /api/users/{id}/apps — pattern banc
#                         APPS/canary-socle/scripts/banc/)
#   CONTRACT_USER_TOKEN   optionnel — jeton SANS rôle sur l'app (tests 403)
#
# Exemple :
#   export CONTRACT_BASE_URL=http://localhost:46901
#   export CONTRACT_ADMIN_TOKEN=$(python3 scripts/… | …)   # cf. banc
#   make test-contract

PYTHON ?= python3

.PHONY: test-contract

test-contract: ## Suite de contrat backend-agnostique (CONTRACT_BASE_URL + CONTRACT_ADMIN_TOKEN requis, skip gracieux sinon)
	@if [ -z "$$CONTRACT_BASE_URL" ] || [ -z "$$CONTRACT_ADMIN_TOKEN" ]; then \
		echo "⏭️  SKIP test-contract — CONTRACT_BASE_URL / CONTRACT_ADMIN_TOKEN absents."; \
		echo "   Procédure :"; \
		echo "     1. export CONTRACT_BASE_URL=http://localhost:46901   # app cible (canary-rust) ou :46900 (canary-socle)"; \
		echo "     2. jeton admin Hub (user avec rôle admin sur l'app cible) :"; \
		echo "        curl -s -X POST -H 'Content-Type: application/x-www-form-urlencoded' \\"; \
		echo "             -d 'grant_type=password&username=<admin>&password=<mot-de-passe>' \\"; \
		echo "             http://<hub>:8000/api/auth/token | python3 -c 'import json,sys; print(json.load(sys.stdin)[\"access_token\"])'"; \
		echo "        (assigner le rôle : POST /api/users/<id>/apps {\"assignments\":[{\"app_id\":<id>,\"role\":\"admin\"}]})"; \
		echo "     3. export CONTRACT_ADMIN_TOKEN=<jeton>  CONTRACT_USER_TOKEN=<jeton sans rôle, optionnel>"; \
		echo "     4. make test-contract"; \
		exit 0; \
	fi; \
	$(PYTHON) -m pytest tests/contract -v

# ============================================================
# Toolchain Rust du socle (rust/) — mêmes vérifications que le job `rust`
# de la CI. Avant tout push sur le code Rust : `make rust-check` doit être
# vert. Sous `-D warnings`, tout avertissement de clippy échoue la cible.
# ============================================================

.PHONY: rust-fmt rust-clippy rust-test rust-check

rust-fmt: ## Vérifier le formatage du workspace Rust (rustfmt, rien n'est réécrit)
	cd rust && cargo fmt --all --check

rust-clippy: ## Clippy sur tout le workspace Rust — tout avertissement est une erreur
	cd rust && cargo clippy --workspace --all-targets --locked -- -D warnings

rust-test: ## Tests du workspace Rust (ceux à base de données se sautent sans DATABASE_URL)
	cd rust && cargo test --workspace --locked

rust-check: rust-fmt rust-clippy rust-test ## Les trois vérifications Rust, dans l'ordre — vert avant tout push
