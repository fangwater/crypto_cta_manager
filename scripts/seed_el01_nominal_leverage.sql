-- Initial el01 configuration only, after apply_nominal_leverage_schema.sql.
BEGIN;
SET LOCAL lock_timeout = '3s';

CREATE TEMPORARY TABLE nominal_seed_strategies ON COMMIT DROP AS
SELECT p.strategy_name
FROM cta_position_strategies p
WHERE lower(p.strategy_name) NOT LIKE 'rbf%'
  AND EXISTS (
      SELECT 1 FROM cta_users u
      WHERE u.username IN ('dzy', 'shaokai')
        AND (
            u.user_id = p.created_by_user_id
            OR EXISTS (
                SELECT 1 FROM cta_position_strategy_managers m
                WHERE m.strategy_name = p.strategy_name AND m.user_id = u.user_id
            )
            OR EXISTS (
                SELECT 1 FROM cta_position_strategy_grants g
                WHERE g.strategy_name = p.strategy_name AND g.user_id = u.user_id
                  AND g.access_level = 'configure'
            )
        )
  );

INSERT INTO cta_position_strategy_nominal_amounts (strategy_name, amount_per_share_usdt)
SELECT strategy_name, 10000 FROM nominal_seed_strategies
ON CONFLICT (strategy_name) DO NOTHING;

INSERT INTO cta_account_nominal_leverage (source_id, enabled)
SELECT DISTINCT s.source_id, true
FROM cta_order_sources s
JOIN cta_account_strategy_bindings b USING (source_id)
JOIN nominal_seed_strategies p ON p.strategy_name = b.position_strategy_name
WHERE s.enabled AND b.shares > 0
  AND s.venue_label IN ('binance-futures', 'okex-futures', 'bybit-futures', 'bitget-futures')
ON CONFLICT (source_id) DO NOTHING;

COMMIT;
