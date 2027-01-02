//! Strategy target roster and attribution anchor. Like crypto, Exec owns the live
//! strategy ledger: it crosses strategy gaps, trades the net and attributes its
//! fills in `cn_uniform_orders`. Manager only routes complete strategy targets
//! and folds those records.
pub mod store;
#[cfg(test)]
mod tests;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Account position no named strategy explains; Exec's implicit remainder.
pub const UNALLOCATED: &str = "__unallocated__";
/// Strategy lots closed by hand ahead of the signal: Manager's view of the part
/// of Exec's [`UNALLOCATED`] records that such closes explain. Never stored.
pub const MANUAL_CLOSE: &str = "__manual_close__";

pub type Quantities = BTreeMap<String, i64>;
pub type Strategies = BTreeMap<String, Quantities>;
const MAX_LOTS: i64 = i32::MAX as i64;
const MAX_STRATEGY_GROUPS: usize = 64;

#[derive(Debug)]
pub struct Conflict(pub String);
impl std::fmt::Display for Conflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Conflict {}
pub fn require(condition: bool, message: &str) -> Result<()> {
    if !condition {
        return Err(Conflict(message.into()).into());
    }
    Ok(())
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Contract {
    pub multiplier: f64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InitialPosition {
    pub lots: i64,
    pub price: f64,
}

/// A cut of the Exec `cn_uniform_orders` log in one execution store
/// generation. Records with a later key are attribution changes after it.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Anchor {
    pub source_id: String,
    /// Manager time of the cut.
    pub snapshot_us: i64,
    /// Last `cn_uniform_orders` key folded into the anchor; 0 for an empty log.
    pub orders_key: i64,
    pub store_id: String,
    pub note: String,
}
impl Anchor {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.source_id.is_empty()
                && self.snapshot_us > 0
                && self.orders_key >= 0
                && !self.store_id.is_empty()
                && !self.note.trim().is_empty()
                && self.note.len() <= 4096,
            "invalid native attribution anchor"
        );
        Ok(())
    }

    /// Cuts the source's uniform-order log at its current tip and folds the
    /// named-strategy positions through it.
    pub fn capture(
        source: &super::config::Source,
        db: &rocksdb::DB,
        note: String,
    ) -> Result<(Self, ExecLedger)> {
        let orders_key = super::records::tip(db, super::records::ORDERS)?;
        let anchor = Self {
            source_id: source.id.clone(),
            snapshot_us: super::now_us(),
            orders_key,
            store_id: super::records::generation(source, db)?,
            note,
        };
        anchor.validate()?;
        Ok((anchor, super::records::strategy_positions(db, orders_key)?))
    }

    /// The anchor's store generation is the one being read and its cut exists.
    pub fn verify(&self, source: &super::config::Source, db: &rocksdb::DB) -> Result<()> {
        self.validate()?;
        ensure!(
            self.source_id == source.id
                && super::records::generation(source, db)? == self.store_id
                && self.orders_key <= super::records::tip(db, super::records::ORDERS)?,
            "attribution anchor belongs to a different source or execution store generation"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Initialize {
    pub strategy_groups: BTreeMap<String, BTreeSet<String>>,
    /// Multipliers of the contracts that carry opening positions. Contracts are
    /// never registered: any contract a batch targets is admitted as it comes.
    #[serde(default)]
    pub contracts: BTreeMap<String, Contract>,
    pub positions: BTreeMap<String, BTreeMap<String, InitialPosition>>,
    pub note: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Rebase {
    pub event_id: String,
    pub expected_revision: i64,
    pub strategy_groups: BTreeMap<String, BTreeSet<String>>,
    /// Signed opening lots per strategy (including [`UNALLOCATED`]) and contract.
    pub positions: BTreeMap<String, Quantities>,
    /// Native trading day of the opening inventory.
    pub trading_day: String,
    /// The account's opening gross inventory, valued at the cut's minute close.
    pub inventory: Vec<super::nav::Inventory>,
    pub note: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExtendScope {
    pub event_id: String,
    pub expected_revision: i64,
    pub strategy_group: String,
    pub members: BTreeSet<String>,
    /// Legacy field; contracts are recognized from the targets and must be empty.
    #[serde(default)]
    pub contracts: BTreeMap<String, Contract>,
    pub note: String,
}

/// Stop (停止并清仓) or retire (删除配置) named members of one strategy group.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MemberChange {
    pub event_id: String,
    pub expected_revision: i64,
    pub strategy_group: String,
    pub members: BTreeSet<String>,
    pub note: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TargetBatch {
    pub strategy_group: String,
    pub batch_id: String,
    pub expected_revision: i64,
    pub decision_us: i64,
    /// Explicit native day for Exec readers. Legacy planning batches stay analytical.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trading_day: Option<String>,
    #[serde(default)]
    pub signal_times: BTreeMap<String, i64>,
    /// Complete roster. Each strategy's contracts replace its previous ones; a
    /// contract it omits targets zero lots.
    pub strategies: Strategies,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct Lot {
    pub lots: i64,
    pub price: f64,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq)]
pub struct Position {
    pub fifo: VecDeque<Lot>,
    pub realized_cny: f64,
    /// Unknown exchange fees remain unknown, independently of known subtotals.
    pub known_fees_cny: f64,
    pub unknown_fee_fills: u64,
}
impl Position {
    pub fn quantity(&self) -> i64 {
        self.fifo.iter().map(|lot| lot.lots).sum()
    }
    /// Match the same FIFO lots when rebuilding an opening inventory. Only
    /// fills inside the valuation window need a multiplier for realization.
    pub(super) fn apply_lots(
        &mut self,
        mut lots: i64,
        price: f64,
        multiplier: Option<f64>,
    ) -> Result<()> {
        validate_lots(lots)?;
        ensure!(
            lots != 0 && price.is_finite() && price > 0.0,
            "invalid attribution quantity/price"
        );
        validate_lots(
            self.quantity()
                .checked_add(lots)
                .context("position overflow")?,
        )?;
        while let Some(front) = self.fifo.front_mut() {
            if lots == 0 || front.lots.signum() == lots.signum() {
                break;
            }
            let matched = front.lots.abs().min(lots.abs());
            if let Some(multiplier) = multiplier {
                self.realized_cny += matched as f64
                    * (price - front.price)
                    * front.lots.signum() as f64
                    * multiplier;
            }
            front.lots -= matched * front.lots.signum();
            lots -= matched * lots.signum();
            if front.lots == 0 {
                self.fifo.pop_front();
            }
        }
        if lots != 0 {
            self.fifo.push_back(Lot { lots, price });
        }
        Ok(())
    }
    pub(crate) fn apply(
        &mut self,
        lots: i64,
        price: f64,
        multiplier: f64,
        fee: Option<f64>,
    ) -> Result<()> {
        self.apply_lots(lots, price, Some(multiplier))?;
        match fee {
            Some(fee) => {
                ensure!(fee.is_finite(), "invalid actual fee");
                self.known_fees_cny += fee;
            }
            None => {
                self.unknown_fee_fills = self
                    .unknown_fee_fills
                    .checked_add(1)
                    .context("fee counter overflow")?
            }
        }
        ensure!(
            self.realized_cny.is_finite() && self.known_fees_cny.is_finite(),
            "attribution PnL overflow"
        );
        Ok(())
    }
    pub fn valued(&self, mark: f64, multiplier: f64) -> Result<Valuation> {
        ensure!(mark.is_finite() && mark > 0.0, "invalid attribution mark");
        let floating = self
            .fifo
            .iter()
            .map(|lot| lot.lots as f64 * (mark - lot.price) * multiplier)
            .sum::<f64>();
        let before = floating + self.realized_cny;
        ensure!(before.is_finite(), "valuation overflow");
        Ok(Valuation {
            lots: self.quantity(),
            realized_cny: self.realized_cny,
            floating_cny: floating,
            known_fees_cny: self.known_fees_cny,
            unknown_fee_fills: self.unknown_fee_fills,
            pnl_after_fees_cny: (self.unknown_fee_fills == 0)
                .then_some(before - self.known_fees_cny),
        })
    }
}

#[derive(Debug, Serialize)]
pub struct Valuation {
    pub lots: i64,
    pub realized_cny: f64,
    pub floating_cny: f64,
    pub known_fees_cny: f64,
    pub unknown_fee_fills: u64,
    pub pnl_after_fees_cny: Option<f64>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct StrategyGroup {
    pub members: BTreeSet<String>,
    pub decision_us: i64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Portfolio {
    pub source_id: String,
    pub revision: i64,
    #[serde(default, skip_serializing_if = "is_zero_revision")]
    pub baseline_revision: i64,
    pub decision_us: i64,
    pub batch_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_trading_day: Option<String>,
    pub target_revision: i64,
    pub last_strategy_group: Option<String>,
    /// Decision time carried by the current execution plan: the batch decision,
    /// or the event time of a stop/retirement. Legacy states derive it from
    /// `last_strategy_group`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_decision_us: Option<i64>,
    pub strategy_groups: BTreeMap<String, StrategyGroup>,
    /// Multipliers known at the anchor (opening positions, legacy scopes). NAV
    /// values every other contract with its market-data multiplier.
    pub contracts: BTreeMap<String, Contract>,
    /// Dense over the active contracts: those any strategy, running or stopped,
    /// targets with nonzero lots. A contract leaves once every target is zero;
    /// Exec flattens what it still holds there at an implicit zero target.
    pub targets: Strategies,
    /// Members whose targets Manager forces to zero, whatever a batch submits
    /// (crypto: shares 0). 恢复 lifts the stop.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub stopped: BTreeSet<String>,
    /// Latest targets a stopped member's publisher submitted, held back while
    /// stopped and restored at once by 恢复.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub held_targets: Strategies,
    /// Deleted former members (删除配置). Their anchor rows and historical Exec
    /// records stay part of the attribution history; extend-scope adds them back.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub retired: BTreeSet<String>,
    /// Strategy allocation at the anchor, including [`UNALLOCATED`]. Later changes
    /// are Exec's uniform-order records; Manager never advances these rows itself.
    pub positions: BTreeMap<String, BTreeMap<String, Position>>,
    /// Account allocation at the anchor: the sum of all strategy rows.
    pub account: BTreeMap<String, Position>,
    pub anchor: Anchor,
}

fn is_zero_revision(revision: &i64) -> bool {
    *revision == 0
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct BatchReceipt {
    pub strategy_group: String,
    pub source_id: String,
    pub batch_id: String,
    pub revision: i64,
    pub decision_us: i64,
    pub net_targets: Quantities,
    pub execution_plan: ExecutionPlan,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ExecutionPlan {
    pub source_id: String,
    pub batch_id: Option<String>,
    pub target_revision: i64,
    pub account_revision: i64,
    /// The plan's own decision time and native trading day.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_us: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trading_day: Option<String>,
    /// Registered roster dense over the active contracts, possibly empty
    /// (flatten the account); Exec nets, crosses and attributes them and
    /// flattens contracts the plan omits. Stopped members carry zero targets.
    pub strategies: Strategies,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub stopped: BTreeSet<String>,
    pub net_targets: Quantities,
}

/// Receipt of a stop or retirement event; it publishes a new execution plan.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MemberReceipt {
    /// `strategy_stop`, `strategy_resume` or `strategy_retire`.
    pub kind: String,
    pub source_id: String,
    pub event_id: String,
    pub revision: i64,
    pub batch_id: String,
    pub strategy_group: String,
    pub members: BTreeSet<String>,
    pub note: String,
    pub decision_us: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trading_day: Option<String>,
    pub stopped: BTreeSet<String>,
    pub retired: BTreeSet<String>,
    /// The group left empty by a retirement, removed with its publish tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed_group: Option<String>,
    /// Cut of the execution store whose Exec ledger fold proved the members flat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cut: Option<Anchor>,
    pub net_targets: Quantities,
    pub execution_plan: ExecutionPlan,
}

/// Named-strategy lots per contract folded from `cn_uniform_orders` at a cut.
pub type ExecLedger = BTreeMap<String, Quantities>;

impl Portfolio {
    pub(super) fn rebase(
        &self,
        request: &Rebase,
        nav: &super::nav::Anchor,
        anchor: Anchor,
        exec_ledger: &ExecLedger,
    ) -> Result<Self> {
        require(
            self.revision == request.expected_revision,
            "portfolio changed before rebase",
        )?;
        require(
            anchor.source_id == self.source_id
                && nav.source_id == self.source_id
                && anchor.store_id == self.anchor.store_id
                && nav.store_id == anchor.store_id
                && nav.snapshot_us == anchor.snapshot_us
                && anchor.snapshot_us > self.anchor.snapshot_us.max(self.decision_us)
                && anchor.orders_key >= self.anchor.orders_key,
            "rebase requires a later cut of the same account and execution store",
        )?;
        require(
            request
                .strategy_groups
                .keys()
                .eq(self.strategy_groups.keys())
                && request.strategy_groups.iter().all(|(group, members)| {
                    !members.is_empty() && members.is_subset(&self.strategy_groups[group].members)
                }),
            "rebase requires existing strategies for every registered group",
        )?;
        let mut account = Quantities::new();
        let mut marks = BTreeMap::new();
        let mut contracts = self.contracts.clone();
        for position in &nav.positions {
            let market = format!("{}:{}", position.venue, position.symbol);
            require(
                !account.contains_key(&market),
                "rebase requires unhedged opening inventory",
            )?;
            contracts.insert(
                market.clone(),
                Contract {
                    multiplier: position.contract_multiplier,
                },
            );
            let lots = position
                .today
                .checked_add(position.yesterday)
                .context("gross position overflow")?;
            let sign = match position.side {
                super::nav::Side::Buy => 1,
                super::nav::Side::Sell => -1,
            };
            account.insert(market.clone(), lots * sign);
            marks.insert(market, position.reference_price);
        }
        let positions = request
            .positions
            .iter()
            .map(|(name, rows)| {
                let rows = rows
                    .iter()
                    .map(|(market, &lots)| {
                        let price = *marks.get(market).context(
                            "rebase allocation has no opening inventory in that contract",
                        )?;
                        Ok((market.clone(), InitialPosition { lots, price }))
                    })
                    .collect::<Result<_>>()?;
                Ok((name.clone(), rows))
            })
            .collect::<Result<_>>()?;
        let init = Initialize {
            strategy_groups: request.strategy_groups.clone(),
            contracts,
            positions,
            note: request.note.clone(),
        };
        // After retirements the roster may be empty; the account stays anchored.
        let mut next = Self::build(&self.source_id, &init, exec_ledger, anchor, true)?;
        let markets: BTreeSet<_> = next.account.keys().chain(account.keys()).collect();
        for market in markets {
            ensure!(
                next.account.get(market).map_or(0, Position::quantity)
                    == *account.get(market).unwrap_or(&0),
                "rebase allocations do not match the opening inventory for {market}"
            );
        }
        next.revision = self.revision.checked_add(1).context("revision overflow")?;
        // Keep the next issued target newer than any target the Exec has seen.
        next.target_revision = self.target_revision;
        next.baseline_revision = next.revision;
        // Keep the live trading day so a later stop/retirement still delivers.
        next.target_trading_day = self.target_trading_day.clone();
        next.retired = self.retired.clone();
        next.stopped = self
            .stopped
            .iter()
            .filter(|name| next.targets.contains_key(*name))
            .cloned()
            .collect();
        for name in &next.stopped {
            if let Some(rows) = next.targets.get_mut(name) {
                let held = self
                    .held_targets
                    .get(name)
                    .cloned()
                    .unwrap_or_else(|| rows.clone());
                rows.clear();
                next.held_targets.insert(name.clone(), held);
            }
        }
        next.densify();
        Ok(next)
    }

    /// Anchors attribution at a cut of the Exec log. Named strategies must hold
    /// exactly the positions folded from Exec's records through the cut; the
    /// rest of the account is the operator-stated [`UNALLOCATED`] remainder.
    pub fn initialize(
        source_id: &str,
        request: &Initialize,
        exec_ledger: &ExecLedger,
        anchor: Anchor,
    ) -> Result<Self> {
        Self::build(source_id, request, exec_ledger, anchor, false)
    }

    /// `allow_empty` admits a roster without groups (a rebase after retirements).
    fn build(
        source_id: &str,
        request: &Initialize,
        exec_ledger: &ExecLedger,
        anchor: Anchor,
        allow_empty: bool,
    ) -> Result<Self> {
        anchor.validate()?;
        ensure!(
            anchor.source_id == source_id && anchor.note == request.note,
            "attribution anchor does not match source/request"
        );
        let at_us = anchor.snapshot_us;
        let least = usize::from(!allow_empty);
        ensure!(
            (least..=MAX_STRATEGY_GROUPS).contains(&request.strategy_groups.len()),
            "require {least}..{MAX_STRATEGY_GROUPS} strategy groups"
        );
        let mut strategies = BTreeSet::new();
        for (name, members) in &request.strategy_groups {
            valid_id(name)?;
            ensure!(!members.is_empty(), "strategy group is empty");
            for member in members {
                ensure!(
                    strategies.insert(member.clone()),
                    "strategy belongs to multiple groups"
                );
            }
        }

        ensure!(
            (least..=128).contains(&strategies.len())
                && at_us > 0
                && !request.note.trim().is_empty()
                && request.note.len() <= 4096,
            "invalid native attribution initialization"
        );
        for name in &strategies {
            crate::order_config::validate_strategy_name(name).map_err(anyhow::Error::msg)?;
            ensure!(name != UNALLOCATED, "reserved strategy name");
        }
        for (market, contract) in &request.contracts {
            super::validate_market(market)?;
            ensure!(
                contract.multiplier.is_finite() && contract.multiplier > 0.0,
                "invalid contract multiplier"
            );
        }
        ensure!(
            request
                .positions
                .keys()
                .all(|name| strategies.contains(name) || name == UNALLOCATED),
            "initial position has unknown strategy"
        );
        for (market, row) in exec_ledger {
            for (name, &exec) in row {
                ensure!(
                    exec == 0 || strategies.contains(name),
                    "Exec records attribute {market} outside the registered roster"
                );
                let lots = request
                    .positions
                    .get(name)
                    .and_then(|p| p.get(market))
                    .map_or(0, |p| p.lots);
                ensure!(
                    lots == exec,
                    "initial {name} {market} lots {lots} differ from Exec's attributed {exec}"
                );
            }
        }
        let mut positions = BTreeMap::new();
        let mut account: BTreeMap<String, Position> = BTreeMap::new();
        let mut targets = BTreeMap::new();
        for name in strategies.iter().map(String::as_str).chain([UNALLOCATED]) {
            let mut rows = BTreeMap::new();
            let mut desired = Quantities::new();
            for (market, p) in request.positions.get(name).into_iter().flatten() {
                let contract = request
                    .contracts
                    .get(market)
                    .context("initial position requires its contract multiplier")?;
                if name != UNALLOCATED {
                    let exec = exec_ledger
                        .get(market)
                        .and_then(|row| row.get(name))
                        .copied()
                        .unwrap_or(0);
                    ensure!(
                        p.lots == exec,
                        "initial {name} {market} lots {} differ from Exec's attributed {exec}",
                        p.lots
                    );
                }
                validate_lots(p.lots)?;
                let mut position = Position::default();
                if p.lots != 0 {
                    position.apply(p.lots, p.price, contract.multiplier, Some(0.0))?;
                    account.entry(market.clone()).or_default().apply(
                        p.lots,
                        p.price,
                        contract.multiplier,
                        Some(0.0),
                    )?;
                    desired.insert(market.clone(), p.lots);
                    rows.insert(market.clone(), position);
                }
            }
            positions.insert(name.to_owned(), rows);
            if name != UNALLOCATED {
                targets.insert(name.to_owned(), desired);
            }
        }
        let mut portfolio = Self {
            source_id: source_id.into(),
            revision: 0,
            baseline_revision: 0,
            decision_us: 0,
            batch_id: None,
            target_trading_day: None,
            target_revision: 0,
            last_strategy_group: None,
            plan_decision_us: None,
            strategy_groups: request
                .strategy_groups
                .iter()
                .map(|(name, members)| {
                    (
                        name.clone(),
                        StrategyGroup {
                            members: members.clone(),
                            decision_us: 0,
                        },
                    )
                })
                .collect(),
            contracts: request.contracts.clone(),
            targets,
            stopped: BTreeSet::new(),
            held_targets: Strategies::new(),
            retired: BTreeSet::new(),
            positions,
            account,
            anchor,
        };
        portfolio.densify();
        portfolio.check()?;
        Ok(portfolio)
    }
    /// New members start flat; Exec must not already attribute lots to them
    /// (checked against the fold at `anchor`). Contracts need no registration.
    pub fn extend_scope(
        &self,
        request: &ExtendScope,
        anchor: &Anchor,
        exec_ledger: &ExecLedger,
    ) -> Result<Self> {
        require(
            self.revision == request.expected_revision,
            "portfolio revision changed",
        )?;
        anchor.validate()?;
        ensure!(
            anchor.source_id == self.source_id
                && anchor.store_id == self.anchor.store_id
                && anchor.orders_key >= self.anchor.orders_key
                && anchor.snapshot_us > self.anchor.snapshot_us.max(self.decision_us)
                && anchor.note == request.note,
            "scope extension requires a later cut of the same execution store"
        );
        ensure!(
            request.contracts.is_empty(),
            "contracts need no registration: Manager admits every contract a batch targets"
        );
        for (market, row) in exec_ledger {
            ensure!(
                row.iter().all(|(name, lots)| {
                    *lots == 0 || !request.members.contains(name) || self.retired.contains(name)
                }),
                "Exec already attributes {market} to a strategy being added"
            );
        }
        ensure!(
            !request.members.is_empty() && self.targets.len() + request.members.len() <= 128,
            "invalid attribution scope extension size"
        );
        valid_id(&request.strategy_group)?;
        ensure!(
            self.strategy_groups.contains_key(&request.strategy_group)
                || (!request.members.is_empty()
                    && self.strategy_groups.len() < MAX_STRATEGY_GROUPS),
            "new strategy group requires members and at most {MAX_STRATEGY_GROUPS} groups"
        );
        for name in &request.members {
            crate::order_config::validate_strategy_name(name).map_err(anyhow::Error::msg)?;
            ensure!(
                name != UNALLOCATED && !self.targets.contains_key(name),
                "strategy {name} already registered"
            );
        }

        let mut next = self.clone();
        next.strategy_groups
            .entry(request.strategy_group.clone())
            .or_insert_with(|| StrategyGroup {
                members: BTreeSet::new(),
                decision_us: 0,
            })
            .members
            .extend(request.members.iter().cloned());
        for name in &request.members {
            next.targets.insert(name.clone(), Quantities::new());
            // A deleted name comes back with its anchor row, which NAV replays
            // together with its fills; lots it still holds stay attributed to it.
            next.retired.remove(name);
            next.positions.entry(name.clone()).or_default();
        }
        next.densify();
        next.revision = self.revision.checked_add(1).context("revision overflow")?;
        next.check()?;
        Ok(next)
    }

    /// Decision time of the current plan. States written before plans carried
    /// their own time derive it from the group of the last batch.
    pub(crate) fn plan_decision(&self) -> Option<i64> {
        self.plan_decision_us.or_else(|| {
            let group = self
                .strategy_groups
                .get(self.last_strategy_group.as_ref()?)?;
            Some(group.decision_us)
        })
    }

    /// Decision time of the active live plan (one carrying a native trading
    /// day). Exec targets have no lease: the plan stands until replaced.
    pub(crate) fn exec_decision_us(&self) -> Option<i64> {
        self.target_trading_day.as_ref()?;
        self.plan_decision()
    }

    /// Strategy vectors delivered to Exec. With no active contract every
    /// target is zero; Exec takes an empty roster as that same flat plan.
    pub fn plan_strategies(&self) -> Strategies {
        if self.targets.values().all(BTreeMap::is_empty) {
            return Strategies::new();
        }
        self.targets.clone()
    }

    pub fn execution_plan(&self) -> Result<ExecutionPlan> {
        Ok(ExecutionPlan {
            source_id: self.source_id.clone(),
            batch_id: self.batch_id.clone(),
            target_revision: self.target_revision,
            account_revision: self.revision,
            decision_us: self.plan_decision(),
            trading_day: self.target_trading_day.clone(),
            strategies: self.plan_strategies(),
            stopped: self.stopped.clone(),
            net_targets: self.net_targets()?,
        })
    }

    fn member_change(&self, request: &MemberChange, prefix: &str) -> Result<String> {
        let batch_id = format!("{prefix}:{}", request.event_id);
        valid_id(&request.event_id)?;
        valid_id(&batch_id)?;
        require(
            self.revision == request.expected_revision,
            "portfolio changed; reload before changing members",
        )?;
        ensure!(
            !request.note.trim().is_empty() && request.note.len() <= 4096,
            "a note of at most 4096 bytes is required"
        );
        let group = self
            .strategy_groups
            .get(&request.strategy_group)
            .context("unknown strategy group")?;
        ensure!(
            !request.members.is_empty() && request.members.is_subset(&group.members),
            "members must be registered strategies of the group"
        );
        Ok(batch_id)
    }

    /// Issues the current targets as a new live plan at Manager time `at_us`.
    fn publish(&mut self, batch_id: String, at_us: i64) -> Result<()> {
        ensure!(at_us > 0, "invalid event time");
        self.revision = self.revision.checked_add(1).context("revision overflow")?;
        self.target_revision = self.revision;
        self.batch_id = Some(batch_id);
        self.plan_decision_us = Some(at_us);
        Ok(())
    }

    fn member_receipt(
        &self,
        kind: &str,
        request: &MemberChange,
        removed_group: Option<String>,
        cut: Option<Anchor>,
    ) -> Result<MemberReceipt> {
        Ok(MemberReceipt {
            kind: kind.into(),
            source_id: self.source_id.clone(),
            event_id: request.event_id.clone(),
            revision: self.revision,
            batch_id: self.batch_id.clone().context("event plan has a batch id")?,
            strategy_group: request.strategy_group.clone(),
            members: request.members.clone(),
            note: request.note.clone(),
            decision_us: self.plan_decision_us.context("event plan decision")?,
            trading_day: self.target_trading_day.clone(),
            stopped: self.stopped.clone(),
            retired: self.retired.clone(),
            removed_group,
            cut,
            net_targets: self.net_targets()?,
            execution_plan: self.execution_plan()?,
        })
    }

    /// 停止并清仓: the members' targets become zero at once in a new plan.
    /// They stay in the roster, so publishers keep sending complete batches,
    /// but Manager keeps their targets at zero. Exec closes their lots and
    /// attributes the closing fills to them.
    pub fn stop(&self, request: &MemberChange, now_us: i64) -> Result<(Self, MemberReceipt)> {
        let batch_id = self.member_change(request, "stop")?;
        ensure!(
            request.members.is_disjoint(&self.stopped),
            "strategy already stopped"
        );
        let mut next = self.clone();
        for name in &request.members {
            next.stopped.insert(name.clone());
            let rows = next
                .targets
                .get_mut(name)
                .context("registered strategy lacks targets")?;
            next.held_targets.insert(name.clone(), rows.clone());
            rows.clear();
        }
        next.densify();
        next.publish(batch_id, now_us)?;
        let receipt = next.member_receipt("strategy_stop", request, None, None)?;
        Ok((next, receipt))
    }

    /// 恢复: lifts a stop. The members' latest submitted targets apply again in
    /// a new plan at once, as crypto shares returning above zero.
    pub fn resume(&self, request: &MemberChange, now_us: i64) -> Result<(Self, MemberReceipt)> {
        let batch_id = self.member_change(request, "resume")?;
        ensure!(
            request.members.is_subset(&self.stopped),
            "only stopped strategies can be resumed"
        );
        let mut next = self.clone();
        for name in &request.members {
            next.stopped.remove(name);
            let held = next.held_targets.remove(name);
            let rows = next
                .targets
                .get_mut(name)
                .context("registered strategy lacks targets")?;
            if let Some(held) = held {
                *rows = held;
            }
        }
        next.densify();
        next.publish(batch_id, now_us)?;
        let receipt = next.member_receipt("strategy_resume", request, None, None)?;
        Ok((next, receipt))
    }

    /// 删除配置: removes stopped members from the roster, as crypto deletes a
    /// zero-share binding. Exec closes lots they still hold at an implicit zero
    /// target and attributes the fills to them, so no flat ledger is required.
    /// An emptied group is removed; the names stay attribution identities and
    /// extend-scope may add them back. `cut` records the execution store.
    pub fn retire(
        &self,
        request: &MemberChange,
        cut: &Anchor,
        now_us: i64,
    ) -> Result<(Self, MemberReceipt)> {
        let batch_id = self.member_change(request, "retire")?;
        ensure!(
            request.members.is_subset(&self.stopped),
            "only stopped strategies can be retired; stop them first"
        );
        cut.validate()?;
        ensure!(
            cut.source_id == self.source_id
                && cut.store_id == self.anchor.store_id
                && cut.orders_key >= self.anchor.orders_key
                && cut.note == request.note,
            "retirement requires a cut of the anchored execution store"
        );
        let mut next = self.clone();
        let group = next
            .strategy_groups
            .get_mut(&request.strategy_group)
            .context("unknown strategy group")?;
        for name in &request.members {
            group.members.remove(name);
            next.targets.remove(name);
            next.stopped.remove(name);
            next.held_targets.remove(name);
            next.retired.insert(name.clone());
        }
        let removed_group = group
            .members
            .is_empty()
            .then(|| request.strategy_group.clone());
        if let Some(name) = &removed_group {
            next.strategy_groups.remove(name);
            if next.last_strategy_group.as_ref() == Some(name) {
                next.last_strategy_group = None;
            }
        }
        next.densify();
        next.publish(batch_id, now_us)?;
        next.check()?;
        let receipt =
            next.member_receipt("strategy_retire", request, removed_group, Some(cut.clone()))?;
        Ok((next, receipt))
    }

    /// Active contracts: those any running or stopped strategy targets with
    /// nonzero lots.
    pub fn active_contracts(&self) -> BTreeSet<String> {
        self.targets
            .values()
            .chain(self.held_targets.values())
            .flat_map(|rows| rows.iter())
            .filter(|(_, lots)| **lots != 0)
            .map(|(market, _)| market.clone())
            .collect()
    }

    /// Keeps every target vector dense over the active contracts, so Exec
    /// receives one complete vector per strategy; a contract every target has
    /// left drops out of the plan and Exec flattens it at an implicit zero.
    fn densify(&mut self) {
        let active = self.active_contracts();
        for rows in self.targets.values_mut() {
            *rows = active
                .iter()
                .map(|market| (market.clone(), rows.get(market).copied().unwrap_or(0)))
                .collect();
        }
        for rows in self.held_targets.values_mut() {
            rows.retain(|_, lots| *lots != 0);
        }
    }

    /// Signed account target per active contract: the sum of all strategy targets.
    pub fn net_targets(&self) -> Result<Quantities> {
        self.active_contracts()
            .into_iter()
            .map(|market| {
                let target = self.targets.values().try_fold(0i64, |n, rows| {
                    n.checked_add(rows.get(&market).copied().unwrap_or(0))
                        .context("aggregate target overflow")
                })?;
                validate_lots(target)?;
                Ok((market, target))
            })
            .collect()
    }

    pub fn check(&self) -> Result<()> {
        let markets: BTreeSet<_> = self
            .account
            .keys()
            .chain(self.positions.values().flat_map(|rows| rows.keys()))
            .collect();
        for market in markets {
            let sum = self.positions.values().try_fold(0i64, |n, p| {
                n.checked_add(p.get(market).map_or(0, Position::quantity))
                    .context("allocation overflow")
            })?;
            ensure!(
                sum == self.account.get(market).map_or(0, Position::quantity),
                "strategy/account attribution mismatch for {market}"
            );
        }
        Ok(())
    }

    /// Pure plan: callers persist the returned state and complete receipt together.
    /// Like crypto, a new batch replaces targets at any time; Exec owns execution.
    pub fn batch(&self, request: &TargetBatch, now_us: i64) -> Result<(Self, BatchReceipt)> {
        if let Some(day) = &request.trading_day {
            super::reference::valid_day(day)?;
        }
        valid_id(&request.batch_id)?;
        let group = self
            .strategy_groups
            .get(&request.strategy_group)
            .context("unknown strategy group")?;
        require(
            request.expected_revision == self.revision,
            "portfolio changed; reload before publishing",
        )?;
        require(
            request.decision_us > group.decision_us
                && request.decision_us >= self.anchor.snapshot_us,
            "stale decision timestamp",
        )?;
        ensure!(
            request.decision_us <= now_us && now_us - request.decision_us <= 120_000_000,
            "decision must be within the last 120 seconds"
        );
        ensure!(
            request.strategies.keys().eq(group.members.iter()),
            "batch must contain the complete registered group roster"
        );
        ensure!(
            request.signal_times.is_empty()
                || (request.signal_times.keys().eq(request.strategies.keys())
                    && request
                        .signal_times
                        .values()
                        .all(|at| *at >= 0 && *at <= request.decision_us)),
            "invalid per-strategy signal observation times"
        );
        // Any well-formed native contract is admitted; Exec trades it as given.
        for rows in request.strategies.values() {
            for (market, lots) in rows {
                super::validate_market(market)?;
                validate_lots(*lots)?;
            }
        }
        let mut next = self.clone();
        next.targets.extend(request.strategies.clone());
        // Stopped members stay in the roster at zero; 恢复 restores what they submitted.
        for name in group.members.intersection(&self.stopped) {
            let rows = next
                .targets
                .get_mut(name)
                .context("stopped strategy lacks targets")?;
            next.held_targets.insert(name.clone(), std::mem::take(rows));
        }
        next.densify();
        next.strategy_groups
            .get_mut(&request.strategy_group)
            .unwrap()
            .decision_us = request.decision_us;
        next.last_strategy_group = Some(request.strategy_group.clone());
        next.revision = next.revision.checked_add(1).context("revision overflow")?;
        next.target_revision = next.revision;
        next.plan_decision_us = Some(request.decision_us);
        next.decision_us = self.decision_us.max(request.decision_us);
        next.batch_id = Some(request.batch_id.clone());
        next.target_trading_day = request.trading_day.clone();
        let receipt = BatchReceipt {
            strategy_group: request.strategy_group.clone(),
            source_id: self.source_id.clone(),
            batch_id: request.batch_id.clone(),
            revision: next.revision,
            decision_us: request.decision_us,
            net_targets: next.net_targets()?,
            execution_plan: next.execution_plan()?,
        };
        Ok((next, receipt))
    }
}

pub fn fingerprint(value: &impl Serialize) -> Result<String> {
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(value)?)))
}
pub fn valid_id(id: &str) -> Result<()> {
    ensure!(
        !id.is_empty()
            && id.len() <= 128
            && id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.' | b':')),
        "invalid batch/event identifier"
    );
    Ok(())
}
fn validate_lots(qty: i64) -> Result<()> {
    ensure!(
        (-MAX_LOTS..=MAX_LOTS).contains(&qty),
        "quantity exceeds native integer-lot bounds"
    );
    Ok(())
}
