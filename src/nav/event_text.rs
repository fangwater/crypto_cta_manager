//! Reuse exact text while reconstructing recent fills. Each decoding thread has
//! a fixed number of weak slots. Collisions only lose reuse, never identity.
use super::*;
use std::cell::RefCell;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Weak;

const SLOTS: usize = 1024;

thread_local! {
    static LABELS: RefCell<Vec<Weak<CompactString>>> = RefCell::new(vec![Weak::new(); SLOTS]);
    static OWNERS: RefCell<Vec<Weak<Repr>>> = RefCell::new(vec![Weak::new(); SLOTS]);
}

fn slot(text: &str) -> usize {
    let mut hash = DefaultHasher::new();
    text.hash(&mut hash);
    hash.finish() as usize % SLOTS
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(transparent)]
pub(crate) struct Label(Arc<CompactString>);

impl Label {
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl std::ops::Deref for Label {
    type Target = str;
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl std::fmt::Display for Label {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<&str> for Label {
    fn from(text: &str) -> Self {
        LABELS.with_borrow_mut(|cache| {
            let entry = &mut cache[slot(text)];
            if let Some(value) = entry.upgrade().filter(|s| s.as_str() == text) {
                return Self(value);
            }
            let value = Arc::new(CompactString::from(text));
            *entry = Arc::downgrade(&value);
            Self(value)
        })
    }
}

impl From<String> for Label {
    fn from(text: String) -> Self {
        text.as_str().into()
    }
}

impl<'de> Deserialize<'de> for Label {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(CompactString::deserialize(d)?.as_str().into())
    }
}

/// Exact attribution text behind one pointer. Every shared (paced) fill has its
/// own lot evidence, so weak slots alone cannot deduplicate it. That JSON is
/// packed, but only after unpacking has reproduced the original bytes.
#[derive(Clone, Debug)]
pub(crate) struct Owner(Arc<Repr>);

#[derive(Debug)]
enum Repr {
    Text(Box<str>),
    Paced(Box<[u8]>),
}

const PACED: &str = "paced_exec:";
// Strategy names recur in every fill. The table never evicts, so bound it;
// further names simply keep their complete text.
const MAX_NAMES: usize = 4096;
type Names = (BTreeMap<Arc<str>, u64>, Vec<Arc<str>>);
static NAMES: std::sync::RwLock<Names> = std::sync::RwLock::new((BTreeMap::new(), Vec::new()));

fn name_id(name: &str) -> Option<u64> {
    if let Some(id) = NAMES.read().ok()?.0.get(name) {
        return Some(*id);
    }
    let mut names = NAMES.write().ok()?;
    if let Some(id) = names.0.get(name) {
        return Some(*id);
    }
    if name.len() > 256 || names.1.len() >= MAX_NAMES {
        return None;
    }
    let (id, name) = (names.1.len() as u64, Arc::<str>::from(name));
    names.0.insert(name.clone(), id);
    names.1.push(name);
    Some(id)
}

fn put(out: &mut Vec<u8>, mut value: u64) {
    while value >= 128 {
        out.push(value as u8 | 128);
        value >>= 7;
    }
    out.push(value as u8);
}

fn take(bytes: &mut &[u8]) -> Option<u64> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let (&byte, rest) = bytes.split_first()?;
        *bytes = rest;
        value |= u64::from(byte & 127) << shift;
        if byte < 128 {
            return Some(value);
        }
    }
    None
}

fn zigzag(value: i64) -> u64 {
    ((value << 1) ^ (value >> 63)) as u64
}

fn unzigzag(value: u64) -> i64 {
    (value >> 1) as i64 ^ -((value & 1) as i64)
}

fn pack(text: &str) -> Option<Box<[u8]>> {
    let legs: Vec<(std::borrow::Cow<'_, str>, i64, i64, i64)> =
        serde_json::from_str(text.strip_prefix(PACED)?).ok()?;
    let mut out = Vec::with_capacity(64);
    let mut previous = 0_i64;
    for (name, generation, weight, delta) in &legs {
        put(&mut out, name_id(name)?);
        // Legs of one order usually froze seconds apart.
        put(&mut out, zigzag(generation.wrapping_sub(previous)));
        put(&mut out, zigzag(*weight));
        put(&mut out, zigzag(*delta));
        previous = *generation;
    }
    (unpack(&out)? == text).then(|| out.into_boxed_slice())
}

fn unpack(mut bytes: &[u8]) -> Option<String> {
    let names = NAMES.read().ok()?;
    let mut legs = Vec::new();
    let mut previous = 0_i64;
    while !bytes.is_empty() {
        let name = names.1.get(usize::try_from(take(&mut bytes)?).ok()?)?;
        previous = previous.wrapping_add(unzigzag(take(&mut bytes)?));
        let weight = unzigzag(take(&mut bytes)?);
        let delta = unzigzag(take(&mut bytes)?);
        legs.push((name.as_ref(), previous, weight, delta));
    }
    Some(format!("{PACED}{}", serde_json::to_string(&legs).ok()?))
}

impl Repr {
    fn text(&self) -> std::borrow::Cow<'_, str> {
        match self {
            Self::Text(text) => text.as_ref().into(),
            // Verified when packed, and the name table is append-only.
            Self::Paced(bytes) => unpack(bytes)
                .expect("verified paced attribution became unreadable")
                .into(),
        }
    }
}

impl Owner {
    pub(crate) fn text(&self) -> std::borrow::Cow<'_, str> {
        self.0.text()
    }
}

impl PartialEq for Owner {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.text() == other.text()
    }
}

impl From<&str> for Owner {
    fn from(text: &str) -> Self {
        let packed = pack(text);
        if packed.is_none() && text.len() > 256 {
            // Don't keep arbitrarily large allocations alive through weak pointers.
            return Self(Arc::new(Repr::Text(text.into())));
        }
        OWNERS.with_borrow_mut(|cache| {
            let entry = &mut cache[slot(text)];
            if let Some(value) = entry.upgrade().filter(|old| match (old.as_ref(), &packed) {
                (Repr::Text(old), None) => old.as_ref() == text,
                (Repr::Paced(old), Some(new)) => old == new,
                _ => false,
            }) {
                return Self(value);
            }
            let value = Arc::new(packed.map_or_else(|| Repr::Text(text.into()), Repr::Paced));
            *entry = Arc::downgrade(&value);
            Self(value)
        })
    }
}

impl From<String> for Owner {
    fn from(text: String) -> Self {
        text.as_str().into()
    }
}

impl Serialize for Owner {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.text())
    }
}

impl<'de> Deserialize<'de> for Owner {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(CompactString::deserialize(d)?.as_str().into())
    }
}

#[test]
fn exact_text_is_reused_even_after_scratch_decode() {
    let text = "batch_exec:跨市场策略_very_long_strategy_name";
    let first = Owner::from(text);
    let encoded = rmp_serde::to_vec(text).unwrap();
    let second: Owner = rmp_serde::from_slice(&encoded).unwrap();
    assert!(Arc::ptr_eq(&first.0, &second.0));
    let a = Label::from("BTC");
    let b: Label = rmp_serde::from_slice(&rmp_serde::to_vec(&a).unwrap()).unwrap();
    assert!(Arc::ptr_eq(&a.0, &b.0));
    let other = (0..)
        .map(|i| format!("asset{i}"))
        .find(|s| slot(s) == slot("BTC"))
        .unwrap();
    assert_eq!(Label::from(other.as_str()).as_str(), other);
    assert_eq!(a.as_str(), "BTC");
    assert_eq!(Label::from("BTC"), a);
    assert_eq!(Owner::from(text.repeat(100)).text(), text.repeat(100));
}

#[test]
fn paced_text_is_packed_only_when_every_byte_is_restored() {
    let exact = [
        r#"paced_exec:[["batch_exec:a",1798005608078219,5,5],["batch_exec:b",1798005622271277,2,0]]"#
            .to_owned(),
        format!(
            r#"paced_exec:[["batch_exec:策略\"x",{},{},-1],["b",{},0,7]]"#,
            i64::MAX,
            i64::MIN,
            i64::MIN
        ),
    ];
    for text in &exact {
        let owner = Owner::from(text.as_str());
        assert!(matches!(owner.0.as_ref(), Repr::Paced(_)), "{text}");
        assert_eq!(owner.text(), text.as_str());
        let copy: Owner = rmp_serde::from_slice(&rmp_serde::to_vec(&owner).unwrap()).unwrap();
        assert_eq!(copy, owner);
    }
    let owner = Owner::from(exact[0].as_str());
    let Repr::Paced(bytes) = owner.0.as_ref() else {
        unreachable!()
    };
    assert!(bytes.len() < 32, "{}", bytes.len());
    // Formatting or shapes that packing cannot reproduce keep their source text.
    for text in [
        r#"paced_exec:[["batch_exec:a", 1,2,3]]"#,
        r#"paced_exec:[["batch_exec:a",1,2,3.0]]"#,
        r#"paced_exec:[["\u0061",1,2,3]]"#,
        "paced_exec:broken",
        "paced_exec:",
        "batch_exec:a",
        "",
    ] {
        let owner = Owner::from(text);
        assert!(matches!(owner.0.as_ref(), Repr::Text(_)), "{text}");
        assert_eq!(owner.text(), text);
    }
}

#[test]
fn resident_fill_stays_compact() {
    assert_eq!(std::mem::size_of::<Owner>(), 8);
    assert_eq!(std::mem::size_of::<NavEvent>(), 88);
}

#[test]
#[ignore = "resident memory of unique paced fills; run alone on Linux"]
fn resident_paced_fill_benchmark() {
    const COUNT: i64 = 500_000;
    let before = crate::analysis::test_anon_kib();
    let started = Instant::now();
    let events: im::Vector<Arc<NavEvent>> = (0..COUNT)
        .map(|i| {
            let ts = 1_798_000_000_000_000 + i * 1000;
            let owner = format!(
                r#"paced_exec:[["batch_exec:ccc_cs_lgbm",{},{},{}],["batch_exec:ccc_cs_lob",{},9,2]]"#,
                ts - 5_000_000,
                10 + i % 300,
                1 + i % 7,
                ts - 1_000_000
            );
            let mut event = crate::nav::tests::event_at(ts, ts, "BTCUSDT", 1, 1, 100.0, 0.125);
            event.from_key_text = owner;
            event.into()
        })
        .collect();
    let built = started.elapsed();
    let resident = crate::analysis::test_anon_kib() - before;
    let restore = Instant::now();
    let bytes: usize = events.iter().map(|e| e.from_key_text.text().len()).sum();
    let restore = restore.elapsed();
    let read = Instant::now();
    let legs: usize = events
        .iter()
        .map(|e| {
            paced::paced_allocations(&e.from_key_text.text(), e.amount_update)
                .unwrap()
                .unwrap()
                .len()
        })
        .sum();
    assert_eq!(legs, 2 * COUNT as usize);
    println!(
        "paced={COUNT} text_bytes={} bytes_per_fill={} build_ms={} restore_ms={} replay_ms={}",
        bytes / COUNT as usize,
        resident * 1024 / COUNT as u64,
        built.as_millis(),
        restore.as_millis(),
        read.elapsed().as_millis()
    );
}
