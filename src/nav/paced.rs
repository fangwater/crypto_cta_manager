//! Read-only decoder for Exec's frozen `paced_exec:` lot evidence. A row is
//! one physical event, not one event per strategy. Never consult live targets.
use super::*;
use anyhow::ensure;

const PREFIX: &str = "paced_exec:";

#[derive(Debug, Serialize)]
pub struct PacedAllocation {
    pub strategy: String,
    pub generation_us: i64,
    pub quantity: f64,
}

/// Tuple: original BatchExec key, generation, authorized lots, THIS fill's lots.
/// A missing/invalid allocation is not a reason to assign the order to its router.
pub(crate) fn decode(
    key: &str,
    quantity: f64,
    initial: Option<f64>,
) -> Result<Option<Vec<PacedAllocation>>> {
    let Some(json) = key.strip_prefix(PREFIX) else {
        return Ok(None);
    };
    ensure!(
        key.len() <= 3584 && quantity.is_finite() && quantity >= 0.,
        "invalid paced fill"
    );
    let legs: Vec<(String, i64, i64, i64)> =
        serde_json::from_str(json).context("invalid paced lot partition")?;
    ensure!(legs.len() >= 2, "missing shared order owners");
    let mut seen = BTreeSet::new();
    let mut lots = 0_i64;
    let mut filled = 0_i64;
    for (owner, generation, weight, delta) in &legs {
        let name = owner
            .strip_prefix(BATCH_EXEC_FROM_KEY_PREFIX)
            .context("invalid paced order owner")?;
        ensure!(
            name.as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
                && name == strategy_from_from_key(owner)
                && !is_system_position_close(name)
                && seen.insert(name),
            "invalid or duplicate paced order owner"
        );
        ensure!(
            *generation > 0 && (1..=1_i64 << 52).contains(weight) && (0..=*weight).contains(delta),
            "invalid paced leg"
        );
        lots += weight;
        filled += delta;
        ensure!(lots <= 1_i64 << 52, "paced lot overflow");
    }
    // RapidX persists a zero-quantity lifecycle row with the original key
    // before projecting executions into separate uniform rows. Its leg deltas
    // describe the original update and must never generate a second fill.
    if quantity == 0. {
        return Ok(Some(Vec::new()));
    }
    ensure!(filled > 0, "paced fill lacks matching lot evidence");
    if let Some(total) = initial
        && filled > 0
    {
        let actual = quantity / total * lots as f64;
        ensure!(
            total.is_finite()
                && total > 0.
                && (actual - filled as f64).abs()
                    <= 1e-6_f64.max(8. * f64::EPSILON * actual).min(0.25),
            "paced fill disagrees with physical quantity"
        );
    }
    let mut remaining = quantity;
    let mut left = filled;
    let mut out = Vec::with_capacity(legs.len());
    for (owner, generation_us, _, delta) in legs {
        if delta == 0 {
            continue;
        }
        left -= delta;
        // Last nonempty leg absorbs only the floating point subtraction tail.
        let qty = if left == 0 {
            remaining
        } else {
            quantity * (delta as f64 / filled as f64)
        };
        ensure!(qty.is_finite() && qty > 0., "invalid paced quantity");
        remaining -= qty;
        out.push(PacedAllocation {
            strategy: strategy_from_from_key(&owner),
            generation_us,
            quantity: qty,
        });
    }
    Ok(Some(out))
}

/// Strategy-only projections for read-only diagnostics. Callers computing
/// account PnL or order counts must use the original physical row once.
pub fn paced_allocations(key: &str, quantity: f64) -> Result<Option<Vec<PacedAllocation>>> {
    decode(key, quantity, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn paced_lifecycle_keeps_the_key_but_allocates_only_projected_fills() {
        let key = r#"paced_exec:[["batch_exec:a",123,20,8],["batch_exec:b",125,10,4]]"#;
        assert!(decode(key, 0., Some(0.3)).unwrap().unwrap().is_empty());
        assert!(paced_allocations(key, 0.).unwrap().unwrap().is_empty());
        assert!(decode(&key.replace("20,8", "20,21"), 0., Some(0.3)).is_err());
        assert!(decode(key, -0.12, Some(0.3)).is_err());
        assert!(decode(key, f64::NAN, Some(0.3)).is_err());
        let total: f64 = [0., 0.12]
            .into_iter()
            .flat_map(|qty| decode(key, qty, Some(0.3)).unwrap().unwrap())
            .map(|leg| leg.quantity)
            .sum();
        assert_eq!(total, 0.12);
    }

    #[test]
    fn paced_evidence_is_explicit_and_conserved() {
        let key = r#"paced_exec:[["batch_exec:a",123,20,8],["batch_exec:b",125,10,4]]"#;
        let legs = decode(key, 0.12, Some(0.3)).unwrap().unwrap();
        assert_eq!(legs[0].strategy, "a");
        assert_eq!(legs[1].generation_us, 125);
        assert_eq!(legs.iter().map(|x| x.quantity).sum::<f64>(), 0.12);
        assert!((legs[0].quantity - 0.08).abs() < 1e-14);
        assert!(decode(key, 0.13, Some(0.3)).is_err());
        for invalid in [
            key.replace("exec:b", "exec:a"),
            key.replace("exec:a", "exec:SYSTEM_POSITION_CLOSE"),
            key.replace("20,8", "20,28"),
            key.replace("20,8", "20,0").replace("10,4", "10,0"),
            key.replace("batch_exec:b", "chase_exec:b"),
        ] {
            assert!(paced_allocations(&invalid, 0.12).is_err());
        }
        let one = decode(&key.replace("20,8", "20,0"), 0.04, Some(0.3))
            .unwrap()
            .unwrap();
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].strategy, "b");
    }
}
