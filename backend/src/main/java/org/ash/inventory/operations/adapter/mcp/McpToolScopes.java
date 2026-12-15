package org.ash.inventory.operations.adapter.mcp;

import org.ash.inventory.operations.internal.security.McpScopes;
import org.ash.inventory.operations.internal.security.McpScopes.Area;

import java.util.HashMap;
import java.util.Map;

/**
 * The access range each MCP tool and resource needs from a personal access token. Every tool must be listed:
 * an unlisted tool fails closed. Static content (system overview, prompts) needs no scope.
 */
final class McpToolScopes {
    private McpToolScopes() {}

    private static final Map<String, String> TOOLS = new HashMap<>();
    private static final Map<String, String> RESOURCES = Map.of(
            "inventory://locations", McpScopes.read(Area.locations),
            "inventory://categories", McpScopes.read(Area.catalog));

    static {
        read(Area.catalog, "get_item_details", "search_items");
        write(Area.catalog, "create_item", "save_items", "update_item", "delete_item", "request_image_upload");
        read(Area.assemblies, "get_assembly_details", "list_assemblies");
        write(Area.assemblies, "create_assembly", "update_assembly", "delete_assembly");
        read(Area.stock, "get_inventory_positions", "list_asset_instances", "check_low_stock_items",
                "get_maintenance_alerts", "get_operational_summary", "list_custody", "list_movements");
        write(Area.stock, "record_stock_movement", "record_stock_movements", "reverse_stock_movement");
        read(Area.locations, "list_storage_locations");
        write(Area.locations, "save_storage_structure");
        read(Area.events, "get_event_details", "list_events");
        write(Area.events, "create_event", "update_event", "delete_event");
        read(Area.orders, "get_order_details");
        write(Area.orders, "create_faction_order", "create_general_order", "prepare_order", "transition_order", "return_order");
    }

    static String tool(String name) {
        var scope = TOOLS.get(name);
        if (scope == null) throw new IllegalStateException("MCP tool without an access range: " + name);
        return scope;
    }

    /** Null for resources that carry no inventory data. */
    static String resource(String uri) {
        return RESOURCES.get(uri);
    }

    private static void read(Area area, String... tools) { for (var tool : tools) TOOLS.put(tool, McpScopes.read(area)); }
    private static void write(Area area, String... tools) { for (var tool : tools) TOOLS.put(tool, McpScopes.write(area)); }
}
