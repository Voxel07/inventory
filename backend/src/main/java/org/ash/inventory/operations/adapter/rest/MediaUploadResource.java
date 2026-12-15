package org.ash.inventory.operations.adapter.rest;

import org.ash.inventory.operations.internal.media.MediaUploadGrants;
import org.ash.inventory.platform.telemetry.InventoryTelemetry;

import io.smallrye.common.annotation.Blocking;
import jakarta.inject.Inject;
import jakarta.ws.rs.HeaderParam;
import jakarta.ws.rs.PUT;
import jakarta.ws.rs.Path;
import jakarta.ws.rs.PathParam;
import jakarta.ws.rs.Produces;
import jakarta.ws.rs.core.HttpHeaders;
import jakarta.ws.rs.core.MediaType;
import java.io.InputStream;

/**
 * Receives the raw bytes of an MCP upload grant ({@code request_image_upload}): {@code curl --fail-with-body --upload-file file "<uploadUrl>"}.
 * Replies with what was stored, so the agent can confirm the upload before attaching the key.
 * The URL secret is the credential, so this endpoint takes no bearer token. It is single-use, expires after ten minutes,
 * and stores the bytes under the caller that requested the grant. This path is exempt from tenant scoping and the response privacy projection, which both need a signed-in actor.
 */
@Path("/api/media-uploads")
public class MediaUploadResource {
    @Inject MediaUploadGrants grants;
    @Inject InventoryTelemetry telemetry;

    @PUT
    @Path("/{secret}")
    @Blocking
    @Produces(MediaType.APPLICATION_JSON)
    public MediaUploadGrants.Received receive(@PathParam("secret") String secret,
            @HeaderParam(HttpHeaders.CONTENT_LENGTH) Long declaredBytes, InputStream body) {
        return telemetry.call("media", "receive_grant", "api", () -> grants.receive(secret, declaredBytes, body));
    }
}
