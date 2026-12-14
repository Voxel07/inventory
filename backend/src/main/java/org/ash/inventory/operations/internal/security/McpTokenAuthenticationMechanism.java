package org.ash.inventory.operations.internal.security;

import org.ash.inventory.operations.internal.application.McpTokenService;

import io.quarkus.security.identity.IdentityProviderManager;
import io.quarkus.security.identity.SecurityIdentity;
import io.quarkus.security.identity.request.AuthenticationRequest;
import io.quarkus.security.identity.request.BaseAuthenticationRequest;
import io.quarkus.vertx.http.runtime.security.ChallengeData;
import io.quarkus.vertx.http.runtime.security.HttpAuthenticationMechanism;
import io.quarkus.vertx.http.runtime.security.HttpSecurityUtils;
import io.smallrye.mutiny.Uni;
import io.vertx.ext.web.RoutingContext;
import jakarta.enterprise.context.ApplicationScoped;
import org.eclipse.microprofile.config.inject.ConfigProperty;

import java.util.Set;

/**
 * Accepts personal MCP access tokens ({@code Bearer ashmcp_…}) on the MCP routes only. Any other bearer
 * value, and every other path, is left to the OIDC mechanism, which runs after this one.
 */
@ApplicationScoped
public class McpTokenAuthenticationMechanism implements HttpAuthenticationMechanism {
    private static final String BEARER = "bearer ";

    /** The presented secret; resolved by {@link McpTokenIdentityProvider}. */
    public static final class Request extends BaseAuthenticationRequest {
        final String secret;
        Request(String secret) { this.secret = secret; }
    }

    private final String root;

    public McpTokenAuthenticationMechanism(@ConfigProperty(name = "quarkus.mcp.server.http.root-path", defaultValue = "/mcp") String root) {
        this.root = root.endsWith("/") ? root.substring(0, root.length() - 1) : root;
    }

    @Override
    public Uni<SecurityIdentity> authenticate(RoutingContext context, IdentityProviderManager identities) {
        String secret = secret(context);
        if (secret == null) return Uni.createFrom().nullItem();
        return identities.authenticate(HttpSecurityUtils.setRoutingContextAttribute(new Request(secret), context));
    }

    String secret(RoutingContext context) {
        String path = context.normalizedPath();
        if (path == null || !(path.equals(root) || path.startsWith(root + "/"))) return null;
        String header = context.request().getHeader("Authorization");
        if (header == null || header.length() <= BEARER.length() || !header.regionMatches(true, 0, BEARER, 0, BEARER.length())) return null;
        String value = header.substring(BEARER.length()).trim();
        return value.startsWith(McpTokenService.SECRET_PREFIX) ? value : null;
    }

    /** No challenge of its own: unauthenticated MCP calls keep the OIDC challenge and resource metadata. */
    @Override
    public Uni<ChallengeData> getChallenge(RoutingContext context) {
        return Uni.createFrom().nullItem();
    }

    @Override
    public Set<Class<? extends AuthenticationRequest>> getCredentialTypes() {
        return Set.of(Request.class);
    }

    /** Runs before OIDC so an opaque token is never parsed as a JWT. */
    @Override
    public int getPriority() {
        return DEFAULT_PRIORITY + 500;
    }
}
