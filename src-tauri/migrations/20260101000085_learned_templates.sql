-- Plan F5 (U-09, U-10): self-learning bank templates.
-- template_clusters: emails of one bank grouped by structural skeleton
-- (extraction/template_mining.rs). template_examples: trusted results for a
-- cluster (booked by a template, a grounded LLM answer, a user correction),
-- the input to synthesis; at most a handful per cluster. learned_templates:
-- a synthesised or seed template with its evidence record and lifecycle.
CREATE TABLE IF NOT EXISTS template_clusters (
    id TEXT PRIMARY KEY,
    bank_name TEXT NOT NULL,
    skeleton TEXT NOT NULL,
    token_count INTEGER NOT NULL,
    member_count INTEGER NOT NULL DEFAULT 0,
    first_seen DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
    last_seen DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
);
CREATE INDEX IF NOT EXISTS idx_template_clusters_bank
    ON template_clusters(bank_name, token_count);

CREATE TABLE IF NOT EXISTS template_examples (
    id TEXT PRIMARY KEY,
    cluster_id TEXT NOT NULL REFERENCES template_clusters(id) ON DELETE CASCADE,
    observation_id TEXT,
    source TEXT NOT NULL CHECK(source IN ('template', 'llm', 'user', 'fixture')),
    body TEXT NOT NULL,
    labels_json TEXT NOT NULL,
    created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
    UNIQUE(cluster_id, observation_id)
);

CREATE TABLE IF NOT EXISTS learned_templates (
    id TEXT PRIMARY KEY,
    cluster_id TEXT REFERENCES template_clusters(id) ON DELETE SET NULL,
    bank_name TEXT NOT NULL,
    pattern_json TEXT NOT NULL,
    origin TEXT NOT NULL CHECK(origin IN ('learned', 'seed')),
    status TEXT NOT NULL CHECK(status IN ('shadow', 'active', 'trusted', 'flagged', 'retired')),
    agreements INTEGER NOT NULL DEFAULT 0,
    disagreements INTEGER NOT NULL DEFAULT 0,
    last_matched_at DATETIME,
    created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
);
CREATE INDEX IF NOT EXISTS idx_learned_templates_bank ON learned_templates(bank_name, status);
