import { API_URL } from '../config/runtimeConfig';
import { apiRequest } from './apiClient';

/** Access ranges of a personal MCP token; `stock` has no MCP writes. Matches the backend's McpScopes.Area. */
export const MCP_AREAS = ['catalog', 'stock', 'locations', 'events', 'orders'] as const;
export type McpArea = typeof MCP_AREAS[number];
export const MCP_WRITABLE_AREAS: ReadonlySet<McpArea> = new Set(['catalog', 'locations', 'events', 'orders']);
export type McpAccessLevel = 'none' | 'read' | 'write';

export type McpToken = {
  id: string;
  name: string;
  /** First characters of the secret, to recognize the token in an agent's configuration. */
  prefix: string;
  /** `area:read` or `area:write`; write includes read. */
  scopes: string[];
  createdAt: number;
  expiresAt: number;
  lastUsedAt?: number | null;
};

export type McpTokenInput = { name: string; scopes: string[]; expiresInDays: number };

/** The MCP endpoint agents connect to (Streamable HTTP). */
export const MCP_ENDPOINT = `${API_URL}/mcp`;

export function listMcpTokens(): Promise<McpToken[]> {
  return apiRequest('/api/auth/me/mcp-tokens');
}

/** Returns the secret exactly once; only its hash is stored. */
export function createMcpToken(input: McpTokenInput): Promise<{ token: McpToken; secret: string }> {
  return apiRequest('/api/auth/me/mcp-tokens', { method: 'POST', body: input });
}

export async function revokeMcpToken(id: string): Promise<void> {
  await apiRequest(`/api/auth/me/mcp-tokens/${encodeURIComponent(id)}`, { method: 'DELETE' });
}
