use super::*;
use crate::virtual_accounts::share_roll;
use anyhow::ensure;

const DAY_MS: i64 = 86_400_000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::web) struct SaveRoll {
    enabled: bool,
    interval_days: i32,
    target_leverage: f64,
}

fn next_date(now: i64, days: i32) -> Option<i64> {
    let next = now.checked_add(i64::from(days).checked_mul(DAY_MS)?)?;
    (days > 0 && next <= 8_640_000_000_000_000).then_some(next)
}

pub(in crate::web) async fn save_roll(
    State(state): State<WebState>,
    Extension(user): Extension<AuthUser>,
    Path(source_id): Path<String>,
    Json(request): Json<SaveRoll>,
) -> Result<Response, ApiError> {
    let Some(source) = state
        .config
        .sources
        .iter()
        .find(|s| s.id == source_id && supports_account(s, &state.config))
    else {
        return Ok(not_found("account does not support nominal leverage"));
    };
    if !request.target_leverage.is_finite() || request.target_leverage <= 0.0 {
        return Ok(bad_request("目标名义杠杆率必须为有限正数".into()));
    }
    let _guard = state.configuration_lock.read().await;
    let configured = state.config.sources.iter().map(|s| s.id.clone()).collect();
    if !manager_source_access(&state.pool, &user, &configured, &state.config)
        .await?
        .configure
        .contains(&source_id)
    {
        return Ok(forbidden("account configure permission required"));
    }
    let Some(next) = next_date(unix_now_ms(), request.interval_days) else {
        return Ok(bad_request("滚仓间隔必须是有效的正整数天数".into()));
    };
    if request.enabled {
        if source.is_paper() || source.exec_config_url.is_none() {
            return Ok(bad_request("此账户不支持自动份数滚仓".into()));
        }
        let data = account_data(&state, &[&source_id]).await?;
        if data.get(&source_id).is_some_and(|entry| entry.roll.partial) {
            return Ok(bad_request("启用策略缺少每份金额，禁止该账户滚仓".into()));
        }
        if data
            .get(&source_id)
            .is_none_or(|entry| entry.roll.current_leverage.is_none())
        {
            return Ok(bad_request(
                "开启前请确认账户有有效实时权益、启用份数和完整的每份金额".into(),
            ));
        }
    }
    sqlx::query(
        "INSERT INTO cta_account_share_rolls
            (source_id, target_leverage, interval_days, configured_by, next_roll_ms)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (source_id) DO UPDATE SET
            target_leverage = EXCLUDED.target_leverage, interval_days = EXCLUDED.interval_days,
            configured_by = EXCLUDED.configured_by, next_roll_ms = EXCLUDED.next_roll_ms, last_error = NULL",
    ).bind(&source_id).bind(request.target_leverage).bind(request.interval_days)
        .bind(user.user_id).bind(request.enabled.then_some(next)).execute(&state.pool).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

pub(in crate::web) fn spawn(state: WebState) {
    tokio::spawn(async move {
        let mut timer = tokio::time::interval(Duration::from_secs(30));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut blocked = BTreeSet::new();
        loop {
            timer.tick().await;
            match tick(&state).await {
                Ok(current) => {
                    for id in current.difference(&blocked) {
                        warn!(source_id = %id, "自动滚仓告警：启用策略缺少每份金额，禁止该账户滚仓");
                    }
                    for id in blocked.difference(&current) {
                        info!(source_id = %id, "自动滚仓告警解除：启用策略无缺失金额");
                    }
                    blocked = current;
                }
                Err(error) => warn!(%error, "share roll scheduler unavailable"),
            }
        }
    });
}

async fn tick(state: &WebState) -> Result<BTreeSet<String>> {
    let mut blocked = BTreeSet::new();
    let ids: Vec<_> = state
        .config
        .sources
        .iter()
        .filter(|s| supports_account(s, &state.config))
        .map(|s| s.id.as_str())
        .collect();
    if ids.is_empty() {
        return Ok(blocked);
    }
    // Freeze the first complete current ratio for existing displayed accounts.
    // Seeding a target never enables automatic changes.
    let data = {
        let _guard = state.configuration_lock.read().await;
        let data = account_data(state, &ids).await?;
        for (id, entry) in &data {
            if entry.enabled
                && entry.roll.target_leverage.is_none()
                && let Some(target) = entry.roll.current_leverage
            {
                sqlx::query(
                    "INSERT INTO cta_account_share_rolls (source_id, target_leverage)
                     VALUES ($1, $2) ON CONFLICT (source_id) DO NOTHING",
                )
                .bind(id)
                .bind(target)
                .execute(&state.pool)
                .await?;
            }
        }
        data
    };
    for (id, entry) in data {
        if entry.roll.partial {
            blocked.insert(id);
            continue;
        }
        let Some(due) = entry.roll.next_roll_ms.filter(|due| *due <= unix_now_ms()) else {
            continue;
        };
        let sample = state.account_overview.latest_equity(&id);
        if let Err(error) = run_due(state, &id, due, sample).await {
            warn!(source_id = %id, %error, "automatic share roll deferred");
            // Never expose database or internal validation details in the browser.
            let message = error
                .downcast_ref::<&'static str>()
                .copied()
                .unwrap_or("配置校验或保存失败，请检查账户与策略配置");
            if let Err(error) = sqlx::query(
                "UPDATE cta_account_share_rolls SET last_error = $3
                 WHERE source_id = $1 AND next_roll_ms = $2 AND last_error IS DISTINCT FROM $3",
            )
            .bind(&id)
            .bind(due)
            .bind(message)
            .execute(&state.pool)
            .await
            {
                warn!(source_id = %id, %error, "failed to record share roll status");
            }
        }
    }
    Ok(blocked)
}

async fn run_due(state: &WebState, id: &str, due: i64, sample: Option<(i64, f64)>) -> Result<()> {
    let equity = sample
        .and_then(|s| fresh_equity(s, unix_now_ms()))
        .context("需要 45 秒内的正账户权益")?;
    // The normal validators use the pool, which may have a single connection.
    let mut conn = sqlx::PgConnection::connect_with(&state.pool.connect_options()).await?;
    let mut tx = conn.begin().await?;
    // Never wait behind another Manager's configuration transaction while
    // holding the local publication barrier.
    let guard = state.configuration_lock.clone().write_owned().await;
    let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(740913211)")
        .fetch_one(&mut *tx)
        .await?;
    ensure!(locked, "其他账户配置正在保存");
    let Some(row) = sqlx::query(
        "SELECT r.target_leverage, r.interval_days, u.user_id, u.username, u.role, u.disabled
         FROM cta_account_share_rolls r JOIN cta_users u ON u.user_id = r.configured_by
         WHERE r.source_id = $1 AND r.next_roll_ms = $2 AND r.next_roll_ms <= $3 FOR UPDATE OF r",
    )
    .bind(id)
    .bind(due)
    .bind(unix_now_ms())
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(());
    };
    let actor = AuthUser {
        user_id: row.try_get("user_id")?,
        username: row.try_get("username")?,
        role: row.try_get("role")?,
    };
    let configured = state.config.sources.iter().map(|s| s.id.clone()).collect();
    let access = manager_source_access(&state.pool, &actor, &configured, &state.config).await?;
    ensure!(
        !row.try_get::<bool, _>("disabled")? && access.configure.contains(id),
        "滚仓设置人已无账户配置权限"
    );
    ensure!(
        state.config.sources.iter().any(|s| s.id == id
            && !s.is_paper()
            && s.exec_config_url.is_some()
            && supports_account(s, &state.config)),
        "账户不支持自动份数滚仓"
    );
    let target = row.try_get::<f64, _>("target_leverage")?;
    let plan = share_roll::plan(&mut tx, id, equity * target).await?;
    let orders = strategy_catalog::OrderTemplateAccess::for_user(&state.config, &actor.username);
    ensure!(
        plan.bindings
            .iter()
            .all(|b| orders.allows(&b.order_strategy_name)),
        "滚仓设置人无下单模板权限"
    );
    if !plan.follows.is_empty() && !actor.is_admin() {
        let allowed: BTreeSet<_> = strategy_catalog::list_position_visibility(&state.pool)
            .await?
            .into_iter()
            .filter(|entry| entry.user_can_configure(actor.user_id))
            .map(|entry| entry.strategy_name)
            .collect();
        ensure!(
            plan.bindings
                .iter()
                .all(|b| allowed.contains(&b.position_strategy_name)),
            "滚仓设置人无跟随策略配置权限"
        );
    }
    if plan.changed {
        validate_virtual_activation(state, id, &plan.bindings, 1.0)
            .await
            .map_err(anyhow::Error::msg)?;
        share_roll::apply(&mut tx, id, &plan, unix_now_us(), &actor).await?;
    }
    let now = unix_now_ms();
    ensure!(
        sample.and_then(|s| fresh_equity(s, now)).is_some(),
        "账户权益已过期"
    );
    let next = next_date(now, row.try_get("interval_days")?).context("下次滚仓时间无效")?;
    sqlx::query(
        "UPDATE cta_account_share_rolls SET last_roll_ms = $2, next_roll_ms = $3, last_error = NULL
         WHERE source_id = $1",
    )
    .bind(id)
    .bind(now)
    .bind(next)
    .execute(&mut *tx)
    .await?;
    // Invalidate before commit, keeping publication closed until catalog reload.
    if plan.changed {
        let _edit = state.targets.edit_locked(guard);
        tx.commit().await?;
        state.configuration_notify.notify_one();
    } else {
        tx.commit().await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
