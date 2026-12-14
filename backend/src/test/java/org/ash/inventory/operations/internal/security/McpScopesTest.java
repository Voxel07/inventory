package org.ash.inventory.operations.internal.security;

import org.ash.inventory.platform.api.ApiException;
import org.junit.jupiter.api.Test;

import java.util.List;
import java.util.Set;

import static org.junit.jupiter.api.Assertions.*;

class McpScopesTest {
    @Test
    void normalizeKeepsTheHighestLevelPerAreaInAreaOrder() {
        assertEquals(List.of("catalog:write", "stock:read", "orders:read"),
                McpScopes.normalize(List.of("orders:read", "catalog:read", " CATALOG:write ", "stock:read", "orders:read"), true));
    }

    @Test
    void normalizeRejectsUnknownEmptyAndReadOnlyAreaWrites() {
        assertEquals(400, assertThrows(ApiException.class, () -> McpScopes.normalize(List.of(), true)).status);
        assertEquals(400, assertThrows(ApiException.class, () -> McpScopes.normalize(List.of("users:read"), true)).status);
        assertEquals(400, assertThrows(ApiException.class, () -> McpScopes.normalize(List.of("catalog:admin"), true)).status);
        assertEquals(400, assertThrows(ApiException.class, () -> McpScopes.normalize(List.of("catalog"), true)).status);
        assertEquals(400, assertThrows(ApiException.class, () -> McpScopes.normalize(List.of("stock:write"), true)).status);
    }

    @Test
    void accountsThatCannotWriteMayOnlyGrantReads() {
        assertEquals(List.of("events:read"), McpScopes.normalize(List.of("events:read"), false));
        assertEquals(403, assertThrows(ApiException.class, () -> McpScopes.normalize(List.of("events:write"), false)).status);
    }

    @Test
    void writeGrantsCoverReadsOfTheSameAreaOnly() {
        var granted = Set.of("catalog:write", "events:read");
        assertTrue(McpScopes.allows(granted, "catalog:read"));
        assertTrue(McpScopes.allows(granted, "catalog:write"));
        assertTrue(McpScopes.allows(granted, "events:read"));
        assertFalse(McpScopes.allows(granted, "events:write"));
        assertFalse(McpScopes.allows(granted, "orders:read"));
    }
}
