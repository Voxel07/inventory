-- Apply after tests/fixtures/rust-benchmark.sql to both disposable backends.
BEGIN;
INSERT INTO storage_locations (id, parent_location_id, active, map_zoom, created_at, updated_at, code, full_code, name)
VALUES ('00000000-0000-4000-8000-000000000101', NULL, true, 16, 0, 0, 'BENCH', 'BENCH', 'Benchmark site'),
       ('00000000-0000-4000-8000-000000000102', '00000000-0000-4000-8000-000000000101', true, 16, 0, 0, 'STORE', 'BENCH-STORE', 'Benchmark stockroom');
UPDATE items SET storage_location_id='00000000-0000-4000-8000-000000000102',
                 return_location_id='00000000-0000-4000-8000-000000000102'
WHERE sku LIKE 'BENCH-%';
INSERT INTO inventory_positions (id,item_id,location_id,quantity_on_hand,quantity_damaged,quantity_in_transit,quantity_quarantined,created_at,updated_at,version)
SELECT md5('bench-position-'||id::text)::uuid, id, storage_location_id,10,0,0,0,0,0,0
FROM items WHERE sku LIKE 'BENCH-%';
COMMIT;
ANALYZE;
