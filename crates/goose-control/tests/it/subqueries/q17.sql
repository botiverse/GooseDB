SELECT SUM(l_extendedprice) / 7.0 AS avg_yearly
FROM part JOIN lineitem ON l_partkey = p_partkey
WHERE p_brand = 'Brand#23' AND p_container = 'MED BOX'
  AND l_quantity < (
    SELECT 0.2 * AVG(peer.l_quantity)
    FROM lineitem peer WHERE peer.l_partkey = p_partkey
  )
