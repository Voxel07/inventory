package org.ash.inventory.operations.adapter.mcp;

import org.ash.inventory.operations.internal.security.McpScopes;
import org.ash.inventory.operations.internal.security.McpTokenPrincipal;

import io.quarkiverse.mcp.server.FilterContext;
import io.quarkiverse.mcp.server.ResourceFilter;
import io.quarkiverse.mcp.server.ResourceManager;
import io.quarkiverse.mcp.server.ToolFilter;
import io.quarkiverse.mcp.server.ToolManager;
import io.quarkus.security.identity.CurrentIdentityAssociation;
import jakarta.enterprise.context.ApplicationScoped;
import jakarta.inject.Inject;

import java.util.Set;

/**
 * Hides tools and resources outside a personal access token's scopes from discovery, so agents only see what
 * they may call. Visibility is a convenience: every call is still checked in {@link McpInventoryService#authenticate}.
 */
@ApplicationScoped
public class McpScopeFilter implements ToolFilter, ResourceFilter {
    @Inject CurrentIdentityAssociation identities;

    @Override
    public boolean test(ToolManager.ToolInfo tool, FilterContext context) {
        var granted = tokenScopes();
        return granted == null || McpScopes.allows(granted, McpToolScopes.tool(tool.name()));
    }

    @Override
    public boolean test(ResourceManager.ResourceInfo resource, FilterContext context) {
        var granted = tokenScopes();
        String scope = McpToolScopes.resource(resource.uri());
        return granted == null || scope == null || McpScopes.allows(granted, scope);
    }

    /** Null for interactive sign-ins, whose discovery is not narrowed. */
    private Set<String> tokenScopes() {
        try {
            var identity = identities.getIdentity();
            return identity != null && identity.getPrincipal() instanceof McpTokenPrincipal token ? token.scopes() : null;
        } catch (RuntimeException unavailable) {
            // Discovery outside an authenticated request context; calls remain enforced.
            return null;
        }
    }
}
