//! Interned runtime values. Symbols become `u32` ids, so tuples are flat arrays
//! of small `Copy` values that hash and compare cheaply.

use std::hash::BuildHasher;

use hashbrown::{DefaultHashBuilder, HashTable};

use crate::ast::Const;

/// A constant as stored in a [`Database`](crate::Database). Symbols are only
/// meaningful in the database that interned them; get one with
/// [`Database::sym`](crate::Database::sym).
///
/// Ordering comparisons (`<` etc.) put every integer before every symbol and
/// order symbols by intern id, which is arbitrary. Use them on integers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Value {
    Int(i64),
    Sym(Sym),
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
/// `names` when it needs to.
#[derive(Default)]
pub(crate) struct Interner {
    hasher: DefaultHashBuilder,
    table: HashTable<u32>,
    names: Vec<Box<str>>,
}

impl Interner {
    pub fn intern(&mut self, s: &str) -> Sym {
        let hash = self.hasher.hash_one(s);
        if let Some(&id) = self.table.find(hash, |&id| &*self.names[id as usize] == s) {
            return Sym(id);
        }
        let id = self.names.len() as u32;
        self.names.push(s.into());
        let (hasher, names) = (&self.hasher, &self.names);
        self.table
            .insert_unique(hash, id, |&id| hasher.hash_one(&*names[id as usize]));
        Sym(id)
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
            Const::Sym(s) => {
                let hash = self.hasher.hash_one(s.as_str());
                self.table
                    .find(hash, |&id| *self.names[id as usize] == **s)
                    .map(|&id| Value::Sym(Sym(id)))
            }
        }
    }

    pub fn name(&self, sym: Sym) -> &str {
        &self.names[sym.0 as usize]
    }

    pub fn decode(&self, v: Value) -> Const {
        match v {
            Value::Int(i) => Const::Int(i),
            Value::Sym(s) => Const::Sym(self.name(s).to_owned()),
        }
    }
}
