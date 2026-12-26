# Classic factor catalog

The engine embeds the catalog at compile time. IDs and library names are case-sensitive. Formulas retain their source notation, including the distinction between Qlib `Max`, Alpha101 `max(x, d)` and GTJA `MAX(A, B)`.

| Library | Published | Catalogued | Supported with qualifying data | Unsupported | Omitted |
| --- | ---: | ---: | ---: | ---: | ---: |
| Alpha101 | 101 | 101 | 78 | 23 | 0 |
| Alpha158 | 158 | 158 | 158 | 0 | 0 |
| Alpha191 | 191 | 160 | 138 | 22 | 31 |

Alpha101 and Alpha191 spell out some window conventions but leave others open. The catalog uses Orrery's cross-sectional ranking and membership rules, sample dispersion, full-window warmup for existing rolling statistics and the explicit earliest-tie mode for extreme dates. Missing operands propagate through pointwise extrema. The SMA transform seeds with the first finite observation and keeps its state across gaps. Daily returns use the ratio of consecutive closes minus one.

Qlib features use the published partial-window convention, linear quantile interpolation, percentile ranks with average ties and one-based extreme indices measured from the beginning of the available window. The extreme-index convention returns the first missing position when the window has a mix of valid and missing inputs, consistent with Qlib's raw-array extremum. The explicit `'qlib'` argument selects the matching window behavior for legacy DSL operators. The `ts_corr` three-argument signature and the two-argument extreme signatures retain their historical behavior.

`adv{d}` expands to `ts_mean(vwap * volume, d)`. The operands yield daily traded value in the price currency. A source-aware lookup marks a VWAP-dependent entry unsupported if native daily VWAP is unavailable. An evaluation rejects observed close-filled or invalid VWAP. Classification, traded value and market cap must come from the bound source or the workspace's supported categorical dataset mapping, as applicable.

The independent reference harness in `qb-factor/tests/classic_equivalence.rs` evaluates the source formulas through `classic_reference.py` on the same synthetic panel as the DSL. Every supported entry is required to have a finite overlap, the same missing mask and maximum absolute error at most `1e-9`. Unresolved source notation and failing candidates are represented by an explicit unsupported reason. The 31 initially ambiguous Alpha191 rows are absent from the catalog.

## Access

| Action | HTTP | CLI under `qb factor classic` | MCP |
| --- | --- | --- | --- |
| List | `GET /api/v1/classic-factors` | `list` | `list_classic_factors` |
| Detail | `GET /api/v1/classic-factors/{library}/{id}` | `show LIBRARY ID` | `get_classic_factor` |
| Try | `POST /api/v1/classic-factors/{library}/{id}/try` | `try LIBRARY ID` | `try_classic_factor` |
| Adopt | `POST /api/v1/classic-factors/{library}/{id}/adopt` | `adopt LIBRARY ID` | `adopt_classic_factor` |

List supports `library`, `source_id`, zero-based `offset` and `limit`. Detail accepts `source_id` for declared field availability. Actual observations are checked during evaluation. A supported entry's `reason` is null. Unsupported entries with a candidate expression expose it for inspection.

Try accepts the regular factor evaluation request. It records an evaluation through the normal trial machinery under the stable ID `classic.<library>.<id>` without adding a workspace factor. MCP uses the agent actor and the regular hypothesis rules. Adopt accepts an empty request and writes the same expression and ID to the workspace. The stored description carries the source citation and original formula. The evaluation history remains associated with the same factor ID and expression hash. The normal factor-registration endpoint reserves catalog IDs.
