//! PostgreSQL v3.0 `COPY ... FROM STDIN` / `TO STDOUT` parser, streaming `text`/`csv`
//! decoder, and direct `bulk_load` / transactional ingest handler.

mod copy_from;
mod copy_to;
mod parse;
mod sql;

use std::sync::Arc;

use rizzdb_core::{ColumnId, Error, Result, TableDef, TableId, Value};
#[cfg(test)]
use rizzdb_query::QueryMemoryPool;
use rizzdb_txn::{Engine, OwnedTxn};

pub(crate) use copy_from::{estimate_value_bytes, handle_copy_from_stdin};
pub(crate) use copy_to::handle_copy_to_stdout;
#[cfg(test)]
use copy_to::write_copy_csv_field;
#[cfg(test)]
use parse::{CopyRecordParser, unescape_pg_text};
pub(crate) use sql::parse_copy_command;

/// Typed execution error separating normal engine errors from connection-fatal `COPY FROM STDIN`
/// wire desynchronizations without smuggling SQLSTATE prefixes inside `Error::Io` (`ADR-0125`).
#[derive(Debug)]
pub(crate) enum CopyError {
    /// Normal engine or framing error.
    Engine(Error),
    /// `COPY FROM STDIN` failed and could not drain remaining `CopyData` frames until `CopyDone`
    /// or `CopyFail`; the caller emits `FATAL` using the preserved `cause` and closes the socket.
    Desync(Box<Error>),
}

impl From<Error> for CopyError {
    fn from(err: Error) -> Self {
        Self::Engine(err)
    }
}

/// Maximum buffered bytes allowed for a single unterminated COPY row (hard ceiling in addition
/// to the shared `QueryMemoryPool` limit).
const MAX_COPY_ROW_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CopyFormat {
    Text,
    Csv,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CopyDirection {
    FromStdin,
    ToStdout,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CopySource {
    Table {
        table: rizzdb_core::ParsedObjectName,
        columns: Option<Vec<String>>,
    },
    Query(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CopyForceQuote {
    None,
    All,
    Columns(Vec<String>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CopySpec {
    pub(crate) source: CopySource,
    pub(crate) direction: CopyDirection,
    pub(crate) format: CopyFormat,
    pub(crate) delimiter: u8,
    pub(crate) null_str: String,
    pub(crate) header: bool,
    pub(crate) quote: u8,
    pub(crate) escape: u8,
    pub(crate) force_quote: CopyForceQuote,
}

/// Resolved target table and column mapping validated before emitting `CopyInResponse`.
pub(super) struct ResolvedCopyTarget {
    pub(super) table_id: TableId,
    pub(super) catalog_version: rizzdb_core::CatalogVersion,
    pub(super) def: std::sync::Arc<TableDef>,
    pub(super) target_slots: Vec<ColumnId>,
    pub(super) row_defaults: Vec<Value>,
    pub(super) volatile_default_cols: Vec<ColumnId>,
    pub(super) default_ctx: Option<rizzdb_query::CatalogDefaultContext>,
    pub(super) compiled: rizzdb_query::CompiledTableConstraints,
    pub(super) enums: crate::wire::EnumSnapshot,
    /// Snapshot-bound `COPY` resources (statement time, time zone, cancellation, budget, and
    /// live catalog `ENUM` definitions) for `DEFAULT` and `CHECK` evaluation.
    pub(super) eval_resources: rizzdb_txn::SnapshotEvalResources,
}

pub(super) fn resolve_copy_table_id(
    txn: &rizzdb_txn::Txn<'_>,
    table: &rizzdb_core::ParsedObjectName,
    search_path: &[String],
    for_copy_to: bool,
) -> Result<TableId> {
    let display = table.display_sql();
    match txn.resolve_catalog_object(table, search_path) {
        Some(rizzdb_txn::ResolvedCatalogObject::Table { id, .. }) => Ok(id),
        Some(rizzdb_txn::ResolvedCatalogObject::View { .. }) => Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: if for_copy_to {
                format!(
                    "cannot copy from view {display:?}; use COPY (SELECT * FROM {display}) TO STDOUT"
                )
            } else {
                format!("cannot copy to view {display:?}")
            },
        }),
        Some(rizzdb_txn::ResolvedCatalogObject::Sequence { .. }) => Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: if for_copy_to {
                format!("cannot copy from sequence {display:?}")
            } else {
                format!("cannot copy to sequence {display:?}")
            },
        }),
        None => Err(Error::UnknownTableName { name: display }),
    }
}

pub(super) fn resolve_copy_target(
    engine: &Engine,
    txn: Option<&OwnedTxn>,
    spec: &CopySpec,
    statement: &Arc<rizzdb_query::Statement>,
) -> Result<ResolvedCopyTarget> {
    let CopySource::Table { table, columns } = &spec.source else {
        return Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: "COPY FROM STDIN requires a target table".to_owned(),
        });
    };
    let (table_id, catalog_version, def, default_ctx, enums, compiled, eval_resources) =
        if let Some(tx) = txn {
            let tid = resolve_copy_table_id(tx, table, statement.search_path(), false)?;
            let def = tx.table_def(tid)?;
            let ctx = rizzdb_query::CatalogDefaultContext::from_txn(tx);
            let enums = crate::wire::EnumSnapshot::from_txn(tx);
            let compiled = rizzdb_query::CompiledTableConstraints::compile_for_txn(tx, &def)?;
            let eval_resources = tx.eval_resources();
            (
                tid,
                tx.snapshot().catalog_version,
                def,
                ctx,
                enums,
                compiled,
                eval_resources,
            )
        } else {
            let ro = engine.begin_read_only();
            let entered = statement.enter_in_txn(&ro);
            let tid = resolve_copy_table_id(&ro, table, statement.search_path(), false)?;
            let def = ro.table_def(tid)?;
            let ctx = rizzdb_query::CatalogDefaultContext::from_txn(&ro);
            let enums = crate::wire::EnumSnapshot::from_txn(&ro);
            let compiled = rizzdb_query::CompiledTableConstraints::compile_for_txn(&ro, &def)?;
            let eval_resources = ro.eval_resources();
            drop(entered);
            (
                tid,
                ro.snapshot().catalog_version,
                def,
                ctx,
                enums,
                compiled,
                eval_resources,
            )
        };

    let target_slots: Vec<ColumnId> = match columns {
        None => def.live_columns().map(|(id, _)| id).collect(),
        Some(names) => {
            let mut ids = Vec::with_capacity(names.len());
            for name in names {
                let id = def
                    .live_column_named(name)
                    .ok_or_else(|| Error::UnknownColumnName { name: name.clone() })?;
                if ids.contains(&id) {
                    return Err(Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::DuplicateAlias,
                        message: format!("column {name:?} specified more than once in COPY"),
                    });
                }
                ids.push(id);
            }
            ids
        }
    };

    let mut specified = vec![false; def.columns.len()];
    for &slot in &target_slots {
        specified[slot.index()] = true;
    }
    let mut volatile_default_cols = Vec::new();
    let row_defaults: Vec<Value> = {
        let mut vals = Vec::with_capacity(def.columns.len());
        for (i, &is_spec) in specified.iter().enumerate() {
            let cid = ColumnId::new(u16::try_from(i).map_err(|_| Error::InvalidSchema {
                kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
                message: "table column count exceeds u16::MAX".to_owned(),
            })?);
            if def.is_dropped(cid) || is_spec {
                vals.push(Value::Null);
            } else if compiled.is_volatile_default(cid) {
                volatile_default_cols.push(cid);
                vals.push(Value::Null);
            } else {
                vals.push(compiled.eval_default(&def, cid, &eval_resources)?);
            }
        }
        vals
    };

    Ok(ResolvedCopyTarget {
        table_id,
        catalog_version,
        def,
        target_slots,
        row_defaults,
        default_ctx: (!volatile_default_cols.is_empty()).then_some(default_ctx),
        volatile_default_cols,
        compiled,
        enums,
        eval_resources,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_copy_spec() -> CopySpec {
        parse_copy_command("COPY t FROM STDIN").unwrap()
    }

    #[test]
    fn copy_record_parser_tracks_live_capacity_and_releases_on_shrink_and_drop() {
        let mgr = rizzdb_core::MemoryManager::new(16 << 20);
        let pool = QueryMemoryPool::with_manager(2 << 20, Arc::clone(&mgr));
        {
            let mut parser = CopyRecordParser::new(
                &test_copy_spec(),
                Some(&pool),
                rizzdb_core::TimeZone::Utc,
                Default::default(),
            );
            assert_eq!(pool.used(), 0);
            assert_eq!(mgr.used(rizzdb_core::MemoryClass::Query), 0);

            // Push a >1 MiB chunk so `buf` exceeds the 1 MiB shrink threshold.
            let big = vec![b'a'; 1_200_000];
            parser.push_chunk(&big).unwrap();
            let cap = parser.buf.capacity();
            assert!(cap >= 1_200_000);
            assert_eq!(pool.used(), cap);
            assert_eq!(mgr.used(rizzdb_core::MemoryClass::Query), cap as u64);

            // Reject a chunk that exceeds the remaining 2 MiB query pool cleanly without aborting.
            let huge = vec![b'b'; 1_500_000];
            let err = parser.push_chunk(&huge).unwrap_err();
            assert!(matches!(err, Error::MemoryBudgetExceeded { .. }), "{err:?}");

            // Simulate consuming all bytes and reconciling: capacity shrinks to <= 64 KiB and
            // pool/manager usage tracks exact retained capacity (no untracked slack).
            parser.pos = parser.buf.len();
            parser.reconcile_memory();
            assert!(parser.buf.capacity() <= 64 * 1024);
            assert_eq!(
                pool.used(),
                parser.buf.capacity() + parser.scratch.capacity()
            );

            // Explicit `clear()` shrinks both `buf` and `scratch` to 0 bytes.
            parser.clear();
            assert_eq!(pool.used(), 0);
            assert_eq!(mgr.used(rizzdb_core::MemoryClass::Query), 0);

            // Also verify `unescape_pg_text` charges `scratch` against the pool and rejects OOM.
            let escaped = vec![b'x'; 2_200_000];
            let err = unescape_pg_text(&escaped, &mut parser.scratch).unwrap_err();
            assert!(matches!(err, Error::MemoryBudgetExceeded { .. }), "{err:?}");
        }
        assert_eq!(pool.used(), 0);
        assert_eq!(mgr.used(rizzdb_core::MemoryClass::Query), 0);
    }

    #[test]
    fn copy_csv_quotes_backslash_dot_for_lossless_round_trip() {
        let mgr = rizzdb_core::MemoryManager::new(4 << 20);
        let pool = QueryMemoryPool::with_manager(1 << 20, Arc::clone(&mgr));
        let mut exported =
            rizzdb_core::TrackedBuf::new(Arc::clone(&mgr), rizzdb_core::MemoryClass::Query);
        write_copy_csv_field(b"\\.", b',', b'"', b'"', "", false, &mut exported).unwrap();
        exported.try_push(b'\n').unwrap();
        write_copy_csv_field(b"after", b',', b'"', b'"', "", false, &mut exported).unwrap();
        exported.try_push(b'\n').unwrap();
        assert_eq!(exported.as_slice(), b"\"\\.\"\nafter\n");

        let vfs: Arc<dyn rizzdb_log::Vfs> = Arc::new(rizzdb_log::SimVfs::new(0));
        let engine = rizzdb_txn::Engine::create(vfs, rizzdb_txn::EngineConfig::default()).unwrap();
        rizzdb_query::execute_sql(&engine, "CREATE TABLE t (s TEXT)").unwrap();
        let spec = parse_copy_command("COPY t FROM STDIN (FORMAT csv)").unwrap();
        let stmt = Arc::new(rizzdb_query::Statement::new());
        let target = resolve_copy_target(&engine, None, &spec, &stmt).unwrap();
        let mut parser = CopyRecordParser::new(
            &spec,
            Some(&pool),
            rizzdb_core::TimeZone::Utc,
            Default::default(),
        );
        parser.push_chunk(exported.as_slice()).unwrap();
        let r1 = parser.next_row(&target, false).unwrap().expect("row 1");
        assert_eq!(r1.values(), &[Value::text("\\.")]);
        let r2 = parser.next_row(&target, false).unwrap().expect("row 2");
        assert_eq!(r2.values(), &[Value::text("after")]);
        assert!(parser.next_row(&target, true).unwrap().is_none());
    }

    #[test]
    fn copy_null_option_rejects_framing_hazards_with_22023() {
        for bad in [
            "COPY t FROM STDIN (NULL '\n')",
            "COPY t FROM STDIN (NULL '\r')",
            "COPY t FROM STDIN WITH (NULL E'\\n')",
            "COPY t FROM STDIN WITH (NULL E'\\r')",
            "COPY t TO STDOUT WITH (NULL E'a\\nb')",
            "COPY t FROM STDIN WITH (FORMAT csv, NULL E'\\r')",
            "COPY t FROM STDIN NULL E'\\n'",
            "COPY t FROM STDIN WITH (DELIMITER '|', NULL 'a|b')",
            "COPY t TO STDOUT WITH (FORMAT csv, DELIMITER ';', NULL ';')",
            "COPY t FROM STDIN WITH (FORMAT csv, QUOTE '''', NULL 'x''y')",
            "COPY t TO STDOUT WITH (FORMAT csv, NULL 'has\"quote')",
        ] {
            let err = parse_copy_command(bad).expect_err(&format!("expected error for: {bad}"));
            assert!(
                matches!(err, Error::InvalidParameterValue { .. }),
                "expected InvalidParameterValue (22023) for `{bad}`, got {err:?}"
            );
            assert_eq!(crate::wire::sqlstate(&err), "22023", "cmd={bad}");
        }

        // Valid NULL specs continue to parse, including `"` in text mode (not a delimiter).
        assert_eq!(
            parse_copy_command("COPY t FROM STDIN WITH (FORMAT csv, NULL '')")
                .unwrap()
                .null_str,
            ""
        );
        assert_eq!(
            parse_copy_command("COPY t FROM STDIN WITH (NULL '\\N')")
                .unwrap()
                .null_str,
            "\\N"
        );
        assert_eq!(
            parse_copy_command("COPY t FROM STDIN WITH (NULL '\"')")
                .unwrap()
                .null_str,
            "\""
        );
    }
}
