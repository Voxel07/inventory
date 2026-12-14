package org.ash.inventory.operations.internal.security;

import org.ash.inventory.operations.internal.application.McpTokenService;

import io.quarkus.security.AuthenticationFailedException;
import io.quarkus.security.identity.AuthenticationRequestContext;
import io.quarkus.security.identity.IdentityProvider;
import io.quarkus.security.identity.SecurityIdentity;
import io.quarkus.security.runtime.QuarkusSecurityIdentity;
import io.smallrye.mutiny.Uni;
import jakarta.enterprise.context.ApplicationScoped;
import jakarta.inject.Inject;

/** Resolves a personal MCP access token to its owner; unknown, revoked or expired tokens fail with 401. */
@ApplicationScoped
public class McpTokenIdentityProvider implements IdentityProvider<McpTokenAuthenticationMechanism.Request> {
    @Inject McpTokenService tokens;

    @Override
    public Class<McpTokenAuthenticationMechanism.Request> getRequestType() {
        return McpTokenAuthenticationMechanism.Request.class;
    }

    @Override
    public Uni<SecurityIdentity> authenticate(McpTokenAuthenticationMechanism.Request request, AuthenticationRequestContext context) {
        return context.runBlocking(() -> tokens.authenticate(request.secret)
                .<SecurityIdentity>map(principal -> QuarkusSecurityIdentity.builder().setPrincipal(principal).build())
                .orElseThrow(() -> new AuthenticationFailedException("Invalid, expired or revoked MCP access token")));
    }
}
