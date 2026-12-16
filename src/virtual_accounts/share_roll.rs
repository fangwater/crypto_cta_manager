//! Resize existing allocations only. Never modify a Virtual definition or
//! re-enable a stopped binding as a side effect of automatic rolling.
use super::*;

pub(crate) struct Plan {
    pub bindings: Vec<VirtualBinding>,
    pub follows: Vec<AccountFollow>,
    pub changed: bool,
}

fn scaled(value: f64, factor: f64) -> Result<f64> {
    let cents = value * factor * 100.0;
    ensure!(
        cents.is_finite() && cents >= 0.0 && cents < (1_u64 << 52) as f64,
        "调整后的份数或倍率超出有效范围"
    );
    // A binary multiply/divide round trip can put an exact hundredth
    // (e.g. 0.29) a few ULPs below the integer boundary.
    let nearest = cents.round();
    let units = if (cents - nearest).abs() <= 4.0 * f64::EPSILON * cents {
        nearest
    } else {
        cents.floor()
    };
    Ok(units / 100.0)
}

pub(crate) async fn plan(
    tx: &mut Transaction<'_, Postgres>,
    source: &str,
    target_usdt: f64,
) -> Result<Plan> {
    ensure!(
        target_usdt.is_finite() && target_usdt > 0.0,
        "目标名义金额无效"
    );
    let pending: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM cta_follow_publish_queue WHERE source_id = $1)",
    )
    .bind(source)
    .fetch_one(&mut **tx)
    .await?;
    ensure!(!pending, "上次配置仍在同步");
    let rows = sqlx::query(
        "SELECT b.binding_name, b.position_strategy_name, b.order_strategy_name, b.shares, a.amount_per_share_usdt
         FROM cta_account_strategy_bindings b
         LEFT JOIN cta_position_strategy_nominal_amounts a ON a.strategy_name = b.position_strategy_name
         WHERE b.source_id = $1 AND b.shares > 0 ORDER BY b.binding_name",
    ).bind(source).fetch_all(&mut **tx).await?;
    let mut active = BTreeMap::new();
    let mut nominal = 0.0;
    for row in rows {
        let binding = VirtualBinding {
            binding_name: row.try_get("binding_name")?,
            position_strategy_name: row.try_get("position_strategy_name")?,
            order_strategy_name: row.try_get("order_strategy_name")?,
            shares: row.try_get("shares")?,
        };
        let amount = row
            .try_get::<Option<f64>, _>("amount_per_share_usdt")?
            .context("启用策略的每份金额未配齐")?;
        nominal += binding.shares * amount;
        active.insert(binding.binding_name.clone(), binding);
    }
    ensure!(
        nominal.is_finite() && nominal > 0.0,
        "缺少有效的账户名义金额"
    );
    let factor = target_usdt / nominal;
    ensure!(factor.is_finite() && factor > 0.0, "缩放比例无效");
    let mut follows = load_follows(tx, source).await?;
    let mut changed = false;
    let bindings = if follows.is_empty() {
        let mut bindings: Vec<_> = active.into_values().collect();
        for binding in &mut bindings {
            let next = scaled(binding.shares, factor)?;
            changed |= next != binding.shares;
            binding.shares = next;
        }
        bindings
    } else {
        let templates = graph::expand(&graph::load(tx).await?)?;
        let current: BTreeMap<_, _> = combined_bindings(&follows, &templates)?
            .into_iter()
            .filter(|b| b.shares > 0.0)
            .map(|b| (b.binding_name.clone(), b))
            .collect();
        ensure!(
            current == active,
            "Virtual 组合与实际绑定不一致，请先同步配置"
        );
        for follow in &mut follows {
            let next = scaled(follow.multiplier, factor)?;
            changed |= next != follow.multiplier;
            follow.multiplier = next;
        }
        combined_bindings(&follows, &templates)?
            .into_iter()
            .filter(|b| active.contains_key(&b.binding_name))
            .collect()
    };
    Ok(Plan {
        bindings,
        follows,
        changed,
    })
}

pub(crate) async fn apply(
    tx: &mut Transaction<'_, Postgres>,
    source: &str,
    plan: &Plan,
    at_us: i64,
    actor: &crate::auth::AuthUser,
) -> Result<()> {
    for follow in &plan.follows {
        sqlx::query(
            "UPDATE cta_account_follows SET multiplier = $3, updated_at_us = $4
             WHERE source_id = $1 AND virtual_id = $2 AND multiplier <> $3",
        )
        .bind(source)
        .bind(&follow.virtual_id)
        .bind(follow.multiplier)
        .bind(at_us)
        .execute(&mut **tx)
        .await?;
    }
    materialize(
        tx,
        source,
        &plan.bindings,
        1.0,
        at_us,
        false,
        Some(actor),
        "share_roll",
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floors_only_the_top_level_and_preserves_hundredths() {
        assert_eq!(scaled(1.0, 2.78999).unwrap(), 2.78);
        assert_eq!(scaled(0.29, 1.0).unwrap(), 0.29);
        assert_eq!(scaled(2.0, 0.309999999).unwrap(), 0.61);
        assert_eq!(scaled(0.0, 123.0).unwrap(), 0.0);
        assert_eq!(scaled(0.01, 0.99).unwrap(), 0.0);
        assert!(scaled(1.0, f64::INFINITY).is_err());
    }
}
