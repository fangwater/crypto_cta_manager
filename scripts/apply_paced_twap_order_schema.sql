-- Supports both pre-Paced catalogs and catalogs with fixed minute presets.
BEGIN;
SET LOCAL lock_timeout = '5s';
ALTER TABLE cta_order_strategies
    ADD COLUMN IF NOT EXISTS twap_minutes integer NOT NULL DEFAULT 5,
    DROP CONSTRAINT IF EXISTS cta_order_strategies_twap_minutes_check,
    ADD CONSTRAINT cta_order_strategies_twap_minutes_check CHECK (twap_minutes > 0),
    DROP CONSTRAINT cta_order_strategies_algorithm_check,
    ADD CONSTRAINT cta_order_strategies_algorithm_check
        CHECK (algorithm IN ('batch', 'pov', 'chase', 'ctaker', 'grid', 'paced_twap'));
COMMIT;
