# Rust order-return parity

| Priority | Finding | Status |
| --- | --- | --- |
| P1 | Custody write-offs were charged to shelf stock. The ledger now charges custody, and the catalog and order allocation use the shared stock calculation. | Fixed |
| P1 | Missing units could settle an order. Bulk and serialized returns now retain missing custody until recovery or write-off. Order-linked movements preserve the original lot allocations across multiple returns. | Fixed |
| P1 | Serialized orders could neither stage nor reconcile exact assets. Preparation, pickup, return-all, and per-asset reconciliation now use the existing assignment table, which also supplies the visible reservation holder. | Fixed |
| P2 | Order review declined serialized returns and did not share runtime recording. Direct and reviewed returns now use shared reconciliation, including the selected Quarkus behavior for overlapping submissions. | Fixed |
| P2 | CSV returns treated faction asset objects as IDs and reset prior missing totals. Both CSV adapters now construct the correct outcome. | Fixed |
| P3 | ~~Rust advertised MCP list-change notifications that it does not emit.~~ Reverted: Quarkus (quarkus-mcp-server 2.1.0) advertises `listChanged: true` for tools, resources and prompts, so Rust does too (`mcp.initialize` matches). | Reverted |

## Verification

- All 84 return cases matched on fresh PostgreSQL databases. The full comparison had 648 matches, six Rust-only cases, two skipped retry cases and the existing Rust role-preview gap.
- Both backends reduced owned stock from 8 to 7 and checked-out stock from 2 to 1 during a custody write-off. On-hand stock stayed at 6 and available stock stayed at 5. Replaying the command left one order-linked write-off, with issue quantities and no position movement.
- Repeated returns restored each lot's original on-hand balance. Returned damage stayed on the credited lot.
- All 31 Rust tests passed. Rust formatting, Clippy and the architecture check passed.
