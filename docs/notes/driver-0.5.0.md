# mssql-tds 0.4.0 → 0.5.0: what changes for sqlh

2026-11-29. Step 1 of the driver upgrade: analysis before any dependency or
implementation changes. The upgrade remains subject to the owner's release
choice and decision 52's external review.

## Sources and method

- The published crates from crates.io: `mssql-tds-0.4.0` (published
  2026-11-07, SHA-256
  `812c3993a5f6d98e14da9d8ab0bf9f9f536e49c18240f34af9bae301e4d35ae8`) and
  `mssql-tds-0.5.0` (published 2026-11-25, not yanked, SHA-256
  `da2868effee59c48ec437410b27617333a1f8500bcfbf97b5500c179475fb883`).
- The upstream comparison named by issue #20:
  [a04e227…6a4b88d](https://github.com/microsoft/mssql-rs/compare/a04e227422f7dd76d2d559cbbe2b4f86e4e14f31...6a4b88d2575aef8e21c21c33f39a0b839a5c4985).
  It spans the whole workspace; this analysis uses the published `mssql-tds`
  crates as the release boundary.
- Upstream `CHANGELOG.md` was checked. It has one `[Unreleased]` section and
  covers the workspace, not a 0.5.0 release entry; it is a cross-check, not
  evidence that any individual item shipped in this crate.
- The two crate archives contain 173 and 174 files. There are 35 changed files,
  one added file (`src/connection/tds_client/tests/request_text.rs`), and no
  removed files. The archive diff was read by file and the sqlh-facing claims
  below were checked against both crate versions and sqlh's current `src/db/`.

Nothing was built, tested, benchmarked, or connected to a server. The downloaded
archives and diff are temporary files outside the repository. In particular,
the executable-size and live-server checks belong to Step 2.

## Summary

- No change was found to the `mssql-tds` API shapes sqlh currently uses in
  `src/db/`; notably `ClientContext::multi_subnet_failover` is already
  `Option<bool>` in 0.4.0, and `CursorColumn::Value { value, variant_base }`
  already has the struct form. `SqlErrorInfo` and `SqlInfoMessage` gain public
  diagnostic fields, but sqlh reads rather than constructs them; the new
  `TokenAcquisitionCancelled` error variant follows existing catch-all error
  mapping. The new `requests_admitted()` counter does not provide the server's
  attention acknowledgement and does not resolve U4. These are source-level
  checks, not a compile; Step 2 must still compile the exact pin and run the
  complete checks.
- **U6 is fixed upstream:** malformed UTF-8 in a SQL value is now decoded with
  U+FFFD rather than panicking (`sql_string.rs` 0.4.0: `SqlString::decode`;
  0.5.0: `SqlString::decode` and `utf8_decode_replaces_invalid_sequences`).
  sqlh calls this path for ordinary text (`src/db/value.rs`, `Value::Text`) and
  for streamed values (`src/db/stream.rs`). Its existing replacement behavior
  for the cut/stream path does not cover ordinary text, so this is a real
  sqlh-relevant fix.
- Other sqlh-visible correctness and robustness fixes include improved
  collation-to-code-page resolution (`datatypes/lcid_encoding.rs`,
  `datatypes/sql_string.rs`), rejection of oversized `sql_variant` scalar
  lengths rather than truncating them to `u8` (`datatypes/decoder.rs`). These
  require targeted sqlh regression tests if the pin changes; corrected
  collation decoding can change output values without changing output syntax.
- The connection race now drops losing TCP attempts synchronously, and DNS
  resolution is asynchronous and inside the connect budget
  (`transport/parallel_connect.rs`, `transport/network_transport.rs`). sqlh
  explicitly sets the driver's MSF option from its own flag
  (`src/db/mod.rs:805-809`): the new driver's default does not silently turn on
  MSF for sqlh; the changed race applies when `-M` is used.
- Most of the large diff adds prepared/RPC execution, parameter serialization,
  stored-procedure diagnostics and test infrastructure. sqlh sends language
  batches and does not call those new RPC APIs. The new
  `complete_failed_statement` procedure-tail look-ahead is opt-in; sqlh does not
  call it. The known U10, U11 and U14 failure conditions and limits remain in
  the 0.5.0 source.
- The normalized `Cargo.toml` files differ only in the package version.
  `Cargo.toml.orig` also adds a benchmark target, not a runtime dependency.
  Dependencies and features are unchanged; in particular, the driver still
  uses `windows-sys` 0.59, so sqlh's direct pin remains aligned. The archive
  size increase is not an executable-size measurement.

## Changed-file inventory

The version-control metadata files `.cargo_vcs_info.json` and `Cargo.toml`,
`Cargo.toml.orig` change only for the published version (plus the new
test-only benchmark target in the latter). `README.md` and
`docs/connection-behavior.md` update upstream usage/policy documentation; no
sqlh documentation contract is changed by those files.

| Published crate paths | What changed and sqlh relevance |
|---|---|
| `src/connection/client_context.rs`, `src/connection/cursor_ops.rs` | Adds a hidden pre-connect preparation helper and cursor/RPC support. sqlh does not call these additions; its assigned context settings must still be checked in the Step 2 compile. |
| `src/connection/tds_client.rs`, `src/connection/tds_client/tests/request_text.rs` | Adds request-text and prepared-batch/RPC support, diagnostics ordering, and opt-in failed-procedure completion. The added test exercises request-text serialization. sqlh's normal language-batch and cursor calls do not use the new RPC entry points; the procedure-tail look-ahead is not called by sqlh. |
| `src/connection/transport/any_transport.rs`, `src/connection/transport/network_transport.rs`, `src/connection/transport/parallel_connect.rs`, `src/connection/transport/tds_transport.rs`, `src/io/token_stream.rs` | Adds a bounded look-ahead for selected procedure-tail tokens and changes how partial packets are retained while waiting. The parallel connection race now uses caller-owned futures and synchronously destroys losing attempts; network DNS resolution is async. These paths need fake-server and `-M` regression coverage in Step 2. |
| `src/connection_provider/tds_connection_provider.rs` | Boxes the connect body before its cancellation wrapper to control stack use and tests cancellation closing the connection. No datasource refusal or `create_client` call shape changes. |
| `src/connection/transport/tls/network_framework_engine.rs`, `src/connection/transport/tls/network_framework_engine/stream.rs` | Changes the macOS Network.framework TLS path only; sqlh's supported Windows target does not compile it. |
| `src/datatypes/decoder.rs` | Checks SQL_VARIANT scalar lengths before narrowing and adjusts large length arithmetic. Directly affects values sqlh can render. The `text`/`ntext`/`image` whole-value allocation ceiling remains 100 MiB. |
| `src/datatypes/lcid_encoding.rs`, `src/datatypes/sql_string.rs` | Resolves additional collation code pages and replaces malformed UTF-8 with U+FFFD. This fixes U6 and can correct text for collations the prior map did not resolve correctly. |
| `src/datatypes/sql_vector.rs`, `src/datatypes/sqltypes.rs`, `src/datatypes/tds_value_serializer.rs`, `src/message/parameters/rpc_parameters.rs`, `src/message/rpc.rs`, `src/message/bulk_load.rs` | Extends SQL_VARIANT and RPC parameter representations, ordered/streamed RPC serialization, and bulk-copy metadata. sqlh does not bind RPC parameters or call the bulk-copy API; its query SQL remains a language batch. |
| `src/error/mod.rs` | Adds provider-cancel error and diagnostic metadata. sqlh does not construct the new diagnostic fields; generic driver-error mapping still needs compile/test verification. |
| `src/handler/handler_factory.rs`, `src/security/crypto/mod.rs`, `src/security/mod.rs`, `src/token/parsers/common.rs`, `src/token/parsers/data_classification_parser.rs`, `src/token/parsers/envchange_parser.rs`, `src/token/parsers/fedauth_parser.rs` | Changes login/token parsing, classification decoding, and helpers used by the expanded RPC/authentication paths. The data-classification parser has a buffered-string fast path; sqlh does not expose classification metadata. Route parsing is stricter, but the client still follows valid server routes, so U8 is not resolved. |
| `src/io/packet_writer.rs`, `src/test_client_support.rs` | Adds packet-buffer rewind/fixed-value serialization support and test-only protocol helpers. The packet writer's existing cancellation and attention behavior has no reported fix for U4 or U5. |

## Re-check of `docs/notes/upstream-issues.md`

U6 is the one listed issue fixed by 0.5.0. The issue remains accurate for sqlh's
current 0.4.0 pin; mark it fixed only if Step 2 adopts 0.5.0. The remaining
entries are still applicable:

| Entry | 0.5.0 source check |
|---|---|
| U1 | `named_pipes.rs` is unchanged; the first remote pipe open remains synchronous. |
| U2 | `row_writer.rs` is unchanged; no decline/skip contract was added for a large value. |
| U3 | `MAX_ALLOC_SIZE` remains 100 MiB and legacy LOB values still lack a streaming cursor path. |
| U4–U5 | No receipt for the server's attention acknowledgement and no bounded withdrawal of a half-sent request were added. The new `requests_admitted()` counter reports client-side admission, not server acknowledgement, so it does not fix U4. |
| U6 | **Fixed in 0.5.0 only**, as described above. |
| U7 | The DNS cache still has no caller opt-out; the new cache verdict rules do not add one. |
| U8 | Routing tokens are validated more strictly, but there is still no option to refuse a valid route. |
| U9, U13 | The SPN canonicalization and lookup remain; sqlh's per-hop provider and its workaround are unchanged. |
| U10–U11 | The 10,000-DONE and 1,000-error limits remain. |
| U12 | The Windows Schannel implementation was not changed; the Windows 10 1809/Server 2019 floor remains. |
| U14 | The driver still reports an error-flagged DONE without an ERROR token as a protocol error. The new procedure-tail API is not sqlh's call path. |
| U15 | LOGIN7 ClientPID remains zero. |

No new candidate issue was established in this source-only pass. The source
changes are not a security review; decision 52's external review remains a
Step 2 gate.

## Findings for the owner

1. **Release placement.** The UTF-8 panic fix addresses the listed U6 defect,
   which is a substantive user-facing fix. Recommend carrying the driver in
   0.2.2 as a patch if the owner accepts U6 as sufficient reason to take the
   upgrade; otherwise defer it to 0.3.0 with the next feature slice. The
   driver-wide additions do not themselves require sqlh to adopt the new APIs.
2. **Scope.** No new runtime dependency or Windows API version change is
   required. Step 2 remains a separately reviewed branch (`driver-0.5.0`), with
   the exact pin, size/bloat measurement against the 3.25 MiB budget, focused
   tests for the value/decoder fixes and connection behavior, `scripts/check.ps1
   -Live` on both servers, then external review before merge. No part of that
   implementation or verification was started here.
