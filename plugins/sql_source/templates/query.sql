-- The rows past the last one sent (emit new, cursor: id), oldest first.
-- :@cursor is the last sent row's id (cursor_start before the first).
SELECT id, customer, total, create_time
FROM orders
WHERE id > :@cursor
ORDER BY id
LIMIT 1000
