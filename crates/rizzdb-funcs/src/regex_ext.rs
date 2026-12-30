//! Linear-time PikeVM capture matching and PostgreSQL regex functions:
//! `regexp_replace`, `regexp_match`, and `regexp_matches`.

use rizzdb_core::ctx::Resources;
use rizzdb_core::{ArrayElemType, Error, Result, Value};

use super::array::build_pg_array_values;
use super::regex::{CompiledRegex, Inst, RegexOpts, compile_regex_with_opts};
use super::{MAX_SCALAR_STRING_BYTES, invalid, reserve_scalar_bytes, value_data_type};

const MAX_REGEX_MATCHES: usize = 100_000;

fn param_err(message: impl Into<String>) -> Error {
    Error::InvalidParameterValue {
        message: message.into(),
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct PgReFlags {
    opts: RegexOpts,
    global: bool,
}

fn parse_pg_re_flags(flag_str: Option<&str>, allow_global: bool) -> Result<PgReFlags> {
    let mut out = PgReFlags::default();
    let Some(flags) = flag_str else {
        return Ok(out);
    };
    for ch in flags.chars() {
        match ch {
            'g' => {
                if !allow_global {
                    return Err(param_err(
                        "regexp_match() does not support the \"g\" option",
                    ));
                }
                out.global = true;
            }
            'i' => out.opts.case_insensitive = true,
            'c' => out.opts.case_insensitive = false,
            'n' | 'm' => {
                out.opts.dot_no_newline = true;
                out.opts.line_anchors = true;
            }
            'p' => {
                out.opts.dot_no_newline = true;
                out.opts.line_anchors = false;
            }
            'w' => {
                out.opts.dot_no_newline = false;
                out.opts.line_anchors = true;
            }
            's' => {
                out.opts.dot_no_newline = false;
                out.opts.line_anchors = false;
            }
            'x' => out.opts.expanded = true,
            't' => out.opts.expanded = false,
            'e' | 'b' | 'q' => {
                // Default ARE / ERE compatibility flags accepted by PG.
            }
            other => {
                return Err(param_err(format!(
                    "invalid regular expression option: {other:?}"
                )));
            }
        }
    }
    Ok(out)
}

/// Linear-time PikeVM capture match starting at or after `search_start` (byte offset into `text`).
///
/// Returns `Ok(Some(slots))` where `slots.len() == (num_captures + 1) * 2` holding start/end byte
/// offsets (with `slots[0..2]` = full match, `slots[2*k..2*k+2]` = capture group `k`).
fn pike_find_first(
    re: &CompiledRegex,
    rc: &dyn Resources,
    text: &str,
    search_start: usize,
) -> Result<Option<Vec<Option<usize>>>> {
    let n_slots = (usize::from(re.num_captures) + 1) * 2;
    let n_states = re.insts.len();
    let mut curr: Vec<(u32, Vec<Option<usize>>)> = Vec::new();
    let mut next: Vec<(u32, Vec<Option<usize>>)> = Vec::new();
    let mut seen: Vec<u32> = vec![0; n_states];
    let mut epoch: u32 = 0;

    let mut best: Option<Vec<Option<usize>>> = None;

    // Collect (byte_offset, char) for the suffix starting at `search_start`.
    let slice = &text[search_start..];
    let mut char_positions: Vec<(usize, char)> = Vec::new();
    for (rel, ch) in slice.char_indices() {
        char_positions.push((search_start + rel, ch));
    }
    let end_byte = text.len();

    let is_line_start = |pos: usize| -> bool {
        if pos == 0 {
            true
        } else {
            re.line_anchors && text.as_bytes().get(pos.wrapping_sub(1)) == Some(&b'\n')
        }
    };
    let is_line_end = |pos: usize| -> bool {
        if pos == end_byte {
            true
        } else {
            re.line_anchors && text.as_bytes().get(pos) == Some(&b'\n')
        }
    };

    #[allow(clippy::too_many_arguments)]
    fn add_thread(
        re: &CompiledRegex,
        start_pc: u32,
        slots: Vec<Option<usize>>,
        pos: usize,
        at_start: bool,
        at_end: bool,
        out: &mut Vec<(u32, Vec<Option<usize>>)>,
        seen: &mut [u32],
        epoch: u32,
        best: &mut Option<Vec<Option<usize>>>,
    ) -> bool {
        // Explicit stack preserves left-to-right Split priority (push second branch first so first
        // branch pops first).
        let mut stack: Vec<(u32, Vec<Option<usize>>)> = vec![(start_pc, slots)];
        while let Some((pc, mut cur_slots)) = stack.pop() {
            let idx = pc as usize;
            if seen[idx] == epoch {
                continue;
            }
            seen[idx] = epoch;
            match re.insts[idx] {
                Inst::Match => {
                    *best = Some(cur_slots);
                    return true;
                }
                Inst::Jump(target) => {
                    stack.push((target, cur_slots));
                }
                Inst::Split(a, b) => {
                    stack.push((b, cur_slots.clone()));
                    stack.push((a, cur_slots));
                }
                Inst::Save(slot) => {
                    if let Some(s) = cur_slots.get_mut(usize::from(slot)) {
                        *s = Some(pos);
                    }
                    stack.push((pc + 1, cur_slots));
                }
                Inst::StartAnchor => {
                    if at_start {
                        stack.push((pc + 1, cur_slots));
                    }
                }
                Inst::EndAnchor => {
                    if at_end {
                        stack.push((pc + 1, cur_slots));
                    }
                }
                Inst::Char(_) | Inst::Any | Inst::Class(_) => {
                    out.push((pc, cur_slots));
                }
            }
        }
        false
    }

    for step in 0..=char_positions.len() {
        if step & 0xff == 0 {
            rc.check_cancel()?;
        }
        let pos = if step < char_positions.len() {
            char_positions[step].0
        } else {
            end_byte
        };
        let at_start = is_line_start(pos);
        let at_end = is_line_end(pos);

        // Start a new match attempt at `pos` only if we haven't already found a match (leftmost-
        // first semantics: earlier-starting threads have strictly higher priority).
        epoch = epoch.wrapping_add(1);
        if epoch == 0 {
            seen.fill(0);
            epoch = 1;
        }
        let prev_curr = std::mem::take(&mut curr);
        let mut matched_this_step = false;
        for (pc, slots) in prev_curr {
            if add_thread(
                re, pc, slots, pos, at_start, at_end, &mut curr, &mut seen, epoch, &mut best,
            ) {
                matched_this_step = true;
                break;
            }
        }
        if !matched_this_step && best.is_none() {
            // alloc-bounded: n_slots <= (MAX_CAPTURES + 1) * 2
            let init = vec![None; n_slots.min(1024)];
            let _ = add_thread(
                re, 0, init, pos, at_start, at_end, &mut curr, &mut seen, epoch, &mut best,
            );
        }

        if step == char_positions.len() {
            break;
        }
        if curr.is_empty() && best.is_some() {
            break;
        }

        let raw_ch = char_positions[step].1;
        let next_pos = if step + 1 < char_positions.len() {
            char_positions[step + 1].0
        } else {
            end_byte
        };
        let next_at_start = is_line_start(next_pos);
        let next_at_end = is_line_end(next_pos);
        let cmp_ch = if re.case_insensitive {
            raw_ch.to_ascii_lowercase()
        } else {
            raw_ch
        };

        next.clear();
        epoch = epoch.wrapping_add(1);
        if epoch == 0 {
            seen.fill(0);
            epoch = 1;
        }
        for (pc, slots) in curr.drain(..) {
            let ok = match re.insts[pc as usize] {
                Inst::Char(expected) => {
                    if re.case_insensitive && !raw_ch.is_ascii() {
                        raw_ch.to_lowercase().next() == Some(expected)
                    } else {
                        cmp_ch == expected
                    }
                }
                Inst::Any => !(re.dot_no_newline && raw_ch == '\n'),
                Inst::Class(cid) => {
                    let cls = &re.classes[cid as usize];
                    let base = if re.case_insensitive {
                        cls.matches_case_insensitive(raw_ch)
                    } else {
                        cls.matches(raw_ch)
                    };
                    if re.dot_no_newline && cls.negated && raw_ch == '\n' {
                        false
                    } else {
                        base
                    }
                }
                _ => false,
            };
            if ok {
                // Record best match if stepping reaches `Match` at `next_pos` (handled on next
                // iteration's epsilon closure? Better: push `(pc + 1, slots)` directly so
                // left-to-right priority holds at `next_pos`!).
                let _ = (next_at_start, next_at_end);
                next.push((pc + 1, slots));
            }
        }
        std::mem::swap(&mut curr, &mut next);
    }

    Ok(best)
}

fn find_all_matches(
    re: &CompiledRegex,
    rc: &dyn Resources,
    text: &str,
    start_byte: usize,
    global: bool,
) -> Result<Vec<Vec<Option<usize>>>> {
    let mut out = Vec::new();
    let mut pos = start_byte;
    while pos <= text.len() {
        rc.check_cancel()?;
        let Some(slots) = pike_find_first(re, rc, text, pos)? else {
            break;
        };
        let m_start = slots[0].unwrap_or(pos);
        let m_end = slots[1].unwrap_or(m_start);
        out.push(slots);
        if !global {
            break;
        }
        if out.len() >= MAX_REGEX_MATCHES {
            return Err(invalid(format!(
                "regular expression match count exceeded limit ({MAX_REGEX_MATCHES})"
            )));
        }
        if m_end > m_start {
            pos = m_end;
        } else {
            // Advance by one UTF-8 character after a zero-width match to guarantee progress.
            match text[m_end..].chars().next() {
                Some(ch) => pos = m_end + ch.len_utf8(),
                None => break,
            }
        }
    }
    Ok(out)
}

fn extract_capture_row(
    text: &str,
    slots: &[Option<usize>],
    num_captures: u16,
) -> Vec<Option<String>> {
    if num_captures == 0 {
        let full = slots
            .first()
            .copied()
            .flatten()
            .zip(slots.get(1).copied().flatten())
            .map(|(s, e)| text[s..e].to_owned());
        return vec![full];
    }
    // alloc-bounded: num_captures <= MAX_CAPTURES
    let mut row = Vec::with_capacity(usize::from(num_captures).min(512));
    for g in 1..=usize::from(num_captures) {
        let cap = slots
            .get(g * 2)
            .copied()
            .flatten()
            .zip(slots.get(g * 2 + 1).copied().flatten())
            .map(|(s, e)| text[s..e].to_owned());
        row.push(cap);
    }
    row
}

fn expand_replacement(
    out: &mut String,
    repl: &str,
    text: &str,
    slots: &[Option<usize>],
    num_captures: u16,
) -> Result<()> {
    let bytes = repl.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            let next = bytes[i + 1];
            match next {
                b'\\' => {
                    out.push('\\');
                    i += 2;
                }
                b'&' => {
                    if let (Some(s), Some(e)) = (slots[0], slots[1]) {
                        out.push_str(&text[s..e]);
                    }
                    i += 2;
                }
                b'1'..=b'9' => {
                    let g = usize::from(next - b'0');
                    if g <= usize::from(num_captures)
                        && let (Some(s), Some(e)) = (
                            slots.get(g * 2).copied().flatten(),
                            slots.get(g * 2 + 1).copied().flatten(),
                        )
                    {
                        out.push_str(&text[s..e]);
                    }
                    i += 2;
                }
                _ => {
                    let ch = repl[i..].chars().next().expect("valid utf8");
                    out.push(ch);
                    i += ch.len_utf8();
                }
            }
        } else {
            let ch = repl[i..].chars().next().expect("valid utf8");
            out.push(ch);
            i += ch.len_utf8();
        }
        if out.len() > MAX_SCALAR_STRING_BYTES {
            return Err(invalid(format!(
                "REGEXP_REPLACE output exceeds maximum scalar string length ({MAX_SCALAR_STRING_BYTES} bytes)"
            )));
        }
    }
    Ok(())
}

/// Executes PostgreSQL `regexp_matches(source, pattern [, flags])`, returning 0..N rows of
/// `TEXT[]` capture arrays (used by `rizzdb-exec` `TableFunc` and `ProjectSet`).
pub fn pg_regexp_matches(
    rc: &dyn Resources,
    source: &str,
    pattern: &str,
    flags: Option<&str>,
) -> Result<Vec<Vec<Option<String>>>> {
    let parsed = parse_pg_re_flags(flags, true)?;
    let re = compile_regex_with_opts(rc, pattern, parsed.opts)?;
    let matches = find_all_matches(&re, rc, source, 0, parsed.global)?;
    let mut rows = Vec::with_capacity(matches.len());
    for slots in matches {
        rows.push(extract_capture_row(source, &slots, re.num_captures));
    }
    Ok(rows)
}

pub(super) fn try_eval(name: &str, args: &[Value], rc: &dyn Resources) -> Option<Result<Value>> {
    match name {
        "REGEXP_REPLACE" => Some(eval_regexp_replace(args, rc)),
        "REGEXP_MATCH" => Some(eval_regexp_match(args, rc)),
        _ => None,
    }
}

fn eval_regexp_match(args: &[Value], rc: &dyn Resources) -> Result<Value> {
    if args.len() != 2 && args.len() != 3 {
        return Err(invalid("REGEXP_MATCH requires 2 or 3 arguments"));
    }
    if args.iter().any(|v| matches!(v, Value::Null)) {
        return Ok(Value::Null);
    }
    let Value::Text(source) = &args[0] else {
        return Err(invalid(format!(
            "REGEXP_MATCH first argument must be text, found {:?}",
            value_data_type(&args[0])
        )));
    };
    let Value::Text(pattern) = &args[1] else {
        return Err(invalid(format!(
            "REGEXP_MATCH second argument must be text, found {:?}",
            value_data_type(&args[1])
        )));
    };
    let flags = if args.len() == 3 {
        let Value::Text(f) = &args[2] else {
            return Err(invalid("REGEXP_MATCH flags argument must be text"));
        };
        Some(f.as_ref())
    } else {
        None
    };
    let parsed = parse_pg_re_flags(flags, false)?;
    let re = compile_regex_with_opts(rc, pattern, parsed.opts)?;
    let Some(slots) = pike_find_first(&re, rc, source, 0)? else {
        return Ok(Value::Null);
    };
    let caps = extract_capture_row(source, &slots, re.num_captures);
    let vals: Vec<Value> = caps
        .into_iter()
        .map(|opt| opt.map_or(Value::Null, |s| Value::text(&s)))
        .collect();
    build_pg_array_values(rc, ArrayElemType::Text, &vals)
}

fn eval_regexp_replace(args: &[Value], rc: &dyn Resources) -> Result<Value> {
    if !(3..=6).contains(&args.len()) {
        return Err(invalid("REGEXP_REPLACE requires 3 to 6 arguments"));
    }
    if args.iter().any(|v| matches!(v, Value::Null)) {
        return Ok(Value::Null);
    }
    let Value::Text(source) = &args[0] else {
        return Err(invalid("REGEXP_REPLACE source must be text"));
    };
    let Value::Text(pattern) = &args[1] else {
        return Err(invalid("REGEXP_REPLACE pattern must be text"));
    };
    let Value::Text(replacement) = &args[2] else {
        return Err(invalid("REGEXP_REPLACE replacement must be text"));
    };

    // Overloads matching PostgreSQL:
    // 3 args: (src, pat, repl)
    // 4 args: (src, pat, repl, flags_text) OR (src, pat, repl, start_int)
    // 5 args: (src, pat, repl, start_int, N_int) OR (src, pat, repl, start_int, flags_text)
    // 6 args: (src, pat, repl, start_int, N_int, flags_text)
    let mut start_char: i64 = 1;
    let mut occurrence: Option<i64> = None;
    let mut flags_str: Option<&str> = None;

    match args.len() {
        3 => {}
        4 => {
            if let Some(n) = args[3].as_i64() {
                start_char = n;
            } else if let Value::Text(f) = &args[3] {
                flags_str = Some(f.as_ref());
            } else {
                return Err(invalid(
                    "REGEXP_REPLACE 4th argument must be text or integer",
                ));
            }
        }
        5 => {
            start_char = args[3]
                .as_i64()
                .ok_or_else(|| invalid("REGEXP_REPLACE start argument must be integer"))?;
            if let Some(n) = args[4].as_i64() {
                occurrence = Some(n);
            } else if let Value::Text(f) = &args[4] {
                flags_str = Some(f.as_ref());
            } else {
                return Err(invalid(
                    "REGEXP_REPLACE 5th argument must be integer or text",
                ));
            }
        }
        6 => {
            start_char = args[3]
                .as_i64()
                .ok_or_else(|| invalid("REGEXP_REPLACE start argument must be integer"))?;
            occurrence = Some(
                args[4]
                    .as_i64()
                    .ok_or_else(|| invalid("REGEXP_REPLACE N argument must be integer"))?,
            );
            let Value::Text(f) = &args[5] else {
                return Err(invalid("REGEXP_REPLACE flags argument must be text"));
            };
            flags_str = Some(f.as_ref());
        }
        _ => unreachable!(),
    }

    if start_char < 1 {
        return Err(param_err(format!(
            "invalid value for parameter \"start\": {start_char}"
        )));
    }
    if let Some(n) = occurrence
        && n < 0
    {
        return Err(param_err(format!("invalid value for parameter \"n\": {n}")));
    }

    let parsed = parse_pg_re_flags(flags_str, true)?;
    let n_mode = occurrence.unwrap_or(if parsed.global { 0 } else { 1 });

    let start_byte = source
        .char_indices()
        .nth((start_char - 1) as usize)
        .map_or(source.len(), |(b, _)| b);

    if start_byte == source.len() && start_char as usize > source.chars().count() + 1 {
        return Ok(Value::text(source));
    }

    let re = compile_regex_with_opts(rc, pattern, parsed.opts)?;
    let find_all = n_mode == 0 || n_mode > 1;
    let matches = find_all_matches(&re, rc, source, start_byte, find_all)?;
    if matches.is_empty() {
        return Ok(Value::text(source));
    }

    let _guard = reserve_scalar_bytes(rc, source.len().saturating_add(replacement.len()))?;
    let mut out = String::new();
    let mut cursor = 0usize;
    for (idx, slots) in matches.iter().enumerate() {
        if n_mode > 0 && (idx + 1) as i64 != n_mode {
            continue;
        }
        let m_start = slots[0].unwrap_or(cursor);
        let m_end = slots[1].unwrap_or(m_start);
        out.push_str(&source[cursor..m_start]);
        expand_replacement(&mut out, replacement, source, slots, re.num_captures)?;
        cursor = m_end;
        if n_mode > 0 {
            break;
        }
    }
    out.push_str(&source[cursor..]);
    Ok(Value::text(&out))
}
