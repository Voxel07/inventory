package org.ash.inventory.operations.internal.application;

import org.ash.inventory.operations.internal.contract.ApiModels;
import org.ash.inventory.operations.internal.contract.dto.ApiResponses;
import org.ash.inventory.operations.internal.model.McpAccessToken;
import org.ash.inventory.operations.internal.security.ActorService;
import org.ash.inventory.operations.internal.security.McpScopes;
import org.ash.inventory.operations.internal.security.McpTokenPrincipal;
import org.ash.inventory.platform.api.ApiException;

import jakarta.enterprise.context.ApplicationScoped;
import jakarta.inject.Inject;
import jakarta.persistence.EntityManager;
import jakarta.transaction.Transactional;
import org.jboss.logging.Logger;

import java.nio.charset.StandardCharsets;
import java.security.MessageDigest;
import java.security.SecureRandom;
import java.time.Duration;
import java.time.Instant;
import java.util.Base64;
import java.util.HexFormat;
import java.util.List;
import java.util.Optional;
import java.util.UUID;

/**
 * Personal MCP access tokens: created and revoked by their owner in the profile, presented by agents as
 * {@code Authorization: Bearer ashmcp_…} on {@code /mcp}. A token acts as its owner, narrowed to its scopes.
 */
@ApplicationScoped
public class McpTokenService {
    /** Every secret starts with this marker, so the HTTP layer can tell it from an OIDC JWT. */
    public static final String SECRET_PREFIX = "ashmcp_";
    static final int MAX_ACTIVE_TOKENS = 20;
    /** Bounds write traffic: the last-used time is refreshed at most this often. */
    static final Duration LAST_USED_GRANULARITY = Duration.ofMinutes(5);
    private static final Logger LOG = Logger.getLogger(McpTokenService.class);
    /** Instance field, not static: native images initialize classes at build time and would bake in the seed. */
    private final SecureRandom random = new SecureRandom();

    @Inject EntityManager em;
    @Inject ActorService actors;

    @Transactional
    public List<ApiResponses.McpTokenResponse> list() {
        var owner = owner();
        return em.createQuery("from McpAccessToken t where t.user.id = :user and t.revokedAt is null and t.expiresAt > :now order by t.createdAt desc", McpAccessToken.class)
                .setParameter("user", owner.id).setParameter("now", Instant.now())
                .getResultStream().map(McpTokenService::response).toList();
    }

    @Transactional
    public ApiResponses.McpTokenCreatedResponse create(ApiModels.McpTokenInput input) {
        var owner = owner();
        var scopes = McpScopes.normalize(input.scopes(), ActorService.createsInventory(owner));
        long active = em.createQuery("select count(t) from McpAccessToken t where t.user.id = :user and t.revokedAt is null and t.expiresAt > :now", Long.class)
                .setParameter("user", owner.id).setParameter("now", Instant.now()).getSingleResult();
        if (active >= MAX_ACTIVE_TOKENS) throw ApiException.conflict("Revoke an access token before creating another (at most " + MAX_ACTIVE_TOKENS + ")");

        byte[] secretBytes = new byte[32];
        random.nextBytes(secretBytes);
        String secret = SECRET_PREFIX + Base64.getUrlEncoder().withoutPadding().encodeToString(secretBytes);
        var token = new McpAccessToken();
        token.user = owner;
        token.name = input.name().trim();
        token.tokenHash = hash(secret);
        token.tokenPrefix = secret.substring(0, SECRET_PREFIX.length() + 4);
        token.scopes = new java.util.ArrayList<>(scopes);
        token.expiresAt = Instant.now().plus(Duration.ofDays(input.expiresInDays()));
        em.persist(token);
        em.flush();
        LOG.infof("MCP access token created: account=%s token=%s scopes=%s expires=%s", owner.id, token.id, scopes, token.expiresAt);
        return new ApiResponses.McpTokenCreatedResponse(response(token), secret);
    }

    @Transactional
    public void revoke(UUID id) {
        var owner = owner();
        var token = em.find(McpAccessToken.class, id);
        // Another account's token is reported as missing rather than forbidden.
        if (token == null || !token.user.id.equals(owner.id)) throw ApiException.notFound("Access token not found");
        if (token.revokedAt != null) return;
        token.revokedAt = Instant.now();
        LOG.infof("MCP access token revoked: account=%s token=%s", owner.id, token.id);
    }

    /**
     * Resolves a presented secret. Empty when unknown, revoked, expired or owned by a deactivated account.
     * Runs during HTTP authentication, so it never touches the request's actor.
     */
    @Transactional
    @jakarta.enterprise.context.control.ActivateRequestContext
    public Optional<McpTokenPrincipal> authenticate(String secret) {
        if (secret == null || !secret.startsWith(SECRET_PREFIX) || secret.length() > 128) return Optional.empty();
        var token = em.createQuery("from McpAccessToken t join fetch t.user where t.tokenHash = :hash", McpAccessToken.class)
                .setParameter("hash", hash(secret)).getResultStream().findFirst().orElse(null);
        var now = Instant.now();
        if (token == null || !token.usableAt(now) || !token.user.active) return Optional.empty();
        if (token.lastUsedAt == null || token.lastUsedAt.isBefore(now.minus(LAST_USED_GRANULARITY))) token.lastUsedAt = now;
        return Optional.of(new McpTokenPrincipal(token.user.id, token.id, java.util.Set.copyOf(token.scopes)));
    }

    /** Tokens belong to the signed-in account; an impersonating administrator cannot mint them for someone else. */
    private org.ash.inventory.operations.internal.model.UserAccount owner() {
        if (actors.mcpTokenScopes().isPresent()) throw ApiException.forbidden("Access tokens cannot manage access tokens");
        var signedIn = actors.authenticated();
        if (!actors.current().id.equals(signedIn.id)) throw ApiException.forbidden("Access tokens cannot be managed while impersonating");
        actors.requireReader();
        return signedIn;
    }

    private static ApiResponses.McpTokenResponse response(McpAccessToken token) {
        return new ApiResponses.McpTokenResponse(token.id, token.name, token.tokenPrefix, List.copyOf(token.scopes),
                token.createdAt, token.expiresAt, token.lastUsedAt);
    }

    static String hash(String secret) {
        try { return HexFormat.of().formatHex(MessageDigest.getInstance("SHA-256").digest(secret.getBytes(StandardCharsets.UTF_8))); }
        catch (java.security.NoSuchAlgorithmException exception) { throw new IllegalStateException(exception); }
    }
}
