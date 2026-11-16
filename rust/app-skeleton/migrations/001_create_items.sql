-- app-skeleton : table items démo — miroir du modèle socle
-- (hub_socle.models_core.Item). Appliquée au boot par
-- hub_client::database::apply_migrations (table schema_migrations, format
-- NNN_description.sql ; dossiers fusionnés : app 001-08x d'abord, crate
-- hub-client 090+ ensuite).
CREATE TABLE IF NOT EXISTS items (
    id BIGSERIAL PRIMARY KEY,
    title VARCHAR(255) NOT NULL,
    description TEXT,
    -- Visibilité : public = visible par tous, sinon owner + admins.
    is_public BOOLEAN NOT NULL DEFAULT FALSE,
    -- Propriétaire (username du token).
    owner VARCHAR(100) NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS ix_item_owner_is_public ON items (owner, is_public);
