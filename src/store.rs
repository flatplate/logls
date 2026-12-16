//! Saving a [`Database`] to one file and opening it again, memory-mapped.
//!
//! An opened database is *frozen*: its rows, its symbols and an index per
//! saved mask stay in the file and are paged in by the OS as lookups touch
//! them, so they cost no heap and survive restarts. Facts added afterwards go
//! into ordinary in-memory structures on top (see [`crate::relation`]).
//!
//! The file is a header, sections of plain little arrays, and a metadata
//! block that says where each section is:
//!
//! ```text
//! header      magic, format version, metadata offset and length
//! sections    8-byte aligned arrays of u8 / u32 / u64
//! metadata    the caller's note, the symbol table, and per relation its
//!             name, arity, row count, rows, sorted row ids, and for each
//!             index mask the row ids sorted by those columns
//! ```
//!
//! Indexes are sorted permutations instead of hash tables: binary search over
//! a file needs no hashing at open time and reads a few pages per lookup.
//! Symbols get a small open-addressing table with a fixed hash, so lookups
//! by name do not need the strings in memory either.
//!
//! The file is written to a temporary name and renamed, so a reader sees
//! either the old file or the new one. It holds native-endian numbers: it is
//! a cache for this machine, not an interchange format.

use std::fs::File;
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::ops::Deref;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::Arc;

use memmap2::Mmap;

use crate::database::Database;
use crate::relation::{Frozen, Mask, Perm, Relation, RowId};
use crate::value::{FrozenStrings, Interner, Value};

const MAGIC: &[u8; 8] = b"TSLOGDB\x01";
const VERSION: u64 = 1;
const HEADER: usize = 32;

/// Plain data: every bit pattern is a valid value and there is no padding.
///
/// # Safety
/// Only for types where that holds.
pub(crate) unsafe trait Pod: Copy + 'static {}
unsafe impl Pod for u8 {}
unsafe impl Pod for u32 {}
unsafe impl Pod for u64 {}
// `Value` is a `repr(transparent)` u64.
unsafe impl Pod for Value {}

/// An array that is either in a mapped file or on the heap.
pub(crate) enum Buf<T: Pod> {
    Map {
        map: Arc<Mmap>,
        start: usize,
        len: usize,
    },
    Own(Vec<T>),
}

impl<T: Pod> Default for Buf<T> {
    fn default() -> Self {
        Buf::Own(Vec::new())
    }
}

impl<T: Pod> Deref for Buf<T> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        match self {
            // In bounds and aligned: checked by `Reader::section`.
            Buf::Map { map, start, len } => unsafe {
                std::slice::from_raw_parts(map.as_ptr().add(*start).cast::<T>(), *len)
            },
            Buf::Own(v) => v,
        }
    }
}

fn bytes<T: Pod>(s: &[T]) -> &[u8] {
    // Pod: no padding, so every byte is initialized.
    unsafe { std::slice::from_raw_parts(s.as_ptr().cast::<u8>(), std::mem::size_of_val(s)) }
}

/// A fixed string hash (FNV-1a), the same in every process.
pub(crate) fn hash_str(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in s.as_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Where a section is: byte offset and element count.
#[derive(Clone, Copy, Default)]
struct Section {
    offset: u64,
    len: u64,
}

struct Writer {
    out: BufWriter<File>,
    pos: u64,
}

impl Writer {
    fn section<T: Pod>(&mut self, parts: &[&[T]]) -> io::Result<Section> {
        let pad = self.pos.next_multiple_of(8) - self.pos;
        self.out.write_all(&[0; 8][..pad as usize])?;
        self.pos += pad;
        let offset = self.pos;
        let mut len = 0;
        for part in parts {
            self.out.write_all(bytes(part))?;
            self.pos += std::mem::size_of_val(*part) as u64;
            len += part.len() as u64;
        }
        Ok(Section { offset, len })
    }
}

/// The metadata block: u64 words and length-prefixed byte strings.
#[derive(Default)]
struct Meta(Vec<u8>);

impl Meta {
    fn u64(&mut self, x: u64) {
        self.0.extend_from_slice(&x.to_ne_bytes());
    }

    fn bytes(&mut self, b: &[u8]) {
        self.u64(b.len() as u64);
        self.0.extend_from_slice(b);
    }

    fn section(&mut self, s: Section) {
        self.u64(s.offset);
        self.u64(s.len);
    }
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("bad database file: {what}"),
    )
}

struct Reader<'a> {
    map: &'a Arc<Mmap>,
    meta: &'a [u8],
}

impl Reader<'_> {
    fn u64(&mut self) -> io::Result<u64> {
        let (word, rest) = self
            .meta
            .split_first_chunk::<8>()
            .ok_or_else(|| invalid("short metadata"))?;
        self.meta = rest;
        Ok(u64::from_ne_bytes(*word))
    }

    fn bytes(&mut self) -> io::Result<&[u8]> {
        let len = self.u64()? as usize;
        if len > self.meta.len() {
            return Err(invalid("short metadata"));
        }
        let (b, rest) = self.meta.split_at(len);
        self.meta = rest;
        Ok(b)
    }

    fn section<T: Pod>(&mut self) -> io::Result<Buf<T>> {
        let (offset, len) = (self.u64()? as usize, self.u64()? as usize);
        let size = len
            .checked_mul(std::mem::size_of::<T>())
            .and_then(|n| n.checked_add(offset))
            .ok_or_else(|| invalid("section size"))?;
        if size > self.map.len() || offset % std::mem::align_of::<T>() != 0 {
            return Err(invalid("section out of bounds"));
        }
        Ok(Buf::Map {
            map: Arc::clone(self.map),
            start: offset,
            len,
        })
    }
}

/// One sort to run while saving: the row ids of relation `rel` in the order
/// of `mask` (`None`: whole rows).
struct Job {
    rel: usize,
    mask: Option<Mask>,
}

pub(crate) fn save(db: &Database, path: &Path, note: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    let file = File::create(&tmp)?;
    let mut w = Writer {
        out: BufWriter::with_capacity(1 << 20, file),
        pos: HEADER as u64,
    };
    w.out.write_all(&[0; HEADER])?;
    let mut meta = Meta::default();
    meta.bytes(note);

    // Symbols: the strings back to back, where each starts, and a table.
    let strings = &db.interner;
    let n = strings.len();
    let mut offsets = Vec::with_capacity(n as usize + 1);
    let mut blob = Vec::new();
    offsets.push(0u64);
    for id in 0..n {
        blob.extend_from_slice(strings.name_of(id).as_bytes());
        offsets.push(blob.len() as u64);
    }
    let cap = (n as usize * 2).next_power_of_two().max(2);
    let mut table = vec![u32::MAX; cap];
    for id in 0..n {
        let mut i = hash_str(strings.name_of(id)) as usize & (cap - 1);
        while table[i] != u32::MAX {
            i = (i + 1) & (cap - 1);
        }
        table[i] = id;
    }
    meta.u64(n as u64);
    meta.section(w.section(&[&blob[..]])?);
    meta.section(w.section(&[&offsets[..]])?);
    meta.section(w.section(&[&table[..]])?);
    drop((blob, offsets, table));

    // Rows, then the sorts, run in parallel and written as they finish.
    let mut data = Vec::new();
    let mut jobs = Vec::new();
    for (rel, r) in db.relations.iter().enumerate() {
        let (frozen, tail) = r.data_parts();
        data.push(w.section(&[frozen, tail])?);
        if r.len() > 0 {
            jobs.push(Job { rel, mask: None });
            jobs.extend(r.masks().into_iter().map(|m| Job { rel, mask: Some(m) }));
        }
    }
    let mut sorted: Vec<Vec<(Option<Mask>, Section)>> = vec![Vec::new(); db.relations.len()];
    let next = AtomicUsize::new(0);
    let threads = std::thread::available_parallelism()
        .map_or(4, |n| n.get())
        .min(jobs.len().max(1));
    std::thread::scope(|scope| -> io::Result<()> {
        let (tx, rx) = mpsc::sync_channel::<(usize, Vec<RowId>)>(threads);
        for _ in 0..threads {
            let tx = tx.clone();
            let (jobs, next) = (&jobs, &next);
            scope.spawn(move || loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(job) = jobs.get(i) else { break };
                let r = &db.relations[job.rel];
                let ids = match job.mask {
                    None => r.sorted_all(),
                    Some(mask) => r.sorted_by(mask),
                };
                if tx.send((i, ids)).is_err() {
                    break;
                }
            });
        }
        drop(tx);
        for (i, ids) in rx {
            let job = &jobs[i];
            sorted[job.rel].push((job.mask, w.section(&[&ids[..]])?));
        }
        Ok(())
    })?;

    meta.u64(db.relations.len() as u64);
    for (rel, r) in db.relations.iter().enumerate() {
        meta.bytes(db.names[rel].as_bytes());
        meta.u64(r.arity() as u64);
        meta.u64(r.len() as u64);
        meta.section(data[rel]);
        let all = sorted[rel].iter().find(|(m, _)| m.is_none());
        meta.section(all.map_or(Section::default(), |&(_, s)| s));
        let perms: Vec<_> = sorted[rel]
            .iter()
            .filter_map(|&(m, s)| Some((m?, s)))
            .collect();
        meta.u64(perms.len() as u64);
        for (mask, s) in perms {
            meta.u64(mask);
            meta.section(s);
        }
    }
    let meta_at = w.section(&[&meta.0[..]])?;

    let mut file = w.out.into_inner().map_err(|e| e.into_error())?;
    file.seek(SeekFrom::Start(0))?;
    let mut header = Vec::with_capacity(HEADER);
    header.extend_from_slice(MAGIC);
    for word in [VERSION, meta_at.offset, meta_at.len] {
        header.extend_from_slice(&word.to_ne_bytes());
    }
    file.write_all(&header)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, path)
}

pub(crate) fn open(path: &Path) -> io::Result<(Database, Vec<u8>)> {
    let file = File::open(path)?;
    // The file is only ever replaced by renaming, never written in place.
    let map = Arc::new(unsafe { Mmap::map(&file)? });
    if map.len() < HEADER || &map[..8] != MAGIC {
        return Err(invalid("not a database file"));
    }
    let word =
        |i: usize| u64::from_ne_bytes(map[8 + 8 * i..16 + 8 * i].try_into().unwrap()) as usize;
    if word(0) as u64 != VERSION {
        return Err(invalid("format version"));
    }
    let (at, len) = (word(1), word(2));
    let meta = map.get(at..at.checked_add(len).ok_or_else(|| invalid("metadata"))?);
    let meta = meta.ok_or_else(|| invalid("metadata out of bounds"))?;
    let mut r = Reader { map: &map, meta };

    let note = r.bytes()?.to_vec();
    let strings = FrozenStrings {
        len: u32::try_from(r.u64()?).map_err(|_| invalid("symbol count"))?,
        blob: r.section()?,
        offsets: r.section()?,
        table: r.section()?,
    };
    if strings.offsets.len() != strings.len as usize + 1 || !strings.table.len().is_power_of_two() {
        return Err(invalid("symbol table"));
    }
    let mut db = Database {
        interner: Interner::frozen(strings),
        ..Database::default()
    };
    for _ in 0..r.u64()? {
        let name = String::from_utf8(r.bytes()?.to_vec()).map_err(|_| invalid("name"))?;
        let arity = r.u64()? as usize;
        let len = r.u64()? as usize;
        let data: Buf<Value> = r.section()?;
        let all: Buf<RowId> = r.section()?;
        if arity > 64 || data.len() != len * arity || (len > 0 && all.len() != len) {
            return Err(invalid("relation size"));
        }
        let mut perms = Vec::new();
        for _ in 0..r.u64()? {
            let mask = r.u64()?;
            let ids: Buf<RowId> = r.section()?;
            if ids.len() != len {
                return Err(invalid("index size"));
            }
            perms.push(Perm::new(mask, ids));
        }
        let frozen = Frozen {
            len: len as RowId,
            data,
            all,
            perms,
        };
        let id = db.relations.len();
        db.relations.push(Relation::from_frozen(arity, frozen));
        db.pred_ids.insert(name.clone(), id);
        db.names.push(name);
    }
    Ok((db, note))
}
