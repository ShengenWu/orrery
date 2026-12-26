# US security segments

Daily adapters may attach an optional `identity_evidence` array to each instrument. Keep the adapter symbol literal (including market and punctuation), and publish a new source generation whenever bars, coverage or assertions change. The engine continues to accept unextended instrument entries.

Each assertion describes one registration source. Use `valid_from` and exclusive `valid_to` in market session dates, and RFC 3339 `known_at` for availability. A date-only disclosure is usable from the next day. The engine checks assertions against the session close. Current directory observations with null validity require an actual `observed_at`. They do not supply historical ownership.

Example of a synthetic asset observation:

```json
{"source":"demo","symbol":"US:XYZ","alpaca_asset_id":"12345678-1234-4123-8123-123456789abc","origin":"alpaca:/v2/assets","observed_at":"2026-12-21T21:35:00Z","known_at":"2026-12-21T21:35:00Z","valid_from":null,"valid_to":null}
```

Use a market-scoped `composite_figi` or provider-scoped `alpaca_asset_id` as a security identifier. A CIK can cover multiple securities. `cik` and `share_class_figi` provide supporting information. A dated rename assertion on the new code uses `event="rename"` and `previous_symbol="US:OLD"`. For known exceptions to the coverage clock use `status="halted"`, `"incomplete"` or `"out_of_scope"` with dates. Do not include account secrets or authenticated URLs.

Optional source settings consumed by the engine:

- `gap_threshold_sessions` defaults to 63. A missing session after the threshold triggers a single close at the last valid price plus normal trading costs. The trade reason is `segment_gap_liquidation`. A confirmed owner change uses `data_end_liquidation`. Inspect `trade.segment` for price date, age, streak, identifier and fee.
- `segment_daily_source` links an intraday panel to a verified daily clock. Choose it only when the sources cover the same market and tickers. Intraday gaps alone are insufficient to count missing sessions.
- `segment_adjusted=true` declares that the provider already confines adjustments to individual segments. Set this only after verifying the adjustment scope. Affected unverified historical columns are limited to browsing.

## Reading segments

Use `qb source segments daily --symbol US:XYZ` or MCP `list_instruments` with `segments=true`. The daily HTTP API supports:

- `GET /api/v2/sources/daily/instruments?q=XYZ&limit=20`
- `GET /api/v2/sources/daily/gaps?symbol=US%3AXYZ&snapshot=...`
- `GET /api/v2/sources/daily/segments/{segment_id}/chart?snapshot=...&timeframe=1d&start=2024-01-02&end=2024-12-31`

Use the returned snapshot and opaque segment ID together. Date filters clip the selected segment. Handle HTTP 409 by refreshing search and asking the caller to select among replacements. A 422 adjustment error identifies inputs that require raw or verifiably adjusted bars. A stale run must not be relabelled with the current ticker owner.

In the DSL, `ref("US:XYZ", close)` follows the literal code as of each observation. `ref_segment("seg_...", close)` restricts lookup to an identified column of the bound panel. Ensure the symbol is part of that panel. Selecting a company after inspecting its history introduces selection bias.

## Boundaries

The daily index is rebuilt through the authorized adapter. A first full search can require a market-wide scan. Single-market identity evidence and calendar inference cannot detect every short reuse. A price gap alone never establishes a change of issuer. A persisted v1 execution replays under its original rules. Historical runs and raw data are not rewritten.
