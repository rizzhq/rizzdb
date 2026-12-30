fn bad_json(raw: &str) {
    let _ = JsonTape::parse(raw); // VIOLATION: unmetered JsonTape::parse
    let _ = rizzdb_core::JsonTape::parse(raw); // VIOLATION: qualified unmetered JsonTape::parse
    let _ = <JsonTape>::parse(raw); // VIOLATION: qself unmetered JsonTape::parse
    let _ = my_macro!(JsonTape::parse(raw)); // VIOLATION: macro unmetered JsonTape::parse
}

fn bad_array(arr: &ArrayVal) {
    let _ = arr.decode_values(); // VIOLATION: unmetered decode_values
    let _ = ArrayVal::decode_values(arr); // VIOLATION: UFCS unmetered decode_values
    let _ = <ArrayVal>::decode_values(arr); // VIOLATION: qself UFCS unmetered decode_values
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
}

#[cfg(test)]
mod tests {
    fn allowed_in_test(raw: &str, arr: &ArrayVal) {
        let _ = JsonTape::parse(raw);
        let _ = arr.decode_values();
    }
}
