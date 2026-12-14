package org.ash.inventory;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import io.quarkus.narayana.jta.QuarkusTransaction;
import io.quarkus.test.junit.QuarkusTest;
import io.restassured.http.ContentType;
import io.restassured.specification.RequestSpecification;
import jakarta.inject.Inject;
import jakarta.persistence.EntityManager;
import org.junit.jupiter.api.Test;

import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.UUID;

import static io.restassured.RestAssured.given;
import static org.hamcrest.Matchers.*;
import static org.junit.jupiter.api.Assertions.*;

/** Personal MCP access tokens: profile management over REST and scoped use on the MCP transport. */
@QuarkusTest
class McpAccessTokenTest {
    private static final ObjectMapper JSON = new ObjectMapper();
    private static final String PROTOCOL = "2025-11-25";

    @Inject EntityManager em;

    @Test
    void createdTokenIsShownOnceListedWithoutSecretAndRevocable() {
        String actor = actor();
        var created = create(actor, "warehouse_crew", "Laptop agent", List.of("catalog:read", "catalog:write", "stock:read"), 30)
                .statusCode(200).extract().jsonPath();
        String secret = created.getString("secret");
        assertTrue(secret.startsWith("ashmcp_"), secret);
        assertEquals(List.of("catalog:write", "stock:read"), created.getList("token.scopes"));
        assertEquals(secret.substring(0, 11), created.getString("token.prefix"));

        String body = as(actor, "warehouse_crew").get("/api/auth/me/mcp-tokens").then().statusCode(200)
                .body("size()", is(1)).body("[0].name", is("Laptop agent")).body("[0].lastUsedAt", nullValue())
                .extract().asString();
        assertFalse(body.contains(secret), "The secret must never be listed again");

        String id = created.getString("token.id");
        // Another account cannot see or revoke it.
        as(actor(), "admin").delete("/api/auth/me/mcp-tokens/" + id).then().statusCode(404);
        as(actor, "warehouse_crew").delete("/api/auth/me/mcp-tokens/" + id).then().statusCode(204);
        as(actor, "warehouse_crew").get("/api/auth/me/mcp-tokens").then().statusCode(200).body("size()", is(0));
        mcp(secret, initialize()).then().statusCode(401);
    }

    @Test
    void invalidInputIsRejected() {
        String actor = actor();
        create(actor, "warehouse_crew", "Bad", List.of("users:read"), 30).statusCode(400);
        create(actor, "warehouse_crew", "Bad", List.of(), 30).statusCode(400);
        create(actor, "warehouse_crew", "Bad", List.of("catalog:read"), 366).statusCode(400);
        create(actor, "warehouse_crew", " ", List.of("catalog:read"), 30).statusCode(400);

        String reader = actor();
        create(reader, "read_only", "Reader", List.of("orders:write"), 30).statusCode(403);
        create(reader, "read_only", "Reader", List.of("orders:read"), 30).statusCode(200);
        // Tenants cannot use MCP, so they cannot create tokens either.
        create(actor(), "tenant", "Tenant", List.of("catalog:read"), 30).statusCode(403);
    }

    @Test
    void scopesNarrowDiscoveryAndCalls() throws Exception {
        String actor = actor();
        String secret = secret(actor, "warehouse_crew", List.of("catalog:read", "assemblies:read", "stock:read"));
        String session = session(secret);

        var tools = names(rpc(session, secret, "tools/list", Map.of()).path("result").path("tools"), "name");
        assertTrue(tools.containsAll(List.of("search_items", "get_item_details", "list_assemblies", "check_low_stock_items", "list_custody")), tools.toString());
        assertFalse(tools.contains("create_item"), tools.toString());
        assertFalse(tools.contains("list_events"), tools.toString());
        assertFalse(tools.contains("list_storage_locations"), tools.toString());
        assertEquals(11, tools.size(), tools.toString());

        var resources = names(rpc(session, secret, "resources/list", Map.of()).path("result").path("resources"), "uri");
        assertTrue(resources.contains("inventory://categories"), resources.toString());
        assertTrue(resources.contains("inventory://system/overview"), resources.toString());
        assertFalse(resources.contains("inventory://locations"), resources.toString());

        var allowed = rpc(session, secret, "tools/call", Map.of("name", "search_items", "arguments", Map.of("limit", 5)));
        assertFalse(allowed.has("error"), allowed.toString());
        assertFalse(allowed.path("result").path("isError").asBoolean(), allowed.toString());

        assertRefused(rpc(session, secret, "tools/call", Map.of("name", "list_events", "arguments", Map.of())));
        assertRefused(rpc(session, secret, "tools/call", Map.of("name", "create_item",
                "arguments", Map.of("input", Map.of("name", "Token item", "category", "Test")))));
        assertRefused(rpc(session, secret, "resources/read", Map.of("uri", "inventory://locations")));
    }

    @Test
    void writeScopeAllowsWritesWithinTheOwnersRole() throws Exception {
        String crew = actor();
        String secret = secret(crew, "warehouse_crew", List.of("catalog:write"));
        String session = session(secret);
        var tools = names(rpc(session, secret, "tools/list", Map.of()).path("result").path("tools"), "name");
        assertTrue(tools.containsAll(List.of("create_item", "search_items")), tools.toString());

        String name = "Token item " + UUID.randomUUID();
        var created = rpc(session, secret, "tools/call", Map.of("name", "create_item",
                "arguments", Map.of("input", Map.of("name", name, "category", "Token tests"))));
        assertFalse(created.path("result").path("isError").asBoolean(), created.toString());
        assertTrue(created.toString().contains(name), created.toString());

        // events:write does not lift a warehouse account to inventory admin.
        String eventSecret = secret(crew, "warehouse_crew", List.of("events:write"));
        String eventSession = session(eventSecret);
        var event = rpc(eventSession, eventSecret, "tools/call", Map.of("name", "create_event",
                "arguments", Map.of("input", Map.of("eventType", "TOKEN", "startDate", java.time.LocalDate.of(2027, 1, 15).atStartOfDay(java.time.ZoneOffset.UTC).toInstant().toEpochMilli()))));
        assertTrue(event.path("result").path("isError").asBoolean(), event.toString());
        assertTrue(event.toString().contains("403"), event.toString());
    }

    @Test
    void mcpChangesAreAuditedWithChannelTokenAndOwner() throws Exception {
        String crew = actor();
        String shelf = TestLocations.section(() -> as(crew, "warehouse_crew"), Map.of("name", "MCP shelf " + UUID.randomUUID()));
        var created = create(crew, "warehouse_crew", "Audit agent", List.of("catalog:write", "stock:write"), 30)
                .statusCode(200).extract().jsonPath();
        String secret = created.getString("secret");
        String tokenId = created.getString("token.id");
        String session = session(secret);

        var item = rpc(session, secret, "tools/call", Map.of("name", "create_item", "arguments", Map.of("input",
                Map.of("name", "Audited " + UUID.randomUUID(), "category", "Token tests", "amount", 3, "storageLocation", shelf))));
        assertFalse(item.path("result").path("isError").asBoolean(), item.toString());
        String itemId = JSON.readTree(item.path("result").path("content").path(0).path("text").asText()).path("id").asText();

        // The ledger row names the token owner as the user and records the channel and token.
        as(crew, "warehouse_crew").get("/api/transactions?itemId=" + itemId).then().statusCode(200)
                .body("size()", is(1)).body("[0].channel", is("mcp")).body("[0].mcpTokenName", is("Audit agent"))
                .body("[0].expand.userId.name", is(crew));

        // So does the audit event.
        Object[] event = (Object[]) QuarkusTransaction.requiringNew().call(() -> em.createNativeQuery(
                "select channel, cast(mcp_token_id as text), cast(actor_id as text) from domain_event_outbox where aggregate_id = cast(:id as uuid) and event_type = 'catalog.changed'")
                .setParameter("id", itemId).getSingleResult());
        assertEquals("mcp", event[0]);
        assertEquals(tokenId, event[1]);

        // The same movement booked in the app stays app-channel.
        as(crew, "warehouse_crew").body(Map.of("itemId", itemId, "transactionType", "adjusted", "quantityChanged", 1, "reason", "Count", "locationId", shelf))
                .post("/api/transactions").then().statusCode(200).body("channel", is("app")).body("mcpTokenName", nullValue());
    }

    @Test
    void unknownExpiredAndDeactivatedTokensAreUnauthorized() {
        mcp("ashmcp_unknown-token-value", initialize()).then().statusCode(401);

        String expiring = actor();
        String expired = secret(expiring, "warehouse_crew", List.of("catalog:read"));
        mcp(expired, initialize()).then().statusCode(200);
        QuarkusTransaction.requiringNew().run(() -> em.createNativeQuery(
                "update mcp_access_tokens set expires_at = 1 where user_id = (select id from app_users where issuer = 'dev' and external_subject = :subject)")
                .setParameter("subject", expiring).executeUpdate());
        mcp(expired, initialize()).then().statusCode(401);

        String leaving = actor();
        String deactivated = secret(leaving, "warehouse_crew", List.of("catalog:read"));
        QuarkusTransaction.requiringNew().run(() -> em.createNativeQuery(
                "update app_users set active = false where issuer = 'dev' and external_subject = :subject")
                .setParameter("subject", leaving).executeUpdate());
        mcp(deactivated, initialize()).then().statusCode(401);
    }

    @Test
    void tokensActAsTheirOwnerAndIgnoreDevelopmentIdentityHeaders() throws Exception {
        String owner = actor();
        String secret = secret(owner, "read_only", List.of("catalog:read"));
        String session = session(secret);
        // Development headers on a token request neither switch account nor raise its role.
        var spoofed = given().header("Accept", "application/json, text/event-stream").header("Authorization", "Bearer " + secret)
                .header("Mcp-Session-Id", session).header("MCP-Protocol-Version", PROTOCOL)
                .header("X-Actor-Id", "dev-admin").header("X-Actor-Role", "admin").contentType(ContentType.JSON)
                .body(Map.of("jsonrpc", "2.0", "id", 7, "method", "tools/call", "params", Map.of("name", "create_item",
                        "arguments", Map.of("input", Map.of("name", "Spoofed", "category", "Test")))))
                .post("/mcp").then().statusCode(200).extract().asString();
        assertRefused(JSON.readTree(spoofed));

        var previewing = given().header("Accept", "application/json, text/event-stream").header("Authorization", "Bearer " + secret)
                .header("Mcp-Session-Id", session).header("MCP-Protocol-Version", PROTOCOL).header("X-Preview-Role", "admin")
                .contentType(ContentType.JSON)
                .body(Map.of("jsonrpc", "2.0", "id", 8, "method", "tools/call", "params", Map.of("name", "search_items", "arguments", Map.of())))
                .post("/mcp").then().statusCode(200).extract().asString();
        assertRefused(JSON.readTree(previewing));
        assertTrue(previewing.contains("403"), previewing);
    }

    @Test
    void usageIsRecordedAndActiveTokensAreCapped() {
        String actor = actor();
        String secret = secret(actor, "warehouse_crew", List.of("catalog:read"));
        mcp(secret, initialize()).then().statusCode(200);
        as(actor, "warehouse_crew").get("/api/auth/me/mcp-tokens").then().statusCode(200).body("[0].lastUsedAt", notNullValue());

        for (int index = 1; index < 20; index++) create(actor, "warehouse_crew", "Token " + index, List.of("catalog:read"), 30).statusCode(200);
        create(actor, "warehouse_crew", "One too many", List.of("catalog:read"), 30).statusCode(409);
    }

    private static void assertRefused(JsonNode response) {
        // Hidden tools may be refused by the MCP server itself; visible ones by the scope check.
        assertTrue(response.has("error") || response.path("result").path("isError").asBoolean(), response.toString());
    }

    private static String actor() {
        return "mcp-token-" + UUID.randomUUID();
    }

    private static RequestSpecification as(String actor, String role) {
        return given().header("X-Actor-Id", actor).header("X-Actor-Name", actor).header("X-Actor-Role", role).contentType(ContentType.JSON);
    }

    private static io.restassured.response.ValidatableResponse create(String actor, String role, String name, List<String> scopes, int days) {
        return as(actor, role).body(Map.of("name", name, "scopes", scopes, "expiresInDays", days))
                .post("/api/auth/me/mcp-tokens").then();
    }

    private static String secret(String actor, String role, List<String> scopes) {
        return create(actor, role, "Agent", scopes, 30).statusCode(200).extract().path("secret");
    }

    private static Map<String, Object> initialize() {
        return Map.of("jsonrpc", "2.0", "id", 1, "method", "initialize", "params", Map.of(
                "protocolVersion", PROTOCOL, "capabilities", Map.of(), "clientInfo", Map.of("name", "token-test", "version", "1")));
    }

    private static io.restassured.response.Response mcp(String secret, Map<String, Object> body) {
        return given().header("Accept", "application/json, text/event-stream").header("Authorization", "Bearer " + secret)
                .contentType(ContentType.JSON).body(body).post("/mcp");
    }

    private static String session(String secret) {
        String session = mcp(secret, initialize()).then().statusCode(200).extract().header("Mcp-Session-Id");
        assertNotNull(session);
        given().header("Accept", "application/json, text/event-stream").header("Authorization", "Bearer " + secret)
                .header("Mcp-Session-Id", session).header("MCP-Protocol-Version", PROTOCOL).contentType(ContentType.JSON)
                .body(Map.of("jsonrpc", "2.0", "method", "notifications/initialized", "params", Map.of()))
                .post("/mcp").then().statusCode(202);
        return session;
    }

    private static JsonNode rpc(String session, String secret, String method, Map<String, Object> params) throws Exception {
        String body = given().header("Accept", "application/json, text/event-stream").header("Authorization", "Bearer " + secret)
                .header("Mcp-Session-Id", session).header("MCP-Protocol-Version", PROTOCOL).contentType(ContentType.JSON)
                .body(Map.of("jsonrpc", "2.0", "id", UUID.randomUUID().toString(), "method", method, "params", params))
                .post("/mcp").then().statusCode(200).extract().asString();
        return JSON.readTree(body);
    }

    private static List<String> names(JsonNode array, String field) {
        var result = new ArrayList<String>();
        array.forEach(node -> result.add(node.path(field).asText()));
        return result;
    }
}
