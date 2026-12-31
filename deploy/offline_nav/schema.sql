-- Labels of the offline NAV page. Applied only by `pg.sh init`, never at startup.
CREATE TABLE labels (
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    source_id TEXT NOT NULL,
    ts_ms BIGINT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('strategy', 'fee', 'other')),
    text TEXT NOT NULL CHECK (char_length(text) BETWEEN 1 AND 200),
    created_by TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX labels_by_account ON labels (source_id, ts_ms);
