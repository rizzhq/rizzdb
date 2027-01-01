-- Adapted from PostgreSQL pg_regress (src/test/regress/sql/window.sql)
-- Covers SQL window functions: ranking (ROW_NUMBER, RANK, DENSE_RANK, PERCENT_RANK, CUME_DIST,
-- NTILE), value navigation (LAG, LEAD, FIRST_VALUE, LAST_VALUE, NTH_VALUE), windowed aggregates
-- (COUNT, SUM, AVG, MIN, MAX) with FILTER (WHERE ...), ROWS/RANGE/GROUPS frames (including
-- numeric and DATE/TIMESTAMP RANGE offsets), named WINDOW clauses with inheritance, multiple
-- window specs per query, window over GROUP BY aggregates, CTE/subquery wrapping, and errors.

DROP TABLE IF EXISTS pg_win_emp;
CREATE TABLE pg_win_emp (
    id INT PRIMARY KEY,
    dept TEXT,
    salary INT,
    hire_date DATE,
    bonus NUMERIC(10, 2)
);

INSERT INTO pg_win_emp VALUES
    (1, 'eng', 100, DATE '2024-01-01', 10.00),
    (2, 'eng', 100, DATE '2024-01-05', 15.50),
    (3, 'eng', 150, DATE '2024-01-10', NULL),
    (4, 'eng', 200, DATE '2024-01-20', 25.00),
    (5, 'sales', 80, DATE '2024-01-02', 5.00),
    (6, 'sales', 120, DATE '2024-01-04', 12.00),
    (7, 'sales', 120, DATE '2024-01-12', 18.00),
    (8, NULL, 90, DATE '2024-01-03', NULL),
    (9, NULL, NULL, DATE '2024-01-15', 7.50);

-- Ranking functions with ties and NULL partitions
SELECT
    id,
    dept,
    salary,
    ROW_NUMBER() OVER (PARTITION BY dept ORDER BY salary ASC NULLS LAST, id ASC) AS rn,
    RANK() OVER (PARTITION BY dept ORDER BY salary ASC NULLS LAST) AS rnk,
    DENSE_RANK() OVER (PARTITION BY dept ORDER BY salary ASC NULLS LAST) AS drnk,
    PERCENT_RANK() OVER (PARTITION BY dept ORDER BY salary ASC NULLS LAST) AS prnk,
    CUME_DIST() OVER (PARTITION BY dept ORDER BY salary ASC NULLS LAST) AS cdist,
    NTILE(2) OVER (PARTITION BY dept ORDER BY salary ASC NULLS LAST, id ASC) AS nt2,
    NTILE(5) OVER (PARTITION BY dept ORDER BY salary ASC NULLS LAST, id ASC) AS nt5
FROM pg_win_emp
ORDER BY dept ASC NULLS LAST, id ASC;

-- Whole-table window (no PARTITION BY, no ORDER BY)
SELECT
    id,
    COUNT(*) OVER () AS total_rows,
    COUNT(salary) OVER () AS non_null_sal,
    SUM(salary) OVER () AS total_sal,
    MIN(salary) OVER () AS min_sal,
    MAX(salary) OVER () AS max_sal,
    AVG(bonus) OVER () AS avg_bonus
FROM pg_win_emp
ORDER BY id;

-- Default RANGE frame with ORDER BY (peers grouped together) vs explicit ROWS running total
SELECT
    id,
    dept,
    salary,
    SUM(salary) OVER (PARTITION BY dept ORDER BY salary ASC NULLS LAST) AS range_running_sum,
    SUM(salary) OVER (PARTITION BY dept ORDER BY salary ASC NULLS LAST, id ASC ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS rows_running_sum,
    COUNT(*) OVER (PARTITION BY dept ORDER BY salary ASC NULLS LAST) AS range_running_cnt
FROM pg_win_emp
ORDER BY dept ASC NULLS LAST, id ASC;

-- LAG and LEAD with default offset/default, custom offset, custom default, and offset = 0
SELECT
    id,
    dept,
    salary,
    LAG(salary) OVER w AS lag1,
    LAG(salary, 2, -1) OVER w AS lag2_def,
    LAG(salary, 0, -1) OVER w AS lag0,
    LEAD(salary) OVER w AS lead1,
    LEAD(salary, 2, 999) OVER w AS lead2_def,
    LEAD(salary, 0, 999) OVER w AS lead0
FROM pg_win_emp
WINDOW w AS (PARTITION BY dept ORDER BY id ASC)
ORDER BY id;

-- FIRST_VALUE, LAST_VALUE, NTH_VALUE across default frame and full-partition frame
SELECT
    id,
    dept,
    salary,
    FIRST_VALUE(salary) OVER (PARTITION BY dept ORDER BY id ASC) AS fv_def,
    LAST_VALUE(salary) OVER (PARTITION BY dept ORDER BY id ASC) AS lv_def,
    LAST_VALUE(salary) OVER (PARTITION BY dept ORDER BY id ASC ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) AS lv_full,
    NTH_VALUE(salary, 2) OVER (PARTITION BY dept ORDER BY id ASC ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) AS nv2_full,
    NTH_VALUE(salary, 10) OVER (PARTITION BY dept ORDER BY id ASC ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) AS nv10_oob
FROM pg_win_emp
ORDER BY id;

-- ROWS frame bounds: sliding window, preceding-only, following-only (including empty tail frames)
SELECT
    id,
    salary,
    SUM(salary) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) AS sum_3,
    COUNT(*) OVER (ORDER BY id ROWS BETWEEN 2 PRECEDING AND 1 PRECEDING) AS cnt_prev2,
    MAX(salary) OVER (ORDER BY id ROWS BETWEEN 2 FOLLOWING AND 4 FOLLOWING) AS max_ahead,
    MIN(salary) OVER (ORDER BY id ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING) AS min_suffix
FROM pg_win_emp
ORDER BY id;

-- RANGE frame with numeric offsets (ASC and DESC, integer and fractional)
SELECT
    id,
    salary,
    SUM(salary) OVER (ORDER BY salary ASC NULLS LAST RANGE BETWEEN 20 PRECEDING AND 30 FOLLOWING) AS range_asc,
    SUM(salary) OVER (ORDER BY salary DESC NULLS LAST RANGE BETWEEN 30 PRECEDING AND 20 FOLLOWING) AS range_desc,
    COUNT(*) OVER (ORDER BY bonus ASC NULLS LAST RANGE BETWEEN 5.50 PRECEDING AND 5.50 FOLLOWING) AS range_dec
FROM pg_win_emp
ORDER BY id;

-- RANGE frame with DATE offsets (INTERVAL)
SELECT
    id,
    hire_date,
    salary,
    SUM(salary) OVER (ORDER BY hire_date ASC RANGE BETWEEN INTERVAL '5 days' PRECEDING AND CURRENT ROW) AS sum_5d,
    COUNT(*) OVER (ORDER BY hire_date ASC RANGE BETWEEN CURRENT ROW AND INTERVAL '7 days' FOLLOWING) AS cnt_next7d
FROM pg_win_emp
WHERE salary IS NOT NULL
ORDER BY id;

-- GROUPS frame with ties
SELECT
    id,
    dept,
    salary,
    SUM(salary) OVER (PARTITION BY dept ORDER BY salary ASC NULLS LAST GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING) AS grp_sum,
    COUNT(*) OVER (PARTITION BY dept ORDER BY salary ASC NULLS LAST GROUPS BETWEEN CURRENT ROW AND CURRENT ROW) AS grp_peers
FROM pg_win_emp
ORDER BY dept ASC NULLS LAST, id ASC;

-- Named WINDOW inheritance and multiple distinct window orders in one query
SELECT
    id,
    dept,
    salary,
    ROW_NUMBER() OVER w_dept AS rn_dept,
    SUM(salary) OVER (w_dept ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) AS sum_prev2,
    RANK() OVER (ORDER BY salary DESC NULLS LAST) AS global_sal_rank
FROM pg_win_emp
WINDOW w_base AS (PARTITION BY dept),
       w_dept AS (w_base ORDER BY id ASC)
ORDER BY id;

-- Windowed aggregates with FILTER (WHERE ...)
SELECT
    id,
    dept,
    salary,
    COUNT(*) FILTER (WHERE salary >= 100) OVER (PARTITION BY dept) AS high_cnt_dept,
    SUM(salary) FILTER (WHERE bonus IS NOT NULL) OVER (PARTITION BY dept ORDER BY id ASC ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS running_bonused_sal
FROM pg_win_emp
ORDER BY id;

-- Window functions over GROUP BY aggregates
SELECT
    dept,
    SUM(salary) AS dept_sal,
    SUM(SUM(salary)) OVER () AS all_sal,
    RANK() OVER (ORDER BY SUM(salary) DESC NULLS LAST) AS dept_rank
FROM pg_win_emp
GROUP BY dept
ORDER BY dept ASC NULLS LAST;

-- Top-N per group via CTE + window function
WITH ranked AS (
    SELECT
        id,
        dept,
        salary,
        ROW_NUMBER() OVER (PARTITION BY dept ORDER BY salary DESC NULLS LAST, id ASC) AS rn
    FROM pg_win_emp
)
SELECT id, dept, salary, rn
FROM ranked
WHERE rn <= 2
ORDER BY dept ASC NULLS LAST, rn ASC;

-- DISTINCT and LIMIT / OFFSET over window query
SELECT DISTINCT
    dept,
    COUNT(*) OVER (PARTITION BY dept) AS dept_cnt
FROM pg_win_emp
ORDER BY dept ASC NULLS LAST;

SELECT id, ROW_NUMBER() OVER (ORDER BY id) AS rn
FROM pg_win_emp
ORDER BY id
LIMIT 3 OFFSET 2;

-- Empty input set produces 0 rows
SELECT id, ROW_NUMBER() OVER (ORDER BY id), SUM(salary) OVER ()
FROM pg_win_emp
WHERE id < 0;

-- Error cases: invalid placement, nested windows, invalid frame bounds, invalid NTILE
-- @error
SELECT id FROM pg_win_emp WHERE ROW_NUMBER() OVER (ORDER BY id) = 1;

-- @error
SELECT dept FROM pg_win_emp GROUP BY dept HAVING SUM(salary) OVER () > 0;

-- @error
SELECT SUM(ROW_NUMBER() OVER (ORDER BY id)) OVER () FROM pg_win_emp;

-- @error
SELECT SUM(salary) OVER (ORDER BY id ROWS BETWEEN -1 PRECEDING AND CURRENT ROW) FROM pg_win_emp;

-- @error
SELECT SUM(salary) OVER (ORDER BY dept, salary RANGE BETWEEN 10 PRECEDING AND CURRENT ROW) FROM pg_win_emp;

-- @error
SELECT NTILE(0) OVER (ORDER BY id) FROM pg_win_emp;

-- Lazy target-row LAG/LEAD and forward-shifted 2 FOLLOWING..3 FOLLOWING frames
-- (rows outside all frames / untargeted rows must never evaluate fallible or volatile expressions)
DROP TABLE IF EXISTS pg_win_lazy;
CREATE TABLE pg_win_lazy (
    id INT PRIMARY KEY,
    lag_denom INT NOT NULL,
    lead_denom INT NOT NULL
);
INSERT INTO pg_win_lazy VALUES
    (1, 2, 0),
    (2, 5, 0),
    (3, 2, 2),
    (4, 0, 5),
    (5, 0, 2);

SELECT
    id,
    LAG(10 / lag_denom, 2, -1) OVER (ORDER BY id) AS lag_lazy,
    LEAD(10 / lead_denom, 2, -1) OVER (ORDER BY id) AS lead_lazy,
    SUM(10 / lead_denom) OVER (ORDER BY id ROWS BETWEEN 2 FOLLOWING AND 3 FOLLOWING) AS fwd_sum,
    MIN(10 / lead_denom) OVER (ORDER BY id ROWS BETWEEN 2 FOLLOWING AND 3 FOLLOWING) AS fwd_min,
    MAX(10 / lead_denom) OVER (ORDER BY id ROWS BETWEEN 2 FOLLOWING AND 3 FOLLOWING) AS fwd_max
FROM pg_win_lazy
ORDER BY id;

DROP SEQUENCE IF EXISTS pg_win_seq;
CREATE SEQUENCE pg_win_seq START 1;
SELECT
    id,
    LAG(nextval('pg_win_seq'), 2, -1) OVER (ORDER BY id) AS lag_seq
FROM pg_win_lazy
ORDER BY id;
SELECT nextval('pg_win_seq');

SELECT setval('pg_win_seq', 1, false);
SELECT
    id,
    LEAD(nextval('pg_win_seq'), 2, -1) OVER (ORDER BY id) AS lead_seq
FROM pg_win_lazy
ORDER BY id;
SELECT nextval('pg_win_seq');

-- Tied RANK() output ordered only by rank (within-rank row order normalized via @tie-keys)
-- @tie-keys=1
SELECT
    RANK() OVER (ORDER BY salary DESC NULLS LAST) AS sal_rank,
    id,
    dept,
    salary
FROM pg_win_emp
ORDER BY sal_rank ASC;

-- 3-arg LAG/LEAD default type compatibility (PG branch-type checks + untyped literal coercion)
SELECT
    LAG(1, 1, '42') OVER () AS lag_lit,
    LAG(1::int, 1, 2.5::numeric) OVER () AS lag_num,
    LAG('2025-01-01'::date, 1, '2025-01-02') OVER () AS lag_date,
    LEAD(1, 1, 99) OVER () AS lead_int;

-- @error
SELECT LAG(1, 1, true) OVER ();

-- @error
SELECT LEAD('a'::text, 1, 42) OVER ();

-- @error
SELECT LAG(id, 1, UPPER('bad')) OVER (ORDER BY id) FROM pg_win_emp;

-- @sqlstate
SELECT LAG(1, 1, 'hello') OVER ();

DROP SEQUENCE pg_win_seq;
DROP TABLE pg_win_lazy;
DROP TABLE pg_win_emp;
