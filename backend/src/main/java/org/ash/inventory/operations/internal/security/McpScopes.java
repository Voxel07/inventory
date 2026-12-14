package org.ash.inventory.operations.internal.security;

import org.ash.inventory.platform.api.ApiException;

import java.util.Collection;
import java.util.List;
import java.util.Locale;
import java.util.Set;
import java.util.TreeSet;

/**
 * Access ranges of personal MCP tokens: {@code area:read} or {@code area:write}, where write includes read.
 * Scopes only narrow what a token may reach; the owning account's role and resource checks always apply too.
 */
public final class McpScopes {
    private McpScopes() {}

    public enum Area {
        /** Items and kits (assemblies), including categories. */
        catalog(true),
        /** Stock positions, assets, custody, movements, alerts and the summary; there are no MCP stock writes. */
        stock(false),
        /** Storage locations, sections and storage places. */
        locations(true),
        events(true),
        /** Faction and general orders, including preparation, transitions and returns. */
        orders(true);

        public final boolean writable;
        Area(boolean writable) { this.writable = writable; }
    }

    public static final String READ = "read";
    public static final String WRITE = "write";

    public static String read(Area area) { return area.name() + ":" + READ; }
    public static String write(Area area) { return area.name() + ":" + WRITE; }

    /** Validates requested scopes and keeps the highest level per area, so stored grants have one entry per area. */
    public static List<String> normalize(Collection<String> requested, boolean writesAllowed) {
        if (requested == null || requested.isEmpty()) throw ApiException.badRequest("Choose at least one access range");
        var writes = new TreeSet<Area>();
        var reads = new TreeSet<Area>();
        for (var value : requested) {
            if (value == null) throw ApiException.badRequest("Unknown access range");
            String[] parts = value.trim().toLowerCase(Locale.ROOT).split(":", -1);
            Area area = parts.length == 2 ? area(parts[0]) : null;
            if (area == null || !(READ.equals(parts[1]) || WRITE.equals(parts[1])))
                throw ApiException.badRequest("Unknown access range: " + value);
            if (WRITE.equals(parts[1])) {
                if (!area.writable) throw ApiException.badRequest("Access range " + area + " is read-only");
                if (!writesAllowed) throw ApiException.forbidden("Read-only accounts can only grant read access");
                writes.add(area);
            } else reads.add(area);
        }
        reads.removeAll(writes);
        var result = new java.util.ArrayList<String>();
        for (var area : Area.values()) {
            if (writes.contains(area)) result.add(write(area));
            else if (reads.contains(area)) result.add(read(area));
        }
        return List.copyOf(result);
    }

    /** True when {@code granted} covers {@code required}; a write grant covers the same area's read. */
    public static boolean allows(Set<String> granted, String required) {
        if (granted.contains(required)) return true;
        if (required.endsWith(":" + READ)) return granted.contains(required.substring(0, required.length() - READ.length()) + WRITE);
        return false;
    }

    private static Area area(String value) {
        try { return Area.valueOf(value); } catch (IllegalArgumentException unknown) { return null; }
    }
}
