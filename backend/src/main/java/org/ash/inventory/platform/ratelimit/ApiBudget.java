package org.ash.inventory.platform.ratelimit;

import org.ash.inventory.platform.api.ApiException;

import io.quarkus.security.identity.SecurityIdentity;
import io.quarkus.vertx.http.runtime.CurrentVertxRequest;
import jakarta.enterprise.context.ApplicationScoped;
import jakarta.inject.Inject;
import org.eclipse.microprofile.config.inject.ConfigProperty;

/** Transport-independent per-caller budget shared by REST, SSE and MCP. */
@ApplicationScoped
public class ApiBudget {
    @Inject SecurityIdentity identity;
    @Inject CurrentVertxRequest request;
    @Inject DistributedRateLimiterService limiter;
    @ConfigProperty(name = "inventory.api.rate-limit.requests", defaultValue = "300") int limit;
    @ConfigProperty(name = "inventory.api.rate-limit.window-seconds", defaultValue = "60") long window;
    @ConfigProperty(name = "inventory.dev-auth.enabled", defaultValue = "false") boolean devAuthEnabled;

    /** Charges one request to the current HTTP caller. */
    public RateLimiter.Result tryAcquire() {
        return limiter.tryAcquire(caller(), limit, window);
    }

    public void acquire() {
        var result = tryAcquire();
        if (!result.allowed())
            throw new ApiException(429, "API rate limit exceeded; retry after " + result.retryAfterSeconds() + " seconds");
    }

    /**
     * The verified token subject, the development identity, or the peer address. The peer address honours
     * quarkus.http.proxy.* (trusted proxies only); raw forwarding headers are spoofable.
     */
    String caller() {
        if (identity != null && !identity.isAnonymous()) return "subject:" + identity.getPrincipal().getName();
        var context = request.getCurrent();
        if (devAuthEnabled && context != null) {
            String actor = context.request().getHeader("X-Actor-Id");
            if (actor != null && !actor.isBlank()) return "actor:" + actor;
        }
        var address = context == null ? null : context.request().remoteAddress();
        return "network:" + (address == null ? "unknown" : address.hostAddress());
    }
}
