package org.ash.inventory;

import org.ash.inventory.operations.adapter.mcp.InventoryMcpDtos;
import org.ash.inventory.operations.adapter.mcp.InventoryMcpTools;
import org.ash.inventory.operations.internal.contract.ApiModels;

import com.fasterxml.jackson.databind.ObjectMapper;
import io.quarkiverse.mcp.server.ToolCallException;
import io.quarkus.narayana.jta.QuarkusTransaction;
import io.quarkus.test.junit.QuarkusTest;
import jakarta.inject.Inject;
import jakarta.persistence.EntityManager;
import org.eclipse.microprofile.config.inject.ConfigProperty;
import org.junit.jupiter.api.Test;

import java.net.URI;
import java.util.Base64;
import java.util.Collections;
import java.util.List;
import java.util.Map;
import java.util.UUID;

import static io.restassured.RestAssured.given;
import static org.hamcrest.Matchers.equalTo;
import static org.junit.jupiter.api.Assertions.*;

/** MCP image uploads: a grant is spent once, expires, checks the bytes, and stays the requester's until attached. */
@QuarkusTest
class McpImageUploadTest {
    private static final byte[] WEBP = Base64.getDecoder().decode("UklGRiIAAABXRUJQVlA4IBYAAAAwAQCdASoBAAEADsD+JaQAA3AAAAAA");

    @Inject InventoryMcpTools tools;
    @Inject ObjectMapper mapper;
    @Inject EntityManager em;
    @ConfigProperty(name = "inventory.media.max-upload-bytes") long maxUploadBytes;

    @Test
    void uploadedImageAttachesToANewItemAndTheGrantIsSpent() {
        var grant = grant("image/webp");
        put(grant, WEBP).then().statusCode(200)
                .body("mediaKey", equalTo(grant.mediaKey()))
                .body("contentType", equalTo("image/webp"))
                .body("bytes", equalTo(WEBP.length));
        put(grant, WEBP).then().statusCode(404);

        var item = tools.create_item(itemWith(grant.mediaKey()));
        assertEquals(1, item.images().size());
    }

    @Test
    void attachingBeforeTheBytesArriveNamesThePendingUpload() {
        var grant = grant("image/webp");
        var failure = assertThrows(ToolCallException.class, () -> tools.create_item(itemWith(grant.mediaKey())));
        assertTrue(failure.getMessage().startsWith("409:"), failure.getMessage());
    }

    @Test
    void bytesMustMatchTheRequestedTypeAndAFailedUploadBurnsTheGrant() {
        var grant = grant("image/png");
        put(grant, WEBP).then().statusCode(415);
        put(grant, WEBP).then().statusCode(404);
    }

    @Test
    void expiredGrantsAreRejected() {
        var grant = grant("image/webp");
        QuarkusTransaction.requiringNew().run(() -> em.createQuery(
                "update InventoryMediaObject m set m.uploadExpiresAt = 1 where m.objectKey = :key")
                .setParameter("key", grant.mediaKey()).executeUpdate());
        put(grant, WEBP).then().statusCode(404);
    }

    @Test
    void oversizedUploadsAreRejected() {
        var grant = grant("image/webp");
        put(grant, new byte[(int) maxUploadBytes + 1]).then().statusCode(413);
    }

    @Test
    void unknownOrMalformedSecretsFindNothing() {
        given().contentType("application/octet-stream").body(WEBP).put("/api/media-uploads/not-a-secret").then().statusCode(404);
        given().contentType("application/octet-stream").body(WEBP)
                .put("/api/media-uploads/" + "A".repeat(43)).then().statusCode(404);
    }

    @Test
    void anUploadStaysPrivateToTheCallerWhoRequestedIt() {
        var grant = grant("image/webp");
        put(grant, WEBP).then().statusCode(200);
        given().header("X-Actor-Id", "media-grant-stranger-" + UUID.randomUUID())
                .get("/api/media/" + grant.mediaKey()).then().statusCode(404);
    }

    @Test
    void grantsAreIssuedInBatchesOfAtMostTwenty() {
        var grants = tools.request_image_upload(List.of(
                new InventoryMcpDtos.ImageUploadRequest("a.webp", "image/webp"),
                new InventoryMcpDtos.ImageUploadRequest("b.png", "image/png"),
                new InventoryMcpDtos.ImageUploadRequest(null, "image/jpeg")));
        assertEquals(3, grants.stream().map(InventoryMcpDtos.ImageUploadGrantDto::uploadUrl).distinct().count());
        assertTrue(grants.get(1).mediaKey().endsWith(".png"));

        var tooMany = Collections.nCopies(21, new InventoryMcpDtos.ImageUploadRequest("x.webp", "image/webp"));
        assertTrue(assertThrows(ToolCallException.class, () -> tools.request_image_upload(tooMany)).getMessage().startsWith("400:"));
        var unsupported = List.of(new InventoryMcpDtos.ImageUploadRequest("doc.pdf", "application/pdf"));
        assertTrue(assertThrows(ToolCallException.class, () -> tools.request_image_upload(unsupported)).getMessage().startsWith("415:"));
    }

    private InventoryMcpDtos.ImageUploadGrantDto grant(String contentType) {
        return tools.request_image_upload(List.of(new InventoryMcpDtos.ImageUploadRequest("photo", contentType))).getFirst();
    }

    private static io.restassured.response.Response put(InventoryMcpDtos.ImageUploadGrantDto grant, byte[] bytes) {
        return given().contentType("application/octet-stream").body(bytes).put(URI.create(grant.uploadUrl()).getPath());
    }

    private ApiModels.ItemInput itemWith(String mediaKey) {
        return mapper.convertValue(Map.of("name", "MCP image item " + UUID.randomUUID(), "category", "Optics",
                "images", List.of(mediaKey)), ApiModels.ItemInput.class);
    }
}
