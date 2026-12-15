//! Where a query reads the pieces from.

// A prototype's own scratch files (ADR-0011 binds the engine).
#![allow(clippy::disallowed_methods)]

use std::collections::HashMap;
use std::fs::File;
use std::io::Write as _;
use std::os::unix::fs::FileExt as _;
use std::path::Path;
use std::sync::{Arc, Mutex};

use crate::piece::{Bm, Piece, masks};

/// The pieces of an index, oldest first.
pub trait Store {
    /// Number of pieces.
    fn pieces(&self) -> usize;
    /// The value codes of `pos` in `piece`, ascending.
    fn codes(&self, piece: usize, pos: usize) -> &[i64];
    /// The rows of `piece` with `code` at `pos`.
    fn bitmap(&self, piece: usize, pos: usize, code: i64) -> Option<Arc<Bm>>;
    /// The rows `piece` wrote.
    fn touched(&self, piece: usize) -> Arc<Bm>;
    /// The rows newer pieces rewrote, `None` for the newest piece.
    fn mask(&self, piece: usize) -> Option<&Bm>;
}

/// Pieces held in memory.
pub struct MemStore {
    codes: Vec<Vec<Vec<i64>>>,
    bitmaps: Vec<Vec<HashMap<i64, Arc<Bm>>>>,
    touched: Vec<Arc<Bm>>,
    masks: Vec<Option<Bm>>,
}

impl MemStore {
    /// A store of `pieces`, oldest first.
    pub fn new(pieces: Vec<Piece>) -> Self {
        let masks = masks(&pieces);
        let codes = pieces
            .iter()
            .map(|p| {
                p.positions
                    .iter()
                    .map(|v| v.keys().copied().collect())
                    .collect()
            })
            .collect();
        let touched = pieces.iter().map(|p| Arc::new(p.touched.clone())).collect();
        let bitmaps = pieces
            .into_iter()
            .map(|p| {
                p.positions
                    .into_iter()
                    .map(|v| v.into_iter().map(|(c, b)| (c, Arc::new(b))).collect())
                    .collect()
            })
            .collect();
        Self {
            codes,
            bitmaps,
            touched,
            masks,
        }
    }
}

impl Store for MemStore {
    fn pieces(&self) -> usize {
        self.touched.len()
    }
    fn codes(&self, piece: usize, pos: usize) -> &[i64] {
        &self.codes[piece][pos]
    }
    fn bitmap(&self, piece: usize, pos: usize, code: i64) -> Option<Arc<Bm>> {
        self.bitmaps[piece][pos].get(&code).cloned()
    }
    fn touched(&self, piece: usize) -> Arc<Bm> {
        self.touched[piece].clone()
    }
    fn mask(&self, piece: usize) -> Option<&Bm> {
        self.masks[piece].as_ref()
    }
}

/// One file per piece: the serialized bitmaps one after another. The directory of each file
/// (value code to offset and length) and the masks are resident; a bitmap is read and decoded
/// on first use and kept in a cache, as a block cache would keep it.
pub struct FileStore {
    files: Vec<File>,
    codes: Vec<Vec<Vec<i64>>>,
    /// `(piece, pos, code)` to offset and length; `pos == usize::MAX` is the touched set.
    directory: HashMap<(usize, usize, i64), (u64, usize)>,
    masks: Vec<Option<Bm>>,
    cache: Mutex<HashMap<(usize, usize, i64), Arc<Bm>>>,
    /// Bytes of all files.
    pub bytes: u64,
}

const TOUCHED: usize = usize::MAX;

impl FileStore {
    /// Writes `pieces` (oldest first) to `dir` and opens them.
    ///
    /// # Errors
    ///
    /// An I/O error.
    pub fn create(dir: &Path, pieces: &[Piece]) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let mut files = Vec::new();
        let mut directory = HashMap::new();
        let mut bytes = 0u64;
        for (i, piece) in pieces.iter().enumerate() {
            let path = dir.join(format!("piece-{i:04}.bm"));
            let mut file = File::create(&path)?;
            let mut offset = 0u64;
            let mut put =
                |key: (usize, usize, i64), bitmap: &Bm, file: &mut File| -> std::io::Result<()> {
                    let mut buf = Vec::with_capacity(bitmap.serialized_size());
                    bitmap.serialize_into(&mut buf)?;
                    file.write_all(&buf)?;
                    directory.insert(key, (offset, buf.len()));
                    offset += buf.len() as u64;
                    Ok(())
                };
            put((i, TOUCHED, 0), &piece.touched, &mut file)?;
            for (pos, values) in piece.positions.iter().enumerate() {
                for (code, bitmap) in values {
                    put((i, pos, *code), bitmap, &mut file)?;
                }
            }
            file.sync_all()?;
            bytes += offset;
            files.push(File::open(&path)?);
        }
        Ok(Self {
            files,
            codes: pieces
                .iter()
                .map(|p| {
                    p.positions
                        .iter()
                        .map(|v| v.keys().copied().collect())
                        .collect()
                })
                .collect(),
            directory,
            masks: masks(pieces),
            cache: Mutex::new(HashMap::new()),
            bytes,
        })
    }

    /// Empties the cache of decoded bitmaps.
    pub fn clear_cache(&self) {
        self.cache.lock().expect("cache").clear();
    }

    fn read(&self, key: (usize, usize, i64)) -> Option<Arc<Bm>> {
        if let Some(hit) = self.cache.lock().expect("cache").get(&key) {
            return Some(hit.clone());
        }
        let (offset, len) = *self.directory.get(&key)?;
        let mut buf = vec![0u8; len];
        self.files[key.0]
            .read_exact_at(&mut buf, offset)
            .expect("read a bitmap");
        let bitmap = Arc::new(Bm::deserialize_from(&buf[..]).expect("decode a bitmap"));
        self.cache
            .lock()
            .expect("cache")
            .insert(key, bitmap.clone());
        Some(bitmap)
    }
}

impl Store for FileStore {
    fn pieces(&self) -> usize {
        self.files.len()
    }
    fn codes(&self, piece: usize, pos: usize) -> &[i64] {
        &self.codes[piece][pos]
    }
    fn bitmap(&self, piece: usize, pos: usize, code: i64) -> Option<Arc<Bm>> {
        self.read((piece, pos, code))
    }
    fn touched(&self, piece: usize) -> Arc<Bm> {
        self.read((piece, TOUCHED, 0))
            .expect("every piece has a touched set")
    }
    fn mask(&self, piece: usize) -> Option<&Bm> {
        self.masks[piece].as_ref()
    }
}
