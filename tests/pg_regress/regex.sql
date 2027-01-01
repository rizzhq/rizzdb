-- Adapted from PostgreSQL pg_regress (src/test/regress/sql/regex.sql)
-- Covers POSIX regex operators (~, ~*, !~, !~*), anchors, quantifiers, NULL propagation, and 2201B errors.

-- @skip[non-goal:tcl-regex-extensions]: Tcl backreferences (\1), lookahead/lookbehind (?=/?<=), \m/\M word bounds
-- @skip[non-goal:explain-plan]: EXPLAIN (costs off) pg_proc regex index-plan text checks

-- Basic matching and anchors
SELECT 'bbbbb' ~ '^b+$' AS t;
SELECT 'ccc' ~ '^[bc]+$' AS t;
SELECT 'xxx' ~ '^[bc]+$' AS f;
SELECT 'abc' ~ 'b' AS t;
SELECT 'abc' ~ '^b' AS f;
SELECT 'abc' ~ 'c$' AS t;
SELECT 'abc' ~ '^abc$' AS t;
SELECT '' ~ '^$' AS t;
SELECT '' ~ '.+' AS f;

-- Case-insensitive and negated operators (~*, !~, !~*)
SELECT 'AbC' ~ 'abc' AS cs_f;
SELECT 'AbC' ~* 'abc' AS ci_t;
SELECT 'AbC' !~ 'abc' AS ncs_t;
SELECT 'AbC' !~* 'abc' AS nci_f;
SELECT 'hello world' ~* '^HELLO\s+WORLD$' AS ci_anchor;

-- Character classes, alternation, non-greedy quantifiers, nested quantifiers
SELECT 'foo123bar' ~ '^[a-z]+[0-9]+[a-z]+$' AS alnum;
SELECT 'cat' ~ '^(cat|dog)$' AS alt_t;
SELECT 'bird' ~ '^(cat|dog)$' AS alt_f;
SELECT 'a' ~ '((((((a)*)*)*)*)*)*' AS nested_star;
SELECT 'a' ~ '((((((a+|)+|)+|)+|)+|)+|)' AS nested_alt;
SELECT 'a' ~ '(^$)*' AS empty_star;
SELECT 'a' ~ '($|^)*' AS anchor_star;
SELECT 'foo/bar/baz' ~ '^([^/]+?)(?:/([^/]+?))(?:/([^/]+?))?$' AS nongreedy;

-- regexp_match and regexp_matches
SELECT regexp_match('foobarbequebaz', '(bar)(beque)');
SELECT regexp_match('abc', 'xyz');
SELECT m FROM regexp_matches('a1b2c3', '([a-z])([0-9])', 'g') AS m ORDER BY m;
SELECT chr(11) ~ '\s', chr(11) ~ '[\s]', chr(12) ~ '\s', chr(12) ~ '[\s]';

-- NULL propagation
SELECT NULL ~ 'a', 'a' ~ NULL, NULL ~ NULL;
SELECT NULL !~ 'a', 'a' !~ NULL, NULL ~* 'a', 'a' !~* NULL;

-- Invalid regex syntax must return SQLSTATE 2201B
-- @sqlstate
SELECT 'abc' ~ '[unclosed';
-- @sqlstate
SELECT 'abc' ~ '(unclosed';
-- @sqlstate
SELECT 'abc' ~ '*invalid';
-- @sqlstate
SELECT 'abc' ~* '[z-a]';

-- Table-backed regex filtering across row and column layouts
DROP TABLE IF EXISTS pg_regex_tbl;
CREATE TABLE pg_regex_tbl (id BIGINT PRIMARY KEY, s TEXT);
INSERT INTO pg_regex_tbl VALUES (1, 'alpha-01');
INSERT INTO pg_regex_tbl VALUES (2, 'ALPHA-02');
INSERT INTO pg_regex_tbl VALUES (3, 'beta-99');
INSERT INTO pg_regex_tbl VALUES (4, 'gamma');
INSERT INTO pg_regex_tbl VALUES (5, NULL);

SELECT id, s FROM pg_regex_tbl WHERE s ~ '^[a-z]+-[0-9]+$' ORDER BY id;
SELECT id, s FROM pg_regex_tbl WHERE s ~* '^alpha-[0-9]+$' ORDER BY id;
SELECT id, s FROM pg_regex_tbl WHERE s !~ '[0-9]' ORDER BY id;
SELECT id, s FROM pg_regex_tbl WHERE s !~* 'alpha' ORDER BY id;

DROP TABLE pg_regex_tbl;
