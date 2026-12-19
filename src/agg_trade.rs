//! Disposable five-minute aggregates. The manager owns these slots, never Exec.
//! Slot collisions only evict older results. Bind the entire binary payload
//! to the full input digest so a torn, stale or mismatched row is a miss.
use crate::{manager_db::ManagerDb, position_archive::cold::space};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};

pub(crate) const BUCKET_US: i64 = 5 * crate::kline::MINUTE_US;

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
const HISTORY_DECODE_LIMIT: u64 = 32 * 1024 * 1024;
const MAX_BYTES: usize = 32 * 1024;
pub(crate) struct Slot<'a> {
    db: &'a ManagerDb,
    key: [u8; 18],
    digest: [u8; 32],
    limit: usize,
}

impl<'a> Slot<'a> {
    pub fn new(db: &'a ManagerDb, input: Sha256) -> Self {
        let digest: [u8; 32] = input.finalize().into();
        let mut key = *b"cta:agg-trade:v2\0\0";
        key[16] = digest[0] & 31;
        key[17] = digest[1];
        Self {
            db,
            key,
            digest,
            limit: MAX_BYTES,
        }
    }
    // Separate, bounded slots for contiguous cold FIFO windows. A collision
    // evicts a complete window and can never produce a partial hit.
    pub fn history(db: &'a ManagerDb, input: Sha256) -> Self {
        let digest: [u8; 32] = input.finalize().into();
        let mut key = *b"cta:agg-trade:h2\0\0";
        key[17] = digest[0] & 63;
        Self {
            db,
            key,
            digest,
            limit: 8 * 1024 * 1024,
        }
    }

    pub fn read<T: DeserializeOwned>(&self) -> Option<T> {
        let mut opts = rocksdb::ReadOptions::default();
        if self.limit > MAX_BYTES {
            opts.fill_cache(false);
        }
        let bytes = self.db.db().get_opt(self.key, &opts).ok()??;
        if !(33..=self.limit).contains(&bytes.len()) {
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
        if self.limit > MAX_BYTES {
            use std::io::Read;
            let decoder = flate2::read::DeflateDecoder::new(value);
            return rmp_serde::from_read(std::io::BufReader::new(
                decoder.take(HISTORY_DECODE_LIMIT),
            ))
            .ok();
        }
        rmp_serde::from_slice(value).ok()
    }
    pub fn save(&self, value: &impl Serialize) {
        let mut bytes = if self.limit > MAX_BYTES {
            let mut encoder =
                flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast());
            {
                use std::io::Write;
                let mut writer = std::io::BufWriter::new(&mut encoder);
                if rmp_serde::encode::write(&mut writer, value).is_err() || writer.flush().is_err()
                {
                    return;
                }
            }
            if encoder.total_in() > HISTORY_DECODE_LIMIT {
                return;
            }
            let Ok(data) = encoder.finish() else { return };
            data
        } else {
            let Ok(data) = rmp_serde::to_vec(value) else {
                return;
            };
            data
        };
        if bytes.len() + 32 > self.limit
            || space::require(
                self.db.path(),
                space::DEFAULT_MIN_FREE_BYTES,
                self.limit as u64,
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
        let history = Slot::history(&db, Sha256::new().chain_update(b"input"));
        let records = vec![123456789u64; 8192];
        history.save(&records);
        assert_eq!(history.read::<Vec<u64>>(), Some(records));
        assert_eq!(slot.read::<u64>(), Some(17));
        let mut other = Slot::new(&db, Sha256::new().chain_update(b"other"));
        other.key = slot.key;
        assert_eq!(other.read::<u64>(), None);
        db.db().put(slot.key, [0; 40]).unwrap();
        assert_eq!(slot.read::<u64>(), None);
    }
}
