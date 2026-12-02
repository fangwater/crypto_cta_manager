BEGIN;

CREATE TABLE cta_strategy_opening_restatements (
    source_id text NOT NULL,
    snapshot_ts_us bigint NOT NULL,
    restatement jsonb NOT NULL CHECK (jsonb_typeof(restatement) = 'object'),
    note text NOT NULL CHECK (length(note) > 0),
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (source_id, snapshot_ts_us),
    FOREIGN KEY (source_id, snapshot_ts_us)
        REFERENCES cta_strategy_position_snapshots(source_id, snapshot_ts_us)
);

-- The maintenance connection can own the new audit table while the Manager
-- runtime owns and reads the existing snapshots.
DO $$
DECLARE
    snapshot_owner name;
BEGIN
    SELECT pg_get_userbyid(relowner) INTO STRICT snapshot_owner
    FROM pg_class
    WHERE oid = 'cta_strategy_position_snapshots'::regclass;
    IF snapshot_owner <> current_user THEN
        EXECUTE format('GRANT SELECT ON cta_strategy_opening_restatements TO %I', snapshot_owner);
    END IF;
END
$$;

COMMIT;
