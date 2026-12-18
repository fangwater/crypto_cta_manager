//! Account-scoped Manager display settings. Never touch target publication or Exec.
use super::*;
use std::sync::{Mutex, RwLock as SyncRwLock};

pub(super) struct Settings {
    db: ManagerDb,
    // Only IDs explicitly indexed by this host are eligible. A missing key
    // takes the TOML default. Readers never wait for the synchronous WAL write.
    modes: SyncRwLock<BTreeMap<String, bool>>,
    writer: Mutex<()>,
}

fn key(id: &str) -> String {
    format!("cta:nav:strategy-twap:v1:{id}")
}

impl Settings {
    pub(super) fn open(db: ManagerDb, config: &AppConfig) -> Result<Self> {
        let mut modes = BTreeMap::new();
        for source in &config.sources {
            if !source.enabled
                || source.is_paper()
                || !config.dashboard.strategy_twap_sources.contains(&source.id)
            {
                continue;
            }
            let enabled = match db.db().get(key(&source.id))?.as_deref() {
                Some(b"0") => false,
                Some(b"1") | None => true,
                _ => anyhow::bail!("invalid strategy TWAP setting for {}", source.id),
            };
            modes.insert(source.id.clone(), enabled);
        }
        Ok(Self {
            db,
            modes: SyncRwLock::new(modes),
            writer: Mutex::new(()),
        })
    }

    pub(super) fn mode(&self, id: &str) -> Option<bool> {
        self.modes.read().unwrap().get(id).copied()
    }

    fn set(&self, id: &str, enabled: bool) -> Result<()> {
        let _guard = self.writer.lock().unwrap();
        let old = self
            .mode(id)
            .context("source outside strategy TWAP scope")?;
        if old != enabled {
            let mut options = rocksdb::WriteOptions::default();
            options.set_sync(true);
            self.db
                .db()
                .put_opt(key(id), if enabled { b"1" } else { b"0" }, &options)?;
            self.modes.write().unwrap().insert(id.to_owned(), enabled);
        }
        Ok(())
    }
}

impl WebState {
    pub(super) fn strategy_windows(
        &self,
        ids: &[String],
    ) -> Result<crate::theoretical_nav::StrategyWindows> {
        let ids = {
            let modes = self.strategy_twap.modes.read().unwrap();
            ids.iter()
                .filter(|id| modes.get(*id) == Some(&true))
                .cloned()
                .collect::<Vec<_>>()
        };
        self.targets.strategy_windows(&self.config, &ids)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Save {
    enabled: bool,
}

pub(super) async fn save(
    State(state): State<WebState>,
    Path(id): Path<String>,
    Extension(configurable): Extension<ConfigurableSources>,
    Json(request): Json<Save>,
) -> Result<Response, ApiError> {
    if !configurable.0.contains(&id) {
        return Ok(forbidden(
            "you are not authorized to configure this account",
        ));
    }
    if state.strategy_twap.mode(&id).is_none() {
        return Ok(not_found("此账户未开放分策略 TWAP 设置"));
    }
    if request.enabled {
        if let Err(error) = state
            .targets
            .strategy_windows(&state.config, std::slice::from_ref(&id))
        {
            return Ok(bad_request(
                error
                    .downcast_ref::<crate::theoretical_nav::WindowError>()
                    .map_or_else(
                        || "暂时无法核对策略模板，请稍后重试".to_owned(),
                        |err| err.to_string(),
                    ),
            ));
        }
    }
    let settings = state.strategy_twap.clone();
    tokio::task::spawn_blocking(move || settings.set(&id, request.enabled)).await??;
    // A cached 1D entry is keyed by its exact windows, including the mode.
    // Wake the existing worker without scheduling a fresh dashboard replay.
    state.recent_day.dashboard_updated();
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn switch_requires_configure_and_host_scope_and_survives_reload() {
        let (_dir, mut state, id, _, _) = super::super::tests::timeline_test_state(7);
        let update = |state: WebState, grant, enabled| {
            let ids = if grant {
                BTreeSet::from([id.clone()])
            } else {
                BTreeSet::new()
            };
            save(
                State(state),
                Path(id.clone()),
                Extension(ConfigurableSources(ids)),
                Json(Save { enabled }),
            )
        };
        assert_eq!(
            update(state.clone(), true, true)
                .await
                .unwrap_or_else(IntoResponse::into_response)
                .status(),
            StatusCode::NOT_FOUND
        );
        Arc::make_mut(&mut state.config)
            .dashboard
            .strategy_twap_sources
            .insert(id.clone());
        let db = state.strategy_twap.db.clone();
        state.strategy_twap = Arc::new(Settings::open(db.clone(), &state.config).unwrap());
        assert_eq!(state.strategy_twap.mode(&id), Some(true));
        assert_eq!(
            update(state.clone(), false, false)
                .await
                .unwrap_or_else(IntoResponse::into_response)
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(state.strategy_twap.mode(&id), Some(true));
        assert!(
            update(state.clone(), true, false)
                .await
                .unwrap_or_else(IntoResponse::into_response)
                .status()
                .is_success()
        );
        assert_eq!(
            Settings::open(db.clone(), &state.config).unwrap().mode(&id),
            Some(false)
        );
        assert_eq!(
            state.strategy_windows(std::slice::from_ref(&id)).unwrap(),
            Default::default()
        );
        assert_eq!(
            update(state.clone(), true, true)
                .await
                .unwrap_or_else(IntoResponse::into_response)
                .status(),
            StatusCode::BAD_REQUEST
        );
        state
            .targets
            .install(Default::default(), &state.position_archive)
            .unwrap();
        assert!(
            update(state.clone(), true, true)
                .await
                .unwrap_or_else(IntoResponse::into_response)
                .status()
                .is_success()
        );
        assert_ne!(
            state.strategy_windows(std::slice::from_ref(&id)).unwrap(),
            Default::default()
        );
        assert_eq!(
            Settings::open(db, &state.config).unwrap().mode(&id),
            Some(true)
        );
    }
}
