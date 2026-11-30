-- Run only against the initialized disposable Rust benchmark database.
-- The current catalog slice supports public whole-unit bulk items.
BEGIN;
INSERT INTO items
    (id, sku, name, category, active, created_at, updated_at, current_operating_hours,
     min_stock, unit_value_cents, inventory_role, out_of_service, tracking_mode, event_tags)
SELECT md5('rust-benchmark-item-' || n)::uuid,
       'BENCH-' || lpad(n::text, 5, '0'),
       'Benchmark item ' || lpad(n::text, 5, '0'),
       CASE WHEN n % 5 = 0 THEN 'Equipment' ELSE 'Supplies' END,
       true, 0, 0, 0, 0, 0, 'returnable', false, 'bulk', '[]'
FROM generate_series(1, 10000) AS n;

INSERT INTO stock_transactions
    (id, item_id, user_id, type, quantity, reason, availability_before, availability_after,
     created_at, updated_at, occurred_at)
SELECT md5('rust-benchmark-movement-' || n || '-' || m)::uuid,
       md5('rust-benchmark-item-' || n)::uuid,
       '00000000-0000-4000-8000-000000000001',
       'adjusted', 1, 'Benchmark load', m - 1, m, m, m, m
FROM generate_series(1, 10000) AS n
CROSS JOIN generate_series(1, 10) AS m;
COMMIT;

ANALYZE items;
ANALYZE stock_transactions;
ANALYZE inventory_positions;
