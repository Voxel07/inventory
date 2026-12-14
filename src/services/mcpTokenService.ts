import { API_URL } from '../config/runtimeConfig';
import { apiRequest } from './apiClient';

/** Access ranges of a personal MCP token. Matches the backend's McpScopes.Area. */
export const MCP_AREAS = ['catalog', 'assemblies', 'stock', 'locations', 'events', 'orders'] as const;
export type McpArea = typeof MCP_AREAS[number];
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
export const MCP_SERVER_NAME = 'ash-inventory';
/** Environment variable the generic configuration reads the token from. */
export const MCP_TOKEN_ENV = 'ASH_INVENTORY_MCP_TOKEN';

export const MCP_CONFIG_FORMATS = ['json', 'cli'] as const;
export type McpConfigFormat = typeof MCP_CONFIG_FORMATS[number];

/**
 * Complete client configuration: `json` is an `mcpServers` entry (Claude Code `.mcp.json`, Claude Desktop and most
 * other clients), `cli` the `claude mcp add` command. Without a secret, the token comes from {@link MCP_TOKEN_ENV}.
 */
export function mcpClientConfig(format: McpConfigFormat, secret: string | null): string {
  if (format === 'cli') {
    const token = secret ?? `$${MCP_TOKEN_ENV}`;
    return `claude mcp add --transport http ${MCP_SERVER_NAME} ${MCP_ENDPOINT} --header "Authorization: Bearer ${token}"`;
  }
  const token = secret ?? `\${${MCP_TOKEN_ENV}}`;
  return JSON.stringify({
    mcpServers: { [MCP_SERVER_NAME]: { type: 'http', url: MCP_ENDPOINT, headers: { Authorization: `Bearer ${token}` } } },
  }, null, 2);
}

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
