package org.ash.inventory.operations.internal.model;

import org.ash.inventory.platform.persistence.BaseEntity;

import jakarta.persistence.*;
import org.hibernate.annotations.JdbcTypeCode;
import org.hibernate.type.SqlTypes;

import java.time.Instant;
import java.util.ArrayList;
import java.util.List;

/** Personal MCP access token. The secret is never stored, only its SHA-256 hash and a display prefix. */
@Entity @Table(name = "mcp_access_tokens")
public class McpAccessToken extends BaseEntity {
    @ManyToOne(fetch = FetchType.LAZY, optional = false) @JoinColumn(name = "user_id") public UserAccount user;
    @Column(nullable = false, length = 100) public String name;
    @Column(name = "token_hash", nullable = false, length = 64, unique = true) public String tokenHash;
    @Column(name = "token_prefix", nullable = false, length = 16) public String tokenPrefix;
    /** {@code area:read} or {@code area:write} entries, see {@link org.ash.inventory.operations.internal.security.McpScopes}. */
    @JdbcTypeCode(SqlTypes.JSON)
    @Column(columnDefinition = "jsonb", nullable = false)
    public List<String> scopes = new ArrayList<>();
    @Column(name = "expires_at", nullable = false) public Instant expiresAt;
    @Column(name = "last_used_at") public Instant lastUsedAt;
    @Column(name = "revoked_at") public Instant revokedAt;

    public boolean usableAt(Instant now) {
        return revokedAt == null && expiresAt.isAfter(now);
    }
}
