WITH events(user_id, score) AS (VALUES (1, 4), (2, 2), (1, 3)),
     users(id, region) AS (VALUES (1, 'west'), (2, 'east'))
SELECT u.region, SUM(e.score) AS total
FROM users AS u JOIN events AS e ON u.id = e.user_id
GROUP BY u.region
ORDER BY total DESC
