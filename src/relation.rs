//! An append-only set of tuples with hash indexes on column subsets.
//!
//! Rows are never removed or reordered, so a row id doubles as a timestamp:
//! semi-naive evaluation describes "facts from the last round" as a range of
//! row ids instead of keeping a separate delta relation. Index buckets list row
//! ids in ascending order, so restricting a lookup to a range is two binary
//! searches.
//!
//! Tuples are stored once, in `data`. The dedup table and the indexes hold only
//! row ids and hash the stored rows when they need to.

use std::hash::{BuildHasher, Hash, Hasher};
use std::ops::Range;

use hashbrown::{DefaultHashBuilder, HashTable};

use crate::store::Buf;
use crate::value::Value;

pub(crate) type RowId = u32;

/// Bit `i` set means column `i` takes part in the lookup key.
pub(crate) type Mask = u64;

pub(crate) struct Relation {
    arity: usize,
    /// Rows `0..frozen.len`, from a database file (empty otherwise).
    frozen: Frozen,
    /// The rows added on top, row-major: row `frozen.len + i` is
    /// `data[i * arity..(i + 1) * arity]`. The dedup table and the indexes
    /// below cover only these rows and hold ids relative to `frozen.len`.
    data: Vec<Value>,
    hasher: DefaultHashBuilder,
    /// Every added row, keyed by the whole tuple. Dedups inserts and answers
    /// lookups that bind every column.
    rows: HashTable<RowId>,
    /// Indexes on proper, non-empty column subsets, built on request.
    indexes: Vec<Index>,
    /// Masks to write an index for when saving, without building one.
    planned: Vec<Mask>,
}

/// Rows that never change, usually in a mapped file (see `store`). Instead of
/// hash tables, lookups binary-search row ids sorted by the columns asked
/// for: `all` by whole rows, each [`Perm`] by its mask's columns (ties in row
/// order, so each group's ids ascend).
#[derive(Default)]
pub(crate) struct Frozen {
    pub len: RowId,
    pub data: Buf<Value>,
    pub all: Buf<RowId>,
    pub perms: Vec<Perm>,
}

pub(crate) struct Perm {
    mask: Mask,
    cols: Vec<usize>,
    ids: Buf<RowId>,
}

impl Perm {
    pub fn new(mask: Mask, ids: Buf<RowId>) -> Self {
        Perm {
            mask,
            cols: (0..64).filter(|&c| mask >> c & 1 == 1).collect(),
            ids,
        }
    }
}

impl Frozen {
    fn row(&self, arity: usize, id: RowId) -> &[Value] {
        row_of(&self.data, arity, id)
    }

    fn find(&self, arity: usize, tuple: &[Value]) -> Option<RowId> {
        let ids = &self.all[..];
        let i = ids.partition_point(|&id| self.row(arity, id) < tuple);
        let id = *ids.get(i)?;
        (self.row(arity, id) == tuple).then_some(id)
    }

    /// The rows whose `perm` columns equal `key`, ascending.
    fn group<'a>(&self, arity: usize, perm: &'a Perm, key: &[Value]) -> &'a [RowId] {
        let cmp = |id: RowId| {
            let row = self.row(arity, id);
            perm.cols.iter().map(|&c| row[c]).cmp(key.iter().copied())
        };
        let ids = &perm.ids[..];
        let rest = &ids[ids.partition_point(|&id| cmp(id).is_lt())..];
        // Groups are mostly small: gallop to the end instead of a second
        // search over the whole array.
        let (mut n, mut step) = (0, 1);
        while n + step <= rest.len() && cmp(rest[n + step - 1]).is_eq() {
            n += step;
            step *= 2;
        }
        let end = (n + step).min(rest.len());
        let n = n + rest[n..end].partition_point(|&id| cmp(id).is_eq());
        &rest[..n]
    }
}

struct Index {
    mask: Mask,
    cols: Vec<usize>,
    /// Group ids, keyed by the projection of the group's rows onto `cols`.
    groups: HashTable<u32>,
    /// Hash of each group's key, so growing `groups` needs no row reads.
    hashes: Vec<u64>,
    /// Rows of each group, ascending.
    members: Vec<Members>,
    /// Rows of the multi-row groups present when the index was built, each
    /// group's contiguous: one allocation instead of one per group.
    arena: Vec<RowId>,
}

/// The rows of one index group.
enum Members {
    /// A single row, inline: most groups of an index on an id column.
    One([RowId; 1]),
    /// `len` rows at `start` in the index's arena.
    Arena { start: u32, len: u32 },
    /// Groups that grew after the index was built.
    Many(Vec<RowId>),
}

impl Members {
    fn rows<'a>(&'a self, arena: &'a [RowId]) -> &'a [RowId] {
        match self {
            Members::One(id) => id,
            Members::Arena { start, len } => &arena[*start as usize..(*start + *len) as usize],
            Members::Many(ids) => ids,
        }
    }

    fn first(&self, arena: &[RowId]) -> RowId {
        self.rows(arena)[0]
    }

    fn push(&mut self, arena: &[RowId], id: RowId) {
        match self {
            Members::Many(ids) => ids.push(id),
            _ => {
                let mut ids = self.rows(arena).to_vec();
                ids.push(id);
                *self = Members::Many(ids);
            }
        }
    }
}

fn row_of(data: &[Value], arity: usize, id: RowId) -> &[Value] {
    let start = id as usize * arity;
    &data[start..start + arity]
}

fn hash_values<'a>(hasher: &DefaultHashBuilder, values: impl Iterator<Item = &'a Value>) -> u64 {
    let mut h = hasher.build_hasher();
    for v in values {
        v.hash(&mut h);
    }
    h.finish()
}

impl Index {
    /// The group of row `id`, creating it (with `id` as its one row) if new.
    fn group_of(
        &mut self,
        data: &[Value],
        arity: usize,
        hasher: &DefaultHashBuilder,
        id: RowId,
    ) -> (u32, bool) {
        let Index {
            cols,
            groups,
            hashes,
            members,
            arena,
            ..
        } = self;
        let row = row_of(data, arity, id);
        let hash = hash_values(hasher, cols.iter().map(|&c| &row[c]));
        let same_key = |&g: &u32| {
            let first = row_of(data, arity, members[g as usize].first(arena));
            cols.iter().all(|&c| first[c] == row[c])
        };
        if let Some(&g) = groups.find(hash, same_key) {
            return (g, false);
        }
        members.push(Members::One([id]));
        hashes.push(hash);
        let g = members.len() as u32 - 1;
        groups.insert_unique(hash, g, |&g| hashes[g as usize]);
        (g, true)
    }

    /// Add a row inserted after the index was built.
    /// Undo `add` for the newest row `id` (rows must be removed newest
    /// first, while their data is still there). A group's members are in row
    /// order, so `id` is the last one; a group it emptied is the newest group.
    fn remove_newest(
        &mut self,
        data: &[Value],
        arity: usize,
        hasher: &DefaultHashBuilder,
        id: RowId,
    ) {
        let (g, _) = self.group_of(data, arity, hasher, id);
        let members = &mut self.members[g as usize];
        let empty = match members {
            Members::One(_) => true,
            Members::Arena { len, .. } => {
                *len -= 1;
                *len == 0
            }
            Members::Many(ids) => {
                debug_assert_eq!(ids.last(), Some(&id));
                ids.pop();
                ids.is_empty()
            }
        };
        if empty {
            debug_assert_eq!(g as usize, self.members.len() - 1);
            let hash = self.hashes[g as usize];
            if let Ok(entry) = self.groups.find_entry(hash, |&x| x == g) {
                entry.remove();
            }
            self.members.pop();
            self.hashes.pop();
        }
    }

    fn add(&mut self, data: &[Value], arity: usize, hasher: &DefaultHashBuilder, id: RowId) {
        let (g, new) = self.group_of(data, arity, hasher, id);
        if !new {
            self.members[g as usize].push(&self.arena, id);
        }
    }

    /// Build over rows `0..len` in two passes: find each row's group, then
    /// lay the multi-row groups out in the arena.
    fn build(&mut self, data: &[Value], arity: usize, hasher: &DefaultHashBuilder, len: RowId) {
        let mut group = Vec::with_capacity(len as usize);
        let mut count: Vec<u32> = Vec::new();
        // Size the table once, from the share of distinct keys in a sample.
        let sample = len.min(4096);
        for id in 0..len {
            if id == sample && sample > 0 {
                let expected = len as usize * self.members.len() / sample as usize;
                let hashes = &self.hashes;
                self.groups.reserve(expected, |&g| hashes[g as usize]);
                self.hashes.reserve(expected);
                self.members.reserve(expected);
                count.reserve(expected);
            }
            let (g, new) = self.group_of(data, arity, hasher, id);
            if new {
                count.push(1);
            } else {
                count[g as usize] += 1;
            }
            group.push(g);
        }
        let mut next = 0u32;
        for (members, &n) in self.members.iter_mut().zip(&count) {
            if n > 1 {
                *members = Members::Arena {
                    start: next,
                    len: 0,
                };
                next += n;
            }
        }
        self.arena = vec![0; next as usize];
        for (id, &g) in group.iter().enumerate() {
            if let Members::Arena { start, len } = &mut self.members[g as usize] {
                self.arena[(*start + *len) as usize] = id as RowId;
                *len += 1;
            }
        }
    }
}

impl Relation {
    pub fn new(arity: usize) -> Self {
        Self::from_frozen(arity, Frozen::default())
    }

    pub fn from_frozen(arity: usize, frozen: Frozen) -> Self {
        assert!(arity <= 64);
        Relation {
            arity,
            frozen,
            data: Vec::new(),
            hasher: DefaultHashBuilder::default(),
            rows: HashTable::new(),
            indexes: Vec::new(),
            planned: Vec::new(),
        }
    }

    pub fn arity(&self) -> usize {
        self.arity
    }

    pub fn len(&self) -> RowId {
        self.frozen.len + self.rows.len() as RowId
    }

    pub fn row(&self, id: RowId) -> &[Value] {
        match id.checked_sub(self.frozen.len) {
            None => self.frozen.row(self.arity, id),
            Some(i) => row_of(&self.data, self.arity, i),
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = &[Value]> {
        (0..self.len()).map(|id| self.row(id))
    }

    /// The row data, frozen part then added part.
    pub fn data_parts(&self) -> (&[Value], &[Value]) {
        (&self.frozen.data, &self.data)
    }

    /// The masks that have an index.
    pub fn masks(&self) -> Vec<Mask> {
        let mut masks: Vec<Mask> = self.frozen.perms.iter().map(|p| p.mask).collect();
        masks.extend(self.indexes.iter().map(|i| i.mask));
        masks.extend(&self.planned);
        masks.sort_unstable();
        masks.dedup();
        masks
    }

    /// All row ids, ordered by whole rows.
    pub fn sorted_all(&self) -> Vec<RowId> {
        let mut added: Vec<RowId> = (self.frozen.len..self.len()).collect();
        added.sort_unstable_by(|&a, &b| self.row(a).cmp(self.row(b)));
        merge(&self.frozen.all, added, |a, b| self.row(a).cmp(self.row(b)))
    }

    /// All row ids, ordered by the `mask` columns, ties in row order.
    pub fn sorted_by(&self, mask: Mask) -> Vec<RowId> {
        let cols: Vec<usize> = (0..self.arity).filter(|&c| mask >> c & 1 == 1).collect();
        let key = |id: RowId| {
            let row = self.row(id);
            cols.iter().map(move |&c| row[c])
        };
        let cmp = |a: RowId, b: RowId| key(a).cmp(key(b)).then(a.cmp(&b));
        let (frozen, start) = match self.frozen.perms.iter().find(|p| p.mask == mask) {
            Some(perm) => (&perm.ids[..], self.frozen.len),
            None => (&[][..], 0),
        };
        let added = sort_ids(start..self.len(), &cols, |id| self.row(id));
        merge(frozen, added, cmp)
    }

    fn find(&self, tuple: &[Value]) -> Option<RowId> {
        if let Some(id) = self.frozen.find(self.arity, tuple) {
            return Some(id);
        }
        let hash = hash_values(&self.hasher, tuple.iter());
        let local = self
            .rows
            .find(hash, |&id| row_of(&self.data, self.arity, id) == tuple)?;
        Some(self.frozen.len + local)
    }

    pub fn contains(&self, tuple: &[Value]) -> bool {
        self.find(tuple).is_some()
    }

    /// Drop the rows from `len` on (never frozen ones). Indexes are dropped
    /// too if most rows go (they are rebuilt on demand); relations that did
    /// not grow keep theirs.
    pub fn truncate(&mut self, len: RowId) {
        if len >= self.len() {
            return;
        }
        let base = self.frozen.len;
        assert!(len >= base, "cannot truncate frozen rows");
        let (len, old) = (len - base, self.len() - base);
        for id in len..old {
            let hash = hash_values(&self.hasher, row_of(&self.data, self.arity, id).iter());
            if let Ok(entry) = self.rows.find_entry(hash, |&r| r == id) {
                entry.remove();
            }
        }
        // Few rows go (an edited file's facts): take them out of each index,
        // newest first. Many: rebuilding when needed is cheaper.
        if (old - len) * 2 < old {
            for index in &mut self.indexes {
                for id in (len..old).rev() {
                    index.remove_newest(&self.data, self.arity, &self.hasher, id);
                }
            }
        } else {
            let masks: Vec<Mask> = self.indexes.drain(..).map(|i| i.mask).collect();
            // Frozen relations answer through both parts, so their added
            // part must stay indexed.
            if base > 0 {
                self.data.truncate(len as usize * self.arity);
                for mask in masks {
                    self.ensure_index(mask);
                }
                return;
            }
        }
        self.data.truncate(len as usize * self.arity);
    }

    /// Returns `false` if the tuple was already present.
    pub fn insert(&mut self, tuple: &[Value]) -> bool {
        assert_eq!(tuple.len(), self.arity, "tuple has the wrong arity");
        if self.contains(tuple) {
            return false;
        }
        self.push(tuple);
        true
    }

    /// Add a tuple the caller knows is new, without looking for it first.
    pub fn insert_new(&mut self, tuple: &[Value]) {
        assert_eq!(tuple.len(), self.arity, "tuple has the wrong arity");
        debug_assert!(!self.contains(tuple), "insert_new of a present tuple");
        self.push(tuple);
    }

    /// Make room for `additional` more rows, so a bulk load does not grow
    /// the tables step by step.
    pub fn reserve(&mut self, additional: usize) {
        self.data.reserve(additional * self.arity);
        let Relation {
            arity,
            data,
            hasher,
            rows,
            ..
        } = self;
        rows.reserve(additional, |&id| {
            hash_values(hasher, row_of(data, *arity, id).iter())
        });
    }

    fn push(&mut self, tuple: &[Value]) {
        let id = self.rows.len() as RowId;
        self.data.extend_from_slice(tuple);
        let Relation {
            arity,
            data,
            hasher,
            rows,
            indexes,
            ..
        } = self;
        let hash = hash_values(hasher, tuple.iter());
        rows.insert_unique(hash, id, |&id| {
            hash_values(hasher, row_of(data, *arity, id).iter())
        });
        for index in indexes {
            index.add(data, *arity, hasher, id);
        }
    }

    fn full_mask(&self) -> Mask {
        if self.arity == 64 {
            Mask::MAX
        } else {
            (1 << self.arity) - 1
        }
    }

    /// Note `mask` for `masks`, to save an index for it.
    pub fn plan_index(&mut self, mask: Mask) {
        if mask != 0 && mask != self.full_mask() && !self.planned.contains(&mask) {
            self.planned.push(mask);
        }
    }

    /// Make `select` with this mask fast. Must be called before `select` uses
    /// the mask; afterwards `insert` keeps the index up to date.
    pub fn ensure_index(&mut self, mask: Mask) {
        if mask == 0 || mask == self.full_mask() || self.indexes.iter().any(|i| i.mask == mask) {
            return;
        }
        let t = std::time::Instant::now();
        let base = self.frozen.len;
        if base > 0 && !self.frozen.perms.iter().any(|p| p.mask == mask) {
            let cols: Vec<usize> = (0..self.arity).filter(|&c| mask >> c & 1 == 1).collect();
            let ids = sort_ids(0..base, &cols, |id| self.frozen.row(self.arity, id));
            self.frozen.perms.push(Perm::new(mask, Buf::Own(ids)));
        }
        let mut index = Index {
            mask,
            cols: (0..self.arity).filter(|&c| mask >> c & 1 == 1).collect(),
            groups: HashTable::new(),
            hashes: Vec::new(),
            members: Vec::new(),
            arena: Vec::new(),
        };
        index.build(
            &self.data,
            self.arity,
            &self.hasher,
            self.rows.len() as RowId,
        );
        if std::env::var_os("TSLOG_PROFILE").is_some() && self.len() > 100_000 {
            eprintln!(
                "  index {:?} on {} rows ({} groups): {:.2?}",
                index.cols,
                self.len(),
                index.members.len(),
                t.elapsed()
            );
        }
        self.indexes.push(index);
    }

    /// Row ids in `range` whose `mask` columns equal `key`. `key` holds the
    /// masked columns in ascending column order.
    pub fn select(&self, mask: Mask, key: &[Value], range: Range<RowId>) -> Rows<'_> {
        const NONE: Rows<'static> = Rows::Range(0..0);
        if range.is_empty() {
            return NONE;
        }
        if mask == 0 {
            return Rows::Range(range);
        }
        if mask == self.full_mask() {
            return match self.find(key) {
                Some(id) if range.contains(&id) => Rows::Range(id..id + 1),
                _ => NONE,
            };
        }
        let base = self.frozen.len;
        let in_range = |ids: &'_ [RowId], offset: RowId| {
            let lo = ids.partition_point(|&id| id + offset < range.start);
            let hi = ids.partition_point(|&id| id + offset < range.end);
            (lo, hi)
        };
        let mut frozen: &[RowId] = &[];
        if range.start < base {
            let perm = self.frozen.perms.iter().find(|p| p.mask == mask);
            let group = self.frozen.group(
                self.arity,
                perm.expect("index was not built before select"),
                key,
            );
            let (lo, hi) = in_range(group, 0);
            frozen = &group[lo..hi];
        }
        let mut added: &[RowId] = &[];
        if range.end > base {
            let index = self
                .indexes
                .iter()
                .find(|i| i.mask == mask)
                .expect("index was not built before select");
            let hash = hash_values(&self.hasher, key.iter());
            let found = index.groups.find(hash, |&g| {
                let first = row_of(
                    &self.data,
                    self.arity,
                    index.members[g as usize].first(&index.arena),
                );
                index.cols.iter().zip(key).all(|(&c, k)| first[c] == *k)
            });
            if let Some(&g) = found {
                let ids = index.members[g as usize].rows(&index.arena);
                let (lo, hi) = in_range(ids, base);
                added = &ids[lo..hi];
            }
        }
        Rows::Ids {
            frozen: frozen.iter(),
            added: added.iter(),
            base,
        }
    }
}

/// `ids` ordered by the columns `cols` of their rows, ties in id order.
/// One- and two-column keys (most indexes) are sorted as plain tuples,
/// which reads each row once instead of once per comparison.
fn sort_ids<'a>(
    ids: Range<RowId>,
    cols: &[usize],
    row: impl Fn(RowId) -> &'a [Value],
) -> Vec<RowId> {
    match *cols {
        [a] => {
            let mut keyed: Vec<(Value, RowId)> = ids.map(|id| (row(id)[a], id)).collect();
            keyed.sort_unstable();
            keyed.into_iter().map(|(_, id)| id).collect()
        }
        [a, b] => {
            let mut keyed: Vec<(Value, Value, RowId)> = ids
                .map(|id| {
                    let r = row(id);
                    (r[a], r[b], id)
                })
                .collect();
            keyed.sort_unstable();
            keyed.into_iter().map(|(_, _, id)| id).collect()
        }
        _ => {
            let mut ids: Vec<RowId> = ids.collect();
            // Stable, and `ids` start in order: ties stay in id order.
            ids.sort_by(|&x, &y| {
                let (x, y) = (row(x), row(y));
                cols.iter().map(|&c| x[c]).cmp(cols.iter().map(|&c| y[c]))
            });
            ids
        }
    }
}

/// Merge two id lists sorted by `cmp`.
fn merge(
    a: &[RowId],
    b: Vec<RowId>,
    cmp: impl Fn(RowId, RowId) -> std::cmp::Ordering,
) -> Vec<RowId> {
    if a.is_empty() {
        return b;
    }
    let mut out = Vec::with_capacity(a.len() + b.len());
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if cmp(b[j], a[i]).is_lt() {
            out.push(b[j]);
            j += 1;
        } else {
            out.push(a[i]);
            i += 1;
        }
    }
    out.extend_from_slice(&a[i..]);
    out.extend_from_slice(&b[j..]);
    out
}

pub(crate) enum Rows<'a> {
    Range(Range<RowId>),
    /// Frozen row ids, then added ones (relative to `base`).
    Ids {
        frozen: std::slice::Iter<'a, RowId>,
        added: std::slice::Iter<'a, RowId>,
        base: RowId,
    },
}

impl Iterator for Rows<'_> {
    type Item = RowId;

    fn next(&mut self) -> Option<RowId> {
        match self {
            Rows::Range(r) => r.next(),
            Rows::Ids {
                frozen,
                added,
                base,
            } => match frozen.next() {
                Some(&id) => Some(id),
                None => added.next().map(|&id| id + *base),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(xs: &[i64]) -> Vec<Value> {
        xs.iter().map(|&x| Value::Int(x)).collect()
    }

    #[test]
    fn indexes_follow_inserts_and_respect_ranges() {
        let mut r = Relation::new(2);
        assert!(r.insert(&t(&[1, 2])));
        assert!(!r.insert(&t(&[1, 2])));
        r.insert(&t(&[1, 3]));
        r.ensure_index(0b01);
        r.insert(&t(&[2, 3]));
        r.insert(&t(&[1, 4]));

        let firsts = |range| r.select(0b01, &t(&[1]), range).collect::<Vec<_>>();
        assert_eq!(firsts(0..4), vec![0, 1, 3]);
        assert_eq!(firsts(1..3), vec![1]);
        assert_eq!(r.select(0b01, &t(&[9]), 0..4).count(), 0);
        assert_eq!(
            r.select(0b11, &t(&[2, 3]), 0..4).collect::<Vec<_>>(),
            vec![2]
        );
        assert_eq!(r.select(0b11, &t(&[2, 3]), 0..2).count(), 0);
        assert_eq!(r.select(0, &[], 1..3).collect::<Vec<_>>(), vec![1, 2]);
    }

    #[test]
    fn truncate_keeps_indexes_consistent() {
        // Rows in the built arena, added afterwards, new groups and old ones.
        let mut seed = 7u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % 50) as i64
        };
        let rows: Vec<Vec<Value>> = (0..400).map(|_| t(&[next(), next()])).collect();
        for (built, cut) in [(300, 250), (100, 350), (400, 399), (200, 0)] {
            let mut r = Relation::new(2);
            for row in &rows[..built] {
                r.insert(row);
            }
            r.ensure_index(0b01);
            r.ensure_index(0b10);
            for row in &rows[built..] {
                r.insert(row);
            }
            let keep = r
                .find(&rows[cut.min(rows.len() - 1)])
                .map_or(r.len(), |id| id.max(1));
            r.truncate(keep);
            let mut fresh = Relation::new(2);
            for row in r.iter().map(<[Value]>::to_vec).collect::<Vec<_>>() {
                fresh.insert(&row);
            }
            for mask in [0b01, 0b10] {
                fresh.ensure_index(mask);
                r.ensure_index(mask); // rebuilt if truncating cleared it
                for k in 0..50 {
                    let a: Vec<RowId> = r.select(mask, &t(&[k]), 0..r.len()).collect();
                    let b: Vec<RowId> = fresh.select(mask, &t(&[k]), 0..fresh.len()).collect();
                    assert_eq!(a, b, "mask {mask:b} key {k} after truncating to {keep}");
                }
            }
            // And it keeps working after more inserts.
            for row in &rows {
                r.insert(row);
            }
            assert!(rows.iter().all(|row| r.contains(row)));
        }
    }

    #[test]
    fn many_rows_survive_rehashing() {
        let mut r = Relation::new(2);
        r.ensure_index(0b10);
        for i in 0..10_000 {
            r.insert(&t(&[i, i % 7]));
        }
        assert_eq!(r.len(), 10_000);
        assert!(r.contains(&t(&[9_999, 9_999 % 7])));
        assert_eq!(r.select(0b10, &t(&[3]), 0..r.len()).count(), 1_429);
    }

    #[test]
    fn nullary_relation() {
        let mut r = Relation::new(0);
        assert_eq!(r.len(), 0);
        assert!(r.insert(&[]));
        assert!(!r.insert(&[]));
        assert_eq!(r.select(0, &[], 0..1).count(), 1);
    }
}
