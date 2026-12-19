//! Stable rows grow by one page, without a full buffer copy on growth.
//! Eviction drops a whole allocation as soon as its final row retires.
use super::*;

const PAGE: usize = 4096;

#[derive(Default)]
pub(super) struct DeltaRows {
    pages: VecDeque<VecDeque<IndexedDelta>>,
    len: usize,
}

impl DeltaRows {
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn capacity(&self) -> usize {
        self.pages.len() * PAGE
    }

    pub fn front(&self) -> Option<&IndexedDelta> {
        self.pages.front()?.front()
    }

    pub fn push_back(&mut self, row: IndexedDelta) {
        if self.pages.back().is_none_or(|page| page.len() == PAGE) {
            self.pages.push_back(VecDeque::with_capacity(PAGE));
        }
        self.pages.back_mut().unwrap().push_back(row);
        self.len += 1;
    }

    pub fn pop_front(&mut self) -> Option<IndexedDelta> {
        let page = self.pages.front_mut()?;
        let row = page.pop_front()?;
        if page.is_empty() {
            self.pages.pop_front();
        }
        self.len -= 1;
        Some(row)
    }

    #[cfg(test)]
    pub fn back(&self) -> Option<&IndexedDelta> {
        self.pages.back()?.back()
    }

    #[cfg(test)]
    pub fn iter(&self) -> impl Iterator<Item = &IndexedDelta> {
        self.pages.iter().flatten()
    }

    #[cfg(test)]
    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

impl std::ops::Index<usize> for DeltaRows {
    type Output = IndexedDelta;

    fn index(&self, i: usize) -> &IndexedDelta {
        let first = &self.pages[0];
        if i < first.len() {
            return &first[i];
        }
        let rest = i - first.len();
        &self.pages[1 + rest / PAGE][rest % PAGE]
    }
}

// Positions hold the low 32 bits of the absolute sequence. Only the live
// span, never the lifetime sequence, must fit in u32. Restore relative
// offsets before sorting so rollover preserves archive order.
pub(super) fn offset(position: u32, base: usize) -> usize {
    position.wrapping_sub(base as u32) as usize
}

#[test]
fn compact_positions_and_pages_survive_rollover_and_retirement() {
    let base = u32::MAX as usize - 3;
    let mut rows = DeltaRows::default();
    let terms = Arc::new(DeltaTerms {
        market: Default::default(),
        target: ArchivedTarget {
            strategy_name: String::new(),
            template_symbol: None,
            cleared: false,
        },
        binding_name: String::new(),
        fee_bits: None,
        taker_fee_bits: None,
    });
    for i in 0..PAGE * 3 + 1 {
        rows.push_back(IndexedDelta {
            terms: terms.clone(),
            received_at_us: i as i64,
            seq: 0,
            target_signal: 0,
            delta_qty: 1.,
        });
    }
    for i in 0..PAGE + 7 {
        assert_eq!(rows.pop_front().unwrap().received_at_us, i as i64);
    }
    assert_eq!(rows.capacity(), PAGE * 3);
    for i in PAGE + 7..PAGE * 3 + 1 {
        let pos = (base + i) as u32;
        assert_eq!(offset(pos, base), i);
        assert_eq!(rows[offset(pos, base + PAGE + 7)].received_at_us, i as i64);
    }
    while rows.pop_front().is_some() {}
    assert_eq!(rows.capacity(), 0);
}
