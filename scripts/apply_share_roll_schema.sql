-- Explicit Crypto Manager maintenance after apply_nominal_leverage_schema.sql.
BEGIN;
SET LOCAL lock_timeout = '3s';

-- A null due date keeps automatic share changes off, even with a saved target.
CREATE TABLE IF NOT EXISTS cta_account_share_rolls (
    source_id text PRIMARY KEY REFERENCES cta_order_sources(source_id) ON DELETE CASCADE,
    target_leverage double precision NOT NULL CHECK (
        target_leverage > 0 AND target_leverage < 'Infinity'::double precision
    ),
    interval_days integer NOT NULL DEFAULT 7 CHECK (interval_days > 0),
    configured_by bigint REFERENCES cta_users(user_id),
    next_roll_ms bigint,
    last_roll_ms bigint,
    last_error text,
    CHECK (next_roll_ms IS NULL OR configured_by IS NOT NULL)
);

COMMIT;
