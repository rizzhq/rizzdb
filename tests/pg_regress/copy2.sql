-- Adapted from PostgreSQL pg_regress: refs/postgres/src/test/regress/sql/copy2.sql
-- Covers COPY FROM STDIN (text and CSV), custom delimiters, HEADER, NULL strings, quote escaping,
-- column subset with DEFAULTs, CHECK/UNIQUE/NOT NULL enforcement, and error atomicity.

-- @skip[non-goal:copy-file-program]: COPY FROM/TO server file path or PROGRAM
-- @skip[non-goal:copy-binary]: COPY BINARY format and FORCE_QUOTE / FORCE_NOT_NULL / FORCE_NULL
-- @skip[non-goal:pg17-plus-syntax]: COPY ON_ERROR ignore / LOG_VERBOSITY (PG 17+)
-- @skip[non-goal:trigger]: BEFORE/AFTER triggers firing during COPY

DROP TABLE IF EXISTS pg_copy_tbl;
CREATE TABLE pg_copy_tbl (
    id BIGINT PRIMARY KEY,
    a TEXT DEFAULT 'def_a',
    b BIGINT DEFAULT 99 CHECK (b >= 0),
    c BOOLEAN,
    d NUMERIC(10, 2)
);

-- Text format with default tab delimiter and \N NULL marker
COPY pg_copy_tbl FROM STDIN;
-- @copy_stdin
-- |1	alpha	10	t	1.25
-- |2	beta	20	f	-3.50
-- |3	\N	\N	\N	\N
-- |4	line\twith\ttabs	0	true	2.345
-- @end_copy

SELECT id, a, b, c, d FROM pg_copy_tbl ORDER BY id;

-- CSV format with HEADER, quoted commas, doubled quotes, and empty NULLs
COPY pg_copy_tbl (id, a, b, c, d) FROM STDIN WITH (FORMAT csv, HEADER true);
-- @copy_stdin
-- |id,a,b,c,d
-- |5,"hello, world",50,yes,10.00
-- |6,"quoted ""word""",60,no,20.50
-- |7,,70,off,
-- @end_copy

SELECT id, a, b, c, d FROM pg_copy_tbl ORDER BY id;

-- Column subset omitting columns with DEFAULTs
COPY pg_copy_tbl (id, c) FROM STDIN WITH (FORMAT csv);
-- @copy_stdin
-- |8,1
-- |9,0
-- @end_copy

SELECT id, a, b, c, d FROM pg_copy_tbl WHERE id >= 8 ORDER BY id;

-- Custom delimiter and custom NULL string
COPY pg_copy_tbl (id, a, b, c, d) FROM STDIN WITH (FORMAT text, DELIMITER '|', NULL 'NIL');
-- @copy_stdin
-- |10|pipe_row|100|on|42.00
-- |11|NIL|NIL|NIL|NIL
-- @end_copy

SELECT id, a, b, c, d FROM pg_copy_tbl WHERE id >= 10 ORDER BY id;

-- Error atomicity: CHECK violation on second row rolls back entire COPY batch
-- @sqlstate
COPY pg_copy_tbl (id, a, b, c, d) FROM STDIN WITH (FORMAT csv);
-- @copy_stdin
-- |12,should_rollback,12,true,1.00
-- |13,bad_check,-5,true,1.00
-- @end_copy

-- Error atomicity: PK duplicate on second row rolls back entire COPY batch
-- @sqlstate
COPY pg_copy_tbl (id, a, b, c, d) FROM STDIN WITH (FORMAT csv);
-- @copy_stdin
-- |14,should_rollback,14,true,1.00
-- |1,dup_pk,1,true,1.00
-- @end_copy

SELECT COUNT(*) FROM pg_copy_tbl;
SELECT id, a, b, c, d FROM pg_copy_tbl ORDER BY id;

DROP TABLE pg_copy_tbl;
