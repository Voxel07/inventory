package org.ash.inventory.operations.adapter.mcp;

import org.ash.inventory.operations.internal.media.MediaUploadGrants;

import io.quarkus.runtime.LaunchMode;
import io.quarkus.runtime.StartupEvent;
import jakarta.enterprise.context.ApplicationScoped;
import jakarta.enterprise.event.Observes;
import jakarta.inject.Inject;
import org.eclipse.microprofile.config.inject.ConfigProperty;
import org.jboss.logging.Logger;

import java.net.URI;
import java.util.List;
import java.util.Optional;

/**
 * Staged image uploads for MCP clients, which cannot send multipart requests. The agent asks for grants, sends each
 * file with one HTTP PUT outside the conversation, and then passes the media keys in {@code ItemInput.images}.
 */
@ApplicationScoped
class McpImageUploads {
    private static final Logger LOG = Logger.getLogger(McpImageUploads.class);

    @Inject MediaUploadGrants grants;
    /** The frontend's API base ({@code VITE_API_URL}); absolute when the API has its own host. */
    @ConfigProperty(name = "inventory.api-url") Optional<String> apiUrl;
    @ConfigProperty(name = "inventory.public-url", defaultValue = "http://localhost:5173") String publicUrl;

    List<InventoryMcpDtos.ImageUploadGrantDto> request(List<InventoryMcpDtos.ImageUploadRequest> files) {
        var requests = files == null ? null : files.stream()
                .map(file -> file == null ? null : new MediaUploadGrants.Request(file.fileName(), file.contentType())).toList();
        String origin = apiOrigin();
        return grants.issueAll(requests).stream().map(grant -> new InventoryMcpDtos.ImageUploadGrantDto(grant.mediaKey(),
                origin + "/api/media-uploads/" + grant.secret(), "PUT", grant.maxBytes(), grant.expiresAt())).toList();
    }

    /** Same resolution as the frontend: an absolute API URL wins, a relative or missing one means the app's own origin. */
    String apiOrigin() {
        String api = apiUrl.map(String::strip).orElse("");
        String base = api.startsWith("https://") || api.startsWith("http://") ? api : publicUrl;
        return base.replaceAll("/+$", "");
    }

    /** Agents run elsewhere: an upload URL on localhost cannot be reached, which is a production misconfiguration. */
    void checkUploadOrigin(@Observes StartupEvent ignored) {
        if (LaunchMode.current() != LaunchMode.NORMAL) return;
        String origin = apiOrigin();
        if (local(origin))
            LOG.warnf("MCP image upload URLs start with %s, which agents cannot reach. Set VITE_API_URL to the API's public URL "
                    + "(or INVENTORY_PUBLIC_URL when the API shares the app's origin).", origin);
    }

    private static boolean local(String url) {
        try {
            String host = URI.create(url.trim()).getHost();
            return host == null || host.equals("localhost") || host.equals("127.0.0.1") || host.equals("[::1]") || host.endsWith(".localhost");
        } catch (IllegalArgumentException invalid) {
            return true;
        }
    }
}
