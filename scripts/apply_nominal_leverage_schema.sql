-- Explicit Manager PostgreSQL maintenance before enabling nominal leverage.
BEGIN;
SET LOCAL lock_timeout = '3s';

CREATE TABLE IF NOT EXISTS cta_position_strategy_nominal_amounts (
    strategy_name text PRIMARY KEY REFERENCES cta_position_strategies(strategy_name) ON DELETE CASCADE,
    amount_per_share_usdt double precision NOT NULL CHECK (
        amount_per_share_usdt > 0 AND amount_per_share_usdt < 'Infinity'::double precision
    )
);

CREATE TABLE IF NOT EXISTS cta_account_nominal_leverage (
    source_id text PRIMARY KEY REFERENCES cta_order_sources(source_id) ON DELETE CASCADE,
    enabled boolean NOT NULL DEFAULT false
);

COMMIT;
