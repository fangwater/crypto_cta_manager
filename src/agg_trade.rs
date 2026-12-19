//! Disposable minute aggregates. The manager owns these slots, never Exec.
//! Slot collisions only evict older results. Bind the entire binary payload
//! to the full input digest so a torn, stale or mismatched row is a miss.
use crate::{manager_db::ManagerDb, position_archive::cold::space};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};

#[derive(Default, Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub(crate) struct AggTrade {
    pub count: u64,
    pub quantity: f64,
    pub turnover: f64,
    pub fee: f64,
    pub vwap: Option<f64>,
}

impl AggTrade {
    pub fn add(&mut self, qty: f64, price: f64, rate: f64) {
        let amount = qty * price;
        self.count += 1;
        self.quantity += qty;
        self.turnover += amount;
        self.fee += amount * rate;

        let price = self.turnover / self.quantity;
        self.vwap = (self.quantity > 0. && price.is_finite() && price > 0.).then_some(price);
    }
}

// 8192 x 32 KiB across both projections. This bounds logical values, not
// RocksDB's transient WAL/SST space. Ignore cache failures and keep headroom.
const MAX_BYTES: usize = 32 * 1024;
pub(crate) struct Slot<'a> {
    db: &'a ManagerDb,
    key: [u8; 18],
    digest: [u8; 32],
}

impl<'a> Slot<'a> {
    pub fn new(db: &'a ManagerDb, input: Sha256) -> Self {
        let digest: [u8; 32] = input.finalize().into();
        let mut key = *b"cta:agg-trade:v1\0\0";
        key[16] = digest[0] & 31;
        key[17] = digest[1];
        Self { db, key, digest }
    }
    pub fn read<T: DeserializeOwned>(&self) -> Option<T> {
        let bytes = self.db.db().get(self.key).ok()??;
        if !(33..=MAX_BYTES).contains(&bytes.len()) {
            return None;
        }
        let (checksum, value) = bytes.split_at(32);
        if checksum
            != &Sha256::new()
                .chain_update(self.digest)
                .chain_update(value)
                .finalize()[..]
        {
            return None;
        }
        rmp_serde::from_slice(value).ok()
    }
    pub fn save(&self, value: &impl Serialize) {
        let Ok(mut bytes) = rmp_serde::to_vec(value) else {
            return;
        };
        if bytes.len() + 32 > MAX_BYTES
            || space::require(
                self.db.path(),
                space::DEFAULT_MIN_FREE_BYTES,
                MAX_BYTES as u64,
            )
            .is_err()
        {
            return;
        }
        let checksum = Sha256::new()
            .chain_update(self.digest)
            .chain_update(&bytes)
            .finalize();
        bytes.splice(..0, checksum);
        let mut options = rocksdb::WriteOptions::default();
        options.set_low_pri(true);
        options.set_no_slowdown(true);
        let _ = self.db.db().put_opt(self.key, bytes, &options);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agg_trade_mismatched_or_corrupt_payload_is_a_miss() {
        let dir = tempfile::tempdir().unwrap();
        let db = ManagerDb::open(dir.path()).unwrap();
        let slot = Slot::new(&db, Sha256::new().chain_update(b"input"));
        slot.save(&17u64);
        assert_eq!(slot.read::<u64>(), Some(17));
        let mut other = Slot::new(&db, Sha256::new().chain_update(b"other"));
        other.key = slot.key;
        assert_eq!(other.read::<u64>(), None);
        db.db().put(slot.key, [0; 40]).unwrap();
        assert_eq!(slot.read::<u64>(), None);
    }
}
