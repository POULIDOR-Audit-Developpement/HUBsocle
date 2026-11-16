-- app-skeleton : table app_items (CRUD métier minimal)
-- Appliquée automatiquement au boot par hub_client::database.apply_migrations
-- (table schema_migrations, format NNN_description.sql).
-- NB : "app_items" (PAS "items") — la table "items" appartient au modèle
-- démo du socle (hub_socle.models_core.Item).
CREATE TABLE IF NOT EXISTS app_items (
    id VARCHAR(36) PRIMARY KEY,
    name VARCHAR(255) NOT NULL,
    owner VARCHAR(100) NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_app_items_owner ON app_items (owner);
