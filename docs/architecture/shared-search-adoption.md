# Shared Semantic-Search Adoption

`lean-dup` consumes the standalone `lean-semantic-search` package for neutral semantic feature extraction, stable
feature DTOs, and the storage-neutral retrieval seam. This note records the boundary: what moved to the shared package,
what stays local, and why. The semantic-index storage also moved there for a time, as `lean-semantic-search-store`, and
has since moved back (see [Semantic corpus storage](#semantic-corpus-storage)).

The parent drives the native `lean-dup-worker` executable over JSONL using
[worker protocol v2](worker-protocol.md).

## What moved to `lean-semantic-search`

- **Neutral Lean feature extraction.** Canonical fingerprints (`canonical.expr.v3`) and role features
  (`features.roles.v3`) now come from the shared Lean package
  (`LeanSemanticSearch.{Canonical, RoleFeatures, LeanCompat}`). `lean-dup`'s worker builds a package-owned
  `StatementShape` from each declaration via `LeanCompat.statementOfConstant` and calls the shared
  `Canonical.computeFromStatement` and `RoleFeatures.factsFromStatement`. It obtains the semantic kind from
  `LeanCompat.kindOfConstant`, so instances are classified the same way in both projects. Rust copies the worker's
  module, full name and kind into the contract row and treats the declaration id as opaque.
- **Neutral feature DTOs.** `lean_semantic_search_contract::{Fingerprints, RoleFeature, DeclarationFeatureRow,
  OpaqueFeatureKey}` replace local copies. `OpaqueFeatureKey` is `#[serde(transparent)]` over `String`, so transport is
  wire-compatible.
- **Storage-neutral retrieval primitives.** `lean_semantic_search_retrieval::Corpus` (`document_total` / `fanout` /
  `postings` / `declaration_row`) defines the operations used by the shared ranking tests. The audit calls
  fallible versions of those operations so that a database error stops the audit.

## What intentionally stays in `lean-dup`

Display/hydration metadata (the `declarations` table keyed by `declaration_id`), the probe cache, provenance kind and
evidence-mode resolution, the `mathlib` label and other corpus labels, baselines, review groups, replacement hints,
source-impact analysis, reports, vector search, release diagnostics, the cache-root layout, the cache-key ingredient
computation, and the semantic corpus store. The scored retrieval and the ranking/scorer (`retrieval.rs`, `ranking.rs`,
`scorer`, `pair_features.rs`, `semantic_verification.rs`) stay local: they consume richer per-candidate explanation
(`KeyContribution { kind, role, display, key, score }`) and a numeric score than the shared `retrieve_across` exposes,
so `lean-dup` ranks candidates using the index's own queries.

## Semantic corpus storage

The corpus store holds the opaque-key postings and the feature rows that retrieval reads. It began as the shared
`lean-semantic-search-store` crate. `lean-dup` was that crate's only user, so its 0.8.0 code now lives in
`lean-dup-index` as the private `store` module. The store keys postings and feature rows directly by the opaque, stable
`declaration_id`; it replaced the local `declaration_features`, `fingerprint_postings`, and `role_feature_postings`
tables.

## Why `lean-dup` keeps ranking (not `retrieve_across`)

The shared `retrieve_across` returns `Candidate { declaration_id, rank, explanations: { family, match_count } }` — it
hides keys and scores by design. `lean-dup`'s ranking needs the matched key, the role display, and a numeric score per
contribution. It uses fanout for rarity, postings for candidate ids and stored feature rows for fingerprints
and role features. The store also implements `Corpus` so tests can compare shared retrieval on disk and in memory.

## On-disk split

Each cache entry directory holds two SQLite files, both written by `lean-dup-index`:

| File | Holds | Keyed by |
| --- | --- | --- |
| `index.sqlite` | `declarations` (display/hydration), `probe_cache`, `metadata` | `declaration_id` |
| `corpus.sqlite` (`store` module) | `feature_rows` (anchor reconstruction), `postings` (opaque keys), `metadata` | `declaration_id` |

## corpus_token

`lean-dup`'s existing `IndexCacheKey` (Lake files, source digests, toolchain, include policy, selected roots,
worker/protocol/extract/features/probe versions, label, kind, roots) is serialized and hashed into a `cache_id` today.
That hash names the cache directory and is stored as the opaque `corpus_token` in the corpus. Each time the
index opens the corpus, it compares this token with the hash of the display index's cache key. This catches a
corpus copied from another index even when the schema versions match.

## Schema compatibility

A cache hit requires `lean-dup.index.sqlite.v4`, the exact cache key and a readable corpus with schema
`lean-semantic-search.store.sqlite.v2`. Both versions changed because v1 corpus JSON lacks the module, name
and semantic kind required by semantic-search 0.13.0. Change both versions whenever the stored contract changes.

Local builds replace incompatible pairs. Direct label or path lookup rejects an incompatible index or corpus.
Opening checks for both required tables. Fanout, posting reads and hydration propagate SQL and JSON errors. Display kinds still come from the
declaration table.

## No vocabulary bleed

`lean-dup` does not learn proof-agent vocabulary, and the shared crates do not learn duplicate-audit vocabulary:
provenance kinds, labels, evidence modes, and the probe cache stay in `lean-dup`. The shared crates carry only opaque
keys and feature rows.

## Toolchain and dependency alignment

Both Lake files select the same semantic-search 0.16.0 commit for Lean 4.37.0. Cargo resolves the contract,
retrieval and runtime crates from the same release line. The runtime uses `lean-toolchain` and `lean-rs-abi` 0.19.0.
The parent CLI stays free of `libleanshared`.

## Packaged Lean source boundary

`lean-dup install-worker --source-dir .` builds the development project under `lean/`. Without `--source-dir`,
`lean-dup-capability-source` asks `lean-semantic-search-runtime` to materialize its Lean sources beneath the
worker install directory. It copies the vendored `LeanDup` package to a build directory and generates a Lake file
and manifest pointing to that local runtime package. This build needs no Git checkout or network. Both paths use
the selected Lean toolchain's Lake to produce the same native JSONL executable.
