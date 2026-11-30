package org.ash.inventory.operations.adapter.rest;

import org.ash.inventory.platform.ratelimit.ApiBudget;
import org.ash.inventory.platform.ratelimit.RateLimiter;

import jakarta.annotation.Priority;
import jakarta.enterprise.context.ApplicationScoped;
import jakarta.inject.Inject;
import jakarta.ws.rs.Priorities;
import jakarta.ws.rs.container.ContainerRequestContext;
import jakarta.ws.rs.container.ContainerRequestFilter;
import jakarta.ws.rs.core.MediaType;
import jakarta.ws.rs.ext.Provider;

import java.util.Map;

/** Per-caller throttling for the public API boundary with distributed multi-VPS support. */
@Provider
@Priority(Priorities.AUTHORIZATION)
@ApplicationScoped
public class ApiRateLimitFilter implements ContainerRequestFilter {
    @Inject ApiBudget budget;

    @Override
    public void filter(ContainerRequestContext request) {
        // Quarkus REST reports the matched path with a leading slash.
        if (!request.getUriInfo().getPath().startsWith("/api/")) return;

        RateLimiter.Result result = budget.tryAcquire();
        if (result.allowed()) return;

        long retryAfter = result.retryAfterSeconds();
        request.abortWith(jakarta.ws.rs.core.Response.status(429)
                .header("Retry-After", retryAfter)
                .type(MediaType.APPLICATION_JSON)
                .entity(Map.of("error", "API rate limit exceeded", "retryAfterSeconds", retryAfter))
                .build());
    }
}
