//! Exhaustive semantic verification for full-text `.seg` files.

use rizzdb_core::{MemoryClass, Result};

use super::reader::{FtsSegmentReader, RawPositionsIter, RawPositionsSource};
use super::{FtsAllRef, FtsDictEntry, FtsTitleRef, corrupted};
use crate::fts::automaton::BlockBloom;
use crate::segment::fulltext::{DocLenBlock, PostingList64, WAND_BLOCK_SHIFT};

impl FtsSegmentReader {
    /// Streams and verifies every doc-length block, dictionary block, posting list, and position
    /// list in this full-text segment without populating `SegmentCache`, returning the verified
    /// segment byte length.
    ///
    /// # Errors
    ///
    /// `Error::StorageCorrupted` or `Error::Io` on any framing, checksum, or decode failure.
    pub fn verify_all_blocks(&self) -> Result<u64> {
        self.verify_all_blocks_cancellable(&|| Ok(()))
    }

    /// Like [`Self::verify_all_blocks`], polling `check_cancel` before each block and term entry.
    ///
    /// Validates every acceleration structure and cross-block invariant under
    /// `MemoryClass::MaintenanceRecovery`:
    /// - `doc_len_dir`: exact `count`, `dense` flag, per-128-doc `sub_min_dl`, block `min_dl`,
    ///   `meta.global_min_dl`, and base `doc_count_delta` / `total_doc_len_delta`.
    /// - `dict_dir`: strict cross-block term ordering, exact recomputed `BlockBloom`, `vocab_size`,
    ///   `FtsAllRef` / `FtsTitleRef` `df` & `max_tf` (`>= 1`), 1:1 `positions` <-> `all` posting
    ///   parity, `title.bm ⊆ all.bm`, and `title.tf(d) <= all.tf(d)`.
    ///
    /// # Errors
    ///
    /// `Error::Cancelled`, `Error::StorageCorrupted`, `Error::MemoryBudgetExceeded`, or `Error::Io`.
    pub fn verify_all_blocks_cancellable(
        &self,
        check_cancel: &dyn Fn() -> Result<()>,
    ) -> Result<u64> {
        self.verify_doc_len_dir(check_cancel)?;
        self.verify_dict_dir(check_cancel)?;
        Ok(self.file_ref.len)
    }

    fn verify_doc_len_dir(&self, check_cancel: &dyn Fn() -> Result<()>) -> Result<()> {
        let mut recomputed_global_min_dl: u16 = 0;
        let mut total_docs: u64 = 0;
        let mut total_dl_sum: u64 = 0;
        for (idx, d) in self.meta.doc_len_dir.iter().enumerate() {
            check_cancel()?;
            let blk = self.read_doc_len_block_uncached_in(idx, MemoryClass::MaintenanceRecovery)?;
            if blk.len() != d.count as usize {
                return Err(corrupted(
                    &self.file_name,
                    format!(
                        "fts doc_len block {idx} len {} != directory count {}",
                        blk.len(),
                        d.count
                    ),
                ));
            }
            let is_dense = matches!(blk, DocLenBlock::Dense { .. });
            if is_dense != d.dense {
                return Err(corrupted(
                    &self.file_name,
                    format!(
                        "fts doc_len block {idx} dense={is_dense} != directory dense={}",
                        d.dense
                    ),
                ));
            }
            let lengths = self.verify_doc_len_sub_blocks(idx, &blk)?;
            let block_min_dl = lengths
                .iter()
                .copied()
                .filter(|&dl| dl > 0)
                .min()
                .unwrap_or(0);
            if block_min_dl != d.min_dl {
                return Err(corrupted(
                    &self.file_name,
                    format!(
                        "fts doc_len block {idx} min_dl {} != directory min_dl {}",
                        block_min_dl, d.min_dl
                    ),
                ));
            }
            if block_min_dl > 0
                && (recomputed_global_min_dl == 0 || block_min_dl < recomputed_global_min_dl)
            {
                recomputed_global_min_dl = block_min_dl;
            }
            total_docs = total_docs.saturating_add(lengths.len() as u64);
            for &dl in lengths {
                total_dl_sum = total_dl_sum.saturating_add(u64::from(dl));
            }
        }
        if recomputed_global_min_dl != self.meta.global_min_dl {
            return Err(corrupted(
                &self.file_name,
                format!(
                    "fts global_min_dl {} != recomputed {recomputed_global_min_dl}",
                    self.meta.global_min_dl
                ),
            ));
        }
        if self.meta.is_base {
            if i64::try_from(total_docs).ok() != Some(self.meta.doc_count_delta) {
                return Err(corrupted(
                    &self.file_name,
                    format!(
                        "fts base doc_count_delta {} != scanned doc count {total_docs}",
                        self.meta.doc_count_delta
                    ),
                ));
            }
            if i64::try_from(total_dl_sum).ok() != Some(self.meta.total_doc_len_delta) {
                return Err(corrupted(
                    &self.file_name,
                    format!(
                        "fts base total_doc_len_delta {} != scanned doc len sum {total_dl_sum}",
                        self.meta.total_doc_len_delta
                    ),
                ));
            }
        }
        Ok(())
    }

    fn verify_doc_len_sub_blocks<'a>(&self, idx: usize, blk: &'a DocLenBlock) -> Result<&'a [u16]> {
        match blk {
            DocLenBlock::Dense {
                lengths,
                sub_min_dl,
                ..
            } => {
                for (sub_i, chunk) in lengths.chunks(1 << WAND_BLOCK_SHIFT).enumerate() {
                    let want = chunk.iter().copied().filter(|&v| v > 0).min().unwrap_or(0);
                    if sub_min_dl[sub_i] != want {
                        return Err(corrupted(
                            &self.file_name,
                            format!(
                                "fts doc_len block {idx} sub_min_dl[{sub_i}]={} != recomputed {want}",
                                sub_min_dl[sub_i]
                            ),
                        ));
                    }
                }
                Ok(lengths)
            }
            DocLenBlock::Sparse { lengths, .. } => Ok(lengths),
        }
    }

    fn verify_dict_dir(&self, check_cancel: &dyn Fn() -> Result<()>) -> Result<()> {
        let mut prev_block_last_term: Option<String> = None;
        let mut vocab_count: u64 = 0;
        for (bidx, dref) in self.meta.dict_dir.iter().enumerate() {
            check_cancel()?;
            let entries =
                self.read_dict_block_uncached_in(bidx, MemoryClass::MaintenanceRecovery)?;
            if let Some(prev) = prev_block_last_term.as_deref()
                && entries[0].term.as_ref() <= prev
            {
                return Err(corrupted(
                    &self.file_name,
                    format!(
                        "fts dict block {bidx} first_term {:?} not strictly after previous block last term {prev:?}",
                        entries[0].term
                    ),
                ));
            }
            let mut recomputed_bloom = BlockBloom::default();
            for e in &entries {
                recomputed_bloom.insert_bytes(e.term.as_bytes());
            }
            if recomputed_bloom.0 != dref.bloom.0 {
                return Err(corrupted(
                    &self.file_name,
                    format!("fts dict block {bidx} bloom filter differs from directory"),
                ));
            }
            prev_block_last_term = Some(
                entries
                    .last()
                    .expect("non-empty dict block")
                    .term
                    .to_string(),
            );
            vocab_count = vocab_count.saturating_add(entries.len() as u64);

            for entry in entries {
                check_cancel()?;
                self.verify_dict_entry(&entry)?;
            }
        }
        if vocab_count != self.meta.vocab_size {
            return Err(corrupted(
                &self.file_name,
                format!(
                    "fts vocab_size {} != scanned terms {vocab_count}",
                    self.meta.vocab_size
                ),
            ));
        }
        Ok(())
    }

    fn verify_dict_entry(&self, entry: &FtsDictEntry) -> Result<()> {
        let all_posting =
            self.read_all_posting_uncached_in(entry.all, MemoryClass::MaintenanceRecovery)?;
        if let FtsAllRef::Range { df, max_tf, .. } = entry.all {
            if df == 0 || all_posting.bm.len() != df {
                return Err(corrupted(
                    &self.file_name,
                    format!(
                        "fts term {:?} all posting df {} != directory df {df}",
                        entry.term,
                        all_posting.bm.len()
                    ),
                ));
            }
            if max_tf == 0 || all_posting.max_tf != max_tf {
                return Err(corrupted(
                    &self.file_name,
                    format!(
                        "fts term {:?} all posting max_tf {} != directory max_tf {max_tf}",
                        entry.term, all_posting.max_tf
                    ),
                ));
            }
        }
        if let RawPositionsSource::Blob { file_name, raw } =
            self.read_positions_raw_uncached_in(entry.all, MemoryClass::MaintenanceRecovery)?
        {
            RawPositionsIter::verify_blob(&file_name, &raw)?
                .verify_against_posting(&all_posting)?;
        }
        if let Some(title_ref) = entry.title {
            self.verify_title_posting(&entry.term, title_ref, &all_posting)?;
        }
        Ok(())
    }

    fn verify_title_posting(
        &self,
        term: &str,
        title_ref: FtsTitleRef,
        all_posting: &PostingList64,
    ) -> Result<()> {
        let title_posting = self.read_title_posting_uncached_in(
            title_ref,
            all_posting,
            MemoryClass::MaintenanceRecovery,
        )?;
        if let FtsTitleRef::Range { df, max_tf, .. } = title_ref {
            if df == 0 || title_posting.bm.len() != df {
                return Err(corrupted(
                    &self.file_name,
                    format!(
                        "fts term {term:?} title posting df {} != directory df {df}",
                        title_posting.bm.len()
                    ),
                ));
            }
            if max_tf == 0 || title_posting.max_tf != max_tf {
                return Err(corrupted(
                    &self.file_name,
                    format!(
                        "fts term {term:?} title posting max_tf {} != directory max_tf {max_tf}",
                        title_posting.max_tf
                    ),
                ));
            }
        }
        if title_posting.bm.and_len_candidates(&all_posting.bm) != title_posting.bm.len() {
            return Err(corrupted(
                &self.file_name,
                format!(
                    "fts term {term:?} title posting bitmap is not a subset of all posting bitmap"
                ),
            ));
        }
        for &(doc_id, tf_title) in title_posting.extra_tf.iter() {
            let tf_all = all_posting.tf_present(doc_id);
            if tf_title > tf_all {
                return Err(corrupted(
                    &self.file_name,
                    format!(
                        "fts term {term:?} doc {doc_id} title tf {tf_title} exceeds all tf {tf_all}"
                    ),
                ));
            }
        }
        Ok(())
    }
}
