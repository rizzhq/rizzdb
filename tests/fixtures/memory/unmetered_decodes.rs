use rizzdb_core::array::parse_pg_array as renamed_parse; // VIOLATION: use rename of parse_pg_array
use rizzdb_core::JsonTape as RenamedTape; // VIOLATION: use rename of JsonTape

my_top_macro!(parse_pg_array(raw)); // VIOLATION: item macro unmetered parse_pg_array
my_top_macro!(JsonTape::parse(raw)); // VIOLATION: item macro unmetered JsonTape::parse

fn bad_json(raw: &str) {
    let _ = JsonTape::parse(raw); // VIOLATION: unmetered JsonTape::parse
    let _ = rizzdb_core::JsonTape::parse(raw); // VIOLATION: qualified unmetered JsonTape::parse
    let _ = <JsonTape>::parse(raw); // VIOLATION: qself unmetered JsonTape::parse
    let _ = my_macro!(JsonTape::parse(raw)); // VIOLATION: expr macro unmetered JsonTape::parse
    my_stmt_macro!(JsonTape::parse(raw)); // VIOLATION: stmt macro unmetered JsonTape::parse
    let _ = (JsonTape::parse)(raw); // VIOLATION: parenthesized JsonTape::parse
    let _ = [raw].into_iter().map(JsonTape::parse); // VIOLATION: fn-item JsonTape::parse
}

fn bad_array(arr: &ArrayVal) {
    let _ = arr.decode_values(); // VIOLATION: unmetered decode_values
    let _ = ArrayVal::decode_values(arr); // VIOLATION: UFCS unmetered decode_values
    let _ = <ArrayVal>::decode_values(arr); // VIOLATION: qself UFCS unmetered decode_values
    my_stmt_macro!(arr.decode_values()); // VIOLATION: stmt macro unmetered decode_values
    let _ = [arr].into_iter().map(ArrayVal::decode_values); // VIOLATION: fn-item decode_values
}

fn bad_pg_array(raw: &str) {
    let _ = parse_pg_array(raw); // VIOLATION: unmetered bare parse_pg_array
    let _ = rizzdb_core::array::parse_pg_array(raw); // VIOLATION: qualified unmetered parse_pg_array
    let _ = my_macro!(parse_pg_array(raw)); // VIOLATION: expr macro unmetered parse_pg_array
    my_stmt_macro!(parse_pg_array(raw)); // VIOLATION: stmt macro unmetered parse_pg_array
    let _ = (parse_pg_array)(raw); // VIOLATION: parenthesized parse_pg_array
    let _ = [raw].into_iter().map(parse_pg_array); // VIOLATION: fn-item parse_pg_array
}

fn ok_annotated(raw: &str, arr: &ArrayVal) {
    // alloc-bounded: literal capped at MAX_SELECTIVITY_LITERAL_BYTES
    let _ = JsonTape::parse(raw);
    let _ = arr.decode_values(); // VIOLATION: marker on previous statement must not bleed
}

fn ok_annotated_each(raw: &str, arr: &ArrayVal) {
    // alloc-bounded: literal capped at MAX_SELECTIVITY_LITERAL_BYTES
    let _ = JsonTape::parse(raw);

    // alloc-bounded: array capped at MAX_SELECTIVITY_LITERAL_BYTES
    let _ = arr.decode_values();

    // alloc-bounded: literal capped at MAX_SELECTIVITY_LITERAL_BYTES
    let _ = parse_pg_array(raw);

    let _ = parse_pg_array_with_hooks(raw, &mut || Ok(()), &mut |_| Ok(()));
    let _ = parse_pg_array_metered(rc, raw);
}

#[cfg(test)]
mod tests {
    use rizzdb_core::array::parse_pg_array as test_parse;

    my_top_macro!(parse_pg_array(raw));

    fn allowed_in_test(raw: &str, arr: &ArrayVal) {
        let _ = JsonTape::parse(raw);
        let _ = arr.decode_values();
        let _ = parse_pg_array(raw);
        my_stmt_macro!(parse_pg_array(raw));
        let _ = [raw].into_iter().map(parse_pg_array);
    }
}
