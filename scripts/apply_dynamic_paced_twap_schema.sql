-- Per-publication Paced TWAP duration. NULL follows the bound order template.
-- Apply to Crypto and CN Manager databases before starting the new binaries.
BEGIN;
SET LOCAL lock_timeout = '5s';
ALTER TABLE cta_position_strategies
    ADD COLUMN IF NOT EXISTS paced_twap_minutes integer,
    DROP CONSTRAINT IF EXISTS cta_position_strategies_paced_twap_minutes_check,
    ADD CONSTRAINT cta_position_strategies_paced_twap_minutes_check
        CHECK (paced_twap_minutes BETWEEN 1 AND 60);
COMMIT;
