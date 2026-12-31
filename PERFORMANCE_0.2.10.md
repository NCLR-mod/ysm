# 0.2.10: memory regression hotfix

The iPad log ends in allocation failure, including a 192-byte allocation. This confirms process memory exhaustion, not the identity of the allocating mod. YSM 0.2.9 had an idle import path that could hold every model in the catalog at once. The active rendering modules are restored byte-for-byte from 0.2.3. This temporarily disables the added default-animation fallback and experimental retained renderer; model-specific animations and controllers, incremental thumbnails, and the persistent verified decoded-container cache are retained.

Catalog entries start as lightweight metadata. Gameplay keeps only the selected parsed model; the full picker retains at most one additional model until its visible thumbnail completes. Encoded texture pixels are released after successful upload. Cold cache writes no longer overlap full model parsing. Existing 64 MiB source/archive limits now also bound decoded containers and decompression; texture allocations are checked against the existing 2048 px per-axis limit.

18 native unit tests pass. All 22 local fixture rigs produce pixel-identical preview images across the incremental raster path. Actual iPad frame rate, memory residency and crash behavior still need testing.
