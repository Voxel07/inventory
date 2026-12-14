package org.ash.inventory;

import org.ash.inventory.operations.internal.model.DomainEnums;
import org.ash.inventory.operations.internal.model.McpAccessToken;
import org.ash.inventory.operations.internal.model.UserAccount;

import io.quarkus.narayana.jta.QuarkusTransaction;
import io.quarkus.test.junit.QuarkusTest;
import io.quarkus.test.junit.QuarkusTestProfile;
import io.quarkus.test.junit.TestProfile;
import jakarta.inject.Inject;
import jakarta.persistence.EntityManager;
import org.junit.jupiter.api.Test;

import java.nio.charset.StandardCharsets;
import java.security.MessageDigest;
import java.time.Duration;
import java.time.Instant;
import java.util.HexFormat;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.UUID;

import static io.restassured.RestAssured.given;
import static org.hamcrest.Matchers.notNullValue;

/** Exercise the production transport policy with OIDC disabled and no trusted identity. */
@QuarkusTest
@TestProfile(InventoryMcpAuthenticationTest.AuthenticationRequired.class)
class InventoryMcpAuthenticationTest {
    public static class AuthenticationRequired implements QuarkusTestProfile {
        @Override
        public Map<String, String> getConfigOverrides() {
            return Map.of("inventory.dev-auth.enabled", "false",
                    "quarkus.http.auth.permission.mcp.paths", "/mcp,/mcp/*",
                    "quarkus.http.auth.permission.mcp.policy", "authenticated");
        }
    }

    @Test
    void anonymousRootAndSseRequestsCannotInitializeReadOrTerminateSessions() {
        for (String path : new String[]{"/mcp", "/mcp/sse", "/mcp/messages"}) {
            given().header("Accept", "application/json, text/event-stream").get(path).then().statusCode(401);
            given().header("Accept", "application/json, text/event-stream").contentType("application/json")
                    .body(Map.of("jsonrpc", "2.0", "id", 1, "method", "initialize", "params", Map.of()))
                    .post(path).then().statusCode(401);
            given().delete(path).then().statusCode(401);
        }
    }

    @Inject EntityManager em;

    @Test
    void personalAccessTokensAuthenticateMcpButNeverRest() throws Exception {
        String secret = "ashmcp_" + UUID.randomUUID();
        String hash = HexFormat.of().formatHex(MessageDigest.getInstance("SHA-256").digest(secret.getBytes(StandardCharsets.UTF_8)));
        QuarkusTransaction.requiringNew().run(() -> {
            var user = new UserAccount();
            user.issuer = "https://idp.example";
            user.externalSubject = "token-owner-" + UUID.randomUUID();
            user.name = "Token owner";
            user.setRoles(Set.of(DomainEnums.UserRole.warehouse_crew));
            em.persist(user);
            var token = new McpAccessToken();
            token.user = user;
            token.name = "Production agent";
            token.tokenHash = hash;
            token.tokenPrefix = secret.substring(0, 11);
            token.scopes = new java.util.ArrayList<>(List.of("catalog:read"));
            token.expiresAt = Instant.now().plus(Duration.ofDays(1));
            em.persist(token);
        });

        given().header("Authorization", "Bearer " + secret).header("Accept", "application/json, text/event-stream")
                .contentType("application/json")
                .body(Map.of("jsonrpc", "2.0", "id", 1, "method", "initialize", "params", Map.of("protocolVersion", "2025-11-25",
                        "capabilities", Map.of(), "clientInfo", Map.of("name", "token-test", "version", "1"))))
                .post("/mcp").then().statusCode(200).header("Mcp-Session-Id", notNullValue());
        // The token is an MCP credential only: REST, including token management, stays closed to it.
        given().header("Authorization", "Bearer " + secret).get("/api/auth/me").then().statusCode(401);
        given().header("Authorization", "Bearer " + secret).get("/api/auth/me/mcp-tokens").then().statusCode(401);
        given().header("Authorization", "Bearer ashmcp_wrong").header("Accept", "application/json, text/event-stream")
                .contentType("application/json")
                .body(Map.of("jsonrpc", "2.0", "id", 1, "method", "tools/list", "params", Map.of()))
                .post("/mcp").then().statusCode(401);
    }

    @Test
    void developmentActorHeadersCannotBypassTransportAuthentication() {
        given().header("X-Actor-Id", "spoofed-admin").header("X-Actor-Role", "admin")
                .header("Accept", "application/json, text/event-stream").contentType("application/json")
                .body(Map.of("jsonrpc", "2.0", "id", 1, "method", "tools/list", "params", Map.of()))
                .post("/mcp").then().statusCode(401);
    }
}
