package org.ash.inventory.platform.api;

import io.quarkus.arc.Arc;
import jakarta.enterprise.context.RequestScoped;

import java.util.UUID;

/** The channel a request came in on; ledger rows and audit events record it next to their actor. */
@RequestScoped
public class RequestOrigin {
    public static final String APP = "app";
    public static final String MCP = "mcp";

    /** {@code tokenId} is the personal access token, or null when the MCP client signed in interactively. */
    public record Origin(String channel, UUID mcpTokenId) {}

    private static final Origin DEFAULT = new Origin(APP, null);

    private Origin origin = DEFAULT;

    public void mcp(UUID tokenId) { origin = new Origin(MCP, tokenId); }

    /** A method, not the field: the injected bean is a client proxy whose own fields are never set. */
    public Origin origin() { return origin; }

    /** {@code app} outside MCP requests, including scheduled jobs without a request context. */
    public static Origin current() {
        var container = Arc.container();
        if (container == null || !container.requestContext().isActive()) return DEFAULT;
        return container.instance(RequestOrigin.class).get().origin();
    }
}
