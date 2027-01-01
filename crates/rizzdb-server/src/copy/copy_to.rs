//! `COPY ... TO STDOUT` streaming formatter and wire output.

use std::io::Write;
use std::sync::Arc;

use rizzdb_core::{DataType, Error, Result, Value};
use rizzdb_txn::{Engine, OwnedTxn};

use crate::wire::{
    ClientStream, write_command_complete, write_copy_data, write_copy_done, write_copy_out_response,
};

use super::{CopyForceQuote, CopyFormat, CopySource, CopySpec, resolve_copy_table_id};

/// Chunk flush threshold for streaming `CopyData` frames in `COPY ... TO STDOUT`.
const COPY_OUT_CHUNK_BYTES: usize = 64 * 1024;
/// Upper bound above which `handle_copy_to_stdout` shrinks its reusable chunk buffer after flush.
const COPY_OUT_SHRINK_THRESHOLD: usize = 256 * 1024;

fn write_copy_text_field(
    raw: &[u8],
    delimiter: u8,
    out: &mut rizzdb_core::TrackedBuf,
) -> Result<()> {
    out.try_reserve(raw.len())?;
    for &b in raw {
        match b {
            b'\\' => out.try_extend_from_slice(b"\\\\")?,
            b'\n' => out.try_extend_from_slice(b"\\n")?,
            b'\r' => out.try_extend_from_slice(b"\\r")?,
            b'\t' => out.try_extend_from_slice(b"\\t")?,
            0x08 => out.try_extend_from_slice(b"\\b")?,
            0x0c => out.try_extend_from_slice(b"\\f")?,
            0x0b => out.try_extend_from_slice(b"\\v")?,
            other if other == delimiter => {
                out.try_push(b'\\')?;
                out.try_push(other)?;
            }
            other => out.try_push(other)?,
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn write_copy_csv_field(
    raw: &[u8],
    delimiter: u8,
    quote: u8,
    escape: u8,
    null_str: &str,
    force_quote: bool,
    out: &mut rizzdb_core::TrackedBuf,
) -> Result<()> {
    let needs_quote = force_quote
        || raw == null_str.as_bytes()
        || raw == b"\\."
        || raw
            .iter()
            .any(|&b| b == delimiter || b == quote || b == b'\n' || b == b'\r');
    if !needs_quote {
        return out.try_extend_from_slice(raw);
    }
    out.try_reserve(raw.len() + 2)?;
    out.try_push(quote)?;
    for &b in raw {
        if b == quote || b == escape {
            out.try_push(escape)?;
        }
        out.try_push(b)?;
    }
    out.try_push(quote)
}

fn write_copy_bytes_hex(bytes: &[u8], out: &mut rizzdb_core::TrackedBuf) -> Result<()> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    out.try_reserve(2 + bytes.len().saturating_mul(2))?;
    out.try_extend_from_slice(b"\\x")?;
    for &b in bytes {
        out.try_push(HEX[(b >> 4) as usize])?;
        out.try_push(HEX[(b & 0x0f) as usize])?;
    }
    Ok(())
}

/// Executes a validated `COPY ... TO STDOUT` over `stream`, streaming `CopyData` chunks in
/// PostgreSQL text or CSV format without materializing the full result set.
pub(crate) fn handle_copy_to_stdout(
    stream: &mut ClientStream,
    engine: &Engine,
    txn: Option<&OwnedTxn>,
    spec: &CopySpec,
    statement: &Arc<rizzdb_query::Statement>,
) -> Result<()> {
    statement.check_now()?;
    let query_sql = match &spec.source {
        CopySource::Query(q) => q.clone(),
        CopySource::Table { table, columns } => {
            let sp = statement.search_path();
            let def = if let Some(tx) = txn {
                let tid = resolve_copy_table_id(tx, table, sp, true)?;
                tx.table_def(tid)?
            } else {
                let ro = engine.begin_read_only();
                let tid = resolve_copy_table_id(&ro, table, sp, true)?;
                ro.table_def(tid)?
            };
            let col_names: Vec<String> = match columns {
                None => def
                    .live_columns()
                    .map(|(_, col)| col.name.clone())
                    .collect(),
                Some(names) => {
                    let mut seen = Vec::with_capacity(names.len());
                    for name in names {
                        let cid = def
                            .live_column_named(name)
                            .ok_or_else(|| Error::UnknownColumnName { name: name.clone() })?;
                        if seen.contains(&cid) {
                            return Err(Error::InvalidQuery {
                                kind: rizzdb_core::QueryErrorKind::DuplicateAlias,
                                message: format!(
                                    "column {name:?} specified more than once in COPY"
                                ),
                            });
                        }
                        seen.push(cid);
                    }
                    seen.into_iter()
                        .map(|cid| def.columns[cid.index()].name.clone())
                        .collect()
                }
            };
            let projection = col_names
                .iter()
                .map(|c| rizzdb_query::quote_sql_ident(c))
                .collect::<Vec<_>>()
                .join(", ");
            let (schema, bare) = rizzdb_core::split_schema_name(&def.name);
            format!(
                "SELECT {projection} FROM {}",
                rizzdb_query::quote_qualified_ident(schema, bare)
            )
        }
    };

    let prepared = rizzdb_query::prepare_sql_with(&query_sql, statement)?;
    if !prepared.is_select() {
        return Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: "COPY (query) TO STDOUT requires a SELECT query".to_owned(),
        });
    }
    if prepared.is_locking_select()
        && (statement.is_read_only()
            || txn.as_ref().is_some_and(|tx| {
                tx.kind() == rizzdb_txn::TxnKind::ReadOnly || tx.is_sequence_read_only()
            }))
    {
        return Err(Error::ReadOnlyTransaction);
    }

    let tracked_res = rizzdb_core::ctx::SharedResources::new(
        Arc::clone(statement) as Arc<dyn rizzdb_core::ctx::Resources + Send + Sync>
    );
    let mut col_types: Vec<DataType> = Vec::new();
    let mut force_quote_mask: Vec<bool> = Vec::new();
    let mut out_buf = rizzdb_core::TrackedBuf::new_query(tracked_res.clone());
    let mut cell_buf = rizzdb_core::TrackedBuf::new_query(tracked_res);
    let mut scalar_scratch: Vec<u8> = Vec::new();
    let mut scalar_res = rizzdb_core::ctx::Reservation::new(statement.as_ref());

    let run_res = {
        let mut run_with_tx = |tx: &rizzdb_txn::Txn<'_>| -> Result<usize> {
            let enums = crate::wire::EnumSnapshot::from_txn(tx);
            let sink = |item: rizzdb_query::StreamItem<'_>| -> Result<()> {
                match item {
                    rizzdb_query::StreamItem::Columns(cols) => {
                        col_types = cols.iter().map(|(_, dt)| *dt).collect();
                        force_quote_mask = match &spec.force_quote {
                            CopyForceQuote::None => vec![false; cols.len()],
                            CopyForceQuote::All => vec![true; cols.len()],
                            CopyForceQuote::Columns(names) => {
                                let mut mask = vec![false; cols.len()];
                                for name in names {
                                    let pos = cols
                                        .iter()
                                        .position(|(c, _)| c.eq_ignore_ascii_case(name))
                                        .ok_or_else(|| Error::UnknownColumnName {
                                            name: name.clone(),
                                        })?;
                                    mask[pos] = true;
                                }
                                mask
                            }
                        };
                        write_copy_out_response(stream, cols.len())
                            .map_err(|e| crate::io_err("copy_out_response", e))?;
                        if spec.header {
                            for (idx, (name, _)) in cols.iter().enumerate() {
                                if idx > 0 {
                                    out_buf.try_push(spec.delimiter)?;
                                }
                                match spec.format {
                                    CopyFormat::Text => {
                                        write_copy_text_field(
                                            name.as_bytes(),
                                            spec.delimiter,
                                            &mut out_buf,
                                        )?;
                                    }
                                    CopyFormat::Csv => {
                                        write_copy_csv_field(
                                            name.as_bytes(),
                                            spec.delimiter,
                                            spec.quote,
                                            spec.escape,
                                            &spec.null_str,
                                            false,
                                            &mut out_buf,
                                        )?;
                                    }
                                }
                            }
                            out_buf.try_push(b'\n')?;
                        }
                    }
                    rizzdb_query::StreamItem::Batch(batch) => {
                        for (row_idx, row) in batch.rows().enumerate() {
                            if (row_idx & 63) == 0 {
                                statement.check_now()?;
                            }
                            for col_idx in 0..row.len() {
                                if col_idx > 0 {
                                    out_buf.try_push(spec.delimiter)?;
                                }
                                let val = row.get(col_idx);
                                if val == Value::Null {
                                    out_buf.try_extend_from_slice(spec.null_str.as_bytes())?;
                                    continue;
                                }
                                let field_bytes: &[u8] = match &val {
                                    Value::Text(s) => s.as_bytes(),
                                    Value::Json(j) => j.as_str().as_bytes(),
                                    Value::Bytes(b) => {
                                        cell_buf.clear();
                                        write_copy_bytes_hex(b, &mut cell_buf)?;
                                        cell_buf.as_slice()
                                    }
                                    _ => {
                                        let est = val.heap_bytes().saturating_mul(2).max(64);
                                        if est > scalar_res.bytes() {
                                            scalar_res.grow(est - scalar_res.bytes())?;
                                        }
                                        scalar_scratch.clear();
                                        let dt = col_types
                                            .get(col_idx)
                                            .copied()
                                            .unwrap_or_else(|| row.column_type(col_idx));
                                        dt.write_pg_text_value_with_enums(
                                            &val,
                                            statement.time_zone(),
                                            &|id| enums.get(id),
                                            &mut scalar_scratch,
                                        )?;
                                        let cap = scalar_scratch.capacity();
                                        if cap > scalar_res.bytes() {
                                            scalar_res.grow(cap - scalar_res.bytes())?;
                                        }
                                        &scalar_scratch
                                    }
                                };
                                match spec.format {
                                    CopyFormat::Text => {
                                        write_copy_text_field(
                                            field_bytes,
                                            spec.delimiter,
                                            &mut out_buf,
                                        )?;
                                    }
                                    CopyFormat::Csv => {
                                        let fq =
                                            force_quote_mask.get(col_idx).copied().unwrap_or(false);
                                        write_copy_csv_field(
                                            field_bytes,
                                            spec.delimiter,
                                            spec.quote,
                                            spec.escape,
                                            &spec.null_str,
                                            fq,
                                            &mut out_buf,
                                        )?;
                                    }
                                }
                                if cell_buf.capacity() > COPY_OUT_SHRINK_THRESHOLD {
                                    cell_buf.clear();
                                    cell_buf.shrink_to(4 * 1024);
                                }
                                if scalar_scratch.capacity() > COPY_OUT_SHRINK_THRESHOLD {
                                    scalar_scratch = Vec::new();
                                    scalar_res.clear();
                                }
                            }
                            out_buf.try_push(b'\n')?;
                            if out_buf.len() >= COPY_OUT_CHUNK_BYTES {
                                write_copy_data(stream, out_buf.as_slice())
                                    .map_err(|e| crate::io_err("copy_out_data", e))?;
                                out_buf.clear();
                                if out_buf.capacity() > COPY_OUT_SHRINK_THRESHOLD {
                                    out_buf.shrink_to(COPY_OUT_CHUNK_BYTES);
                                }
                            }
                        }
                    }
                }
                Ok(())
            };
            statement.run(tx, || prepared.stream_query(tx, &[], sink))
        };
        if let Some(tx) = txn {
            run_with_tx(tx)
        } else {
            let ro = engine.begin_read_only();
            run_with_tx(&ro)
        }
    };
    let row_count = run_res?;
    if !out_buf.is_empty() {
        write_copy_data(stream, out_buf.as_slice())
            .map_err(|e| crate::io_err("copy_out_data", e))?;
    }
    write_copy_done(stream).map_err(|e| crate::io_err("copy_out_done", e))?;
    write_command_complete(stream, &format!("COPY {row_count}"))
        .map_err(|e| crate::io_err("copy_out_complete", e))?;
    stream
        .flush()
        .map_err(|e| crate::io_err("copy_out_flush", e))?;
    Ok(())
}
