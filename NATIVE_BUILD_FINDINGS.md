# Native build failure (2026-12-14)

`docker build -f backend/Dockerfile.native` failed in `NativeImageBuildStep` after the dependency update.

## Findings (by priority)

| # | Priority | Finding | Status |
|---|----------|---------|--------|
| 1 | High | `McpTokenService` held `private static final SecureRandom`. Quarkus initializes classes at build time, so native-image rejected it (`Detected an instance of Random/SplittableRandom class in the image heap`). Had it been allowed, every native container would have generated MCP token secrets from the same random state. The field arrived with commit `4a92b31` (MCP access tokens); the dependency update did not cause it. | Fixed: field is now a per-bean instance field, created at runtime |
| 2 | Low | No other static `Random`/`SecureRandom`/key generators in `backend/src/main`. | Checked |
| 3 | Low | Local `JAVA_HOME` (Git Bash) points at `java.exe` instead of the JDK folder, so `mvn` won't start there. | Not changed (machine setup); use `JAVA_HOME=D:\CodingStuff\jdk-25.0.4.1` |

## Verification

- [x] Native image builds (`backend/Dockerfile.native`, Mandrel 25.0.5.1, Quarkus 3.40.2)
- [x] `McpAccessTokenTest`, `InventoryMcpAuthenticationTest`: 10/10 pass (throwaway Postgres)
- [x] `scripts/check-architecture.py` passes
