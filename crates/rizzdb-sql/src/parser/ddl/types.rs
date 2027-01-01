//! SQL data type, array suffix, interval qualifier, and type-modifier parsing.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use super::super::*;

impl<'a> Parser<'a> {
    pub(in crate::parser) fn parse_data_type(&mut self) -> Result<DataType> {
        self.parse_column_data_type_with_bound().map(|(dt, _)| dt)
    }

    pub(in crate::parser) fn parse_column_data_type_with_bound(
        &mut self,
    ) -> Result<(DataType, Option<ColumnTypeBound>)> {
        let (dt, bound) = self.parse_data_type_with_bound()?;
        let mut array_dims = 0usize;
        loop {
            if self.consume_if(&Token::LBracket) {
                // Accept optional dimension length like `INT[3]` (PostgreSQL ignores declared bounds).
                if matches!(self.peek(), Some(Token::Int(_))) {
                    self.pos += 1;
                }
                self.expect(&Token::RBracket)?;
                array_dims += 1;
            } else if self.eat_kw("ARRAY") {
                if self.consume_if(&Token::LBracket) {
                    if matches!(self.peek(), Some(Token::Int(_))) {
                        self.pos += 1;
                    }
                    self.expect(&Token::RBracket)?;
                }
                array_dims += 1;
            } else {
                break;
            }
            if array_dims > rizzdb_core::array::MAX_ARRAY_DIMS {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::Syntax,
                    message: "array dimensions exceed maximum (6)".to_owned(),
                });
            }
        }
        if array_dims > 0 {
            let arr_dt = DataType::array_of(dt)
                .ok_or_else(|| self.err(format!("cannot create array of type {dt:?}")))?;
            Ok((arr_dt, None))
        } else {
            Ok((dt, bound))
        }
    }

    pub(in crate::parser) fn parse_data_type_with_bound(
        &mut self,
    ) -> Result<(DataType, Option<ColumnTypeBound>)> {
        // Accept optional `pg_catalog.` schema qualifier before built-in type names (docs/internals/sql-and-types.md).
        if self.is_kw("PG_CATALOG") && self.peek_next() == Some(&Token::Dot) {
            self.pos += 2;
        }
        let save = self.pos;
        if let Some(res) = self.try_parse_builtin_data_type_with_bound()? {
            return Ok(res);
        }
        self.pos = save;
        let name = self.parse_ident()?;
        Err(self.err(format!("unknown data type {name:?}")))
    }

    pub(in crate::parser) fn try_parse_builtin_data_type_with_bound(
        &mut self,
    ) -> Result<Option<(DataType, Option<ColumnTypeBound>)>> {
        let name = self.parse_ident()?;
        // Multi-word standard PostgreSQL type spellings.
        if name.eq_ignore_ascii_case("DOUBLE") {
            let _ = self.eat_kw("PRECISION");
            return Ok(Some((DataType::Float64, None)));
        }
        if name.eq_ignore_ascii_case("CHARACTER") {
            let varying = self.eat_kw("VARYING");
            let len = self.parse_optional_type_len(if varying {
                "character varying"
            } else {
                "character"
            })?;
            let bound = if varying {
                len.map(ColumnTypeBound::Varchar)
            } else {
                Some(ColumnTypeBound::Char(len.unwrap_or(1)))
            };
            return Ok(Some((DataType::Text, bound)));
        }
        if name.eq_ignore_ascii_case("VARCHAR") {
            let len = self.parse_optional_type_len("character varying")?;
            return Ok(Some((DataType::Text, len.map(ColumnTypeBound::Varchar))));
        }
        if name.eq_ignore_ascii_case("CHAR") {
            let len = self.parse_optional_type_len("character")?;
            return Ok(Some((
                DataType::Text,
                Some(ColumnTypeBound::Char(len.unwrap_or(1))),
            )));
        }
        if name.eq_ignore_ascii_case("BPCHAR") {
            let len = self.parse_optional_type_len("character")?;
            return Ok(Some((DataType::Text, len.map(ColumnTypeBound::Char))));
        }
        if name.eq_ignore_ascii_case("TIMESTAMP") {
            let _ = self.parse_optional_type_len("timestamp")?;
            let with_tz = if self.eat_kw("WITH") {
                self.expect_kw("TIME")?;
                self.expect_kw("ZONE")?;
                true
            } else if self.eat_kw("WITHOUT") {
                self.expect_kw("TIME")?;
                self.expect_kw("ZONE")?;
                false
            } else {
                false
            };
            return Ok(Some((
                if with_tz {
                    DataType::Timestamptz
                } else {
                    DataType::from_sql_name("TIMESTAMP").expect("TIMESTAMP is a core type")
                },
                None,
            )));
        }
        if name.eq_ignore_ascii_case("TIMESTAMPTZ") {
            let _ = self.parse_optional_type_len("timestamp")?;
            return Ok(Some((DataType::Timestamptz, None)));
        }
        if name.eq_ignore_ascii_case("TIME") {
            let _ = self.parse_optional_type_len("time")?;
            if self.eat_kw("WITH") {
                self.expect_kw("TIME")?;
                self.expect_kw("ZONE")?;
                return Err(Error::Unsupported {
                    message: "TIME WITH TIME ZONE (timetz) is not supported; use TIME WITHOUT TIME ZONE or TIMESTAMPTZ".to_owned(),
                });
            }
            if self.eat_kw("WITHOUT") {
                self.expect_kw("TIME")?;
                self.expect_kw("ZONE")?;
            }
            return Ok(Some((DataType::Time, None)));
        }
        if name.eq_ignore_ascii_case("TIMETZ") {
            let _ = self.parse_optional_type_len("time")?;
            return Err(Error::Unsupported {
                message: "TIME WITH TIME ZONE (timetz) is not supported; use TIME WITHOUT TIME ZONE or TIMESTAMPTZ".to_owned(),
            });
        }
        if name.eq_ignore_ascii_case("INTERVAL") {
            if self.peek() == Some(&Token::LParen) {
                let _ = self.parse_optional_type_len("interval")?;
            } else {
                let _ = self.parse_optional_interval_fields()?;
                if self.peek() == Some(&Token::LParen) {
                    let _ = self.parse_optional_type_len("interval")?;
                }
            }
            return Ok(Some((DataType::Interval, None)));
        }
        if let Some(dt) = DataType::from_sql_name(&name) {
            return Ok(Some((dt, None)));
        }
        if name.eq_ignore_ascii_case("DECIMAL") || name.eq_ignore_ascii_case("NUMERIC") {
            if !self.consume_if(&Token::LParen) {
                return DataType::decimal(18, 6).map(|dt| Some((dt, None)));
            }
            let parse_mod_int = |p: &mut Self, label: &str| -> Result<(bool, u64)> {
                let neg = p.consume_if(&Token::Minus);
                match p.bump() {
                    Some(Token::Int(v)) => Ok((neg, v)),
                    Some(Token::Decimal(s))
                        if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) =>
                    {
                        Ok((neg, u64::MAX))
                    }
                    other => Err(p.err(format!("expected {label}, found {other:?}"))),
                }
            };
            let (p_neg, p_mag) = parse_mod_int(self, "precision")?;
            let (s_neg, s_mag) = if self.consume_if(&Token::Comma) {
                parse_mod_int(self, "scale")?
            } else {
                (false, 0)
            };
            self.expect(&Token::RParen)?;
            let bad_param = || Error::InvalidParameterValue {
                message: format!(
                    "Decimal({}{p_mag}, {}{s_mag}): needs 1 ≤ p ≤ {} and s ≤ p",
                    if p_neg { "-" } else { "" },
                    if s_neg { "-" } else { "" },
                    rizzdb_core::types::MAX_DECIMAL_PRECISION
                ),
            };
            if p_neg || s_neg {
                return Err(bad_param());
            }
            let precision = u8::try_from(p_mag).map_err(|_| bad_param())?;
            let scale = u8::try_from(s_mag).map_err(|_| bad_param())?;
            return DataType::decimal(precision, scale).map(|dt| Some((dt, None)));
        }
        Ok(None)
    }

    /// Parses an optional PostgreSQL `INTERVAL` field qualifier (`YEAR`, `YEAR TO MONTH`,
    /// `DAY TO SECOND`, etc.), returning `None` if no qualifier keyword is present.
    pub(in crate::parser) fn parse_optional_interval_fields(
        &mut self,
    ) -> Result<Option<rizzdb_core::IntervalFields>> {
        use rizzdb_core::IntervalFields;
        if self.eat_kw("YEAR") {
            if self.eat_kw("TO") {
                self.expect_kw("MONTH")?;
                return Ok(Some(IntervalFields::YearToMonth));
            }
            return Ok(Some(IntervalFields::Year));
        }
        if self.eat_kw("MONTH") {
            return Ok(Some(IntervalFields::Month));
        }
        if self.eat_kw("DAY") {
            if self.eat_kw("TO") {
                if self.eat_kw("HOUR") {
                    return Ok(Some(IntervalFields::DayToHour));
                }
                if self.eat_kw("MINUTE") {
                    return Ok(Some(IntervalFields::DayToMinute));
                }
                if self.eat_kw("SECOND") {
                    return Ok(Some(IntervalFields::DayToSecond));
                }
                return Err(self.err("expected HOUR, MINUTE, or SECOND after DAY TO"));
            }
            return Ok(Some(IntervalFields::Day));
        }
        if self.eat_kw("HOUR") {
            if self.eat_kw("TO") {
                if self.eat_kw("MINUTE") {
                    return Ok(Some(IntervalFields::HourToMinute));
                }
                if self.eat_kw("SECOND") {
                    return Ok(Some(IntervalFields::HourToSecond));
                }
                return Err(self.err("expected MINUTE or SECOND after HOUR TO"));
            }
            return Ok(Some(IntervalFields::Hour));
        }
        if self.eat_kw("MINUTE") {
            if self.eat_kw("TO") {
                self.expect_kw("SECOND")?;
                return Ok(Some(IntervalFields::MinuteToSecond));
            }
            return Ok(Some(IntervalFields::Minute));
        }
        if self.eat_kw("SECOND") {
            return Ok(Some(IntervalFields::Second));
        }
        Ok(None)
    }

    pub(in crate::parser) fn parse_optional_type_len(
        &mut self,
        type_label: &str,
    ) -> Result<Option<u32>> {
        if !self.consume_if(&Token::LParen) {
            return Ok(None);
        }
        let neg = self.consume_if(&Token::Minus);
        let mag = match self.bump() {
            Some(Token::Int(v)) => v,
            Some(Token::Decimal(s)) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => {
                u64::MAX
            }
            other => {
                return Err(self.err(format!("expected type length integer, found {other:?}")));
            }
        };
        self.expect(&Token::RParen)?;
        if matches!(type_label, "timestamp" | "time" | "interval") {
            if neg || mag > 6 {
                return Err(Error::InvalidParameterValue {
                    message: format!(
                        "{}({}{mag}): precision must be 0..=6",
                        type_label.to_ascii_uppercase(),
                        if neg { "-" } else { "" }
                    ),
                });
            }
            return Ok(Some(mag as u32));
        }
        let max_len = match type_label {
            "character" => rizzdb_core::MAX_CHAR_LEN,
            "character varying" => rizzdb_core::MAX_VARCHAR_LEN,
            _ => rizzdb_core::MAX_VARCHAR_LEN,
        };
        if neg || mag == 0 {
            return Err(Error::InvalidParameterValue {
                message: format!(
                    "length for type {type_label} must be at least 1 (got {}{mag})",
                    if neg { "-" } else { "" }
                ),
            });
        }
        if mag > u64::from(max_len) {
            return Err(Error::InvalidParameterValue {
                message: format!(
                    "length for type {type_label} cannot exceed {max_len} (got {mag})"
                ),
            });
        }
        Ok(Some(mag as u32))
    }
}
