//! Live targets use memory; both durable stores are independent write-behind workers.
use super::*;
use crate::order_config::{OrderParameters, TargetPosition};
use crate::position_archive::{ArchivedPublishedAccount, PositionUpdateMsg};
use crate::redis_runtime::StrategyWrite;
use std::collections::VecDeque;
use std::sync::{
    Mutex, RwLock as SyncRwLock,
    atomic::{AtomicBool, Ordering},
};

#[derive(Clone)]
pub(super) struct Entry {
    pub strategy: strategy_catalog::PositionStrategy,
    pub created_at_us: i64,
    pub access: strategy_catalog::PositionAccess,
}

#[derive(Clone, Default)]
pub(super) struct Catalog {
    pub entries: BTreeMap<String, Entry>,
    pub orders: Vec<strategy_catalog::OrderStrategy>,
    pub bindings: Vec<strategy_catalog::AccountBinding>,
    pub fees: BTreeMap<String, TheoreticalFeeRates>,
    pub fallback_hashes: Vec<String>,
    // Used only to filter browser acknowledgements without a PostgreSQL read.
    grant_only_viewers: BTreeMap<i64, BTreeSet<String>>,
}

#[derive(Default)]
pub(super) struct Targets {
    catalog: SyncRwLock<Arc<Catalog>>,
    grant_only_sources: BTreeSet<String>,
    sessions: SyncRwLock<BTreeMap<Vec<u8>, (AuthUser, i64)>>,
    // Serialize session SQL/cache mutations with session reloads. Publications
    // only read the memory map and never acquire this asynchronous lock.
    pub session_mutations: tokio::sync::Mutex<()>,
    current: SyncRwLock<BTreeMap<String, Entry>>,
    ready: AtomicBool,
    pending: Mutex<BTreeMap<String, Entry>>,
    archive_pending: Mutex<VecDeque<ArchiveWrite>>,
    archive_changed: tokio::sync::Notify,
    archive_drained: tokio::sync::Notify,
    archive_failed: AtomicBool,
    mirror_failed: AtomicBool,
    closing: AtomicBool,
    creation: tokio::sync::Mutex<()>,
    pub changed: tokio::sync::Notify,
    pub reload: tokio::sync::Notify,
}

const MAX_PENDING_ARCHIVES: usize = 512;

type Completion = tokio::sync::oneshot::Receiver<PositionUpdateMsg>;

struct PreparedTarget<'a> {
    entry: Entry,
    bindings: Vec<PreparedBinding<'a>>,
}

struct PreparedBinding<'a> {
    source: &'a SourceConfig,
    account: ArchivedPublishedAccount,
    order: OrderParameters,
    parameters: BTreeMap<String, OrderParameters>,
    targets: BTreeMap<String, TargetPosition>,
}

struct ArchiveWrite {
    strategy: strategy_catalog::PositionStrategy,
    created_at_us: i64,
    accounts: Vec<crate::position_archive::ArchivedPublishedAccount>,
    written: tokio::sync::oneshot::Sender<crate::position_archive::PositionUpdateMsg>,
}

#[derive(Clone, Copy, Debug)]
enum Store {
    RocksDb,
    Postgres,
}

pub(super) struct Edit {
    _guard: tokio::sync::OwnedRwLockWriteGuard<()>,
    targets: Arc<Targets>,
}

impl Drop for Edit {
    fn drop(&mut self) {
        self.targets.reload.notify_one();
    }
}

impl Targets {
    pub fn new(grant_only_sources: BTreeSet<String>) -> Self {
        Self {
            grant_only_sources,
            ..Self::default()
        }
    }

    /// Only publication configuration/authorization changes invalidate the
    /// catalog. Session creation/deletion uses session_mutations instead.
    pub async fn edit(self: &Arc<Self>, lock: &Arc<RwLock<()>>) -> Edit {
        self.edit_locked(lock.clone().write_owned().await)
    }

    pub(super) fn edit_locked(
        self: &Arc<Self>,
        guard: tokio::sync::OwnedRwLockWriteGuard<()>,
    ) -> Edit {
        self.ready.store(false, Ordering::Release);
        Edit {
            _guard: guard,
            targets: self.clone(),
        }
    }

    pub fn catalog(&self) -> Result<Arc<Catalog>> {
        anyhow::ensure!(
            self.ready.load(Ordering::Acquire),
            "publication catalog is refreshing; retry the target update"
        );
        Ok(self.catalog.read().unwrap().clone())
    }

    pub(super) fn strategy_windows(
        &self,
        config: &AppConfig,
        sources: &[String],
    ) -> Result<crate::theoretical_nav::StrategyWindows> {
        let selected = sources
            .iter()
            .filter(|id| config.dashboard.strategy_twap_sources.contains(*id))
            .cloned()
            .collect::<Vec<_>>();
        if selected.is_empty() {
            return Ok(Default::default());
        }
        // Same lock order as install(). One consistent view of bindings, templates
        // and the latest accepted symbol overrides, including pending PG mirrors.
        let current = self.current.read().unwrap();
        let catalog = self.catalog()?;
        crate::theoretical_nav::StrategyWindows::resolve(
            &selected,
            &config.dashboard.strategy_twap_minutes,
            &catalog.bindings,
            &catalog.orders,
            |name| current.get(name).map(|entry| &entry.strategy),
        )
    }

    pub fn current(&self, name: &str) -> Option<strategy_catalog::PositionStrategy> {
        self.current
            .read()
            .unwrap()
            .get(name)
            .map(|e| e.strategy.clone())
    }

    pub fn session(&self, token: &str) -> Option<AuthUser> {
        self.sessions
            .read()
            .unwrap()
            .get(&auth::token_hash(token))
            .filter(|(_, expires)| *expires > unix_now_us())
            .map(|(user, _)| user.clone())
    }

    // Call with session_mutations held, after the corresponding SQL succeeds.
    pub fn insert_session(&self, token: &str, user: AuthUser, expires_at_us: i64) {
        let mut sessions = self.sessions.write().unwrap();
        sessions.retain(|_, (_, expires)| *expires > unix_now_us());
        sessions.insert(auth::token_hash(token), (user, expires_at_us));
    }

    pub fn remove_session(&self, token: &str) {
        self.sessions
            .write()
            .unwrap()
            .remove(&auth::token_hash(token));
    }

    /// Reserve the entire request before exposing any member. The same lock
    /// order as install() keeps current and the PG mirror coherent on reload.
    fn enqueue(&self, targets: &[PreparedTarget<'_>]) -> Result<Vec<Completion>> {
        let mut queue = self.archive_pending.lock().unwrap();
        anyhow::ensure!(
            !self.closing.load(Ordering::Acquire)
                && targets.len() <= MAX_PENDING_ARCHIVES.saturating_sub(queue.len()),
            "target persistence queue is full or stopping; retry the target update"
        );
        let mut current = self.current.write().unwrap();
        let mut pending = self.pending.lock().unwrap();
        let mut completions = Vec::with_capacity(targets.len());
        for target in targets {
            let entry = &target.entry;
            let name = &entry.strategy.strategy_name;
            let (written, completed) = tokio::sync::oneshot::channel();
            queue.push_back(ArchiveWrite {
                strategy: entry.strategy.clone(),
                created_at_us: entry.created_at_us,
                accounts: target.bindings.iter().map(|b| b.account.clone()).collect(),
                written,
            });
            current.insert(name.clone(), entry.clone());
            pending.insert(name.clone(), entry.clone());
            completions.push(completed);
        }
        drop(pending);
        drop(current);
        drop(queue);
        self.changed.notify_one();
        self.archive_changed.notify_one();
        Ok(completions)
    }

    #[cfg(test)]
    pub(super) fn accept(&self, entry: Entry) {
        self.enqueue(&[PreparedTarget {
            entry,
            bindings: vec![],
        }])
        .unwrap();
    }

    pub(super) fn ensure_archive_since(&self, before_us: i64) -> Result<()> {
        anyhow::ensure!(
            self.archive_pending
                .lock()
                .unwrap()
                .iter()
                .all(|job| job.strategy.updated_at_us >= before_us),
            "old target archive writes are pending; retry after they drain"
        );
        Ok(())
    }

    pub fn persistence_status(&self) -> (usize, usize, bool) {
        (
            self.archive_pending.lock().unwrap().len(),
            self.pending.lock().unwrap().len(),
            self.archive_failed.load(Ordering::Acquire)
                || self.mirror_failed.load(Ordering::Acquire),
        )
    }

    pub fn close(&self) {
        let _queue = self.archive_pending.lock().unwrap();
        self.closing.store(true, Ordering::Release);
    }

    pub async fn drain_archive(&self) {
        loop {
            let changed = self.archive_drained.notified();
            if self.archive_pending.lock().unwrap().is_empty() {
                return;
            }
            changed.await;
        }
    }

    pub(super) async fn flush_archive(&self, archive: &Arc<PositionArchive>) -> Result<()> {
        // A single worker preserves every admitted event. Only PG coalesces.
        // Keep the front until its atomic write succeeds, including ambiguous retries.
        for _ in 0..64 {
            let Some((strategy, identity, accounts)) =
                self.archive_pending.lock().unwrap().front().map(|job| {
                    (
                        job.strategy.clone(),
                        job.created_at_us,
                        job.accounts.clone(),
                    )
                })
            else {
                return Ok(());
            };
            let archive = archive.clone();
            let message = tokio::task::spawn_blocking(move || {
                archive.append_publication(&strategy, identity, accounts)
            })
            .await??;
            let job = self.archive_pending.lock().unwrap().pop_front().unwrap();
            // A skipped unchanged publication drops the sender: no enrichment.
            if let Some(message) = message {
                let _ = job.written.send(message);
            }
            self.archive_drained.notify_one();
        }
        self.archive_changed.notify_one();
        Ok(())
    }

    pub fn install(&self, mut catalog: Catalog, archive: &PositionArchive) -> Result<()> {
        // Read storage before acquiring memory locks used by live publications.
        let recovered = catalog
            .entries
            .iter()
            .map(|(name, entry)| {
                Ok((
                    name.clone(),
                    archive.current_target(name, entry.created_at_us)?,
                ))
            })
            .collect::<Result<BTreeMap<_, _>>>()?;
        let mut recovered = recovered;
        // A cold strategy creation may reload metadata alongside other live
        // strategies. Never replace a target accepted while PG was being read.
        let mut current = self.current.write().unwrap();
        let mut pending = self.pending.lock().unwrap();
        pending.retain(|name, entry| {
            catalog
                .entries
                .get(name)
                .is_some_and(|e| e.created_at_us == entry.created_at_us)
        });
        for (name, entry) in &mut catalog.entries {
            let mirrored_at = entry.strategy.updated_at_us;
            if let Some(Some(current)) = recovered.remove(name) {
                if current.updated_at_us > entry.strategy.updated_at_us {
                    entry.strategy = current;
                    pending.insert(name.clone(), entry.clone());
                }
            }
            if let Some(live) = current.get(name) {
                if live.created_at_us == entry.created_at_us
                    && live.strategy.updated_at_us > entry.strategy.updated_at_us
                {
                    entry.strategy = live.strategy.clone();
                }
            }
            if entry.strategy.updated_at_us > mirrored_at {
                pending.insert(name.clone(), entry.clone());
            }
        }
        *current = catalog.entries.clone();
        *self.catalog.write().unwrap() = Arc::new(catalog);
        self.ready.store(true, Ordering::Release);
        if !pending.is_empty() {
            self.changed.notify_one();
        }
        Ok(())
    }

    pub async fn load(
        self: &Arc<Self>,
        pool: &PgPool,
        archive: &Arc<PositionArchive>,
    ) -> Result<()> {
        let mut catalog = Catalog::default();
        let identities = sqlx::query("SELECT strategy_name, (extract(epoch FROM created_at)*1000000)::bigint AS created_at_us FROM cta_position_strategies")
            .fetch_all(pool).await?.into_iter().map(|r| Ok((r.try_get::<String,_>("strategy_name")?, r.try_get::<i64,_>("created_at_us")?)))
            .collect::<Result<BTreeMap<_,_>>>()?;
        for strategy in strategy_catalog::list_position_strategies(pool).await? {
            let name = strategy.strategy_name.clone();
            let access = strategy_catalog::load_position_access(pool, &name)
                .await?
                .context("publication strategy disappeared")?;
            catalog.entries.insert(
                name.clone(),
                Entry {
                    strategy,
                    access,
                    created_at_us: identities[&name],
                },
            );
            catalog
                .bindings
                .extend(strategy_catalog::list_bindings_for_position(pool, &name).await?);
        }
        catalog.orders = strategy_catalog::list_order_strategies(pool).await?;
        catalog.fees = postgres::load_theoretical_twap_fee_rates(pool).await?;
        catalog.fallback_hashes =
            sqlx::query_scalar("SELECT token_hash FROM cta_publish_fallback_tokens")
                .fetch_all(pool)
                .await?;
        if !self.grant_only_sources.is_empty() {
            let ids: Vec<_> = self.grant_only_sources.iter().cloned().collect();
            for (user_id, source_id) in sqlx::query_as::<_, (i64, String)>(
                "SELECT user_id, source_id FROM cta_user_source_permissions WHERE source_id = ANY($1)",
            )
            .bind(ids)
            .fetch_all(pool)
            .await?
            {
                catalog.grant_only_viewers.entry(user_id).or_default().insert(source_id);
            }
        }
        // A configuration reload must not overwrite a concurrent login/logout
        // with a stale SQL snapshot (or resurrect a revoked session).
        let _sessions = self.session_mutations.lock().await;
        let mut sessions = BTreeMap::new();
        for row in sqlx::query("SELECT s.token_hash, (extract(epoch FROM s.expires_at)*1000000)::bigint AS expires_at_us, u.user_id,u.username,u.role FROM cta_auth_sessions s JOIN cta_users u ON u.user_id=s.user_id WHERE s.expires_at>now() AND NOT u.disabled")
            .fetch_all(pool).await? {
            sessions.insert(row.try_get("token_hash")?, (AuthUser { user_id: row.try_get("user_id")?, username: row.try_get("username")?, role: row.try_get("role")? }, row.try_get("expires_at_us")?));
        }
        *self.sessions.write().unwrap() = sessions;
        let archive = archive.clone();
        let targets = self.clone();
        tokio::task::spawn_blocking(move || targets.install(catalog, &archive)).await?
    }

    pub async fn flush(&self, pool: &PgPool) -> Result<()> {
        // One latest entry per strategy bounds memory even during a long PG outage.
        let pending = self.pending.lock().unwrap().clone();
        let mut failure = None;
        for (name, entry) in pending {
            let strategy = &entry.strategy;
            // UPDATE cannot resurrect deleted strategies; creation identity also
            // prevents an old queued update from touching a recreated name.
            let result = tokio::time::timeout(Duration::from_secs(3), sqlx::query("UPDATE cta_position_strategies SET targets=$2, symbol_order_strategy_overrides=$3, updated_at_us=$4, paced_twap_minutes=$6 WHERE strategy_name=$1 AND (extract(epoch FROM created_at)*1000000)::bigint=$5 AND updated_at_us <= $4")
                .bind(&name).bind(serde_json::to_value(&strategy.targets)?)
                .bind(serde_json::to_value(&strategy.symbol_order_strategy_overrides)?)
                .bind(strategy.updated_at_us).bind(entry.created_at_us).bind(strategy.paced_twap_minutes).execute(pool)).await
                .map_err(anyhow::Error::from).and_then(|r| r.map_err(anyhow::Error::from));
            if let Err(error) = result {
                failure.get_or_insert(error);
                continue;
            }
            let mut queue = self.pending.lock().unwrap();
            if queue.get(&name).is_some_and(|e| {
                e.created_at_us == entry.created_at_us
                    && e.strategy.updated_at_us == strategy.updated_at_us
            }) {
                queue.remove(&name);
            }
        }
        failure.map_or(Ok(()), Err)
    }
}

#[derive(Deserialize)]
struct BatchTokens(
    #[serde(deserialize_with = "publication::distinct_map")] BTreeMap<String, String>,
);

fn batch_tokens(
    headers: &HeaderMap,
    requests: &[SavePositionStrategyRequest],
) -> Option<BatchTokens> {
    if headers.get_all(PUBLISH_TOKEN_HEADER).iter().count() > 1 {
        return None;
    }
    let mut values = headers.get_all(BATCH_TOKENS_HEADER).iter();
    let Some(value) = values.next() else {
        return Some(BatchTokens(BTreeMap::new()));
    };
    if values.next().is_some() || headers.contains_key(PUBLISH_TOKEN_HEADER) {
        return None;
    }
    // Credentials are never part of target JSON, logs, errors or archived metadata.
    let tokens: BatchTokens = serde_json::from_slice(value.as_bytes()).ok()?;
    if tokens.0.is_empty()
        || tokens.0.iter().any(|(name, token)| {
            token.trim().is_empty()
                || !requests
                    .iter()
                    .any(|request| request.strategy_name == *name)
        })
    {
        return None;
    }
    Some(tokens)
}

#[derive(Serialize)]
struct BatchResponse {
    strategies: Vec<SavedPositionStrategyResponse>,
}

/// Called under every affected strategy lock and the shared configuration lease.
pub(super) async fn publish(
    state: WebState,
    user: Option<Extension<AuthUser>>,
    headers: HeaderMap,
    kind: PublishKind,
    requests: Vec<SavePositionStrategyRequest>,
) -> Result<Response, ApiError> {
    let started = Instant::now();
    // A queued request may have outlived a logout or role change. Never
    // reuse the pre-queue user, or silently downgrade it to an anonymous push.
    let user = match (
        user,
        auth::extract_session_cookie(headers.get(header::COOKIE).and_then(|v| v.to_str().ok())),
    ) {
        (Some(_), Some(token)) => match state.targets.session(&token) {
            Some(user) => Some(user),
            None => return Ok(unauthorized("publication session expired")),
        },
        (user, _) => user.map(|Extension(user)| user),
    };
    let session_user = user.as_ref();
    let template_access = session_user.map_or_else(Default::default, |user| {
        strategy_catalog::OrderTemplateAccess::for_user(&state.config, &user.username)
    });
    if requests
        .iter()
        .flat_map(|r| r.symbol_order_strategy_overrides.values())
        .any(|name| !template_access.allows(name))
    {
        return Ok(forbidden("order template is outside your allowed catalog"));
    }
    let mut catalog = match state.targets.catalog() {
        Ok(catalog) => catalog,
        Err(error) => return Ok(unavailable(error)),
    };
    let tokens = if kind == PublishKind::Batch {
        let Some(tokens) = batch_tokens(&headers, &requests) else {
            return Ok(bad_request("invalid batch publish token headers".into()));
        };
        tokens.0
    } else {
        BTreeMap::new()
    };
    if kind == PublishKind::Single
        && let [request] = requests.as_slice()
        && !catalog.entries.contains_key(&request.strategy_name)
    {
        // Strategy creation is a configuration operation. Machine tokens cannot
        // create names. Existing live targets never enter this PostgreSQL path.
        let Some(creator) = session_user else {
            return Ok(forbidden("login required to create a position strategy"));
        };
        if let Err(message) = strategy_catalog::validate_targets(&request.targets)
            .and_then(|_| {
                strategy_catalog::validate_symbol_order_strategy_overrides(
                    &request.targets,
                    &request.symbol_order_strategy_overrides,
                )
            })
            .and_then(|_| strategy_catalog::validate_paced_twap_minutes(request.paced_twap_minutes))
        {
            return Ok(bad_request(message));
        }
        if let Err(message) = require_experimental_algorithm_token(
            &headers,
            changed_override_uses_experimental_algorithm(request, None, &catalog.orders),
        ) {
            return Ok(forbidden(message));
        }
        if request
            .symbol_order_strategy_overrides
            .values()
            .any(|name| !catalog.orders.iter().any(|o| &o.strategy_name == name))
        {
            return Ok(bad_request(
                "unknown order strategy in symbol overrides".into(),
            ));
        }
        let _creation = state.targets.creation.lock().await;
        if !state
            .targets
            .catalog()?
            .entries
            .contains_key(&request.strategy_name)
        {
            strategy_catalog::create_position_strategy(
                &state.pool,
                request,
                creator.user_id,
                unix_now_us(),
            )
            .await?;
            state
                .targets
                .load(&state.pool, &state.position_archive)
                .await?;
        }
        catalog = state.targets.catalog()?;
    }
    // Authorize every existing strategy before preparing any account plans.
    // An unknown name in a batch cannot take the SQL-backed creation path.
    let shared = headers
        .get(PUBLISH_TOKEN_HEADER)
        .and_then(|v| v.to_str().ok());
    let denied = "position publish requires an authorized session or publish token for every existing strategy";
    let mut entries = Vec::with_capacity(requests.len());
    let mut updated_at_us = unix_now_us();
    for request in &requests {
        let name = &request.strategy_name;
        let Some(mut entry) = catalog.entries.get(name).cloned() else {
            return Ok(forbidden(denied));
        };
        let provided = tokens.get(name).map(String::as_str).or(shared);
        let matches = entry
            .access
            .publish_token_hash
            .as_deref()
            .is_some_and(|hash| auth::publish_token_matches(provided, hash))
            || catalog
                .fallback_hashes
                .iter()
                .any(|hash| auth::publish_token_matches(provided, hash));
        if !position_publish_allowed(session_user, Some(&entry.access), matches) {
            return Ok(forbidden(denied));
        }
        if let Some(current) = state.targets.current(name) {
            entry.strategy = current;
        }
        updated_at_us = updated_at_us.max(
            entry
                .strategy
                .updated_at_us
                .checked_add(1)
                .context("position target version exhausted")?,
        );
        entries.push(entry);
    }
    let context = Preparation {
        state: &state,
        catalog: &catalog,
        headers: &headers,
        template_access,
        named: catalog
            .orders
            .iter()
            .map(|o| (o.strategy_name.as_str(), &o.order_parameters))
            .collect(),
        updated_at_us,
    };
    let mut prepared = Vec::with_capacity(requests.len());
    for (request, entry) in requests.into_iter().zip(entries) {
        match context.prepare_target(entry, request) {
            Ok(target) => prepared.push(target),
            Err(response) => return Ok(response),
        }
    }
    dispatch(&context, kind, session_user, prepared, started).await
}

struct Preparation<'a> {
    state: &'a WebState,
    catalog: &'a Catalog,
    headers: &'a HeaderMap,
    template_access: strategy_catalog::OrderTemplateAccess<'a>,
    named: BTreeMap<&'a str, &'a OrderParameters>,
    updated_at_us: i64,
}

async fn dispatch(
    context: &Preparation<'_>,
    kind: PublishKind,
    session_user: Option<&AuthUser>,
    prepared: Vec<PreparedTarget<'_>>,
    started: Instant,
) -> Result<Response, ApiError> {
    let Preparation {
        state,
        catalog,
        template_access,
        updated_at_us,
        ..
    } = *context;
    let mut writes = Vec::new();
    for target in &prepared {
        // Paper bindings stop at the archive below; they have no Exec Redis.
        for binding in target.bindings.iter().filter(|b| !b.source.is_paper()) {
            let account = &binding.account;
            writes.push(StrategyWrite {
                source: binding.source,
                strategy_name: &account.binding_name,
                order_parameters: &binding.order,
                symbol_order_parameters: &binding.parameters,
                targets: &binding.targets,
                paced_twap_minutes: target.entry.strategy.paced_twap_minutes,
                projection: account.target_projection.as_ref(),
            });
        }
    }
    // Batch: one host Redis commit. Single POSTs retain independent account
    // dispatch and failure handling. Neither path touches Redis if unbound.
    let groups = match kind {
        PublishKind::Single => writes.into_iter().map(|write| vec![write]).collect(),
        PublishKind::Batch if writes.is_empty() => Vec::new(),
        PublishKind::Batch => vec![writes],
    };
    let mut publications = Vec::with_capacity(groups.len());
    for group in groups {
        match state.redis_runtime.prepare_publication(group) {
            Ok(plan) => publications.push(plan),
            Err(error) => return Ok(bad_request(error.to_string())),
        }
    }
    let prepare_ms = started.elapsed().as_millis() as u64;
    let completions = match state.targets.enqueue(&prepared) {
        Ok(completed) => completed,
        Err(error) => return Ok(unavailable(error)),
    };
    let enqueue_ms = started.elapsed().as_millis() as u64 - prepare_ms;
    // No disk writes, SQL or account snapshot HTTP are awaited before Exec.
    let results = futures_util::future::join_all(publications.into_iter().map(|plan| async {
        let views = state.redis_runtime.publish_prepared(plan).await?;
        state
            .reload_notify
            .notify_confirmed(&state.config.sources, &views);
        Ok::<_, anyhow::Error>(views)
    }))
    .await;
    let mut confirmed = BTreeMap::new();
    let mut failed = false;
    for result in results {
        match result {
            Ok(views) => {
                for view in views {
                    confirmed.insert((view.source_id.clone(), view.strategy_name.clone()), view);
                }
            }
            Err(error) => {
                warn!(%error, updated_at_us, "Exec publication failed after target admission");
                failed = true;
            }
        }
    }
    enrich(&state, &prepared, completions);
    let visible = session_user.map(|user| {
        let configured = state.config.sources.iter().map(|s| s.id.clone()).collect();
        let mut visible = auth::visible_source_boundary(
            &configured,
            &state.config.dashboard.source_viewers,
            Some(&user.username),
        );
        let grants = catalog.grant_only_viewers.get(&user.user_id);
        visible.retain(|source| {
            !state.targets.grant_only_sources.contains(source)
                || grants.is_some_and(|ids| ids.contains(source))
        });
        visible
    });
    let mut strategies = Vec::with_capacity(prepared.len());
    for target in prepared {
        let mut saved = target.entry.strategy;
        let mut publishes = Vec::new();
        for binding in &target.bindings {
            let account = &binding.account;
            let key = (account.source_id.clone(), account.binding_name.clone());
            if binding.source.is_paper() {
                // Archived above; theoretical NAV is the paper account's execution.
                publishes.push(BindingPublishResult {
                    source_id: key.0,
                    binding_name: key.1,
                    shares: account.shares,
                    published: None,
                    error: None,
                });
            } else if let Some(published) = confirmed.remove(&key) {
                publishes.push(BindingPublishResult {
                    source_id: key.0,
                    binding_name: key.1,
                    shares: account.shares,
                    published: Some(published),
                    error: None,
                });
            } else {
                failed = true;
            }
        }
        tracing::debug!(strategy_name = %saved.strategy_name, updated_at_us,
            preparation_ms = prepare_ms, enqueue_ms, publish_ms = started.elapsed().as_millis() as u64 - prepare_ms - enqueue_ms,
            account_count = publishes.len(), "position strategy publish stages completed");
        publishes
            .sort_by(|a, b| (&a.source_id, &a.binding_name).cmp(&(&b.source_id, &b.binding_name)));
        if let Some(visible) = &visible {
            publishes.retain(|p| visible.contains(&p.source_id));
        }
        template_access.filter_overrides(&mut saved.symbol_order_strategy_overrides);
        strategies.push(SavedPositionStrategyResponse {
            strategy: saved,
            publishes,
        });
    }
    if failed {
        let error = match kind {
            PublishKind::Single => {
                "target queued for persistence; at least one Exec publication failed; retry the target update"
            }
            PublishKind::Batch => {
                "batch queued for persistence; Redis publication not confirmed; check current targets before retrying"
            }
        };
        return Ok((
            StatusCode::BAD_GATEWAY,
            Json(ErrorResponse {
                error: error.into(),
            }),
        )
            .into_response());
    }
    Ok(match kind {
        PublishKind::Single => (NO_STORE, Json(strategies.remove(0))).into_response(),
        PublishKind::Batch => (NO_STORE, Json(BatchResponse { strategies })).into_response(),
    })
}

fn unavailable(error: anyhow::Error) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(ErrorResponse {
            error: error.to_string(),
        }),
    )
        .into_response()
}

impl<'a> Preparation<'a> {
    fn prepare_target(
        &self,
        mut entry: Entry,
        mut request: SavePositionStrategyRequest,
    ) -> Result<PreparedTarget<'a>, Response> {
        let Self {
            state,
            catalog,
            headers,
            template_access,
            ref named,
            updated_at_us,
        } = *self;
        // A session editing the visible target keeps hidden overrides for symbols
        // it retains unless it selects an allowed replacement.
        for (symbol, name) in &entry.strategy.symbol_order_strategy_overrides {
            if !template_access.allows(name) && request.targets.contains_key(symbol) {
                request
                    .symbol_order_strategy_overrides
                    .entry(symbol.clone())
                    .or_insert_with(|| name.clone());
            }
        }
        if let Err(message) = require_experimental_algorithm_token(
            headers,
            changed_override_uses_experimental_algorithm(
                &request,
                Some(&entry.strategy),
                &catalog.orders,
            ),
        ) {
            return Err(forbidden(message));
        }
        if let Err(message) = strategy_catalog::validate_targets(&request.targets)
            .and_then(|_| strategy_catalog::validate_paced_twap_minutes(request.paced_twap_minutes))
        {
            return Err(bad_request(message));
        }
        if let Err(message) = strategy_catalog::validate_symbol_order_strategy_overrides(
            &request.targets,
            &request.symbol_order_strategy_overrides,
        ) {
            return Err(bad_request(message));
        }
        let mut overrides = BTreeMap::new();
        for (symbol, name) in &request.symbol_order_strategy_overrides {
            let Some(parameters) = named.get(name.as_str()) else {
                return Err(bad_request(format!("unknown order strategy: {name}")));
            };
            overrides.insert(symbol.clone(), (*parameters).clone());
        }
        let saved = strategy_catalog::PositionStrategy {
            strategy_name: request.strategy_name,
            targets: request.targets,
            symbol_order_strategy_overrides: request.symbol_order_strategy_overrides,
            paced_twap_minutes: request.paced_twap_minutes,
            updated_at_us,
        };
        let mut bindings = Vec::new();
        for binding in catalog
            .bindings
            .iter()
            .filter(|b| b.position_strategy_name == saved.strategy_name && b.shares > 0.0)
        {
            let source = match resolve_publish_source(&state.config, &binding.source_id) {
                Ok(source) => source,
                Err(error) => return Err(publish_failure_response(error)),
            };
            for symbol in saved.targets.keys().chain(overrides.keys()) {
                if let Err(error) = crate::exec_routing::validate_target_symbol(source, symbol) {
                    return Err(bad_request(error.to_string()));
                }
            }
            let order = named
                .get(binding.order_strategy_name.as_str())
                .context("binding order strategy is missing")
                .map_err(|error| ApiError(error).into_response())?;
            let projection = state
                .redis_runtime
                .project_targets(source, &saved.targets, binding.shares)
                .map_err(unavailable)?;
            let targets = projection.as_ref().map_or_else(
                || strategy_catalog::scale_targets(&saved.targets, binding.shares),
                |p| p.targets.clone(),
            );
            let parameters = projection
                .as_ref()
                .map_or_else(|| overrides.clone(), |p| p.remap(&overrides));
            if let Err(message) = strategy_catalog::validate_targets(&targets) {
                return Err(bad_request(message));
            }
            if let Err(error) = state.account_modes.check(source, &targets) {
                return Err(publish_failure_response(error));
            }
            let mut archived = crate::position_archive::published_account(
                &source.id,
                &binding.binding_name,
                binding.shares,
            );
            archived.target_projection = projection;
            archived.set_theoretical_fees(Some(
                catalog
                    .fees
                    .get(&source.id)
                    .context("missing archived account fees")
                    .map_err(|error| ApiError(error).into_response())?
                    .clone(),
            ));
            bindings.push(PreparedBinding {
                source,
                account: archived,
                order: (*order).clone(),
                parameters,
                targets,
            });
        }
        entry.strategy = saved;
        Ok(PreparedTarget { entry, bindings })
    }
}

/// One optional background job per request, not per member: large batches
/// should not exhaust the job limit and silently skip their later strategies.
/// A source's bindings all observe the same snapshot with their own Exec names.
fn enrich(state: &WebState, targets: &[PreparedTarget<'_>], completions: Vec<Completion>) {
    let Ok(permit) = state.factual_jobs.clone().try_acquire_owned() else {
        return;
    };
    let mut sources = BTreeMap::<String, Vec<(usize, String)>>::new();
    for (index, target) in targets.iter().enumerate() {
        for binding in &target.bindings {
            let account = &binding.account;
            sources
                .entry(account.source_id.clone())
                .or_default()
                .push((index, account.binding_name.clone()));
        }
    }
    if sources.is_empty() {
        return;
    }
    let state = state.clone();
    tokio::spawn(async move {
        let _permit = permit;
        // Observe factual positions only for archived publications; unchanged
        // repeats are not archived and need no Exec Viz snapshot.
        let mut archived = Vec::with_capacity(completions.len());
        for completion in completions {
            archived.push(completion.await.ok());
        }
        if archived.iter().all(Option::is_none) {
            return;
        }
        let mut positions = vec![Vec::new(); archived.len()];
        for (id, bindings) in sources {
            let bindings = bindings
                .into_iter()
                .filter(|(index, _)| archived[*index].is_some())
                .collect::<Vec<_>>();
            if bindings.is_empty() {
                continue;
            }
            let Some(url) = state
                .config
                .sources
                .iter()
                .find(|s| s.id == id && s.enabled)
                .and_then(SourceConfig::exec_viz_origin)
            else {
                continue;
            };
            let snapshot = match state.viz_snapshot.fetch_snapshot(&id, url).await {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    warn!(source_id = %id, %error, "Exec Viz snapshot factual positions unavailable");
                    continue;
                }
            };
            for (index, name) in bindings {
                positions[index].push(
                    crate::viz_snapshot::extract_strategy_positions_from_decoded(
                        &id, &name, &snapshot,
                    ),
                );
            }
        }
        for (message, positions) in archived.into_iter().zip(positions) {
            let Some(message) = message else {
                continue;
            };
            if positions.is_empty() {
                continue;
            }
            let archive = state.position_archive.clone();
            let result = tokio::task::spawn_blocking(move || {
                archive.enrich_factual_positions(message, positions)
            })
            .await;
            if !matches!(result, Ok(Ok(()))) {
                warn!("factual position archive enrichment failed");
            }
        }
    });
}

pub(super) fn spawn(state: &WebState) {
    let reload_state = state.clone();
    tokio::spawn(async move {
        loop {
            reload_state.targets.reload.notified().await;
            loop {
                let _guard = reload_state.configuration_lock.write().await;
                match reload_state
                    .targets
                    .load(&reload_state.pool, &reload_state.position_archive)
                    .await
                {
                    Ok(()) => break,
                    Err(error) => {
                        warn!(%error, "publication catalog reload failed; target admission remains closed")
                    }
                }
                drop(_guard);
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    });
    // Both stores follow the same wake / flush / retry loop, independently.
    for store in [Store::RocksDb, Store::Postgres] {
        spawn_store(state, store);
    }
}

fn spawn_store(state: &WebState, store: Store) -> tokio::task::JoinHandle<()> {
    let state = state.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        loop {
            let (changed, failed) = match store {
                Store::RocksDb => (
                    &state.targets.archive_changed,
                    &state.targets.archive_failed,
                ),
                Store::Postgres => (&state.targets.changed, &state.targets.mirror_failed),
            };
            tokio::select! { _ = interval.tick() => {}, _ = changed.notified() => {} }
            let result = match store {
                Store::RocksDb => state.targets.flush_archive(&state.position_archive).await,
                Store::Postgres => state.targets.flush(&state.pool).await,
            };
            failed.store(result.is_err(), Ordering::Release);
            if let Err(error) = result {
                warn!(?store, %error, "target persistence delayed; queued writes retained for retry");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    mod batch;

    fn entry(name: &str, qty: f64, ts: i64) -> Entry {
        Entry {
            strategy: strategy_catalog::PositionStrategy {
                strategy_name: name.into(),
                targets: BTreeMap::from([(
                    "BTCUSDT".into(),
                    crate::order_config::TargetPosition::new(qty, 0).unwrap(),
                )]),
                symbol_order_strategy_overrides: BTreeMap::new(),
                paced_twap_minutes: None,
                updated_at_us: ts,
            },
            created_at_us: 7,
            access: strategy_catalog::PositionAccess {
                created_by_user_id: Some(1),
                publish_token_hash: None,
                open_visibility: false,
                manager_user_ids: vec![],
                grants: BTreeMap::new(),
            },
        }
    }

    async fn send(state: &WebState, name: &str, qty: f64, token: Option<&str>) -> Response {
        let mut headers = HeaderMap::new();
        if let Some(token) = token {
            headers.insert(PUBLISH_TOKEN_HEADER, token.parse().unwrap());
        }
        tokio::time::timeout(
            Duration::from_secs(2),
            save_position_strategy(
                State(state.clone()),
                ConnectInfo("127.0.0.1:1".parse().unwrap()),
                None,
                headers,
                Json(SavePositionStrategyRequest {
                    strategy_name: name.into(),
                    targets: BTreeMap::from([(
                        "BTCUSDT".into(),
                        crate::order_config::TargetPosition::new(qty, 0).unwrap(),
                    )]),
                    symbol_order_strategy_overrides: BTreeMap::new(),
                    paced_twap_minutes: None,
                }),
            ),
        )
        .await
        .expect("live target must not wait for either durable store")
        .unwrap_or_else(|e| panic!("{}", e.0))
    }

    #[tokio::test]
    async fn pending_auth_sql_and_cancelled_auth_requests_leave_target_admission_open() {
        use std::future::{Future, poll_fn};
        use std::pin::Pin;
        use std::task::Poll;

        let (_dir, mut state, _, _, _) = super::super::tests::timeline_test_state(90);
        // A local listener deliberately never answers PostgreSQL handshakes.
        // Poll each real handler into its SQL wait before attempting a publish.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        state.pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_lazy_with(
                sqlx::postgres::PgConnectOptions::new()
                    .host("127.0.0.1")
                    .port(listener.local_addr().unwrap().port())
                    .ssl_mode(sqlx::postgres::PgSslMode::Disable),
            );
        let mut catalog = Catalog::default();
        catalog.entries.insert("live".into(), entry("live", 0.0, 1));
        state
            .targets
            .install(catalog, &state.position_archive)
            .unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(header::COOKIE, "cta_session=logout-token".parse().unwrap());
        type AuthRequest = Pin<Box<dyn Future<Output = Result<Response, ApiError>>>>;
        let requests: Vec<AuthRequest> = vec![
            Box::pin(auth_login(
                State(state.clone()),
                Json(auth::LoginRequest {
                    username: "test".into(),
                    password: "test-password".into(),
                }),
            )),
            Box::pin(auth_logout(State(state.clone()), headers)),
            Box::pin(auth_register(
                State(state.clone()),
                HeaderMap::new(),
                Json(auth::RegisterRequest {
                    username: "test".into(),
                    password: "test-password".into(),
                }),
            )),
            Box::pin(auth_create_user(
                State(state.clone()),
                Extension(AuthUser {
                    user_id: 1,
                    username: "admin".into(),
                    role: "admin".into(),
                }),
                Json(auth::CreateUserRequest {
                    username: "test".into(),
                    password: "test-password".into(),
                    role: None,
                }),
            )),
        ];
        for mut request in requests {
            assert!(
                poll_fn(|cx| Poll::Ready(request.as_mut().poll(cx)))
                    .await
                    .is_pending()
            );
            assert!(state.configuration_lock.try_write().is_ok());
            assert_eq!(
                send(&state, "live", 1.0, None).await.status(),
                StatusCode::OK
            );
            drop(request);
            assert_eq!(
                send(&state, "live", 2.0, None).await.status(),
                StatusCode::OK
            );
        }
        state.pool.close().await;
    }

    #[tokio::test]
    async fn session_updates_do_not_invalidate_or_depend_on_the_catalog() {
        let (_dir, state, _, _, _) = super::super::tests::timeline_test_state(90);
        state.pool.close().await;
        let mut catalog = Catalog::default();
        catalog.entries.insert("live".into(), entry("live", 0.0, 1));
        state
            .targets
            .install(catalog.clone(), &state.position_archive)
            .unwrap();
        let user = AuthUser {
            user_id: 1,
            username: "test".into(),
            role: "user".into(),
        };
        let mutation = state.targets.session_mutations.lock().await;
        state
            .targets
            .insert_session("new-session", user, unix_now_us() + 60_000_000);
        assert_eq!(state.targets.session("new-session").unwrap().user_id, 1);
        assert_eq!(
            send(&state, "live", 1.0, None).await.status(),
            StatusCode::OK
        );
        state
            .targets
            .install(catalog, &state.position_archive)
            .unwrap();
        assert!(state.targets.session("new-session").is_some());
        state.targets.remove_session("new-session");
        assert!(state.targets.session("new-session").is_none());
        drop(mutation);
        assert_eq!(
            send(&state, "live", 2.0, None).await.status(),
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn closed_postgres_does_not_block_targets_and_recovery_uses_rocksdb() {
        let (_dir, state, _, _, _) = super::super::tests::timeline_test_state(90);
        state.pool.close().await;
        let mut catalog = Catalog::default();
        catalog.entries.insert("live".into(), entry("live", 0.0, 1));
        state
            .targets
            .install(catalog.clone(), &state.position_archive)
            .unwrap();
        assert_eq!(
            send(&state, "live", 1.0, None).await.status(),
            StatusCode::OK
        );
        assert_eq!(
            send(&state, "live", 2.0, None).await.status(),
            StatusCode::OK
        );
        assert_eq!(
            send(&state, "unknown", 3.0, None).await.status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(state.targets.pending.lock().unwrap().len(), 1);
        assert!(state.targets.flush(&state.pool).await.is_err());
        assert_eq!(
            state.targets.current("live").unwrap().targets["BTCUSDT"].qty,
            2.0
        );
        state
            .targets
            .flush_archive(&state.position_archive)
            .await
            .unwrap();
        assert_eq!(state.position_archive.scan_from(0).unwrap().len(), 2);
        let recovered = Targets::default();
        recovered
            .install(catalog.clone(), &state.position_archive)
            .unwrap();
        assert_eq!(
            recovered.current("live").unwrap().targets["BTCUSDT"].qty,
            2.0
        );
        assert_eq!(recovered.pending.lock().unwrap().len(), 1);
        // A deleted and recreated catalog name cannot inherit its predecessor's target.
        catalog.entries.get_mut("live").unwrap().created_at_us = 8;
        recovered.install(catalog, &state.position_archive).unwrap();
        assert_eq!(
            recovered.current("live").unwrap().targets["BTCUSDT"].qty,
            0.0
        );
        assert!(recovered.pending.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn configuration_edits_close_admission_and_revoked_tokens_are_not_cached() {
        let (_dir, state, _, _, _) = super::super::tests::timeline_test_state(90);
        state.pool.close().await;
        let mut catalog = Catalog::default();
        let mut protected = entry("protected", 0.0, 1);
        protected.access.publish_token_hash = Some(auth::publish_token_hash("old-token"));
        catalog.entries.insert("protected".into(), protected);
        state.targets.insert_session(
            "expired",
            AuthUser {
                user_id: 1,
                username: "test".into(),
                role: "user".into(),
            },
            1,
        );
        state
            .targets
            .install(catalog.clone(), &state.position_archive)
            .unwrap();
        assert!(state.targets.session("expired").is_none());
        assert_eq!(
            send(&state, "protected", 1.0, Some("wrong-token"))
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            send(&state, "protected", 1.0, Some("old-token"))
                .await
                .status(),
            StatusCode::OK
        );
        let editing = state.targets.edit(&state.configuration_lock).await;
        assert_eq!(
            send(&state, "protected", 2.0, Some("old-token"))
                .await
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        drop(editing);
        assert_eq!(
            send(&state, "protected", 2.0, Some("old-token"))
                .await
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        catalog
            .entries
            .get_mut("protected")
            .unwrap()
            .access
            .publish_token_hash = Some(auth::publish_token_hash("new-token"));
        state
            .targets
            .install(catalog, &state.position_archive)
            .unwrap();
        assert_eq!(
            send(&state, "protected", 2.0, Some("old-token"))
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            send(&state, "protected", 2.0, Some("new-token"))
                .await
                .status(),
            StatusCode::OK
        );
        state
            .targets
            .flush_archive(&state.position_archive)
            .await
            .unwrap();
        assert_eq!(state.position_archive.scan_from(0).unwrap().len(), 2);
    }

    #[tokio::test]
    async fn failed_archive_retries_every_event_while_memory_and_pg_queue_keep_latest() {
        let (dir, mut state, _, _, _) = super::super::tests::timeline_test_state(90);
        state.pool.close().await;
        let db = ManagerDb::open(&dir.path().join("retry-store")).unwrap();
        state.position_archive = Arc::new(PositionArchive::open(db.clone()).unwrap());
        let mut catalog = Catalog::default();
        catalog.entries.insert("live".into(), entry("live", 0.0, 1));
        state
            .targets
            .install(catalog, &state.position_archive)
            .unwrap();
        assert_eq!(
            send(&state, "live", 1.0, None).await.status(),
            StatusCode::OK
        );
        // Force an archive error in the isolated queue to exercise retry retention.
        let received_at = {
            let mut queue = state.targets.archive_pending.lock().unwrap();
            let job = queue.front_mut().unwrap();
            let received_at = job.strategy.updated_at_us;
            job.strategy.updated_at_us = 0;
            received_at
        };
        assert!(
            state
                .targets
                .flush_archive(&state.position_archive)
                .await
                .is_err()
        );
        assert_eq!(
            send(&state, "live", 2.0, None).await.status(),
            StatusCode::OK
        );
        assert_eq!(state.targets.persistence_status().0, 2);
        assert_eq!(state.targets.pending.lock().unwrap().len(), 1);
        assert_eq!(
            state.targets.current("live").unwrap().targets["BTCUSDT"].qty,
            2.0
        );
        state
            .targets
            .archive_pending
            .lock()
            .unwrap()
            .front_mut()
            .unwrap()
            .strategy
            .updated_at_us = received_at;
        state
            .targets
            .flush_archive(&state.position_archive)
            .await
            .unwrap();
        state.targets.drain_archive().await;
        let messages = state.position_archive.scan_from(0).unwrap();
        assert_eq!(
            messages
                .iter()
                .map(|m| m.strategy.targets["BTCUSDT"].qty)
                .collect::<Vec<_>>(),
            vec![1.0, 2.0]
        );
        assert_eq!(
            state
                .position_archive
                .current_target("live", 7)
                .unwrap()
                .unwrap()
                .targets["BTCUSDT"]
                .qty,
            2.0
        );
    }

    #[tokio::test]
    async fn full_or_closing_queue_rejects_before_changing_current_target() {
        let (_dir, state, _, _, _) = super::super::tests::timeline_test_state(90);
        state.pool.close().await;
        let mut catalog = Catalog::default();
        catalog.entries.insert("live".into(), entry("live", 0.0, 1));
        state
            .targets
            .install(catalog, &state.position_archive)
            .unwrap();
        state.targets.close();
        assert_eq!(
            send(&state, "live", 1.0, None).await.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            state.targets.current("live").unwrap().targets["BTCUSDT"].qty,
            0.0
        );
        state.targets.closing.store(false, Ordering::Release);
        for index in 0..MAX_PENDING_ARCHIVES {
            state
                .targets
                .accept(entry("live", index as f64, index as i64 + 2));
        }
        assert_eq!(
            send(&state, "live", 999.0, None).await.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(state.targets.persistence_status().0, MAX_PENDING_ARCHIVES);
        assert_eq!(
            state.targets.current("live").unwrap().targets["BTCUSDT"].qty,
            (MAX_PENDING_ARCHIVES - 1) as f64
        );
    }

    #[tokio::test]
    #[ignore = "requires EXEC_REDIS_TEST_SERVER_BIN pointing to an isolated redis-server binary"]
    async fn exec_receives_latest_targets_with_pg_closed_and_archive_and_snapshot_stalled() {
        use redis::AsyncCommands;
        let (_dir, mut state, source_id, _, _) = super::super::tests::timeline_test_state(90);
        // Existing strategy POSTs must work while the first NAV build is pending.
        state.cache.write().await.loaded = None;
        let (_server, runtime, mut connection, _) =
            crate::redis_runtime::tests::isolated_redis().await;
        state.redis_runtime = runtime;
        let (hub, receive) = ReloadNotifyHub::capture();
        state.reload_notify = hub;
        state.pool.close().await;
        let source = &mut Arc::make_mut(&mut state.config).sources[0];
        source.exec_config_url = Some("http://127.0.0.1:1".into());
        source.ipc_namespace = Some(format!(
            "target_publish_test_{}_{}",
            std::process::id(),
            unix_now_us()
        ));
        // Never allow HTTP snapshot collection onto the critical path.
        let stalled = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        source.exec_viz_url = Some(format!("http://{}", stalled.local_addr().unwrap()));
        let mut catalog = Catalog::default();
        catalog.entries.insert("live".into(), entry("live", 0.0, 1));
        catalog.orders.push(strategy_catalog::OrderStrategy {
            strategy_name: "twap".into(),
            order_parameters: Default::default(),
            updated_at_us: 1,
        });
        catalog.bindings.push(strategy_catalog::AccountBinding {
            source_id: source_id.clone(),
            binding_name: "live".into(),
            position_strategy_name: "live".into(),
            order_strategy_name: "twap".into(),
            shares: 2.0,
            updated_at_us: 1,
        });
        catalog.fees.insert(source_id.clone(), 0.0001.into());
        state
            .targets
            .install(catalog.clone(), &state.position_archive)
            .unwrap();
        // A missing startup mode still blocks nonzero targets before any write.
        assert_eq!(
            send(&state, "live", 1.0, None).await.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert!(state.position_archive.scan_from(0).unwrap().is_empty());
        state.account_modes = Arc::new(account_mode::AccountModes::verified_fixture(&source_id));
        // Hold the real archive sequence lock on a blocking thread. Both target
        // versions must still reach Redis before storage is allowed to proceed.
        struct Release(Option<std::sync::mpsc::Sender<()>>);
        impl Drop for Release {
            fn drop(&mut self) {
                if let Some(sender) = self.0.take() {
                    let _ = sender.send(());
                }
            }
        }
        let (release, blocked) = std::sync::mpsc::channel();
        let release = Release(Some(release));
        let (entered, waiting) = tokio::sync::oneshot::channel();
        let archive = state.position_archive.clone();
        let blocker = tokio::task::spawn_blocking(move || {
            archive.hold_writes(|| {
                let _ = entered.send(());
                let _ = blocked.recv();
            })
        });
        waiting.await.unwrap();
        let writer = spawn_store(&state, Store::RocksDb);
        for qty in [1.0, 2.0] {
            assert_eq!(
                send(&state, "live", qty, None).await.status(),
                StatusCode::OK
            );
            let raw: String = connection
                .get(format!("{source_id}:binance-futures:batch_exec:live"))
                .await
                .unwrap();
            let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(value["targets"]["BTCUSDT"]["qty"], qty * 2.0);
            let (id, notify) = receive().unwrap();
            assert_eq!(id, source_id);
            assert_eq!(notify.strategy_name, "live");
            assert_eq!(notify.updated_at_us, value["updated_at_us"]);
            assert!(receive().is_none());
        }
        assert_eq!(state.targets.persistence_status().0, 2);
        assert!(state.position_archive.scan_from(0).unwrap().is_empty());
        // Removing the binding from the prepared catalog cannot publish its old shares.
        catalog.bindings.clear();
        state
            .targets
            .install(catalog, &state.position_archive)
            .unwrap();
        assert_eq!(
            send(&state, "live", 3.0, None).await.status(),
            StatusCode::OK
        );
        let raw: String = connection
            .get(format!("{source_id}:binance-futures:batch_exec:live"))
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&raw).unwrap()["targets"]["BTCUSDT"]["qty"],
            4.0
        );
        drop(release);
        blocker.await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), state.targets.drain_archive())
            .await
            .unwrap();
        writer.abort();
        let messages = state.position_archive.scan_from(0).unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[1].published_accounts[0].shares, 2.0);
        assert_eq!(messages[1].strategy.targets["BTCUSDT"].qty, 2.0);
        assert!(messages[2].published_accounts.is_empty());
        drop(stalled);
    }

    /// Paper bindings must archive like any account, yet never reach Redis,
    /// Exec reload IPC or the exchange account-mode check.
    #[tokio::test]
    async fn paper_binding_archives_target_without_exec_delivery() {
        let (_dir, mut state, source_id, _, _) = super::super::tests::timeline_test_state(90);
        state.cache.write().await.loaded = None;
        let (hub, receive) = ReloadNotifyHub::capture();
        state.reload_notify = hub;
        let source = &mut Arc::make_mut(&mut state.config).sources[0];
        source.kind = crate::config::SourceKind::Paper;
        source.exec_config_url = None;
        source.exec_viz_url = None;
        source.gateway_prefix = None;
        // No startup mode verification exists, and none is needed for paper.
        state.account_modes = Arc::new(account_mode::AccountModes::default());
        let mut catalog = Catalog::default();
        catalog.entries.insert("live".into(), entry("live", 0.0, 1));
        catalog.orders.push(strategy_catalog::OrderStrategy {
            strategy_name: "twap".into(),
            order_parameters: Default::default(),
            updated_at_us: 1,
        });
        catalog.bindings.push(strategy_catalog::AccountBinding {
            source_id: source_id.clone(),
            binding_name: "live".into(),
            position_strategy_name: "live".into(),
            order_strategy_name: "twap".into(),
            shares: 2.0,
            updated_at_us: 1,
        });
        catalog.fees.insert(source_id.clone(), 0.0001.into());
        state
            .targets
            .install(catalog, &state.position_archive)
            .unwrap();
        let writer = spawn_store(&state, Store::RocksDb);
        let response = send(&state, "live", 1.5, None).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["publishes"][0]["source_id"], source_id.as_str());
        assert!(body["publishes"][0]["published"].is_null());
        assert!(body["publishes"][0]["error"].is_null());
        assert!(receive().is_none());
        tokio::time::timeout(Duration::from_secs(2), state.targets.drain_archive())
            .await
            .unwrap();
        writer.abort();
        let messages = state.position_archive.scan_from(0).unwrap();
        let last = messages.last().unwrap();
        assert_eq!(last.published_accounts[0].source_id, source_id);
        assert_eq!(last.published_accounts[0].shares, 2.0);
        assert_eq!(last.strategy.targets["BTCUSDT"].qty, 1.5);
    }
}
