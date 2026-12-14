package org.ash.inventory.operations.internal.security;

import java.security.Principal;
import java.util.Set;
import java.util.UUID;

/** Identity of a request authenticated with a personal MCP access token. */
public record McpTokenPrincipal(UUID userId, UUID tokenId, Set<String> scopes) implements Principal {
    public McpTokenPrincipal {
        scopes = Set.copyOf(scopes);
    }

    /** Rate-limit and log key: the owning account, so several tokens of one account share its budget. */
    @Override public String getName() { return "user:" + userId; }
}
