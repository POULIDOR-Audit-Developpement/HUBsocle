-- SPDX-License-Identifier: AGPL-3.0-or-later
-- Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

-- 2.30.7 : index outbox(target_slug)
-- Diagnostic M2M « qui appelle quel slug » — incident slugs renommés
-- (lookup exact muet → appels silencieusement inopérants, cf. REFERENCE-APP-FINE.md).
-- Idempotent, additif ; l'outbox est purgée régulièrement (cleanup 2.27).
CREATE INDEX IF NOT EXISTS idx_outbox_target_slug ON outbox(target_slug);
