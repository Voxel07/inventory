-- Canonical PostgreSQL schema for a fresh disposable database.
-- Edit this baseline and the entity definitions directly; no upgrade/backfill steps.

-- Trigram indexes serve the catalog's substring search (lower(name|sku|category) like '%term%').
-- Keep extension operators in the same schema across Flyway test profiles.
create extension if not exists pg_trgm with schema public;

create table app_users (
    created_at bigint not null,
    updated_at bigint not null,
    id uuid not null,
    email varchar(255),
    -- Personal ntfy topic for push delivery; the server URL and credentials are deployment configuration.
    ntfy_topic varchar(64) check (ntfy_topic ~ '^[A-Za-z0-9_-]{1,64}$'),
    -- Personal webhook URL; host reachability is validated by the application.
    webhook_url varchar(2048) check (webhook_url like 'https://%'),
    -- Phone navigation layout: destination key -> 'bottom' | 'top'; null means the app's default layout.
    mobile_navigation jsonb check (mobile_navigation is null or jsonb_typeof(mobile_navigation) = 'object'),
    issuer varchar(255) not null,
    external_subject varchar(255) not null,
    name varchar(255) not null,
    role varchar(255) not null default 'read_only' check (role in ('tenant','read_only','faction_leader','ash','warehouse_crew','admin')),
    roles jsonb not null default '["read_only"]' check (jsonb_typeof(roles) = 'array' and jsonb_array_length(roles) > 0),
    access_revision bigint not null default 0,
    factions jsonb not null,
    primary key (id),
    constraint uq_app_users_identity unique (issuer, external_subject)
);

create table assemblies (
    active boolean not null,
    created_at bigint not null,
    updated_at bigint not null,
    id uuid not null,
    image_object_key varchar(1024),
    category varchar(255),
    subcategory varchar(255),
    description varchar(255),
    hint varchar(255),
    name varchar(255) not null,
    event_tags jsonb not null,
    primary key (id)
);

create table assembly_items (
    quantity integer not null,
    assembly_id uuid not null,
    item_id uuid not null,
    primary key (assembly_id, item_id)
);

create table asset_instances (
    active boolean not null,
    operating_hours numeric(38,2) not null,
    purchase_date bigint,
    purchase_price_cents integer,
    replacement_value_cents integer,
    created_at bigint not null,
    updated_at bigint not null,
    version bigint not null,
    current_custodian_id uuid,
    current_location_id uuid,
    id uuid not null,
    item_id uuid not null,
    asset_code varchar(255) not null unique,
    availability_status varchar(255) not null check ((availability_status in ('available','reserved','staged','in_transit','in_custody','in_field','returned_pending_check','damaged','in_repair','in_maintenance','lost','written_off'))),
    condition_status varchar(255) not null check ((condition_status in ('new_condition','good','fair','damaged','unsafe','lost'))),
    manufacturer varchar(255),
    model varchar(255),
    notes varchar(255),
    serial_number varchar(255),
    out_of_service boolean not null,
    primary key (id)
);

create table custody_handover_lines (
    quantity integer not null,
    created_at bigint not null,
    updated_at bigint not null,
    asset_instance_id uuid,
    handover_id uuid not null,
    id uuid not null,
    item_id uuid not null,
    order_line_id uuid not null,
    condition_notes varchar(255),
    primary key (id)
);

create table custody_handovers (
    condition_confirmed boolean not null,
    created_at bigint not null,
    occurred_at bigint not null,
    updated_at bigint not null,
    collector_id uuid,
    order_id uuid not null,
    id uuid not null,
    idempotency_key uuid unique,
    location_id uuid,
    marshal_id uuid not null,
    acknowledgement_object_key varchar(255),
    collector_name varchar(255) not null,
    handover_code varchar(255) not null unique,
    handover_type varchar(255) not null check ((handover_type in ('checkout','checkin'))),
    notes varchar(255),
    primary key (id)
);

create table damage_reports (
    position_quantities JSONB NOT NULL DEFAULT '{}',
    assembly_id uuid,
    quantity integer not null,
    repaired_quantity integer not null,
    safety_impact boolean not null,
    written_off_quantity integer not null,
    created_at bigint not null,
    updated_at bigint not null,
    asset_instance_id uuid,
    order_id uuid,
    handler_id uuid,
    handover_id uuid,
    id uuid not null,
    idempotency_key uuid unique,
    item_id uuid ,
    reporter_id uuid not null,
    description varchar(2000) not null,
    resolution_notes varchar(255),
    severity varchar(255) not null check ((severity in ('low','medium','high','critical','total_loss'))),
    status varchar(255) not null check ((status in ('reported','triaged','awaiting_repair','in_review','in_repair','repaired','verified','returned_to_service','written_off','resolved'))),
    primary key (id),
    constraint ck_damage_reports_single_target check (
    (item_id is not null and assembly_id is null)
    or (item_id is null and assembly_id is not null)
)
);

create table domain_event_outbox (
    aggregate_revision bigint not null default 0,
    attempt_count integer not null,
    available_at bigint not null,
    created_at bigint not null,
    occurred_at bigint not null,
    published_at bigint,
    updated_at bigint not null,
    actor_id uuid,
    impersonator_id uuid,
    aggregate_id uuid not null,
    event_id uuid not null unique,
    id uuid not null,
    idempotency_key uuid,
    last_error varchar(2000),
    trace_context jsonb not null,
    aggregate_type varchar(255) not null,
    event_type varchar(255) not null,
    status varchar(255) not null check ((status in ('pending','processing','published','failed','dead_letter'))),
    payload jsonb not null,
    primary key (id)
);

create table event_occurrences (
    daily_main_meal_stamps integer not null default 4 check (daily_main_meal_stamps between 0 and 1000),
    daily_breakfast_stamps integer not null default 1 check (daily_breakfast_stamps between 0 and 1000),
    first_day_main_meal_stamps integer not null default 2 check (first_day_main_meal_stamps between 0 and 1000),
    end_date bigint not null,
    start_date bigint not null,
    created_at bigint not null,
    updated_at bigint not null,
    id uuid not null,
    event_type varchar(255) not null,
    name varchar(255) not null,
    notes varchar(255),
    status varchar(255) not null,
    planned_quantities jsonb,
    used_quantities jsonb,
    primary key (id)
);

-- People attending events; an Authentik account link is optional (event crew usually has none).
create table event_people (
    id uuid primary key,
    created_at bigint not null,
    updated_at bigint not null,
    name varchar(255) not null check (length(trim(name)) > 0),
    user_id uuid unique references app_users(id) on delete set null
);
create index idx_event_people_name on event_people(lower(name));

create table event_attendees (
    id uuid primary key,
    event_id uuid not null references event_occurrences(id) on delete cascade,
    person_id uuid not null references event_people(id),
    created_at bigint not null,
    updated_at bigint not null,
    arrives_at bigint,
    leaves_at bigint,
    food_stamps_issued boolean not null default false,
    notes varchar(2000),
    constraint uq_event_attendees_person unique (event_id, person_id),
    check (leaves_at is null or arrives_at is null or leaves_at >= arrives_at)
);
create index idx_event_attendees_person on event_attendees(person_id);

-- Faction roles name one of the event type's factions; only event crew carries a work assignment.
create table event_attendee_roles (
    attendee_id uuid not null references event_attendees(id) on delete cascade,
    role varchar(255) not null check (role in ('faction_leader', 'faction_deputy', 'faction_hq_crew', 'as_held', 'event_crew')),
    faction_id uuid,
    assignment varchar(255),
    check ((role in ('faction_leader', 'faction_deputy', 'faction_hq_crew')) = (faction_id is not null)),
    check (role = 'event_crew' or assignment is null),
    constraint uq_event_attendee_role unique nulls not distinct (attendee_id, role, faction_id)
);
create index idx_event_attendee_roles_faction on event_attendee_roles(faction_id);

create table event_timeline_entries (
    id uuid primary key,
    event_id uuid not null references event_occurrences(id) on delete cascade,
    created_at bigint not null,
    updated_at bigint not null,
    category varchar(255) not null check (category in ('in_game', 'preparation', 'catering')),
    title varchar(255) not null check (length(trim(title)) > 0),
    starts_at bigint not null,
    ends_at bigint,
    owner varchar(255),
    location varchar(255),
    status varchar(255) not null check (status in ('planned', 'in_progress', 'completed')),
    description varchar(2000),
    check (ends_at is null or ends_at >= starts_at)
);
create index idx_event_timeline_event_start on event_timeline_entries(event_id, starts_at);

create table order_history (
    id bigint generated by default as identity,
    occurred_at bigint not null,
    actor_id uuid not null,
    order_id uuid not null,
    idempotency_key uuid unique,
    action varchar(255) not null,
    from_status varchar(255),
    notes varchar(4000),
    to_status varchar(255),
    delta_snapshot jsonb not null,
    primary key (id)
);

create table order_lines (
    line_number integer not null,
    source_location_id uuid,
    allocated_quantity integer not null,
    consumed_quantity integer not null,
    damaged_quantity integer not null,
    handed_over_quantity integer not null,
    missing_quantity integer not null,
    prepared_quantity integer not null,
    requested_quantity integer not null,
    reserved_quantity integer not null,
    returned_quantity integer not null,
    written_off_quantity integer not null,
    created_at bigint not null,
    updated_at bigint not null,
    order_id uuid not null,
    id uuid not null,
    item_id uuid not null,
    source_assembly_id uuid,
    notes varchar(255),
    primary key (id)
);

-- Things the inventory does not hold yet; procurement links an item, orders it or declines the request.
create table order_item_requests (
    line_number integer not null,
    quantity integer not null check (quantity > 0),
    received_quantity integer not null default 0 check (received_quantity >= 0 and received_quantity <= quantity),
    created_at bigint not null,
    updated_at bigint not null,
    declined_at bigint,
    order_id uuid not null,
    id uuid not null,
    item_id uuid,
    purchase_order_id uuid,
    resolved_by uuid,
    name varchar(160) not null,
    link varchar(2000),
    note varchar(2000),
    decline_reason varchar(2000),
    constraint ck_item_request_decline check ((declined_at is null) = (decline_reason is null)),
    primary key (id)
);

create table orders (
    kind varchar(16) not null check (kind in ('faction', 'general')),
    name varchar(160),
    purpose varchar(4000),
    pickup_latitude float(53),
    pickup_longitude float(53),
    requested_pickup_date bigint,
    created_at bigint not null,
    updated_at bigint not null,
    created_by uuid not null,
    event_occurrence_id uuid,
    faction_id uuid,
    id uuid not null,
    picked_up_by uuid,
    pickup_location_id uuid,
    prepared_by uuid,
    ready_by uuid,
    returned_by uuid,
    collector_name varchar(255),
    notes varchar(255),
    order_code varchar(255) unique,
    status varchar(255) not null check ((status in ('draft','submitted','preparing','ready','picked_up','partially_returned','returned','closed','cancelled'))),
    constraint ck_order_kind_fields check (
        (kind = 'faction' and faction_id is not null and event_occurrence_id is not null and order_code is not null)
        or (kind = 'general' and faction_id is null and order_code is null and name is not null and purpose is not null)),
    primary key (id)
);

create table factions (
    is_active boolean not null,
    created_at bigint not null,
    updated_at bigint not null,
    id uuid not null,
    event_type varchar(255) not null,
    name varchar(255) not null,
    slug varchar(255) not null,
    primary key (id),
    -- Faction memberships from the identity provider are EVENT:slug keys.
    constraint uq_faction_event_slug unique (event_type, slug)
);




create table goods_receipt_lines (
    damaged_quantity integer not null,
    expected_quantity integer not null,
    received_quantity integer not null,
    rejected_quantity integer not null,
    created_at bigint not null,
    updated_at bigint not null,
    goods_receipt_id uuid not null,
    id uuid not null,
    item_id uuid not null,
    lot_id uuid,
    purchase_order_line_id uuid not null,
    receiving_notes varchar(255),
    primary key (id)
);

create table goods_receipts (
    created_at bigint not null,
    received_at bigint not null,
    updated_at bigint not null,
    id uuid not null,
    idempotency_key uuid unique,
    purchase_order_id uuid not null,
    received_by uuid not null,
    receiving_location_id uuid not null,
    notes varchar(255),
    receipt_number varchar(255) not null unique,
    status varchar(255) not null check ((status in ('draft','posted','partially_accepted','rejected','reversed'))),
    primary key (id)
);

create table inventory_count_lines (
    expected_asset_version bigint,
    expected_asset_state varchar(255),
    approved_quantity integer,
    counted_quantity integer,
    expected_quantity integer not null,
    recounted_quantity integer,
    variance_quantity integer,
    created_at bigint not null,
    updated_at bigint not null,
    asset_instance_id uuid,
    count_session_id uuid not null,
    counted_by uuid,
    id uuid not null,
    item_id uuid not null,
    location_id uuid not null,
    lot_id uuid,
    notes varchar(255),
    primary key (id)
);

create table inventory_count_sessions (
    blind_count boolean not null,
    approved_at bigint,
    completed_at bigint,
    created_at bigint not null,
    started_at bigint,
    updated_at bigint not null,
    approved_by uuid,
    created_by uuid not null,
    id uuid not null,
    item_id uuid,
    location_id uuid,
    category varchar(255),
    notes varchar(255),
    session_number varchar(255) not null unique,
    status varchar(255) not null check ((status in ('draft','counting','awaiting_recount','awaiting_approval','approved','posted','cancelled'))),
    primary key (id)
);

create table inventory_lots (
    expiry_date bigint,
    created_at bigint not null,
    updated_at bigint not null,
    id uuid not null,
    item_id uuid not null,
    lot_number varchar(255) not null,
    status varchar(255) not null check ((status in ('available','hold','recalled','expired','depleted'))),
    primary key (id),
    constraint uq_item_lot_number unique (item_id, lot_number),
    -- Target of the composite (lot_id, item_id) references: a lot never serves another item's stock or history.
    constraint uq_lot_item unique (id, item_id)
);

create table inventory_positions (
    quantity_damaged integer not null,
    quantity_in_transit integer not null,
    quantity_on_hand integer not null,
    quantity_quarantined integer not null,
    created_at bigint not null,
    last_counted_at bigint,
    updated_at bigint not null,
    version bigint not null,
    id uuid not null,
    item_id uuid not null,
    location_id uuid not null,
    lot_id uuid,
    primary key (id),
    -- One bulk (lot-less) position per item and location as well: NULL lots are not distinct.
    constraint uq_position_item_location_lot unique nulls not distinct (item_id, location_id, lot_id),
    constraint uq_position_item unique (id, item_id)
);

create table inventory_transfer_lines (
    discrepancy_quantity integer not null,
    picked_quantity integer not null,
    received_quantity integer not null,
    requested_quantity integer not null,
    created_at bigint not null,
    updated_at bigint not null,
    asset_instance_id uuid,
    id uuid not null,
    item_id uuid not null,
    lot_id uuid,
    transfer_id uuid not null,
    discrepancy_notes varchar(255),
    primary key (id)
);

create table inventory_transfers (
    created_at bigint not null,
    dispatched_at bigint,
    received_at bigint,
    updated_at bigint not null,
    destination_location_id uuid not null,
    id uuid not null,
    idempotency_key uuid unique,
    received_by uuid,
    requested_by uuid not null,
    source_location_id uuid not null,
    notes varchar(255),
    status varchar(255) not null check ((status in ('requested','picking','in_transit','partially_received','received','cancelled'))),
    transfer_number varchar(255) not null unique,
    primary key (id)
);

create table item_images (
    display_order integer not null,
    created_at bigint not null,
    id uuid not null,
    item_id uuid not null,
    object_key varchar(1000) not null,
    primary key (id)
);

create table items (
    equipment_revision bigint not null default 0,
    availability_policy varchar(255) not null default 'available',
    keeper_contact varchar(255),
    keeper_name varchar(255),
    owner_name varchar(255),
    ownership_type varchar(255) not null default 'organization',
    active boolean not null,
    battery_replacement_due bigint,
    best_before_date bigint,
    container_size numeric(9,0) check (container_size >= 1),
    current_operating_hours numeric(38,2) not null,
    tracks_runtime boolean not null default false,
    fuel_consumption_l_100km numeric(38,2),
    min_stock integer not null,
    unit varchar(32),
    quantity_decimals integer not null default 0 check (quantity_decimals in (0, 2)),
    unit_capacity numeric(12,3) check (unit_capacity > 0),
    unit_value_cents integer not null,
    created_at bigint not null,
    updated_at bigint not null,
    id uuid not null,
    return_location_id uuid,
    storage_location_id uuid,
    category varchar(255) not null,
    description text,
    hint varchar(255),
    inventory_role varchar(255) not null check ((inventory_role in ('consumable','returnable'))),
    out_of_service boolean not null,
    name varchar(255) not null,
    position_details varchar(255),
    sku varchar(255) not null unique,
    subcategory varchar(255),
    supplier varchar(255),
    purchase_url varchar(2048),
    tracking_mode varchar(255) not null check ((tracking_mode in ('bulk','serialized','lot_tracked'))),
    event_tags jsonb not null,
    primary key (id),
    constraint equipment_owner_policy check (
    ownership_type = 'organization' or owner_name is not null)
);

create table maintenance_records (
    operating_hours numeric(38,2),
    created_at bigint not null,
    next_due_at bigint,
    performed_at bigint not null,
    asset_instance_id uuid,
    id uuid not null,
    inspector_user_id uuid not null,
    item_id uuid not null,
    maintenance_schedule_id uuid,
    certificate_number varchar(255),
    certificate_object_key varchar(255),
    notes varchar(255),
    result varchar(255) not null check ((result in ('passed','failed','advisory'))),
    type varchar(255) not null check ((type in ('dguv_v3','generator_service','battery_test','chrono_fps'))),
    primary key (id)
);

create table maintenance_schedules (
    active boolean not null,
    checkout_blocking boolean not null,
    interval_value numeric(38,2) not null,
    next_due_value numeric(38,2),
    warning_window numeric(38,2) not null,
    created_at bigint not null,
    next_due_at bigint,
    updated_at bigint not null,
    asset_instance_id uuid,
    id uuid not null,
    item_id uuid not null,
    responsible_person_id uuid,
    required_checklist varchar(4000),
    interval_type varchar(255) not null check ((interval_type in ('date','operating_hours','usage_count'))),
    maintenance_type varchar(255) not null check ((maintenance_type in ('dguv_v3','generator_service','battery_test','chrono_fps'))),
    primary key (id)
);

create table notifications (
    delivery_attempts integer not null,
    created_at bigint not null,
    delivered_at bigint,
    read_at bigint,
    updated_at bigint not null,
    order_id uuid,
    id uuid not null,
    recipient_id uuid not null,
    last_delivery_error varchar(2000),
    delivery_status varchar(255) not null,
    type varchar(255) not null,
    payload jsonb not null,
    dedupe_key varchar(512),
    -- Channels (gateway, webhook, ntfy) that acknowledged; retries skip them.
    delivered_channels jsonb not null default '[]',
    primary key (id)
);
create unique index notifications_dedupe on notifications(recipient_id, type, dedupe_key) where dedupe_key is not null;

create table order_line_asset_assignments (
    reconciled boolean not null,
    created_at bigint not null,
    updated_at bigint not null,
    asset_instance_id uuid not null,
    order_id uuid not null,
    id uuid not null,
    order_line_id uuid not null,
    primary key (id),
    constraint uq_order_assigned_asset unique (order_id, asset_instance_id)
);

create index order_asset_assignments_by_asset on order_line_asset_assignments(asset_instance_id);

create table purchase_order_lines (
    ordered_quantity integer not null,
    received_quantity integer not null,
    unit_price_cents integer not null,
    created_at bigint not null,
    updated_at bigint not null,
    id uuid not null,
    item_id uuid not null,
    purchase_order_id uuid not null,
    notes varchar(255),
    primary key (id),
    constraint uq_purchase_order_item unique (purchase_order_id, item_id)
);

create table purchase_orders (
    expected_delivery_date bigint,
    order_date bigint not null,
    created_at bigint not null,
    updated_at bigint not null,
    created_by uuid not null,
    event_occurrence_id uuid,
    id uuid not null,
    vendor_id uuid not null,
    notes varchar(255),
    order_number varchar(255) not null unique,
    status varchar(255) not null check ((status in ('draft','ordered','partially_received','received','cancelled','closed'))),
    primary key (id)
);

create table repair_cases (
    repaired_pending_quantity INTEGER NOT NULL DEFAULT 0,
    safety_impact boolean not null,
    completed_at bigint,
    created_at bigint not null,
    started_at bigint,
    updated_at bigint not null,
    approved_by uuid,
    asset_instance_id uuid,
    damage_report_id uuid not null unique,
    handover_id uuid,
    id uuid not null,
    repair_owner_id uuid,
    repair_vendor_id uuid,
    notes text,
    parts_and_cost_notes text,
    status varchar(255) not null check ((status in ('reported','triaged','awaiting_repair','in_repair','repaired','verified','returned_to_service','written_off'))),
    verification_result text,
    primary key (id)
);

create table return_reconciliations (
    quantity integer not null,
    created_at bigint not null,
    updated_at bigint not null,
    asset_instance_id uuid,
    order_id uuid not null,
    id uuid not null,
    idempotency_key uuid,
    item_id uuid not null,
    order_line_id uuid not null,
    recorded_by uuid not null,
    condition_after varchar(255) check ((condition_after in ('new_condition','good','fair','damaged','unsafe','lost'))),
    condition_before varchar(255) check ((condition_before in ('new_condition','good','fair','damaged','unsafe','lost'))),
    notes varchar(255),
    outcome varchar(255) not null check ((outcome in ('returned_good','consumed','returned_damaged','missing','returned_late','written_off'))),
    primary key (id)
);

create table return_submissions (
    pending_asset_version bigint,
    event_occurrence_id UUID,
    member_command_id uuid unique,
    quantity integer not null,
    acknowledged_at bigint,
    created_at bigint not null,
    updated_at bigint not null,
    acknowledged_by_id uuid,
    asset_instance_id uuid,
    expected_return_location_id uuid,
    order_id uuid,
    id uuid not null,
    item_id uuid not null,
    returned_for_user_id uuid not null,
    submitted_by_id uuid not null,
    acknowledgement_notes varchar(255),
    notes varchar(255),
    placement_image_object_key varchar(255),
    previous_asset_state varchar(255) check ((previous_asset_state in ('available','reserved','staged','in_transit','in_custody','in_field','returned_pending_check','damaged','in_repair','in_maintenance','lost','written_off'))),
    status varchar(255) not null check ((status in ('pending','accepted','rejected'))),
    runtime_hours numeric(12,2),
    primary key (id)
);

create table stock_reservations (
    position_id uuid,
    released_quantity integer not null,
    requested_quantity integer not null,
    reserved_quantity integer not null,
    created_at bigint not null,
    released_at bigint,
    updated_at bigint not null,
    version bigint not null,
    asset_instance_id uuid,
    created_by uuid not null,
    order_id uuid not null,
    id uuid not null,
    item_id uuid not null,
    location_id uuid,
    order_line_id uuid not null,
    active_asset_key varchar(255),
    status varchar(255) not null check ((status in ('active','partially_released','converted_to_custody','released','closed'))),
    primary key (id),
    constraint uq_active_asset_reservation unique (asset_instance_id, active_asset_key)
);

create table stock_transactions (
    sequence bigint generated always as identity unique,
    issue_quantities JSONB NOT NULL DEFAULT '{}',
    position_quantities JSONB NOT NULL DEFAULT '{}',
    lot_id UUID,
    custody_write_off boolean not null default false,
    event_occurrence_id uuid,
    availability_after integer,
    availability_before integer,
    quantity integer not null,
    created_at bigint not null,
    occurred_at bigint not null,
    updated_at bigint not null,
    asset_instance_id uuid,
    client_command_id uuid,
    damage_report_id uuid,
    destination_location_id uuid,
    order_id uuid,
    id uuid not null,
    idempotency_key uuid unique,
    item_id uuid not null,
    related_entity_id uuid,
    source_location_id uuid,
    user_id uuid not null,
    event_type varchar(255),
    faction varchar(255),
    notes varchar(255),
    reason varchar(255),
    related_entity_type varchar(255),
    type varchar(255) not null check ((type in ('received','adjusted','putaway','reserved','reservation_released','transfer_out','transfer_in','staged','checkout','checkin','added','consumed','damaged','missing','repaired','written_off'))),
    primary key (id)
);

create table storage_locations (
    parent_location_id uuid,
    keeper_user_id uuid,
    active boolean not null,
    latitude float(53),
    longitude float(53),
    map_zoom integer not null,
    created_at bigint not null,
    updated_at bigint not null,
    id uuid not null,
    map_overlay_url varchar(1000),
    code varchar(32) not null,
    full_code varchar(400) not null,
    description varchar(255),
    name varchar(255) not null,
    overlay_bounds jsonb,
    map_outline jsonb,
    primary key (id),
    constraint storage_location_not_own_parent check (parent_location_id <> id)
);

create table runtime_entries (
    id uuid not null,
    created_at bigint not null,
    updated_at bigint not null,
    item_id uuid not null references items(id),
    asset_instance_id uuid references asset_instances(id),
    event_occurrence_id uuid references event_occurrences(id),
    order_id uuid references orders(id),
    recorded_by_id uuid not null references app_users(id),
    hours numeric(12,2) not null,
    reading_after numeric(12,2) not null check (reading_after >= 0),
    source varchar(255) not null check ((source in ('manual','return_check','maintenance','correction'))),
    recorded_at bigint not null,
    notes varchar(255),
    primary key (id)
);

create table sync_command_audit (
    resolution_note varchar(2000),
    resolution_root uuid,
    supersedes uuid,
    retry_count integer not null,
    created_at bigint not null,
    local_timestamp bigint,
    updated_at bigint not null,
    command_id uuid not null unique,
    id uuid not null,
    user_id uuid not null,
    conflict_message varchar(2000),
    device_id varchar(255),
    operation_type varchar(255) not null,
    sync_status varchar(255) not null,
    payload jsonb not null,
    server_result jsonb,
    primary key (id)
);

create table vendor_documents (
    currency varchar(3),
    document_date bigint,
    retention_until bigint,
    created_at bigint not null,
    file_size bigint not null,
    total_amount_cents bigint,
    updated_at bigint not null,
    uploaded_at bigint not null,
    goods_receipt_id uuid,
    id uuid not null,
    purchase_order_id uuid,
    uploaded_by uuid not null,
    vendor_id uuid not null,
    checksum varchar(128) not null,
    document_type varchar(255) not null check ((document_type in ('invoice','delivery_note','quote','warranty','certificate','other'))),
    mime_type varchar(255) not null,
    notes varchar(255),
    object_storage_key varchar(255) not null unique,
    original_filename varchar(255) not null,
    reference_number varchar(255),
    primary key (id)
);

create table vendors (
    active boolean not null,
    preferred_vendor boolean not null,
    created_at bigint not null,
    updated_at bigint not null,
    id uuid not null,
    address varchar(255),
    contact_person varchar(255),
    email varchar(255),
    internal_notes varchar(255),
    name varchar(255) not null unique,
    payment_notes varchar(255),
    phone varchar(255),
    website varchar(255),
    source_host varchar(255) unique,
    primary key (id)
);

create table vendor_item_sources (
    created_at bigint not null,
    updated_at bigint not null,
    id uuid not null,
    item_id uuid not null unique,
    vendor_id uuid not null,
    url varchar(2048) not null,
    primary key (id)
);

create table vendor_source_scans (
    created_vendors integer not null,
    linked_items integer not null,
    skipped_items integer not null,
    created_at bigint not null,
    updated_at bigint not null,
    actor_id uuid not null,
    id uuid not null,
    primary key (id)
);

create table member_requests (
    id uuid primary key,
    created_at bigint not null,
    updated_at bigint not null,
    requester_id uuid not null,
    item_id uuid not null,
    asset_id uuid,
    location_id uuid,
    damage_report_id uuid unique,
    kind varchar(255) not null,
    quantity integer not null check (quantity > 0),
    notes varchar(2000) not null,
    status varchar(255) not null,
    response varchar(2000),
    handled_by_id uuid,
    handled_at bigint,
    command_id uuid not null unique,
    revision bigint not null default 0
);

create table action_reminders (
    id uuid primary key,
    created_at bigint not null,
    updated_at bigint not null,
    user_id uuid not null,
    action_key varchar(255) not null,
    remind_at bigint,
    unique(user_id, action_key)
);

create table category_maintenance_policies (
    id uuid not null primary key,
    category varchar(255) not null unique,
    interval_days integer not null check (interval_days > 0),
    created_at bigint not null,
    updated_at bigint not null
);


create table planning_overrides (
    id uuid primary key,
    created_at bigint not null,
    updated_at bigint not null,
    event_id uuid not null,
    item_id uuid not null,
    actor_id uuid not null,
    quantity integer not null,
    reason varchar(2000) not null
);

create table operational_reports (
    name varchar(255) primary key,
    version bigint not null default 0,
    started_at bigint,
    generated_at bigint,
    source_token varchar(8000),
    report_rows jsonb not null default '[]'
);

create table equipment_commitments (
    id uuid primary key,
    created_at bigint not null,
    updated_at bigint not null,
    item_id uuid not null,
    event_id uuid,
    quantity integer not null check (quantity > 0),
    asset_ids jsonb not null default '[]',
    available_from bigint not null,
    available_until bigint not null,
    pickup_details varchar(255) not null,
    return_due bigint,
    return_details varchar(255),
    notes varchar(255) not null,
    cancelled boolean not null default false,
    cancellation_reason varchar(255),
    recorded_by uuid not null,
    check (available_until >= available_from),
    check (return_due is null or return_due >= available_until)
);

create table loan_arrangements (
    id uuid primary key,
    created_at bigint not null,
    updated_at bigint not null,
    commitment_id uuid not null unique,
    provider_location_id uuid not null,
    kind varchar(255) not null,
    provider varchar(255) not null,
    contact varchar(255) not null,
    terms varchar(2000) not null,
    collected integer not null default 0,
    returned integer not null default 0,
    collected_assets jsonb not null default '[]',
    returned_assets jsonb not null default '[]',
    transfer_ids jsonb not null default '[]',
    history jsonb not null default '[]',
    revision bigint not null default 0,
    check (returned >= 0 and collected >= returned)
);

-- Indexes and relationships are declared after all tables.
create index ix_outbox_delivery on domain_event_outbox (status, available_at, occurred_at);
create index ix_outbox_aggregate on domain_event_outbox (aggregate_type, aggregate_id, occurred_at);
-- Wakes listening dispatchers when a transaction that recorded events commits (NOTIFY is delivered on commit).
create function notify_outbox_committed() returns trigger language plpgsql as $$
begin
    perform pg_notify('inventory_outbox', '');
    return null;
end $$;
create trigger outbox_committed after insert on domain_event_outbox for each statement execute function notify_outbox_committed();
create index ix_reservation_item_status on stock_reservations (item_id, status);
create index ix_reservation_order on stock_reservations (order_id);
create index ix_return_submission_status on return_submissions (status, created_at);
create index ix_return_submission_user on return_submissions (returned_for_user_id, status);

-- Stock snapshots, usage counters, paged history and batched child projections.
create index ix_tx_item_type on stock_transactions (item_id, type);
create index ix_tx_asset_type on stock_transactions (asset_instance_id, type) where asset_instance_id is not null;
create index ix_tx_occurred_page on stock_transactions (occurred_at desc, id desc);
create index ix_tx_occurred_sequence on stock_transactions (occurred_at desc, sequence desc);
create index ix_tx_item_occurred_sequence on stock_transactions (item_id, occurred_at desc, sequence desc);
create index ix_tx_asset_occurred_sequence on stock_transactions (asset_instance_id, occurred_at desc, sequence desc)
    where asset_instance_id is not null;
create index ix_damage_item_status on damage_reports (item_id, status);
create index ix_asset_item_active on asset_instances (item_id, active);
create index ix_schedule_item_active on maintenance_schedules (item_id, active);
create index ix_images_item_order on item_images (item_id, display_order);
create index ix_vendor_item_sources_vendor on vendor_item_sources (vendor_id);
create index ix_vendor_source_scans_created on vendor_source_scans (created_at desc);
create index ix_orders_kind_status on orders (kind, status);
alter table order_lines add constraint fk_order_line_source foreign key (source_location_id) references storage_locations(id);
create index ix_order_lines_item on order_lines (item_id);
create index ix_order_lines_order on order_lines (order_id);
alter table order_item_requests add constraint fk_item_request_order foreign key (order_id) references orders(id);
alter table order_item_requests add constraint fk_item_request_item foreign key (item_id) references items(id);
alter table order_item_requests add constraint fk_item_request_purchase foreign key (purchase_order_id) references purchase_orders(id);
alter table order_item_requests add constraint fk_item_request_resolver foreign key (resolved_by) references app_users(id);
create index ix_item_requests_order on order_item_requests (order_id);
create index ix_item_requests_item on order_item_requests (item_id) where item_id is not null;
-- Order detail, history and reconciliation reads are always scoped to one order.
create index ix_order_history_order on order_history (order_id, occurred_at, id);
create index ix_return_submission_order on return_submissions (order_id) where order_id is not null;
create index ix_custody_handovers_order on custody_handovers (order_id);
create index ix_return_reconciliations_order on return_reconciliations (order_id);
create index ix_damage_order on damage_reports (order_id) where order_id is not null;
-- Inbox list and unread badge, polled by every signed-in client.
create index ix_notifications_recipient on notifications (recipient_id, created_at desc, id desc);
create index ix_notifications_unread on notifications (recipient_id) where read_at is null;
create index ix_purchase_lines_item on purchase_order_lines (item_id, purchase_order_id);
alter table if exists assembly_items add constraint FK4gy48ars675efhc1kyjqkvu7n foreign key (assembly_id) references assemblies;
alter table if exists assembly_items add constraint FKq6cfebw2dybsanpmpubg7yx7l foreign key (item_id) references items;
alter table if exists asset_instances add constraint FKrlema8bn57buxawxdeffoo0hb foreign key (current_custodian_id) references app_users;
alter table if exists asset_instances add constraint FK7ghvlivwcuomiav1i68y0yvna foreign key (current_location_id) references storage_locations;
alter table if exists asset_instances add constraint FK2nah7lrvrpnk0sd94n5f5yhei foreign key (item_id) references items;
alter table if exists custody_handover_lines add constraint FKkd2r5jq8f842lm1wot127krxl foreign key (asset_instance_id) references asset_instances;
alter table if exists custody_handover_lines add constraint FKnscbnc7m7jfn7pmpux47k36ko foreign key (handover_id) references custody_handovers;
alter table if exists custody_handover_lines add constraint FKheq2apa32ewu6vnn2fx0xwsse foreign key (item_id) references items;
alter table if exists custody_handover_lines add constraint FK9g4v2wd24ok7mh46hu7ug223k foreign key (order_line_id) references order_lines;
alter table if exists custody_handovers add constraint FK8km9lc7xjhu8vhpvjokqihnhe foreign key (collector_id) references app_users;
alter table if exists custody_handovers add constraint FKi3ddcy3dux9ufwqxp4o4kw3em foreign key (location_id) references storage_locations;
alter table if exists custody_handovers add constraint FKh3vkeb291dve286tjkwpnp7tu foreign key (marshal_id) references app_users;
alter table if exists custody_handovers add constraint FKpqpgh84ysxt38q2i0gdhghbj foreign key (order_id) references orders;
alter table if exists damage_reports add constraint FKfceag5iuo1m7w2swi9sah11p1 foreign key (asset_instance_id) references asset_instances;
alter table if exists damage_reports add constraint FKn9apqooou5hcrwcjbr5n0i3bw foreign key (order_id) references orders;
alter table if exists damage_reports add constraint FK7kvceevoqpeui1ngkr1gaw8nf foreign key (handler_id) references app_users;
alter table if exists damage_reports add constraint FKmpihxciswrtjdwkpv4agxpvgj foreign key (handover_id) references custody_handovers;
alter table if exists damage_reports add constraint FK1726nlgux21ux0f1tkm8p74j3 foreign key (item_id) references items;
alter table if exists damage_reports add constraint FKhcc49n1385ffjwru87udmpyf6 foreign key (reporter_id) references app_users;
alter table if exists order_history add constraint FK44yhw1vjv9nswmvrakof1vwgx foreign key (actor_id) references app_users;
alter table if exists order_history add constraint FKk3q91utkmicbonyp0shfv8g2x foreign key (order_id) references orders;
alter table if exists order_lines add constraint FK9w60olcs2v274ribt4v109anc foreign key (item_id) references items;
alter table if exists order_lines add constraint FKew2kmchd1efiy3480xdh0w3j6 foreign key (order_id) references orders;
alter table if exists order_lines add constraint FKiuad51ke9gh1ts3fnrogjttx foreign key (source_assembly_id) references assemblies;
alter table if exists orders add constraint FKr24yfrysb677m97gh83rqus58 foreign key (created_by) references app_users;
alter table if exists orders add constraint FK5eymr1fj5mr2ej9t8u0bddf3g foreign key (event_occurrence_id) references event_occurrences;
alter table if exists orders add constraint FKnd0tvadtfm4tkm6rpjpbhaaqi foreign key (faction_id) references factions;
alter table if exists orders add constraint FKs8gvwvfne4njvvwcliegqb0p3 foreign key (picked_up_by) references app_users;
alter table if exists orders add constraint FKn2vr9hmo0tn85quxbefqmx4mn foreign key (pickup_location_id) references storage_locations;
alter table if exists orders add constraint FKeaoh5w8ylgvkmkjy0tkksaipe foreign key (prepared_by) references app_users;
alter table if exists orders add constraint FKhro0l991w7cdulcqb9mf8koaq foreign key (ready_by) references app_users;
alter table if exists orders add constraint FKkbn5273g707e8yf109ojf87s2 foreign key (returned_by) references app_users;
alter table if exists goods_receipt_lines add constraint FK911tv4c70yqo1u58rdfa0pf5w foreign key (goods_receipt_id) references goods_receipts;
alter table if exists goods_receipt_lines add constraint FKkyb5k22b0wc8r6o8uw81nkugt foreign key (item_id) references items;
alter table goods_receipt_lines add constraint fk_goods_receipt_lines_lot_item foreign key (lot_id, item_id) references inventory_lots (id, item_id);
alter table if exists goods_receipt_lines add constraint FK4ugxcd2dc6mmqesx8kf2c3eu4 foreign key (purchase_order_line_id) references purchase_order_lines;
alter table if exists goods_receipts add constraint FK31kyyaqb354qfc4pssihmmry5 foreign key (purchase_order_id) references purchase_orders;
alter table if exists goods_receipts add constraint FK849cwywob3l2tupw9cnu7r8ga foreign key (received_by) references app_users;
alter table if exists goods_receipts add constraint FKre8866brsd8qm5ohoma7jnlvx foreign key (receiving_location_id) references storage_locations;
alter table if exists inventory_count_lines add constraint FKps7uwiauss8l57s3wrue40liy foreign key (asset_instance_id) references asset_instances;
alter table if exists inventory_count_lines add constraint FKq3vr36dh6twtvyifqpm643xhh foreign key (counted_by) references app_users;
alter table if exists inventory_count_lines add constraint FKg0ynx17o9jg1wv4wwh50ka88e foreign key (item_id) references items;
alter table if exists inventory_count_lines add constraint FKhwrk5v2ffem3mfp2g9rk1npjg foreign key (location_id) references storage_locations;
alter table inventory_count_lines add constraint fk_inventory_count_lines_lot_item foreign key (lot_id, item_id) references inventory_lots (id, item_id);
alter table if exists inventory_count_lines add constraint FKep49tbtx3vctk9d95atoj6fvo foreign key (count_session_id) references inventory_count_sessions;
alter table if exists inventory_count_sessions add constraint FKnwlssfgd3c4qy2ts6812115uv foreign key (approved_by) references app_users;
alter table if exists inventory_count_sessions add constraint FKjtgetwus8ico71elk512fjkjq foreign key (created_by) references app_users;
alter table if exists inventory_count_sessions add constraint FKsrmxe4wlb4v7djhkynsgp0hr5 foreign key (item_id) references items;
alter table if exists inventory_count_sessions add constraint FKi4iu22vc1rjsm9im3rmvd0g4n foreign key (location_id) references storage_locations;
alter table if exists inventory_lots add constraint FK4h0x1nou1xh6hmxr3021qlg4h foreign key (item_id) references items;
alter table if exists inventory_positions add constraint FKfyqp6h4cmoxv0g7qgk9v4ljjr foreign key (item_id) references items;
alter table if exists inventory_positions add constraint FKpme5x3av41i391twhp89f1tqe foreign key (location_id) references storage_locations;
alter table inventory_positions add constraint fk_inventory_positions_lot_item foreign key (lot_id, item_id) references inventory_lots (id, item_id);
alter table if exists inventory_transfer_lines add constraint FKxwdnm94flcfw3r7iukw6unie foreign key (asset_instance_id) references asset_instances;
alter table if exists inventory_transfer_lines add constraint FKkx5o8ralvpydn43n06x78y6wh foreign key (item_id) references items;
alter table inventory_transfer_lines add constraint fk_inventory_transfer_lines_lot_item foreign key (lot_id, item_id) references inventory_lots (id, item_id);
alter table if exists inventory_transfer_lines add constraint FK10tml7en4mig2i87hlvapxift foreign key (transfer_id) references inventory_transfers;
alter table if exists inventory_transfers add constraint FKqatdnmn6jcp5lqprn6dagpv5p foreign key (destination_location_id) references storage_locations;
alter table if exists inventory_transfers add constraint FKa27ocp24r656l2oskq3o1rb3j foreign key (received_by) references app_users;
alter table if exists inventory_transfers add constraint FK8inh7jqflxtcmeiqfjfh8vsm7 foreign key (requested_by) references app_users;
alter table if exists inventory_transfers add constraint FK63vf9w6brlkkuqsmqhbftopk2 foreign key (source_location_id) references storage_locations;
alter table if exists item_images add constraint FK31vykiuqi6nfw2rmvw37qlydy foreign key (item_id) references items;
alter table if exists items add constraint FK862l4eg9xtjse2qhfvkvfwmah foreign key (storage_location_id) references storage_locations;
alter table if exists items add constraint fk_items_return_location foreign key (return_location_id) references storage_locations;
alter table if exists maintenance_records add constraint FKe918boimdlhepwro1scll3nmo foreign key (asset_instance_id) references asset_instances;
alter table if exists maintenance_records add constraint FKripmhtkxfmlhnf0ltbw7mt6y7 foreign key (inspector_user_id) references app_users;
alter table if exists maintenance_records add constraint FK85imw9qjkb6j3fsiessub3qd9 foreign key (item_id) references items;
alter table if exists maintenance_records add constraint FKa9b4v1xbl41ojn1nv0alxy230 foreign key (maintenance_schedule_id) references maintenance_schedules;
alter table if exists maintenance_schedules add constraint FKa5k6d8pwvk2owwrywruax68gm foreign key (asset_instance_id) references asset_instances;
alter table if exists maintenance_schedules add constraint FKfowb478r1hybovjlbckinkbq0 foreign key (item_id) references items;
alter table if exists maintenance_schedules add constraint FK4ctnmnplwnq1t6jcx7i8coewt foreign key (responsible_person_id) references app_users;
alter table if exists order_line_asset_assignments add constraint FKlulb9vi531os91f8ii4ekb1mw foreign key (asset_instance_id) references asset_instances;
alter table if exists order_line_asset_assignments add constraint FK3u63m4j57j3r5380usk4mg14f foreign key (order_id) references orders;
alter table if exists order_line_asset_assignments add constraint FKnaixvgl99bm7bfldppc640r82 foreign key (order_line_id) references order_lines;
alter table if exists purchase_order_lines add constraint FK4ujkyf39v3kx3dg83lpp4qnnk foreign key (item_id) references items;
alter table if exists purchase_order_lines add constraint FKlm5ieywqw1p1l4oxnkup8j2m6 foreign key (purchase_order_id) references purchase_orders;
alter table if exists purchase_orders add constraint FK3yq8odwf991ove3xaoefkruyk foreign key (created_by) references app_users;
alter table if exists purchase_orders add constraint FK6qjdk86m9qkylka4mg53roh60 foreign key (event_occurrence_id) references event_occurrences;
alter table if exists purchase_orders add constraint FKn3rssy7613r6x49ax30e2nbay foreign key (vendor_id) references vendors;
alter table if exists repair_cases add constraint FK3plsr1lfnrdylryd25jq75xj2 foreign key (approved_by) references app_users;
alter table if exists repair_cases add constraint FKm82waxgbeeafkh71g0p6y9h07 foreign key (asset_instance_id) references asset_instances;
alter table if exists repair_cases add constraint FKmdapddtsuea22cxu1uoje42s0 foreign key (damage_report_id) references damage_reports;
alter table if exists repair_cases add constraint FKnalcdpfru3tnd9hw4ij3touap foreign key (handover_id) references custody_handovers;
alter table if exists repair_cases add constraint FKc1gc6d7jnlgswrfpvnisx345p foreign key (repair_owner_id) references app_users;
alter table if exists repair_cases add constraint FK3edpw9vidm036u7iwu8val9ls foreign key (repair_vendor_id) references vendors;
alter table if exists return_reconciliations add constraint FKo6jccomogq4j1pggd3xixf8yq foreign key (asset_instance_id) references asset_instances;
alter table if exists return_reconciliations add constraint FKjmnrkcgyugdaibmu92ylkauit foreign key (item_id) references items;
alter table if exists return_reconciliations add constraint FKociomjtc1rwln9agvrhfrwfwx foreign key (order_id) references orders;
alter table if exists return_reconciliations add constraint FKra0obl52m5cs2673m1h3wlifh foreign key (order_line_id) references order_lines;
alter table if exists return_reconciliations add constraint FKpk6x8vay2fprgpam38fd1364e foreign key (recorded_by) references app_users;
alter table if exists return_submissions add constraint fk_return_submissions_acknowledged_by foreign key (acknowledged_by_id) references app_users;
alter table if exists return_submissions add constraint fk_return_submissions_asset foreign key (asset_instance_id) references asset_instances;
alter table if exists return_submissions add constraint fk_return_submissions_expected_location foreign key (expected_return_location_id) references storage_locations;
alter table if exists return_submissions add constraint fk_return_submissions_order foreign key (order_id) references orders;
alter table if exists return_submissions add constraint fk_return_submissions_item foreign key (item_id) references items;
alter table if exists return_submissions add constraint fk_return_submissions_returned_for foreign key (returned_for_user_id) references app_users;
alter table if exists return_submissions add constraint fk_return_submissions_submitted_by foreign key (submitted_by_id) references app_users;
alter table if exists stock_reservations add constraint FKd8xa6txnw5i6tvotpkgktsqq6 foreign key (asset_instance_id) references asset_instances;
alter table if exists stock_reservations add constraint FKp93w882bwlhxrg5xema8qvrpv foreign key (created_by) references app_users;
alter table if exists stock_reservations add constraint FK197w8jtwynn96u4y024k7fpby foreign key (item_id) references items;
alter table if exists stock_reservations add constraint FKadmgnd316fdte197amsw2xx3i foreign key (location_id) references storage_locations;
alter table if exists stock_reservations add constraint FK1a7hux5wufjtwsc14qj5uteuc foreign key (order_id) references orders;
alter table if exists stock_reservations add constraint FKapq17godoxbfyitel0wsbbikk foreign key (order_line_id) references order_lines;
alter table stock_reservations add constraint fk_reservation_position_item foreign key (position_id, item_id) references inventory_positions(id, item_id);
alter table if exists stock_transactions add constraint FKg4i4s6t7270puviqpdi3uqa2h foreign key (asset_instance_id) references asset_instances;
alter table if exists stock_transactions add constraint FKhb608yt9ysaw9s0b2fcedis1c foreign key (damage_report_id) references damage_reports;
alter table if exists stock_transactions add constraint FK8onwouvrscju1hqxh73p0caxt foreign key (destination_location_id) references storage_locations;
alter table if exists stock_transactions add constraint FKsdp6k6b14fehh151m2s8fi4pi foreign key (order_id) references orders;
alter table if exists stock_transactions add constraint FK7fugsbc704m7063vy0q3851ma foreign key (item_id) references items;
alter table if exists stock_transactions add constraint FKlcvjkirperrl89dw99j5twham foreign key (source_location_id) references storage_locations;
alter table if exists stock_transactions add constraint FKajynergjacpmi9gft58h26uk foreign key (user_id) references app_users;
alter table if exists sync_command_audit add constraint FK204w71qvomhrci4bv3p212gbx foreign key (user_id) references app_users;
alter table if exists vendor_documents add constraint FKeuhya1ea21gyq5odbrci7n1bi foreign key (goods_receipt_id) references goods_receipts;
alter table if exists vendor_documents add constraint FKsyyhv6b9ypn90u5s3sm6iyomf foreign key (purchase_order_id) references purchase_orders;
alter table if exists vendor_documents add constraint FK9j7d2x57qgg7s6saes8n93fps foreign key (uploaded_by) references app_users;
alter table if exists vendor_documents add constraint FKhjvyn99g3h3tuvfyh96d3erxx foreign key (vendor_id) references vendors;
alter table if exists vendor_item_sources add constraint fk_vendor_item_sources_item foreign key (item_id) references items on delete cascade;
alter table if exists vendor_item_sources add constraint fk_vendor_item_sources_vendor foreign key (vendor_id) references vendors on delete cascade;
alter table if exists vendor_source_scans add constraint fk_vendor_source_scans_actor foreign key (actor_id) references app_users;
alter table if exists event_attendee_roles add constraint fk_event_attendee_roles_faction foreign key (faction_id) references factions;
create index member_requests_item_state on member_requests(item_id, kind, status);
alter table damage_reports add constraint fk_damage_reports_assembly foreign key (assembly_id) references assemblies;
create index ix_transaction_event_occurrence on stock_transactions(event_occurrence_id);
create index idx_location_parent on storage_locations(parent_location_id);
create index idx_location_full_code on storage_locations(lower(full_code));
create index ix_runtime_asset on runtime_entries(asset_instance_id, recorded_at);
create index ix_runtime_item on runtime_entries(item_id, recorded_at);
create index ix_runtime_event on runtime_entries(event_occurrence_id);
create index idx_sync_resolution_root on sync_command_audit(resolution_root);
create index equipment_commitments_item_dates on equipment_commitments(item_id, available_from, available_until);
create index ix_overrides_latest on planning_overrides (event_id, item_id, created_at desc, id desc);
-- Foreign keys used by location/stock reads (PostgreSQL does not index referencing columns itself).
create index ix_positions_location on inventory_positions (location_id);
create index ix_tx_source_location on stock_transactions (source_location_id) where source_location_id is not null;
create index ix_tx_destination_location on stock_transactions (destination_location_id) where destination_location_id is not null;
create index ix_asset_current_location on asset_instances (current_location_id) where current_location_id is not null;
create index ix_reservation_location on stock_reservations (location_id) where location_id is not null;
-- Reference lookups for the member privacy filter (InventoryAccessOrm.scope with an actor) and order lists.
create index ix_order_lines_source_location on order_lines (source_location_id) where source_location_id is not null;
create index ix_order_lines_source_assembly on order_lines (source_assembly_id) where source_assembly_id is not null;
create index ix_assembly_items_item on assembly_items (item_id);
create index ix_damage_assembly on damage_reports (assembly_id) where assembly_id is not null;
create index ix_tx_order on stock_transactions (order_id) where order_id is not null;
create index ix_tx_damage_report on stock_transactions (damage_report_id) where damage_report_id is not null;
create index ix_reservation_position on stock_reservations (position_id) where position_id is not null;
create index ix_orders_pickup_location on orders (pickup_location_id) where pickup_location_id is not null;
create index ix_orders_event_occurrence on orders (event_occurrence_id);
create index ix_orders_kind_created on orders (kind, created_at desc, id);
create index ix_handover_lines_item on custody_handover_lines (item_id);
-- Case-insensitive exact code lookups (non-unique: uniqueness stays on the stored values).
create index ix_asset_code_lower on asset_instances (lower(asset_code));
alter table items add constraint ck_items_serialized_returnable check (tracking_mode <> 'serialized' or inventory_role = 'returnable');
create index ix_items_catalog_page on items (lower(name), id) where active;
create index ix_items_name_trgm on items using gin (lower(name) public.gin_trgm_ops);
create index ix_items_sku_trgm on items using gin (lower(sku) public.gin_trgm_ops);
create index ix_items_category_trgm on items using gin (lower(category) public.gin_trgm_ops);
alter table return_submissions add constraint return_submissions_event_occurrence_id_fkey foreign key (event_occurrence_id) references event_occurrences(id);
alter table stock_transactions add constraint fk_stock_transactions_lot_item foreign key (lot_id, item_id) references inventory_lots (id, item_id);
alter table stock_transactions add constraint stock_transactions_event_occurrence_id_fkey foreign key (event_occurrence_id) references event_occurrences(id);
alter table storage_locations add constraint storage_locations_parent_location_id_fkey foreign key (parent_location_id) references storage_locations(id);
alter table storage_locations add constraint storage_locations_keeper_user_id_fkey foreign key (keeper_user_id) references app_users(id);
alter table sync_command_audit add constraint sync_command_audit_resolution_root_fkey foreign key (resolution_root) references sync_command_audit(command_id);
alter table sync_command_audit add constraint sync_command_audit_supersedes_fkey foreign key (supersedes) references sync_command_audit(command_id);
alter table member_requests add constraint member_requests_requester_id_fkey foreign key (requester_id) references app_users(id);
alter table member_requests add constraint member_requests_item_id_fkey foreign key (item_id) references items(id);
alter table member_requests add constraint member_requests_asset_id_fkey foreign key (asset_id) references asset_instances(id);
alter table member_requests add constraint member_requests_location_id_fkey foreign key (location_id) references storage_locations(id);
alter table member_requests add constraint member_requests_damage_report_id_fkey foreign key (damage_report_id) references damage_reports(id);
alter table member_requests add constraint member_requests_handled_by_id_fkey foreign key (handled_by_id) references app_users(id);
alter table action_reminders add constraint action_reminders_user_id_fkey foreign key (user_id) references app_users(id);
alter table planning_overrides add constraint planning_overrides_event_id_fkey foreign key (event_id) references event_occurrences(id);
alter table planning_overrides add constraint planning_overrides_item_id_fkey foreign key (item_id) references items(id);
alter table planning_overrides add constraint planning_overrides_actor_id_fkey foreign key (actor_id) references app_users(id);
alter table equipment_commitments add constraint equipment_commitments_item_id_fkey foreign key (item_id) references items(id);
alter table equipment_commitments add constraint equipment_commitments_event_id_fkey foreign key (event_id) references event_occurrences(id);
alter table equipment_commitments add constraint equipment_commitments_recorded_by_fkey foreign key (recorded_by) references app_users(id);
alter table loan_arrangements add constraint loan_arrangements_commitment_id_fkey foreign key (commitment_id) references equipment_commitments(id);
alter table loan_arrangements add constraint loan_arrangements_provider_location_id_fkey foreign key (provider_location_id) references storage_locations(id);

-- Private resource policies and user-owned or administrator-managed sharing groups.
create table inventory_access_policies (
    id uuid primary key, created_at bigint not null, updated_at bigint not null,
    owner_user_id uuid not null references app_users(id), revision bigint not null,
    public_use boolean not null default false
);
create table inventory_access_groups (
    id uuid primary key, created_at bigint not null, updated_at bigint not null,
    name varchar(255) not null, revision bigint not null,
    owner_user_id uuid references app_users(id)
);
create unique index inventory_access_group_owner_name on inventory_access_groups
    (coalesce(owner_user_id, '00000000-0000-0000-0000-000000000000'::uuid), lower(name));
create index inventory_access_groups_owner on inventory_access_groups(owner_user_id);
create table inventory_access_links (
    id uuid primary key, created_at bigint not null, updated_at bigint not null,
    policy_id uuid not null references inventory_access_policies(id) on delete cascade,
    ancestor_policy_id uuid not null references inventory_access_policies(id) on delete cascade,
    unique (policy_id, ancestor_policy_id), check (policy_id <> ancestor_policy_id)
);
create index inventory_access_links_ancestor on inventory_access_links(ancestor_policy_id, policy_id);
create table inventory_access_group_members (
    group_id uuid not null references inventory_access_groups(id), user_id uuid not null references app_users(id),
    primary key (group_id, user_id)
);
create index inventory_access_members_user on inventory_access_group_members(user_id, group_id);
create table inventory_access_grants (
    id uuid primary key, created_at bigint not null, updated_at bigint not null,
    policy_id uuid not null references inventory_access_policies(id), user_id uuid references app_users(id),
    group_id uuid references inventory_access_groups(id), can_edit boolean not null,
    check ((user_id is null) <> (group_id is null)), unique (policy_id, user_id), unique (policy_id, group_id)
);
create index inventory_access_grants_user on inventory_access_grants(user_id, policy_id);
create index inventory_access_grants_group on inventory_access_grants(group_id, policy_id);
alter table items add column access_policy_id uuid unique references inventory_access_policies(id);
alter table storage_locations add column access_policy_id uuid unique references inventory_access_policies(id);
alter table assemblies add column access_policy_id uuid unique references inventory_access_policies(id);
alter table items add column responsible_person_id uuid references app_users(id);
alter table items add column responsible_person_name varchar(255);
create index ix_items_responsible_person on items (responsible_person_id);
alter table orders add column pickup_assignments jsonb not null default '{}';
create table inventory_media_objects (
    purge_lease_until bigint,
    purge_lease uuid,
    id uuid primary key, created_at bigint not null, updated_at bigint not null,
    object_key varchar(1024) not null unique, uploader_id uuid not null references app_users(id),
    resource_type varchar(255), resource_id uuid,
    check ((resource_type is null) = (resource_id is null))
);
-- Upload quota and abandoned-upload purge read only staged (unattached) objects.
create index ix_media_staged on inventory_media_objects (uploader_id, created_at) where resource_type is null;
create index ix_media_staged_age on inventory_media_objects (created_at) where resource_type is null;

-- Commit-ordered revisions: counter updates commit or roll back with the source writes.
-- Each table has 16 counter shards; a writer increments the shard of its backend connection,
-- so concurrent writers to one table do not serialize on a single hot row. Readers sum the shards.
CREATE TABLE source_revisions (
    name varchar(100) NOT NULL,
    shard smallint NOT NULL,
    revision bigint NOT NULL DEFAULT 0,
    epoch uuid NOT NULL DEFAULT gen_random_uuid(),
    PRIMARY KEY (name, shard)
);
CREATE OR REPLACE FUNCTION advance_source_revision() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE touched bigint;
BEGIN
    EXECUTE format('UPDATE %I.source_revisions SET revision = revision + 1 WHERE name = $1 AND shard = pg_backend_pid() %% 16', TG_TABLE_SCHEMA) USING TG_TABLE_NAME;
    GET DIAGNOSTICS touched = ROW_COUNT;
    IF touched = 0 THEN RAISE EXCEPTION 'Missing source revision for %', TG_TABLE_NAME; END IF;
    RETURN NULL;
END;
$$;
INSERT INTO source_revisions (name, shard) SELECT 'items', shard FROM generate_series(0, 15) AS shard;
CREATE TRIGGER source_revision AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON items FOR EACH STATEMENT EXECUTE FUNCTION advance_source_revision();
INSERT INTO source_revisions (name, shard) SELECT 'storage_locations', shard FROM generate_series(0, 15) AS shard;
CREATE TRIGGER source_revision AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON storage_locations FOR EACH STATEMENT EXECUTE FUNCTION advance_source_revision();
INSERT INTO source_revisions (name, shard) SELECT 'event_occurrences', shard FROM generate_series(0, 15) AS shard;
CREATE TRIGGER source_revision AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON event_occurrences FOR EACH STATEMENT EXECUTE FUNCTION advance_source_revision();
INSERT INTO source_revisions (name, shard) SELECT 'orders', shard FROM generate_series(0, 15) AS shard;
CREATE TRIGGER source_revision AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON orders FOR EACH STATEMENT EXECUTE FUNCTION advance_source_revision();
INSERT INTO source_revisions (name, shard) SELECT 'order_lines', shard FROM generate_series(0, 15) AS shard;
CREATE TRIGGER source_revision AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON order_lines FOR EACH STATEMENT EXECUTE FUNCTION advance_source_revision();
INSERT INTO source_revisions (name, shard) SELECT 'app_users', shard FROM generate_series(0, 15) AS shard;
CREATE TRIGGER source_revision AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON app_users FOR EACH STATEMENT EXECUTE FUNCTION advance_source_revision();
INSERT INTO source_revisions (name, shard) SELECT 'vendors', shard FROM generate_series(0, 15) AS shard;
CREATE TRIGGER source_revision AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON vendors FOR EACH STATEMENT EXECUTE FUNCTION advance_source_revision();
INSERT INTO source_revisions (name, shard) SELECT 'stock_reservations', shard FROM generate_series(0, 15) AS shard;
CREATE TRIGGER source_revision AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON stock_reservations FOR EACH STATEMENT EXECUTE FUNCTION advance_source_revision();
INSERT INTO source_revisions (name, shard) SELECT 'inventory_positions', shard FROM generate_series(0, 15) AS shard;
CREATE TRIGGER source_revision AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON inventory_positions FOR EACH STATEMENT EXECUTE FUNCTION advance_source_revision();
INSERT INTO source_revisions (name, shard) SELECT 'inventory_lots', shard FROM generate_series(0, 15) AS shard;
CREATE TRIGGER source_revision AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON inventory_lots FOR EACH STATEMENT EXECUTE FUNCTION advance_source_revision();
INSERT INTO source_revisions (name, shard) SELECT 'asset_instances', shard FROM generate_series(0, 15) AS shard;
CREATE TRIGGER source_revision AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON asset_instances FOR EACH STATEMENT EXECUTE FUNCTION advance_source_revision();
INSERT INTO source_revisions (name, shard) SELECT 'return_submissions', shard FROM generate_series(0, 15) AS shard;
CREATE TRIGGER source_revision AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON return_submissions FOR EACH STATEMENT EXECUTE FUNCTION advance_source_revision();
INSERT INTO source_revisions (name, shard) SELECT 'damage_reports', shard FROM generate_series(0, 15) AS shard;
CREATE TRIGGER source_revision AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON damage_reports FOR EACH STATEMENT EXECUTE FUNCTION advance_source_revision();
INSERT INTO source_revisions (name, shard) SELECT 'repair_cases', shard FROM generate_series(0, 15) AS shard;
CREATE TRIGGER source_revision AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON repair_cases FOR EACH STATEMENT EXECUTE FUNCTION advance_source_revision();
INSERT INTO source_revisions (name, shard) SELECT 'maintenance_schedules', shard FROM generate_series(0, 15) AS shard;
CREATE TRIGGER source_revision AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON maintenance_schedules FOR EACH STATEMENT EXECUTE FUNCTION advance_source_revision();
INSERT INTO source_revisions (name, shard) SELECT 'maintenance_records', shard FROM generate_series(0, 15) AS shard;
CREATE TRIGGER source_revision AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON maintenance_records FOR EACH STATEMENT EXECUTE FUNCTION advance_source_revision();
INSERT INTO source_revisions (name, shard) SELECT 'purchase_orders', shard FROM generate_series(0, 15) AS shard;
CREATE TRIGGER source_revision AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON purchase_orders FOR EACH STATEMENT EXECUTE FUNCTION advance_source_revision();
INSERT INTO source_revisions (name, shard) SELECT 'purchase_order_lines', shard FROM generate_series(0, 15) AS shard;
CREATE TRIGGER source_revision AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON purchase_order_lines FOR EACH STATEMENT EXECUTE FUNCTION advance_source_revision();
INSERT INTO source_revisions (name, shard) SELECT 'inventory_count_sessions', shard FROM generate_series(0, 15) AS shard;
CREATE TRIGGER source_revision AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON inventory_count_sessions FOR EACH STATEMENT EXECUTE FUNCTION advance_source_revision();
INSERT INTO source_revisions (name, shard) SELECT 'inventory_count_lines', shard FROM generate_series(0, 15) AS shard;
CREATE TRIGGER source_revision AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON inventory_count_lines FOR EACH STATEMENT EXECUTE FUNCTION advance_source_revision();
INSERT INTO source_revisions (name, shard) SELECT 'stock_transactions', shard FROM generate_series(0, 15) AS shard;
CREATE TRIGGER source_revision AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON stock_transactions FOR EACH STATEMENT EXECUTE FUNCTION advance_source_revision();
INSERT INTO source_revisions (name, shard) SELECT 'equipment_commitments', shard FROM generate_series(0, 15) AS shard;
CREATE TRIGGER source_revision AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON equipment_commitments FOR EACH STATEMENT EXECUTE FUNCTION advance_source_revision();
INSERT INTO source_revisions (name, shard) SELECT 'loan_arrangements', shard FROM generate_series(0, 15) AS shard;
CREATE TRIGGER source_revision AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON loan_arrangements FOR EACH STATEMENT EXECUTE FUNCTION advance_source_revision();
INSERT INTO source_revisions (name, shard) SELECT 'member_requests', shard FROM generate_series(0, 15) AS shard;
CREATE TRIGGER source_revision AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON member_requests FOR EACH STATEMENT EXECUTE FUNCTION advance_source_revision();
INSERT INTO source_revisions (name, shard) SELECT 'factions', shard FROM generate_series(0, 15) AS shard;
CREATE TRIGGER source_revision AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON factions FOR EACH STATEMENT EXECUTE FUNCTION advance_source_revision();

-- Availability history records observed totals, including policy changes without ledger movements.
create table item_stock_history (
    id uuid primary key,
    created_at bigint not null,
    updated_at bigint not null,
    sequence bigint generated always as identity unique,
    item_id uuid not null references items(id) on delete cascade,
    total_stock integer not null check (total_stock >= 0),
    available_stock integer not null check (available_stock >= 0 and available_stock <= total_stock)
);
create index ix_item_stock_history on item_stock_history(item_id, sequence);

-- Collect affected items in the command transaction; snapshot after its final flush.
-- Transaction-scoped keys avoid contention between unrelated commands and disappear on rollback.
create table stock_history_pending (
    item_id uuid not null references items(id) on delete cascade,
    transaction_id bigint not null,
    primary key (transaction_id, item_id)
);
create index ix_stock_history_pending_item on stock_history_pending(item_id);

create function queue_stock_history() returns trigger language plpgsql as $$
declare
    row_data jsonb;
    affected uuid;
begin
    for row_data in select unnest(array[
        case when TG_OP <> 'INSERT' then to_jsonb(OLD) end,
        case when TG_OP <> 'DELETE' then to_jsonb(NEW) end
    ]) loop
        if row_data is null then continue; end if;
        if TG_TABLE_NAME = 'loan_arrangements' then
            execute format('select item_id from %I.equipment_commitments where id = $1', TG_TABLE_SCHEMA)
                into affected using (row_data->>'commitment_id')::uuid;
        else
            affected := (row_data->>TG_ARGV[0])::uuid;
        end if;
        if affected is not null then
            execute format('insert into %I.stock_history_pending(item_id, transaction_id) select id, txid_current() from %I.items where id = $1 on conflict do nothing', TG_TABLE_SCHEMA, TG_TABLE_SCHEMA)
                using affected;
        end if;
    end loop;
    return null;
end $$;

create trigger stock_history_changed after insert or update on items for each row execute function queue_stock_history('id');
create trigger stock_history_changed after insert or update or delete on stock_transactions for each row execute function queue_stock_history('item_id');
create trigger stock_history_changed after insert or update or delete on asset_instances for each row execute function queue_stock_history('item_id');
create trigger stock_history_changed after insert or update or delete on inventory_positions for each row execute function queue_stock_history('item_id');
create trigger stock_history_changed after insert or update or delete on inventory_lots for each row execute function queue_stock_history('item_id');
create trigger stock_history_changed after insert or update or delete on stock_reservations for each row execute function queue_stock_history('item_id');
create trigger stock_history_changed after insert or update or delete on maintenance_schedules for each row execute function queue_stock_history('item_id');
create trigger stock_history_changed after insert or update or delete on damage_reports for each row execute function queue_stock_history('item_id');
create trigger stock_history_changed after insert or update or delete on member_requests for each row execute function queue_stock_history('item_id');
create trigger stock_history_changed after insert or update or delete on equipment_commitments for each row execute function queue_stock_history('item_id');
create trigger stock_history_changed after insert or update or delete on loan_arrangements for each row execute function queue_stock_history('commitment_id');

-- Reference data: event types and their factions. Planners add more through /api/factions.
INSERT INTO factions (id, created_at, updated_at, is_active, event_type, name, slug)
SELECT gen_random_uuid(), (extract(epoch from now()) * 1000)::bigint, (extract(epoch from now()) * 1000)::bigint, true, event_type, name, slug FROM (VALUES
    ('DE', 'KGG', 'kgg'),
    ('DE', 'GOF', 'gof'),
    ('DE', 'Enklave', 'enklave'),
    ('DE', 'Miliz', 'miliz'),
    ('LS', 'UCRF', 'ucrf'),
    ('LS', 'TERA', 'tera'),
    ('TNO', 'Militär', 'militar'),
    ('TNO', 'Freiheit', 'freiheit'),
    ('TNO', 'Stalker', 'stalker'),
    ('TNO', 'Banditen', 'banditen'),
    ('TNO', 'Wissenschaftler', 'wissenschaftler'),
    ('ASD', 'Delta', 'delta'),
    ('ASD', 'Ghost', 'ghost'),
    ('M24', 'Hondra', 'hondra'),
    ('M24', 'Militär', 'militar'),
    ('M24', 'Kartell', 'kartell')
) AS seed(event_type, name, slug);

-- One policy predicate shared by bounded SQL/ORM queries and report projections.
create function inventory_policy_visible(policy_id uuid, actor_id uuid, is_admin boolean, sees_public boolean, needs_edit boolean)
returns boolean language sql stable as $policy$
select case when policy_id is null then sees_public when is_admin then true else exists (
 select 1 from inventory_access_policies p where p.id = policy_id and (
  p.owner_user_id = actor_id or (not needs_edit and p.public_use and sees_public)
  or exists (select 1 from inventory_access_grants g where
   (g.policy_id = p.id or exists (select 1 from inventory_access_links k where k.policy_id = p.id and k.ancestor_policy_id = g.policy_id))
   and (not needs_edit or g.can_edit)
   and (g.user_id = actor_id or exists (select 1 from inventory_access_group_members m where m.group_id = g.group_id and m.user_id = actor_id)))
  or exists (select 1 from inventory_access_links k join inventory_access_policies ancestor on ancestor.id = k.ancestor_policy_id
   where k.policy_id = p.id and ancestor.owner_user_id = actor_id)
 )) end;
$policy$;

-- Scope each aggregate before pagination; no organization-wide denied-reference enumeration.
-- Declared expensive (it walks orders, lines and assemblies) so the planner applies cheap filters first.
create function inventory_resource_visible(kind text, resource_id uuid, actor_id uuid, is_admin boolean, sees_public boolean)
returns boolean language plpgsql stable cost 10000 as $resource$
begin
 if resource_id is null or is_admin then return true; end if;
 case kind
 when 'item' then return coalesce((select inventory_policy_visible(i.access_policy_id,actor_id,is_admin,sees_public,false) from items i where i.id=resource_id),false);
 when 'location' then return coalesce((select inventory_policy_visible(l.access_policy_id,actor_id,is_admin,sees_public,false) from storage_locations l where l.id=resource_id),false);
 when 'assembly' then return exists(select 1 from assemblies a where a.id=resource_id and inventory_policy_visible(a.access_policy_id,actor_id,is_admin,sees_public,false)
  and not exists(select 1 from assembly_items c where c.assembly_id=a.id and not inventory_resource_visible('item',c.item_id,actor_id,is_admin,sees_public)));
 when 'order' then return exists(select 1 from orders o where o.id=resource_id and sees_public
  and inventory_resource_visible('location',o.pickup_location_id,actor_id,is_admin,sees_public)
  and not exists(select 1 from stock_reservations r join inventory_positions p on p.id=r.position_id
   where r.order_id=o.id and not inventory_resource_visible('location',p.location_id,actor_id,is_admin,sees_public))
  and not exists(select 1 from order_lines l where l.order_id=o.id and
   (not inventory_resource_visible('item',l.item_id,actor_id,is_admin,sees_public)
    or not inventory_resource_visible('location',l.source_location_id,actor_id,is_admin,sees_public)
    or not inventory_resource_visible('assembly',l.source_assembly_id,actor_id,is_admin,sees_public))));
 when 'count' then return exists(select 1 from inventory_count_sessions c where c.id=resource_id
  and inventory_resource_visible('item',c.item_id,actor_id,is_admin,sees_public)
  and inventory_resource_visible('location',c.location_id,actor_id,is_admin,sees_public)
  and not exists(select 1 from inventory_count_lines l where l.count_session_id=c.id and
   (not inventory_resource_visible('item',l.item_id,actor_id,is_admin,sees_public) or not inventory_resource_visible('location',l.location_id,actor_id,is_admin,sees_public))));
 when 'purchase' then return exists(select 1 from purchase_orders p where p.id=resource_id and sees_public
  and not exists(select 1 from purchase_order_lines l where l.purchase_order_id=p.id and not inventory_resource_visible('item',l.item_id,actor_id,is_admin,sees_public)));
 when 'receipt' then return exists(select 1 from goods_receipts r where r.id=resource_id and sees_public
  and inventory_resource_visible('purchase',r.purchase_order_id,actor_id,is_admin,sees_public)
  and inventory_resource_visible('location',r.receiving_location_id,actor_id,is_admin,sees_public)
  and not exists(select 1 from goods_receipt_lines l where l.goods_receipt_id=r.id and not inventory_resource_visible('item',l.item_id,actor_id,is_admin,sees_public)));
 when 'transfer' then return exists(select 1 from inventory_transfers t where t.id=resource_id
  and inventory_resource_visible('location',t.source_location_id,actor_id,is_admin,sees_public)
  and inventory_resource_visible('location',t.destination_location_id,actor_id,is_admin,sees_public)
  and not exists(select 1 from inventory_transfer_lines l where l.transfer_id=t.id and not inventory_resource_visible('item',l.item_id,actor_id,is_admin,sees_public)));
 when 'loan' then return exists(select 1 from loan_arrangements l join equipment_commitments c on c.id=l.commitment_id where l.id=resource_id and sees_public
  and inventory_resource_visible('item',c.item_id,actor_id,is_admin,sees_public) and inventory_resource_visible('location',l.provider_location_id,actor_id,is_admin,sees_public));
 when 'request' then return exists(select 1 from member_requests r where r.id=resource_id and sees_public
  and inventory_resource_visible('item',r.item_id,actor_id,is_admin,sees_public) and inventory_resource_visible('location',r.location_id,actor_id,is_admin,sees_public));
 when 'damage' then return exists(select 1 from damage_reports d where d.id=resource_id
  and inventory_resource_visible('item',d.item_id,actor_id,is_admin,sees_public) and inventory_resource_visible('assembly',d.assembly_id,actor_id,is_admin,sees_public));
 when 'transaction' then return exists(select 1 from stock_transactions t where t.id=resource_id
  and inventory_resource_visible('item',t.item_id,actor_id,is_admin,sees_public)
  and inventory_resource_visible('location',t.source_location_id,actor_id,is_admin,sees_public)
  and inventory_resource_visible('location',t.destination_location_id,actor_id,is_admin,sees_public)
  and inventory_resource_visible('order',t.order_id,actor_id,is_admin,sees_public)
  and inventory_resource_visible('damage',t.damage_report_id,actor_id,is_admin,sees_public));
 else return false;
 end case;
end;
$resource$;

alter table app_users add column active boolean not null default true;
alter table app_users add column deactivated_at bigint;
alter table app_users add column offboarding_reason varchar(1000);
create table revoked_sessions (
 token_hash varchar(64) primary key, user_id uuid not null references app_users(id), expires_at bigint not null
);
create index ix_revoked_sessions_expiry on revoked_sessions(expires_at);

create table rust_dataset (
    singleton boolean primary key default true check (singleton),
    id uuid not null default gen_random_uuid()
);
insert into rust_dataset default values;

-- Rust command ledger: the result of every idempotent command; sync_command_audit holds only offline-sync commands.
create table rust_command_results (
    command_id uuid primary key,
    user_id uuid not null references app_users(id),
    operation_type varchar(255) not null,
    payload jsonb not null,
    result jsonb,
    created_at bigint not null
);

-- The role the Rust API authorizes `account` with. A development role preview runs on connections whose
-- `inventory.preview` setting is `<account>|<role>`; every other connection uses the stored role.
create function rust_role(account uuid, stored varchar)
returns varchar language sql stable as $$
select case when split_part(coalesce(current_setting('inventory.preview', true), ''), '|', 1) = account::text
  then split_part(current_setting('inventory.preview', true), '|', 2) else stored end;
$$;

-- Rust catalog queries bind the account ID and evaluate policy before paging.
create function rust_policy_visible(policy uuid, account uuid, needs_edit boolean)
returns boolean language sql stable as $$
select coalesce((select inventory_policy_visible(policy, u.id, r.role = 'admin',
    case when needs_edit then r.role in ('warehouse_crew', 'admin') else r.role <> 'tenant' end,
    needs_edit) from app_users u cross join lateral (select rust_role(u.id, u.role) as role) r
    where u.id = account and u.active), false);
$$;

-- Inlinable variant for row filters: the caller reads the actor's flags once per statement (see `rust_actor`).
create function rust_actor_visible(policy uuid, account uuid, is_admin boolean, sees_public boolean, needs_edit boolean)
returns boolean language sql stable as $$
select case when is_admin then true when policy is null then sees_public
  else inventory_policy_visible(policy, account, is_admin, sees_public, needs_edit) end;
$$;

-- The active actor's visibility flags for `rust_actor_visible`; no row for an unknown or inactive account.
create function rust_actor(account uuid)
returns table(id uuid, is_admin boolean, sees_public boolean, edits_public boolean)
language sql stable as $$
select u.id, r.role = 'admin', r.role <> 'tenant', r.role in ('warehouse_crew', 'admin')
from app_users u cross join lateral (select rust_role(u.id, u.role) as role) r where u.id = account and u.active;
$$;

create function rust_location_path_visible(parent uuid, account uuid)
returns boolean language sql stable as $$
with recursive path(id,parent_location_id,access_policy_id) as (
    select l.id,l.parent_location_id,l.access_policy_id from storage_locations l where l.id=parent
    union
    select l.id,l.parent_location_id,l.access_policy_id from storage_locations l
    join path p on p.parent_location_id=l.id
)
select not exists(select 1 from path where not rust_policy_visible(access_policy_id,account,false));
$$;

-- Project policy details under the same predicate used to select visible resources.
create function rust_inventory_access_policy(policy uuid, account uuid)
returns jsonb language sql stable as $$
with selected as (
    select p.*, u.name as owner_name,
           p.owner_user_id=account or rust_role(a.id,a.role)='admin' as manages, rust_role(a.id,a.role)='admin' as is_admin
    from inventory_access_policies p join app_users u on u.id=p.owner_user_id
    join app_users a on a.id=account and a.active
    where p.id=policy
), location_policies as (
    select p.id, l.id as location_id, l.name as location_name, p.owner_user_id
    from inventory_access_links k join inventory_access_policies p on p.id=k.ancestor_policy_id
    join storage_locations l on l.access_policy_id=p.id where k.policy_id=policy
), grants as (
    select g.policy_id, g.user_id, g.group_id, coalesce(g.user_id,g.group_id) as principal,
           coalesce(u.name,s.name) as name, g.can_edit,
           g.user_id=account or exists(select 1 from inventory_access_group_members m
             where m.group_id=g.group_id and m.user_id=account) as mine
    from inventory_access_grants g
    left join app_users u on u.id=g.user_id left join inventory_access_groups s on s.id=g.group_id
    where g.policy_id=policy or g.policy_id in (select id from location_policies)
), inherited as (
    select l.location_id,l.location_name,'owner' as kind,u.id as principal,u.name,true as can_edit,u.id=account as mine
    from location_policies l join app_users u on u.id=l.owner_user_id
    union all
    select l.location_id,l.location_name,case when g.group_id is null then 'person' else 'group' end,
           g.principal,g.name,g.can_edit,g.mine
    from grants g join location_policies l on l.id=g.policy_id
), granted as (
    select 1 as ord,'owner' as kind,owner_user_id as principal,owner_name as name,true as can_edit from selected where owner_user_id=account
    union all select 2,'admin',u.id,u.name,true from app_users u,selected p where u.id=account and p.is_admin
    union all select 3,case when group_id is null then 'person' else 'group' end,principal,name,can_edit
      from grants where policy_id=policy and mine
    union all select 4,'location',i.location_id,i.location_name,bool_or(i.can_edit) from inherited i
      where i.mine and i.kind<>'owner' group by i.location_id,i.location_name
    union all select 5,'location',i.location_id,i.location_name,true from inherited i
      where i.mine and i.kind='owner'
), source_rows as (
    select * from granted
    -- Public use is a source only when nothing else already grants access.
    union all select 6,'public_use',owner_user_id,owner_name,false from selected p where p.public_use
      and not p.manages and not exists(select 1 from granted)
      and exists(select 1 from app_users u where u.id=account and rust_role(u.id,u.role)<>'tenant')
)
select coalesce((select jsonb_build_object(
    'privateResource',true,'ownerId',p.owner_user_id,'ownerName',p.owner_name,'revision',p.revision,
    'canEdit',rust_policy_visible(policy,account,true),'canManage',p.manages,'publicUse',p.public_use,
    'grants',case when p.manages then coalesce((select jsonb_agg(jsonb_build_object(
        'userId',g.user_id,'groupId',g.group_id,'name',g.name,'canEdit',g.can_edit)
        order by lower(g.name),g.principal) from grants g where g.policy_id=policy),'[]') else '[]' end,
    'inherited',case when p.manages then coalesce((select jsonb_agg(jsonb_build_object(
        'locationId',i.location_id,'locationName',i.location_name,'kind',i.kind,
        'principalId',i.principal,'name',i.name,'canEdit',i.can_edit)
        order by lower(i.location_name),lower(i.name),i.principal) from inherited i),'[]') else '[]' end,
    'sources',coalesce((select jsonb_agg(jsonb_build_object('kind',s.kind,'principalId',s.principal,
        'name',s.name,'canEdit',s.can_edit) order by s.ord,lower(s.name),s.principal) from source_rows s),'[]'),
    -- Owner, then direct grants, then inherited location access (each in its list order).
    'audience',coalesce((select jsonb_agg(jsonb_build_object('kind',a.kind,'principalId',a.principal,
        'name',a.name,'canEdit',a.can_edit) order by a.ord,a.first,a.second,a.principal)
        from (select 0 as ord,'' as first,'' as second,'owner' as kind,p.owner_user_id as principal,p.owner_name as name,true as can_edit
              union all select 1,lower(g.name),'',case when g.group_id is null then 'person' else 'group' end,g.principal,g.name,g.can_edit
                from grants g where g.policy_id=policy
              union all select 2,lower(i.location_name),lower(i.name),case when i.kind='group' then 'group' else 'person' end,
                i.principal,i.name,i.can_edit from inherited i) a),'[]')
    ) from selected p), jsonb_build_object('privateResource',false,'ownerId',null,'ownerName',null,'revision',0,
        'canEdit',false,'canManage',false,'publicUse',false,
        'grants','[]'::jsonb,'inherited','[]'::jsonb,'sources','[]'::jsonb,'audience','[]'::jsonb));
$$;

-- Inlinable: public resources (no policy) get the constant view without running the policy projection per row.
create function rust_inventory_access(policy uuid, account uuid)
returns jsonb language sql stable as $$
select case when policy is null then '{"privateResource":false,"ownerId":null,"ownerName":null,"revision":0,
    "canEdit":false,"canManage":false,"publicUse":false,"grants":[],"inherited":[],"sources":[],"audience":[]}'::jsonb
  else rust_inventory_access_policy(policy, account) end;
$$;

-- Quantities are stored in inventory units, including hundredths for measured consumables.
create function rust_item_stock(target uuid)
returns table(total_owned bigint,on_hand bigint,checked_out bigint,in_transit bigint,damaged bigint,
              reserved bigint,available bigint,maintenance bigint,ordered bigint)
language sql stable as $$
with candidate as (select * from items where id=target),
ledger as (
    select coalesce(sum(case
        when t.type in ('added','received','adjusted','checkin','transfer_in') then t.quantity::bigint
        when t.type in ('checkout','transfer_out') or (t.type='written_off' and not t.custody_write_off)
        then -t.quantity::bigint else 0 end),0)::bigint as hand,
        coalesce(sum(case when t.type='checkout' then t.quantity::bigint
        when t.type in ('checkin','consumed') or (t.type='written_off' and t.custody_write_off)
          or (t.type='missing' and t.related_entity_type is distinct from 'inventory_transfer')
        then -t.quantity::bigint else 0 end),0)::bigint as custody
    from stock_transactions t where t.item_id=target
), positions as (
    select coalesce(sum(p.quantity_in_transit),0)::bigint as transit,
      coalesce(sum(case when l.id is not null and (l.status<>'available' or l.expiry_date <
        extract(epoch from date_trunc('day',now() at time zone 'UTC') at time zone 'UTC')*1000)
        then greatest(p.quantity_on_hand-p.quantity_damaged,0) else p.quantity_quarantined end),0)::bigint as blocked
    from inventory_positions p left join inventory_lots l on l.id=p.lot_id where p.item_id=target
), physical_damage as (
    select coalesce(sum(greatest(d.quantity-d.repaired_quantity-d.written_off_quantity,0)),0)::bigint as held
    from damage_reports d where d.item_id=target and d.status not in ('resolved','returned_to_service','written_off')
), reservations as (
    select coalesce(sum(r.reserved_quantity-r.released_quantity),0)::bigint as held
    from stock_reservations r where r.item_id=target and r.status in ('active','partially_released')
), assets as (
    select
      count(*) filter(where a.availability_status not in ('in_transit','in_custody','in_field','returned_pending_check')) as hand,
      count(*) filter(where a.availability_status in ('in_custody','in_field','returned_pending_check')) as custody,
      count(*) filter(where a.availability_status='in_transit') as transit,
      count(*) filter(where a.availability_status not in ('in_transit','in_custody','in_field','returned_pending_check') and
         (a.availability_status in ('damaged','in_repair') or a.condition_status in ('damaged','unsafe'))) as damaged,
      count(*) filter(where a.availability_status in ('reserved','staged')) as reserved,
      count(*) filter(where a.availability_status='available' and a.condition_status not in ('damaged','unsafe') and not a.out_of_service) as available
    from asset_instances a where a.item_id=target and a.active and a.availability_status not in ('lost','written_off') and a.condition_status<>'lost'
), physical as (
    select greatest(l.hand,0) as hand,greatest(l.custody,0) as custody,p.transit,d.held as damaged,r.held as reserved,
           greatest(0,l.hand-d.held-r.held-p.blocked) as available
    from ledger l,positions p,physical_damage d,reservations r,candidate i where i.tracking_mode<>'serialized'
    union all select a.* from assets a,candidate i where i.tracking_mode='serialized'
)
select p.hand+p.custody+p.transit,p.hand,p.custody,p.transit,p.damaged,p.reserved,
       case when i.out_of_service then 0 else p.available end,
       case when i.out_of_service then p.available else 0 end,
       (select coalesce(sum(l.ordered_quantity-l.received_quantity),0)::bigint
        from purchase_order_lines l join purchase_orders o on o.id=l.purchase_order_id
        where l.item_id=i.id and o.status in ('ordered','partially_received'))
from physical p,candidate i;
$$;

-- Apply position-bound reservations first, then distribute location reservations by expiry.
create function rust_fefo_positions(target uuid)
returns table(position_id uuid, reserved bigint, available bigint)
language sql stable as $$
with explicit as (
    select r.position_id,sum(r.reserved_quantity-r.released_quantity)::bigint as held
    from stock_reservations r where r.item_id=target and r.position_id is not null
      and r.status in ('active','partially_released') group by r.position_id
), unassigned as (
    select r.location_id,sum(r.reserved_quantity-r.released_quantity)::bigint as held
    from stock_reservations r where r.item_id=target and r.position_id is null and r.location_id is not null
      and r.status in ('active','partially_released') group by r.location_id
), amounts as (
    select p.id,p.location_id,l.expiry_date,p.lot_id,
        coalesce(e.held,0) as explicit,coalesce(u.held,0) as unassigned,
        case when l.id is not null and (l.status<>'available' or l.expiry_date<
            extract(epoch from date_trunc('day',now() at time zone 'UTC') at time zone 'UTC')*1000)
          then 0::bigint else greatest(0,p.quantity_on_hand::bigint-p.quantity_damaged-p.quantity_quarantined) end as usable
    from inventory_positions p left join inventory_lots l on l.id=p.lot_id
    left join explicit e on e.position_id=p.id left join unassigned u on u.location_id=p.location_id
    where p.item_id=target
), assigned as (
    select a.*,least(greatest(0,usable-explicit),greatest(0,unassigned-coalesce(
        sum(greatest(0,usable-explicit)) over(partition by location_id order by expiry_date asc nulls last,lot_id,id
          rows between unbounded preceding and 1 preceding),0)))::bigint as shared
    from amounts a
)
select id,explicit+shared,greatest(0,usable-explicit-shared) from assigned;
$$;

-- Snapshot values of the availability history: restricted (external or commitment-gated) organization
-- stock is only available through an event commitment, as in the item view and Quarkus.
create function rust_history_stock(target uuid)
returns table(total_owned bigint, available bigint) language sql stable as $$
select s.total_owned, case when i.access_policy_id is null and (i.ownership_type<>'organization'
    or i.availability_policy<>'available') then 0 else s.available end
from items i cross join lateral rust_item_stock(i.id) s where i.id=target;
$$;

create function rust_capture_stock_history() returns trigger language plpgsql as $$
declare
    stock record;
    previous record;
    observed bigint;
begin
    if current_setting('inventory.backend',true) is distinct from 'rust' then
        return null;
    end if;
    select * into stock from rust_history_stock(new.item_id);
    if not found then return null; end if;
    select total_stock,available_stock into previous from item_stock_history
        where item_id=new.item_id order by sequence desc limit 1;
    if not found or previous.total_stock is distinct from stock.total_owned
                 or previous.available_stock is distinct from stock.available then
        observed := (extract(epoch from clock_timestamp()) * 1000)::bigint;
        insert into item_stock_history(id,item_id,created_at,updated_at,total_stock,available_stock)
            values(gen_random_uuid(),new.item_id,observed,observed,stock.total_owned,stock.available);
    end if;
    delete from stock_history_pending where item_id=new.item_id and transaction_id=new.transaction_id;
    return null;
end;
$$;

create constraint trigger rust_stock_snapshot after insert on stock_history_pending
    deferrable initially deferred for each row execute function rust_capture_stock_history();

create table handover_evidence (
 id uuid primary key default gen_random_uuid(), created_at bigint not null default (extract(epoch from now()) * 1000)::bigint, updated_at bigint not null default (extract(epoch from now()) * 1000)::bigint,
 handover_id uuid not null references custody_handovers(id), recorded_by_id uuid not null references app_users(id),
 condition_confirmed boolean not null, condition_notes varchar(2000) not null, acknowledgement_object_key varchar(255), command_id uuid not null unique, input_hash varchar(64) not null
);
create index ix_handover_evidence_handover on handover_evidence(handover_id, created_at);

alter table notifications add column next_delivery_at bigint;
alter table notifications add column delivery_lease_until bigint;
alter table notifications add column delivery_lease uuid;
create index ix_notification_delivery on notifications(delivery_status, next_delivery_at, created_at);

create function inventory_history_immutable() returns trigger language plpgsql as $$
begin
 if TG_OP = 'UPDATE' and OLD.xmin = (pg_current_xact_id()::text)::xid then return NEW; end if;
 raise exception 'Committed inventory history is append-only' using errcode = '23514';
end $$;
do $$ declare history_table text; begin
 foreach history_table in array array['stock_transactions','order_history','return_reconciliations','custody_handovers','custody_handover_lines','handover_evidence','runtime_entries','maintenance_records','sync_command_audit'] loop
 execute format('create trigger history_immutable before update or delete on %I for each row execute function inventory_history_immutable()', history_table);
 end loop;
end $$;

alter table event_occurrences add column order_deadline bigint;

alter table maintenance_schedules add column category_template varchar(255);
create unique index uq_active_maintenance_category_scope
    on maintenance_schedules (item_id, asset_instance_id, category_template) nulls not distinct
    where active and category_template is not null;

alter table stock_transactions add column reverses_id uuid unique references stock_transactions(id);
alter table stock_transactions add column reversed_by_id uuid references app_users(id);
alter table stock_transactions add constraint ck_reversal_executor check ((reverses_id is null) = (reversed_by_id is null));
alter table stock_transactions add column asset_before jsonb not null default '{}';
-- Negative rows: reversals, and the consumption taken back when unused consumables are restocked.
alter table stock_transactions add constraint ck_movement_signed_quantity check (quantity>0 or type='adjusted' or (reverses_id is not null and quantity<0)
    or (type='consumed' and quantity<0 and related_entity_type='restock'));

create unique index uq_items_sku_lower on items(lower(sku));

-- Catalog attention filters use schedule-specific warning windows and the same signed usage meter as checkout.
-- Items among `targets` that need maintenance attention (an item can appear more than once).
create function inventory_maintenance_attention_items(targets uuid[]) returns setof uuid language sql stable as $$
 select i.id from items i where i.id=any(targets) and i.out_of_service
 union all select a.item_id from asset_instances a where a.item_id=any(targets) and a.active and a.out_of_service
 union all select s.item_id from maintenance_schedules s join items i on i.id=s.item_id
  left join asset_instances a on a.id=s.asset_instance_id
  where s.item_id=any(targets) and s.active and (s.asset_instance_id is null or a.active) and
  case s.interval_type
   when 'date' then s.next_due_at is null or s.warning_window is null
    or s.next_due_at <= (extract(epoch from now()) * 1000)::bigint + s.warning_window * 86400000::bigint
   when 'operating_hours' then s.next_due_value is null or s.warning_window is null
    or (case when s.asset_instance_id is null then i.current_operating_hours else a.operating_hours end) is null
    or (case when s.asset_instance_id is null then i.current_operating_hours else a.operating_hours end) + s.warning_window >= s.next_due_value
   when 'usage_count' then s.next_due_value is null or s.warning_window is null
    or coalesce((select sum(sign(t.quantity)) from stock_transactions t where t.item_id=s.item_id and t.type='checkout'
      and (s.asset_instance_id is null or t.asset_instance_id=s.asset_instance_id)),0) + s.warning_window >= s.next_due_value
   else true
  end;
$$;

-- One item; pages use `inventory_maintenance_attention_items` once for all their rows.
create function inventory_maintenance_attention(target_item uuid) returns boolean language sql stable as $$
 select exists(select 1 from inventory_maintenance_attention_items(array[target_item]));
$$;

-- Reporting owns its job queue. Baseline-only: recreate disposable databases after this change.
create table report_rebuild_jobs (
    name varchar(255) primary key,
    status varchar(32) not null check (status in ('pending','running','retry','completed','failed')),
    requested_by uuid not null,
    requested_at bigint not null,
    available_at bigint not null,
    attempts integer not null default 0,
    lease uuid,
    lease_until bigint,
    last_error varchar(2000)
);
create index report_rebuild_jobs_pending on report_rebuild_jobs(available_at,requested_at) where status in ('pending','retry','running');
INSERT INTO source_revisions (name, shard) SELECT 'order_line_asset_assignments', shard FROM generate_series(0, 15) AS shard;
CREATE TRIGGER source_revision AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON order_line_asset_assignments FOR EACH STATEMENT EXECUTE FUNCTION advance_source_revision();

create table media_cleanup_jobs (
    object_key varchar(1024) primary key,
    available_at bigint not null,
    lease uuid,
    lease_until bigint
);
create index media_cleanup_jobs_pending on media_cleanup_jobs(available_at);

create table integration_aggregate_sequences (
    aggregate_type varchar(255) not null,
    aggregate_id uuid not null,
    revision bigint not null,
    primary key(aggregate_type,aggregate_id)
);
create table integration_subscriptions (
    name varchar(128) primary key,
    prefixes jsonb not null,
    since bigint not null,
    enabled boolean not null default true,
    created_at bigint not null default (extract(epoch from now()) * 1000)::bigint
);
create table integration_deliveries (
    consumer varchar(128) not null references integration_subscriptions(name) on delete cascade,
    event_id uuid not null references domain_event_outbox(event_id) on delete cascade,
    state varchar(32) not null check(state in ('leased','acknowledged','dead_letter')),
    attempts integer not null default 0,
    lease uuid,
    lease_until bigint,
    acknowledged_at bigint,
    primary key(consumer,event_id)
);
create index integration_deliveries_pending on integration_deliveries(consumer,state,lease_until);

INSERT INTO source_revisions (name, shard) SELECT 'assemblies', shard FROM generate_series(0, 15) AS shard;
CREATE TRIGGER source_revision AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON assemblies FOR EACH STATEMENT EXECUTE FUNCTION advance_source_revision();

-- Uploaded CSV plans and row checkpoints are durable and owned by the submitting account.
create table csv_import_jobs (
    id uuid primary key default gen_random_uuid(),
    requested_by uuid not null references app_users(id),
    authenticated_by uuid not null references app_users(id),
    access_revision bigint not null,
    command_id uuid not null unique,
    filename varchar(255) not null,
    status varchar(16) not null default 'queued' check (status in ('queued','running','completed','failed')),
    lease uuid,
    lease_until bigint,
    cursor integer not null default 0 check (cursor >= 0),
    total_rows integer not null check (total_rows > 0),
    total_steps integer not null check (total_steps > 0 and cursor <= total_steps),
    processed_rows integer not null default 0 check (processed_rows >= 0 and processed_rows <= total_rows),
    timezone varchar(64) not null,
    work jsonb not null,
    context jsonb not null default '{}',
    result jsonb not null,
    authorization_context jsonb not null,
    created_at bigint not null,
    updated_at bigint not null
);
create index csv_import_jobs_pending on csv_import_jobs(created_at,id) where status in ('queued','running');
create index csv_import_jobs_owner on csv_import_jobs(requested_by,authenticated_by,created_at desc,id desc);
