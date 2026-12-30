//! Table-valued function execution (`GENERATE_SERIES`, `UNNEST`, `GENERATE_SUBSCRIPTS`,
//! `PG_PARTITION_ANCESTORS`) in `FROM` clauses.

use rizzdb_core::{Column, DataType, Error, Result, ResultBatch, Value};
use rizzdb_sql::{BoundFrom, TypedExpr};

use crate::expr::Env;
use crate::select;

/// The most rows `generate_series` yields.
const SERIES_MAX_ROWS: usize = 1_000_000;

/// Rows per output batch of a table function.
const TABLE_FUNC_BATCH: usize = 1024;

#[derive(Clone, Debug)]
pub(crate) struct TableFunc {
    pub(crate) name: String,
    pub(crate) args: Vec<TypedExpr>,
    with_ordinality: bool,
    col_type: DataType,
}

/// Plans `f` as a [`super::Statement::TableFunc`] when covered by the engine.
pub(crate) fn table_func(f: &BoundFrom) -> Option<super::Statement> {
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
        _ => false,
    };
    if !ok || !args.iter().all(select::covered) || args.iter().any(reads_row) {
        return None;
    }
    Some(super::Statement::TableFunc(Box::new(TableFunc {
        name: name.clone(),
        args: args.clone(),
        with_ordinality: *with_ordinality,
        col_type,
    })))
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
        let mut values = Vec::with_capacity(self.args.len());
        for a in &self.args {
            values.push(crate::expr::eval_row(a, &[], &[], &env)?);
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
        let items = match &values[0] {
            Value::Array(a) => {
                let vals = a.decode_values();
                if env.rc.metered() {
                    let bytes: usize = vals
                        .iter()
                        .map(|v| {
                            std::mem::size_of::<Value>()
                                .saturating_add(rizzdb_core::query_memory::value_bytes(v))
                        })
                        .fold(0usize, usize::saturating_add);
                    held.grow(bytes)?;
                }
                vals
            }
            Value::Text(raw) => {
                let (parsed, _parse_guard) = crate::funcs::parse_pg_array_metered(env.rc, raw)?;
                let mut vals = Vec::with_capacity(parsed.elems.len().min(TABLE_FUNC_BATCH));
                for elem in parsed.elems {
                    env.rc.check_cancel()?;
                    let v = match elem {
                        None => Value::Null,
                        Some(s) => rizzdb_core::array::parse_pg_array_elem(elem_dt, &s)?,
                    };
                    if env.rc.metered() {
                        held.grow(
                            std::mem::size_of::<Value>()
                                .saturating_add(rizzdb_core::query_memory::value_bytes(&v)),
                        )?;
                    }
                    vals.push(v);
                }
                vals
            }
            _ => return Ok(Box::new(std::iter::empty())),
        };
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
        let Some(dim) = values[1].as_i64() else {
            return Ok(Box::new(std::iter::empty()));
        };
        let reverse = match values.get(2) {
            None => false,
            Some(Value::Bool(b)) => *b,
            Some(Value::Null) => return Ok(Box::new(std::iter::empty())),
            Some(_) => {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::DatatypeMismatch,
                    message: "GENERATE_SUBSCRIPTS reverse argument must be boolean".into(),
                });
            }
        };
        let Ok(dim_i32) = i32::try_from(dim) else {
            return Ok(Box::new(std::iter::empty()));
        };
        let mut held = rizzdb_core::ctx::Reservation::new(env.rc);
        let subs: Vec<Value> = match &values[0] {
            Value::Array(a) => match (a.dim_lower(dim_i32), a.dim_upper(dim_i32)) {
                (Some(lo), Some(hi)) => {
                    let count = hi.saturating_sub(lo).saturating_add(1).max(0) as usize;
                    if env.rc.metered() {
                        held.grow(count.saturating_mul(std::mem::size_of::<Value>()))?;
                    }
                    if reverse {
                        (lo..=hi).rev().map(Value::Int32).collect()
                    } else {
                        (lo..=hi).map(Value::Int32).collect()
                    }
                }
                _ => Vec::new(),
            },
            Value::Text(raw) => {
                let (parsed, _parse_guard) = crate::funcs::parse_pg_array_metered(env.rc, raw)?;
                match (parsed.dim_lower(dim_i32), parsed.dim_upper(dim_i32)) {
                    (Some(lo), Some(hi)) => {
                        let count = hi.saturating_sub(lo).saturating_add(1).max(0) as usize;
                        if env.rc.metered() {
                            held.grow(count.saturating_mul(std::mem::size_of::<Value>()))?;
                        }
                        if reverse {
                            (lo..=hi).rev().map(Value::Int32).collect()
                        } else {
                            (lo..=hi).map(Value::Int32).collect()
                        }
                    }
                    _ => Vec::new(),
                }
            }
            _ => return Ok(Box::new(std::iter::empty())),
        };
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
        let with_ordinality = self.with_ordinality;
        let in_bounds = move |cur: rizzdb_core::TimestampMicros| {
            (step_pos && cur <= stop) || (!step_pos && cur >= stop)
        };
        let mut next = Some(start);
        let mut rows = 0usize;
        Ok(Box::new(std::iter::from_fn(move || {
            let mut cur = next?;
            if !in_bounds(cur) {
                return None;
            }
            if let Err(e) = env.rc.check_cancel() {
                next = None;
                return Some(Err(e));
            }
            let mut col = Column::with_capacity(col_type, TABLE_FUNC_BATCH);
            let mut ord = Column::with_capacity(DataType::Int64, TABLE_FUNC_BATCH);
            while col.len() < TABLE_FUNC_BATCH && in_bounds(cur) {
                if rows >= SERIES_MAX_ROWS {
                    next = None;
                    return Some(Err(Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::Syntax,
                        message: "generate_series exceeded row limit".into(),
                    }));
                }
                rows += 1;
                col.push(&Value::from_timestamp_for(col_type, cur));
                if with_ordinality {
                    ord.push_i64(rows as i64);
                }
                match Value::step_temporal_for(col_type, cur, step, env.rc.time_zone()) {
                    Ok(n) => cur = n,
                    Err(_) => {
                        next = None;
                        return Some(Ok(finish_tf_batch(col, ord, with_ordinality)));
                    }
                }
            }
            next = Some(cur);
            Some(Ok(finish_tf_batch(col, ord, with_ordinality)))
        })))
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
        let col_type = self.col_type;
        let with_ordinality = self.with_ordinality;
        let step_pos = step.units() > 0;
        let in_bounds = move |cur: rizzdb_core::Decimal| {
            let ord = cur.cmp_mixed(stop);
            if step_pos {
                ord != std::cmp::Ordering::Greater
            } else {
                ord != std::cmp::Ordering::Less
            }
        };
        let mut next = Some(start);
        let mut rows = 0usize;
        Ok(Box::new(std::iter::from_fn(move || {
            let mut cur = next?;
            if !in_bounds(cur) {
                return None;
            }
            if let Err(e) = env.rc.check_cancel() {
                next = None;
                return Some(Err(e));
            }
            let mut col = Column::with_capacity(col_type, TABLE_FUNC_BATCH);
            let mut ord = Column::with_capacity(DataType::Int64, TABLE_FUNC_BATCH);
            while col.len() < TABLE_FUNC_BATCH && in_bounds(cur) {
                if rows >= SERIES_MAX_ROWS {
                    next = None;
                    return Some(Err(Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::Syntax,
                        message: "generate_series exceeded row limit".into(),
                    }));
                }
                rows += 1;
                let scaled = match cur.rescale(scale) {
                    Ok(d) => d,
                    Err(e) => {
                        next = None;
                        return Some(Err(e));
                    }
                };
                col.push(&Value::from_decimal(scaled));
                if with_ordinality {
                    ord.push_i64(rows as i64);
                }
                match cur.checked_add_mixed(step) {
                    Ok(n) => cur = n,
                    Err(_) => {
                        next = None;
                        return Some(Ok(finish_tf_batch(col, ord, with_ordinality)));
                    }
                }
            }
            next = Some(cur);
            Some(Ok(finish_tf_batch(col, ord, with_ordinality)))
        })))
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
        let with_ordinality = self.with_ordinality;
        let in_bounds = move |cur: i64| (step > 0 && cur <= stop) || (step < 0 && cur >= stop);
        let mut next = Some(start);
        let mut rows = 0usize;
        Ok(Box::new(std::iter::from_fn(move || {
            let mut cur = next?;
            if !in_bounds(cur) {
                return None;
            }
            if let Err(e) = env.rc.check_cancel() {
                next = None;
                return Some(Err(e));
            }
            let mut col = Column::with_capacity(col_type, TABLE_FUNC_BATCH);
            let mut ord = Column::with_capacity(DataType::Int64, TABLE_FUNC_BATCH);
            while col.len() < TABLE_FUNC_BATCH && in_bounds(cur) {
                if rows >= SERIES_MAX_ROWS {
                    next = None;
                    return Some(Err(Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::Syntax,
                        message: "generate_series exceeded row limit".into(),
                    }));
                }
                rows += 1;
                if col_type == DataType::Int32 {
                    let Ok(v) = i32::try_from(cur) else {
                        next = None;
                        return Some(Err(Error::NumericOverflow));
                    };
                    col.push_i32(v);
                } else {
                    col.push_i64(cur);
                }
                if with_ordinality {
                    ord.push_i64(rows as i64);
                }
                match cur.checked_add(step) {
                    Some(n) => cur = n,
                    None => {
                        next = None;
                        return Some(Ok(finish_tf_batch(col, ord, with_ordinality)));
                    }
                }
            }
            next = Some(cur);
            Some(Ok(finish_tf_batch(col, ord, with_ordinality)))
        })))
    }
}

fn finish_tf_batch(col: Column, ord: Column, with_ordinality: bool) -> ResultBatch {
    if with_ordinality {
        ResultBatch::new(vec![col, ord])
    } else {
        ResultBatch::new(vec![col])
    }
}

fn stream_table_func_values<'a>(
    items: Vec<Value>,
    col_type: DataType,
    with_ordinality: bool,
    env: Env<'a>,
    _held: rizzdb_core::ctx::Reservation<'a>,
) -> Box<dyn Iterator<Item = Result<ResultBatch>> + 'a> {
    let mut pos = 0usize;
    Box::new(std::iter::from_fn(move || {
        let _keep_held = &_held;
        if pos >= items.len() {
            return None;
        }
        if let Err(e) = env.rc.check_cancel() {
            pos = items.len();
            return Some(Err(e));
        }
        let end = (pos + TABLE_FUNC_BATCH).min(items.len());
        let mut col = Column::with_capacity(col_type, end - pos);
        let mut ord = Column::with_capacity(DataType::Int64, end - pos);
        for (offset, v) in items[pos..end].iter().enumerate() {
            if let Err(e) = col.try_push(v) {
                pos = items.len();
                return Some(Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::Syntax,
                    message: e.to_string(),
                }));
            }
            if with_ordinality {
                ord.push_i64((pos + offset + 1) as i64);
            }
        }
        pos = end;
        Some(Ok(finish_tf_batch(col, ord, with_ordinality)))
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
            |s| rizzdb_core::json::json_array_elements(s, as_text),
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
                Ok(rizzdb_core::json::json_object_keys(s)?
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
        let pairs = rizzdb_core::json::json_each(src, as_text)?;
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
        let mut pos = 0usize;
        Ok(Box::new(std::iter::from_fn(move || {
            let _keep_held = &held;
            if pos >= pairs.len() {
                return None;
            }
            if let Err(e) = env.rc.check_cancel() {
                pos = pairs.len();
                return Some(Err(e));
            }
            let end = (pos + TABLE_FUNC_BATCH).min(pairs.len());
            let mut kcol = Column::with_capacity(DataType::Text, end - pos);
            let mut vcol = Column::with_capacity(val_ty, end - pos);
            let mut ord = Column::with_capacity(DataType::Int64, end - pos);
            for (offset, (k, v)) in pairs[pos..end].iter().enumerate() {
                if let Err(e) = kcol
                    .try_push(&Value::text(k))
                    .and_then(|()| vcol.try_push(v))
                {
                    pos = pairs.len();
                    return Some(Err(Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::Syntax,
                        message: e.to_string(),
                    }));
                }
                if with_ordinality {
                    ord.push_i64((pos + offset + 1) as i64);
                }
            }
            pos = end;
            let cols = if with_ordinality {
                vec![kcol, vcol, ord]
            } else {
                vec![kcol, vcol]
            };
            Some(Ok(ResultBatch::new(cols)))
        })))
    }
}
