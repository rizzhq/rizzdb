//! Fast deterministic replay of the committed `fuzz/corpus/lsm_run/` seeds directly against
//! `rizzdb-lsm` chunk, compression, filter, and block decoders.

#![allow(clippy::unwrap_used, clippy::disallowed_methods)]

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use rizzdb_core::DataType;
use rizzdb_lsm::colblock::ColumnSpec;
use rizzdb_lsm::encoding::{Encoding, ValueChunk};
use rizzdb_lsm::fsst::FsstTable;
use rizzdb_lsm::lz4::decompress_block;
use rizzdb_lsm::{Block, BloomFilter, RunProps, Tree};

fn spec_from_code(code: u8) -> ColumnSpec {
    let nullable = (code & 0x80) != 0;
    let data_type = match code & 0x07 {
        0 => DataType::Int64,
        1 => DataType::Float64,
        2 => DataType::Bool,
        3 => DataType::Text,
        4 => DataType::Json,
        5 => DataType::Bytes,
        6 => DataType::decimal(10, 2).unwrap(),
        _ => DataType::from_sql_name("TIMESTAMP").unwrap(),
    };
    ColumnSpec {
        data_type,
        nullable,
    }
}

#[test]
fn committed_lsm_run_corpus_covers_all_eleven_value_chunk_encodings() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fuzz/corpus/lsm_run");
    let mut seen = BTreeSet::new();
    let mut files = 0usize;
    for entry in std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("missing committed corpus {}: {e}", dir.display()))
    {
        let entry = entry.unwrap();
        if !entry.file_type().unwrap().is_file() {
            continue;
        }
        files += 1;
        let bytes = std::fs::read(entry.path()).unwrap();
        if bytes.starts_with(b"VC") && bytes.len() >= 5 {
            let spec = spec_from_code(bytes[2]);
            let puts = u16::from_le_bytes([bytes[3], bytes[4]]) as u32;
            let raw: Arc<[u8]> = Arc::from(&bytes[5..]);
            let chunk = ValueChunk::full(raw, spec, puts).unwrap();
            assert_eq!(chunk.decode_all_column().unwrap().len(), puts as usize);
            seen.insert(chunk.encoding() as u8);
        }
        let mut out = Vec::new();
        let _ = decompress_block(&bytes, 256, &mut out);
        let mut at = 0usize;
        let _ = FsstTable::parse(&bytes, &mut at, "corpus");
        let _ = BloomFilter::decode(&bytes);
        let _ = RunProps::decode(&bytes);
        let _ = Block::decode(&bytes, Tree::Rows);
    }
    assert!(
        files >= 13,
        "expected at least 13 lsm_run seeds, got {files}"
    );
    for enc in [
        Encoding::For,
        Encoding::Float,
        Encoding::Bool,
        Encoding::Dict,
        Encoding::Plain,
        Encoding::Rle,
        Encoding::Fsst,
        Encoding::DictFsst,
        Encoding::JsonShredded,
        Encoding::Delta2,
        Encoding::FloatXor,
    ] {
        assert!(
            seen.contains(&(enc as u8)),
            "missing encoding {enc:?} in committed lsm_run corpus"
        );
    }
}
