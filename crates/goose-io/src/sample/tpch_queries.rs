// Copyright 2026 GooseDB Developers
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Decision-support queries with fixed validation parameters, in query-number order.

pub(super) const QUERIES: &[(&str, &str)] = &[
    (
        "Pricing summary",
        r#"SELECT l_returnflag, l_linestatus,
    SUM(l_quantity) AS sum_qty,
    SUM(l_extendedprice) AS sum_base_price,
    SUM(l_extendedprice * (1 - l_discount)) AS sum_disc_price,
    SUM(l_extendedprice * (1 - l_discount) * (1 + l_tax)) AS sum_charge,
    AVG(l_quantity) AS avg_qty,
    AVG(l_extendedprice) AS avg_price,
    AVG(l_discount) AS avg_disc,
    COUNT(*) AS count_order
FROM lineitem
WHERE l_shipdate <= DATE '1998-12-01' - INTERVAL '90' DAY
GROUP BY l_returnflag, l_linestatus
ORDER BY l_returnflag, l_linestatus"#,
    ),
    (
        "Lowest-cost suppliers",
        r#"WITH regional_supply AS (
    SELECT ps_partkey, ps_supplycost, s_acctbal, s_name, n_name,
        s_address, s_phone, s_comment
    FROM partsupp
    JOIN supplier ON ps_suppkey = s_suppkey
    JOIN nation ON s_nationkey = n_nationkey
    JOIN region ON n_regionkey = r_regionkey
    WHERE r_name = 'EUROPE'
),
minimum_supply AS (
    SELECT ps_partkey, MIN(ps_supplycost) AS min_cost
    FROM regional_supply
    GROUP BY ps_partkey
)
SELECT s_acctbal, s_name, n_name, p_partkey, p_mfgr, s_address, s_phone, s_comment
FROM part
JOIN regional_supply AS rs ON p_partkey = rs.ps_partkey
JOIN minimum_supply AS ms
    ON p_partkey = ms.ps_partkey AND rs.ps_supplycost = ms.min_cost
WHERE p_size = 15 AND p_type LIKE '%BRASS'
ORDER BY s_acctbal DESC, n_name, s_name, p_partkey
LIMIT 100"#,
    ),
    (
        "Revenue from unshipped orders",
        r#"SELECT l_orderkey,
    SUM(l_extendedprice * (1 - l_discount)) AS revenue,
    o_orderdate, o_shippriority
FROM customer
JOIN orders ON c_custkey = o_custkey
JOIN lineitem ON o_orderkey = l_orderkey
WHERE c_mktsegment = 'BUILDING'
    AND o_orderdate < DATE '1995-03-15'
    AND l_shipdate > DATE '1995-03-15'
GROUP BY l_orderkey, o_orderdate, o_shippriority
ORDER BY revenue DESC, o_orderdate
LIMIT 10"#,
    ),
    (
        "Order priority and late receipt",
        r#"SELECT o_orderpriority, COUNT(*) AS order_count
FROM orders
WHERE o_orderdate >= DATE '1993-07-01'
    AND o_orderdate < DATE '1993-07-01' + INTERVAL '3' MONTH
    AND EXISTS (
        SELECT 1
        FROM lineitem
        WHERE l_orderkey = o_orderkey AND l_commitdate < l_receiptdate
    )
GROUP BY o_orderpriority
ORDER BY o_orderpriority"#,
    ),
    (
        "Revenue from local suppliers",
        r#"SELECT n_name, SUM(l_extendedprice * (1 - l_discount)) AS revenue
FROM region
JOIN nation ON r_regionkey = n_regionkey
JOIN customer ON n_nationkey = c_nationkey
JOIN orders ON c_custkey = o_custkey
JOIN lineitem ON o_orderkey = l_orderkey
JOIN supplier ON l_suppkey = s_suppkey AND s_nationkey = n_nationkey
WHERE r_name = 'ASIA'
    AND o_orderdate >= DATE '1994-01-01'
    AND o_orderdate < DATE '1994-01-01' + INTERVAL '1' YEAR
GROUP BY n_name
ORDER BY revenue DESC"#,
    ),
    (
        "Discount revenue forecast",
        r#"SELECT SUM(l_extendedprice * l_discount) AS revenue
FROM lineitem
WHERE l_shipdate >= DATE '1994-01-01'
    AND l_shipdate < DATE '1994-01-01' + INTERVAL '1' YEAR
    AND l_discount BETWEEN 0.05 AND 0.07
    AND l_quantity < 24"#,
    ),
    (
        "Bilateral trade volume",
        r#"WITH shipping AS (
    SELECT sn.n_name AS supp_nation, cn.n_name AS cust_nation,
        EXTRACT(YEAR FROM l_shipdate) AS l_year,
        l_extendedprice * (1 - l_discount) AS volume
    FROM lineitem
    JOIN supplier ON l_suppkey = s_suppkey
    JOIN nation AS sn ON s_nationkey = sn.n_nationkey
    JOIN orders ON l_orderkey = o_orderkey
    JOIN customer ON o_custkey = c_custkey
    JOIN nation AS cn ON c_nationkey = cn.n_nationkey
    WHERE l_shipdate BETWEEN DATE '1995-01-01' AND DATE '1996-12-31'
        AND (
            (sn.n_name = 'FRANCE' AND cn.n_name = 'GERMANY')
            OR (sn.n_name = 'GERMANY' AND cn.n_name = 'FRANCE')
        )
)
SELECT supp_nation, cust_nation, l_year, SUM(volume) AS revenue
FROM shipping
GROUP BY supp_nation, cust_nation, l_year
ORDER BY supp_nation, cust_nation, l_year"#,
    ),
    (
        "Market share by year",
        r#"WITH regional_orders AS (
    SELECT EXTRACT(YEAR FROM o_orderdate) AS o_year,
        sn.n_name AS supplier_nation,
        l_extendedprice * (1 - l_discount) AS volume
    FROM orders
    JOIN customer ON o_custkey = c_custkey
    JOIN nation AS cn ON c_nationkey = cn.n_nationkey
    JOIN region ON cn.n_regionkey = r_regionkey
    JOIN lineitem ON o_orderkey = l_orderkey
    JOIN supplier ON l_suppkey = s_suppkey
    JOIN nation AS sn ON s_nationkey = sn.n_nationkey
    JOIN part ON l_partkey = p_partkey
    WHERE r_name = 'AMERICA'
        AND o_orderdate BETWEEN DATE '1995-01-01' AND DATE '1996-12-31'
        AND p_type = 'ECONOMY ANODIZED STEEL'
)
SELECT o_year,
    SUM(CASE WHEN supplier_nation = 'BRAZIL' THEN volume ELSE 0 END)
        / SUM(volume) AS mkt_share
FROM regional_orders
GROUP BY o_year
ORDER BY o_year"#,
    ),
    (
        "Product profit by nation and year",
        r#"WITH profit AS (
    SELECT n_name AS nation, EXTRACT(YEAR FROM o_orderdate) AS o_year,
        l_extendedprice * (1 - l_discount) - ps_supplycost * l_quantity AS amount
    FROM lineitem
    JOIN part ON l_partkey = p_partkey
    JOIN partsupp ON l_partkey = ps_partkey AND l_suppkey = ps_suppkey
    JOIN supplier ON l_suppkey = s_suppkey
    JOIN nation ON s_nationkey = n_nationkey
    JOIN orders ON l_orderkey = o_orderkey
    WHERE p_name LIKE '%green%'
)
SELECT nation, o_year, SUM(amount) AS sum_profit
FROM profit
GROUP BY nation, o_year
ORDER BY nation, o_year DESC"#,
    ),
    (
        "Customers with the highest returned revenue",
        r#"SELECT c_custkey, c_name,
    SUM(l_extendedprice * (1 - l_discount)) AS revenue,
    c_acctbal, n_name, c_address, c_phone, c_comment
FROM customer
JOIN nation ON c_nationkey = n_nationkey
JOIN orders ON c_custkey = o_custkey
JOIN lineitem ON o_orderkey = l_orderkey
WHERE o_orderdate >= DATE '1993-10-01'
    AND o_orderdate < DATE '1993-10-01' + INTERVAL '3' MONTH
    AND l_returnflag = 'R'
GROUP BY c_custkey, c_name, c_acctbal, n_name, c_address, c_phone, c_comment
ORDER BY revenue DESC
LIMIT 20"#,
    ),
    (
        "High-value inventory",
        r#"WITH inventory AS (
    SELECT ps_partkey, ps_supplycost * ps_availqty AS inventory_value
    FROM partsupp
    JOIN supplier ON ps_suppkey = s_suppkey
    JOIN nation ON s_nationkey = n_nationkey
    WHERE n_name = 'GERMANY'
),
part_values AS (
    SELECT ps_partkey, SUM(inventory_value) AS value
    FROM inventory
    GROUP BY ps_partkey
)
SELECT ps_partkey, value
FROM part_values
WHERE value > (SELECT SUM(inventory_value) * 0.0001 FROM inventory)
ORDER BY value DESC"#,
    ),
    (
        "Ship modes and order priority",
        r#"SELECT l_shipmode,
    SUM(CASE WHEN o_orderpriority IN ('1-URGENT', '2-HIGH') THEN 1 ELSE 0 END)
        AS high_line_count,
    SUM(CASE WHEN o_orderpriority NOT IN ('1-URGENT', '2-HIGH') THEN 1 ELSE 0 END)
        AS low_line_count
FROM lineitem
JOIN orders ON l_orderkey = o_orderkey
WHERE l_shipmode IN ('MAIL', 'SHIP')
    AND l_shipdate < l_commitdate
    AND l_commitdate < l_receiptdate
    AND l_receiptdate >= DATE '1994-01-01'
    AND l_receiptdate < DATE '1994-01-01' + INTERVAL '1' YEAR
GROUP BY l_shipmode
ORDER BY l_shipmode"#,
    ),
    (
        "Distribution of orders per customer",
        r#"WITH customer_orders AS (
    SELECT c_custkey, COUNT(o_orderkey) AS c_count
    FROM customer
    LEFT JOIN orders ON c_custkey = o_custkey AND o_comment NOT LIKE '%special%requests%'
    GROUP BY c_custkey
)
SELECT c_count, COUNT(*) AS custdist
FROM customer_orders
GROUP BY c_count
ORDER BY custdist DESC, c_count DESC"#,
    ),
    (
        "Promotional revenue share",
        r#"SELECT 100.0 * SUM(
    CASE WHEN p_type LIKE 'PROMO%' THEN l_extendedprice * (1 - l_discount) ELSE 0 END
) / SUM(l_extendedprice * (1 - l_discount)) AS promo_revenue
FROM lineitem
JOIN part ON l_partkey = p_partkey
WHERE l_shipdate >= DATE '1995-09-01'
    AND l_shipdate < DATE '1995-09-01' + INTERVAL '1' MONTH"#,
    ),
    (
        "Highest-revenue suppliers",
        r#"WITH revenue0 (supplier_no, total_revenue) AS (
    SELECT l_suppkey, SUM(l_extendedprice * (1 - l_discount))
    FROM lineitem
    WHERE l_shipdate >= DATE '1996-01-01'
        AND l_shipdate < DATE '1996-01-01' + INTERVAL '3' MONTH
    GROUP BY l_suppkey
)
SELECT s_suppkey, s_name, s_address, s_phone, total_revenue
FROM supplier
JOIN revenue0 ON s_suppkey = supplier_no
WHERE total_revenue = (SELECT MAX(total_revenue) FROM revenue0)
ORDER BY s_suppkey"#,
    ),
    (
        "Suppliers per eligible part group",
        r#"SELECT p_brand, p_type, p_size, COUNT(DISTINCT ps_suppkey) AS supplier_cnt
FROM part
JOIN partsupp ON p_partkey = ps_partkey
WHERE p_brand <> 'Brand#45'
    AND p_type NOT LIKE 'MEDIUM POLISHED%'
    AND p_size IN (49, 14, 23, 45, 19, 3, 36, 9)
    AND NOT EXISTS (
        SELECT 1
        FROM supplier
        WHERE s_suppkey = ps_suppkey AND s_comment LIKE '%Customer%Complaints%'
    )
GROUP BY p_brand, p_type, p_size
ORDER BY supplier_cnt DESC, p_brand, p_type, p_size"#,
    ),
    (
        "Revenue from small-quantity orders",
        r#"WITH average_quantities AS (
    SELECT l_partkey AS part_key, AVG(l_quantity) AS avg_quantity
    FROM lineitem
    GROUP BY l_partkey
)
SELECT SUM(l_extendedprice) / 7.0 AS avg_yearly
FROM lineitem
JOIN part ON l_partkey = p_partkey
JOIN average_quantities ON l_partkey = part_key
WHERE p_brand = 'Brand#23'
    AND p_container = 'MED BOX'
    AND l_quantity < 0.2 * avg_quantity"#,
    ),
    (
        "High-volume customer orders",
        r#"WITH large_orders AS (
    SELECT l_orderkey, SUM(l_quantity) AS sum_qty
    FROM lineitem
    GROUP BY l_orderkey
    HAVING SUM(l_quantity) > 300
)
SELECT c_name, c_custkey, o_orderkey, o_orderdate, o_totalprice, sum_qty
FROM orders
JOIN large_orders ON o_orderkey = l_orderkey
JOIN customer ON o_custkey = c_custkey
ORDER BY o_totalprice DESC, o_orderdate
LIMIT 100"#,
    ),
    (
        "Revenue by brand and package ranges",
        r#"SELECT SUM(l_extendedprice * (1 - l_discount)) AS revenue
FROM lineitem
JOIN part ON l_partkey = p_partkey
WHERE l_shipmode IN ('AIR', 'AIR REG')
    AND l_shipinstruct = 'DELIVER IN PERSON'
    AND (
        (p_brand = 'Brand#12' AND p_container IN ('SM CASE', 'SM BOX', 'SM PACK', 'SM PKG')
            AND l_quantity BETWEEN 1 AND 11 AND p_size BETWEEN 1 AND 5)
        OR
        (p_brand = 'Brand#23' AND p_container IN ('MED BAG', 'MED BOX', 'MED PKG', 'MED PACK')
            AND l_quantity BETWEEN 10 AND 20 AND p_size BETWEEN 1 AND 10)
        OR
        (p_brand = 'Brand#34' AND p_container IN ('LG CASE', 'LG BOX', 'LG PACK', 'LG PKG')
            AND l_quantity BETWEEN 20 AND 30 AND p_size BETWEEN 1 AND 15)
    )"#,
    ),
    (
        "Suppliers with promotional inventory",
        r#"WITH shipped_quantities AS (
    SELECT l_partkey, l_suppkey, SUM(l_quantity) AS shipped_qty
    FROM lineitem
    WHERE l_shipdate >= DATE '1994-01-01'
        AND l_shipdate < DATE '1994-01-01' + INTERVAL '1' YEAR
    GROUP BY l_partkey, l_suppkey
),
promotional_suppliers AS (
    SELECT DISTINCT ps_suppkey
    FROM partsupp
    JOIN part ON ps_partkey = p_partkey
    JOIN shipped_quantities ON ps_partkey = l_partkey AND ps_suppkey = l_suppkey
    WHERE p_name LIKE 'forest%' AND ps_availqty > 0.5 * shipped_qty
)
SELECT s_name, s_address
FROM promotional_suppliers
JOIN supplier ON ps_suppkey = s_suppkey
JOIN nation ON s_nationkey = n_nationkey
WHERE n_name = 'CANADA'
ORDER BY s_name"#,
    ),
    (
        "Suppliers responsible for late orders",
        r#"SELECT s_name, COUNT(*) AS numwait
FROM supplier
JOIN nation ON s_nationkey = n_nationkey
JOIN lineitem AS delayed ON s_suppkey = delayed.l_suppkey
JOIN orders ON delayed.l_orderkey = o_orderkey
WHERE n_name = 'SAUDI ARABIA'
    AND o_orderstatus = 'F'
    AND delayed.l_receiptdate > delayed.l_commitdate
    AND EXISTS (
        SELECT 1 FROM lineitem AS peers
        WHERE peers.l_orderkey = delayed.l_orderkey AND peers.l_suppkey <> delayed.l_suppkey
    )
    AND NOT EXISTS (
        SELECT 1 FROM lineitem AS other_late
        WHERE other_late.l_orderkey = delayed.l_orderkey
            AND other_late.l_suppkey <> delayed.l_suppkey
            AND other_late.l_receiptdate > other_late.l_commitdate
    )
GROUP BY s_name
ORDER BY numwait DESC, s_name
LIMIT 100"#,
    ),
    (
        "Potential customers by calling code",
        r#"WITH eligible_customers AS (
    SELECT c_custkey, c_acctbal, SUBSTRING(c_phone FROM 1 FOR 2) AS cntrycode
    FROM customer
    WHERE SUBSTRING(c_phone FROM 1 FOR 2) IN ('13', '31', '23', '29', '30', '18', '17')
)
SELECT cntrycode, COUNT(*) AS numcust, SUM(c_acctbal) AS totacctbal
FROM eligible_customers
WHERE c_acctbal > (SELECT AVG(c_acctbal) FROM eligible_customers WHERE c_acctbal > 0)
    AND NOT EXISTS (SELECT 1 FROM orders WHERE o_custkey = c_custkey)
GROUP BY cntrycode
ORDER BY cntrycode"#,
    ),
];
