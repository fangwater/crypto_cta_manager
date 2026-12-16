use super::*;
use crate::account_overview::AccountObservation;
use crate::test_database::TestDatabase;
use crate::virtual_accounts::{AccountFollow, VirtualBinding};

#[test]
fn only_fresh_positive_equity_and_positive_whole_days() {
    assert_eq!(next_date(100, 7), Some(100 + 7 * DAY_MS));
    assert!(next_date(100, 0).is_none());
    assert!(next_date(100, -1).is_none());
    assert!(next_date(100, i32::MAX).is_none());
    let now = 100_000;
    assert_eq!(fresh_equity((now - SAMPLE_FRESH_MS, 12.5), now), Some(12.5));
    for sample in [
        (now + 1, 1.),
        (now - SAMPLE_FRESH_MS - 1, 1.),
        (now, 0.),
        (now, f64::INFINITY),
    ] {
        assert_eq!(fresh_equity(sample, now), None);
    }
}

fn sample(state: &WebState, id: &str, equity: f64, age: i64) -> Result<()> {
    let ts = unix_now_ms() - age;
    state.account_overview.set_latest(AccountObservation {
        source_id: id.into(),
        equity,
        equity_at_ms: ts,
        observed_at_ms: ts,
        long_position: None,
        short_position: None,
        position_at_ms: None,
        initial_margin: None,
        frozen_margin: None,
        margin_at_ms: None,
    })
}

async fn config(state: &WebState, id: &str) -> Result<RollSetting> {
    Ok(account_data(state, &[id]).await?.remove(id).unwrap().roll)
}

#[tokio::test]
#[ignore = "requires an isolated local PostgreSQL 16 test cluster"]
async fn share_roll_seeds_once_and_commits_schedule_history_and_queue_together() -> Result<()> {
    let db = TestDatabase::create().await?;
    let pool = &db.pool;
    postgres::initialize(pool).await?;
    sqlx::query("DROP TABLE cta_account_share_rolls")
        .execute(pool)
        .await?;
    for _ in 0..2 {
        sqlx::raw_sql(include_str!(
            "../../../../scripts/apply_share_roll_schema.sql"
        ))
        .execute(pool)
        .await?;
    }
    let (_dir, mut state, id, _, _) = crate::web::tests::timeline_test_state(90);
    state.pool = pool.clone();
    postgres::register_sources(pool, &state.config.sources).await?;
    strategy_catalog::upsert_order_strategy(
        pool,
        &SaveOrderStrategyRequest {
            strategy_name: "order".into(),
            order_parameters: Default::default(),
        },
        1,
        None,
    )
    .await?;
    sqlx::raw_sql(
        "INSERT INTO cta_users (username, password_hash, role) VALUES ('operator','test','admin');
         INSERT INTO cta_position_strategies (strategy_name, updated_at_us) VALUES ('alpha',1), ('paused',1);
         INSERT INTO cta_position_strategy_nominal_amounts VALUES ('alpha', 100);
         INSERT INTO cta_account_nominal_leverage SELECT source_id,true FROM cta_order_sources;
         INSERT INTO cta_account_strategy_bindings
             (source_id, binding_name, position_strategy_name, order_strategy_name, updated_at_us, shares)
             SELECT source_id,'alpha','alpha','order',1,2 FROM cta_order_sources
             UNION ALL SELECT source_id,'paused','paused','order',1,0 FROM cta_order_sources;",
    ).execute(pool).await?;
    sample(&state, &id, 100., 0)?;
    tick(&state).await?;
    let roll = config(&state, &id).await?;
    assert_eq!(roll.target_leverage, Some(2.0));
    assert_eq!(roll.interval_days, 7);
    assert!(roll.next_roll_ms.is_none());
    sample(&state, &id, 139.499, 0)?;
    tick(&state).await?;
    assert_eq!(config(&state, &id).await?.target_leverage, Some(2.0));
    let mut overview =
        state
            .account_overview
            .report(&state.config.sources, None, &Default::default())?;
    apply_to_overview(&state, &mut overview).await;
    assert_eq!(overview.accounts[0].nominal_leverage, Some(200.0 / 139.499));
    assert_eq!(overview.accounts[0].target_nominal_leverage, Some(2.0));
    let user = AuthUser {
        user_id: 1,
        username: "operator".into(),
        role: "admin".into(),
    };
    let save = |enabled| {
        save_roll(
            State(state.clone()),
            Extension(user.clone()),
            Path(id.clone()),
            Json(SaveRoll {
                enabled,
                target_leverage: 2.0,
                interval_days: 3,
            }),
        )
    };
    // A single unpriced active binding blocks the entire account, including
    // when the nominal leverage display has been hidden.
    sqlx::raw_sql("UPDATE cta_account_nominal_leverage SET enabled = false;
                   UPDATE cta_account_strategy_bindings SET shares = 1 WHERE binding_name = 'paused'")
        .execute(pool).await?;
    assert!(tick(&state).await?.contains(&id));
    let partial = config(&state, &id).await?;
    assert!(partial.partial && partial.current_leverage.is_none());
    assert!(partial.missing_strategies.contains("paused"));
    let mut hidden =
        state
            .account_overview
            .report(&state.config.sources, None, &Default::default())?;
    apply_to_overview(&state, &mut hidden).await;
    assert!(hidden.accounts[0].nominal_leverage_partial);
    assert!(hidden.accounts[0].nominal_leverage.is_none());
    assert_eq!(
        save(true).await.map_err(|e| e.0)?.status(),
        StatusCode::BAD_REQUEST
    );
    assert!(config(&state, &id).await?.next_roll_ms.is_none());
    sqlx::query(
        "UPDATE cta_account_strategy_bindings SET shares = 0 WHERE binding_name = 'paused'",
    )
    .execute(pool)
    .await?;
    assert!(tick(&state).await?.is_empty());
    assert_eq!(
        save(true).await.map_err(|error| error.0)?.status(),
        StatusCode::NO_CONTENT
    );
    let first_due = config(&state, &id).await?.next_roll_ms.unwrap();
    assert!(first_due > unix_now_ms() + 2 * DAY_MS);
    let due = || sqlx::query("UPDATE cta_account_share_rolls SET next_roll_ms = 1").execute(pool);
    due().await?;
    sample(&state, &id, 139.499, SAMPLE_FRESH_MS + 1)?;
    tick(&state).await?;
    let deferred = config(&state, &id).await?;
    assert!(deferred.last_error.is_some() && deferred.last_roll_ms.is_none());
    sample(&state, &id, 139.499, 0)?;
    sqlx::query("UPDATE cta_users SET disabled = true")
        .execute(pool)
        .await?;
    tick(&state).await?;
    assert!(config(&state, &id).await?.last_roll_ms.is_none());
    sqlx::raw_sql(
        "UPDATE cta_users SET disabled = false;
                   DELETE FROM cta_position_strategy_nominal_amounts",
    )
    .execute(pool)
    .await?;
    assert!(tick(&state).await?.contains(&id));
    assert!(config(&state, &id).await?.last_roll_ms.is_none());
    assert!(virtual_accounts::pending(pool, &id).await?.is_empty());
    sqlx::query("INSERT INTO cta_position_strategy_nominal_amounts VALUES ('alpha', 100)")
        .execute(pool)
        .await?;
    // Failure after the binding and queue writes must roll back both.
    sqlx::query("ALTER TABLE cta_account_strategy_shares_history RENAME TO offline_history")
        .execute(pool)
        .await?;
    tick(&state).await?;
    let after_failure = config(&state, &id).await?;
    assert_eq!(after_failure.nominal_usdt, Some(200.0));
    assert!(!after_failure.pending);
    assert_eq!(after_failure.next_roll_ms, Some(1));
    sqlx::query("ALTER TABLE offline_history RENAME TO cta_account_strategy_shares_history")
        .execute(pool)
        .await?;
    let (a, b) = tokio::join!(tick(&state), tick(&state));
    a?;
    b?;
    let rolled = config(&state, &id).await?;
    assert_eq!(
        rolled.next_roll_ms.unwrap() - rolled.last_roll_ms.unwrap(),
        3 * DAY_MS
    );
    assert!(rolled.last_error.is_none());
    assert_eq!(rolled.nominal_usdt, Some(278.0));
    assert_eq!(virtual_accounts::pending(pool, &id).await?.len(), 1);
    let history: Vec<(f64, f64, Vec<String>)> = sqlx::query_as(
        "SELECT initial_shares,final_shares,origins FROM cta_account_strategy_shares_history",
    )
    .fetch_all(pool)
    .await?;
    assert_eq!(history, vec![(2.0, 2.78, vec!["share_roll".to_owned()])]);

    sqlx::query("DELETE FROM cta_follow_publish_queue")
        .execute(pool)
        .await?;
    due().await?;
    tick(&state).await?;
    let unchanged = config(&state, &id).await?;
    assert!(!unchanged.pending);
    assert!(unchanged.next_roll_ms.unwrap() > unix_now_ms());

    // Two roots share a leaf. Only the top-level multipliers are floored.
    let follow = |name: &str, multiplier| AccountFollow {
        virtual_id: name.into(),
        multiplier,
    };
    for name in ["a", "b"] {
        let leaf = VirtualBinding {
            binding_name: "alpha".into(),
            position_strategy_name: "alpha".into(),
            order_strategy_name: "order".into(),
            shares: 1.25,
        };
        let request = SaveVirtualAccount {
            name: name.into(),
            bindings: vec![leaf],
            children: None,
        };
        virtual_accounts::save(pool, name, &request, unix_now_us(), None).await?;
    }
    virtual_accounts::set_configuration(
        pool,
        &id,
        &AccountConfiguration::Follow {
            follows: vec![follow("a", 1.0), follow("b", 2.0)],
        },
        unix_now_us(),
        None,
    )
    .await?;
    sample(&state, &id, 250., 0)?;
    due().await?;
    tick(&state).await?;
    assert!(config(&state, &id).await?.last_error.is_some());
    sqlx::query("DELETE FROM cta_follow_publish_queue")
        .execute(pool)
        .await?;
    tick(&state).await?;
    assert_eq!(
        virtual_accounts::configuration(pool, &id).await?,
        AccountConfiguration::Follow {
            follows: vec![follow("a", 1.33), follow("b", 2.66)],
        }
    );
    assert!((config(&state, &id).await?.nominal_usdt.unwrap() - 498.75).abs() < 1e-9);
    assert_eq!(
        save(false).await.map_err(|error| error.0)?.status(),
        StatusCode::NO_CONTENT
    );
    assert!(config(&state, &id).await?.next_roll_ms.is_none());
    db.remove().await
}
