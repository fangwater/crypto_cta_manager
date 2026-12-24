//! Stable rows grow by one page, without a full buffer copy on growth.
//! Eviction drops a whole allocation as soon as its final row retires.
use super::*;

const PAGE: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Flags {
    pub seq: u32,
    pub target_signal: i32,
}

impl Flags {
    fn small(self) -> Option<i8> {
        if self.seq != 0 {
            return None;
        }
        self.target_signal.try_into().ok()
    }
}

// Most signals have no same-microsecond collision and a small signed value.
// Widen only the affected page, preserving every u32 sequence and i32 signal.
enum Column {
    Constant(Flags),
    Small(VecDeque<i8>),
    Wide(VecDeque<Flags>),
}

impl Column {
    fn at(&self, i: usize) -> Flags {
        match self {
            Self::Constant(v) => *v,
            Self::Small(v) => Flags {
                seq: 0,
                target_signal: v[i].into(),
            },
            Self::Wide(v) => v[i],
        }
    }

    fn push(&mut self, len: usize, flags: Flags) {
        match self {
            Self::Constant(first) if *first == flags => return,
            Self::Small(values) if flags.small().is_some() => {
                values.push_back(flags.small().unwrap());
                return;
            }
            Self::Wide(values) => {
                values.push_back(flags);
                return;
            }
            _ => {}
        }
        if let Self::Constant(first) = self
            && let (Some(first), Some(next)) = (first.small(), flags.small())
        {
            let mut values = VecDeque::with_capacity(PAGE);
            values.resize(len, first);
            values.push_back(next);
            *self = Self::Small(values);
        } else {
            let mut values = VecDeque::with_capacity(PAGE);
            values.extend((0..len).map(|i| self.at(i)));
            values.push_back(flags);
            *self = Self::Wide(values);
        }
    }

    fn bytes(&self) -> usize {
        match self {
            Self::Constant(_) => 0,
            Self::Small(v) => v.capacity(),
            Self::Wide(v) => v.capacity() * size_of::<Flags>(),
        }
    }
}

struct Page {
    rows: VecDeque<IndexedDelta>,
    flags: Column,
}

#[derive(Default)]
pub(super) struct DeltaRows {
    pages: VecDeque<Page>,
    len: usize,
}

impl DeltaRows {
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn buffer_bytes(&self) -> usize {
        self.pages
            .iter()
            .map(|page| page.rows.capacity() * size_of::<IndexedDelta>() + page.flags.bytes())
            .sum()
    }

    pub fn front_key(&self) -> Option<(i64, u32)> {
        let first = self.pages.front()?;
        Some((first.rows.front()?.received_at_us, first.flags.at(0).seq))
    }

    pub fn push_back(&mut self, row: IndexedDelta, flags: Flags) {
        if self.pages.back().is_none_or(|page| page.rows.len() == PAGE) {
            self.pages.push_back(Page {
                rows: VecDeque::with_capacity(PAGE),
                flags: Column::Constant(flags),
            });
        }
        let page = self.pages.back_mut().unwrap();
        page.flags.push(page.rows.len(), flags);
        page.rows.push_back(row);
        self.len += 1;
    }

    pub fn pop_front(&mut self) -> Option<IndexedDelta> {
        let page = self.pages.front_mut()?;
        let row = page.rows.pop_front()?;
        match &mut page.flags {
            Column::Constant(_) => (),
            Column::Small(v) => {
                v.pop_front();
            }
            Column::Wide(v) => {
                v.pop_front();
            }
        }
        if page.rows.is_empty() {
            self.pages.pop_front();
        }
        self.len -= 1;
        Some(row)
    }

    fn locate(&self, i: usize) -> (&Page, usize) {
        let first = &self.pages[0];
        if i < first.rows.len() {
            return (first, i);
        }
        let rest = i - first.rows.len();
        (&self.pages[1 + rest / PAGE], rest % PAGE)
    }

    pub fn row(&self, i: usize) -> (&IndexedDelta, Flags) {
        let (page, n) = self.locate(i);
        (&page.rows[n], page.flags.at(n))
    }

    #[cfg(test)]
    pub fn iter(&self) -> impl Iterator<Item = (&IndexedDelta, Flags)> {
        (0..self.len).map(|i| self.row(i))
    }

    #[cfg(test)]
    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

impl std::ops::Index<usize> for DeltaRows {
    type Output = IndexedDelta;

    fn index(&self, i: usize) -> &IndexedDelta {
        let (page, n) = self.locate(i);
        &page.rows[n]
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
            paced_minutes: None,
            cleared: false,
        },
        binding_name: String::new(),
        fee_bits: None,
        taker_fee_bits: None,
    });
    for i in 0..PAGE * 3 + 1 {
        rows.push_back(
            IndexedDelta {
                terms: terms.clone(),
                received_at_us: i as i64,
                delta_qty: 1.,
            },
            Flags {
                seq: 0,
                target_signal: 0,
            },
        );
    }
    for i in 0..PAGE + 7 {
        assert_eq!(rows.pop_front().unwrap().received_at_us, i as i64);
    }
    assert_eq!(rows.buffer_bytes(), PAGE * 3 * size_of::<IndexedDelta>());
    for i in PAGE + 7..PAGE * 3 + 1 {
        let pos = (base + i) as u32;
        assert_eq!(offset(pos, base), i);
        assert_eq!(rows[offset(pos, base + PAGE + 7)].received_at_us, i as i64);
    }
    while rows.pop_front().is_some() {}
    assert_eq!(rows.buffer_bytes(), 0);
}

#[test]
fn widen_after_retirement_and_keep_full_sequence_and_signal() {
    let mut rows = DeltaRows::default();
    let terms = Arc::new(DeltaTerms {
        market: Default::default(),
        target: ArchivedTarget {
            strategy_name: "alpha".into(),
            template_symbol: None,
            paced_minutes: None,
            cleared: false,
        },
        binding_name: String::new(),
        fee_bits: None,
        taker_fee_bits: None,
    });
    let row = || IndexedDelta {
        terms: terms.clone(),
        received_at_us: 55,
        delta_qty: -0.0,
    };
    let flags = |seq, target_signal| Flags { seq, target_signal };
    rows.push_back(row(), flags(0, 1));
    rows.push_back(row(), flags(0, -128));
    rows.pop_front();
    rows.push_back(row(), flags(0, 127));
    assert_eq!(rows.buffer_bytes(), PAGE * (size_of::<IndexedDelta>() + 1));
    rows.push_back(row(), flags(1, i32::MIN));
    rows.push_back(row(), flags(u32::MAX, i32::MAX));
    for expected in [
        flags(0, -128),
        flags(0, 127),
        flags(1, i32::MIN),
        flags(u32::MAX, i32::MAX),
    ] {
        assert_eq!(rows.front_key(), Some((55, expected.seq)));
        assert_eq!(rows.row(0).1, expected);
        rows.pop_front();
    }
    assert_eq!(rows.buffer_bytes(), 0);
}
