//! The OKX derivatives channel carries several message types. Index prices,
//! funding, old history and invalid prices must not refresh mark liveness.
pub(super) fn timestamp_us(payload: &[u8], now_us: i64) -> Option<i64> {
    if u32::from_le_bytes(payload.get(..4)?.try_into().ok()?) != 1011 {
        return None;
    }
    let len = u32::from_le_bytes(payload.get(4..8)?.try_into().ok()?) as usize;
    let end = 8usize.checked_add(len)?;
    let symbol = std::str::from_utf8(payload.get(8..end)?).ok()?;
    if symbol.trim().is_empty() {
        return None;
    }
    let mut tail = payload.get(end..)?.chunks_exact(8);
    let mark = f64::from_le_bytes(tail.next()?.try_into().ok()?);
    let ts = i64::from_le_bytes(tail.next()?.try_into().ok()?).checked_mul(1000)?;
    (mark.is_finite() && mark > 0. && ts > 0 && ts <= now_us.saturating_add(1_000_000))
        .then_some(ts.min(now_us))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_positive_mark_messages_with_valid_times() {
        let mut p = [0u8; 128];
        p[..4].copy_from_slice(&1011u32.to_le_bytes());
        p[4..8].copy_from_slice(&7u32.to_le_bytes());
        p[8..15].copy_from_slice(b"BTCUSDT");
        p[15..23].copy_from_slice(&42f64.to_le_bytes());
        p[23..31].copy_from_slice(&12345i64.to_le_bytes());
        assert_eq!(timestamp_us(&p, 13_000_000), Some(12_345_000));
        assert!(timestamp_us(&p, 1_000_000).is_none());
        assert!(timestamp_us(&p[..30], 13_000_000).is_none());
        p[..4].copy_from_slice(&1012u32.to_le_bytes());
        assert!(timestamp_us(&p, 13_000_000).is_none());
        p[..4].copy_from_slice(&1011u32.to_le_bytes());
        p[15..23].copy_from_slice(&f64::NAN.to_le_bytes());
        assert!(timestamp_us(&p, 13_000_000).is_none());
    }
}
