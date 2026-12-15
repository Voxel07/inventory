# MCP image upload: live test findings (2026-12-15)

Tested `request_image_upload` end to end against production (MCP + curl) and against a local native build (`docker-compose.native-local.yml`).

## Findings (by priority)

| # | Priority | Finding | Status |
|---|----------|---------|--------|
| 1 | High | Native image answered **every** `ApiException` with a plain-text `500` instead of its status (404, 400, 409, 415, …), on all REST endpoints, not only uploads. `ApiExceptionMapper.ProblemDetails` is only returned by exception mappers, so it was never registered for reflection and Jackson could not serialize it. Reproduced locally (unknown item → 500). | Fixed: `@RegisterForReflection` on `ProblemDetails`; native build now returns 404/415 with problem JSON |
| 2 | High | Production upload URLs start with `https://i.matzeschneider.de` (frontend nginx → `405 Not Allowed`), so agents cannot upload. The running production backend has no absolute `VITE_API_URL` in its environment, so it falls back to `INVENTORY_PUBLIC_URL`, although `docker-compose.yml` passes it since `836ee64`. | Open (deployment): make sure the production backend container gets `VITE_API_URL=https://api.matzeschneider.de` (check with `printenv` in the container; recreate it after updating the compose file) |
| 3 | Low | Wrapped `Response` entities (vendors, transfers, counts, …) could hit the same reflection gap. Checked vendor creation on the native build: works, because the type is also a direct return type elsewhere. | Checked; no change |
| 4 | Info | Leftovers from the test: one never-uploaded grant (`…-mcp-test-pending.webp`) expires and is purged after 24 h; the test item `88b5b37e-…` is retired. | No action |

## Verified

- [x] Production via `https://api.matzeschneider.de`: upload `200` with receipt `{mediaKey, contentType: image/png, bytes: 79}`; token-less PUT passes the prod auth rule
- [x] Production MCP: attach before upload → `409` with clear message; `create_item` with uploaded key attaches the image; reusing the attached key → `404`
- [x] `curl --fail-with-body` exits non-zero on rejection (seen on the 405 from the frontend host)
- [x] Native build (local): unknown secret `404`, reuse `404`, wrong type `415`, burned grant `404`, unknown item `404`, invalid input `400`
- [x] Startup warning shows when upload URLs point at localhost
- [x] `scripts/check-architecture.py` passes
