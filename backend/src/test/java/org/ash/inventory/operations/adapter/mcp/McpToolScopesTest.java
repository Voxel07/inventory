package org.ash.inventory.operations.adapter.mcp;

import io.quarkiverse.mcp.server.Resource;
import io.quarkiverse.mcp.server.Tool;
import org.junit.jupiter.api.Test;

import java.util.Arrays;

import static org.junit.jupiter.api.Assertions.*;

/** Every MCP tool needs an access range, otherwise token callers could never use it (and discovery would fail). */
class McpToolScopesTest {
    @Test
    void everyToolHasAnAccessRange() {
        var tools = Arrays.stream(InventoryMcpTools.class.getDeclaredMethods())
                .filter(method -> method.isAnnotationPresent(Tool.class)).toList();
        assertEquals(35, tools.size(), "Update McpToolScopes and the MCP documentation when tools change");
        for (var method : tools) {
            String name = method.getAnnotation(Tool.class).name();
            assertDoesNotThrow(() -> McpToolScopes.tool(name.isEmpty() || Tool.ELEMENT_NAME.equals(name) ? method.getName() : name), method.getName());
        }
    }

    @Test
    void dataResourcesHaveAnAccessRangeAndStaticOverviewHasNone() {
        for (var method : InventoryMcpResources.class.getDeclaredMethods()) {
            var resource = method.getAnnotation(Resource.class);
            if (resource == null) continue;
            if (resource.uri().equals("inventory://system/overview")) assertNull(McpToolScopes.resource(resource.uri()));
            else assertNotNull(McpToolScopes.resource(resource.uri()), resource.uri());
        }
    }

    @Test
    void unknownToolsFailClosed() {
        assertThrows(IllegalStateException.class, () -> McpToolScopes.tool("drop_everything"));
    }
}
