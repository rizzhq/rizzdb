-- Adapted Tiny TPC-H analytical differential suite (SF=0.01-style miniature 8-table schema)
-- Verifies multi-way joins, correlated subqueries, GROUP BY, HAVING, ORDER BY, CASE, and
-- DECIMAL(12,2) precision across both row and column storage against live PostgreSQL.

-- @skip[planned:ISS-0023]: TPC-H date INTERVAL arithmetic (DATE '1998-12-01' - INTERVAL '90' DAY rewritten to exact literal date bounds)

DROP TABLE IF EXISTS tpch_lineitem;
DROP TABLE IF EXISTS tpch_orders;
DROP TABLE IF EXISTS tpch_partsupp;
DROP TABLE IF EXISTS tpch_part;
DROP TABLE IF EXISTS tpch_customer;
DROP TABLE IF EXISTS tpch_supplier;
DROP TABLE IF EXISTS tpch_nation;
DROP TABLE IF EXISTS tpch_region;

CREATE TABLE tpch_region (
    r_regionkey BIGINT PRIMARY KEY,
    r_name TEXT NOT NULL
);

CREATE TABLE tpch_nation (
    n_nationkey BIGINT PRIMARY KEY,
    n_name TEXT NOT NULL,
    n_regionkey BIGINT NOT NULL REFERENCES tpch_region(r_regionkey)
);

CREATE TABLE tpch_supplier (
    s_suppkey BIGINT PRIMARY KEY,
    s_name TEXT NOT NULL,
    s_nationkey BIGINT NOT NULL REFERENCES tpch_nation(n_nationkey),
    s_acctbal NUMERIC(12, 2) NOT NULL
);

CREATE TABLE tpch_customer (
    c_custkey BIGINT PRIMARY KEY,
    c_name TEXT NOT NULL,
    c_nationkey BIGINT NOT NULL REFERENCES tpch_nation(n_nationkey),
    c_mktsegment TEXT NOT NULL,
    c_acctbal NUMERIC(12, 2) NOT NULL
);

CREATE TABLE tpch_part (
    p_partkey BIGINT PRIMARY KEY,
    p_name TEXT NOT NULL,
    p_brand TEXT NOT NULL,
    p_type TEXT NOT NULL,
    p_size BIGINT NOT NULL,
    p_container TEXT NOT NULL,
    p_retailprice NUMERIC(12, 2) NOT NULL
);

CREATE TABLE tpch_partsupp (
    ps_partkey BIGINT NOT NULL REFERENCES tpch_part(p_partkey),
    ps_suppkey BIGINT NOT NULL REFERENCES tpch_supplier(s_suppkey),
    ps_availqty BIGINT NOT NULL,
    ps_supplycost NUMERIC(12, 2) NOT NULL,
    PRIMARY KEY (ps_partkey, ps_suppkey)
);

CREATE TABLE tpch_orders (
    o_orderkey BIGINT PRIMARY KEY,
    o_custkey BIGINT NOT NULL REFERENCES tpch_customer(c_custkey),
    o_orderstatus TEXT NOT NULL,
    o_totalprice NUMERIC(12, 2) NOT NULL,
    o_orderdate DATE NOT NULL,
    o_orderpriority TEXT NOT NULL,
    o_shippriority BIGINT NOT NULL
);

CREATE TABLE tpch_lineitem (
    l_orderkey BIGINT NOT NULL REFERENCES tpch_orders(o_orderkey),
    l_partkey BIGINT NOT NULL REFERENCES tpch_part(p_partkey),
    l_suppkey BIGINT NOT NULL REFERENCES tpch_supplier(s_suppkey),
    l_linenumber BIGINT NOT NULL,
    l_quantity NUMERIC(12, 2) NOT NULL,
    l_extendedprice NUMERIC(12, 2) NOT NULL,
    l_discount NUMERIC(12, 2) NOT NULL,
    l_tax NUMERIC(12, 2) NOT NULL,
    l_returnflag TEXT NOT NULL,
    l_linestatus TEXT NOT NULL,
    l_shipdate DATE NOT NULL,
    l_commitdate DATE NOT NULL,
    l_receiptdate DATE NOT NULL,
    l_shipinstruct TEXT NOT NULL,
    l_shipmode TEXT NOT NULL,
    PRIMARY KEY (l_orderkey, l_linenumber)
);

INSERT INTO tpch_region VALUES (0, 'AFRICA'), (1, 'AMERICA'), (2, 'ASIA'), (3, 'EUROPE');
INSERT INTO tpch_nation VALUES
    (1, 'USA', 1), (2, 'CANADA', 1), (3, 'JAPAN', 2), (4, 'GERMANY', 3), (5, 'FRANCE', 3);
INSERT INTO tpch_supplier VALUES
    (1, 'Sup#1', 1, 5000.00), (2, 'Sup#2', 3, 7200.50), (3, 'Sup#3', 4, 3100.25);
INSERT INTO tpch_customer VALUES
    (1, 'Cust#1', 1, 'BUILDING', 1200.00),
    (2, 'Cust#2', 3, 'BUILDING', 2500.50),
    (3, 'Cust#3', 4, 'AUTOMOBILE', 900.00),
    (4, 'Cust#4', 5, 'MACHINERY', 4100.75);
INSERT INTO tpch_part VALUES
    (1, 'green steel bolt', 'Brand#12', 'PROMO BURNISHED TIN', 5, 'SM CASE', 120.00),
    (2, 'blue green cable', 'Brand#23', 'STANDARD ANODIZED STEEL', 10, 'MED BAG', 250.50),
    (3, 'red copper gear', 'Brand#34', 'PROMO PLATED BRASS', 15, 'LG BOX', 410.00);
INSERT INTO tpch_partsupp VALUES
    (1, 1, 100, 80.00), (1, 2, 150, 75.50),
    (2, 2, 200, 180.00), (2, 3, 50, 190.25),
    (3, 1, 80, 300.00), (3, 3, 120, 295.00);
INSERT INTO tpch_orders VALUES
    (101, 1, 'O', 1500.00, DATE '1995-03-01', '1-URGENT', 1),
    (102, 2, 'F', 3200.50, DATE '1994-06-15', '2-HIGH', 0),
    (103, 1, 'O', 2100.00, DATE '1995-03-10', '3-MEDIUM', 2),
    (104, 3, 'F', 950.25, DATE '1994-11-20', '1-URGENT', 1),
    (105, 4, 'O', 4800.00, DATE '1996-02-05', '5-LOW', 0);
INSERT INTO tpch_lineitem VALUES
    (101, 1, 1, 1, 10.00, 1200.00, 0.05, 0.04, 'N', 'O', DATE '1995-03-20', DATE '1995-03-18', DATE '1995-03-25', 'DELIVER IN PERSON', 'AIR'),
    (101, 2, 2, 2, 5.00, 1252.50, 0.06, 0.02, 'N', 'O', DATE '1995-04-01', DATE '1995-04-05', DATE '1995-04-10', 'DELIVER IN PERSON', 'MAIL'),
    (102, 1, 2, 1, 20.00, 2400.00, 0.07, 0.05, 'R', 'F', DATE '1994-07-01', DATE '1994-07-05', DATE '1994-07-08', 'COLLECT COD', 'SHIP'),
    (102, 3, 3, 2, 12.00, 4920.00, 0.02, 0.03, 'A', 'F', DATE '1994-07-10', DATE '1994-07-12', DATE '1994-07-15', 'NONE', 'MAIL'),
    (103, 2, 3, 1, 15.00, 3757.50, 0.05, 0.04, 'N', 'O', DATE '1995-03-28', DATE '1995-03-25', DATE '1995-04-02', 'DELIVER IN PERSON', 'SHIP'),
    (104, 3, 1, 1, 8.00, 3280.00, 0.06, 0.02, 'R', 'F', DATE '1994-12-01', DATE '1994-12-02', DATE '1994-12-05', 'DELIVER IN PERSON', 'AIR'),
    (105, 1, 1, 1, 30.00, 3600.00, 0.04, 0.06, 'N', 'O', DATE '1996-02-20', DATE '1996-02-18', DATE '1996-02-25', 'DELIVER IN PERSON', 'TRUCK');

-- TPC-H Q1: Pricing Summary Report (exact DECIMAL SUM + AVG + COUNT)
SELECT
    l_returnflag,
    l_linestatus,
    SUM(l_quantity) AS sum_qty,
    SUM(l_extendedprice) AS sum_base_price,
    SUM(l_extendedprice * (1 - l_discount)) AS sum_disc_price,
    SUM(l_extendedprice * (1 - l_discount) * (1 + l_tax)) AS sum_charge,
    AVG(l_quantity) AS avg_qty,
    AVG(l_extendedprice) AS avg_price,
    AVG(l_discount) AS avg_disc,
    COUNT(*) AS count_order
FROM tpch_lineitem
WHERE l_shipdate <= DATE '1998-09-02'
GROUP BY l_returnflag, l_linestatus
ORDER BY l_returnflag, l_linestatus;

-- TPC-H Q2: Minimum Cost Supplier (correlated scalar MIN subquery over multi-way join)
SELECT
    s.s_acctbal,
    s.s_name,
    n.n_name,
    p.p_partkey,
    p.p_type
FROM tpch_part p
INNER JOIN tpch_partsupp ps ON p.p_partkey = ps.ps_partkey
INNER JOIN tpch_supplier s ON s.s_suppkey = ps.ps_suppkey
INNER JOIN tpch_nation n ON s.s_nationkey = n.n_nationkey
INNER JOIN tpch_region r ON n.n_regionkey = r.r_regionkey
WHERE p.p_size = 15
  AND p.p_type LIKE '%BRASS'
  AND r.r_name = 'EUROPE'
  AND ps.ps_supplycost = (
      SELECT MIN(ps2.ps_supplycost)
      FROM tpch_partsupp ps2
      INNER JOIN tpch_supplier s2 ON s2.s_suppkey = ps2.ps_suppkey
      INNER JOIN tpch_nation n2 ON s2.s_nationkey = n2.n_nationkey
      INNER JOIN tpch_region r2 ON n2.n_regionkey = r2.r_regionkey
      WHERE p.p_partkey = ps2.ps_partkey
        AND r2.r_name = 'EUROPE'
  )
ORDER BY s.s_acctbal DESC, n.n_name, s.s_name, p.p_partkey;

-- TPC-H Q3: Shipping Priority (3-way join + GROUP BY + ORDER BY revenue DESC)
SELECT
    l.l_orderkey,
    SUM(l.l_extendedprice * (1 - l.l_discount)) AS revenue,
    o.o_orderdate,
    o.o_shippriority
FROM tpch_customer c
INNER JOIN tpch_orders o ON c.c_custkey = o.o_custkey
INNER JOIN tpch_lineitem l ON l.l_orderkey = o.o_orderkey
WHERE c.c_mktsegment = 'BUILDING'
  AND o.o_orderdate < DATE '1995-03-15'
  AND l.l_shipdate > DATE '1995-03-15'
GROUP BY l.l_orderkey, o.o_orderdate, o.o_shippriority
ORDER BY revenue DESC, o.o_orderdate ASC;

-- TPC-H Q4: Order Priority Checking (correlated EXISTS in WHERE + GROUP BY)
SELECT
    o.o_orderpriority,
    COUNT(*) AS order_count
FROM tpch_orders o
WHERE o.o_orderdate >= DATE '1994-01-01'
  AND o.o_orderdate < DATE '1996-01-01'
  AND EXISTS (
      SELECT 1
      FROM tpch_lineitem l
      WHERE l.l_orderkey = o.o_orderkey
        AND l.l_commitdate < l.l_receiptdate
  )
GROUP BY o.o_orderpriority
ORDER BY o.o_orderpriority;

-- TPC-H Q5: Local Supplier Volume (6-way join + GROUP BY + ORDER BY)
SELECT
    n.n_name,
    SUM(l.l_extendedprice * (1 - l.l_discount)) AS revenue
FROM tpch_customer c
INNER JOIN tpch_orders o ON c.c_custkey = o.o_custkey
INNER JOIN tpch_lineitem l ON l.l_orderkey = o.o_orderkey
INNER JOIN tpch_supplier s ON l.l_suppkey = s.s_suppkey AND c.c_nationkey = s.s_nationkey
INNER JOIN tpch_nation n ON s.s_nationkey = n.n_nationkey
INNER JOIN tpch_region r ON n.n_regionkey = r.r_regionkey
WHERE r.r_name = 'AMERICA'
  AND o.o_orderdate >= DATE '1995-01-01'
  AND o.o_orderdate < DATE '1996-01-01'
GROUP BY n.n_name
ORDER BY revenue DESC;

-- TPC-H Q6: Forecasting Revenue Change
SELECT SUM(l_extendedprice * l_discount) AS revenue
FROM tpch_lineitem
WHERE l_shipdate >= DATE '1994-01-01'
  AND l_shipdate < DATE '1995-01-01'
  AND l_discount BETWEEN 0.05 AND 0.07
  AND l_quantity < 24;

-- TPC-H Q10: Returned Item Reporting (4-way join + GROUP BY + LIMIT)
SELECT
    c.c_custkey,
    c.c_name,
    SUM(l.l_extendedprice * (1 - l.l_discount)) AS revenue,
    c.c_acctbal,
    n.n_name
FROM tpch_customer c
INNER JOIN tpch_orders o ON c.c_custkey = o.o_custkey
INNER JOIN tpch_lineitem l ON l.l_orderkey = o.o_orderkey
INNER JOIN tpch_nation n ON c.c_nationkey = n.n_nationkey
WHERE o.o_orderdate >= DATE '1994-01-01'
  AND o.o_orderdate < DATE '1995-01-01'
  AND l.l_returnflag = 'R'
GROUP BY c.c_custkey, c.c_name, c.c_acctbal, n.n_name
ORDER BY revenue DESC, c.c_custkey ASC
LIMIT 10;

-- TPC-H Q11: Important Stock Identification (scalar subquery in HAVING)
SELECT
    ps.ps_partkey,
    SUM(ps.ps_supplycost * ps.ps_availqty) AS val
FROM tpch_partsupp ps
INNER JOIN tpch_supplier s ON ps.ps_suppkey = s.s_suppkey
INNER JOIN tpch_nation n ON s.s_nationkey = n.n_nationkey
WHERE n.n_name = 'GERMANY'
GROUP BY ps.ps_partkey
HAVING SUM(ps.ps_supplycost * ps.ps_availqty) > (
    SELECT SUM(ps2.ps_supplycost * ps2.ps_availqty) * 0.1
    FROM tpch_partsupp ps2
    INNER JOIN tpch_supplier s2 ON ps2.ps_suppkey = s2.s_suppkey
    INNER JOIN tpch_nation n2 ON s2.s_nationkey = n2.n_nationkey
    WHERE n2.n_name = 'GERMANY'
)
ORDER BY val DESC, ps.ps_partkey;

-- TPC-H Q12: Shipping Modes and Order Priority (CASE inside SUM)
SELECT
    l.l_shipmode,
    SUM(CASE WHEN o.o_orderpriority = '1-URGENT' OR o.o_orderpriority = '2-HIGH' THEN 1 ELSE 0 END) AS high_line_count,
    SUM(CASE WHEN o.o_orderpriority <> '1-URGENT' AND o.o_orderpriority <> '2-HIGH' THEN 1 ELSE 0 END) AS low_line_count
FROM tpch_orders o
INNER JOIN tpch_lineitem l ON o.o_orderkey = l.l_orderkey
WHERE l.l_shipmode IN ('MAIL', 'SHIP')
  AND l.l_commitdate < l.l_receiptdate
  AND l.l_shipdate < l.l_commitdate
  AND l.l_receiptdate >= DATE '1994-01-01'
  AND l.l_receiptdate < DATE '1995-01-01'
GROUP BY l.l_shipmode
ORDER BY l.l_shipmode;

-- TPC-H Q14: Promotion Effect (DECIMAL percentage division)
SELECT
    100.00 * SUM(CASE WHEN p.p_type LIKE 'PROMO%' THEN l.l_extendedprice * (1 - l.l_discount) ELSE 0 END)
    / SUM(l.l_extendedprice * (1 - l.l_discount)) AS promo_revenue
FROM tpch_lineitem l
INNER JOIN tpch_part p ON l.l_partkey = p.p_partkey
WHERE l.l_shipdate >= DATE '1995-03-01'
  AND l.l_shipdate < DATE '1995-04-01';

-- TPC-H Q15: Top Supplier (CREATE VIEW, scalar MAX subquery over view, DROP VIEW)
CREATE VIEW tpch_revenue0 (supplier_no, total_revenue) AS
    SELECT
        l_suppkey,
        SUM(l_extendedprice * (1 - l_discount))
    FROM tpch_lineitem
    WHERE l_shipdate >= DATE '1995-01-01'
      AND l_shipdate < DATE '1996-01-01'
    GROUP BY l_suppkey;

SELECT
    s.s_suppkey,
    s.s_name,
    r.total_revenue
FROM tpch_supplier s
INNER JOIN tpch_revenue0 r ON s.s_suppkey = r.supplier_no
WHERE r.total_revenue = (
    SELECT MAX(total_revenue) FROM tpch_revenue0
)
ORDER BY s.s_suppkey;

DROP VIEW tpch_revenue0;

-- TPC-H Q17: Small-Quantity-Order Revenue (correlated scalar AVG subquery in WHERE)
SELECT
    SUM(l.l_extendedprice) / 7.0 AS avg_yearly
FROM tpch_lineitem l
INNER JOIN tpch_part p ON p.p_partkey = l.l_partkey
WHERE p.p_brand = 'Brand#12'
  AND p.p_container = 'SM CASE'
  AND l.l_quantity < (
      SELECT 1.5 * AVG(l2.l_quantity)
      FROM tpch_lineitem l2
      WHERE l2.l_partkey = p.p_partkey
  );

-- TPC-H Q19: Discounted Revenue (disjunctive compound join filter)
SELECT SUM(l.l_extendedprice * (1 - l.l_discount)) AS revenue
FROM tpch_lineitem l
INNER JOIN tpch_part p ON p.p_partkey = l.l_partkey
WHERE (
    p.p_brand = 'Brand#12'
    AND p.p_container IN ('SM CASE', 'SM BOX', 'SM PACK', 'SM PKG')
    AND l.l_quantity >= 1 AND l.l_quantity <= 11
    AND p.p_size BETWEEN 1 AND 5
    AND l.l_shipmode IN ('AIR', 'AIR REG')
    AND l.l_shipinstruct = 'DELIVER IN PERSON'
) OR (
    p.p_brand = 'Brand#23'
    AND p.p_container IN ('MED BAG', 'MED BOX', 'MED PKG', 'MED PACK')
    AND l.l_quantity >= 10 AND l.l_quantity <= 20
    AND p.p_size BETWEEN 1 AND 10
    AND l.l_shipmode IN ('AIR', 'SHIP')
    AND l.l_shipinstruct = 'DELIVER IN PERSON'
);

-- TPC-H Q20: Potential Part Promotion (nested IN + correlated scalar SUM subquery)
SELECT
    s.s_name,
    n.n_name
FROM tpch_supplier s
INNER JOIN tpch_nation n ON s.s_nationkey = n.n_nationkey
WHERE s.s_suppkey IN (
    SELECT ps.ps_suppkey
    FROM tpch_partsupp ps
    WHERE ps.ps_partkey IN (
        SELECT p.p_partkey
        FROM tpch_part p
        WHERE p.p_name LIKE 'green%'
    )
    AND ps.ps_availqty > (
        SELECT 0.5 * SUM(l.l_quantity)
        FROM tpch_lineitem l
        WHERE l.l_partkey = ps.ps_partkey
          AND l.l_suppkey = ps.ps_suppkey
          AND l.l_shipdate >= DATE '1994-01-01'
          AND l.l_shipdate < DATE '1996-01-01'
    )
)
ORDER BY s.s_name;

-- TPC-H Q21: Suppliers Who Kept Orders Waiting (correlated EXISTS + NOT EXISTS + GROUP BY)
SELECT
    s.s_name,
    COUNT(*) AS numwait
FROM tpch_supplier s
INNER JOIN tpch_lineitem l1 ON s.s_suppkey = l1.l_suppkey
INNER JOIN tpch_orders o ON o.o_orderkey = l1.l_orderkey
INNER JOIN tpch_nation n ON s.s_nationkey = n.n_nationkey
WHERE o.o_orderstatus = 'F'
  AND l1.l_receiptdate > l1.l_commitdate
  AND EXISTS (
      SELECT 1
      FROM tpch_lineitem l2
      WHERE l2.l_orderkey = l1.l_orderkey
        AND l2.l_suppkey <> l1.l_suppkey
  )
  AND NOT EXISTS (
      SELECT 1
      FROM tpch_lineitem l3
      WHERE l3.l_orderkey = l1.l_orderkey
        AND l3.l_suppkey <> l1.l_suppkey
        AND l3.l_receiptdate > l3.l_commitdate
        AND l3.l_quantity > 15
  )
GROUP BY s.s_name
ORDER BY numwait DESC, s.s_name;

-- TPC-H Q22: Global Sales Opportunity (scalar AVG + correlated NOT EXISTS inside derived table)
SELECT
    custsale.seg,
    COUNT(*) AS numcust,
    SUM(custsale.c_acctbal) AS totacctbal
FROM (
    SELECT
        SUBSTRING(c.c_mktsegment FROM 1 FOR 4) AS seg,
        c.c_acctbal
    FROM tpch_customer c
    WHERE c.c_acctbal > (
        SELECT AVG(c2.c_acctbal)
        FROM tpch_customer c2
        WHERE c2.c_acctbal > 0.00
    )
    AND NOT EXISTS (
        SELECT 1
        FROM tpch_orders o
        WHERE o.o_custkey = c.c_custkey
          AND o.o_orderstatus = 'F'
    )
) AS custsale
GROUP BY custsale.seg
ORDER BY custsale.seg;

DROP TABLE tpch_lineitem;
DROP TABLE tpch_orders;
DROP TABLE tpch_partsupp;
DROP TABLE tpch_part;
DROP TABLE tpch_customer;
DROP TABLE tpch_supplier;
DROP TABLE tpch_nation;
DROP TABLE tpch_region;
