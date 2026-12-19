//! Restart certificate for the Shanghai opening preceding the resident tail.
//! The old receive prefix is checked in the same secondary view as new rows.
//! In particular a high watermark alone cannot detect back-dated inserts.
use super::*;
use crate::model::UNIFORM_ORDERS_CF;

type Seeds = BTreeMap<(bool, String, i16), Arc<NavEvent>>;

#[derive(Default, Clone, Serialize, Deserialize)]
pub(super) struct Counts {
    pub receive_only: Option<Vec<u8>>,
    pub fills: u64,
    pub ignored: [u64; 2],
    pub legacy: bool,
    #[serde(default)]
    pub clients: Option<LegacyClients>,
}

// A conservative filter only. Coarsen adjacent client IDs when needed to
// bound the restart certificate. A collision merely hashes extra reports or
// causes an extra exact lookup. It cannot assign liquidity to a fill.
#[derive(Default, Clone, Serialize, Deserialize)]
pub(super) struct LegacyClients {
    shift: u8,
    bounds: Option<(i64, i64)>,
    prefixes: BTreeSet<i64>,
}

impl LegacyClients {
    pub fn insert(&mut self, id: i64) {
        if id == 0 {
            return;
        }
        let (lo, hi) = self.bounds.get_or_insert((id, id));
        *lo = (*lo).min(id);
        *hi = (*hi).max(id);
        self.prefixes.insert(id >> self.shift);
        while self.prefixes.len() > 65_536 {
            self.shift += 1;
            self.prefixes = self.prefixes.iter().map(|p| p >> 1).collect();
        }
    }

    pub fn contains(&self, id: i64) -> bool {
        id != 0
            && self.bounds.is_some_and(|(lo, hi)| (lo..=hi).contains(&id))
            && self.prefixes.contains(&(id >> self.shift))
    }
}

#[test]
fn bounded_role_filter_keeps_all_inserted_clients_after_coarsening() {
    let mut clients = LegacyClients::default();
    for id in -75000i64..75000 {
        clients.insert(id * 1024);
    }
    assert!(clients.shift > 0 && clients.prefixes.len() <= 65536);
    for id in -75000i64..75000 {
        assert_eq!(clients.contains(id * 1024), id != 0);
    }
    assert!(!clients.contains(75000 * 1024));
}

#[derive(Serialize, Deserialize)]
struct View {
    initial_digest: [u8; 32],
    symbols: BTreeMap<String, i64>,
    strategies: BTreeMap<String, i64>,
    first: Option<i64>,
    last: Option<i64>,
}

fn initial_digest(s: &CachedTimelineSource) -> Result<[u8; 32]> {
    // A newly discovered first fill can change the reference of an unpriced
    // snapshot even when the fill itself is after the saved day.
    let p = &s.prepared;
    Ok(Sha256::digest(rmp_serde::to_vec(&(
        &p.initial_states,
        &p.initial_strategy_states,
        &p.initial_reference_fills,
    ))?)
    .into())
}

#[derive(Serialize, Deserialize)]
struct Certificate {
    id: String,
    identity: Vec<u8>,
    revision: u64,
    epoch: u64,
    generation: u64,
    boundary: i64,
    days: [u8; 32],
    head: Vec<u8>,
    uniform: [u8; 32],
    reports: [u8; 32],
    metadata: HistoryMetadata,
    seeds: Seeds,
    views: Vec<View>,
    counts: Counts,
    funding: funding_estimate::SavedPrefixes,
}

pub(super) struct Resume {
    saved: Certificate,
    day: DailyEntry,
    decode_from: Vec<u8>,
    verified_head: bool,
}

// Reserved leading NUL cannot collide with a valid source's daily key.
pub(super) fn key(id: &str) -> Vec<u8> {
    [b"\0restart-v1\0".as_slice(), id.as_bytes()].concat()
}

fn digest_days(daily: &DailyFifoStore, id: &str, boundary: i64) -> Result<[u8; 32]> {
    let cf = daily.0.db().cf_handle(CF).context("missing daily CF")?;
    let prefix = DailyFifoStore::prefix(id)?;
    let last = DailyFifoStore::key(id, boundary)?;
    let mut hash = Sha256::new();
    for row in daily
        .0
        .db()
        .iterator_cf(&cf, IteratorMode::From(&prefix, Direction::Forward))
    {
        let (k, v) = row?;
        if !k.starts_with(&prefix) || k.as_ref() > last.as_slice() {
            break;
        }
        feed(&mut hash, CF, &k, &v);
    }
    Ok(hash.finalize().into())
}

pub(super) fn feed(hash: &mut Sha256, cf: &str, key: &[u8], value: &[u8]) {
    for bytes in [cf.as_bytes(), key, value] {
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    }
}

impl Resume {
    pub fn load(
        daily: &DailyFifoStore,
        source: &SourceConfig,
        boundary: i64,
    ) -> Result<Option<Self>> {
        let id = &source.id;
        let cf = daily.0.db().cf_handle(CF).context("missing daily CF")?;
        let Some(raw) = daily.0.db().get_cf(&cf, key(id))? else {
            return Ok(None);
        };
        let (checksum, bytes) = raw.split_at_checked(32).context("short FIFO certificate")?;
        anyhow::ensure!(
            &Sha256::digest(bytes)[..] == checksum,
            "damaged FIFO certificate"
        );
        let saved: Certificate = rmp_serde::from_slice(bytes)?;
        // Older certificates hashed all reports. Rebuild once to establish
        // the complete legacy client set before allowing scoped verification.
        if saved.counts.legacy && saved.counts.clients.is_none() {
            return Ok(None);
        }
        anyhow::ensure!(
            saved.id == *id
                && saved.views.len() == 2
                && saved.boundary <= boundary
                && !saved.identity.is_empty()
                && saved.identity == std::fs::read(source.rocksdb_path.join("IDENTITY"))?,
            "FIFO source identity or retention changed"
        );
        let bytes = daily
            .0
            .db()
            .get_cf(&cf, DailyFifoStore::key(id, saved.boundary)?)?
            .context("missing FIFO opening")?;
        let day: DailyEntry = rmp_serde::from_slice(&bytes)?;
        anyhow::ensure!(
            day.source_id == *id
                && day.boundary_us == saved.boundary
                && day.history_revision <= saved.generation
                && day.account.source_id == *id
                && day.strategy.source_id == *id
                && digest_days(daily, id, saved.boundary)? == saved.days,
            "daily FIFO history changed"
        );
        let overlap = parse_record_key_ts(&saved.head)?.saturating_sub(NAV_HISTORY_SCAN_OVERLAP_US);
        let mut decode_from = day
            .uniform_scan_from
            .clone()
            .context("missing safe FIFO cursor")?
            .min(rocks_source::format_time_key(overlap.min(saved.boundary)).into_bytes());
        if let Some(key) = &saved.counts.receive_only {
            decode_from = decode_from.min(key.clone());
        }
        Ok(Some(Self {
            saved,
            day,
            decode_from,
            verified_head: false,
        }))
    }

    pub fn boundary(&self) -> i64 {
        self.saved.boundary
    }
    pub fn revision(&self) -> u64 {
        self.saved.revision
    }
    pub fn seed(&mut self) -> (HistoryMetadata, Seeds, Counts) {
        (
            std::mem::take(&mut self.saved.metadata),
            std::mem::take(&mut self.saved.seeds),
            std::mem::take(&mut self.saved.counts),
        )
    }

    pub fn skip(&mut self, key: &[u8], hash: &Sha256) -> Result<bool> {
        if key == self.saved.head {
            anyhow::ensure!(
                hash.clone().finalize()[..] == self.saved.uniform,
                "uniform history prefix changed"
            );
            self.verified_head = true;
        }
        Ok(key < self.decode_from.as_slice())
    }

    pub fn old(&self, key: &[u8]) -> bool {
        key <= self.saved.head.as_slice()
    }

    pub fn verify(
        &self,
        identity: &Option<Vec<u8>>,
        legacy: bool,
        reports: &Sha256,
    ) -> Result<u64> {
        anyhow::ensure!(
            self.verified_head && Some(&self.saved.identity) == identity.as_ref(),
            "uniform history head or source changed"
        );
        if legacy {
            anyhow::ensure!(
                reports.clone().finalize()[..] == self.saved.reports,
                "historical liquidity evidence changed"
            );
        }
        HISTORY_REVISION.fetch_max(
            self.saved
                .generation
                .checked_add(1)
                .context("invalid FIFO generation")?,
            AtomicOrdering::Relaxed,
        );
        Ok(self.saved.epoch)
    }

    pub fn restore(&self, cache: &mut NavTimelineCache, counts: &Counts) -> Result<()> {
        let id = &self.saved.id;
        anyhow::ensure!(
            DailyFifoStore::fingerprint(cache, id)? == self.day.input_fingerprint,
            "FIFO inputs changed"
        );
        let shared = Arc::ptr_eq(
            &cache.sources[&(id.clone(), false)],
            &cache.sources[&(id.clone(), true)],
        );
        for mode in [false, true] {
            if mode && shared {
                cache.sources.insert(
                    (id.clone(), true),
                    cache.sources[&(id.clone(), false)].clone(),
                );
                continue;
            }
            let source = Arc::make_mut(cache.sources.get_mut(&(id.clone(), mode)).unwrap());
            let view = &self.saved.views[usize::from(mode)];
            anyhow::ensure!(
                view.initial_digest == initial_digest(source)?,
                "FIFO initial reference changed"
            );
            source.symbols.clone_from(&view.symbols);
            source.strategies.clone_from(&view.strategies);
            source.report.first_fill_ts_us = view.first;
            source.report.last_fill_ts_us = view.last;
            source.prepared.order_event_count = counts.fills;
            source.prepared.ignored_at_or_before_snapshot_event_count =
                counts.ignored[usize::from(mode)];
            let cp = self.day.checkpoint(source, mode);
            source.end_state = cp.state.clone();
            source.checkpoints = vec![cp];
            source.retained_from_us = Some(self.boundary());
            source.next_checkpoint = Some(next_checkpoint_after(self.boundary()));
        }
        let first = cache
            .start_ts_us(id, self.boundary(), true)
            .context("missing funding prefix start")?;
        let prefixes = funding_estimate::DailyPrefixes::restore(
            &cache.sources[&(id.clone(), true)].prepared,
            &self.saved.funding,
            first,
            self.boundary(),
        )?;
        cache
            .funding_prefixes
            .insert(id.clone(), Arc::new(prefixes));
        Ok(())
    }
}

pub(super) fn save(
    cache: &NavTimelineCache,
    daily: &DailyFifoStore,
    id: &str,
    boundary: i64,
    seeds: Seeds,
    counts: Counts,
    uniform: Sha256,
    reports: Sha256,
) -> Result<()> {
    let history = &cache.histories[id];
    let Some(identity) = &history.source_identity else {
        return Ok(());
    };
    let Some(Some(head)) = history.read_limits.get(UNIFORM_ORDERS_CF) else {
        return Ok(());
    };
    if counts.fills == 0
        || cache.start_ts_us(id, boundary, true).is_none()
        || daily
            .load(cache, id, boundary)?
            .is_none_or(|d| d.boundary_us != boundary)
    {
        return Ok(());
    }
    let views = [false, true]
        .into_iter()
        .map(|mode| -> Result<View> {
            let s = &cache.sources[&(id.to_owned(), mode)];
            Ok(View {
                initial_digest: initial_digest(s)?,
                symbols: s.symbols.clone(),
                strategies: s.strategies.clone(),
                first: s.report.first_fill_ts_us,
                last: s.report.last_fill_ts_us,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let saved = Certificate {
        id: id.to_owned(),
        identity: identity.clone(),
        epoch: history.checkpoint_epoch,
        generation: history.revision,
        revision: history.source_revision,
        boundary,
        days: digest_days(daily, id, boundary)?,
        head: head.clone(),
        uniform: uniform.finalize().into(),
        reports: reports.finalize().into(),
        metadata: HistoryMetadata::from_history(history),
        seeds,
        views,
        counts,
        funding: cache.funding_prefixes[id].save_before(boundary),
    };
    let bytes = rmp_serde::to_vec(&saved)?;
    anyhow::ensure!(
        bytes.len() <= 16 * 1024 * 1024,
        "FIFO certificate too large"
    );
    let cf = daily.0.db().cf_handle(CF).context("missing daily CF")?;
    let mut raw = Sha256::digest(&bytes).to_vec();
    raw.extend(bytes);
    daily.0.db().put_cf(&cf, key(id), raw)?;
    Ok(())
}
