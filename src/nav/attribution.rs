//! Optional, immutable reporting overlay for a verified native repair batch.
//! No date/symbol matching during replay. Only the exact audited rows may change
//! owners, and only in the derived NAV view. The original history remains raw.
use super::*;
use anyhow::ensure;
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    sync::OnceLock,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Proof {
    key: String,
    sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    source_id: String,
    db_identity: String,
    label: String,
    batch: Proof,
    paced_new: Proof,
    closes: Vec<Proof>,
}

#[derive(Deserialize)]
struct Batch {
    batch_id: String,
    status: String,
    binding: Binding,
    mutations: Vec<Mutation>,
}
#[derive(Deserialize)]
struct Binding {
    source_id: String,
    db_identity: String,
    venue: i16,
}
#[derive(Deserialize)]
struct Mutation {
    cf: String,
    key: String,
    value_sha256: String,
}

struct Overlay {
    source: String,
    path: PathBuf,
    identity: String,
    digest: String,
    revision: u64,
    entries: BTreeMap<i64, (NavEvent, event_text::Owner)>,
}

static ACTIVE: OnceLock<Overlay> = OnceLock::new();

pub(super) fn incident(name: &str) -> bool {
    name.strip_prefix("人工误操作_").is_some_and(|d| {
        d.len() == 8
            && d.bytes().all(|b| b.is_ascii_digit())
            && chrono::NaiveDate::parse_from_str(d, "%Y%m%d").is_ok()
    })
}

fn verified(bytes: &[u8], digest: &str) -> Result<()> {
    ensure!(
        hex::encode(Sha256::digest(bytes)) == digest,
        "attribution SHA-256 mismatch"
    );
    Ok(())
}

fn shared_owner(new: &UniformOrderEvent, fill: &UniformOrderEvent) -> Result<String> {
    ensure!(
        new.status == "NEW"
            && new.amount_update == 0.
            && new.venue_code == fill.venue_code
            && new.client_order_id == fill.client_order_id
            && new.client_order_id > 0
            && new.symbol == fill.symbol
            && new.side_code == fill.side_code
            && new.update_ts_us <= fill.update_ts_us
            && new.amount_initial == fill.amount_update
            && fill.amount_initial == fill.amount_update
            && fill.status == "FILLED"
            && fill.from_key_text == "account_only:paced",
        "shared repair requires the entire order and its original NEW"
    );
    // Only a full single fill has an unambiguous per-leg delta from the NEW.
    let mut plan: Vec<(String, i64, i64, i64)> = serde_json::from_str(
        new.from_key_text
            .strip_prefix("paced_exec:")
            .context("missing frozen plan")?,
    )?;
    for (_, _, lots, delta) in &mut plan {
        ensure!(*delta == 0, "frozen NEW already has a fill");
        *delta = *lots;
    }
    let text = format!("paced_exec:{}", serde_json::to_string(&plan)?);
    paced::decode(&text, fill.amount_update, Some(new.amount_initial))?;
    Ok(text)
}

fn build(m: Manifest, source: &SourceConfig, digest: String, db: &rocksdb::DB) -> Result<Overlay> {
    let identity = std::fs::read_to_string(source.rocksdb_path.join("IDENTITY"))?;
    ensure!(
        identity.trim() == m.db_identity && !m.db_identity.is_empty(),
        "wrong attribution DB"
    );
    let repairs = db
        .cf_handle("native_fill_repairs")
        .context("no native repair audit")?;
    let raw = db
        .get_cf(repairs, m.batch.key.as_bytes())?
        .context("missing repair batch")?;
    verified(&raw, &m.batch.sha256)?;
    let batch: Batch = serde_json::from_slice(&raw)?;
    ensure!(
        batch.status == "committed"
            && format!("batch:{}", batch.batch_id) == m.batch.key
            && batch.binding.source_id == source.id
            && batch.binding.db_identity == m.db_identity
            && batch.binding.venue == 1,
        "wrong repair batch or binding"
    );
    let uniform = db
        .cf_handle(crate::model::UNIFORM_ORDERS_CF)
        .context("missing uniform orders")?;
    let read = |proof: Proof| -> Result<UniformOrderEvent> {
        let bytes = db
            .get_cf(uniform, proof.key.as_bytes())?
            .context("missing attribution row")?;
        verified(&bytes, &proof.sha256)?;
        let event = decode_uniform_order(proof.key.as_bytes(), &bytes)?;
        ensure!(
            event.venue_code == 1 && event.record_key == proof.key,
            "unexpected event identity"
        );
        Ok(event)
    };
    let new = read(m.paced_new)?;
    let mut rows = Vec::new();
    let mut shared = None;
    for mutation in batch
        .mutations
        .into_iter()
        .filter(|v| v.cf == crate::model::UNIFORM_ORDERS_CF)
    {
        let event = read(Proof {
            key: mutation.key,
            sha256: mutation.value_sha256,
        })?;
        match event.from_key_text.as_str() {
            "external_account_fill:uuid" if event.client_order_id < 0 => rows.push(event),
            "account_only:paced" if shared.is_none() => {
                let owner = shared_owner(&new, &event)?;
                shared = Some((event, owner));
            }
            _ => bail!("unexpected owner in account-only repair"),
        }
    }
    let (fill, owner) = shared.context("missing shared repair")?;
    ensure!(
        !rows.is_empty() && !m.closes.is_empty(),
        "empty incident evidence"
    );
    for proof in m.closes {
        let event = read(proof)?;
        ensure!(
            event.from_key_text == "batch_exec:system_position_close",
            "not a system close"
        );
        rows.push(event);
    }
    rows.sort_by_key(|e| (e.update_ts_us, e.event_ts_us));
    let mut entries = BTreeMap::new();
    let mut add = |e: UniformOrderEvent, name: &str| -> Result<()> {
        ensure!(
            e.update_ts_us > 0
                && e.amount_update > 0.
                && e.amount_update.is_finite()
                && matches!(e.side_code, 1 | 2),
            "invalid attribution fill"
        );
        ensure!(
            entries
                .insert(e.event_ts_us, (NavEvent::from(e), name.into()))
                .is_none(),
            "duplicate attribution key"
        );
        Ok(())
    };
    add(fill, &owner)?;
    let mut inventory = BTreeMap::<String, f64>::new();
    let name = format!("batch_exec:{}", m.label);
    for e in rows {
        let q = inventory.entry(e.symbol.clone()).or_default();
        let delta = if e.side_code == 1 {
            e.amount_update
        } else {
            -e.amount_update
        };
        if e.from_key_text == "batch_exec:system_position_close" {
            ensure!(
                *q * delta < 0. && delta.abs() <= q.abs() + 1e-8,
                "system close does not reduce incident inventory for {}",
                e.symbol
            );
        }
        *q += delta;
        add(e, &name)?;
    }
    Ok(Overlay {
        source: m.source_id,
        path: source.rocksdb_path.clone(),
        identity: m.db_identity,
        digest,
        revision: rocks_source::uniform_revision(db)?,
        entries,
    })
}

/// Config is loaded before the shared web reader pool is configured. Use an
/// independent short-lived secondary for admission, including in CLI tools.
pub(crate) fn configure(config: &AppConfig) -> Result<()> {
    let path = std::env::var_os("CTA_NAV_ATTRIBUTION_FILE");
    let pin = std::env::var_os("CTA_NAV_ATTRIBUTION_SHA256");
    if path.is_none() && pin.is_none() {
        return Ok(());
    }
    let bytes = std::fs::read(path.context("missing attribution file")?)?;
    let digest = pin
        .context("missing attribution digest")?
        .into_string()
        .map_err(|_| anyhow::anyhow!("invalid digest"))?;
    verified(&bytes, &digest)?;
    let m: Manifest = serde_json::from_slice(&bytes)?;
    ensure!(incident(&m.label), "invalid incident label");
    let source = config
        .sources
        .iter()
        .find(|s| s.id == m.source_id && s.enabled && !s.is_paper() && s.venue == "binance-futures")
        .context("unknown incident source")?;
    if let Some(active) = ACTIVE.get() {
        ensure!(
            active.digest == digest && source.rocksdb_path == active.path,
            "attribution changed; restart required"
        );
        return Ok(());
    }
    let reader = rocks_source::ReaderPool::default();
    let overlay = reader.read(
        &source.rocksdb_path,
        &[
            crate::model::UNIFORM_ORDERS_CF.to_string(),
            "native_fill_repairs".to_string(),
        ],
        |db| build(m, source, digest, db),
    )?;
    info!(
        source_id = source.id,
        sha256 = overlay.digest,
        rows = overlay.entries.len(),
        "verified NAV attribution"
    );
    ACTIVE
        .set(overlay)
        .map_err(|_| anyhow::anyhow!("duplicate NAV attribution initialization"))
}

pub(crate) fn check_view(path: &Path, revision: u64) -> Result<()> {
    if let Some(a) = ACTIVE.get().filter(|a| a.path == path) {
        ensure!(
            a.revision == revision
                && std::fs::read_to_string(path.join("IDENTITY"))?.trim() == a.identity,
            "attribution source history replaced; revalidate before reuse"
        );
    }
    Ok(())
}

pub(super) fn fingerprint(source: &SourceConfig) -> Option<String> {
    ACTIVE
        .get()
        .filter(|a| a.source == source.id)
        .map(|a| a.digest.clone())
}

impl Overlay {
    fn project(&self, source: &SourceConfig, event: &Arc<NavEvent>) -> Result<Arc<NavEvent>> {
        if self.source == source.id {
            ensure!(
                self.path == source.rocksdb_path,
                "attribution source path changed"
            );
            if let Some((expected, owner)) = self.entries.get(&event.event_ts_us) {
                ensure!(
                    expected == event.as_ref(),
                    "attribution evidence changed for {}",
                    event.record_key()
                );
                let mut projected = expected.clone();
                projected.from_key_text = owner.clone();
                return Ok(Arc::new(projected));
            }
        }
        Ok(event.clone())
    }
}

pub(crate) fn project(source: &SourceConfig, event: &Arc<NavEvent>) -> Result<Arc<NavEvent>> {
    match ACTIVE.get() {
        Some(a) => a.project(source, event),
        None => Ok(event.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nav::tests::{event_at, source_at};

    fn evidence() -> (UniformOrderEvent, UniformOrderEvent) {
        let mut new = event_at(1, 1, "PENGUUSDT", 1, 1, 0.003367, 44.);
        new.status = "NEW".to_string();
        new.amount_update = 0.;
        new.from_key_text =
            r#"paced_exec:[["batch_exec:first",1,22,0],["batch_exec:second",2,22,0]]"#.to_string();
        let mut fill = event_at(2, 2, "PENGUUSDT", 1, 1, 0.003367, 44.);
        fill.client_order_id = new.client_order_id;
        fill.from_key_text = "account_only:paced".to_string();
        (new, fill)
    }

    #[test]
    fn full_shared_fill_uses_the_frozen_legs_once() {
        let (new, fill) = evidence();
        let owner = shared_owner(&new, &fill).unwrap();
        let legs = paced::paced_allocations(&owner, fill.amount_update)
            .unwrap()
            .unwrap();
        assert_eq!(legs.len(), 2);
        assert_eq!(
            (&*legs[0].strategy, legs[0].generation_us, legs[0].quantity),
            ("first", 1, 22.)
        );
        assert_eq!(
            (&*legs[1].strategy, legs[1].generation_us, legs[1].quantity),
            ("second", 2, 22.)
        );
        assert_eq!(
            legs.iter().map(|l| l.quantity).sum::<f64>(),
            fill.amount_update
        );
        assert_eq!(fill.from_key_text, "account_only:paced");
    }

    #[test]
    fn shared_fill_requires_same_order_and_complete_unconsumed_plan() {
        let (mut new, mut fill) = evidence();
        fill.amount_update = 22.;
        assert!(shared_owner(&new, &fill).is_err());
        fill.amount_update = 44.;
        fill.client_order_id += 1;
        assert!(shared_owner(&new, &fill).is_err());
        fill.client_order_id -= 1;
        new.from_key_text = new.from_key_text.replace("22,0", "22,2");
        assert!(shared_owner(&new, &fill).is_err());
    }

    #[test]
    fn projected_owner_is_source_path_key_and_contents_bound() {
        let (_, fill) = evidence();
        let raw: Arc<NavEvent> = fill.into();
        let source = source_at("one", Path::new("/one"), 0.);
        let overlay = Overlay {
            source: source.id.clone(),
            path: source.rocksdb_path.clone(),
            identity: "id".into(),
            digest: "digest".into(),
            revision: 0,
            entries: BTreeMap::from([(
                2,
                ((*raw).clone(), "batch_exec:人工误操作_20261226".into()),
            )]),
        };
        let projected = overlay.project(&source, &raw).unwrap();
        assert_eq!(raw.from_key_text.text(), "account_only:paced");
        let mut restored = (*projected).clone();
        restored.from_key_text = raw.from_key_text.clone();
        assert_eq!(*raw, restored);
        assert!(Arc::ptr_eq(
            &raw,
            &overlay
                .project(&source_at("two", Path::new("/one"), 0.), &raw)
                .unwrap()
        ));
        assert!(
            overlay
                .project(&source_at("one", Path::new("/two"), 0.), &raw)
                .is_err()
        );
        let mut other = (*raw).clone();
        other.price *= 2.;
        assert!(overlay.project(&source, &Arc::new(other.clone())).is_err());
        other.event_ts_us += 1;
        let unmatched = Arc::new(other);
        assert!(Arc::ptr_eq(
            &unmatched,
            &overlay.project(&source, &unmatched).unwrap()
        ));
        assert!(Arc::ptr_eq(&raw, &project(&source, &raw).unwrap()));
    }

    #[test]
    fn seven_day_replay_preserves_verified_owners_across_the_recent_fill_boundary() -> Result<()> {
        use crate::nav::tests::{app_config, strategy_event_at, write_events};

        let dir = tempfile::tempdir()?;
        let exec = dir.path().join("exec");
        let day = crate::funding_daily::DAY_US;
        let end = crate::funding_daily::day_start(1_790_000_000_000_000);
        let start = end - 7 * day;
        let id = "incident-replay-fixture";
        let incident_name = "人工误操作_20261226";
        let system = "system_position_close";
        let order = |ts, side, name| strategy_event_at(ts, ts, "BTCUSDT", 1, side, 100., 1., name);
        let mut buy = order(start + day, 1, "external");
        buy.from_key_text = "external_account_fill:uuid".into();
        buy.from_key = buy.from_key_text.as_bytes().to_vec();
        buy.client_order_id = -1;
        let close = order(start + day + 1, 2, system);
        // The unlisted close in the recent tail must retain its original owner.
        let recent = order(end - 1, 2, system);
        write_events(&exec, &[buy.clone(), close.clone(), recent]);

        // The process-wide overlay is bound to this fixture's unique source and path.
        let entries = [buy, close]
            .into_iter()
            .map(|e| {
                (
                    e.event_ts_us,
                    (
                        NavEvent::from(e),
                        format!("batch_exec:{incident_name}").into(),
                    ),
                )
            })
            .collect();
        ACTIVE
            .set(Overlay {
                source: id.into(),
                path: exec.clone(),
                identity: std::fs::read_to_string(exec.join("IDENTITY"))?
                    .trim()
                    .into(),
                digest: "test".into(),
                revision: 0,
                entries,
            })
            .map_err(|_| anyhow::anyhow!("unexpected test overlay"))?;

        let config = app_config(vec![source_at(id, &exec, 0.0001)]);
        let daily = daily::DailyFifoStore::open(crate::manager_db::ManagerDb::open(
            &dir.path().join("manager"),
        )?)?;
        let mut cache = NavTimelineCache::refresh_daily(
            config,
            Arc::default(),
            Arc::default(),
            &BTreeMap::new(),
            &mut NavHistoryStore::default(),
            None,
            Arc::new(daily),
            end,
        )?;
        let request = NavTimelineRequest {
            start_ts_us: Some(start),
            end_ts_us: end,
            selected_source_ids: vec![id.into()],
            selected_symbols: vec![],
            max_points: 3000,
            tick_interval_us: Some(30 * crate::kline::MINUTE_US),
        };
        let one_day = cache.rebuild(
            NavTimelineRequest {
                start_ts_us: Some(end - day),
                ..request.clone()
            },
            true,
        )?;
        let one_day_system = one_day
            .strategy_points
            .iter()
            .find(|r| r.strategy == system)
            .unwrap();
        for aggregate in [false, true, true] {
            if aggregate {
                cache.config.dashboard.agg_trade_sources.insert(id.into());
            }
            let restored = cache.restore_timeline(&request, true, &[])?;
            let report = restored.rebuild(request.clone(), true)?;
            let row = |name: &str| {
                report
                    .strategy_points
                    .iter()
                    .find(|r| r.strategy == name)
                    .unwrap()
            };
            assert_eq!(report.summary.fill_count, 3);
            assert_eq!(row(incident_name).summary.fill_count, 2);
            assert_eq!(row(incident_name).gross_position_value_quote, 0.);
            assert_eq!(row(system).summary.fill_count, 1);
            assert_eq!(
                row(system).gross_position_value_quote,
                one_day_system.gross_position_value_quote
            );
        }
        Ok(())
    }

    #[test]
    fn only_reserved_incident_buckets_are_non_cta() {
        let name = "人工误操作_20261226";
        assert_eq!(strategy_from_from_key(&format!("batch_exec:{name}")), name);
        assert!(!is_cta_strategy(name));
        assert!(is_cta_strategy("real_20261226"));
        assert_eq!(
            strategy_from_from_key("batch_exec:人工误操作_20261300"),
            UNATTRIBUTED_STRATEGY
        );
        assert!(verified(b"tampered", &hex::encode(Sha256::digest(b"pinned"))).is_err());
    }
}
