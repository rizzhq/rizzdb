//! Table-valued function execution (`GENERATE_SERIES`, `UNNEST`, `GENERATE_SUBSCRIPTS`,
//! `JSONB_ARRAY_ELEMENTS*`, `JSONB_OBJECT_KEYS`, `JSONB_EACH*`, `REGEXP_MATCHES`,
//! `PG_PARTITION_ANCESTORS`) in `FROM` clauses.

use rizzdb_core::{DataType, Error, Result, ResultBatch, Value};
use rizzdb_sql::{BoundFrom, TypedExpr};

use crate::expr::Env;
use crate::select;
use crate::spill::MeteredBatchBuilder;

use super::apply::push_first_metered_row;

/// The most rows `generate_series` yields.
const SERIES_MAX_ROWS: usize = 1_000_000;

/// Cap for pre-allocating small scratch vectors.
const TABLE_FUNC_BATCH: usize = 1024;

#[derive(Clone, Debug)]
pub(crate) struct TableFunc {
    pub(crate) name: String,
    pub(crate) args: Vec<TypedExpr>,
    with_ordinality: bool,
    col_type: DataType,
}

/// Plans `f` as a [`super::Statement::TableFunc`] when uncorrelated and covered by the engine.
pub(crate) fn table_func(f: &BoundFrom) -> Option<super::Statement> {
    table_func_inner(f, false).map(|tf| super::Statement::TableFunc(Box::new(tf)))
}

/// Plans a correlated `FROM` table-valued function for execution inside [`super::LateralJoin`].
pub(crate) fn table_func_correlated(f: &BoundFrom) -> Option<TableFunc> {
    table_func_inner(f, true)
}

fn table_func_inner(f: &BoundFrom, allow_row_refs: bool) -> Option<TableFunc> {
    let BoundFrom::TableFunc {
        name,
        args,
        columns,
        with_ordinality,
        ..
    } = f
    else {
        return None;
    };
    let col_type = columns.first().map_or(DataType::Int64, |c| c.1);
    let ok = match name.as_str() {
        "GENERATE_SERIES" => {
            if col_type.is_timestamp_like() {
                args.len() == 3
            } else {
                (2..=3).contains(&args.len())
                    && (matches!(col_type, DataType::Int32 | DataType::Int64)
                        || col_type.decimal_scale().is_some())
            }
        }
        "UNNEST" => args.len() == 1,
        "GENERATE_SUBSCRIPTS" => (2..=3).contains(&args.len()),
        "PG_PARTITION_ANCESTORS" => true,
        "JSONB_ARRAY_ELEMENTS"
        | "JSON_ARRAY_ELEMENTS"
        | "JSONB_ARRAY_ELEMENTS_TEXT"
        | "JSON_ARRAY_ELEMENTS_TEXT"
        | "JSONB_OBJECT_KEYS"
        | "JSON_OBJECT_KEYS"
        | "JSONB_EACH"
        | "JSON_EACH"
        | "JSONB_EACH_TEXT"
        | "JSON_EACH_TEXT" => args.len() == 1,
        "REGEXP_MATCHES" => (2..=3).contains(&args.len()),
        _ => false,
    };
    if !ok || !args.iter().all(select::covered) || (!allow_row_refs && args.iter().any(reads_row)) {
        return None;
    }
    Some(TableFunc {
        name: name.clone(),
        args: args.clone(),
        with_ordinality: *with_ordinality,
        col_type,
    })
}

fn reads_row(e: &TypedExpr) -> bool {
    let mut found = false;
    crate::select::walk(e, |n| found |= matches!(n, TypedExpr::Column(_)));
    found
}

impl TableFunc {
    pub(crate) fn run<'a>(
        &self,
        env: Env<'a>,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        self.run_for_row(&[], env)
    }

    /// Evaluates this table function's arguments against `row` (empty for uncorrelated `FROM`
    /// items, or the left-hand row + evaluated arg steps for `LateralJoin`) and returns a
    /// streaming metered batch iterator.
    pub(crate) fn run_for_row<'a>(
        &self,
        row: &[Value],
        env: Env<'a>,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        let mut values = Vec::with_capacity(self.args.len());
        for a in &self.args {
            values.push(crate::expr::eval_row(a, row, &[], &env)?);
        }
        match self.name.as_str() {
            "UNNEST" => self.run_unnest(&values, env),
            "GENERATE_SUBSCRIPTS" => self.run_generate_subscripts(&values, env),
            "GENERATE_SERIES" => {
                if self.col_type.is_timestamp_like() {
                    self.run_generate_series_temporal(&values, env)
                } else if let Some(scale) = self.col_type.decimal_scale() {
                    self.run_generate_series_decimal(&values, scale, env)
                } else {
                    self.run_generate_series_int(&values, env)
                }
            }
            "JSONB_ARRAY_ELEMENTS" | "JSON_ARRAY_ELEMENTS" => {
                self.run_json_array_elements(&values, false, env)
            }
            "JSONB_ARRAY_ELEMENTS_TEXT" | "JSON_ARRAY_ELEMENTS_TEXT" => {
                self.run_json_array_elements(&values, true, env)
            }
            "JSONB_OBJECT_KEYS" | "JSON_OBJECT_KEYS" => self.run_json_object_keys(&values, env),
            "JSONB_EACH" | "JSON_EACH" => self.run_json_each(&values, false, env),
            "JSONB_EACH_TEXT" | "JSON_EACH_TEXT" => self.run_json_each(&values, true, env),
            "REGEXP_MATCHES" => self.run_regexp_matches(&values, env),
            _ => Ok(Box::new(std::iter::empty())),
        }
    }

    fn run_unnest<'a>(
        &self,
        values: &[Value],
        env: Env<'a>,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        let elem_dt = self
            .args
            .first()
            .and_then(|a| a.describe_data_type())
            .and_then(DataType::array_elem)
            .unwrap_or(self.col_type);
        let mut held = rizzdb_core::ctx::Reservation::new(env.rc);
        let items = eval_unnest_values(values, elem_dt, env.rc, &mut held)?;
        Ok(stream_table_func_values(
            items,
            self.col_type,
            self.with_ordinality,
            env,
            held,
        ))
    }

    fn run_generate_subscripts<'a>(
        &self,
        values: &[Value],
        env: Env<'a>,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        let mut held = rizzdb_core::ctx::Reservation::new(env.rc);
        let subs = eval_generate_subscripts_values(values, env.rc, &mut held)?;
        Ok(stream_table_func_values(
            subs,
            DataType::Int32,
            self.with_ordinality,
            env,
            held,
        ))
    }

    fn run_generate_series_temporal<'a>(
        &self,
        values: &[Value],
        env: Env<'a>,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        let col_type = self.col_type;
        let tz = env.rc.time_zone();
        let Some((start, stop, step)) =
            Value::parse_temporal_series_args_in_tz(values, col_type, tz)?
        else {
            return Ok(Box::new(std::iter::empty()));
        };
        let step_pos = step.span_micros() > 0;
        let mut next = Some(start);
        Ok(stream_generated_rows(
            col_type,
            self.with_ordinality,
            env,
            move |rows| {
                let Some(cur) = next else {
                    return Ok(None);
                };
                if !((step_pos && cur <= stop) || (!step_pos && cur >= stop)) {
                    next = None;
                    return Ok(None);
                }
                if rows >= SERIES_MAX_ROWS {
                    next = None;
                    return Err(Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::Syntax,
                        message: "generate_series exceeded row limit".into(),
                    });
                }
                next = Value::step_temporal_for(col_type, cur, step, tz).ok();
                Ok(Some(Value::from_timestamp_for(col_type, cur)))
            },
        ))
    }

    fn run_generate_series_decimal<'a>(
        &self,
        values: &[Value],
        scale: u8,
        env: Env<'a>,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        let step_val = values.get(2).cloned().unwrap_or(Value::Int64(1));
        let (Some(start), Some(stop), Some(step)) = (
            values[0].to_decimal(),
            values[1].to_decimal(),
            step_val.to_decimal(),
        ) else {
            return Ok(Box::new(std::iter::empty()));
        };
        if step.units() == 0 {
            return Err(Error::InvalidParameterValue {
                message: "step size cannot equal zero in generate_series".into(),
            });
        }
        let step_pos = step.units() > 0;
        let mut next = Some(start);
        Ok(stream_generated_rows(
            self.col_type,
            self.with_ordinality,
            env,
            move |rows| {
                let Some(cur) = next else {
                    return Ok(None);
                };
                let ord = cur.cmp_mixed(stop);
                let ok = if step_pos {
                    ord != std::cmp::Ordering::Greater
                } else {
                    ord != std::cmp::Ordering::Less
                };
                if !ok {
                    next = None;
                    return Ok(None);
                }
                if rows >= SERIES_MAX_ROWS {
                    next = None;
                    return Err(Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::Syntax,
                        message: "generate_series exceeded row limit".into(),
                    });
                }
                let scaled = cur.rescale(scale)?;
                next = cur.checked_add_mixed(step).ok();
                Ok(Some(Value::from_decimal(scaled)))
            },
        ))
    }

    fn run_generate_series_int<'a>(
        &self,
        values: &[Value],
        env: Env<'a>,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        let step_val = values.get(2).cloned().unwrap_or(Value::Int64(1));
        let (Some(start), Some(stop), Some(step)) =
            (values[0].as_i64(), values[1].as_i64(), step_val.as_i64())
        else {
            return Ok(Box::new(std::iter::empty()));
        };
        if step == 0 {
            return Err(Error::InvalidParameterValue {
                message: "step size cannot equal zero in generate_series".into(),
            });
        }
        let col_type = self.col_type;
        let mut next = Some(start);
        Ok(stream_generated_rows(
            col_type,
            self.with_ordinality,
            env,
            move |rows| {
                let Some(cur) = next else {
                    return Ok(None);
                };
                if !((step > 0 && cur <= stop) || (step < 0 && cur >= stop)) {
                    next = None;
                    return Ok(None);
                }
                if rows >= SERIES_MAX_ROWS {
                    next = None;
                    return Err(Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::Syntax,
                        message: "generate_series exceeded row limit".into(),
                    });
                }
                let val = if col_type == DataType::Int32 {
                    Value::Int32(i32::try_from(cur).map_err(|_| Error::NumericOverflow)?)
                } else {
                    Value::Int64(cur)
                };
                next = cur.checked_add(step);
                Ok(Some(val))
            },
        ))
    }
}

fn single_col_types(col_type: DataType, with_ordinality: bool) -> Vec<DataType> {
    if with_ordinality {
        vec![col_type, DataType::Int64]
    } else {
        vec![col_type]
    }
}

fn stream_generated_rows<'a>(
    col_type: DataType,
    with_ordinality: bool,
    env: Env<'a>,
    mut produce: impl FnMut(usize) -> Result<Option<Value>> + 'a,
) -> Box<dyn Iterator<Item = Result<ResultBatch>> + 'a> {
    let types = single_col_types(col_type, with_ordinality);
    let mut rows = 0usize;
    let mut done = false;
    let mut pending: Option<Vec<Value>> = None;
    let mut row_buf = Vec::with_capacity(types.len());
    Box::new(std::iter::from_fn(move || {
        if done {
            return None;
        }
        let mut builder = MeteredBatchBuilder::new(&types, env.rc);
        if let Some(p) = pending.take()
            && let Err(e) = push_first_metered_row(&mut builder, &p)
        {
            done = true;
            return Some(Err(e));
        }
        let mut step_count = 0usize;
        while !builder.is_full() {
            if step_count.is_multiple_of(64)
                && let Err(e) = env.rc.check_cancel()
            {
                done = true;
                return Some(Err(e));
            }
            step_count += 1;
            match produce(rows) {
                Ok(Some(v)) => {
                    rows += 1;
                    row_buf.clear();
                    row_buf.push(v);
                    if with_ordinality {
                        row_buf.push(Value::Int64(rows as i64));
                    }
                    match builder.try_push_row(&row_buf) {
                        Ok(true) => {}
                        Ok(false) => {
                            pending = Some(row_buf.clone());
                            return builder.finish().map(Ok);
                        }
                        Err(e) => {
                            done = true;
                            return Some(Err(e));
                        }
                    }
                }
                Ok(None) => {
                    done = true;
                    break;
                }
                Err(e) => {
                    done = true;
                    return Some(Err(e));
                }
            }
        }
        builder.finish().map(Ok)
    }))
}

fn stream_table_func_values<'a>(
    items: Vec<Value>,
    col_type: DataType,
    with_ordinality: bool,
    env: Env<'a>,
    _held: rizzdb_core::ctx::Reservation<'a>,
) -> Box<dyn Iterator<Item = Result<ResultBatch>> + 'a> {
    let types = single_col_types(col_type, with_ordinality);
    let mut pos = 0usize;
    let mut row_buf = Vec::with_capacity(types.len());
    Box::new(std::iter::from_fn(move || {
        let _keep_held = &_held;
        if pos >= items.len() {
            return None;
        }
        let mut builder = MeteredBatchBuilder::new(&types, env.rc);
        while pos < items.len() && !builder.is_full() {
            if (pos & 0x3f) == 0
                && let Err(e) = env.rc.check_cancel()
            {
                pos = items.len();
                return Some(Err(e));
            }
            row_buf.clear();
            row_buf.push(items[pos].clone());
            if with_ordinality {
                row_buf.push(Value::Int64((pos + 1) as i64));
            }
            match builder.try_push_row(&row_buf) {
                Ok(true) => pos += 1,
                Ok(false) => return builder.finish().map(Ok),
                Err(e) => {
                    pos = items.len();
                    return Some(Err(e));
                }
            }
        }
        builder.finish().map(Ok)
    }))
}

impl TableFunc {
    fn extract_json_arg<'a>(&self, val: &'a Value) -> Result<Option<&'a str>> {
        match val {
            Value::Null => Ok(None),
            Value::Json(j) => Ok(Some(j.as_str())),
            other => Err(Error::query_error(
                rizzdb_core::QueryErrorKind::DatatypeMismatch,
                format!(
                    "{} expects jsonb argument, found {:?}",
                    self.name,
                    DataType::of_literal(other)
                ),
            )),
        }
    }

    fn run_json_single_col<'a>(
        &self,
        values: &[Value],
        out_ty: DataType,
        extract: impl FnOnce(&str) -> Result<Vec<Value>>,
        env: Env<'a>,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        let Some(src) = self.extract_json_arg(&values[0])? else {
            return Ok(Box::new(std::iter::empty()));
        };
        let mut held = rizzdb_core::ctx::Reservation::new(env.rc);
        if env.rc.metered() {
            held.grow(src.len().saturating_mul(2))?;
        }
        let items = extract(src)?;
        if env.rc.metered() {
            let bytes: usize = items
                .iter()
                .map(|v| {
                    std::mem::size_of::<Value>()
                        .saturating_add(rizzdb_core::query_memory::value_bytes(v))
                })
                .fold(0usize, usize::saturating_add);
            if bytes > held.bytes() {
                held.grow(bytes - held.bytes())?;
            }
        }
        Ok(stream_table_func_values(
            items,
            out_ty,
            self.with_ordinality,
            env,
            held,
        ))
    }

    fn run_json_array_elements<'a>(
        &self,
        values: &[Value],
        as_text: bool,
        env: Env<'a>,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        let out_ty = if as_text {
            DataType::Text
        } else {
            DataType::Json
        };
        self.run_json_single_col(
            values,
            out_ty,
            |s| rizzdb_core::json::json_array_elements(s, as_text, env.rc),
            env,
        )
    }

    fn run_json_object_keys<'a>(
        &self,
        values: &[Value],
        env: Env<'a>,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        self.run_json_single_col(
            values,
            DataType::Text,
            |s| {
                Ok(rizzdb_core::json::json_object_keys(s, env.rc)?
                    .into_iter()
                    .map(|k| Value::text(&k))
                    .collect())
            },
            env,
        )
    }

    fn run_json_each<'a>(
        &self,
        values: &[Value],
        as_text: bool,
        env: Env<'a>,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        let Some(src) = self.extract_json_arg(&values[0])? else {
            return Ok(Box::new(std::iter::empty()));
        };
        let mut held = rizzdb_core::ctx::Reservation::new(env.rc);
        if env.rc.metered() {
            held.grow(src.len().saturating_mul(2))?;
        }
        let pairs = rizzdb_core::json::json_each(src, as_text, env.rc)?;
        if env.rc.metered() {
            let bytes: usize = pairs
                .iter()
                .map(|(k, v)| {
                    k.len()
                        .saturating_add(std::mem::size_of::<(String, Value)>())
                        .saturating_add(rizzdb_core::query_memory::value_bytes(v))
                })
                .fold(0usize, usize::saturating_add);
            if bytes > held.bytes() {
                held.grow(bytes - held.bytes())?;
            }
        }
        let val_ty = if as_text {
            DataType::Text
        } else {
            DataType::Json
        };
        let with_ordinality = self.with_ordinality;
        let types = if with_ordinality {
            vec![DataType::Text, val_ty, DataType::Int64]
        } else {
            vec![DataType::Text, val_ty]
        };
        let mut pos = 0usize;
        let mut row_buf = Vec::with_capacity(types.len());
        Ok(Box::new(std::iter::from_fn(move || {
            let _keep_held = &held;
            if pos >= pairs.len() {
                return None;
            }
            let mut builder = MeteredBatchBuilder::new(&types, env.rc);
            while pos < pairs.len() && !builder.is_full() {
                if (pos & 0x3f) == 0
                    && let Err(e) = env.rc.check_cancel()
                {
                    pos = pairs.len();
                    return Some(Err(e));
                }
                let (k, v) = &pairs[pos];
                row_buf.clear();
                row_buf.push(Value::text(k));
                row_buf.push(v.clone());
                if with_ordinality {
                    row_buf.push(Value::Int64((pos + 1) as i64));
                }
                match builder.try_push_row(&row_buf) {
                    Ok(true) => pos += 1,
                    Ok(false) => return builder.finish().map(Ok),
                    Err(e) => {
                        pos = pairs.len();
                        return Some(Err(e));
                    }
                }
            }
            builder.finish().map(Ok)
        })))
    }

    fn run_regexp_matches<'a>(
        &self,
        values: &[Value],
        env: Env<'a>,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        let mut held = rizzdb_core::ctx::Reservation::new(env.rc);
        let items = eval_regexp_matches_values(values, env.rc, &mut held)?;
        Ok(stream_table_func_values(
            items,
            DataType::Array(rizzdb_core::ArrayElemType::Text),
            self.with_ordinality,
            env,
            held,
        ))
    }
}

fn require_text_arg<'a>(val: &'a Value, role: &str) -> Result<Option<&'a str>> {
    match val {
        Value::Null => Ok(None),
        Value::Text(s) => Ok(Some(s.as_ref())),
        other => Err(Error::query_error(
            rizzdb_core::QueryErrorKind::DatatypeMismatch,
            format!(
                "REGEXP_MATCHES {role} must be text, got {:?}",
                DataType::of_literal(other)
            ),
        )),
    }
}

/// Evaluates `REGEXP_MATCHES(source, pattern [, flags])` into a metered list of `TEXT[]` values,
/// shared by `FROM regexp_matches(...)` and target-list `ProjectSet`.
pub(crate) fn eval_regexp_matches_values(
    values: &[Value],
    rc: &dyn rizzdb_core::ctx::Resources,
    held: &mut rizzdb_core::ctx::Reservation<'_>,
) -> Result<Vec<Value>> {
    if !(2..=3).contains(&values.len()) {
        return Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: "REGEXP_MATCHES requires 2 or 3 arguments".into(),
        });
    }
    let (Some(src), Some(pat)) = (
        require_text_arg(&values[0], "source")?,
        require_text_arg(&values[1], "pattern")?,
    ) else {
        return Ok(Vec::new());
    };
    let flags = match values.get(2) {
        None => None,
        Some(v) => match require_text_arg(v, "flags")? {
            Some(s) => Some(s),
            None => return Ok(Vec::new()),
        },
    };
    let metered = rc.metered();
    let base_bytes = held.bytes();
    if metered {
        held.grow(src.len().saturating_mul(2))?;
    }
    let rows = crate::funcs::pg_regexp_matches(rc, src, pat, flags)?;
    let mut items = Vec::with_capacity(rows.len().min(TABLE_FUNC_BATCH));
    let mut total_bytes = 0usize;
    for caps in rows {
        rc.check_cancel()?;
        let elems: Vec<Value> = caps
            .into_iter()
            .map(|c| c.map_or(Value::Null, |s| Value::text(&s)))
            .collect();
        let arr = rizzdb_core::ArrayVal::from_1d(rizzdb_core::ArrayElemType::Text, &elems)?;
        let v = Value::Array(arr);
        if metered {
            total_bytes = total_bytes.saturating_add(
                std::mem::size_of::<Value>()
                    .saturating_add(rizzdb_core::query_memory::value_bytes(&v)),
            );
            let target = base_bytes.saturating_add(total_bytes);
            if target > held.bytes() {
                held.grow(target - held.bytes())?;
            }
        }
        items.push(v);
    }
    Ok(items)
}

/// Evaluates `UNNEST(array)` into a metered list of element values.
pub(crate) fn eval_unnest_values(
    values: &[Value],
    elem_dt: DataType,
    rc: &dyn rizzdb_core::ctx::Resources,
    held: &mut rizzdb_core::ctx::Reservation<'_>,
) -> Result<Vec<Value>> {
    if values.len() != 1 {
        return Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: "UNNEST requires 1 argument".into(),
        });
    }
    let metered = rc.metered();
    match &values[0] {
        Value::Array(a) => {
            let card = a.cardinality();
            let est = a.byte_len().saturating_add(card.saturating_mul(24));
            if metered {
                held.grow(est)?;
            }
            let mut out = Vec::with_capacity(card.min(1 << 16));
            for (idx, v) in a.iter().enumerate() {
                if (idx & 0x3ff) == 0 {
                    rc.check_cancel()?;
                }
                out.push(v);
            }
            if metered {
                let actual: usize = out
                    .iter()
                    .map(|v| rizzdb_core::query_memory::value_bytes(v) + 16)
                    .sum();
                if actual > est {
                    held.grow(actual - est)?;
                }
            }
            Ok(out)
        }
        Value::Text(raw) => {
            let (parsed, _parse_guard) = crate::funcs::parse_pg_array_metered(rc, raw)?;
            let mut vals = Vec::with_capacity(parsed.elems.len().min(TABLE_FUNC_BATCH));
            for elem in parsed.elems {
                rc.check_cancel()?;
                let v = match elem {
                    None => Value::Null,
                    Some(s) => rizzdb_core::array::parse_pg_array_elem(elem_dt, &s)?,
                };
                if metered {
                    held.grow(
                        std::mem::size_of::<Value>()
                            .saturating_add(rizzdb_core::query_memory::value_bytes(&v)),
                    )?;
                }
                vals.push(v);
            }
            Ok(vals)
        }
        _ => Ok(Vec::new()),
    }
}

/// Evaluates `GENERATE_SUBSCRIPTS(array, dim [, reverse])` into a metered list of `INT4` values.
pub(crate) fn eval_generate_subscripts_values(
    values: &[Value],
    rc: &dyn rizzdb_core::ctx::Resources,
    held: &mut rizzdb_core::ctx::Reservation<'_>,
) -> Result<Vec<Value>> {
    if !(2..=3).contains(&values.len()) {
        return Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: "GENERATE_SUBSCRIPTS requires 2 or 3 arguments".into(),
        });
    }
    let Some(dim) = values[1].as_i64() else {
        return Ok(Vec::new());
    };
    let reverse = match values.get(2) {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Null) => return Ok(Vec::new()),
        Some(_) => {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::DatatypeMismatch,
                message: "GENERATE_SUBSCRIPTS reverse argument must be boolean".into(),
            });
        }
    };
    let Ok(dim_i32) = i32::try_from(dim) else {
        return Ok(Vec::new());
    };
    let bounds = match &values[0] {
        Value::Array(a) => (a.dim_lower(dim_i32), a.dim_upper(dim_i32)),
        Value::Text(raw) => {
            let (parsed, _parse_guard) = crate::funcs::parse_pg_array_metered(rc, raw)?;
            (parsed.dim_lower(dim_i32), parsed.dim_upper(dim_i32))
        }
        _ => return Ok(Vec::new()),
    };
    let (Some(lo), Some(hi)) = bounds else {
        return Ok(Vec::new());
    };
    if lo > hi {
        return Ok(Vec::new());
    }
    let count = usize::try_from(i64::from(hi) - i64::from(lo) + 1).unwrap_or(0);
    if rc.metered() {
        held.grow(count.saturating_mul(std::mem::size_of::<Value>()))?;
    }
    let mut out = Vec::with_capacity(count.min(1 << 16));
    if reverse {
        for (idx, v) in (lo..=hi).rev().enumerate() {
            if (idx & 0x3ff) == 0 {
                rc.check_cancel()?;
            }
            out.push(Value::Int32(v));
        }
    } else {
        for (idx, v) in (lo..=hi).enumerate() {
            if (idx & 0x3ff) == 0 {
                rc.check_cancel()?;
            }
            out.push(Value::Int32(v));
        }
    }
    Ok(out)
}
