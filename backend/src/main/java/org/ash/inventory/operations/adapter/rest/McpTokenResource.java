package org.ash.inventory.operations.adapter.rest;

import org.ash.inventory.operations.internal.application.McpTokenService;
import org.ash.inventory.operations.internal.contract.ApiModels;
import org.ash.inventory.operations.internal.contract.dto.ApiResponses;

import jakarta.validation.Valid;
import jakarta.validation.constraints.NotNull;
import jakarta.ws.rs.Consumes;
import jakarta.ws.rs.DELETE;
import jakarta.ws.rs.GET;
import jakarta.ws.rs.POST;
import jakarta.ws.rs.Path;
import jakarta.ws.rs.PathParam;
import jakarta.ws.rs.Produces;
import jakarta.ws.rs.core.MediaType;

import java.util.List;
import java.util.UUID;

/** The signed-in user's personal MCP access tokens (profile page). */
@Path("/api/auth/me/mcp-tokens")
@Consumes(MediaType.APPLICATION_JSON)
@Produces(MediaType.APPLICATION_JSON)
public class McpTokenResource {
    private final McpTokenService tokens;

    public McpTokenResource(McpTokenService tokens) {
        this.tokens = tokens;
    }

    /** Active (not revoked, not expired) tokens, newest first. */
    @GET
    public List<ApiResponses.McpTokenResponse> list() {
        return tokens.list();
    }

    @POST
    public ApiResponses.McpTokenCreatedResponse create(@NotNull @Valid ApiModels.McpTokenInput input) {
        return tokens.create(input);
    }

    @DELETE @Path("/{id}")
    public void revoke(@PathParam("id") UUID id) {
        tokens.revoke(id);
    }
}
