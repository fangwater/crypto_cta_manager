//! Reuse exact text while reconstructing recent fills. Each decoding thread has
//! a fixed number of weak slots. Collisions only lose reuse, never identity.
use super::*;
use std::cell::RefCell;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Weak;

const SLOTS: usize = 1024;

thread_local! {
    static LABELS: RefCell<Vec<Weak<CompactString>>> = RefCell::new(vec![Weak::new(); SLOTS]);
    static OWNERS: RefCell<Vec<Option<Weak<str>>>> = RefCell::new(vec![None; SLOTS]);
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

// Long paced allocation evidence needs one allocation even on a cache miss.
// Don't keep arbitrarily large allocations alive through weak pointers.
pub(super) fn owner(text: &str) -> Arc<str> {
    if text.len() > 256 {
        return Arc::from(text);
    }
    OWNERS.with_borrow_mut(|cache| {
        let entry = &mut cache[slot(text)];
        if let Some(value) = entry
            .as_ref()
            .and_then(Weak::upgrade)
            .filter(|s| &**s == text)
        {
            return value;
        }
        let value = Arc::from(text);
        *entry = Some(Arc::downgrade(&value));
        value
    })
}

pub(super) fn deserialize_owner<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Arc<str>, D::Error> {
    Ok(owner(&CompactString::deserialize(d)?))
}

#[test]
fn exact_text_is_reused_even_after_scratch_decode() {
    let text = "batch_exec:跨市场策略_very_long_strategy_name";
    let first = owner(text);
    let encoded = rmp_serde::to_vec(text).unwrap();
    let second = deserialize_owner(&mut rmp_serde::Deserializer::new(&encoded[..])).unwrap();
    assert!(Arc::ptr_eq(&first, &second));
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
    assert_eq!(&*owner(&text.repeat(100)), text.repeat(100));
}
