//! Authenticated, source-scoped target batch and attribution anchor APIs.
//! Exec owns the live strategy ledger in its uniform-order records; no order
//! transport, counter snapshot or fill import here.
use super::*;
use crate::native_futures::netting::{self as model, store};
use axum::extract::Query;
use serde::Deserialize;
use std::collections::BTreeSet;

pub(super) fn routes() -> Router<Service> {
    Router::new()
        .route(
            "/api/native/sources/{id}/netting",
            get(read).post(initialize),
        )
        .route("/api/native/sources/{id}/target-batches", post(batch))
        .route(
            "/api/native/sources/{id}/netting/extend-scope",
            post(extend_scope),
        )
        .route("/api/native/sources/{id}/netting/rebase", post(rebase))
        .route("/api/native/sources/{id}/netting/stop", post(stop))
        .route("/api/native/sources/{id}/netting/resume", post(resume))
        .route("/api/native/sources/{id}/netting/retire", post(retire))
        .route(
            "/api/native/sources/{id}/netting/execution-plan",
            get(execution_plan),
        )
        .route("/api/native/sources/{id}/netting/events", get(events))
}

fn failure(error: anyhow::Error) -> ApiError {
    if error.downcast_ref::<model::Conflict>().is_some() {
        return ApiError(StatusCode::CONFLICT, error.to_string());
    }
    tracing::warn!(error=?error,"native batch/attribution rejected");
    if error.downcast_ref::<sqlx::Error>().is_some() {
        return error.into();
    }
    bad(error)
}

pub(super) async fn authorize(
    s: &Service,
    user: &AuthUser,
    access: &SourceAccess,
    id: &str,
    names: impl Iterator<Item = &String>,
    write: bool,
) -> Result<(), ApiError> {
    if !(if write {
        access.configure.contains(id)
    } else {
        access.view.contains(id)
    }) {
        return Err(forbidden());
    }
    if !s
        .config
        .sources
        .iter()
        .any(|source| source.enabled && source.id == id)
    {
        return Err(forbidden());
    }
    for name in names {
        let rights = strategy_catalog::load_position_access(&s.pool, name)
            .await?
            .ok_or_else(forbidden)?;
        let allowed = if write {
            rights.user_can_configure(user.user_id)
        } else {
            rights.user_can_view(user.user_id)
        };
        if !user.is_admin() && !allowed {
            return Err(forbidden());
        }
    }
    Ok(())
}

async fn authorized(
    s: &Service,
    user: &AuthUser,
    access: &SourceAccess,
    id: &str,
    write: bool,
) -> Result<model::Portfolio, ApiError> {
    // Check account access before any catalog existence or attribution data leak.
    authorize(s, user, access, id, std::iter::empty(), write).await?;
    let state = store::load(&s.pool, id)
        .await?
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "账户尚未初始化策略归因账本".into()))?;
    authorize(s, user, access, id, state.targets.keys(), write).await?;
    Ok(state)
}

pub(super) async fn with_source<T: Send + 'static>(
    s: &Service,
    id: &str,
    read: impl FnOnce(&crate::native_futures::config::Source, &rocksdb::DB) -> anyhow::Result<T>
    + Send
    + 'static,
) -> Result<T, ApiError> {
    let source = s
        .config
        .sources
        .iter()
        .find(|source| source.enabled && source.id == id)
        .cloned()
        .ok_or_else(forbidden)?;
    let rocks = s.rocks.clone();
    let guard = s.readers[id].clone().lock_owned().await;
    Ok(tokio::task::spawn_blocking(move || {
        reader::with_db(&rocks, &source, |db| {
            let _guard = guard;
            read(&source, db)
        })
    })
    .await
    .map_err(anyhow::Error::from)??)
}

async fn initialize(
    State(s): State<Service>,
    Extension(user): Extension<AuthUser>,
    Extension(access): Extension<Arc<SourceAccess>>,
    Path(id): Path<String>,
    Json(request): Json<model::Initialize>,
) -> ApiResult {
    let _guard = s.catalog_lock.lock().await;
    authorize(
        &s,
        &user,
        &access,
        &id,
        request
            .strategy_groups
            .values()
            .flat_map(|members| members.iter()),
        true,
    )
    .await?;
    if let Some(state) = store::load(&s.pool, &id).await? {
        authorize(&s, &user, &access, &id, state.targets.keys(), true).await?;
        return body(
            store::initialize(&s.pool, &state, &request, user.user_id)
                .await
                .map_err(failure)?,
        );
    }
    if is_paper(&s, &id) && !request.positions.values().all(BTreeMap::is_empty) {
        return Err(bad("模拟账户从空仓开始，不能填写起始持仓"));
    }
    let (anchor, exec_ledger) = cut(&s, &id, request.note.clone(), None).await?;
    let state =
        model::Portfolio::initialize(&id, &request, &exec_ledger, anchor).map_err(failure)?;
    body(
        store::initialize(&s.pool, &state, &request, user.user_id)
            .await
            .map_err(failure)?,
    )
}

pub(super) fn is_paper(s: &Service, id: &str) -> bool {
    s.config
        .sources
        .iter()
        .any(|source| source.enabled && source.id == id && source.is_paper())
}

/// A fresh cut of the account: of its Exec store, or for a paper account its
/// own store-less anchor with no Exec attribution.
async fn cut(
    s: &Service,
    id: &str,
    note: String,
    current: Option<model::Anchor>,
) -> Result<(model::Anchor, model::ExecLedger), ApiError> {
    if is_paper(s, id) {
        if let Some(current) = current {
            model::require(
                current.store_id == crate::native_futures::paper::store_id(id),
                "paper account ledger has a non-paper anchor",
            )
            .map_err(failure)?;
        }
        let anchor = crate::native_futures::paper::anchor(id, note).map_err(bad)?;
        return Ok((anchor, model::ExecLedger::new()));
    }
    with_source(s, id, move |source, db| {
        if let Some(current) = current {
            current.verify(source, db)?;
        }
        model::Anchor::capture(source, db, note)
    })
    .await
}

async fn read(
    State(s): State<Service>,
    Extension(user): Extension<AuthUser>,
    Extension(access): Extension<Arc<SourceAccess>>,
    Path(id): Path<String>,
) -> ApiResult {
    let state = authorized(&s, &user, &access, &id, false).await?;
    if is_paper(&s, &id) {
        return body(
            json!({"portfolio":state,"net_targets":state.net_targets()?,"exec_ledger":{},
            "stopped":state.stopped,"retired":state.retired,
            "account_basis":"paper account: Manager simulates each strategy at its group's theoretical TWAP/VWAP; there is no Exec ledger"}),
        );
    }
    // Live strategy positions fold Exec's records, as crypto reads Exec RocksDB.
    let exec_ledger = with_source(&s, &id, |_, db| {
        crate::native_futures::records::strategy_positions(db, i64::MAX)
    })
    .await?;
    body(
        json!({"portfolio":state,"net_targets":state.net_targets()?,"exec_ledger":exec_ledger,
        "stopped":state.stopped,"retired":state.retired,
        "account_basis":"portfolio.positions are the anchor allocation; exec_ledger folds Exec's cn_uniform_orders"}),
    )
}

async fn rebase(
    State(s): State<Service>,
    Extension(user): Extension<AuthUser>,
    Extension(access): Extension<Arc<SourceAccess>>,
    Path(id): Path<String>,
    Json(request): Json<model::Rebase>,
) -> ApiResult {
    if !user.is_admin() {
        return Err(forbidden());
    }
    model::valid_id(&request.event_id).map_err(bad)?;
    let state = authorized(&s, &user, &access, &id, true).await?;
    if is_paper(&s, &id) {
        return Err(bad("模拟账户没有执行端存储可供重设锚点"));
    }
    if let Some(receipt) = store::replay(
        &s.pool,
        &id,
        &format!("rebase:{}", request.event_id),
        &request,
    )
    .await
    .map_err(failure)?
    {
        return body(receipt);
    }
    model::require(
        state.revision == request.expected_revision,
        "portfolio has changed",
    )
    .map_err(failure)?;

    let note = request.note.clone();
    let trading_day = request.trading_day.clone();
    let inventory = request.inventory.clone();
    let (candidate, anchor, exec_ledger) = with_source(&s, &id, move |source, db| {
        let (anchor, exec_ledger) = model::Anchor::capture(source, db, note.clone())?;
        let mut candidate = nav::source::candidate(source, db, trading_day, inventory, note)?;
        candidate.anchor.snapshot_us = anchor.snapshot_us;
        Ok((candidate, anchor, exec_ledger))
    })
    .await?;
    let nav = nav::service::price_anchor(candidate, s.market_data.as_deref())
        .await
        .map_err(bad)?;
    let _guard = s.catalog_lock.lock().await;
    let latest_access = auth::allowed_source_access(
        &s.pool,
        &user,
        &s.config.source_ids(),
        &s.config.source_viewers,
    )
    .await?;
    authorized(&s, &user, &latest_access, &id, true).await?;
    let receipt = store::rebase(
        &s.pool,
        &id,
        &request,
        &nav,
        anchor,
        &exec_ledger,
        user.user_id,
        &user.username,
    )
    .await
    .map_err(failure)?;
    s.plan_changed(&id);
    body(receipt)
}

async fn extend_scope(
    State(s): State<Service>,
    Extension(user): Extension<AuthUser>,
    Extension(access): Extension<Arc<SourceAccess>>,
    Path(id): Path<String>,
    Json(request): Json<model::ExtendScope>,
) -> ApiResult {
    let _guard = s.catalog_lock.lock().await;
    let state = authorized(&s, &user, &access, &id, true).await?;
    authorize(&s, &user, &access, &id, request.members.iter(), true).await?;
    model::valid_id(&request.event_id).map_err(bad)?;
    if let Some(receipt) = store::replay(
        &s.pool,
        &id,
        &format!("scope:{}", request.event_id),
        &request,
    )
    .await
    .map_err(failure)?
    {
        return body(receipt);
    }
    let (anchor, exec_ledger) = cut(&s, &id, request.note.clone(), Some(state.anchor)).await?;
    let receipt = store::extend_scope(&s.pool, &id, &request, &anchor, &exec_ledger, user.user_id)
        .await
        .map_err(failure)?;
    s.plan_changed(&id);
    body(receipt)
}

async fn batch(
    State(s): State<Service>,
    Extension(user): Extension<AuthUser>,
    Extension(access): Extension<Arc<SourceAccess>>,
    Path(id): Path<String>,
    scope: Option<Extension<super::netting_machine::PublisherScope>>,
    Json(request): Json<model::TargetBatch>,
) -> ApiResult {
    if scope.is_some_and(|Extension(scope)| scope.strategy_group != request.strategy_group) {
        return Err(forbidden());
    }
    let _guard = s.catalog_lock.lock().await;
    authorize(&s, &user, &access, &id, std::iter::empty(), true).await?;
    let state = store::load(&s.pool, &id)
        .await?
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "账户尚未初始化策略归因账本".into()))?;
    let group = state
        .strategy_groups
        .get(&request.strategy_group)
        .ok_or_else(|| bad("未知策略组"))?;
    authorize(&s, &user, &access, &id, group.members.iter(), true).await?;
    if request.strategies.keys().collect::<BTreeSet<_>>()
        != group.members.iter().collect::<BTreeSet<_>>()
    {
        return Err(bad("批次必须包含该组全部已登记策略"));
    }
    if let Some(receipt) = store::replay(
        &s.pool,
        &id,
        &format!("batch:{}", request.batch_id),
        &request,
    )
    .await
    .map_err(failure)?
    {
        return body(receipt);
    }
    // Like crypto targets, acceptance never waits on the Exec replica: Exec
    // checks the trading day and account itself when it admits the target.
    let receipt = store::batch(&s.pool, &id, &request, user.user_id)
        .await
        .map_err(failure)?;
    s.plan_changed(&id);
    body(receipt)
}

/// Loads the portfolio after account access, then requires configure rights
/// on every named member (the strategies being stopped or retired).
async fn member_change(
    s: &Service,
    user: &AuthUser,
    access: &SourceAccess,
    id: &str,
    request: &model::MemberChange,
    prefix: &str,
) -> Result<Option<serde_json::Value>, ApiError> {
    authorize(s, user, access, id, std::iter::empty(), true).await?;
    store::load(&s.pool, id)
        .await?
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "账户尚未初始化策略归因账本".into()))?;
    authorize(s, user, access, id, request.members.iter(), true).await?;
    model::valid_id(&request.event_id).map_err(bad)?;
    if request.note.trim().is_empty() || request.note.len() > 4096 {
        return Err(bad("请填写不超过 4096 字节的说明"));
    }
    store::replay(
        &s.pool,
        id,
        &format!("{prefix}:{}", request.event_id),
        request,
    )
    .await
    .map_err(failure)
}

async fn stop(
    State(s): State<Service>,
    Extension(user): Extension<AuthUser>,
    Extension(access): Extension<Arc<SourceAccess>>,
    Path(id): Path<String>,
    Json(request): Json<model::MemberChange>,
) -> ApiResult {
    toggle(s, user, access, id, request, false).await
}

async fn resume(
    State(s): State<Service>,
    Extension(user): Extension<AuthUser>,
    Extension(access): Extension<Arc<SourceAccess>>,
    Path(id): Path<String>,
    Json(request): Json<model::MemberChange>,
) -> ApiResult {
    toggle(s, user, access, id, request, true).await
}

async fn toggle(
    s: Service,
    user: AuthUser,
    access: Arc<SourceAccess>,
    id: String,
    request: model::MemberChange,
    resume: bool,
) -> ApiResult {
    let _guard = s.catalog_lock.lock().await;
    let prefix = if resume { "resume" } else { "stop" };
    if let Some(receipt) = member_change(&s, &user, &access, &id, &request, prefix).await? {
        return body(receipt);
    }
    // Like a batch, the new targets never wait on the Exec replica.
    let receipt = store::stop(&s.pool, &id, &request, resume, user.user_id)
        .await
        .map_err(failure)?;
    s.plan_changed(&id);
    body(receipt)
}

async fn retire(
    State(s): State<Service>,
    Extension(user): Extension<AuthUser>,
    Extension(access): Extension<Arc<SourceAccess>>,
    Path(id): Path<String>,
    Json(request): Json<model::MemberChange>,
) -> ApiResult {
    let _guard = s.catalog_lock.lock().await;
    if let Some(receipt) = member_change(&s, &user, &access, &id, &request, "retire").await? {
        return body(receipt);
    }
    let current = store::load(&s.pool, &id)
        .await?
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "账户尚未初始化策略归因账本".into()))?
        .anchor;
    // A fresh cut of the anchored execution store records the deletion point.
    let (cut, _) = cut(&s, &id, request.note.clone(), Some(current)).await?;
    let receipt = store::retire(&s.pool, &id, &request, &cut, user.user_id)
        .await
        .map_err(failure)?;
    s.plan_changed(&id);
    body(receipt)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct History {
    #[serde(default = "before_first")]
    after: i64,
    #[serde(default = "page_size")]
    limit: i64,
}
fn before_first() -> i64 {
    -1
}
fn page_size() -> i64 {
    50
}
async fn events(
    State(s): State<Service>,
    Extension(user): Extension<AuthUser>,
    Extension(access): Extension<Arc<SourceAccess>>,
    Path(id): Path<String>,
    Query(query): Query<History>,
) -> ApiResult {
    authorized(&s, &user, &access, &id, false).await?;
    body(
        store::history(&s.pool, &id, query.after, query.limit)
            .await
            .map_err(failure)?,
    )
}

async fn execution_plan(
    State(s): State<Service>,
    Extension(user): Extension<AuthUser>,
    Extension(access): Extension<Arc<SourceAccess>>,
    Path(id): Path<String>,
) -> ApiResult {
    let state = authorized(&s, &user, &access, &id, false).await?;
    body(state.execution_plan()?)
}
