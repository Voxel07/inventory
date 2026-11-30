INSERT INTO app_users
    (id, created_at, updated_at, issuer, external_subject, name, role, roles, factions)
VALUES
    ('00000000-0000-4000-8000-000000000001', 0, 0, 'local-pilot', gen_random_uuid()::text, 'Local warehouse', 'warehouse_crew', '["warehouse_crew"]', '[]');

INSERT INTO app_users
    (id, created_at, updated_at, issuer, external_subject, name, role, roles, factions)
VALUES
    ('00000000-0000-4000-8000-000000000002', 0, 0, 'local-count', 'reviewer', 'Local count reviewer', 'admin', '["admin"]', '[]');

INSERT INTO items
    (id, created_at, updated_at, active, name, sku, category, current_operating_hours,
     min_stock, unit_value_cents, inventory_role, out_of_service, tracking_mode, event_tags)
VALUES
    ('00000000-0000-4000-8000-000000000010', 0, 0, true, 'Cable ties', 'PILOT-001', 'Supplies', 0,
     0, 0, 'consumable', false, 'bulk', '[]'),
    ('00000000-0000-4000-8000-000000000020', 0, 0, true, 'Gaffer tape', 'PILOT-002', 'Supplies', 0,
     0, 0, 'consumable', false, 'bulk', '[]');

INSERT INTO stock_transactions (id, created_at, updated_at, occurred_at, item_id, user_id, type, quantity, reason)
VALUES
    ('00000000-0000-4000-8000-000000000011', 0, 0, 0, '00000000-0000-4000-8000-000000000010',
     '00000000-0000-4000-8000-000000000001', 'added', 10, 'Pilot opening balance'),
    ('00000000-0000-4000-8000-000000000021', 0, 0, 0, '00000000-0000-4000-8000-000000000020',
     '00000000-0000-4000-8000-000000000001', 'added', 5, 'Pilot opening balance');
