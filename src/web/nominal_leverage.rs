use super::*;
use crate::account_overview::{OverviewResponse, OverviewRow, SAMPLE_FRESH_MS};

fn supports_account(source: &SourceConfig, config: &AppConfig) -> bool {
    source.enabled
        && matches!(
            source.venue.as_str(),
            "binance-futures" | "okex-futures" | "bybit-futures" | "bitget-futures"
        )
        && crate::managed_accounts::parent_id(config, &source.id).is_none()
}

#[derive(Default)]
struct NominalExposure {
    amount_usdt: f64,
    has_configured_amount: bool,
    has_unconfigured_amount: bool,
}

impl NominalExposure {
    fn add(&mut self, shares: f64, amount_per_share_usdt: Option<f64>) {
        if let Some(amount) = amount_per_share_usdt {
            self.amount_usdt += shares * amount;
            self.has_configured_amount = true;
        } else {
            self.has_unconfigured_amount = true;
        }
    }

    fn apply(&self, row: &mut OverviewRow, now_ms: i64) {
        let fresh = row.date_ms.is_some_and(|observed| {
            (0..=SAMPLE_FRESH_MS).contains(&now_ms.saturating_sub(observed))
        });
        if self.has_configured_amount
            && fresh
            && let Some(equity) = row.equity.filter(|value| value.is_finite() && *value > 0.0)
        {
            let ratio = self.amount_usdt / equity;
            if ratio.is_finite() {
                row.nominal_leverage = Some(ratio);
                row.nominal_leverage_partial = self.has_unconfigured_amount;
            }
        }
    }
}

pub(super) async fn apply_to_overview(state: &WebState, report: &mut OverviewResponse) {
    let source_ids: Vec<_> = state
        .config
        .sources
        .iter()
        .filter(|source| {
            supports_account(source, &state.config)
                && report.accounts.iter().any(|row| row.source_id == source.id)
        })
        .map(|source| source.id.as_str())
        .collect();
    if source_ids.is_empty() {
        return;
    }
    let result = sqlx::query_as::<_, (String, f64, Option<f64>)>(
        r#"
        SELECT b.source_id, b.shares, a.amount_per_share_usdt
        FROM cta_account_nominal_leverage l
        JOIN cta_account_strategy_bindings b USING (source_id)
        LEFT JOIN cta_position_strategy_nominal_amounts a
            ON a.strategy_name = b.position_strategy_name
        WHERE l.enabled AND b.shares > 0 AND l.source_id = ANY($1)
        ORDER BY b.source_id, b.binding_name
        "#,
    )
    .bind(&source_ids)
    .fetch_all(&state.pool)
    .await;
    let rows = match result {
        Ok(rows) => rows,
        Err(error) => {
            warn!(%error, "unavailable account nominal leverage");
            return;
        }
    };
    let mut exposures = BTreeMap::<_, NominalExposure>::new();
    for (source_id, shares, amount) in rows {
        exposures.entry(source_id).or_default().add(shares, amount);
    }
    for row in &mut report.accounts {
        if let Some(exposure) = exposures.get(&row.source_id) {
            exposure.apply(row, report.generated_at_ms);
        }
    }
}

#[derive(Serialize)]
struct StrategySetting {
    strategy_name: String,
    amount_per_share_usdt: Option<f64>,
    can_configure: bool,
}

#[derive(Serialize)]
struct AccountSetting {
    source_id: String,
    account: String,
    enabled: bool,
    can_configure: bool,
}

#[derive(Serialize)]
struct Settings {
    strategies: Vec<StrategySetting>,
    accounts: Vec<AccountSetting>,
}

pub(super) async fn settings(
    State(state): State<WebState>,
    Extension(user): Extension<AuthUser>,
    Extension(visible): Extension<VisibleSources>,
    Extension(configurable): Extension<ConfigurableSources>,
) -> Result<Response, ApiError> {
    let visibility = strategy_catalog::list_position_visibility(&state.pool).await?;
    let amounts: BTreeMap<_, _> = sqlx::query_as::<_, (String, f64)>(
        "SELECT strategy_name, amount_per_share_usdt FROM cta_position_strategy_nominal_amounts",
    )
    .fetch_all(&state.pool)
    .await?
    .into_iter()
    .collect();
    let mut strategies: Vec<_> = visibility
        .into_iter()
        .filter(|access| user.is_admin() || access.user_can_view(user.user_id))
        .map(|access| StrategySetting {
            amount_per_share_usdt: amounts.get(&access.strategy_name).copied(),
            can_configure: user.is_admin() || access.user_can_configure(user.user_id),
            strategy_name: access.strategy_name,
        })
        .collect();
    strategies.sort_by(|a, b| a.strategy_name.cmp(&b.strategy_name));

    let aliases = postgres::load_source_aliases(&state.pool).await?;
    let enabled: BTreeSet<_> = sqlx::query_scalar::<_, String>(
        "SELECT source_id FROM cta_account_nominal_leverage WHERE enabled",
    )
    .fetch_all(&state.pool)
    .await?
    .into_iter()
    .collect();
    let accounts = state
        .config
        .sources
        .iter()
        .filter(|source| supports_account(source, &state.config) && visible.0.contains(&source.id))
        .map(|source| AccountSetting {
            source_id: source.id.clone(),
            account: aliases
                .get(&source.id)
                .cloned()
                .unwrap_or_else(|| source.display_name().to_owned()),
            enabled: enabled.contains(&source.id),
            can_configure: configurable.0.contains(&source.id),
        })
        .collect();
    Ok((
        NO_STORE,
        Json(Settings {
            strategies,
            accounts,
        }),
    )
        .into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SaveAmount {
    // Require the field even when the intended value is null.
    #[serde(deserialize_with = "Option::deserialize")]
    amount_per_share_usdt: Option<f64>,
}

pub(super) async fn save_amount(
    State(state): State<WebState>,
    Extension(user): Extension<AuthUser>,
    Path(name): Path<String>,
    Json(request): Json<SaveAmount>,
) -> Result<Response, ApiError> {
    if request
        .amount_per_share_usdt
        .is_some_and(|amount| !amount.is_finite() || amount <= 0.0)
    {
        return Ok(bad_request("每份策略金额必须为有限正数".into()));
    }
    // Serialize the authorization check with changes to strategy permissions.
    let _guard = state.configuration_lock.read().await;
    let access = strategy_catalog::load_position_access(&state.pool, &name).await?;
    if !user.is_admin()
        && !access
            .as_ref()
            .is_some_and(|entry| entry.user_can_configure(user.user_id))
    {
        return Ok(forbidden("strategy configure permission required"));
    }
    if access.is_none() {
        return Ok(not_found("position strategy was not found"));
    }
    if let Some(amount) = request.amount_per_share_usdt {
        sqlx::query(
            r#"
            INSERT INTO cta_position_strategy_nominal_amounts (strategy_name, amount_per_share_usdt)
            VALUES ($1, $2)
            ON CONFLICT (strategy_name) DO UPDATE SET amount_per_share_usdt = EXCLUDED.amount_per_share_usdt
            "#,
        )
        .bind(&name)
        .bind(amount)
        .execute(&state.pool)
        .await?;
    } else {
        sqlx::query("DELETE FROM cta_position_strategy_nominal_amounts WHERE strategy_name = $1")
            .bind(&name)
            .execute(&state.pool)
            .await?;
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SaveAccount {
    enabled: bool,
}

pub(super) async fn save_account(
    State(state): State<WebState>,
    Path(source_id): Path<String>,
    Json(request): Json<SaveAccount>,
) -> Result<Response, ApiError> {
    if !state
        .config
        .sources
        .iter()
        .any(|source| source.id == source_id && supports_account(source, &state.config))
    {
        return Ok(not_found("account does not support nominal leverage"));
    }
    sqlx::query(
        r#"
        INSERT INTO cta_account_nominal_leverage (source_id, enabled)
        VALUES ($1, $2)
        ON CONFLICT (source_id) DO UPDATE SET enabled = EXCLUDED.enabled
        "#,
    )
    .bind(source_id)
    .bind(request.enabled)
    .execute(&state.pool)
    .await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leverage_uses_current_equity_and_marks_incomplete_strategy_coverage() {
        let now = 100_000;
        let row = OverviewRow {
            date_ms: Some(now),
            equity: Some(50_000.0),
            ..Default::default()
        };
        let mut exposure = NominalExposure::default();
        exposure.add(5.0, None);
        let mut unconfigured = row.clone();
        exposure.apply(&mut unconfigured, now);
        assert_eq!(unconfigured.nominal_leverage, None);

        exposure.add(1.5, Some(10_000.0));
        exposure.add(2.0, Some(20_000.0));
        let mut fresh = row.clone();
        exposure.apply(&mut fresh, now);
        assert_eq!(fresh.nominal_leverage, Some(1.1));
        assert!(fresh.nominal_leverage_partial);

        let mut stale = row.clone();
        exposure.apply(&mut stale, now + SAMPLE_FRESH_MS + 1);
        assert_eq!(stale.nominal_leverage, None);
        let mut no_positive_equity = OverviewRow {
            equity: Some(0.0),
            ..row
        };
        exposure.apply(&mut no_positive_equity, now);
        assert_eq!(no_positive_equity.nominal_leverage, None);
    }
}
