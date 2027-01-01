//! Column chunk writer and Analyze-then-Encode codec selector (`docs/internals/storage-and-wal.md`).

#[cfg(test)]
use rizzdb_core::Value;
use rizzdb_core::{
    Column, ColumnVec, DataType, Json, MAX_SHREDDED_PATHS, PhysicalType, shred_json_batch,
};

use crate::colblock::{ColumnSpec, Zone, pack, packed_len, width_of};

use super::Encoding;
use super::for_pack::{bias, for_u64_len, put_bitmap, put_for_u64, seal};
use super::fused::fsst_encode_slice;
use super::ts_codecs::{
    delta2_encoded_len, encode_delta2, encode_float_xor, float_xor_encoded_len,
};

// ---------------------------------------------------------------------------------------------
// The writer

/// The candidates of one slot: `(encoding, data bytes)` (test oracle for `choose_best_encoding`).
#[cfg(test)]
fn candidates(
    t: PhysicalType,
    values: &Column,
    allow_json_shred: bool,
) -> Vec<(Encoding, Vec<u8>)> {
    let present: Vec<usize> = (0..values.len())
        .filter(|i| values.validity()[*i])
        .collect();
    let q = present.len();
    let mut out = Vec::new();
    match (values.data(), t) {
        (ColumnVec::Int16(_), PhysicalType::I16)
        | (ColumnVec::Int32(_), PhysicalType::I32)
        | (ColumnVec::Int64(_), PhysicalType::I64) => {
            let raw_i64: Vec<i64> = match values.data() {
                ColumnVec::Int16(v) => present.iter().map(|i| i64::from(v[*i])).collect(),
                ColumnVec::Int32(v) => present.iter().map(|i| i64::from(v[*i])).collect(),
                ColumnVec::Int64(v) => present.iter().map(|i| v[*i]).collect(),
                _ => unreachable!(),
            };
            let biased: Vec<u64> = raw_i64.iter().map(|&x| bias(x)).collect();
            let mut data = Vec::new();
            put_for_u64(&biased, &mut data);
            out.push((Encoding::For, data));
            if q > 0 {
                // RLE candidate when at least one adjacent pair repeats (otherwise RLE is strictly
                // larger than FOR by the run-count + run-ends header).
                let mut ends = Vec::new();
                let mut run_vals = Vec::new();
                let mut cur = biased[0];
                for (idx, &x) in biased.iter().enumerate().skip(1) {
                    if x != cur {
                        ends.push(idx as u64);
                        run_vals.push(cur);
                        cur = x;
                    }
                }
                ends.push(q as u64);
                run_vals.push(cur);
                if ends.len() < q {
                    let mut data = Vec::new();
                    data.extend_from_slice(&u32::try_from(ends.len()).expect("fits").to_le_bytes());
                    put_for_u64(&ends, &mut data);
                    put_for_u64(&run_vals, &mut data);
                    out.push((Encoding::Rle, data));
                }

                if q >= 3 {
                    out.push((Encoding::Delta2, encode_delta2(&raw_i64)));
                }

                let mut entries = biased.clone();
                entries.sort_unstable();
                entries.dedup();
                let width = width_of((entries.len() - 1) as u64);
                let mut data = Vec::new();
                data.extend_from_slice(&u32::try_from(entries.len()).expect("fits").to_le_bytes());
                put_for_u64(&entries, &mut data);
                data.push(width);
                let codes = biased
                    .iter()
                    .map(|x| entries.binary_search(x).expect("an entry") as u64);
                pack(codes, width, &mut data);
                out.push((Encoding::Dict, data));
            }
        }
        (ColumnVec::Int128(v), PhysicalType::I128) => {
            let mut data = Vec::with_capacity(16 * q);
            for i in present {
                data.extend_from_slice(&v[i].to_le_bytes());
            }
            out.push((Encoding::Int128, data));
        }
        (ColumnVec::Interval(v), PhysicalType::Interval) => {
            let mut data = Vec::with_capacity(16 * q);
            for i in present {
                data.extend_from_slice(&v[i].to_le_bytes());
            }
            out.push((Encoding::Interval, data));
        }
        (ColumnVec::Float32(v), PhysicalType::F32) => {
            let mut data = Vec::with_capacity(4 * q);
            for i in present {
                data.extend_from_slice(&v[i].get().to_bits().to_le_bytes());
            }
            out.push((Encoding::Float32, data));
        }
        (ColumnVec::Float64(v), PhysicalType::F64) => {
            let raw_f64: Vec<rizzdb_core::F64> = present.iter().map(|i| v[*i]).collect();
            let mut data = Vec::with_capacity(8 * q);
            for x in &raw_f64 {
                data.extend_from_slice(&x.get().to_bits().to_le_bytes());
            }
            out.push((Encoding::Float, data));
            if q >= 2 {
                out.push((Encoding::FloatXor, encode_float_xor(&raw_f64)));
            }
        }
        (ColumnVec::Bool(v), PhysicalType::Bool) => {
            let mut data = Vec::new();
            put_bitmap(present.iter().map(|i| v[*i]), &mut data);
            out.push((Encoding::Bool, data));
            if q > 0 {
                let first = v[present[0]];
                let mut ends = Vec::new();
                let mut cur = first;
                for (idx, &p) in present.iter().enumerate().skip(1) {
                    let val = v[p];
                    if val != cur {
                        ends.push(idx as u64);
                        cur = val;
                    }
                }
                ends.push(q as u64);
                if ends.len() < q {
                    let mut data = Vec::new();
                    data.extend_from_slice(&u32::try_from(ends.len()).expect("fits").to_le_bytes());
                    put_for_u64(&ends, &mut data);
                    data.push(u8::from(first));
                    out.push((Encoding::Rle, data));
                }
            }
        }
        (
            _,
            PhysicalType::Text | PhysicalType::Json | PhysicalType::Bytes | PhysicalType::Array,
        ) => {
            let strings: Vec<Value> = present.iter().map(|i| values.get(*i)).collect();
            let raw: Vec<&[u8]> = strings.iter().map(text_bytes).collect();
            let plain = offsets_and_bytes(&raw);
            let plain_len = plain.len();
            out.push((Encoding::Plain, plain));
            if q > 0 {
                let mut best_len = plain_len;
                // For structured JSON (docs/internals/indexes-and-segments.md), try JsonShredded first: when shredding already
                // compresses by >= 2x over Plain, skip raw FSST/Dict training over the unshredded
                // JSON blobs (shredded subcolumns also enable subcolumn pushdown).
                let mut shredded_won = false;
                if t == PhysicalType::Json
                    && allow_json_shred
                    && let Some(shredded_data) = json_shredded_candidate(&strings)
                {
                    best_len = best_len.min(shredded_data.len());
                    shredded_won = shredded_data.len() * 2 <= plain_len;
                    out.push((Encoding::JsonShredded, shredded_data));
                }

                if !shredded_won {
                    let mut entries = raw.clone();
                    entries.sort_unstable();
                    entries.dedup();
                    let width = width_of((entries.len() - 1) as u64);
                    let mut packed_codes = Vec::with_capacity(packed_len(q, width));
                    let codes = raw
                        .iter()
                        .map(|x| entries.binary_search(x).expect("an entry") as u64);
                    pack(codes, width, &mut packed_codes);

                    let mut data = Vec::new();
                    data.extend_from_slice(
                        &u32::try_from(entries.len()).expect("fits").to_le_bytes(),
                    );
                    data.extend_from_slice(&offsets_and_bytes(&entries));
                    data.push(width);
                    data.extend_from_slice(&packed_codes);
                    best_len = best_len.min(data.len());
                    out.push((Encoding::Dict, data));

                    if entries.len() < q {
                        // Exact FSST payload lower bound on `entries`: each symbol represents at
                        // most 8 bytes (docs/internals/storage-and-wal.md), so `fsst_entries` is strictly larger than
                        // `sum(ceil(len / 8))`.
                        let dict_fsst_lb = 5
                            + packed_codes.len()
                            + entries.iter().map(|v| v.len().div_ceil(8)).sum::<usize>();
                        if best_len > dict_fsst_lb
                            && let Some(fsst_entries) = fsst_encode_slice(&entries)
                        {
                            let mut df =
                                Vec::with_capacity(5 + fsst_entries.len() + packed_codes.len());
                            df.extend_from_slice(
                                &u32::try_from(entries.len()).expect("fits").to_le_bytes(),
                            );
                            df.extend_from_slice(&fsst_entries);
                            df.push(width);
                            df.extend_from_slice(&packed_codes);
                            best_len = best_len.min(df.len());
                            out.push((Encoding::DictFsst, df));
                        }
                    }

                    // Exact lower bound for raw FSST: each string emits >= ceil(len / 8) payload
                    // bytes (MAX_SYM_LEN = 8) plus table and FOR offset headers. Both `Dict` and
                    // `DictFsst` win ties over `Fsst`, so when `best_len <= fsst_lb` raw FSST
                    // cannot win and training its symbol table can be skipped cleanly.
                    let fsst_payload_lb: usize = raw.iter().map(|v| v.len().div_ceil(8)).sum();
                    let fsst_lb = 11 + fsst_payload_lb;
                    if best_len > fsst_lb
                        && let Some(fsst_data) = fsst_encode_slice(&raw)
                    {
                        out.push((Encoding::Fsst, fsst_data));
                    }
                }
            }
        }
        (data, t) => panic!("a {t:?} slot from column data {data:?}"),
    }
    out
}

/// Tie-breaking rank of each encoding (`docs/internals/storage-and-wal.md`): smaller wins when encoded lengths are equal.
#[inline]
const fn encoding_rank(e: Encoding) -> u8 {
    match e {
        Encoding::For
        | Encoding::Float32
        | Encoding::Float
        | Encoding::Bool
        | Encoding::Int128
        | Encoding::Interval => 0,
        Encoding::Rle | Encoding::JsonShredded => 1,
        Encoding::Delta2 | Encoding::FloatXor => 2,
        Encoding::Dict => 3,
        Encoding::DictFsst => 4,
        Encoding::Fsst => 5,
        Encoding::Plain => 6,
        Encoding::BlobMixed => 7,
    }
}

/// Exact encoded byte length of [`offsets_and_bytes`] without allocating or copying payload bytes.
#[inline]
fn offsets_and_bytes_len(values: &[&[u8]]) -> usize {
    let total: usize = values.iter().map(|v| v.len()).sum();
    let width = width_of(total as u64);
    9 + packed_len(values.len() + 1, width) + total
}

/// Analyze-then-Encode selector for [`encode_slot_inner`]: computes exact encoded
/// sizes (and strict FSST lower bounds) before allocating or encoding buffers so losing codecs
/// are never materialized, while guaranteeing the exact same `(length, rank)` winner as
/// `candidates`.
#[allow(clippy::too_many_lines)]
fn choose_best_encoding(
    t: PhysicalType,
    values: &Column,
    allow_json_shred: bool,
) -> (Encoding, Vec<u8>) {
    let validity = values.validity();
    match (values.data(), t) {
        (ColumnVec::Int16(_), PhysicalType::I16)
        | (ColumnVec::Int32(_), PhysicalType::I32)
        | (ColumnVec::Int64(_), PhysicalType::I64) => {
            let mut raw_i64 = Vec::with_capacity(values.len());
            let mut biased = Vec::with_capacity(values.len());
            match values.data() {
                ColumnVec::Int16(v) => {
                    for (&x, &ok) in v.iter().zip(validity.iter()) {
                        if ok {
                            let xi = i64::from(x);
                            raw_i64.push(xi);
                            biased.push(bias(xi));
                        }
                    }
                }
                ColumnVec::Int32(v) => {
                    for (&x, &ok) in v.iter().zip(validity.iter()) {
                        if ok {
                            let xi = i64::from(x);
                            raw_i64.push(xi);
                            biased.push(bias(xi));
                        }
                    }
                }
                ColumnVec::Int64(v) => {
                    for (&x, &ok) in v.iter().zip(validity.iter()) {
                        if ok {
                            raw_i64.push(x);
                            biased.push(bias(x));
                        }
                    }
                }
                _ => unreachable!(),
            }
            let q = biased.len();
            if q == 0 {
                let mut data = Vec::with_capacity(9);
                put_for_u64(&biased, &mut data);
                return (Encoding::For, data);
            }
            let mut min = biased[0];
            let mut max = biased[0];
            let mut runs = 1usize;
            let mut prev = biased[0];
            for &x in &biased[1..] {
                min = min.min(x);
                max = max.max(x);
                if x != prev {
                    runs += 1;
                    prev = x;
                }
            }
            let for_width = width_of(max - min);
            let for_len = 9 + packed_len(q, for_width);
            let mut best_len = for_len;

            // Analyze RLE (rank 1: must be strictly smaller than FOR's rank 0).
            let mut rle_choice: Option<(Vec<u64>, Vec<u64>)> = None;
            if runs < q && 4 + 18 + runs <= best_len {
                let mut ends = Vec::with_capacity(runs.min(1 << 16));
                let mut run_vals = Vec::with_capacity(runs.min(1 << 16));
                let mut cur = biased[0];
                for (idx, &x) in biased.iter().enumerate().skip(1) {
                    if x != cur {
                        ends.push(idx as u64);
                        run_vals.push(cur);
                        cur = x;
                    }
                }
                ends.push(q as u64);
                run_vals.push(cur);
                let rle_len = 4 + for_u64_len(&ends) + for_u64_len(&run_vals);
                if rle_len < best_len {
                    best_len = rle_len;
                    rle_choice = Some((ends, run_vals));
                }
            }

            // Analyze Delta2 (rank 2: must be strictly smaller than FOR/RLE; impossible when
            // `for_width == 0` since FOR is already 9 bytes).
            let mut delta2_wins = false;
            if q >= 3 && for_width > 0 && 26 < best_len {
                let d2_len = delta2_encoded_len(&raw_i64);
                if d2_len < best_len {
                    best_len = d2_len;
                    delta2_wins = true;
                    rle_choice = None;
                }
            }

            // Analyze Dict (rank 3: must be strictly smaller than best_len; impossible when
            // FOR width <= 1 bit/value).
            if for_width > 1 && 14 < best_len {
                let mut entries = biased.clone();
                entries.sort_unstable();
                entries.dedup();
                let width = width_of((entries.len() - 1) as u64);
                let dict_len = 4 + for_u64_len(&entries) + 1 + packed_len(q, width);
                if dict_len < best_len {
                    let mut data = Vec::with_capacity(dict_len.min(1 << 20));
                    data.extend_from_slice(
                        &u32::try_from(entries.len()).expect("fits").to_le_bytes(),
                    );
                    put_for_u64(&entries, &mut data);
                    data.push(width);
                    let codes = biased
                        .iter()
                        .map(|x| entries.binary_search(x).expect("an entry") as u64);
                    pack(codes, width, &mut data);
                    return (Encoding::Dict, data);
                }
            }

            if delta2_wins {
                return (Encoding::Delta2, encode_delta2(&raw_i64));
            }

            if let Some((ends, run_vals)) = rle_choice {
                let mut data = Vec::with_capacity(best_len.min(1 << 20));
                data.extend_from_slice(&u32::try_from(ends.len()).expect("fits").to_le_bytes());
                put_for_u64(&ends, &mut data);
                put_for_u64(&run_vals, &mut data);
                return (Encoding::Rle, data);
            }

            let mut data = Vec::with_capacity(for_len.min(1 << 20));
            put_for_u64(&biased, &mut data);
            (Encoding::For, data)
        }
        (ColumnVec::Int128(v), PhysicalType::I128) => {
            let mut data = Vec::new();
            for (&x, &ok) in v.iter().zip(validity.iter()) {
                if ok {
                    data.extend_from_slice(&x.to_le_bytes());
                }
            }
            (Encoding::Int128, data)
        }
        (ColumnVec::Interval(v), PhysicalType::Interval) => {
            let mut data = Vec::new();
            for (&x, &ok) in v.iter().zip(validity.iter()) {
                if ok {
                    data.extend_from_slice(&x.to_le_bytes());
                }
            }
            (Encoding::Interval, data)
        }
        (ColumnVec::Float32(v), PhysicalType::F32) => {
            let mut data = Vec::new();
            for (&x, &ok) in v.iter().zip(validity.iter()) {
                if ok {
                    data.extend_from_slice(&x.get().to_bits().to_le_bytes());
                }
            }
            (Encoding::Float32, data)
        }
        (ColumnVec::Float64(v), PhysicalType::F64) => {
            let mut raw_f64 = Vec::with_capacity(v.len());
            for (&x, &ok) in v.iter().zip(validity.iter()) {
                if ok {
                    raw_f64.push(x);
                }
            }
            let q = raw_f64.len();
            if q >= 2 && float_xor_encoded_len(&raw_f64) < 8 * q {
                return (Encoding::FloatXor, encode_float_xor(&raw_f64));
            }
            let mut data = Vec::with_capacity(8 * q);
            for x in &raw_f64 {
                data.extend_from_slice(&x.get().to_bits().to_le_bytes());
            }
            (Encoding::Float, data)
        }
        (ColumnVec::Bool(v), PhysicalType::Bool) => {
            let mut q = 0usize;
            let mut runs = 0usize;
            let mut first = false;
            let mut prev = false;
            for (&b, &ok) in v.iter().zip(validity.iter()) {
                if !ok {
                    continue;
                }
                if q == 0 {
                    first = b;
                    prev = b;
                    runs = 1;
                } else if b != prev {
                    runs += 1;
                    prev = b;
                }
                q += 1;
            }
            let bool_len = q.div_ceil(8);
            if q > 0 && runs < q && 4 + 9 + 1 < bool_len {
                let mut ends = Vec::with_capacity(runs.min(1 << 16));
                let mut idx = 0usize;
                let mut cur = first;
                for (&b, &ok) in v.iter().zip(validity.iter()) {
                    if !ok {
                        continue;
                    }
                    if idx > 0 && b != cur {
                        ends.push(idx as u64);
                        cur = b;
                    }
                    idx += 1;
                }
                ends.push(q as u64);
                let rle_len = 4 + for_u64_len(&ends) + 1;
                if rle_len < bool_len {
                    let mut data = Vec::with_capacity(rle_len.min(1 << 20));
                    data.extend_from_slice(&u32::try_from(ends.len()).expect("fits").to_le_bytes());
                    put_for_u64(&ends, &mut data);
                    data.push(u8::from(first));
                    return (Encoding::Rle, data);
                }
            }
            let mut data = Vec::with_capacity(bool_len);
            put_bitmap(
                v.iter()
                    .zip(validity.iter())
                    .filter_map(|(&b, &ok)| ok.then_some(b)),
                &mut data,
            );
            (Encoding::Bool, data)
        }
        (
            col_data,
            PhysicalType::Text | PhysicalType::Json | PhysicalType::Bytes | PhysicalType::Array,
        ) => {
            let mut raw: Vec<&[u8]> = Vec::with_capacity(validity.len());
            match col_data {
                ColumnVec::Text(v) => {
                    for (s, &ok) in v.iter().zip(validity.iter()) {
                        if ok {
                            raw.push(s.as_bytes());
                        }
                    }
                }
                ColumnVec::Dict(d) => {
                    for (&code, &ok) in d.codes.iter().zip(validity.iter()) {
                        if ok {
                            raw.push(d.string(code).as_bytes());
                        }
                    }
                }
                ColumnVec::Json(v) => {
                    for (j, &ok) in v.iter().zip(validity.iter()) {
                        if ok {
                            raw.push(j.as_str().as_bytes());
                        }
                    }
                }
                ColumnVec::Bytes(v) => {
                    for (b, &ok) in v.iter().zip(validity.iter()) {
                        if ok {
                            raw.push(b.as_ref());
                        }
                    }
                }
                ColumnVec::Array(v) => {
                    for (a, &ok) in v.iter().zip(validity.iter()) {
                        if ok {
                            raw.push(a.as_bytes());
                        }
                    }
                }
                other => panic!("a {t:?} slot from column data {other:?}"),
            }
            let q = raw.len();
            let plain_len = offsets_and_bytes_len(&raw);
            if q == 0 {
                return (Encoding::Plain, offsets_and_bytes(&raw));
            }
            let mut best: Option<(Encoding, Vec<u8>)> = None;
            let mut best_key = (plain_len, encoding_rank(Encoding::Plain));

            // Structured JSON: try JsonShredded first without ever materializing `Plain`.
            let mut shredded_won = false;
            if t == PhysicalType::Json
                && allow_json_shred
                && let ColumnVec::Json(v) = col_data
            {
                let docs: Vec<&Json> = v
                    .iter()
                    .zip(validity.iter())
                    .filter_map(|(j, &ok)| ok.then_some(j))
                    .collect();
                if let Some(shredded_data) = json_shredded_candidate_docs(&docs) {
                    let key = (shredded_data.len(), encoding_rank(Encoding::JsonShredded));
                    shredded_won = shredded_data.len() * 2 <= plain_len;
                    if key < best_key {
                        best_key = key;
                        best = Some((Encoding::JsonShredded, shredded_data));
                    }
                }
            }

            if !shredded_won {
                let mut entries = raw.clone();
                entries.sort_unstable();
                entries.dedup();
                let k = entries.len();
                let width = width_of((k - 1) as u64);
                let codes_len = packed_len(q, width);
                let dict_len = 4 + offsets_and_bytes_len(&entries) + 1 + codes_len;
                let dict_key = (dict_len, encoding_rank(Encoding::Dict));
                let dict_fsst_lb = if k < q {
                    5 + codes_len + entries.iter().map(|v| v.len().div_ceil(8)).sum::<usize>()
                } else {
                    usize::MAX
                };
                let dict_fsst_lb_key = (dict_fsst_lb, encoding_rank(Encoding::DictFsst));

                // Only run the `q` binary searches and bit-pack codes if Dict or DictFsst can
                // actually beat the current best (skips all code packing on unique columns like
                // SKUs or names where `k == q`).
                if dict_key < best_key || dict_fsst_lb_key < best_key {
                    let mut packed_codes = Vec::with_capacity(codes_len.min(1 << 20));
                    let codes = raw
                        .iter()
                        .map(|x| entries.binary_search(x).expect("an entry") as u64);
                    pack(codes, width, &mut packed_codes);

                    if dict_key < best_key {
                        let mut data = Vec::with_capacity(dict_len.min(1 << 20));
                        data.extend_from_slice(&u32::try_from(k).expect("fits").to_le_bytes());
                        data.extend_from_slice(&offsets_and_bytes(&entries));
                        data.push(width);
                        data.extend_from_slice(&packed_codes);
                        best_key = dict_key;
                        best = Some((Encoding::Dict, data));
                    }

                    if k < q
                        && dict_fsst_lb_key < best_key
                        && let Some(fsst_entries) = fsst_encode_slice(&entries)
                    {
                        let df_len = 5 + fsst_entries.len() + packed_codes.len();
                        let df_key = (df_len, encoding_rank(Encoding::DictFsst));
                        if df_key < best_key {
                            let mut df = Vec::with_capacity(df_len);
                            df.extend_from_slice(&u32::try_from(k).expect("fits").to_le_bytes());
                            df.extend_from_slice(&fsst_entries);
                            df.push(width);
                            df.extend_from_slice(&packed_codes);
                            best_key = df_key;
                            best = Some((Encoding::DictFsst, df));
                        }
                    }
                }

                let fsst_lb = 11 + raw.iter().map(|v| v.len().div_ceil(8)).sum::<usize>();
                let fsst_lb_key = (fsst_lb, encoding_rank(Encoding::Fsst));
                if fsst_lb_key < best_key
                    && let Some(fsst_data) = fsst_encode_slice(&raw)
                {
                    let key = (fsst_data.len(), encoding_rank(Encoding::Fsst));
                    if key < best_key {
                        best = Some((Encoding::Fsst, fsst_data));
                    }
                }
            }

            best.unwrap_or_else(|| (Encoding::Plain, offsets_and_bytes(&raw)))
        }
        (data, t) => panic!("a {t:?} slot from column data {data:?}"),
    }
}

#[cfg(test)]
fn json_shredded_candidate(strings: &[Value]) -> Option<Vec<u8>> {
    let docs: Vec<&Json> = strings
        .iter()
        .map(|v| match v {
            Value::Json(j) => j,
            other => unreachable!("Json slot value {other:?}"),
        })
        .collect();
    json_shredded_candidate_docs(&docs)
}

fn json_shredded_candidate_docs(docs: &[&Json]) -> Option<Vec<u8>> {
    let shredded = shred_json_batch(docs, MAX_SHREDDED_PATHS).ok().flatten()?;
    let mut data = Vec::new();
    data.extend_from_slice(
        &u16::try_from(shredded.subcolumns.len())
            .expect("capped by MAX_SHREDDED_PATHS")
            .to_le_bytes(),
    );
    let mut chunk_buf = Vec::new();
    for sc in &shredded.subcolumns {
        let path_bytes = sc.path.as_bytes();
        data.extend_from_slice(
            &u16::try_from(path_bytes.len())
                .expect("capped by MAX_SHREDDED_PATH_LEN")
                .to_le_bytes(),
        );
        data.extend_from_slice(path_bytes);
        let type_tag: u8 = match sc.data_type {
            DataType::Int64 => 1,
            DataType::Float64 => 2,
            DataType::Bool => 3,
            DataType::Text => 4,
            other => unreachable!("shredded subcolumn type {other:?}"),
        };
        data.push(type_tag);
        let zone = Zone::of_column(&sc.column);
        zone.encode(&mut data);
        chunk_buf.clear();
        encode_slot_inner(
            ColumnSpec {
                data_type: sc.data_type,
                nullable: true,
            },
            &sc.column,
            false,
            &mut chunk_buf,
        );
        data.extend_from_slice(&u32::try_from(chunk_buf.len()).expect("fits").to_le_bytes());
        data.extend_from_slice(&chunk_buf);
    }
    if let Some(res) = &shredded.residual {
        chunk_buf.clear();
        encode_slot_inner(
            ColumnSpec {
                data_type: DataType::Json,
                nullable: true,
            },
            res,
            false,
            &mut chunk_buf,
        );
        data.extend_from_slice(&u32::try_from(chunk_buf.len()).expect("fits").to_le_bytes());
        data.extend_from_slice(&chunk_buf);
    } else {
        data.extend_from_slice(&0u32.to_le_bytes());
    }
    Some(data)
}

#[cfg(test)]
fn text_bytes(v: &Value) -> &[u8] {
    match v {
        Value::Text(s) => s.as_bytes(),
        Value::Json(j) => j.as_str().as_bytes(),
        Value::Bytes(b) => b,
        Value::Array(a) => a.as_bytes(),
        other => unreachable!("text bytes of {other:?}"),
    }
}

/// `FOR_u64(n + 1)` offsets then the bytes of `values`.
fn offsets_and_bytes(values: &[&[u8]]) -> Vec<u8> {
    let mut offsets = Vec::with_capacity(values.len() + 1);
    let mut end = 0u64;
    offsets.push(0);
    for v in values {
        end += v.len() as u64;
        offsets.push(end);
    }
    let mut data = Vec::new();
    put_for_u64(&offsets, &mut data);
    for v in values {
        data.extend_from_slice(v);
    }
    data
}

fn encode_slot_inner(
    spec: ColumnSpec,
    values: &Column,
    allow_json_shred: bool,
    out: &mut Vec<u8>,
) -> Encoding {
    let t = spec.data_type.physical();
    assert_eq!(
        values.data_type().physical(),
        t,
        "a slot of {:?}",
        spec.data_type
    );
    let nulls = values.validity().iter().any(|v| !v);
    assert!(!nulls || spec.nullable, "NULL in a NOT NULL slot");
    let (encoding, data) = choose_best_encoding(t, values, allow_json_shred);
    let from = out.len();
    out.push(encoding as u8);
    out.push(u8::from(nulls));
    if nulls {
        put_bitmap(values.validity().iter().copied(), out);
    }
    out.extend_from_slice(&data);
    seal(out, from);
    encoding
}

/// Encodes one slot of a group (`values` holds its puts in entry order, NULLs by validity),
/// choosing the smallest admissible encoding with ties FOR, FLOAT, BOOL < RLE, JSON_SHREDDED <
/// DICT < DICT_FSST < FSST < PLAIN. Writes `encoding u8 | nulls u8 | [validity] | data | crc u32`.
/// Dispatch by `PhysicalType`.
///
/// # Panics
///
/// If `values` is not of `spec`'s type, or holds a NULL for a NOT NULL column.
pub fn encode_slot(spec: ColumnSpec, values: &Column, out: &mut Vec<u8>) -> Encoding {
    encode_slot_inner(spec, values, true, out)
}

/// Encodes one `Text`/`Json`/`Bytes`/`Array` slot containing at least one out-of-row [`rizzdb_core::BlobRef`]
/// using [`Encoding::BlobMixed`] (`ADR-0089`).
///
/// `blobs` holds `(put_index, BlobRef)` sorted strictly ascending by `put_index`, where each
/// `put_index` has `values.validity()[put_index] == true`.
///
/// # Panics
///
/// If `blobs` is empty, `spec` is not `Text`/`Json`/`Bytes`/`Array`, or `values` violates nullability.
pub fn encode_slot_blob_mixed(
    spec: ColumnSpec,
    values: &Column,
    blobs: &[(usize, rizzdb_core::BlobRef)],
    out: &mut Vec<u8>,
) -> Encoding {
    let t = spec.data_type.physical();
    assert!(
        matches!(
            t,
            PhysicalType::Text | PhysicalType::Json | PhysicalType::Bytes | PhysicalType::Array
        ),
        "BlobMixed only applies to Text/Json/Bytes/Array, got {t:?}"
    );
    assert!(!blobs.is_empty(), "BlobMixed requires at least one blob");
    assert_eq!(
        values.data_type().physical(),
        t,
        "a slot of {:?}",
        spec.data_type
    );
    let validity = values.validity();
    let nulls = validity.iter().any(|v| !v);
    assert!(!nulls || spec.nullable, "NULL in a NOT NULL slot");

    let from = out.len();
    out.push(Encoding::BlobMixed as u8);
    out.push(u8::from(nulls));
    if nulls {
        put_bitmap(validity.iter().copied(), out);
    }

    // Build blob_bitmap over the `q` non-NULL puts, collect blob_refs and inline slices.
    let mut is_blob_bits = Vec::new();
    let mut blob_refs = Vec::with_capacity(blobs.len());
    let mut inline_indices = Vec::new();
    let mut bi = 0usize;
    for (put_idx, &valid) in validity.iter().enumerate() {
        if !valid {
            debug_assert!(
                blobs.get(bi).is_none_or(|(p, _)| *p != put_idx),
                "blob put_idx {put_idx} must be valid"
            );
            continue;
        }
        if let Some(&(p, bref)) = blobs.get(bi)
            && p == put_idx
        {
            is_blob_bits.push(true);
            blob_refs.push(bref);
            bi += 1;
        } else {
            is_blob_bits.push(false);
            inline_indices.push(put_idx);
        }
    }
    assert_eq!(
        bi,
        blobs.len(),
        "every blob entry must correspond to a valid put"
    );

    put_bitmap(is_blob_bits, out);
    for bref in &blob_refs {
        out.extend_from_slice(&bref.encode());
    }
    if !inline_indices.is_empty() {
        let mut raw_slices: Vec<&[u8]> = Vec::with_capacity(inline_indices.len());
        match values.data() {
            ColumnVec::Text(v) => {
                for &idx in &inline_indices {
                    raw_slices.push(v[idx].as_bytes());
                }
            }
            ColumnVec::Dict(d) => {
                for &idx in &inline_indices {
                    raw_slices.push(d.string(d.codes[idx]).as_bytes());
                }
            }
            ColumnVec::Json(v) => {
                for &idx in &inline_indices {
                    raw_slices.push(v[idx].as_str().as_bytes());
                }
            }
            ColumnVec::Bytes(v) => {
                for &idx in &inline_indices {
                    raw_slices.push(&v[idx]);
                }
            }
            ColumnVec::Array(v) => {
                for &idx in &inline_indices {
                    raw_slices.push(v[idx].as_bytes());
                }
            }
            _ => unreachable!("BlobMixed column is Text/Json/Bytes/Array"),
        }
        let inline_data = offsets_and_bytes(&raw_slices);
        out.extend_from_slice(&inline_data);
    }
    seal(out, from);
    Encoding::BlobMixed
}

/// The encoded length of every admissible encoding of `values` (the writer's choice; test
/// support for `writer_chooses_the_smallest_encoding`), data bytes only.
#[cfg(test)]
pub fn candidate_lengths(spec: ColumnSpec, values: &Column) -> Vec<(Encoding, usize)> {
    candidates(spec.data_type.physical(), values, true)
        .into_iter()
        .map(|(e, d)| (e, d.len()))
        .collect()
}
