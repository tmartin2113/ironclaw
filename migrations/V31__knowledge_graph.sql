CREATE TABLE kg_entities (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    user_id TEXT NOT NULL,
    name TEXT NOT NULL,                 -- canonical display name
    slug TEXT NOT NULL,                 -- normalized: lowercase, [a-z0-9_]+
    entity_type TEXT NOT NULL DEFAULT 'unknown',  -- open set: person|project|service|tool|host|place|org|concept|animal|unknown|...
    properties JSONB NOT NULL DEFAULT '{}',
    embedding VECTOR,                   -- nomic embedding of "name (type)"; nullable, backfillable
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    CONSTRAINT kg_unique_slug_per_user UNIQUE (user_id, slug)
);

CREATE TABLE kg_entity_aliases (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    entity_id UUID NOT NULL REFERENCES kg_entities(id) ON DELETE CASCADE,
    user_id TEXT NOT NULL,              -- denormalized for direct alias lookup
    alias TEXT NOT NULL,
    alias_slug TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    CONSTRAINT kg_unique_alias_per_user UNIQUE (user_id, alias_slug)
);

CREATE TABLE kg_facts (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    user_id TEXT NOT NULL,
    subject_id UUID NOT NULL REFERENCES kg_entities(id),
    predicate TEXT NOT NULL,            -- normalized snake_case
    object_id UUID REFERENCES kg_entities(id),      -- entity object, XOR
    object_value TEXT,                              -- literal object ("62 GiB")
    valid_from TIMESTAMPTZ,             -- NULL = unbounded past / unknown start
    valid_to TIMESTAMPTZ,               -- NULL = currently true
    recorded_at TIMESTAMPTZ NOT NULL DEFAULT NOW(), -- transaction time (when learned)
    superseded_by UUID REFERENCES kg_facts(id),     -- change chain; set when closed by supersession
    confidence REAL NOT NULL DEFAULT 1.0,
    source TEXT NOT NULL,               -- 'agent_tool' | 'auto_extract' | 'import'
    provenance JSONB NOT NULL DEFAULT '{}',         -- {conversation_id, session_path, note}
    CONSTRAINT kg_object_xor CHECK ((object_id IS NULL) <> (object_value IS NULL))
);

CREATE INDEX idx_kg_facts_subject ON kg_facts(user_id, subject_id);
CREATE INDEX idx_kg_facts_object  ON kg_facts(user_id, object_id) WHERE object_id IS NOT NULL;
CREATE INDEX idx_kg_facts_pred    ON kg_facts(user_id, predicate);
CREATE INDEX idx_kg_facts_open    ON kg_facts(user_id, subject_id, predicate) WHERE valid_to IS NULL;
CREATE INDEX idx_kg_aliases_lookup ON kg_entity_aliases(user_id, alias_slug);
