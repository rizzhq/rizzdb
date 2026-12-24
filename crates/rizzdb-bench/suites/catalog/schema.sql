CREATE TABLE entries (
    id BIGINT PRIMARY KEY,
    group_id BIGINT NOT NULL,
    maker TEXT NOT NULL,
    finish TEXT NOT NULL,
    tier BIGINT NOT NULL,
    amount BIGINT NOT NULL,
    stock BIGINT NOT NULL,
    active BOOL NOT NULL,
    score BIGINT NOT NULL,
    attrs JSON NOT NULL,
    label TEXT NOT NULL,
    code TEXT NOT NULL,
    keywords TEXT NOT NULL
);
CREATE TABLE line_records (
    id BIGINT PRIMARY KEY,
    parent_id BIGINT NOT NULL,
    entry_id BIGINT NOT NULL,
    group_id BIGINT NOT NULL,
    qty BIGINT NOT NULL,
    unit_amount BIGINT NOT NULL,
    line_amount BIGINT NOT NULL
);
