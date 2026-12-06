# mssql-tds 0.4.0 → 0.5.0: what changes for sqlh

The upgrade's record (issue #20; decision 105: the driver ships as sqlh 0.2.2). Step 1, the source comparison, was drafted by GitHub Copilot on 2026-11-29 (PR #29) and checked on 2026-12-05 by a separate agent given this note and both crates, not the draft's conclusions; its corrections are folded in and listed in §6. Step 2, the build and the runs, is §7, on the branch `driver-0.5.0`.

## 1. Sources and method

- The published crates: `mssql-tds-0.4.0` (2026-11-07, SHA-256 `812c3993a5f6d98e14da9d8ab0bf9f9f536e49c18240f34af9bae301e4d35ae8`) and `mssql-tds-0.5.0` (2026-11-25, not yanked, SHA-256 `da2868effee59c48ec437410b27617333a1f8500bcfbf97b5500c179475fb883`), the checksums `Cargo.lock` records. The crates are the record of what shipped: upstream's `CHANGELOG.md` keeps one `[Unreleased]` section for the whole workspace, and the compare `a04e227...6a4b88d` covers ODBC, Python and JS too.
- 173 and 174 files: 35 changed, one added (`src/connection/tds_client/tests/request_text.rs`), none removed. The normalized `Cargo.toml` changes only the version; `Cargo.toml.orig` adds a `data_classification` benchmark. Dependencies and features are identical, `windows-sys` still 0.59, so sqlh's own pin stays aligned (AGENTS.md, Stack). `Cargo.lock` changes only the driver's version and checksum.
- Read against sqlh's `src/db/`, the only module that uses the driver.

## 2. What sqlh users gain

Two fixes to what sqlh shows, each reproduced on the published 0.2.1 and checked fixed on 0.5.0.

### 2.1 U6: malformed UTF-8 no longer crashes a run

`SqlString::decode` unwrapped `String::from_utf8` for a UTF-8 collation (`sql_string.rs:375`); 0.5.0 takes `String::from_utf8_lossy` and logs a warning sqlh never prints. SQL Server stores bytes that aren't UTF-8 in such a column as given (`INSERT #t VALUES (0x41FF42)`). sqlh decoded `varchar(max)` with its own cutter (`db::stream`), which replaced them, but a short `varchar` went through `SqlString::to_utf8_string` (`db::value`), so through 0.2.1 reading one ended the run: `-- failed (exit 10): internal error`, the panic's text on stderr (SQL Server 2025, 3 of 3 runs, 2026-12-02). In `sqlh mcp` the same panic would have ended the server: the panic hook (`src/app.rs`, installed before dispatch) writes only to stderr there and exits the process with 10 (read in the source; R80; not tried). A `sql_variant` holding a narrow `char` or `varchar` under a UTF-8 collation took the same path (`ColumnValues::String`, `decoder.rs:3720` in 0.4.0; the R76–R80 review). Now all of them read U+FFFD.

Tests: `db::fake_server::malformed_utf8_in_a_short_varchar_is_replaced_not_a_panic` (panics on 0.4.0, passes on 0.5.0); live `malformed_utf8_in_a_utf8_collation_reads_as_a_replacement_character` (2019 and later; 2016 has no UTF-8 collations and answers error 448).

### 2.2 Collations the old table didn't know read in their own code page

`try_resolve_collation` now resolves the code page from the UTF-8 flag, then the sort ID, then the server's locale map (`collation_code_page`, `lcid_to_code_page`), and falls back to the old `lcid_to_encoding` table only after. 0.4.0 went from the sort ID straight to that table, which lacks sort variants and some locales, so their text was decoded as Windows-1252; the locale map (`lcid_to_code_page`) was already in 0.4.0, unused by the decoder. Where the old table and the map both have an entry they agree (40 shared of 112 and 71), so what changes is what only the map has: 18 LCIDs, by the review's comparison of the tables (R80). Examples: Hungarian_Technical (0x1040E, now 1250), Japanese_Unicode and Japanese_XJIS (0x10411, 0x40411, now 932), Korean_Wansung_Unicode (0x10412, now 949), Chinese stroke and Bopomofo orders (0x20804 now 936; 0x21404, 0x30404 now 950), Azeri_Cyrillic (0x082C, now 1251); the other ten are 0x0442, 0x0443, 0x046D, 0x0480, 0x0485, 0x048C, 0x081A, 0x0827, 0x141A and 0x201A (Turkmen, Uzbek Latin, Bashkir, Serbian Latin and others). The reviewer compared all 69 distinct Windows LCID and code-page pairs with a legacy code page in both owner servers' catalogs: 0.5.0 matched all 69, 0.4.0 differed on 16, and none that 0.4.0 decoded right changed. Code page 1258 is new in the code-page dispatch only: 0.4.0's table already sent Vietnamese (0x042A) to Windows-1258 (`lcid_encoding.rs:228`). `lcid_encoding.rs` itself changes only its docs.

It reaches `varchar(max)` too: `db::stream` decodes through `EncodingType::resolved_encoding()`, which uses `resolve_collation`. Measured with the published 0.2.1 on SQL Server 2025 and 2016 SP3 (2026-12-05): Hungarian_Technical's `ő` (0xF5 in code page 1250) showed as `õ`, short and `max` alike, and Japanese_Unicode's `日本` as `“ú–{`; the 0.5.0 build shows `ő` and `日本` on both. The values change, not the format: no column, type, status line or limit changes (DESIGN.md §5), so it's a fix in a patch release. Test: live `collations_beyond_the_old_lcid_table_read_in_their_own_code_page`.

## 3. Changes on sqlh's paths that don't change its behavior

- **API.** sqlh compiles and passes clippy (both feature sets) unchanged. `SqlErrorInfo` and `SqlInfoMessage` gain `diagnostic_ordinal`, `parameter_set` and `Default`; sqlh reads them (`from_error`, `from_info`) and never builds one. The new `TokenAcquisitionCancelled` variant takes the existing catch-all mapping. `ClientContext::multi_subnet_failover` was already `Option<bool>` and `CursorColumn::Value` already a struct variant in 0.4.0.
- **The `-M` race** (`parallel_connect.rs`): `JoinSet` tasks became `FuturesUnordered` under `catch_unwind`, and losing attempts are dropped synchronously when the race ends. The failure texts sqlh matches are unchanged: `All parallel connection attempts failed ... Last error: {e}` (`port_held`, decision 95) and `Connection timeout: Connection attempt timed out` (`:299`, `:410`). Only a panicking attempt's text changed, which `panic = "abort"` never reaches. The MultiSubnetFailover default is on in both versions; sqlh always sets it from `-M` (owner decision 40). DNS was already resolved by `tokio::net::lookup_host` inside the connect budget in 0.4.0 (`dns_cache.rs` byte-identical).
- **The connect** (`tds_connection_provider.rs`): the body is boxed inside the same `run_until_cancelled`, to bound stack use. The debug events `db::phases` times (`--features timing`) keep their texts and targets.
- **`sql_variant`** (`decoder.rs`): a scalar's length is checked with `u8::try_from` at four sites instead of narrowed, so a bad one is a protocol error (exit 10) instead of a misframed read. No real server sends one. `MAX_ALLOC_SIZE` is still 100 MiB (`:181`, U3).
- **Packets** (`token_stream.rs`, `network_transport.rs`): a pure `measure_buffered_token` and `wanted_token_within` serve only the opt-in procedure-tail look-ahead; `try_get_new_tds_packet` calls the refactored `poll_new_tds_packet` with the same no-op waker, so sqlh's read path is unchanged.
- **The batch's text** (`packet_writer.rs`): the UTF-16 staging is refactored, equivalent; `db::tests::a_batch_reaches_the_server_unit_for_unit_across_packets` (driver-0.4.0.md §3.3) covers it.
- **Smaller:** under `BatchErrorMode::Continue`, which sqlh uses, a statement error resets `last_rows_affected` to -1 (sqlh never reads it); session recovery stops on a cancel (sqlh sets `connect_retry_count = 0`); `next_response_token` is split into `accept_response_token`, same body.
- **Panics:** the U6 `unwrap` and an `assert!` in `get_fixed_length_size` (RPC) are gone; the new `expect`s and `debug_assert!`s are in streamed RPC and test code, none on sqlh's paths. `unimplemented!` for `EncodingType::DelayedSet` is older and still there.

## 4. What sqlh doesn't use

Most of the diff: prepared and RPC execution, parameter serialization (`rpc.rs`, `rpc_parameters.rs`, `tds_value_serializer.rs`, `sqltypes.rs`, `sql_vector.rs`), bulk copy (`bulk_load.rs`), the opt-in `complete_failed_statement` (called only by itself), a hidden `prepare_for_connect` in `client_context.rs`, a test in `cursor_ops.rs`, the data-classification parser's fast path (sqlh never asks for feature 0x09), Federated Authentication helpers, and macOS's Network.framework TLS (`network_framework_engine*`). `envchange_parser.rs` swaps `chunks_exact(2)` for `as_chunks::<2>()`, the same split. sqlh sends language batches and calls none of these.

## 5. docs/notes/upstream-issues.md re-checked

| Entry | 0.5.0 |
|---|---|
| U1 | `named_pipes.rs` byte-identical. |
| U2 | `row_writer.rs` byte-identical. |
| U3 | `MAX_ALLOC_SIZE` 100 MiB (`decoder.rs:181`); no streaming path for `text`, `ntext`, `image`. |
| U4, U5 | Attention, withdrawal and the packet writer's cancellation unchanged. `requests_admitted()` counts requests past `check_and_reconnect`, not acknowledgements. |
| U6 | **Fixed** (§2.1). |
| U7 | `dns_cache.rs` byte-identical. |
| U8 | Routes followed as before; the parser change is the equivalent split above. |
| U9, U13 | `security/spn.rs` and the SSPI code byte-identical; sqlh's per-hop provider stays. |
| U10 | `loop_count > 10000` at `tds_client.rs:6067`, `:6504`. |
| U11 | `MAX_ERRORS_PER_FAILED_STATEMENT = 1_000` (`:75`). |
| U12 | `win_tls/` byte-identical. |
| U14 | `validate_done_error` (`:9190`) and `:3867`, `:10116`: an error-flagged DONE with no ERROR token is still a protocol error outside the new opt-in tail. |
| U15 | `login.rs` byte-identical: ClientPID 0 (`:491`, `:1042`). |
| Debug packet dump | Still there (`packet_writer.rs:605-615`); sqlh's rule, no general logger while the driver runs, stands (AGENTS.md, Driver logging). |

No new issue to raise.

## 6. Corrections to the first draft

The check of Copilot's draft found these wrong or overstated; the sections above are corrected.

1. "DNS resolution is asynchronous and inside the connect budget" as a 0.5.0 change: it was already so in 0.4.0; `network_transport.rs` has no DNS hunk.
2. "Route parsing is stricter" (U8): the change is an equivalent split.
3. U7's "new cache verdict rules": `dns_cache.rs` is byte-identical.
4. `token_stream.rs` "changes how partial packets are retained": it adds a pure function; parking partial packets is older.
5. `decoder.rs` "adjusts large length arithmetic": the one change is the `sql_variant` length check.
6. `client_context.rs` and `cursor_ops.rs` "add cursor/RPC support": a hidden helper and a test.
7. "The new driver's default does not silently turn on MSF": the default didn't change; it is on in both.
8. The collation change was described as improved resolution with no output named; it changes what sqlh shows for the collations in §2.2, `varchar(max)` included, which the draft didn't say. The draft also missed the debug packet dump's re-check (§5), and said sqlh's replacement didn't cover ordinary text while upstream-issues.md implied it did; the draft was right, and U6's entry is corrected.

## 7. Step 2: the build and the runs

On `driver-0.5.0`, 2026-12-05: the exact pin (`=0.5.0`) and lock file, the two regression tests (§2.1, §2.2), and the driver-version notes in `src/db/` comments (each claim re-read in 0.5.0: `datasource_parser.rs`, `win_tls/`, `login.rs` unchanged; the race's texts and the connect's cancellation as in §3).

- **`scripts/check.ps1 -Live` at `6f2b4a8`, on both owner servers, first run each, nothing failed or retried:** `test` (SQL Server 2025) in 356 s, `test2016` (2016 SP3) in 206 s; each 543 unit tests, 132 debug and 125 release process tests, 97 debug and 90 release live tests; the release exe **3,136,512 bytes** of the 3,407,872 budget, ten in-box imports. An earlier pass on 2025, before the collation test and the comments, also passed (630 s).
- **Size against 0.4.0,** both built as `check.ps1` builds them (registry path remapped), `main` at `709a5d0` in a worktree: **3,140,096 → 3,137,024 bytes, 3,072 smaller.** `cargo bloat --release --crates`: `mssql_tds` 931.8 → 933.8 KiB, tokio 132.5 → 125.9 KiB (the race no longer spawns tasks into a `JoinSet`), sqlh 618.6 → 619.1 KiB, std 496.6 → 496.2 KiB.
- **The timing build** (`--features timing`, `--verbose`): every connect step shows on both servers: `connected in 192 ms (tcp 15, prelogin 6, tls 33, login 137)` on 2025, `52 ms (tcp 18, prelogin 4, tls 21, login 7)` on 2016.
- **0.2.1 against 0.5.0 by hand,** the published exe (its SHA-256 checked against the release's sums) and the branch's debug build, on both servers: the outputs in §2.1 and §2.2.
- **Not done:** `-M` against a server with several addresses (none at hand; the fake-server race tests pass), a routed hop, named instances and SQL Browser (AppVeyor's certification covers Browser), `sqlh mcp` with a malformed value on 0.2.1.
