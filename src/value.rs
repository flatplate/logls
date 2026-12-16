//! Interned runtime values. Symbols become `u32` ids, so tuples are flat arrays
//! of small `Copy` values that hash and compare cheaply.

use std::hash::BuildHasher;

use hashbrown::{DefaultHashBuilder, HashTable};

use crate::ast::Const;
use crate::store::{hash_str, Buf};

/// A constant as stored in a [`Database`](crate::Database): one `u64`, so
/// tuples are flat arrays of plain words (and can be stored as raw bytes).
/// Symbols are only meaningful in the database that interned them; get one
/// with [`Database::sym`](crate::Database::sym). Build values with
/// [`Value::Int`] and [`Value::Sym`]; read them with [`Value::kind`].
///
/// Integers must lie in `-2^62..2^62`. Ordering comparisons (`<` etc.) put
/// every integer before every symbol and order symbols by intern id, which is
/// arbitrary. Use them on integers.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(transparent)]
pub struct Value(u64);

/// What a [`Value`] holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Int(i64),
    Sym(Sym),
}

const SYM_TAG: u64 = 1 << 63;
const INT_BIAS: i64 = 1 << 62;

#[allow(non_snake_case)]
impl Value {
    /// An integer value. Panics outside `-2^62..2^62`.
    pub fn Int(i: i64) -> Value {
        assert!(
            (-INT_BIAS..INT_BIAS).contains(&i),
            "integer {i} out of range"
        );
        Value((i + INT_BIAS) as u64)
    }

    pub fn Sym(s: Sym) -> Value {
        Value(SYM_TAG | s.0 as u64)
    }

    pub fn kind(self) -> Kind {
        if self.0 & SYM_TAG != 0 {
            Kind::Sym(Sym((self.0 & !SYM_TAG) as u32))
        } else {
            Kind::Int(self.0 as i64 - INT_BIAS)
        }
    }
}

impl std::fmt::Debug for Value {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.kind().fmt(f)
    }
}

/// An interned symbol id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Sym(pub(crate) u32);

impl From<i64> for Value {
    fn from(i: i64) -> Self {
        Value::Int(i)
    }
}

/// Each string is stored once; the table holds ids and hashes the strings in
/// `names` when it needs to. A database opened from a file starts with its
/// symbols `frozen` in the file; symbols added later get the ids after them.
#[derive(Default)]
pub(crate) struct Interner {
    frozen: FrozenStrings,
    hasher: DefaultHashBuilder,
    table: HashTable<u32>,
    names: Vec<Box<str>>,
}

/// Symbols in a database file (see `store`): `len` strings back to back in
/// `blob`, string `i` at `offsets[i]..offsets[i + 1]`, and an
/// open-addressing `table` of ids by `store::hash_str` (`u32::MAX`: empty).
#[derive(Default)]
pub(crate) struct FrozenStrings {
    pub len: u32,
    pub blob: Buf<u8>,
    pub offsets: Buf<u64>,
    pub table: Buf<u32>,
}

impl FrozenStrings {
    fn name(&self, id: u32) -> &str {
        let (a, b) = (self.offsets[id as usize], self.offsets[id as usize + 1]);
        std::str::from_utf8(&self.blob[a as usize..b as usize]).unwrap_or("\u{fffd}")
    }

    fn find(&self, s: &str) -> Option<u32> {
        if self.len == 0 {
            return None;
        }
        let mask = self.table.len() - 1;
        let mut i = hash_str(s) as usize & mask;
        loop {
            match self.table[i] {
                u32::MAX => return None,
                id if self.name(id) == s => return Some(id),
                _ => i = (i + 1) & mask,
            }
        }
    }
}

impl Interner {
    pub fn frozen(frozen: FrozenStrings) -> Self {
        Interner {
            frozen,
            ..Interner::default()
        }
    }

    /// Number of symbols.
    pub fn len(&self) -> u32 {
        self.frozen.len + self.names.len() as u32
    }

    fn find(&self, s: &str) -> Option<u32> {
        if let Some(id) = self.frozen.find(s) {
            return Some(id);
        }
        let hash = self.hasher.hash_one(s);
        let id = self
            .table
            .find(hash, |&id| &*self.names[id as usize] == s)?;
        Some(self.frozen.len + id)
    }

    pub fn intern(&mut self, s: &str) -> Sym {
        if let Some(id) = self.find(s) {
            return Sym(id);
        }
        let hash = self.hasher.hash_one(s);
        let id = self.names.len() as u32;
        self.names.push(s.into());
        let (hasher, names) = (&self.hasher, &self.names);
        self.table
            .insert_unique(hash, id, |&id| hasher.hash_one(&*names[id as usize]));
        Sym(self.frozen.len + id)
    }

    pub fn encode(&mut self, c: &Const) -> Value {
        match c {
            Const::Int(i) => Value::Int(*i),
            Const::Sym(s) => Value::Sym(self.intern(s)),
        }
    }

    /// Like `encode`, but `None` for a symbol that was never seen (and so
    /// cannot occur in any relation).
    pub fn lookup(&self, c: &Const) -> Option<Value> {
        match c {
            Const::Int(i) => Some(Value::Int(*i)),
            Const::Sym(s) => self.find(s).map(|id| Value::Sym(Sym(id))),
        }
    }

    pub fn name(&self, sym: Sym) -> &str {
        self.name_of(sym.0)
    }

    pub fn name_of(&self, id: u32) -> &str {
        match id.checked_sub(self.frozen.len) {
            None => self.frozen.name(id),
            Some(i) => &self.names[i as usize],
        }
    }

    pub fn decode(&self, v: Value) -> Const {
        match v.kind() {
            Kind::Int(i) => Const::Int(i),
            Kind::Sym(s) => Const::Sym(self.name(s).to_owned()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_values_round_trip_and_order() {
        let ints = [-(1 << 62), -5, 0, 7, (1 << 62) - 1];
        for i in ints {
            assert_eq!(Value::Int(i).kind(), Kind::Int(i));
        }
        assert!(ints.windows(2).all(|w| Value::Int(w[0]) < Value::Int(w[1])));
        assert_eq!(Value::Sym(Sym(u32::MAX)).kind(), Kind::Sym(Sym(u32::MAX)));
        assert!(Value::Int((1 << 62) - 1) < Value::Sym(Sym(0)));
        assert_eq!(std::mem::size_of::<Value>(), 8);
    }
}
