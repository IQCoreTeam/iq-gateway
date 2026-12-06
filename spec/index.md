# IQ Gateway

Formally verified Vibestack specifications for the IQ Gateway architecture (`IQCoreTeam/iq-gateway`), covering how IQ inscriptions, Solana and EVM tables, multi-tier caching, decentralized `.sol.site` hosting, and read-after-write `/notify` ingestion work together safely.

Open Vibestack Studio (`pnpm studio`) to inspect every story, plain-English rule, interactive state machine graph, and Dafny proof across all four subsystems:

- [On-Chain Read and txv1 Verification](./chain/txv1Read.md)
- [Multi-Tier Cache, Single-Flight, 451 Moderation, and WAL-Safe Snapshots](./cache/cacheLifecycle.md)
- [SNS .sol.site Routing, Origin Sandboxing, Manifest v2, and Content Security](./sites/siteRouting.md)
- [Solana and EVM /notify Ingestion and Cursor Integrity](./ingest/notifyAndIndex.md)
