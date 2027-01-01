//! Linear-time PikeVM capture matching and PostgreSQL regex functions:
//! `regexp_replace`, `regexp_match`, and `regexp_matches`.

use rizzdb_core::ctx::{Reservation, Resources};
use rizzdb_core::{ArrayElemType, Error, Result, Value};

use super::array::build_pg_array_values;
use super::regex::{CompiledRegex, Inst, RegexOpts, compile_regex_with_opts};
use super::{MAX_SCALAR_STRING_BYTES, invalid, value_data_type};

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

fn parse_pg_re_flags(
    rc: &dyn Resources,
    flag_str: Option<&str>,
    allow_global: bool,
) -> Result<PgReFlags> {
    let mut out = PgReFlags::default();
    let Some(flags) = flag_str else {
        return Ok(out);
    };
    for (idx, ch) in flags.chars().enumerate() {
        if (idx & 0xff) == 0 {
            rc.check_cancel()?;
        }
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

/// One matching step in the input text: `(orig_byte_start, orig_byte_end, folded_char)`.
///
/// For case-insensitive non-ASCII text, a single source character whose Unicode lowercase expands
/// to multiple codepoints (e.g. `'İ'` -> `'i'`, `'\u{307}'`) produces one entry per lowered
/// codepoint sharing the source character's `(orig_byte_start, orig_byte_end)` UTF-8 span. This
/// keeps PikeVM (`regexp_match`/`regexp_replace`) 100% consistent with `~*` (`regex.rs`) while
/// guaranteeing every capture offset lands on a valid UTF-8 character boundary of `text`.
type CharStep = (usize, usize, char);

fn collect_char_positions<'a>(
    rc: &'a dyn Resources,
    text: &str,
    start_byte: usize,
    case_insensitive: bool,
) -> Result<(Vec<CharStep>, Reservation<'a>)> {
    rc.check_cancel()?;
    let slice = &text[start_byte..];
    let expand_unicode = case_insensitive && !slice.is_ascii();
    let max_entries = if expand_unicode {
        slice.len().saturating_mul(3)
    } else {
        slice.len()
    };
    let mut guard = Reservation::new(rc);
    if rc.metered() {
        guard.grow(max_entries.saturating_mul(std::mem::size_of::<CharStep>()))?;
    }
    let mut positions = Vec::with_capacity(slice.len().min(4096));
    for (idx, (rel, ch)) in slice.char_indices().enumerate() {
        if (idx & 0xff) == 0 {
            rc.check_cancel()?;
        }
        let b_start = start_byte + rel;
        let b_end = b_start + ch.len_utf8();
        if expand_unicode {
            for lc in ch.to_lowercase() {
                positions.push((b_start, b_end, lc));
            }
        } else if case_insensitive {
            positions.push((b_start, b_end, ch.to_ascii_lowercase()));
        } else {
            positions.push((b_start, b_end, ch));
        }
    }
    Ok((positions, guard))
}

/// Linear-time PikeVM capture match starting at or after `start_byte` over `char_positions`.
///
/// Returns `Ok(Some(slots))` where `slots.len() == (num_captures + 1) * 2` holding start/end byte
/// offsets (with `slots[0..2]` = full match, `slots[2*k..2*k+2]` = capture group `k`).
fn pike_find_first(
    re: &CompiledRegex,
    rc: &dyn Resources,
    text: &str,
    start_byte: usize,
    char_positions: &[CharStep],
) -> Result<Option<Vec<Option<usize>>>> {
    let n_slots = (usize::from(re.num_captures) + 1) * 2;
    let n_states = re.insts.len();
    let mut seen_guard = Reservation::new(rc);
    if rc.metered() {
        seen_guard.grow(n_states.saturating_mul(std::mem::size_of::<u32>()))?;
    }
    let thread_bytes = std::mem::size_of::<(u32, Vec<Option<usize>>)>()
        .saturating_add(n_slots.saturating_mul(std::mem::size_of::<Option<usize>>()));
    let mut thread_guard = Reservation::new(rc);
    let metered = rc.metered();

    let mut curr: Vec<(u32, Vec<Option<usize>>)> = Vec::new();
    let mut next: Vec<(u32, Vec<Option<usize>>)> = Vec::new();
    // alloc-bounded: n_states <= MAX_REGEX_STATES and metered via seen_guard
    let mut seen: Vec<u32> = vec![0; n_states];
    let mut epoch: u32 = 0;

    let mut best: Option<Vec<Option<usize>>> = None;
    let end_byte = text.len();

    #[allow(clippy::too_many_arguments)]
    fn add_thread(
        re: &CompiledRegex,
        rc: &dyn Resources,
        start_pc: u32,
        slots: Vec<Option<usize>>,
        pos: usize,
        at_start: bool,
        at_end: bool,
        out: &mut Vec<(u32, Vec<Option<usize>>)>,
        seen: &mut [u32],
        epoch: u32,
        best: &mut Option<Vec<Option<usize>>>,
        thread_guard: &mut Reservation<'_>,
        thread_bytes: usize,
        metered: bool,
    ) -> Result<bool> {
        // Explicit stack preserves left-to-right Split priority (push second branch first so first
        // branch pops first).
        let mut stack: Vec<(u32, Vec<Option<usize>>)> = vec![(start_pc, slots)];
        let mut steps = 0u64;
        while let Some((pc, mut cur_slots)) = stack.pop() {
            if (steps & 0xff) == 0 {
                rc.check_cancel()?;
            }
            steps = steps.wrapping_add(1);
            let idx = pc as usize;
            if seen[idx] == epoch {
                continue;
            }
            seen[idx] = epoch;
            match re.insts[idx] {
                Inst::Match => {
                    *best = Some(cur_slots);
                    return Ok(true);
                }
                Inst::Jump(target) => {
                    stack.push((target, cur_slots));
                }
                Inst::Split(a, b) => {
                    if metered {
                        thread_guard.grow(thread_bytes)?;
                    }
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
        Ok(false)
    }

    for step in 0..=char_positions.len() {
        if step & 0xff == 0 {
            rc.check_cancel()?;
        }
        // Continuing threads that just consumed `step - 1` record `prev_end` so mid-expansion
        // matches close on the source character's UTF-8 end boundary; new threads start at the
        // current character's UTF-8 start boundary. At normal char boundaries `prev_end == enter_pos`.
        let enter_pos = if step < char_positions.len() {
            char_positions[step].0
        } else {
            end_byte
        };
        let exit_pos = if step > 0 {
            char_positions[step - 1].1
        } else {
            enter_pos
        };
        let at_start = if step == 0 {
            start_byte == 0
                || (re.line_anchors
                    && text.as_bytes().get(start_byte.wrapping_sub(1)) == Some(&b'\n'))
        } else {
            re.line_anchors && char_positions[step - 1].2 == '\n'
        };
        let at_end = if step == char_positions.len() {
            true
        } else {
            re.line_anchors && char_positions[step].2 == '\n'
        };

        // Start a new match attempt at `step` only if we haven't already found a match (leftmost-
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
                re,
                rc,
                pc,
                slots,
                exit_pos,
                at_start,
                at_end,
                &mut curr,
                &mut seen,
                epoch,
                &mut best,
                &mut thread_guard,
                thread_bytes,
                metered,
            )? {
                matched_this_step = true;
                break;
            }
        }
        if !matched_this_step && best.is_none() {
            if metered {
                thread_guard.grow(thread_bytes)?;
            }
            // alloc-bounded: n_slots <= (MAX_CAPTURES + 1) * 2
            let init = vec![None; n_slots.min(1024)];
            let _ = add_thread(
                re,
                rc,
                0,
                init,
                enter_pos,
                at_start,
                at_end,
                &mut curr,
                &mut seen,
                epoch,
                &mut best,
                &mut thread_guard,
                thread_bytes,
                metered,
            )?;
        }
        if metered {
            let live_bytes = curr
                .len()
                .saturating_add(next.len())
                .saturating_add(usize::from(best.is_some()))
                .saturating_mul(thread_bytes);
            if thread_guard.bytes() > live_bytes {
                thread_guard.shrink(thread_guard.bytes() - live_bytes);
            }
        }

        if step == char_positions.len() {
            break;
        }
        if curr.is_empty() && best.is_some() {
            break;
        }

        let step_ch = char_positions[step].2;

        next.clear();
        epoch = epoch.wrapping_add(1);
        if epoch == 0 {
            seen.fill(0);
            epoch = 1;
        }
        for (idx, (pc, slots)) in curr.drain(..).enumerate() {
            if (idx & 0xff) == 0 {
                rc.check_cancel()?;
            }
            let ok = match re.insts[pc as usize] {
                Inst::Char(expected) => step_ch == expected,
                Inst::Any => !(re.dot_no_newline && step_ch == '\n'),
                Inst::Class(cid) => {
                    let cls = &re.classes[cid as usize];
                    let base = if re.case_insensitive {
                        cls.matches_case_insensitive(step_ch)
                    } else {
                        cls.matches(step_ch)
                    };
                    if re.dot_no_newline && cls.negated && step_ch == '\n' {
                        false
                    } else {
                        base
                    }
                }
                _ => false,
            };
            if ok {
                next.push((pc + 1, slots));
            }
        }
        std::mem::swap(&mut curr, &mut next);
    }

    Ok(best)
}

fn find_all_matches<'a>(
    re: &CompiledRegex,
    rc: &'a dyn Resources,
    text: &str,
    start_byte: usize,
    global: bool,
) -> Result<(Vec<Vec<Option<usize>>>, Reservation<'a>)> {
    let (char_positions, _pos_guard) =
        collect_char_positions(rc, text, start_byte, re.case_insensitive)?;
    let mut matches_guard = Reservation::new(rc);
    let metered = rc.metered();
    let mut out = Vec::new();
    let mut pos = start_byte;
    let mut char_idx = 0usize;
    while pos <= text.len() {
        rc.check_cancel()?;
        while char_idx < char_positions.len() && char_positions[char_idx].0 < pos {
            char_idx += 1;
        }
        let Some(slots) = pike_find_first(re, rc, text, pos, &char_positions[char_idx..])? else {
            break;
        };
        let m_start = slots[0].unwrap_or(pos);
        let m_end = slots[1].unwrap_or(m_start);
        if metered {
            let add = std::mem::size_of::<Vec<Option<usize>>>().saturating_add(
                slots
                    .len()
                    .saturating_mul(std::mem::size_of::<Option<usize>>()),
            );
            matches_guard.grow(add)?;
        }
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
    Ok((out, matches_guard))
}

fn extract_capture_row_metered(
    rc: &dyn Resources,
    text: &str,
    slots: &[Option<usize>],
    num_captures: u16,
    guard: &mut Reservation<'_>,
) -> Result<Vec<Option<String>>> {
    let metered = rc.metered();
    if num_captures == 0 {
        let full = slots
            .first()
            .copied()
            .flatten()
            .zip(slots.get(1).copied().flatten())
            .map(|(s, e)| &text[s..e]);
        if metered {
            let add = std::mem::size_of::<Vec<Option<String>>>()
                .saturating_add(std::mem::size_of::<Option<String>>())
                .saturating_add(full.map_or(0, str::len));
            guard.grow(add)?;
        }
        return Ok(vec![full.map(str::to_owned)]);
    }
    if metered {
        guard.grow(std::mem::size_of::<Vec<Option<String>>>().saturating_add(
            usize::from(num_captures).saturating_mul(std::mem::size_of::<Option<String>>()),
        ))?;
    }
    // alloc-bounded: num_captures <= MAX_CAPTURES
    let mut row = Vec::with_capacity(usize::from(num_captures).min(512));
    for g in 1..=usize::from(num_captures) {
        if (g & 0xff) == 0 {
            rc.check_cancel()?;
        }
        let cap = slots
            .get(g * 2)
            .copied()
            .flatten()
            .zip(slots.get(g * 2 + 1).copied().flatten())
            .map(|(s, e)| &text[s..e]);
        if metered && let Some(s) = cap {
            guard.grow(s.len())?;
        }
        row.push(cap.map(str::to_owned));
    }
    Ok(row)
}

fn push_repl_chunk(out: &mut String, chunk: &str, guard: &mut Reservation<'_>) -> Result<()> {
    let next_len = out.len().saturating_add(chunk.len());
    if next_len > MAX_SCALAR_STRING_BYTES {
        return Err(Error::MemoryBudgetExceeded {
            used: next_len,
            budget: MAX_SCALAR_STRING_BYTES,
        });
    }
    guard.grow(chunk.len())?;
    out.push_str(chunk);
    Ok(())
}

fn expand_replacement(
    rc: &dyn Resources,
    out: &mut String,
    repl: &str,
    text: &str,
    slots: &[Option<usize>],
    num_captures: u16,
    guard: &mut Reservation<'_>,
) -> Result<()> {
    let bytes = repl.as_bytes();
    let mut i = 0usize;
    let mut steps = 0u64;
    while i < bytes.len() {
        if (steps & 0xff) == 0 {
            rc.check_cancel()?;
        }
        steps = steps.wrapping_add(1);
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            let next = bytes[i + 1];
            match next {
                b'\\' => {
                    push_repl_chunk(out, "\\", guard)?;
                    i += 2;
                }
                b'&' => {
                    if let (Some(s), Some(e)) = (slots[0], slots[1]) {
                        push_repl_chunk(out, &text[s..e], guard)?;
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
                        push_repl_chunk(out, &text[s..e], guard)?;
                    }
                    i += 2;
                }
                _ => {
                    let ch = repl[i..].chars().next().expect("valid utf8");
                    let end = i + ch.len_utf8();
                    push_repl_chunk(out, &repl[i..end], guard)?;
                    i = end;
                }
            }
        } else {
            let ch = repl[i..].chars().next().expect("valid utf8");
            let end = i + ch.len_utf8();
            push_repl_chunk(out, &repl[i..end], guard)?;
            i = end;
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
    let parsed = parse_pg_re_flags(rc, flags, true)?;
    let re = compile_regex_with_opts(rc, pattern, parsed.opts)?;
    let (matches, _matches_guard) = find_all_matches(&re, rc, source, 0, parsed.global)?;
    let mut rows_guard = Reservation::new(rc);
    let mut rows = Vec::with_capacity(matches.len().min(4096));
    for (idx, slots) in matches.iter().enumerate() {
        if (idx & 0xff) == 0 {
            rc.check_cancel()?;
        }
        rows.push(extract_capture_row_metered(
            rc,
            source,
            slots,
            re.num_captures,
            &mut rows_guard,
        )?);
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
    let parsed = parse_pg_re_flags(rc, flags, false)?;
    let re = compile_regex_with_opts(rc, pattern, parsed.opts)?;
    let (char_positions, _pos_guard) = collect_char_positions(rc, source, 0, re.case_insensitive)?;
    let Some(slots) = pike_find_first(&re, rc, source, 0, &char_positions)? else {
        return Ok(Value::Null);
    };
    drop(char_positions);
    drop(_pos_guard);
    let mut cap_guard = Reservation::new(rc);
    let caps = extract_capture_row_metered(rc, source, &slots, re.num_captures, &mut cap_guard)?;
    if rc.metered() {
        cap_guard.grow(caps.len().saturating_mul(std::mem::size_of::<Value>()))?;
    }
    let vals: Vec<Value> = caps
        .into_iter()
        .map(|opt| opt.map_or(Value::Null, |s| Value::text(&s)))
        .collect();
    let out = build_pg_array_values(rc, ArrayElemType::Text, &vals);
    drop(vals);
    drop(cap_guard);
    out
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

    let parsed = parse_pg_re_flags(rc, flags_str, true)?;
    let n_mode = occurrence.unwrap_or(if parsed.global { 0 } else { 1 });

    let target_idx = (start_char - 1) as usize;
    let mut start_byte: Option<usize> = None;
    let mut char_count = 0usize;
    for (idx, (b, _)) in source.char_indices().enumerate() {
        if (idx & 0xff) == 0 {
            rc.check_cancel()?;
        }
        if idx == target_idx {
            start_byte = Some(b);
            break;
        }
        char_count += 1;
    }
    let start_byte = match start_byte {
        Some(b) => b,
        None if target_idx <= char_count => source.len(),
        None => return Ok(Value::text(source)),
    };

    let re = compile_regex_with_opts(rc, pattern, parsed.opts)?;
    let find_all = n_mode == 0 || n_mode > 1;
    let (matches, _matches_guard) = find_all_matches(&re, rc, source, start_byte, find_all)?;
    if matches.is_empty() {
        return Ok(Value::text(source));
    }

    let mut guard = Reservation::new(rc);
    let mut out = String::new();
    let mut cursor = 0usize;
    for (idx, slots) in matches.iter().enumerate() {
        if (idx & 0xff) == 0 {
            rc.check_cancel()?;
        }
        if n_mode > 0 && (idx + 1) as i64 != n_mode {
            continue;
        }
        let m_start = slots[0].unwrap_or(cursor);
        let m_end = slots[1].unwrap_or(m_start);
        push_repl_chunk(&mut out, &source[cursor..m_start], &mut guard)?;
        expand_replacement(
            rc,
            &mut out,
            replacement,
            source,
            slots,
            re.num_captures,
            &mut guard,
        )?;
        cursor = m_end;
        if n_mode > 0 {
            break;
        }
    }
    push_repl_chunk(&mut out, &source[cursor..], &mut guard)?;
    Ok(Value::text(&out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::regex::pg_regex_match;
    use rizzdb_core::ctx::Unmetered;

    const RC: &Unmetered = &Unmetered { micros: 0 };

    #[test]
    fn unicode_case_insensitive_pikevm_matches_tilde_star_parity() {
        // 'İ' (U+0130) lowers to two codepoints: 'i' + '\u{307}'.
        // Both ~* and PikeVM must agree on match existence and produce valid UTF-8 slices.
        assert!(pg_regex_match(RC, "aİb", "İ", true).unwrap());
        let m = eval_regexp_match(
            &[Value::text("aİb"), Value::text("İ"), Value::text("i")],
            RC,
        )
        .unwrap();
        assert_eq!(
            m,
            build_pg_array_values(RC, ArrayElemType::Text, &[Value::text("İ")]).unwrap()
        );
        let rep = eval_regexp_replace(
            &[
                Value::text("aİb"),
                Value::text("İ"),
                Value::text("X"),
                Value::text("i"),
            ],
            RC,
        )
        .unwrap();
        assert_eq!(rep, Value::text("aXb"));

        // Anchored '^i$' must reject 'İ' in both ~* and regexp_match.
        assert!(!pg_regex_match(RC, "İ", "^i$", true).unwrap());
        let anchored = eval_regexp_match(
            &[Value::text("İ"), Value::text("^i$"), Value::text("i")],
            RC,
        )
        .unwrap();
        assert_eq!(anchored, Value::Null);

        // Partial match on the first lowered codepoint keeps valid UTF-8 boundaries and advances.
        assert!(pg_regex_match(RC, "aİb", "i", true).unwrap());
        let rep_partial = eval_regexp_replace(
            &[
                Value::text("aİb"),
                Value::text("i"),
                Value::text("X"),
                Value::text("gi"),
            ],
            RC,
        )
        .unwrap();
        assert_eq!(rep_partial, Value::text("aXb"));

        // Split capture across the two expanded codepoints yields valid UTF-8 slices without panic.
        let split_cap = eval_regexp_match(
            &[
                Value::text("İ"),
                Value::text("(i)(\u{307})"),
                Value::text("i"),
            ],
            RC,
        )
        .unwrap();
        assert_eq!(
            split_cap,
            build_pg_array_values(
                RC,
                ArrayElemType::Text,
                &[Value::text("İ"), Value::text("")],
            )
            .unwrap()
        );

        // 1-to-1 non-ASCII case folding ('É' <-> 'é') preserves original case in captures.
        let accented = eval_regexp_match(
            &[Value::text("xÉy"), Value::text("é"), Value::text("i")],
            RC,
        )
        .unwrap();
        assert_eq!(
            accented,
            build_pg_array_values(RC, ArrayElemType::Text, &[Value::text("É")]).unwrap()
        );
    }
}
