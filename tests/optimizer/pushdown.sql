WITH orders(id, amount) AS (VALUES (1, 20), (2, 50)),
     customers(id, active) AS (VALUES (1, true), (2, false))
SELECT o.id, o.amount
FROM orders AS o JOIN customers AS c ON o.id = c.id
WHERE c.active AND o.amount > 10 + 5
ORDER BY o.amount DESC
LIMIT 1
