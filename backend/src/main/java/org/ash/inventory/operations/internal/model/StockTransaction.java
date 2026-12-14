package org.ash.inventory.operations.internal.model;

import org.ash.inventory.platform.persistence.BaseEntity;

import jakarta.persistence.Column;
import jakarta.persistence.Entity;
import jakarta.persistence.EnumType;
import jakarta.persistence.Enumerated;
import jakarta.persistence.FetchType;
import jakarta.persistence.JoinColumn;
import jakarta.persistence.ManyToOne;
import jakarta.persistence.PrePersist;
import jakarta.persistence.Table;

import java.time.Instant;
import java.util.UUID;

@Entity
@Table(name = "stock_transactions")
public class StockTransaction extends BaseEntity {
    /** Original checkout/position quantities settled by this return or custody write-off. */
    @org.hibernate.annotations.JdbcTypeCode(org.hibernate.type.SqlTypes.JSON)
    @Column(name = "issue_quantities", columnDefinition = "jsonb", nullable = false)
    public java.util.Map<String, Integer> issueQuantities = new java.util.LinkedHashMap<>();
    @ManyToOne(fetch = FetchType.LAZY) @JoinColumn(name = "lot_id") public InventoryLot lot;
    @org.hibernate.annotations.JdbcTypeCode(org.hibernate.type.SqlTypes.JSON)
    @Column(name = "position_quantities", columnDefinition = "jsonb")
    public java.util.Map<String, Integer> positionQuantities = new java.util.LinkedHashMap<>();
    @ManyToOne(fetch = FetchType.LAZY, optional = false) @JoinColumn(name = "item_id") public Item item;
    @ManyToOne(fetch = FetchType.LAZY) @JoinColumn(name = "asset_instance_id") public AssetInstance assetInstance;
    @ManyToOne(fetch = FetchType.LAZY, optional = false) @JoinColumn(name = "user_id") public UserAccount user;
    @Enumerated(EnumType.STRING) @Column(nullable = false) public DomainEnums.TransactionType type;
    @Column(nullable = false) public int quantity;
    @ManyToOne(fetch = FetchType.LAZY) @JoinColumn(name = "order_id") public InventoryOrder order;
    @Column(name = "event_type") public String eventType;
    @ManyToOne(fetch = FetchType.LAZY) @JoinColumn(name = "event_occurrence_id") public EventOccurrence eventOccurrence;
    @Column(name = "faction") public String faction;
    @Column(name = "custody_write_off", nullable = false) public boolean custodyWriteOff;
    @ManyToOne(fetch = FetchType.LAZY) @JoinColumn(name = "damage_report_id") public DamageReport damageReport;
    @ManyToOne(fetch = FetchType.LAZY) @JoinColumn(name = "source_location_id") public StorageLocation sourceLocation;
    @ManyToOne(fetch = FetchType.LAZY) @JoinColumn(name = "destination_location_id") public StorageLocation destinationLocation;
    @Column(name = "related_entity_type") public String relatedEntityType;
    @Column(name = "related_entity_id") public UUID relatedEntityId;
    @Column(name = "availability_before") public Integer availabilityBefore;
    @Column(name = "availability_after") public Integer availabilityAfter;
    public String reason;
    public String notes;
    @Column(name = "occurred_at", nullable = false, updatable = false) public Instant occurredAt;
    @Column(name = "idempotency_key", unique = true) public UUID idempotencyKey;
    @Column(name = "client_command_id") public UUID clientCommandId;
    @ManyToOne(fetch=FetchType.LAZY) @JoinColumn(name="reverses_id",unique=true) public StockTransaction reverses;
    /** Executor of a compensating reversal; user remains the original custody beneficiary. */
    @ManyToOne(fetch=FetchType.LAZY) @JoinColumn(name="reversed_by_id") public UserAccount reversedBy;
    @org.hibernate.annotations.JdbcTypeCode(org.hibernate.type.SqlTypes.JSON)
    @Column(name="asset_before",columnDefinition="jsonb") public java.util.Map<String,String> assetBefore = new java.util.LinkedHashMap<>();
    /** {@code app} or {@code mcp}: the channel the movement was booked through; {@link #user} is the acting account. */
    @Column(nullable = false, updatable = false) public String channel;
    /** The personal access token an MCP client used; null for the app and for interactively signed-in MCP clients. */
    @Column(name = "mcp_token_id", updatable = false) public UUID mcpTokenId;
    @ManyToOne(fetch = FetchType.LAZY) @JoinColumn(name = "mcp_token_id", insertable = false, updatable = false) public McpAccessToken mcpToken;
    @PrePersist void transactionDefaults() {
        if (occurredAt == null) occurredAt = Instant.now();
        if (channel == null) {
            var origin = org.ash.inventory.platform.api.RequestOrigin.current();
            channel = origin.channel();
            mcpTokenId = origin.mcpTokenId();
        }
    }
}
