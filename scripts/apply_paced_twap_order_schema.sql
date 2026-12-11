-- Apply to the Manager catalog before releasing paced TWAP configuration.
BEGIN;
ALTER TABLE cta_order_strategies
    ADD COLUMN twap_minutes integer NOT NULL DEFAULT 5,
    ADD CONSTRAINT cta_order_strategies_twap_minutes_check CHECK (twap_minutes IN (3, 5, 12, 30)),
    DROP CONSTRAINT cta_order_strategies_algorithm_check,
    ADD CONSTRAINT cta_order_strategies_algorithm_check
        CHECK (algorithm IN ('batch', 'pov', 'chase', 'ctaker', 'grid', 'paced_twap'));
COMMIT;
