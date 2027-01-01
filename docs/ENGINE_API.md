# filar Engine API — Guide for External Consumers

filar can be used as a library (not just a TUI app) to embed an SSH-command-
executing AI agent in bots, mobile apps, or other frontends. This document
describes which crates to depend on, how to configure them, and a minimal
working example.

## Crates

| Crate            | Role                                           | Required? |
|------------------|------------------------------------------------|-----------|
| `filar-core`     | Shared types, config, errors, secrets, sessions | Yes       |
| `filar-transport`| `CommandExecutor` (SSH), `SecretSubstitutingExecutor`, `ReadOnlyExecutor` | Yes  |
| `filar-agent`    | `Agent`, `AgentBuilder`, `LlmClient` trait, `OutputPreprocessor` | Yes |

> **Note:** `filar-tui`, `filar-gui`, and `filar-app` are desktop-only and
> should NOT be used as dependencies by external consumers.

## Feature flags

### `filar-transport`

| Feature  | Default | What it enables                                   |
|----------|---------|---------------------------------------------------|
| `local`  | Yes     | `LocalExecutor`, `LocalInteractive` (requires `portable-pty`) |
| `kube`   | Yes     | Read-only `ClusterApi` / `KubeClusterApi` and the pod shell `KubeExecutor` (requires `kube-rs`) |
| `postgres` | Yes   | `PostgresExecutor` — PostgreSQL over an SSH tunnel (requires `tokio-postgres`, `tokio-rustls`, `webpki-roots`) |
| `mysql`  | Yes     | `MysqlExecutor` — MySQL/MariaDB over an SSH tunnel (requires `mysql_async` with rustls on ring) |
| `winrm`  | No      | `WinrmExecutor` for Windows hosts over WinRM/WSMan with PSRP (requires `reqwest`, `sspi`, `quick-xml`) |

Bots and mobile apps that only need SSH should disable default features:

```toml
filar-transport = { git = "https://github.com/devlawey/filar", tag = "engine-v3.8.1", default-features = false }
```

Consumers that need WinRM opt in explicitly:

```toml
filar-transport = { git = "https://github.com/devlawey/filar", tag = "engine-v3.8.1", default-features = false, features = ["winrm"] }
```

Bots and mobile apps that only need SSH should disable default features:

```toml
filar-transport = { git = "https://github.com/devlawey/filar", tag = "engine-v3.8.1", default-features = false }
```

Desktop apps (TUI/GUI) should keep `local` enabled:

```toml
filar-transport = { git = "https://github.com/devlawey/filar", tag = "engine-v3.8.1" }
```

Consumers that need Kubernetes but not a local terminal can enable only `kube`:

```toml
filar-transport = { git = "https://github.com/devlawey/filar", default-features = false, features = ["kube"] }
```

## Read-only Kubernetes API

With the `kube` feature, `KubeClusterApi::connect(&KubeCluster)` implements
`ClusterApi`. It reads pods, events, bounded logs, workloads, rollout history,
nodes, metrics, Services, Endpoints, Ingresses, ConfigMaps, namespaces and
Secret metadata. The public result types do not expose `kube-rs`;
`CommandExecutor` is unchanged. `list_secrets` / `get_secret` read a Secret
from the API but return only `SecretInfo` — keys, sizes, type, metadata and,
for a `kubernetes.io/tls` Secret, the certificate's public details: no type
has a field for a value (#646). Writes are a separate trait,
`ClusterWriteApi` (#638).

The connection always uses the context named by the target, never the
kubeconfig's `current-context`. Lists return at most 500 objects and do not
silently follow continuation tokens. Log calls require both a line and a byte
limit. If a cluster-wide list is denied by namespace-scoped RBAC, reads fall
back only to namespaces explicitly configured on the target. Absent
`metrics.k8s.io` support is reported as `Unsupported`; RBAC, policy and
not-found errors are sanitized so credentials and kubeconfig contents do not
leak. ConfigMap values still require the consumer's output-redaction policy.

## Network devices — `PromptExecutor` (#712)

`PromptExecutor` is a `CommandExecutor` for network gear (switches,
routers) whose CLI is not a POSIX shell. It connects to an `SshTarget`
through the same host-key verification and authentication as
`SshExecutor`, opens a channel **with a PTY** (`vt100`, 511 columns) and an
interactive shell, and finds command boundaries by the device prompt instead
of the marker protocol. It is always compiled (no feature flag).

```rust,ignore
use std::sync::Arc;
use filar_core::{EnvSecretProvider, SshTarget};
use filar_transport::{CommandExecutor, PromptExecutor, PromptProfile, SshTransportConfig};

# async fn example(target: SshTarget) -> filar_core::Result<()> {
let mut profile = PromptProfile::generic();
profile.setup_commands = vec!["terminal length 0".into()];
let exec = PromptExecutor::connect(
    target,
    profile,
    SshTransportConfig::default(),
    Arc::new(EnvSecretProvider::new()),
)
.await?;
let r = exec.run("show version").await?;
assert!(r.exit_code.is_none());
println!("{}\nerrors: {}", r.stdout, r.stderr);
exec.close().await?;
# Ok(()) }
```

- **`PromptProfile`** carries everything vendor-specific: prompt patterns
  (regex, matched against the last unterminated line), pager patterns
  (`--More--`, `(END)`) with the continue/quit answers, setup commands run
  once per session (turning the pager off — never a change to the stored
  configuration), error-line patterns, the interrupt sequence and the line
  ending. `PromptProfile::generic()` fits most CLIs; `validate()` reports an
  empty prompt list or an invalid regex by kind and position. Vendor profiles
  build on this type; the agent never sees vendor specifics.
- **Output.** The echoed command line (the command alone, or after a
  reprinted prompt) and the final prompt are removed; escape sequences, `\r`
  and backspace erasure are cleaned; pager markers are cut out (text before
  them on the line is kept) and answered. `exit_code` is always `None` and
  `cwd` is `None`; lines matching the profile's error patterns are copied to
  `stderr`. A prompt-shaped last line ends a command only after a short
  quiet period (50 ms for the last confirmed prompt, 300 ms for a new one,
  such as a mode change) with no output queued behind it, and a new prompt
  must carry the host name of the last confirmed one and the same prompt
  character, or switch between `>` and `#` (`R1(config)#` after `R1#`), so an output fragment like `50%` does not end a command however
  long the device pauses. A command that renames the host therefore ends in
  a timeout once; the next session learns the new prompt. Known limit
  without markers: an output line that begins with the exact current prompt
  and pauses more than 50 ms right after it can still end a command early. `run_streaming` yields completed lines as they arrive (never
  dropped for a slow reader), then the error lines as `Stderr`, then
  `Exit(None)`; a failure is reported as `Stderr` before `Exit(None)`.
- **Setup.** The server must accept the PTY and shell requests; a refusal is
  reported as such. A setup command whose output matches an error pattern
  fails the connect.
- **Cancel and timeouts.** `cancel()` takes no lock: it cancels every
  command requested before it — running, queued, or just returned by
  `run_streaming` (not sent at all if the cancel comes before it is queued
  for the device, interrupted otherwise) — and never one requested later. The running command sends the profile's interrupt
  (Ctrl-C), or the pager's quit key when it sits at an answered pager,
  waits briefly for the prompt and returns its partial output; waiting for
  room to queue the command or a pager reply gives way to the cancel too
  (a command not yet queued is not sent at all). On `command_timeout` the
  command is interrupted the same way and fails. After any interrupt the
  session is closed and the next command reconnects: a prompt that predates
  the interrupt cannot be told from the one it causes. An unrepresentable
  `command_timeout` is a configuration error.
- **Buffering.** At most 8 MiB (and 65,536 chunks) of device output is
  queued unread, before and after the shell starts; empty chunks are
  dropped; a stalled `run_streaming` reader gets the same cap, and is told
  at the end how many lines were not delivered; output
  printed while idle beyond that is dropped, and a command whose output
  overflowed fails (and closes the session) instead of returning it
  incomplete. Stale output before a command is drained within bounds; a
  device that never stops printing fails the command before it is sent.
- **Reconnects.** A link found dead before the command is written is
  reconnected and the command retried once (`auto_reconnect`, streaming
  included); a link lost after the command was written is reported as an
  unknown outcome and never retried. `close()` waits for a reconnect in
  progress.
- **Zero-install.** Nothing is written to the device: no markers, no files,
  no scripts.
- **Read-only catalog (#716).** `ReadOnlyExecutor::network(inner, vendor)`
  (`ReadOnlyCatalog::Network(NetVendor)`, `check_read_only_net`) lets
  through only reading commands, per vendor: Cisco `show`/`sh`, `ping`,
  `traceroute`, `more`, `dir` with read-only `|` filters (no `redirect`,
  `tee`, `append`, no NX-OS `>`); Junos `show`, `ping`, `traceroute`,
  `file show|list` with read-only filters (no `| save`); RouterOS commands
  whose verb is `print` or `export` (no `file=`), `/ping`, `/tool
  traceroute`, with no changing verb and no scripting. One command per call,
  printable ASCII only. Like the other catalogs it is compiled in.
- **Agent mode (#716).** `AgentBuilder::net_mode(info, vendor)` gives the
  agent the network-device system prompt (vendor CLI, not POSIX; the CLI
  mode persists between calls; a cancel or timeout reconnects; no exit
  code; one command per call; per-vendor rules — Cisco running-config and
  saving, Junos candidate config with `show | compare` and `commit
  confirmed`, RouterOS immediate changes and safe mode; `enable` only by the
  user) and the arbiter / risk context `network device CLI over SSH, not a
  shell (<info>)`. `$FILAR_SECRET_N` substitution is off on this target (it
  would send the shell assignment, secret included, to the CLI), and
  `read_file`, `list_dir` and background jobs are neither offered nor run.
  The prompt is snapshotted in `eval/prompts/net-system.txt`.
- **Vendor profiles (#714).** `PromptProfile::for_vendor(NetVendor)` returns
  the built-in profile for Cisco IOS / IOS-XE (`cisco-ios`, `cisco-iosxe`),
  NX-OS (`cisco-nxos`), Juniper Junos (`juniper-junos`) and MikroTik
  RouterOS (`mikrotik-routeros`, #715). `PromptProfile::for_target(&NetTarget)`
  applies the target's `prompt_regex` override. Profiles are data: besides prompts,
  pagers, setup and error patterns they carry `strip_patterns` (output noise
  such as Junos `{master:0}`), `destructive_patterns`
  (`PromptProfile::is_destructive` / `PromptExecutor::is_destructive`:
  Junos `commit`, Cisco `write memory`, `copy … startup-config`, `reload`),
  `enable: Option<EnableSpec>` and `config_model: ConfigModel` (`Running`,
  `Candidate { enter, compare, commit, discard, leave }` for Junos, or
  `SafeMode { toggle }` for RouterOS). `login_suffix` is appended to the SSH
  user by `PromptExecutor::connect` (RouterOS `+ct511w4098h` turns colours,
  terminal detection and paging off — RouterOS has no pager command).
  `identify: Option<IdentifySpec>` names a read-only command and two
  capture patterns; `PromptExecutor::identify()` runs it and returns a
  `DeviceInfo { model, version }` for the status bar (RouterOS:
  `/system resource print` → `board-name`, `version`).
- **Privileged mode.** `PromptExecutor::enable(secrets, secret_name)` is the
  only way into Cisco privileged mode and is meant for an explicit user
  action: it resolves the secret through the `SecretProvider` (off the async
  runtime), answers the `Password:` prompt, checks the privileged prompt
  and reports the device's own message (`% Access denied`) on failure. The
  secret is zeroized after use and never appears in logs, errors or output.
  `is_privileged()` reports the mode; a reconnect starts unprivileged.
  Profiles without privileged mode (NX-OS, Junos) refuse `enable` without
  sending anything.

## SSH tunnel — `SshTunnel` (#719)

`SshExecutor::open_tunnel(host, port, timeout)` opens a `direct-tcpip`
channel (RFC 4254 §7.2, what `ssh -L` uses) on the executor's existing
connection: sshd connects to `host:port` as seen from the SSH server and the
bytes travel inside the tab's SSH connection. Host key and authentication are
the tab's; nothing is installed or started on the remote side.

```rust
use filar_transport::{SshExecutor, DEFAULT_TUNNEL_OPEN_TIMEOUT};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

let mut tunnel = exec.open_tunnel("db.internal", 5432, DEFAULT_TUNNEL_OPEN_TIMEOUT).await?;
tunnel.write_all(b"...").await?;      // SshTunnel: AsyncRead + AsyncWrite
tunnel.close().await?;                // EOF, then the channel closes
```

- **Form.** An in-process stream, not a local listener: no port is opened on
  the user's machine, so nothing else can reach the tunnel and there is no
  listener to leak.
- **Lifecycle.** Dropping `SshTunnel` closes the channel; `close()` sends EOF
  first. Closing the executor closes every tunnel on it. An executor
  reconnect disconnects the old connection, so its tunnels close too — open
  a new one.
- **Timeout and cancel.** One deadline, `timeout`
  (`DEFAULT_TUNNEL_OPEN_TIMEOUT`, 15 s), covers taking the session and
  sshd's answer (sshd answers only after its own TCP connect). The request
  runs in its own task: no executor or session lock is held while sshd
  connects, so neither `cancel()` nor a reconnect waits on a tunnel being
  opened. If sshd accepts after the caller has gone (timeout, dropped
  future), the late channel is closed at once.
- **Validation.** `validate_tunnel_target` refuses an empty host, whitespace
  or control characters, a host over 253 bytes and port `0` before anything
  is sent.
- Errors name the target (`host:port`) and never a credential.

## PostgreSQL — `PostgresExecutor` (#720)

With the `postgres` feature (default), `PostgresExecutor` is a
`CommandExecutor` whose command is SQL. The client is tokio-postgres in this
process, speaking the wire protocol over a `DbStreamOpener` — normally
`SshTunnelOpener`, a `direct-tcpip` tunnel on the tab's `SshExecutor`. No
`psql` on the SSH host or on the user's machine.

```rust
use std::sync::Arc;
use filar_transport::{PostgresExecutor, PostgresOptions, SshTunnelOpener, CommandExecutor,
    DEFAULT_TUNNEL_OPEN_TIMEOUT};

let opener = SshTunnelOpener::new(ssh_exec.clone(), "db.internal", 5432, DEFAULT_TUNNEL_OPEN_TIMEOUT);
let mut opts = PostgresOptions::new("db.internal", "app", "reader");
opts.password_secret = Some("PG_APP_PASSWORD".into()); // looked up in the SecretProvider
let pg = PostgresExecutor::connect(opts, Arc::new(opener), secrets).await?;
let result = pg.run("SELECT id, name FROM users LIMIT 10").await?;
```

- **Result.** `stdout` is a psql-style text table with `(N rows)`; `NULL` is
  shown as `NULL`, control characters escaped; a column is padded to at
  most 64 characters. A query that returns columns gives a table even with
  no rows (`(0 rows)`); a statement without result columns (`INSERT`,
  `SET`, …) gives `OK (N rows affected)`. Server errors (`ERROR 42703: …`,
  with `DETAIL`/`HINT`) and notices go to `stderr`; `exit_code` is `0` or
  `1`. `Err` when the connection fails, and when a query outlives its time
  budget (below) — then the connection is closed, but the statement may
  still have run on the server.
- **Read-only by default** (`PostgresOptions::read_only`). Each query is one
  statement — enforced by preparing it first, the server refuses to prepare
  several — inside its own `BEGIN TRANSACTION READ ONLY` … `ROLLBACK`; the
  session also sets `default_transaction_read_only`. The server rejects
  writes (SQLSTATE 25006); nothing depends on parsing SQL here. With
  `read_only = false` the query runs as given (several statements allowed);
  gating writes is the SQL gate's job (#722).
- **Limits** (`DbLimits`): `max_rows` 1000 and `max_bytes` 1 MiB of
  (escaped) cell text across all result sets of a query; `statement_timeout`
  30 s, set on the session. The whole query — transaction start, statement,
  cleanup — has a client budget of `statement_timeout` + 5 s; past it the
  client sends a cancel request, closes the connection and returns `Err`.
  Past a row or byte limit the output is cut with a note. Read-only: the
  client stops reading and cancels the rest. Write mode: the rest is read
  and discarded, so success is reported only once the whole batch finished.
- **Cancel.** `cancel()` sends PostgreSQL's cancel request over a fresh
  stream from the opener; it takes no lock held by `run()`. A sent request
  is not proof the query stopped. A connection that got a cancel request is
  retired after the query, so a late request cannot hit the next query.
- **Startup** (TLS, authentication, session setup) is bounded by 30 s after
  the tunnel opens.
- **TLS** (`DbTlsMode`): `VerifyFull { ca_file }` by default — certificate
  checked against `PostgresOptions::host` and the public web roots plus an
  optional PEM bundle for a private CA. `Disable` must be chosen explicitly.
- **Secrets.** The password only from the `SecretProvider` under
  `password_secret` (looked up off the async runtime, zeroized after use);
  never logged, never in an error or `Debug`.
- **Reconnect.** A closed connection — or one left mid-query by a dropped
  `run` future — is re-opened before the next query, before anything of it
  is sent; a connection that broke mid-query is dropped and the error
  returned, without a retry. The SSH connection under the tunnel is not
  re-dialled here: while it is down, opening fails.

## MySQL / MariaDB — `MysqlExecutor` (#721)

With the `mysql` feature (default), `MysqlExecutor` is the MySQL/MariaDB
counterpart of `PostgresExecutor`: same `DbStreamOpener`, `DbLimits`,
`DbTlsMode`, result format and security rules. The client is `mysql_async`
in this process; no `mysql` CLI anywhere.

```rust
let opener = SshTunnelOpener::new(ssh_exec.clone(), "mysql.internal", 3306, DEFAULT_TUNNEL_OPEN_TIMEOUT);
let mut opts = MysqlOptions::new("mysql.internal", Some("app"), "reader");
opts.password_secret = Some("MYSQL_APP_PASSWORD".into());
let db = MysqlExecutor::connect(opts, Arc::new(opener), secrets).await?;
let result = db.run("SELECT id, name FROM users LIMIT 10").await?;
```

- **Transport: one-shot local bridge.** `mysql_async` dials a TCP address
  itself, so each connection opens a tunnel first and exposes it on a
  `127.0.0.1` listener with an ephemeral port that accepts exactly one
  connection and closes right after it (or after 30 s with none). TLS is
  verified against `MysqlOptions::host`, not `127.0.0.1`
  (`tls_hostname_override`); `prefer_socket` is off, so the client never
  switches to the server's unix socket. Residual risk: in the instant
  between bind and connect, another local process could take (or take and
  re-bind) the port and pose as the server. With verify-full TLS (the
  default) it cannot present the database's certificate and no credential
  is sent. With `DbTlsMode::Disable` it can: under `caching_sha2_password`
  the client encrypts the password with the impostor's key (password
  exposed), under `mysql_native_password` it sends a crackable scramble. Use
  TLS off with a password only where no untrusted local process runs.
- **Read-only by default**: `SET SESSION TRANSACTION READ ONLY`, and each
  query is one statement (checked by preparing it; the server refuses to
  prepare several) inside `START TRANSACTION READ ONLY` … `ROLLBACK`. Writes
  are rejected by the server (1792 / 25006). A statement the server cannot
  prepare (1295, e.g. `LOCK TABLES`) is refused in read-only mode.
- **Timeouts.** MySQL: `max_execution_time` (ms, applies to SELECT);
  MariaDB: `max_statement_time` (s) — told apart by `SELECT VERSION()`. The
  client budget (statement timeout + 5 s, validated at connect) covers the
  whole query; past it the client tries `KILL QUERY` (best effort — the
  second connection may fail), closes the connection and returns `Err`; the
  statement may still have run.
- **Limits and cancel** as for PostgreSQL; the cancel is `KILL QUERY <id>`
  on a second connection (same credentials, own bridge and tunnel), aimed at
  the connection of the query that was running when `cancel()` was called;
  that connection is retired after the query. A read-only result cut at a
  limit is returned as is and its connection retired (the killed rest is
  not drained).
- **Secrets.** Password only from the `SecretProvider` under
  `password_secret`; passed to `mysql_async` for the handshake, never
  logged, never in an error or `Debug`.

## SQL gate — `classify_sql` (#722)

A write to a database is a change of the target, so database queries go
through their own confirmation gate. `filar_agent::sql_gate` parses the
query with `sqlparser` in the target engine's dialect
(`filar_core::DbEngine::{Postgres, Mysql}`) — no word matching:

```rust
use filar_agent::{classify_sql, SqlClass, SqlTarget};
use filar_core::DbEngine;

let v = classify_sql(DbEngine::Postgres, "DELETE FROM users");
assert_eq!(v.class, SqlClass::Destructive);           // DELETE without WHERE
assert_eq!(v.reasons[0], "DELETE без WHERE");
let decision = v.decision(CommandConfirmMode::Never); // NeedsConfirmation
```

- **Classes.** `Read`: `SELECT` (CTEs, set operations), `SHOW`, `DESCRIBE`,
  `EXPLAIN` without `ANALYZE`. `Write`: everything else, transaction control,
  `SET` and anything not parsed. `Destructive`: `DELETE`/`UPDATE` without
  `WHERE`, `DROP …`, `TRUNCATE`, `ALTER … DROP …`. Several statements take
  the most dangerous class.
- **Fail closed.** Unparsable or empty text, a query over `MAX_SQL_CHARS`, a
  data-modifying CTE, `SELECT … INTO`, `SELECT … FOR UPDATE`, `EXPLAIN
  ANALYZE` of a write, a variable assignment (`@x := 1`), a MariaDB
  executable comment (`/*M! … */`) and any function call that may not reach
  a side-effect-free built-in count as a write. PostgreSQL resolves
  unqualified names through `search_path` and overloads, so there only
  `pg_catalog.<f>(…)` for `f` in `PG_READ_ONLY_FUNCTIONS` is a read (plus
  `coalesce`/`nullif`/`greatest`/`least` and `CURRENT_DATE`-style keywords);
  quoted names keep their case. On MySQL/MariaDB built-ins win over stored
  functions, so unqualified `MYSQL_READ_ONLY_FUNCTIONS` are reads (not
  `LAST_INSERT_ID(expr)`); quoted or qualified names are writes.
- **Decision.** `SqlVerdict::decision(mode)`: a read follows the mode
  (auto-approved in `allowlist` and `never`); a write and a destructive query
  are put to the user in **every** mode.
- **Agent.** `AgentBuilder::sql_target(SqlTarget { engine, database, info,
  tags })` makes `run_command` go through the gate instead of the shell
  checks; the proposal's `destructive` flag is the gate's; right after
  `CommandProposed` the agent emits `AgentEvent::SqlClassified { proposal_id,
  class, trace }` («SQL-гейт: <класс> (<причины>) — <цель>») for the feed,
  the session export and the audit journal. `ArbiterContext` gained
  `database: Option<SqlTarget>`, so the arbiter and the risk scorer are told
  engine, database and tags. On such a target `$FILAR_SECRET_N`
  substitution, `read_file`, `list_dir` and background jobs are off. The
  system prompt is not changed by `sql_target`.
- **DBA mode (#724).** `AgentBuilder::db_mode(SqlTarget)` = the DBA system
  prompt for the engine (read-only first, `EXPLAIN` before heavy queries,
  `LIMIT`, `pg_catalog.`-qualified functions on PostgreSQL, one statement
  per call, no shell) + `sql_target`. `sql_gate::leaves_transaction_open(engine,
  sql)` tells a query that would leave `BEGIN` open; a front end should
  refuse it, since each call stands alone. `filar_core::is_read_only_db_target`
  applies read-only host groups to a database. The filar TUI runs reads on a
  read-only connection and confirmed writes on a separate writable one
  (`filar_tui::db_exec::DbRoutingExecutor`).
- **Upgrading.** `ArbiterContext` literals need `database: None`; exhaustive
  matches on `AgentEvent` need a `SqlClassified` arm; `Session` literals need
  `db` (#724). `CommandExecutor` and `LlmClient` are unchanged.

## WinRM — `WinrmExecutor` (#708)

With the `winrm` feature, `WinrmExecutor` is another `CommandExecutor` for
`WinrmTarget`s from `filar-core` (#707): a persistent WSMan shell seeded with
a PowerShell runspace pool through the Create `creationXml` ([MS-PSRP], wire
formats aligned with pypsrp 0.9.1); each `run` starts a pipeline as a WSMan
Command whose Arguments carry the first PSRP fragment, with the remaining
fragments following over WSMan Send. The trait is unchanged — the agent never
learns about WinRM specifics.

```rust,ignore
use std::sync::Arc;
use filar_core::{EnvSecretProvider, WinrmAuth, WinrmTarget};
use filar_transport::{CommandExecutor, WinrmExecutor};

# async fn example(target: WinrmTarget) -> filar_core::Result<()> {
let exec = WinrmExecutor::new(target, Arc::new(EnvSecretProvider::new()))?;
let r = exec.run("Get-Item .").await?;
println!("exit {:?}\n{}\n{}", r.exit_code, r.stdout, r.stderr);
exec.close().await?; // deletes the persistent shell
# Ok(()) }
```

- **Authentication.** NTLM and Kerberos use SSPI with sealed messages
  ([MS-WSMV] 3.1.4.5) and work over plain HTTP; the package list is pinned
  per scheme, so Kerberos never silently falls back to NTLM. Basic is HTTPS-
  only (double-checked here even though `WinrmTarget::validate` already
  enforces it). The password comes only from the configured
  `WinrmPasswordSource`; internal copies are zeroized and never appear in
  URLs, logs or error strings.
- **TLS.** Certificate chain and hostname verification are always on;
  `ca_file` only adds a private root. There is no insecure-TLS switch, and a
  downgraded unencrypted response after a sealed session is rejected.
- **Lifecycle.** One shell per executor; `close()` deletes it. A connection
  loss before a command is dispatched triggers exactly one reconnect with a
  log event; after dispatch the outcome is reported as indeterminate, never
  retried, and the session is retired (its shell deleted best-effort; the
  next command opens a new one). `cancel()` returns at once: during dispatch
  the cancel is parked and acted on as soon as the command id is known,
  otherwise a WSMan Signal is sent in the background. On sealed
  (NTLM/Kerberos) sessions the Signal waits for the in-flight Receive, whose
  server-side wait is capped at 20 s, so its response is decrypted in
  sequence. The next command on the session waits until that Signal is
  confirmed; if it fails, the session is retired. Dropping a running
  future retires the session: once the command id is known the command is
  signalled first and the shell deleted after; during dispatch (no id yet)
  only the shell is deleted, which stops whatever was started. A streaming
  run is registered before its receiver is returned, delivery to a
  consumer that stops draining is bounded by the command deadline, and the
  executor is free again before the final `Exit` event is delivered.
  `set_cwd` during a run takes precedence over the cwd that run reports.
- **Output.** stdout/stderr and the exit code are captured from PSRP
  messages; a PowerShell invocation wrapper emits a unique-marker status
  record carrying success, exit code and the filesystem cwd, which is
  stripped from stdout and drives `current_cwd`/`CommandResult::cwd` like the
  local executor.
- **Testing.** Unit and mock-server tests (a self-signed TLS WSMan endpoint)
  run in `cargo test -p filar-transport --features winrm`; the real-Windows
  roundtrip is a manually-run ignored test (see
  `winrm::mock_tests::real_windows_winrm_roundtrip`).

## Pod shell — `KubeExecutor` (#563)

With the `kube` feature, `KubeExecutor` is another `CommandExecutor`: a
persistent shell inside a pod's container, reached through the API `exec`
subresource. The trait is unchanged; everything that works on an SSH
executor (`run`, `cancel`, `set_cwd`, `current_cwd`) works here.

```rust,ignore
use filar_core::{KubeCluster, PodRef};
use filar_transport::{CommandExecutor, KubeExecutor};

# async fn example(cluster: KubeCluster) -> filar_core::Result<()> {
let target = PodRef::by_selector(&cluster.name, "shop", "app=web", Some("main"));
let exec = KubeExecutor::connect(&cluster, &target).await?;
let r = exec.run("cd /tmp && df -h .").await?;
println!("{} — {}", exec.describe(), r.stdout);
# Ok(()) }
```

- **Target.** `PodRef { cluster, namespace, pod, container }` (in
  `filar-core`): `pod` is `PodSelector::Name` or `PodSelector::Labels`. A
  selector picks the first `Running` + `Ready` pod by name. With no
  container, the only container is used, else the
  `kubectl.kubernetes.io/default-container` annotation; otherwise the error
  lists the containers. `KubeCluster::describe_pod` gives the agent-facing line.
- **Shell.** One `exec` of `/bin/sh` (`KubeExecConfig::shell`) with stdin and
  no TTY, driven by the same marker protocol as SSH, so `cd` and `export`
  persist. A container without the shell fails with a message pointing to an
  ephemeral debug container.
- **Cancel.** A second `exec` signals the shell's children (POSIX `ps`, `awk`,
  `kill`). If that cannot be confirmed the stream is torn down and a new shell
  opened; `cancel` then returns `SHELL_RECREATED_MESSAGE` (cd and variables
  are reset) — it never silently fails.
- **Reconnect.** A stream that closed **before** a command was sent is
  reopened once (`KubeExecConfig::auto_reconnect`). With a selector, a
  vanished pod is replaced by another ready one; the executor emits
  `KubeExecEvent::PodChanged` (`subscribe()`) and `take_pod_change()` returns
  the pair. A command that may have started is never retried.
- **Limits.** `pod_limits()` returns `PodLimits` read from the already-fetched
  pod spec: memory/CPU limits and requests of the container, effective
  `runAsUser` / `runAsNonRoot`, `readOnlyRootFilesystem`, dropped
  capabilities. Nothing is run or measured in the container to obtain them.
  `KubeExecEvent::Connected` carries them on every **re**connect; the first
  one is sent inside `connect()`, before any `subscribe()` can exist, so read
  `pod()`, `container()` and `pod_limits()` right after `connect()`.
- **Denials.** A 403 from RBAC names the verb and resource
  (`нет права create на pods/exec в namespace shop (контекст prod-eu)`); one
  from an admission policy shows the policy's text
  (`отказала политика допуска: …`). A denial is never worked around. Because
  kube-rs drops the API's status text when it refuses the WebSocket upgrade,
  a refused exec is repeated once as a plain, non-upgrading `POST` to read
  that text; the API authorizes and admits it the same way and then refuses
  to upgrade, so nothing runs — but the probe can appear in API audit logs and
  admission webhooks.
  Errors carry the context and namespace, never credentials.
- **No Kubernetes resource is created or modified** by the executor, and it
  never creates ephemeral containers. Commands sent to the shell can, of
  course, change the container's files and processes — as over SSH, that is
  what the confirmation gate is for.

The exec stream uses a client without read/write timeouts (an idle shell is
normal); API reads keep the cluster's `request_timeout_secs`.

## Kubernetes output redaction

`filar_agent::KubeToolOutput::redact_for_model` is the boundary between
Kubernetes tool output and model messages, session history or exports. Structured
objects lose `metadata.managedFields` and the last-applied-configuration
annotation, and ordinary strings also pass through known-secret redaction.
Literal environment values become `«скрыто»`; `valueFrom` and `envFrom` retain
only source references. Container commands and arguments mask inline and
separate values of secret-like `--` flags and sensitive `IDENT=value`
assignments, plus URL userinfo (with or without a colon). ConfigMap keys stay
visible, while secret-like keys, sensitive assignments in multiline YAML,
`.properties` and `.env` values, credentials in embedded JSON,
credential-bearing URLs, high-entropy values and values of at least 256
characters are hidden. Binary ConfigMap payloads are always hidden.

Log output first uses `filar_core::redact_secrets`, then masks bearer tokens and
URL userinfo. `KubeCluster::reveal_configmaps` (`namespace/name`) and
`KubeCluster::reveal_env` (`namespace/pod/VARIABLE`, Pod objects only) are
narrow, explicit exceptions; revealed values carry the visible
`«раскрыто настройкой»` marker. No exception reveals Kubernetes Secret values.

`From<ConfigMapInfo>` and `From<PodLogs>` adapt the corresponding `ClusterApi`
results to this boundary. The transport remains independent of the agent's
`SecretProvider`. Embedders that construct their own model messages from
`ClusterApi` results must apply this boundary rather than serializing raw
objects or logs directly.

## Read-only Kubernetes agent tools

`filar_agent::kube_tool_definitions(mode)` returns the six cluster-tab tools:
`k8s_get`, `k8s_describe`, `k8s_logs`, `k8s_events`, `k8s_top` and
`k8s_rollout_history`. They accept only the fixed resource list exposed by
`KubeResourceKind`; its Secret kind shows metadata only, and mutation goes
through the separate write tools (`kube_write_tool_definitions`). Parse a model
call with `parse_kube_tool_call`, apply `kube_call_confirmation_decision`
(call, mode, cluster, tag policies) and show
`KubeToolCall::confirmation_context` when approval is required, then pass the
validated call to `KubeToolExecutor::execute`. `kube_call_confirmation_decision`
asks for `pod_http_get` outside the diagnostic paths
(`pod_http::is_diagnostic_path`) in every mode (#643); the older
`kube_confirmation_decision(mode, cluster, policies)` does not see the call and
would let such a request through in `allowlist`/`never` — an embedder that
offers `pod_http_get` migrates to the new function.

The executor is a separate engine boundary from the SSH `Agent` and does not
change `CommandExecutor` or `LlmClient`. It renders list-like results through
`PreprocessedOutput`, limits tables to 100 rows and model output to 10,000
characters, and adds explicit truncation markers. Logs accept at most 500 lines
and 1 MiB per call. Every object, event, ConfigMap and log passes through
`KubeToolOutput::redact_for_model` before the returned `KubeToolResult` can be
added to model history. Missing metrics support is reported as
`metrics-server не установлен`.

`build_kube_system_prompt` describes this read-only tool surface, including
previous-container logs after restarts and resource limits for OOMKilled
analysis. `AgentBuilder::arbiter_kube_context` and
`arbiter::KubernetesArbiterTarget` provide the same cluster, namespace and tags
to arbiter and `RiskInput` target descriptions. `ContainerInfo` also exposes
resource requests and limits for pod diagnostics.

For a shell inside a pod (`KubeExecutor`, #563), `AgentBuilder::kube_pod_mode`
takes an `arbiter::KubePodTarget` (cluster, context, namespace, pod, container,
tags and `PodLimits` from `KubeExecutor::pod_limits`). It sets the pod system
prompt — the container is ephemeral, packages are not installed, `kubectl` is
probably absent, the shell persists, the known limits as facts and the rule
that the agent's processes share the container's memory limit with the
application — and the arbiter/`RiskInput` target
`Kubernetes pod <ns>/<pod> (container <c>, cluster <name>, tags: …); limits: non-root, read-only fs, memory limit 512Mi`
(unknown limits are left out). The confirmation gate is unchanged.

## Cargo.toml example

```toml
[dependencies]
filar-core      = { git = "https://github.com/devlawey/filar", tag = "engine-v3.8.1" }
filar-transport = { git = "https://github.com/devlawey/filar", tag = "engine-v3.8.1", default-features = false }
filar-agent     = { git = "https://github.com/devlawey/filar", tag = "engine-v3.8.1" }

tokio       = { version = "1", features = ["full"] }
async-trait = "0.1"
```

## Minimal example: build an agent and receive events

```rust,no_run
use std::sync::Arc;
use std::time::Duration;

use filar_agent::{AgentBuilder, AgentEvent, ChatMessage, EventSink};
use filar_core::{SshTarget, SshAuth, HostKeyPolicy, SecretProvider, StaticSecretProvider};
use filar_transport::SshExecutor;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 1. Configure the SSH target.
    let target = SshTarget {
        name: "my-server".into(),
        host: "10.0.0.1".into(),
        port: 22,
        user: "admin".into(),
        auth: SshAuth::Password { password: Some("secret".into()) },
        host_key_policy: HostKeyPolicy::Tofu,
    };

    // 2. Connect via SSH.
    let executor = Arc::new(SshExecutor::connect(&target).await?);

    // 3. Provide an API key via SecretProvider.
    let secrets = Arc::new(StaticSecretProvider::new());
    secrets.insert("FILAR_LLM_API_KEY", "your-api-key");

    // 4. Create a simple event sink that prints events.
    struct PrintSink;
    #[async_trait::async_trait]
    impl EventSink for PrintSink {
        async fn emit(&self, event: AgentEvent) {
            println!("{event:?}");
        }
    }

    // 5. Build the agent. `OpenAiCompatClient` speaks the OpenAI-compatible
    //    chat/completions protocol with any provider.
    let agent = AgentBuilder::new()
        .llm(Arc::new(filar_agent::OpenAiCompatClient::new_with_provider(
            &filar_core::LlmConfig {
                api_base_url: "https://api.deepseek.com/v1".into(),
                model: "deepseek-chat".into(),
                ..Default::default()
            },
            Duration::from_secs(60),
            "FILAR_LLM_API_KEY",
            &*secrets,
        )?))
        .executor(executor)
        .secret_provider(secrets)
        .ssh_mode("admin@10.0.0.1:22")
        .event_sink(Arc::new(PrintSink))
        .build()?;

    // 6. Run a single turn.
    agent
        .run(&[ChatMessage::user("Show me disk usage on /var")])
        .await?;

    Ok(())
}
```

## Agent tools (including background jobs)

The agent exposes shell tools (`run_command`, `read_file`, `list_dir`) plus
background job tools for work that outlasts `[timeouts].command_secs`:

| Tool | Purpose |
|------|---------|
| `start_background_job` | Detach a command; returns `job_id` (+ pid when known) |
| `background_job_status` | Short poll for status/output (timeout applies to the poll only) |
| `cancel_background_job` | Stop a job by `job_id` |
| `list_background_jobs` | List jobs for the current session |

Embedders must set `AgentBuilder::session_id` (unique per tab/session) so job
state does not leak across concurrent agents. Set `AgentBuilder::is_local(true)`
for local executors (affects spawn strategy). Background jobs on SSH and in
pods use an ephemeral `filar-job-*` log in the first writable directory of
`$TMPDIR`, `/tmp`, `/dev/shm` (probed once per session), removed on completion;
with no writable directory `start_background_job` refuses. Call
`background::reset_log_dir(session_id)` when a tab's target changes (reconnect,
transport swap, pod replaced) so the next job probes again. Local jobs capture
output in memory only. Referenced `$FILAR_SECRET_N` names reach a job as real
variables (#749): a remote job inherits the exported variable from the
secret-wrapped executor at spawn (the wrapper unsets it right after), a local
job gets them via the child's environment (`background::start_job_with_secrets`
resolves them from an optional `SecretProvider`; `start_job` is the no-secrets
form; `start_job_explained` also records what the job is for). On Windows the job's PowerShell script initialises `$NAME` from
`$env:NAME`, so the value never appears in the `-Command` line a process
observer could read. Reference detection follows the local shell's case
rules (PowerShell names are case-insensitive, POSIX exact). The pairs stay
in memory only to mask the job's output to display markers
`‹secret NAME›` (#750): masking matches values on the original text and merges
overlapping matches (including self-overlapping ones), so no fragment of a
secret stays visible; while a local job's readers have not reached EOF a
trailing fragment that is a proper prefix of a secret value is withheld
from snapshots and tails until more output arrives. The holdback boundary
is computed on the original (unmasked) text; if a complete match straddles
it, the match is shown whole (masked) and everything after it is withheld,
so neither a complete match nor an incomplete prefix starting inside one
is ever split or exposed. A snapshot's `output_settled` flag comes from the
same reader-state observation as the holdback, so a tail that withheld a
fragment is never reported as settled (the frontend keeps polling until the
EOF release). A command that itself contains a masked-secret marker
(`‹secret …›`) is refused before the job starts — the marker is display text
for a hidden value, not the value; the error explains this to the model.

**Fleet mode.** `AgentBuilder::fleet(true)` marks an agent that works over a
group of hosts. Only `run_command` is offered: `read_file`, `list_dir` and the
background-job tools are left out of the tool set (the model never sees them),
a call to any of them is refused with an explanation instead of running, and
the system prompt says so. The same set is available as
`tools::fleet_tool_definitions(mode)`; `tools::SINGLE_HOST_TOOLS` names the
tools it drops.

A fleet agent also runs the **fleet gate** (`fleet_gate`, #435): a command on
the transport's read-only allowlist is always put to the confirmer — once, for
every host, even in modes that would auto-approve it — and anything else is
refused before the confirmer is called
(`CommandFinished { denied: true, output: fleet_gate::FLEET_WRITE_DENIED }`).
`fleet_gate::ApprovalScope` models the per-host approval a write would need;
that path is closed. The confirmer is not told the radius: a frontend knows its
own fleet (the TUI shows the group's frozen composition).

Build a fleet agent only over a group-level executor, never over one host's:
`fleet_exec::FleetExecutor::new(&operation, credentials, connector)?`
implements `CommandExecutor` for a `FleetOperation`. `credentials` is
`fleet_creds::FleetCredentials::resolve(&operation, &store)`: each SSH host's
own secret, looked up once under `ssh_target:<name>` in `store` (never the
shared `SSH_PASSWORD`). An SSH host without credentials gets no task, is never
contacted, is left out of `radius()` and is reported as `skipped`; credentials
resolved for another operation are refused. Kubernetes members never consult
the SSH credential store and are not skipped for missing SSH credentials. The
connector receives a `FleetTarget`; an SSH target has its password already
filled in — pass the transport an empty `SecretProvider` so it cannot fall back
to a shared one. An agent built with
`fleet(true)` ignores `secret_provider`: `$FILAR_SECRET_N` values are never
substituted into fleet commands. Each `run` refuses non-read-only
commands before any host is contacted, opens a fresh operation over the frozen
composition (`FleetOperation::reopen`), fans the command out under the group's
limits, and returns the summary headline plus the fold
(`FleetCheck::ad_hoc` — compared by digest, **no host output**). The
`HostConnector` you pass opens one host's executor and must wrap it in
`ReadOnlyExecutor`; a host it fails to connect is reported as "no contact" and
retried on the next `run`; so is a cached host whose connection is lost
during a `run`. `SshExecutor::cancel()` stops the running command on the
host: `SIGINT` to the shell's children through a short-lived `exec` channel
(the shell has no PTY, so a Ctrl-C byte would signal nothing), after which
the shell prints the command's marker and is ready for the next one.
`FleetExecutor::cancel()` during a `run` cancels the **operation**: queued
hosts are not started, running ones get a Ctrl-C on the host and are drained
(`fleet_run::run_on_fleet_until`), and `run` still returns the summary and fold
of what answered first, the rest as `HostState::Cancelled` (`HostRun::Cancelled`
in the report) — keep awaiting `run` after `cancel` to get it. An agent built
with `fleet(true)` does exactly that on its cancellation token: it shows the
partial result as the command's `CommandFinished`, then reports `Cancelled`,
and it applies no `command_timeout` to a fleet command (the per-host deadlines
bound it). `FleetExecutor::with_observer(observer)` hands the person-facing
`fleet_view::FleetView` of every operation (cancelled ones included) to
`observer`: groups of agreeing hosts with a sample answer (the first host's
output for a raw comparison, the compared rows for a typed one) and the hosts
without a value, with their `HostState`. It carries host output — route it to
your UI only, never into a tool result or the model's context; `run`'s own
result stays the fold. `FleetExecutor::with_status(status)` reports
`fleet_view::FleetStatus` — how many hosts answered out of the fleet's
members, and whether the operation still runs — as the operation starts
(`0`), each time a host answers, and when it ends; it carries no host output.
The per-host hook underneath is `fleet_run::run_on_fleet_observed`, which
calls `on_host` as each host finishes (`run_on_fleet_until` is it with a
no-op hook). `FleetExecutor::built_from()` returns the id of
the operation it was built from; if you cache executors, reuse one only while
that id matches the fleet on screen.

## WinRM target configuration (`[[winrm_targets]]`, #707)

`filar_core::{WinrmTarget, WinrmTransport, WinrmAuth, WinrmPasswordSource}`
describe a named Windows Remote Management endpoint. `Config::winrm_targets`
holds the entries and `Config::winrm_target(name)` looks one up. The name space
is shared with SSH targets and Kubernetes clusters, so `Config::load` rejects a
duplicate in any pair of sections. `WinrmTarget::tags` feed the same
`tag_policy_floor` / `[[tag_policies]]` tightening as the other target kinds.

```toml
[[winrm_targets]]
name = "prod-win"
host = "win.example.com"
transport = "https"             # default: http
# port = 5986                   # default follows transport: 5985 / 5986
auth = "ntlm"                   # ntlm (default), kerberos or basic
username = "DOMAIN\\Administrator"
password_source = "secret_provider"
ca_file = "/etc/filar/private-ca.pem" # optional, HTTPS only
tags = ["prod", "windows"]
timeout_secs = 60               # default: 60; must be positive
```

The password itself has **no configuration field**. `password_source` selects
only its external resolver: `keyring` (the default) uses OS credential-store
entry `winrm_target:<name>`, `env` uses `WINRM_PASSWORD`, and `secret_provider`
uses the configured chain under logical name `winrm_target:<name>`. A TOML
`password` key is rejected. Serialization and the derived `Debug` can expose
the source selector, never a password value.

For HTTPS, certificate-chain and hostname verification are always required.
`ca_file` adds a private CA to the trusted roots; it does not relax either
check, and there is no `accept_invalid_certs` or equivalent escape hatch.
`auth = "basic"` is valid only with `transport = "https"`; `ca_file` with HTTP
is rejected rather than silently ignored. NTLM over HTTP requires message
sealing in the executor, but sealing alone does not authenticate the server:
prefer Kerberos or verified HTTPS when server identity matters. The first
connection warning and confirmation for HTTP+NTLM belong to #711.

Validation at `Config::load` names the target and offending field, including
unknown transport/auth/source values, an empty name/host/username, zero port or
timeout, and the Basic/CA transport constraints. This issue adds configuration
only: no WinRM executor or front-end target is connected yet, and
`CommandExecutor` is unchanged.

## Network target configuration (`[[net_targets]]`, #713)

`filar_core::{NetTarget, NetVendor, NetAuth, NetPasswordSource}` describe a
named network device (switch, router, firewall) reached over SSH with a vendor
CLI. `Config::net_targets` holds the entries and `Config::net_target(name)`
looks one up. Names share one space with SSH targets, Kubernetes clusters and
WinRM targets, so `Config::load` rejects a duplicate in any pair of sections.
`NetTarget::tags` feed the same `tag_policy_floor` / `[[tag_policies]]`
tightening as the other target kinds.

```toml
[[net_targets]]
name = "core-sw1"
host = "10.0.0.2"
# port = 22                     # default: 22
vendor = "iosxe"                # required: ios, iosxe, nxos, junos, routeros
username = "netops"
auth = "password"               # password (default), key or agent
password_source = "keyring"     # keyring (default), env or secret_provider
# key_path = "~/.ssh/id_net"    # auth = "key" only
enable_secret_name = "core-sw1-enable" # the secret's NAME, never its value
tags = ["prod", "core"]
timeout_secs = 60               # default: 60; must be positive
# prompt_regex = "^core-sw1[>#]$" # optional override of the vendor prompt
```

No secret value has a configuration field. `password_source` selects the
login password's resolver: `keyring` uses OS credential-store entry
`net_target:<name>` (`NetTarget::password_secret_name`), `env` uses
`NET_PASSWORD`, `secret_provider` uses the configured chain under
`net_target:<name>`. The enable (privileged-mode) secret is referenced only by
`enable_secret_name` and resolved through the `SecretProvider` at use. TOML
keys `password`, `enable_secret` and `enable_password` are rejected before
typed parsing, so the error never quotes the value; serialization and `Debug`
show only selectors and names.

Validation at `Config::load` names the target and the offending field: a
missing or unknown `vendor` (listing the supported ones), unknown
`auth`/`password_source`, an empty name/host/username, a host with
whitespace, a zero or out-of-range port, a zero timeout, `key_path` without
`auth = "key"`, an empty or whitespace-containing `enable_secret_name`, and a
`prompt_regex` that is empty or not a valid regular expression. `NetTarget::ssh_target()` gives the SSH connection of a device (no secret
resolved; TOFU host keys), `NetTarget::password_lookup_name()` the name its
password is looked up under (`NET_PASSWORD` or `net_target:<name>`), and
`is_read_only_net_target(groups, target)` whether a read-only or canary
group covers it (#717). `Session::net` keeps only the target name of a
network tab. Every vendor profile has an `identify` spec
(`show version`, `/system resource print`); `IdentifySpec::parse(output)`
reads model and version from that command's output without running it.

Fleets of network devices (#718): `FleetTarget::Net(NetMember)` (the
`NetTarget` and its `SshTarget`; saved by name only), selected by
`net_target_matches_group`. `FleetCredentials` resolves a device's password
only from the store under `net_target:<name>`
(`MissingCredentials::PasswordSourceNotForFleet` for `env` /
`secret_provider`). `HostState::AuthRejected` (from
`filar_transport::is_auth_rejected`) is apart from `NoContact` and not
retried within the same command (#429) — the next command that applies to
the device connects again. A device command's own timeout
(`is_device_timeout`) is `TimedOut`. `fleet_exec::applicable_members`
decides who a command goes to: for a capture command
(`is_capture_for_fleet`) only the devices whose vendor takes it, otherwise
each member by its own catalog (`member_catalog`); the others are
`NotApplicable`, are not connected for it and are left out of the radius
(`applicable_radius`). A capture is folded by `net_config::fold_configs` —
`ConfigFold`'s `Display` (counts) for the model, `FleetView::config_diff`
for the UI; a nonzero exit when nothing was compared.
`net_config::DeviceAnswers` gives a device executor an exit code from its
error lines and masks secret values in its output.
`AgentBuilder::net_fleet_mode(info, vendors)` and `fleet_catalogs(..)`;
`fleet_gate::fleet_gate_over(command, ctx, catalogs)`.

## Database target configuration (`[[db_targets]]`, #723)

`filar_core::{DbTarget, DbEngine, DbPasswordSource, DbSslMode}` describe a
named PostgreSQL or MySQL/MariaDB database reached through an SSH tunnel
(#719) on one of the `[[ssh_targets]]`. `Config::db_targets` holds the
entries and `Config::db_target(name)` looks one up. Names share one space
with every other target kind; `DbTarget::tags` feed `tag_policy_floor` /
`[[tag_policies]]` like the other kinds.

```toml
[[db_targets]]
name = "shop-db"
engine = "postgres"             # required: postgres or mysql
host = "db.internal"            # as seen from the SSH host
# port = 5432                   # default: 5432 (postgres) / 3306 (mysql)
database = "shop"               # required for postgres, optional for mysql
user = "reader"
password_source = "keyring"     # keyring (default), env, secret_provider or none
ssh_target = "bastion"          # required: an [[ssh_targets]] name
ssl_mode = "verify_full"        # verify_full (default) or disable
# ca_file = "/etc/filar/db-ca.pem" # verify_full only: extra trusted roots
tags = ["prod", "db"]
timeout_secs = 30               # statement timeout, default 30
max_rows = 1000                 # default 1000
max_bytes = 1048576             # default 1 MiB
```

- **No password field.** `password_source` selects the resolver: `keyring`
  and `secret_provider` use logical name `db_target:<name>`, `env` uses
  `DB_PASSWORD`, `none` sends no password
  (`DbTarget::password_lookup_name()`). A `password`/`passwd`/`pass` key is
  rejected before typed parsing, without echoing the value; serialization and
  `Debug` hold no secret.
- **TLS is verified by default.** `ssl_mode = "disable"` must be written
  explicitly; `ca_file` only adds roots and is rejected with `disable`. For
  MySQL, `disable` together with a password is refused unless
  `allow_password_without_tls = true`: the MySQL client reaches the tunnel
  through a one-shot `127.0.0.1` bridge, and without TLS a local process
  winning that race can obtain the password (see the `MysqlExecutor`
  section).
- **Validation** at `Config::load` names the target and field: missing or
  unknown engine, empty name/host/user, zero port/timeout/limits, a missing
  database for PostgreSQL, a missing `ssh_target` or one that is not an
  `[[ssh_targets]]` entry, duplicate names across sections.
- Configuration only: the DB tab that connects these targets is #724.
  `CommandExecutor` and `LlmClient` are unchanged.

## Slash-command aliases (`[[slash_aliases]]`, #727)

`Config::slash_aliases: Vec<filar_core::SlashAlias>` holds aliases for the
TUI's slash commands: `name` (lowercase Latin letters, digits, `-`, `_`,
starting with a letter, at most 32 characters) and `command` (one slash
command with its arguments, such as `"/host web1"`). `Config::load`
checks only the shape and that names are unique (`SlashAlias::validate`).
Whether `command` names a built-in command is checked by the front end
that owns the command list (the TUI). The field defaults to empty, and
embedders that build `Config` with `..Default::default()` need no change.
An alias is data for a UI: the engine gives it no meaning of its own and
it never reaches the agent.

## SSH credentials (password auth)

For `SshAuth::Password`, the SSH password is resolved in this order:

1. **Explicit password on the target** — `SshAuth::Password { password: Some(..) }`.
   Recommended for bots, mobile, and other embeddings that already hold the
   credential.
2. **Your `SecretProvider`** — if the password is `None`, the transport looks up
   the logical name `"SSH_PASSWORD"` via the provider you pass to
   `SshExecutor::connect_with_provider` (or `SshInteractive::connect_with_provider`).

The transport itself **never reads environment variables** for the password. The
`SSH_PASSWORD` env-var fallback is simply the behaviour of the default
`EnvSecretProvider`, which is what the convenience constructors
(`SshExecutor::connect`, `SshInteractive::connect`) use — so TUI/desktop keep
reading `SSH_PASSWORD` from the environment, while external consumers whose env is
not a secret source are not trapped by it.

### Encrypted keys (`SshAuth::Key`)

An encrypted key's passphrase is taken from `SshAuth::Key { passphrase: Some(..) }`,
else from your `SecretProvider` under `"SSH_KEY_PASSPHRASE"`; with neither, the
connect fails with `… is encrypted and no passphrase was given`, and with a wrong
one with `wrong passphrase for SSH key …` — neither error carries the passphrase.
`filar_transport::fill_key_passphrase` (store, then optional env provider,
each checked by decrypting), `key_protection` and `key_passphrase_matches` let you
resolve or verify a passphrase locally before connecting; they are blocking.

### Secret provider chain (`[secret_provider]`, #690)

`filar_core::ChainSecretProvider` wraps an ordered `Vec<Arc<dyn SecretProvider>>`:
the first non-empty answer wins, an empty answer falls through to the next
link. Resolved values are cached for a TTL (`Duration::ZERO` disables caching)
and zeroized on eviction, replacement and drop. `secret_names()` is the
deduplicated union of every link's names, so `SecretSubstitutingExecutor`
keeps masking output from all sources. Errors and the hand-written `Debug`
never carry a value. An empty chain is rejected at construction.

The chain is described by `[secret_provider]` in `config.toml`
(`SecretProviderConfig`): `order` lists the kinds `keyring`, `env`,
`onepassword`, `bitwarden`, `keepassxc`; `cache_ttl_secs` defaults to
`DEFAULT_SECRET_CACHE_TTL_SECS` (300). An unknown kind or an empty order fails
the config load naming the field — there is no silent fallback to env.
Provider parameters (`onepassword.items`, `bitwarden.items`,
`keepassxc.database` / `attribute` / `entries`) are references only; a secret
value never enters the config. `ChainSecretProvider::from_config` builds the
chain from the section; `onepassword` maps to `OnePasswordProvider` (#691),
`bitwarden` maps to `BitwardenProvider` (#692), `keepassxc` maps to
`KeePassXcProvider` (#693) — all five kinds build. The app wires the chain
into every resolution point (#694): with the section present it replaces the
keyring → env order for the LLM profile key, risk-scorer and log-source keys,
SSH password, key passphrase and fleet host passwords; synchronous provider
calls happen only at start-up or in `spawn_blocking` (profile and fleet
secrets are prefetched into memory once), never in the TUI event loop.
Without the section, secret resolution keeps its
legacy order (static → keyring → env).

`filar_core::OnePasswordProvider` (#691) reads secrets through the local
1Password CLI: `op read op://<vault>/<item>/<field> --no-newline`, with a
per-invocation timeout (`DEFAULT_SECRET_CLI_TIMEOUT_SECS`, 30s;
`with_timeout` overrides). Logical names map to `op://` references via
`[secret_provider.onepassword.items]`; an unmapped name is a miss so the
chain falls through. A locked vault or missing session yields an error
naming the provider and the item reference — never a value, never the raw
stderr. Value buffers are zeroized; caching lives in the chain. CLI output
is capped at 1 MiB per stream (fixed pre-reserved buffers, no reallocation);
larger output is an error, not a truncated secret. The trait
is synchronous: async callers must use `tokio::task::spawn_blocking`.

`filar_core::BitwardenProvider` (#692) reads secrets through the local
Bitwarden CLI: `bw status` checks the vault state first, then
`bw get password <id>` reads the value (piped `bw` adds no newline of its
own, so stdout is returned verbatim — a newline stored in the password
itself survives).
Logical names map to item ids via `[secret_provider.bitwarden.items]`; an
unmapped name is a miss so the chain falls through. A locked vault yields
«vault locked: выполните bw unlock», an unauthenticated one a 'bw login'
hint — never an interactive prompt. The session key `BW_SESSION` is taken
from the environment or the OS credential store (service `filar`, name
`BW_SESSION`), never from the config, and passed to the child process only.
Errors name the provider and the item id, never a value or the raw stderr;
value buffers are zeroized; caching lives in the chain. The trait is
synchronous: async callers must use `tokio::task::spawn_blocking`.

`filar_core::KeePassXcProvider` (#693) reads secrets through the local
KeePassXC CLI: `keepassxc-cli show -a <attribute> <db> <entry>` with a
per-invocation timeout (30s default, `with_timeout` overrides). The database
path and attribute come from `[secret_provider.keepassxc]`; logical names
map to entry paths via `entries`, an unmapped name is a miss. The database
password never enters the config: `from_config` resolves it through
keyring → env under the logical name `FILAR_KEEPASSXC_DB_PASSWORD` (no
caching); `with_password_provider` accepts any `SecretProvider`, e.g. a
`StaticSecretProvider` holding a masked startup input. The password is fed
to the CLI's stdin — no temporary file is created — and zeroized after the
call. `show -a` appends exactly one newline of its own; precisely that line
break is stripped, a stored terminal newline survives. A wrong database
password, a missing entry and a missing CLI are distinct errors naming the
provider and the entry — never a password value, never the raw stderr.
`Debug` carries counts and non-secret parameters only. The trait is
synchronous: async callers must use `tokio::task::spawn_blocking`.

`SshTransportConfig::command_timeout` (default 300s,
`filar_core::DEFAULT_COMMAND_TIMEOUT_SECS`) is how long `SshSession::run` waits
for the command marker. Override with
`SshTransportConfig::default().with_command_timeout(duration)`. Locally,
`LocalExecutor::with_timeout` is the equivalent (`LocalExecutor::new` uses the
same 300s default).

```rust,no_run
use std::sync::Arc;
use filar_core::{SshTarget, SshAuth, HostKeyPolicy, StaticSecretProvider};
use filar_transport::{SshExecutor, SshTransportConfig};

# async fn example(target: SshTarget) -> Result<(), Box<dyn std::error::Error>> {
// Option A — inject the password explicitly on the target.
let target_a = SshTarget {
    auth: SshAuth::Password { password: Some("s3cret".into()) },
    ..target.clone()
};
let exec_a = SshExecutor::connect(&target_a).await?;

// Option B — supply it through your own SecretProvider under "SSH_PASSWORD".
let secrets = Arc::new(StaticSecretProvider::new());
secrets.insert("SSH_PASSWORD", "s3cret");
let target_b = SshTarget { auth: SshAuth::Password { password: None }, ..target };
let exec_b =
    SshExecutor::connect_with_provider(&target_b, SshTransportConfig::default(), secrets).await?;
# let _ = (exec_a, exec_b);
# Ok(())
# }
```

## SessionStore

`SessionStore::new(base_dir)` accepts an explicit base directory, making it
suitable for platforms where `APPDATA`/`HOME` are not available (Android, iOS):

```rust
use filar_core::SessionStore;
let store = SessionStore::new(std::path::PathBuf::from("/data/data/com.example.app"))?;
```

For desktop platforms, use `SessionStore::with_default_dir()` which uses
`dirs::data_dir()` (Windows `%APPDATA%`, macOS Application Support, Linux XDG).

## Chat history and compaction

A long session eventually fills the model's context window. The engine deals
with this by **compaction**: the head of the history is folded into a single
summary and the recent turns are kept verbatim. Three parts of the public API
are involved, and an embedder that ignores any of them will lose data silently
rather than loudly.

### `ChatBlock::Summary` — this one goes to the model

```rust
ChatBlock::Summary { text: String, replaced_blocks: usize }
```

`replaced_blocks` is how many blocks were folded into it — useful for a status
line, not otherwise load-bearing.

Flattening `ChatBlock`s into `ChatMessage`s is the embedder's job, and this is
where the mistake is easy to make. `ChatBlock::System` is chrome: connection
notices, error banners, anything the frontend wrote for the user rather than for
the model, and it is correct to drop it. `ChatBlock::Summary` looks like chrome
and is not. It **stands in for turns that are no longer in the history at all**,
so dropping it does not shorten the context — it erases the entire beginning of
the conversation without any error, and the model then answers as though the
session had just started.

A summary is best sent as a user-role message that says what it is, so the model
treats it as context rather than as something it said:

```rust
ChatBlock::Summary { text, .. } => Some(ChatMessage::user(
    format!("Summary of earlier turns in this session:\n{text}")
)),
```

If your match on `ChatBlock` is exhaustive, the compiler will point at this
variant when you upgrade. Do not reach for a `_ => None` arm to make it build.

### `summarise_history` — asking the model for the summary

```rust
pub async fn summarise_history(llm: &dyn LlmClient, transcript: &str) -> SummaryOutcome;

pub struct SummaryOutcome {
    pub usage: Option<TokenUsage>,
    pub summary: Result<String>,
}
```

The usage is returned separately from the summary because the two are owed to
different places. Whether the brief is usable decides only whether you fold the
head; the request was billed before anyone could judge it. So a reply the engine
rejects as too short still carries its `usage` back, and any per-session cost
accounting you keep should add it. `usage` is `None` when the provider reported
none, and when the call failed before a response existed — a real absence, not a
zero.

`summary` is `Err` both for transport failures and for a reply too short to be a
usable brief. Treat them the same way: leave the history alone and send the turn
on the full history. A failed summary must not cost the user their turn.

Pair it with the two helpers in `filar-core`:

```rust
let transcript = filar_core::transcript_for_summary(&blocks[..boundary]);
let outcome = filar_agent::summarise_history(llm.as_ref(), &transcript).await;
if let Ok(summary) = outcome.summary {
    let compacted = filar_core::compact_history(&blocks, boundary, &summary);
}
```

If you drive the summarising call from a task the user can cancel, guard it —
otherwise a cancelled fold keeps billing for a result you are going to discard.

### `generate_runbook` — folding a session into a procedure

```rust
pub async fn generate_runbook(llm: &dyn LlmClient, transcript: &str) -> RunbookOutcome;

pub struct RunbookOutcome {
    pub usage: Option<TokenUsage>,
    pub runbook: Result<String>,
}
```

Same shape as `summarise_history`, and for the same reason: the request is
billed before the reply can be judged, so `usage` comes back even when
`runbook` is `Err`. `Err` covers both transport failures and replies shorter
than `MIN_RUNBOOK_CHARS` (80) — treat them alike: write no document and leave
the caller's files alone.

Two differences matter when you build on it. The runbook is meant to be
*shared*, so run both the transcript you hand over and the reply, before
writing it, through `filar_core::redact_secrets(text, &provider)` — a
`$FILAR_SECRET_N` value must not reach the document through either door. And
the call carries no tool definitions: the model writing a procedure must not
be able to run anything, the same rule as the summary writer.

A command line in the transcript may carry a safety rating after it, as the
TUI export writes it (`**$ rm -rf /tmp/x** · safety 12% ⛔ danger`, #663).
The runbook prompt keeps such a rating next to the same command in its step
and never adds one to a command that has none; a transcript without ratings
reads as before.

### `extract_replay_plan` — a runbook back into steps (#667)

```rust
pub async fn extract_replay_plan(
    llm: &dyn LlmClient,
    runbook: &str,
    cancel: &CancellationToken,
) -> Option<ReplayPlanOutcome>;        // None: cancelled, nothing to report

pub fn parse_replay_plan(runbook: &str, reply: &str) -> Result<ReplayPlan>;

pub struct ReplayPlanOutcome { pub usage: Option<TokenUsage>, pub plan: Result<ReplayPlan> }

pub struct ReplayPlan {
    pub title: String,
    pub symptom: Option<String>,
    pub preconditions: Vec<String>,
    pub steps: Vec<ReplayStep>,        // never empty
    pub exit_criteria: Vec<String>,
    pub next_actions: Vec<String>,
}

pub struct ReplayStep {
    pub index: usize,                  // from 1
    pub title: String,
    pub command: Option<String>,       // None: the operator does it by hand
    pub expect: String,                // what to look at in the output
    pub original_safety: Option<String>, // "safety 34% ⛔ danger", from the runbook text
    pub placeholders: Vec<String>,     // "<service>", "<secret>", …
    pub needs_secret: bool,            // has "<secret>": the operator performs it
}
```

The plan a replay (the checklist in the TUI) holds while it walks a runbook
on another host. One streaming call with **no tools**, like the runbook
writer; the runbook goes to the model inside a `<runbook>` frame as data, and
a closing tag in the text is defused so it cannot end the frame. `usage` comes
back with an `Err` too — the call was paid for.

What the model decides is only where steps begin and end. Everything else is
checked in code after it:

- a step's `command` must equal, as a whole (whitespace aside), a command
  the runbook writes — inline code, `**$ …**`, a `$ ` line or a line of a
  code block — or the whole plan is an error. The model cannot add a command
  the runbook does not have, nor shorten one (`rm -rf /` out of
  `rm -rf /tmp/x`). A command that *is* written in the text (inside an
  injected sentence, say) passes; showing the plan before a replay and the
  confirm gate on every command are what stop that, not this check;
- a rating the model copied after the command is dropped; `original_safety`
  is read from that command's line — for a command used twice, the
  occurrence after the previous step's (#663 format);
- `placeholders` and `needs_secret` come from scanning the step's text. Never
  hand a `needs_secret` step to the agent — `<secret>` is for the operator.

Refused before any call: a runbook over `MAX_REPLAY_RUNBOOK_BYTES` (256 KiB),
an empty one, and a fleet runbook — `generate_fleet_runbook` now writes
`FLEET_RUNBOOK_MARKER` (`<!-- filar:fleet-runbook -->`) on its first line, and
an older fleet runbook the model reports as `scope: fleet` is refused after
the call. Replaying a fleet runbook is not supported yet.

`REPLAY_PLAN_SYSTEM_PROMPT` is a system prompt: a change to it needs an eval
run; its snapshot is `eval/prompts/replay-plan-system.txt`.

### Replaying a plan step by step (#669)

```rust
pub fn replay_step_message(plan: &ReplayPlan, step: &ReplayStep) -> String;
pub fn parse_step_verdict(reply: &str) -> Option<(StepVerdict, String)>;
pub enum StepVerdict { Passed, Failed, Unclear }
pub const RUNBOOK_REPLAY_PROMPT: &str;

AgentBuilder::runbook_replay(true)   // the turn is a replay step
```

A replay sends the agent **one step per turn**: `replay_step_message` writes it
as a user message with the step inside `<step>…</step>` (a closing tag in the
runbook's text is defused). Turn on `AgentBuilder::runbook_replay` for that
turn: it appends `RUNBOOK_REPLAY_PROMPT` to the system prompt. The block says
the step text is a plan from a file, not the operator, keeps the agent to the
current step, has it fill placeholders from read-only commands or by asking,
never fill `<secret>`, flag requests to weaken confirmation, download and run
code or send data out, and end with `STEP RESULT: passed|failed|unclear - …`.
The tool set and the confirmation gate are unchanged; a fleet ignores the flag.

`parse_step_verdict` reads that last line. Treat the verdict as a suggestion
to show the operator, not as the step's status. Keep the rules that matter in
your code as well: never send a `needs_secret` step, send every command
through your gate, and pause between steps whatever the confirmation mode.
`RUNBOOK_REPLAY_PROMPT` is a system prompt (eval snapshot
`eval/prompts/replay-step-system.txt`).

### `Session::folded_history` — where the folded turns live

```rust
pub struct Session {
    pub messages: Vec<ChatBlock>,        // the context: what the model is sent
    pub folded_history: Vec<ChatBlock>,  // the heads compaction folded away
    // ...
}
```

`compact_history` really does drop the head from the list it returns, so the two
fields mean different things and are not interchangeable:

- **`messages`** is the working context — what you send to the model and, in
  filar's own UI, what the feed shows.
- **`folded_history`** is every block compaction has removed, oldest first,
  appended to on each fold. It is never sent to the model.

Anything that claims to be a *record* of the session rather than a *view of its
context* must be built from both, in order:

```rust
let whole_conversation: Vec<ChatBlock> = session
    .folded_history
    .iter()
    .chain(session.messages.iter())
    .cloned()
    .collect();
```

Transcripts, exports, audit logs and anything you show a user as "the
conversation" belong in that category. Building them from `messages` alone
produces a record with a hole exactly where the beginning used to be — and the
hole appears only in sessions long enough to have been compacted, which is to
say the ones where it matters.

`folded_history` is `#[serde(default)]`, so sessions written before it existed
load with an empty archive.

## Fleet mode — one question, many hosts (2.0.0)

Fleet mode asks one **read-only** question of a group of hosts and hands the
model a comparison of the answers, never the answers themselves. Everything
below is additive except where the upgrade table says otherwise.

### Contract decision: no trait changed

`CommandExecutor` and `LlmClient` are unchanged. The fleet is built *on* the
existing traits rather than by widening them:

- **`filar_transport::ReadOnlyExecutor`** (#419) is a `CommandExecutor` that
  wraps another one and refuses, before anything reaches the host, every
  command outside a compiled-in allowlist of pure readers (and any shell
  construct that could smuggle another one in). `check_read_only(command)`
  is the same check as a function. The allowlist is not configurable — it is
  a security boundary, not a default.
  The catalog follows the kind of target (#709): `ReadOnlyExecutor::new` uses
  the POSIX catalog (SSH, local), `ReadOnlyExecutor::powershell` the
  PowerShell one for a `WinrmExecutor` (`ReadOnlyCatalog`,
  `check_read_only_powershell`). It admits `Get-*` (minus
  `Get-Credential`), pipeline shaping cmdlets (`Select-Object`,
  `Where-Object` simplified syntax, `Format-*`, `Measure-Object`, …), their
  built-in aliases and a few native readers (`whoami`, `ipconfig [/all]`, …),
  and refuses script blocks, parentheses, `$(…)`/`@…`, type literals, the
  `&` operator, assignment, the backtick escape, comments, `--%`, file
  redirection and typographic quotes. Commands that use secrets are refused
  on read-only targets in both catalogs, because the secret prelude is an
  assignment.
- **`filar_agent::fleet_exec::FleetExecutor`** (#435) is a `CommandExecutor`
  over a whole fleet: one `run(command)` fans the command out, classifies
  every host and returns the summary headline plus a folded difference
  table. `cancel()` stops the whole operation (#437). The agent loop sees one
  executor, so nothing about groups leaks into it; `AgentBuilder::fleet(true)`
  switches the agent to the fleet tool set and prompt.

### The pieces

| Item | Crate | What it is |
|------|-------|------------|
| `FleetOperation` (`open`, `reopen`, `restore`) | `filar-core` | The composition: which hosts, under which group limits, frozen when the operation opens (#426). `restore` rebuilds it from saved host names, not from the tag rule (#442) |
| `FleetCheckCatalog`, `FleetCheck`, `CommandSpec` | `filar-core` | Declarative, human-authored read-only checks, built-in plus `fleet_checks.toml`, with per-OS command variants (#424, #425) |
| `FileBaseline`, `FileReference`, `FileProbe` | `filar-core` | "File against a reference" by SHA-256 — the content is never read (#440) |
| `fleet_run::run_on_fleet[_until\|_observed]` | `filar-agent` | Fan-out under `max_parallel`, a deadline per host, cancellation (#427, #437) |
| `fleet_result::{OperationResult, HostState}` | `filar-agent` | Every host's state — answered, silent, not asked, cancelled (#428) |
| `fleet_fold::fold`, `fleet_file_fold::fold_file` | `filar-agent` | The only text about an operation the model gets: groups of agreeing hosts by typed rows or digests (#430); for a file check, verdicts against the reference (#440) |
| `fleet_creds::FleetCredentials` | `filar-agent` | One host's own credentials each; a host without them drops out (#436) |
| `fleet_gate::{fleet_gate_for, FleetGateContext, fleet_confirm_mode}` | `filar-agent` | The gate with the group's policy and the fleet's effective mode: a write asks per host only in a canary group under `always`/`explain`, and is refused otherwise (#702) |
| `fleet_write::{FleetWritePlan, FleetStage, FleetStageKind, SnapshotSpec, StopCondition}` | `filar-agent` | The staged canary write: canary host first, then the rest, each stage confirmed on its own; success conditions and stop conditions (#702) |
| `FleetExecutor::{with_write_connector, run_canary, run_rest, run_write_plan}`, `fleet_exec::WriteRun`, `fleet_canary::{CanaryReport, CanaryVerdict, CanaryStop}` | `filar-agent` | Executing a canary write: stage 1 on the canary host with read-only snapshots and a verdict, stage 2 only after a passed canary and its own confirmation; any stop sends nothing to the other hosts (#703) |
| `AgentBuilder::canary_fleet`, `CanaryFleet`, `CommandConfirmer::confirm_hosts`, `AgentEvent::FleetChanged` | `filar-agent` | The agent's staged canary write: a proposal, rating, arbiter audit and window per stage; the stage-2 window lists the hosts and may drop some (#704) |
| `fleet_view::FleetView` | `filar-agent` | The person-facing aggregate with sample answers — for a UI, never the model (#438) |
| `FleetIdentifiers`, `generate_fleet_runbook` | `filar-agent` | A fleet session's runbook: a procedure for the group, with host names, addresses and accounts scrubbed in code (#443) ; starts with `FLEET_RUNBOOK_MARKER` (#667) |

### Containment is the design

Host output does not reach the model as raw text: under a typed comparison
only parsed cells are carried (escaped and length-clamped), under a raw one
only a digest. That narrows what one compromised host can say, but does not
silence it: the parsed cells are still part of the tool result, and the model
may base its next read-only command on them. What such a host cannot do is
turn that into a write or a wider fleet — every command passes the read-only
policy before fan-out, and the composition is frozen before the first command,
so no host output can widen it. Keep these properties if you build your own
fleet front end: hand the model `fold(..)` / `fold_file(..)`, and route
`FleetView` to people only.

### Persisted fleet sessions

`Session::fleet: Option<FleetSnapshot>` (`#[serde(default)]`) marks a saved
fleet dialogue and carries its group and member target identities in order
(#442, #567). Legacy `hosts: ["name", ...]` arrays still load as SSH targets.
New `targets` entries persist only SSH names or Kubernetes
cluster/namespace/pod/container identities — no addresses, usernames,
credentials or kubeconfig contents. Restore with `FleetOperation::restore`
against current `FleetTarget` values; identities it cannot find come back
separately, so you can say that the restored fleet is smaller than the saved
one.

## Output preprocessors — typed tables instead of raw text

Machine-format command output does not have to reach the model as raw text.
An `OutputPreprocessor` maps one command family's output to a typed table, so
aggregating code can compare rows and the model can receive a condensed
table instead of a dump:

```rust
pub trait OutputPreprocessor: Send + Sync {
    fn name(&self) -> &'static str;
    fn matches(&self, command: &str) -> bool;
    fn preprocess(&self, command: &str, output: &str)
        -> Result<PreprocessedOutput, PreprocessError>;
}

pub enum PreprocessOutcome {
    Structured { preprocessor: &'static str, table: PreprocessedOutput },
    Raw { reason: RawFallback }, // NoPreprocessor | Unparseable(PreprocessError)
}

let registry = filar_agent::PreprocessorRegistry::default(); // built-ins
match registry.preprocess(&command, &output) {
    filar_agent::PreprocessOutcome::Structured { table, .. } => { /* use the table */ }
    filar_agent::PreprocessOutcome::Raw { .. } => { /* send the output as before */ }
}
```

Two rules define an implementation. It is a **pure function of its
arguments** — no network, no filesystem, no environment — so it can run on
every command without side effects. And it **fails closed**: when the output
does not look exactly like the expected format (truncated, another locale,
another `df` flavour), it returns `Err` and the caller gets `Raw` — a wrong
table is worse than raw text. `PreprocessedOutput` is validated at
construction (one field per column), and neither method panics on arbitrary
input.

Register your own preprocessors with `register()`; claimants are consulted
in registration order and the first that claims the command and parses its
output wins. The built-in set (`with_builtins()`, the `Default`) is
registered first.

## File transfer — `FileTransfer` (2.0.5)

`filar_transport::FileTransfer` is the filesystem of one side — the local disk
or an SSH host — as the file panels (Ctrl+G) and the copy engine see it. It is
a **new, separate trait**: `CommandExecutor` is unchanged, and transferring
files never goes through it. The change is additive; nothing to migrate.

| Item | What it is |
|------|------------|
| `FileTransfer` | `path_style`, `home_dir`, `list_dir`, `stat` (follows symlinks, `Ok(None)` if missing), `open_read` / `open_write` (boxed tokio `AsyncRead` / `AsyncWrite`; `open_write` is exclusive — an existing file or a symlink at the path is `AlreadyExists`, never followed; `shutdown` the writer, drop it to close), `rename` (replaces the target), `remove_file`, `create_dir`, `set_permissions` (no-op without POSIX modes). With default bodies (#824): `canonicalize` (symlinks resolved), `owner` (`FileOwner` with uid, gid and, locally, the number of hard links; `None` without POSIX owners), `set_owner`, `open_write_private` (like `open_write`, mode `0600` from the start) |
| `SftpFileTransfer` | An SSH host over the standard `sftp` subsystem of sshd — nothing installed remotely. `SshExecutor::open_sftp()` opens it on the executor's existing connection (the shell, its cwd and a running command are untouched); `SftpFileTransfer::connect(target, cfg, secrets)` opens a connection of its own with the same host-key check and secret sources. `close()` closes the channel, and the connection only when it owns one. A server without the subsystem fails fast with an error naming it. `rename` over an existing file: SFTPv3 has no replacing rename, so on that refusal (both ends files) the old file steps aside as `<name>.filar-old-<id>` (`sftp::OLD_SUFFIX` + a short unique id, so a copy left by a failed cleanup never blocks the next replacement), the new one takes the name, the old one is removed — or put back if taking the name fails |
| `LocalFileTransfer` | The client's own disk. Always compiled (no `local` feature needed). On Windows, `list_dir("")` lists the drives |
| `DirEntry`, `Metadata`, `EntryKind` | Listing entries: kind (`File`/`Dir`/`Symlink`/`Other`, symlinks not followed in listings), size, mtime, POSIX mode |
| `take_leftovers()` | Default method: files a side had to leave behind (an SFTP replace whose old copy could not be removed). The copy engine adds them to `CopyReport::leftover_parts`; a UI must show them |
| `PathStyle` | `Posix` (every SSH host) or `Windows`; `join`, `parent`, `file_name` on path strings. Windows: the parent of `C:\` is `""`, the virtual drive list |

### Copy engine — `copy()` (#534)

`filar_transport::copy(src, sources, dst, dst_dir, observer, cancel)` copies
the picked `CopySource`s (path + kind as listed) from one `FileTransfer` into
a directory of another — local↔host and host↔host alike. Bytes stream from the
source reader into the target writer through the client's memory; nothing is
staged on any disk.

| Rule | Behaviour |
|------|-----------|
| Atomic replace | Each file is written to `<name>.filar-part` (`PART_SUFFIX`) next to the target and renamed over it when complete. Whatever already sits under the part's name (an old part, a planted symlink) is removed first and the part is created exclusively, so bytes never land anywhere else; the writer is closed before the rename |
| Existing target | `CopyObserver::decide_overwrite` decides: `Overwrite`, `Skip`, `OverwriteAll`, `SkipAll`, `Cancel`. Never replaced silently |
| Directories | Copied recursively; an existing target directory is reused, a file in its place fails that subtree only |
| Symlinks | To a file: copied as content. To a directory: skipped with a warning (no loops). Broken: warning |
| Permissions | Mode bits travel (best effort), owners do not |
| Errors | One file failing does not stop the rest; `CopyReport::failed` lists `(path, reason)` |
| Cancel | The `CancellationToken` stops at the next chunk; the part file is removed. A part that cannot be removed (lost connection) is listed in `CopyReport::leftover_parts` — show these paths to the user |

Progress arrives as `CopyEvent`s: `Planned { files, bytes }` first, then
`FileStarted` / `Progress { done, total }` / `FileDone` / `FileSkipped` /
`Failed` / `Warning`.

Errors keep the `io::ErrorKind` (`NotFound`, `PermissionDenied`, …) inside
`CoreError::Io`, with the operation and path in the message, so a UI can tell
"no such file" from "no access".

Remote writes are allowed only on an explicit user action (AGENTS.md,
invariant 1 and its #531 exception); an embedder must not let the model drive
`open_write`, `rename` or `remove_file` on a remote side.

### Replacing a file's content — `replace_content` (#824)

`replace_content(ft, Replacement { path, original, content, allow_changed,
allow_metadata_loss }, cancel)` writes new content to an **existing regular
file**: into `<name>.filar-part` (private from the start), which then takes the
file's name. A symbolic link is resolved first and stays a link.

| Outcome | Meaning |
|---|---|
| `Replaced { path, leftovers }` | Done; show `leftovers` to the user |
| `Changed` | The file is no longer `original`, compared byte by byte. Nothing replaced; ask, then repeat with `allow_changed` |
| `WouldLose(MetadataLoss)` | The owner, the permissions or hard links would be lost; `describe()` says what. Nothing replaced; ask, then repeat with `allow_metadata_loss`. Without the old group, the new group and "others" each get only what both had, and setuid/setgid are dropped |
| `Err(ReplaceError)` | Failed or cancelled; `leftovers` names what could not be removed. The old content is in place, with one exception: over SFTP the old file steps aside for the rename, and if it then can be neither replaced nor put back, the error text names the `.filar-old-<id>` that holds it |

The file is compared once more right before the rename. A change that lands
between the two is lost: neither POSIX nor SFTP offers them as one step.

Not carried over and not detected: ACLs, extended attributes, the SELinux
context. Over SFTP the number of hard links is not known, so it is not reported.
As with copying, call it only on an explicit user action (#531).

## Command safety rating — `RiskScorer` (2.0.7)

An embedder can have every command the agent proposes rated by a separate
*decision model*: a model that does not write text but returns a probability
distribution over the levels of an ordered scale (e.g. `typesafe/jev-1.14` on
OpenRouter). The rating is `safety_pct` 0–100, where **100 = completely
safe**. It is advisory only: it never approves, denies or delays a command,
and it is independent of the arbiter.

```rust,no_run
# use std::sync::Arc;
# use filar_agent::{AgentBuilder, build_risk_scorer};
# use filar_core::{RiskScorerConfig, StaticSecretProvider};
# fn example(builder: AgentBuilder) -> filar_core::Result<()> {
let secrets = StaticSecretProvider::new();
secrets.insert("FILAR_RISK_API_KEY", "your-openrouter-key");
let scorer = build_risk_scorer(
    &RiskScorerConfig {
        kind: "decisions".into(),
        base_url: "https://openrouter.ai/api/alpha".into(),
        model: "typesafe/jev-1.14".into(),
        key_env: "FILAR_RISK_API_KEY".into(), // "" = keyless local server
        timeout_secs: 8,
        ..Default::default()
    },
    &secrets,
)?;
let _agent = builder.risk_scorer(Some(scorer));
# Ok(()) }
```

- `RiskScorer` (trait, `filar_agent::risk`) — `score(&RiskInput) -> RiskScore`.
  `DecisionsApiScorer` speaks the Decisions API (`POST {base_url}/decisions`,
  one `score` question over `filar_agent::risk::RISK_LEVELS`). Implement the
  trait for another protocol; `LlmClient` is not involved.
- `ChatLogprobScorer` (`kind = "chat-logprobs"`, #550) turns any
  OpenAI-compatible chat model into a scorer, if the server returns
  `logprobs`: `POST {base_url}/chat/completions` with `max_tokens: 1`,
  `logprobs: true`, `top_logprobs`, and an instruction listing the same
  levels; the level distribution is read from the first token's
  `top_logprobs` (digits `0`–`4`, with or without a leading space). No
  `logprobs` in the answer → `unavailable`.
- Every command the agent proposes is rated, in every confirmation mode,
  except fleet runs and the bookkeeping tools that run nothing. Scoring runs
  in its own task and never waits on the gate or delays execution.
- The result arrives as `AgentEvent::CommandScored { proposal_id, safety_pct,
  confidence, model, cost_usd, unavailable }`. Match it to its command by
  `proposal_id` (also on `CommandProposed`, unique within the process). It may
  come after the command's `CommandFinished`, but always before `Finished` /
  `Error`, and never after `Cancelled`.
- Any failure (timeout, HTTP error, unexpected response) is `unavailable:
  true`; the command is unaffected. The key is never part of an error.
- The decision model sees the command, the agent's explanation and the target
  description — the same data the session's LLM already has.

## Log sources — `LogSource` and `query_logs` (#579)

Centralised log stores (VictoriaLogs, OpenSearch/Elasticsearch, Loki) are
queried over their HTTP search APIs, straight from the embedder's process.
`[[log_sources]]` entries are `filar_core::LogSourceConfig` (validated by
`Config::load`; keys are referenced by `key_env` only).

```rust,no_run
# use std::sync::Arc;
# use filar_agent::{AgentBuilder, build_log_sources};
# use filar_core::{Config, StaticSecretProvider};
# fn example(builder: AgentBuilder, config: &Config) {
let secrets = Arc::new(StaticSecretProvider::new());
secrets.insert("FILAR_LOGS_VLOGS_PROD", "token-from-your-store");
let (sources, notes) = build_log_sources(&config.log_sources, secrets, config.tag_policies.clone());
for note in notes { eprintln!("{note}"); } // a source without key or adapter; never a key
let _agent = builder.log_sources(sources);
# }
```

- `LogSource` (trait, `filar_agent::logs`) — `config()`, `describe()` (query
  language and main fields for the prompt) and `async fn query(&LogQuery) ->
  Result<LogResult>`. `LogQuery` carries the query text **in the store's language**,
  a window `start..end` and `limit`; `LogResult` holds `LogLine`s (time,
  message, fields, cut flag) and a `truncated` flag. Adapters use `LogHttp`
  (timeout, auth, key scrubbing), `read_limited` (streamed body, connection
  dropped at the byte cap) and `cap_line`.
- `LogSources` is the tool: `AgentBuilder::log_sources` and
  `KubeAgent::log_sources` add `query_logs` and a prompt section listing the
  sources. Not in fleets. A source's `clusters` only says whose logs it
  holds (a prompt hint, and the link `pod_logs_history` uses); it does not
  restrict which tab may query it. The frame is filar's: no window → not sent; window
  over `max_window_hours` → refused; `limit` lowered to `max_lines`.
- Gate: confirmation in `always`/`explain`, none in `allowlist`/`never`;
  `[[tag_policies]]` matching a source's `tags` tighten it. No arbiter audit
  and no safety rating — it is not a shell command.
- The model gets a folded view (`fold_logs`): messages grouped after
  normalising numbers, UUIDs, hex ids and timestamps, with counts, first/last
  occurrence and a time distribution; then `redact_logs` (#573).
- Dropping or cancelling the query drops the HTTP request and closes the
  connection. Whether the store then stops the query depends on the backend
  and any proxy in front of it (VictoriaLogs documents that it does). Kinds without an adapter in the
  build are reported by `build_log_sources` and not offered.

## Upgrading to the next engine version (unreleased)

| Change | Breaks | What to do |
|--------|--------|------------|
| `FileTransfer` gained `canonicalize`, `owner`, `set_owner`, `open_write_private`, all with default bodies; new `FileOwner`, `replace_content()`, `Replacement`, `ReplaceOutcome`, `ReplaceError`, `MetadataLoss` (#824) | Nothing — additive, `Metadata` is unchanged | An implementation of your own needs the four methods only to be used with `replace_content()`; the defaults report "not supported" |

## Upgrading to `engine-v3.8.1`

| Change | Breaks | What to do |
|--------|--------|------------|
| `background::JobSnapshot` gained `explanation: String` and `times: JobTimes`; new `background::{JobTimes, start_job_explained}` (#821) | `JobSnapshot` literals | Add both fields (`JobTimes::starting_now()`). `JobTimes` holds moments (`started`, `started_at`, `finished`, `last_output`, `last_poll`), so a snapshot of a quiet job equals the previous one: measure ages when drawing. A remote job's `finished` is the poll that saw it ended. `start_job` and `start_job_with_secrets` are unchanged |

## Upgrading to `engine-v3.7.0`

`Config` has a new `slash_aliases: Vec<SlashAlias>` field (#727).
Struct literals without `..Config::default()` need `slash_aliases: Vec::new()`.
See [Slash-command aliases](#slash-command-aliases-slash_aliases-727) for
validation and how the TUI resolves aliases.

## Upgrading to `engine-v3.6.0`

Database support adds `SshTunnel`, PostgreSQL and MySQL executors, the SQL
gate and `[[db_targets]]` configuration. See the SSH tunnel, PostgreSQL,
MySQL / MariaDB, SQL gate and Database target configuration sections for
the API, feature flags and integration details.

## Upgrading to `engine-v3.5.0`

Network-device support adds prompt-based SSH execution, vendor profiles,
`[[net_targets]]` configuration, network agent mode and read-only device fleets.
See [Network devices](#network-devices--promptexecutor-712) and
[Network target configuration](#network-target-configuration-net_targets-713)
for the public API, configuration and integration details.

## Upgrading to `engine-v3.4.0`

| Change | Breaks | What to do |
|--------|--------|------------|
| `HostGroupPolicy::Canary` and `HostGroupPolicy::as_str()`; new `filar_core::{CanarySettings, CanaryRequirement}`; `HostGroup` gained `canary: CanarySettings` (flattened: `canary_host`, `canary_requires`, `stage_confirm`); `HostGroup::validate_canary_membership(&[SshTarget])`, `filar_core::validate_canary_hosts(&[HostGroup], &[SshTarget])`; `is_read_only_target` is also true for canary members (#701) | Exhaustive matches on `HostGroupPolicy` need a `Canary` arm; `HostGroup` literals without `..HostGroup::default()` need `canary`; a target that is only in a canary group is now wrapped in `ReadOnlyExecutor` by callers of `is_read_only_target` | Add `canary: CanarySettings::default()`. The policy by itself permits nothing: canary members stay read-only in tabs and in the fleet until the canary gate lands. `Config::load` rejects an empty `canary_host`, a kube canary group, `stage_confirm = false` and a `canary_requires` list without `exit-zero`; membership is not checked there, because the session's targets may come from elsewhere — call `validate_canary_hosts(groups, session_targets)` before connecting |
| `fleet_gate::{fleet_gate_for, FleetGateContext, fleet_confirm_mode}`; `filar_agent::fleet_write::{FleetWritePlan, FleetStage, FleetStageKind, SnapshotSpec, StopCondition}` (#702) | Nothing — additive; `fleet_gate(command)` keeps the read-only behaviour (`fleet_gate_for` with `FleetGateContext::read_only()`) | To gate a canary fleet, pass the group's policy and `fleet_confirm_mode(tab_mode, tag_policies, member_tags)`; `Ask(PerHost)` means every host is approved on its own, and every stage of a `FleetWritePlan` gets its own confirmation. A read-only group still refuses every write, and members stay behind `ReadOnlyExecutor` |
| `FleetExecutor::with_write_connector`, `run_canary`, `run_rest`, `run_write_plan`; `fleet_exec::WriteRun`; new module `fleet_canary` (`CanaryReport`, `CanaryVerdict`, `CanaryStop`, `CANCEL_NOTE`, `snapshot_diff`); `FleetView` gained `canary: Option<CanaryReport>` and `FleetView::canary_only` (#703) | `FleetView` literals without `..` need `canary` | Add `canary: None` for a read. To run a canary write, give the executor an **unwrapped** connector with `with_write_connector` (refused for any non-canary group), call `run_canary` only after the user approved stage 1 and `run_rest` only after stage 2 was approved in a window that showed the `CanaryReport`; `run_write_plan` takes that stage-2 confirmation as a callback. Hand the model `CanaryReport::headline()` and the stage-2 fold, never the report's output or snapshots. A cancel stops the stage and undoes nothing |
| `AgentBuilder::canary_fleet(CanaryFleet)`, `filar_agent::CanaryFleet::new(executor, &fleet, tag_policies)`; `CommandConfirmer::confirm_hosts` (default method); `AgentEvent::FleetChanged { trace }`; `FleetWritePlan::excluding` (#704) | Exhaustive matches on `AgentEvent` need a `FleetChanged` arm | A confirmer that cannot drop hosts needs nothing: `confirm_hosts` falls back to `confirm` and approves all or none. To let the user leave hosts out of stage 2, override it and return the approved subset (`None` = deny). Show `FleetChanged` in the feed and export like `ClusterChanged`; per-host audit records come from the fleet views — a `FleetView` with `canary: Some(_)` and no groups is stage 1's canary-only view |
| `FleetStatus` gained `canary: bool`; `CanaryReport::state_cell()`; the fleet executor reports status during both canary stages (#705) | `FleetStatus` literals need `canary` | Add `canary: false`. While stage 1 runs, the executor's status observer gets `canary: true` with `answering` 0 then 1 over the whole fleet; stage 2 counts the canary as already answered |
| `WinrmTarget`, `WinrmTransport`, `WinrmAuth`, `WinrmPasswordSource`, `Config::winrm_targets` / `winrm_target(name)` and the WinRM default constants (#707) | `Config` literals without `..Default::default()` need `winrm_targets`; configurations with a cross-kind duplicate name, Basic over HTTP or a CA file over HTTP now fail load | Add `winrm_targets: Vec::new()` unless using the default. Opt in with `[[winrm_targets]]`; passwords come only from the selected external source. HTTPS verification is mandatory, `ca_file` only adds a trusted root, and this change does not provide an executor |
| `WinrmExecutor` under the `winrm` feature (#708) | Nothing for consumers not enabling `winrm`; those that do gain `reqwest`/`sspi`/`quick-xml` in the tree | Opt in with `features = ["winrm"]`. Construct with `WinrmExecutor::new(target, secrets)`; passwords resolve through the `SecretProvider` at connect time. One persistent shell per executor — call `close()` to delete it. Session-establishment failures retry the connection once; failures after a command may have started are reported as indeterminate and never retried |
| `AgentBuilder::winrm_mode(info)` / `arbiter_winrm_context(info)`; `ArbiterContext` gained `winrm: Option<String>`; `OsFamily::Windows` (key `windows`, `OsFamily::KEYS` now has four entries); `OsFamilyProbe::for_windows_transport()`; `tools::BACKGROUND_JOB_TOOLS` (#710) | `ArbiterContext` literals need `winrm`; exhaustive `match`es on `OsFamily` need a `Windows` arm | Add `winrm: None` for non-WinRM targets. Pair `winrm_mode` with a `WinrmExecutor`: it sets the PowerShell system prompt, PowerShell secret syntax and the arbiter target, and the agent neither offers nor runs background-job tools there (their runner is POSIX-only). A WinRM host's family is `Windows` from the transport — `for_windows_transport()` never sends a command |

`CommandExecutor` and `LlmClient` are unchanged.

## Upgrading to `engine-v3.2.1`

| Change | Breaks | What to do |
|--------|--------|------------|
| `AgentEvent::CommandFinished` and `AgentEvent::Cancelled` carry `proposal_id: Option<u64>`; `Cancelled` is now a struct variant; `fleet_view::ViewGroup` gained `exits: Vec<Option<i32>>` (#698) | `Cancelled` patterns/literals and `CommandFinished`/`ViewGroup` literals without `..` need the new fields | Match `Cancelled { .. }`; add `proposal_id` (the originating proposal, `None` for a user shell escape) and `exits` (per-host exit codes, `None` for a host that did not answer) |
| `AgentEvent::CommandProposed` gained `confirm_mode`; new `AgentEvent::CommandRefused { proposal_id, reason }`; `ChainSecretProvider::links()` (#698 review) | `CommandProposed` patterns without `..` and hand-built literals need `confirm_mode`; `CommandRefused` breaks nothing — `AgentEvent` is `#[non_exhaustive]` | Add the agent's effective (tag-policy-floored) `confirm_mode`; handling `CommandRefused` is opt-in — add an arm only if you want to surface a gate refusal (no finish follows it) |
| `fleet_view::FleetView` gained `source: OperationId`; `FleetView::build` takes the source composition id (#698 review) | `FleetView` literals without `..` need `source`; `build` callers need the extra argument | Pass the frozen composition the run was reopened from (the tab's fleet id); `operation` stays the fresh per-run id used for ordering and deduplication |
| `filar_core::AuditConfig`, new field `Config::audit`; `audit::ensure_writable_dir`, `audit::apply_retention` (#699) | `Config` literals without `..Default::default()` need `audit`; the helpers are additive | Add `audit: AuditConfig::default()` (journal off); opt in with `enabled: true`. `validate()` names the offending field, `resolve_dir()` falls back to the OS data directory, `ensure_writable_dir` is a hard start-up check and `apply_retention` prunes old journal files (never the current day's) |
| `audit::AuditRecord` gained `run_id: Option<String>` (#700 review) | `AuditRecord` literals without `..` need the field; readers are unaffected (`serde(default)`) | Add `run_id: None`, or stamp a per-process-run id when writing — `session_id` restarts each run, so the Ctrl+S session tail matches on `run_id` too |
| `SecretSubstitutingExecutor` sets a real shell variable instead of splicing the value into the command text; new `ShellSyntax` (`Posix` default, `PowerShell`), `SecretSubstitutingExecutor::with_syntax`, `filar_transport::referenced_secrets`, `filar_transport::referenced_secrets_for_syntax`, `filar_transport::mask_spans`, `filar_transport::match_spans`, `filar_transport::powershell_quote`, `filar_agent::background::start_job_with_secrets` (#749) | Nothing compiles differently — `new()` keeps the POSIX behaviour; commands that relied on the value being visible inside single quotes now see the literal placeholder (the shell expands the reference itself) | Wrap with `with_syntax(ShellSyntax::PowerShell)` when the inner executor is a Windows local PowerShell; double-quote references (`"$FILAR_SECRET_N"`) when passing the value as literal data so word splitting and glob expansion cannot alter it — an unquoted reference is only equivalent where neither applies. `'…$FILAR_SECRET_N…'` stays literal by design. A secret is set whenever its name occurs as a whole word anywhere in the command (a bare `os.environ["FILAR_SECRET_N"]` counts; PowerShell matches the name case-insensitively, POSIX exactly); a read-only target therefore refuses any command mentioning a secret — the envelope is not allowlisted, the same stance the fleet gate takes by name |
| Secret values in output, errors, the audit journal, session exports and `redact_secrets` are masked to the display marker `‹secret FILAR_SECRET_N›` instead of the `$FILAR_SECRET_N` placeholder; new `filar_core::secret_marker`, `filar_core::contains_secret_marker` (#750) | Nothing compiles differently; text that matched the old `$FILAR_SECRET_N` mask (parsers, tests, prompts) sees the marker instead. An unsubstituted `$FILAR_SECRET_N` literal in output now stays as-is — the two cases are distinguishable | Build markers with `secret_marker(name)` (one format product-wide); never parse the marker as a value. A command containing a marker is refused before execution on every path — foreground tool dispatch (`execute_tool_call_with_meta`), `SecretSubstitutingExecutor::run` and `start_job_with_secrets` — with an explanation for the model; do not retry it verbatim. `redact_secrets` is idempotent: repeated passes (the TUI redacts, then `AuditWriter::append` redacts again with the same snapshot) leave existing markers intact. Audit records already written with the old `$FILAR_SECRET_N` mask are not rewritten |
| New `AgentEvent::LoopStopped(LoopStop)` and `filar_agent::LoopStop` (`Repeating { command, times }`, `IterationLimit { max }`, `line()`); `Agent::run` / `KubeAgent::run` no longer return `Err("…exceeded maximum iterations…")` (#753) | Nothing compiles differently — `AgentEvent` is `#[non_exhaustive]`. Behaviour: a turn that proposes the same command three times (`run_command`/`start_background_job` by normalised command; a Kubernetes call by tool + arguments without the explanation) or runs out of iterations emits `LoopStopped`, makes one more request **with no tools** and returns that text as `Ok`; if that request fails the turn returns `Ok("")` (a cancellation is still `Err`) | Show `LoopStop::line()` as a system line; code that treated the iteration-limit `Err` as the end of a runaway turn now gets `Ok` with a summary — check for `LoopStopped` instead |

`CommandExecutor` and `LlmClient` are unchanged.

## Upgrading to `engine-v3.0.7`

| Change | Breaks | What to do |
|--------|--------|------------|
| `extract_replay_plan`, `parse_replay_plan`, `ReplayPlan`, `ReplayStep`, `ReplayPlanOutcome`, `REPLAY_PLAN_SYSTEM_PROMPT`, `MAX_REPLAY_RUNBOOK_BYTES`, `SECRET_PLACEHOLDER` (#667) | Nothing — additive; `LlmClient` is unchanged | To replay a runbook, show the plan first and send every step's command through your confirmation gate; never hand a `needs_secret` step to the agent |
| `replay_step_message`, `parse_step_verdict`, `StepVerdict`, `RUNBOOK_REPLAY_PROMPT`, `AgentBuilder::runbook_replay` (#669) | Nothing — additive; off by default, the prompt and tools are unchanged without it | Send one step per turn with the flag on; never send a `needs_secret` step; pause after each step |
| `generate_fleet_runbook` text starts with `FLEET_RUNBOOK_MARKER` on its own line (#667) | Only code that compares a fleet runbook's text exactly | Strip the first line if you need the bare text; it is an HTML comment, so rendered markdown hides it |
| `WorkloadInfo::{generation, observed_generation, replicas}`; `ClusterApi::get_workload` (default: reads `list_workloads` and picks by name) (#657) | Struct literals of `WorkloadInfo` need the three new fields; other `ClusterApi` implementations compile unchanged | Fill them from `metadata.generation`, `status.observedGeneration` and `status.replicas`; a missing value is `None`, not zero. Override `get_workload` if a `get` right must replace `list` |
| `DeleteTarget::Names` now holds `Vec<PinnedName>` (was `Vec<String>`); `PinnedName { name, uid }`, `DeleteOutcome::Recreated`, `DeletedObject::uid`, and the delete call's `names: Option<Vec<PinnedName>>` (#659) | Constructing `DeleteTarget::Names` or that write call with plain strings no longer compiles; exhaustive matches on `DeleteOutcome` need `Recreated` | Wrap names with `PinnedName::unpinned` or carry the dry run's UID; treat `Recreated` as left untouched and never retry it by name |

## Upgrading to `engine-v3.0.5`

| Change | Breaks | What to do |
|--------|--------|------------|
| `kube_call_confirmation_decision`, `KubeToolCall::may_change_application_state`, `pod_http::is_diagnostic_path` (#643) | Nothing — additive; `kube_confirmation_decision` is unchanged but does not see the call | If you offer `pod_http_get`, use `kube_call_confirmation_decision`: it asks for any path outside the diagnostic list in every mode |
| `ClusterWriteApi` (apply, scale, rollout restart/undo, delete; every method with `dry_run`), `KubeClusterApi` implements it; `ObjectKind`, `ObjectRef`, `AppliedObject`/`ApplyAction`, `SecretKeyChange`/`SecretKeyState`, `ScaleKind`/`ScaleOutcome`, `RestartKind`, `WriteOutcome`, `UndoOutcome`, `DeleteTarget`/`DeleteOptions`/`Propagation`/`DeleteOutcome`/`DeletedObject`, `parse_manifest`, `hide_secret_values`, `SECRET_HIDDEN`, `FIELD_MANAGER` (#638) | Nothing — additive; `ClusterApi` is unchanged and stays read-only | Writes go through `ClusterWriteApi` behind your own confirmation gate; never hand it to fleets or read-only paths. Objects the write methods return never carry `Secret` values and submitted values in server errors are masked; `parse_manifest` returns your manifest as given, values included |
| `AgentEvent::ClusterChanged`, `KubeAgent::cluster_writer`, `filar_agent::kube_write` (`KubeWriteCall`, `kube_write_confirmation_decision`, `preview`, `execute`, `diff`, `trace_line`), `build_kube_write_system_prompt`, `WritePreview::pin`, `AppliedObject::status_is_content` (#639) | `AgentEvent` is `#[non_exhaustive]`: nothing for matches with a wildcard. `AppliedObject` gains `status_is_content`: struct literals of it need the field | Pass `cluster_writer(Some(api))` to a cluster tab that may write; show `ClusterChanged` traces in your feed. Every write is dry-run and confirmed in every mode |
| `DeletedObject::live`, `DeletionImpact` (with `contents_incomplete`), `ClusterWriteApi::deletion_impact` (default: nothing known), `WritePreview::cluster_scoped` (#642) | Struct literals of `DeletedObject` need `live`; of `WritePreview`, `cluster_scoped` | Add `live: None`; implement `deletion_impact` only if your API can read what a delete takes with it |
| `SecretInfo`, `SecretKeyInfo`, `TlsCertificateInfo`, `SecretRef`, `parse_certificate`; `ClusterApi::list_secrets` / `get_secret` (default `Unsupported`) / `pod_secret_refs` (default empty); `KubeResourceKind::Secret` (#646) | Exhaustive `match` on `KubeResourceKind` needs the `Secret` arm; other `ClusterApi` implementations compile unchanged | Add the arm; implement the secret methods only if your API can read Secrets — and never return values |

`CommandExecutor` and `LlmClient` are unchanged.

## Upgrading to `engine-v3.0.2`

| Change | Breaks | What to do |
|--------|--------|------------|
| `KubeExecutor`, `KubeExecConfig`, `KubeExecEvent` under the `kube` feature; `PodRef`, `PodSelector`, `PodLimits` and `KubeCluster::describe_pod` in `filar-core` (#563) | Nothing — additive; `CommandExecutor` and `LlmClient` are unchanged | Use `KubeExecutor` wherever a `CommandExecutor` is expected for a pod shell |
| `AgentBuilder::kube_pod_mode` / `arbiter_kube_pod_context`, `KubePodTarget`, new field `KubernetesArbiterTarget::pod` (#564) | Struct literals of `KubernetesArbiterTarget` need `pod` (`None` for a cluster tab); `KubernetesArbiterTarget::new` is unchanged | Prefer `KubernetesArbiterTarget::new` / `::pod`, or add `pod: None` |
| `filar_core::KubePodSnapshot`, new field `KubeSessionSnapshot::pod` (#565) | Struct literals of `KubeSessionSnapshot` need `pod` (`None` for a cluster tab); saved sessions without it deserialize as cluster tabs | Add `pod: None`, or `Some(KubePodSnapshot { pod, container })` for a pod tab |
| `KubeInteractive`, `KubeExecutor::open_terminal` under the `kube` feature (#577) | Nothing — additive; `InteractiveTerminal` is unchanged | Use `open_terminal(cols, rows)` for an interactive TTY shell in the executor's pod |
| `ClusterApi::pod_http_get`, `PodHttpRequest`/`PodHttpResponse`, `ContainerPortInfo`, new fields `ContainerInfo::ports` and `KubeCluster::diagnostic_ports`, tool `pod_http_get` (#578) | Struct literals of `ContainerInfo` need `ports`; `KubeCluster` literals without `..Default::default()` need `diagnostic_ports`; other `ClusterApi` implementations get a default `Unavailable` | Add `ports: Vec::new()` / `diagnostic_ports: Vec::new()`; implement `pod_http_get` only if your API can port-forward |
| `filar_core::LogSourceConfig`/`LogSourceKind`/`LogAuth`, new field `Config::log_sources`; `filar_agent::logs` (`LogSource`, `LogSources`, `build_log_sources`, tool `query_logs`), `AgentBuilder::log_sources`, `KubeAgent::log_sources` (#579) | `Config` literals without `..Default::default()` need `log_sources` | Add `log_sources: Vec::new()`; opt in with `build_log_sources` |
| New `LogSourceConfig` fields `time_field`, `fields`, `ca_file`, `k8s_fields`; `K8sFieldPreset`/`K8sFields` and the OpenSearch/Elasticsearch adapter (#581) | `LogSourceConfig` literals without `..Default::default()` need the new fields | Use `..Default::default()` or populate the fields; private CAs are added to verification, never used to disable it |
| `LogResult::series` and `LogSeries` for Loki metric queries (#582) | `LogResult` literals need `series`; `LogResult` no longer implements `Eq` because series contain `f64` | Add `series: Vec::new()` or `..Default::default()`; use approximate comparison for metric values |
| `filar_agent::logs::k8s` (`pod_logs_history`, `build_scope_query`, `PodScope`/`PodPick`, `FleetLogMember`), `LogSources::process_pod_logs_history` / `process_fleet_pod_logs` / `linked`; `AgentBuilder::kube_pod_mode` keeps the pod for it (#583) | Nothing — additive | Pass log sources to `KubeAgent` in fleets too: it offers `pod_logs_history` there and never `query_logs` |
| `AgentEvent::LogQueryFinished` (UI-only details of a log query: source, language, query, window, line count, truncated, raw lines) emitted before the matching `CommandFinished` (#584) | Nothing — `AgentEvent` is `#[non_exhaustive]` | Show it or ignore it; it never reaches the model |
| `KubeClusterApi::create_debug_container`, `DebugContainerSpec`, `debug_container_name`; new fields `KubeCluster::debug_images` and `KubePodTarget::debug_target` (#576) | `KubeCluster` literals without `..Default::default()` need `debug_images`; `KubePodTarget` built by `new` is unchanged | Add `debug_images: Vec::new()`; use `with_debug_target` for a debug container |
| `filar_agent::background::reset_log_dir(session_id)` (#599) | Nothing — additive | Call it after replacing a session's target so the next background job probes the new target's writable log directory |

`CommandExecutor` and `LlmClient` are unchanged.

## Upgrading to `engine-v3.0.0`

| Change | Breaks | What to do |
|--------|--------|------------|
| `KubeCluster`, `Config::kube_clusters`, `Config::kube_cluster(name)`, `KubeCluster::describe(namespace)`, `DEFAULT_KUBE_REQUEST_TIMEOUT_SECS`, `MAX_KUBE_REQUEST_TIMEOUT_SECS` (#562) | Nothing in the API — additive (struct literals of `Config` use `..Default::default()`) | Opt in: `[[kube_clusters]]` names a kubeconfig context plus namespaces |
| `Config::load` rejects duplicate target names — across `[[ssh_targets]]` and `[[kube_clusters]]`, **including two SSH targets with the same name** (#562) | Existing **configurations**, not code: a config with duplicate SSH target names loaded before and now fails at startup, even without any `[[kube_clusters]]` | Rename duplicated targets so every name is unique before upgrading |
| `ClusterApi`, `KubeClusterApi`, read-only cluster result types and the default `kube` transport feature (#572) | Dependency footprint for consumers using default features; no Rust API break | Disable default features for SSH-only/mobile builds, or enable only `kube` for cluster access |
| `KubeToolOutput`, `redact_logs`, redaction markers and `KubeCluster::reveal_env` (#573) | Nothing — additive (struct literals of `KubeCluster` use `..Default::default()`) | Pass Kubernetes objects/logs through `KubeToolOutput::redact_for_model` before giving them to a model |
| `KubeToolExecutor`, six `k8s_*` tool definitions, typed calls/results, cluster prompt and Kubernetes arbiter context (#574) | `ContainerInfo` and `ArbiterContext` struct literals need the new resource-map / `kubernetes` fields; `CommandExecutor` and `LlmClient` are unchanged | Use `..` where practical, or populate the new fields; route cluster model output through `KubeToolExecutor` |
| `FleetTarget::{Ssh, KubePod, KubeCluster}` and secret-free fleet snapshots (#567) | `FleetMember::target()` returns `&FleetTarget`; `HostConnector` and `FleetOperation::restore` use `FleetTarget`; `FleetSnapshot::hosts` is replaced by `targets`; target/member names and credential participant lists are owned `String` labels | Match the target variant in connectors and restore code; owned labels include Kubernetes scope; legacy session `hosts` arrays still deserialize as SSH targets |
| `KubeFleet` and its typed approval/report API (#568) | Exhaustive matches on `CoreError`, `HostRun` and `HostState` need the new Kubernetes variants; the fleet API itself is additive | Handle access denial, disappearance/unavailability and typed text answers; use one `KubeFleetApproval` per exact frozen-fleet call |
| `KubeAgent::new_fleet`, `KubeFleetObserver`, `KubeFleet::from_operation` and `KubeFleetReport::{view,status}` (#569) | Nothing — additive | Opt in to present frozen Kubernetes fleet results and restore exact membership without rediscovery |

`CommandExecutor` and `LlmClient` are unchanged.

## Upgrading to `engine-v2.0.7`

| Change | Breaks | What to do |
|--------|--------|------------|
| `AgentEvent::CommandProposed::proposal_id: u64` added (#549) | Constructing the event by hand; patterns without `..` | Add `..` to patterns; keep the id if you show safety ratings |
| `AgentEvent::CommandScored` added (#549) | Nothing — `AgentEvent` is `#[non_exhaustive]` | Handle it to show the rating next to the command |
| `RiskScorerConfig::warn_below` / `danger_below` (display thresholds) and `impl Default for RiskScorerConfig` (#551) | Struct literals without `..Default::default()` | Add `..Default::default()` |
| `ChatLogprobScorer`, `RiskScorerKind::ChatLogprobs` (#550); `RiskScorerKind` is `#[non_exhaustive]` | Exhaustive matches on `RiskScorerKind` | Add a `_` arm |
| `RiskScorer`, `RiskInput`, `RiskScore`, `DecisionsApiScorer`, `build_risk_scorer`, `AgentBuilder::risk_scorer`; `RiskScorerConfig`, `RiskScorerKind`, `Config::risk_scorer` (#549) | Nothing — additive (struct literals of `Config` use `..Default::default()`) | Opt in; see the safety-rating section |

`CommandExecutor` and `LlmClient` are unchanged.

## Upgrading to `engine-v2.0.5`

Nothing breaks: `CommandExecutor`, `LlmClient` and the existing traits are
unchanged — file transfer is a new, separate trait.

| Change | Breaks | What to do |
|--------|--------|------------|
| `FileTransfer`, `LocalFileTransfer`, `SftpFileTransfer`, `copy()`, `CopyObserver`, `CopyReport`, `CopyEvent`, `CopySource`, `OverwriteDecision`, `EntryKind`, `Metadata`, `DirEntry`, `PathStyle`, `PART_SUFFIX`, `OLD_SUFFIX`, `SshExecutor::open_sftp()` added (#532–#534) | Nothing — additive | Opt in where a client moves files between the local disk and SSH hosts; remote writes only on an explicit user action (see the file-transfer section and the #531 exception) |

## Upgrading to `engine-v2.0.4`

| Change | Breaks | What to do |
|--------|--------|------------|
| `ChatBlock::Command::tool: Option<ToolInvocation>` added (#525) | Struct literals and exhaustive patterns of `ChatBlock::Command` | `tool: None` where you build one by hand (or the `ToolInvocation` from `CommandProposed`); add `..` to patterns. Old session files load unchanged (`#[serde(default)]`) |
| `AgentEvent::CommandProposed::tool: ToolInvocation` added (#525) | Constructing the event by hand; patterns without `..` | Keep the tool on the chat block you create for the command |
| `ToolInvocation`, `SHELL_ESCAPE_EXPLANATION` exported from `filar-core` (#525) | Nothing — additive | — |

When you rebuild the model's history from your own chat blocks, replay a
command as what it was: an assistant message with `tool_calls` (the turn's
preamble text as its content) followed by one `ChatMessage::tool` result per
call — never as assistant text such as `Command: …\nOutput: …`. Models
imitate the history: commands written as text teach them to "run" commands by
typing them, with invented output and no confirmation (#525). The TUI's
`history_to_messages` is the reference. The agent loop additionally flags an
answer that writes a command and its output as text, and follows up once on
an answer that ends by announcing an action without a tool call.

## Upgrading to `engine-v2.0.3`

| Change | Breaks | What to do |
|--------|--------|------------|
| `ViewDropped::exit_code` and `ViewDropped::reason` added (#513) | Struct literals constructing `ViewDropped` | `exit_code: None, reason: None` where you build one by hand; reading an existing value is unaffected |
| `fleet_fold::Failure` and `DroppedHost::failure()`/`handle()` added (#513) | Nothing — additive | Opt in to show a failed host's exit code and first error line |

## Upgrading to `engine-v2.0.2`

| Change | Breaks | What to do |
|--------|--------|------------|
| `ComparedValue::Text` added (#505) | Exhaustive matches on `ComparedValue` | Handle the variant: a short plain-text answer (up to 10 lines / 1 KB) of a raw-text check, shown to the agent line by line |
| `InteractiveTerminal::foreground_cwd` (#499), `fleet_view::looks_binary` (#502) added | Nothing — additive | `foreground_cwd` defaults to `None`; override where the terminal can report the foreground process's directory |

## Upgrading to `engine-v2.0.0`

| Change | Breaks | What to do |
|--------|--------|------------|
| `Session::fleet: Option<FleetSnapshot>` added | Struct literals constructing `Session` | `fleet: None` for an ordinary session. Deserialised sessions are unaffected |
| `SessionMeta::fleet_group: Option<String>` added | Struct literals constructing `SessionMeta` | `fleet_group: None` |
| Fleet modules, `ReadOnlyExecutor`, `FleetOperation`, fleet checks, fleet runbook | Nothing — additive | Opt in where you need a fleet |
| `SshAuth::Key` gains `passphrase: Option<String>` (#480) | Struct literals and exhaustive patterns of `SshAuth::Key` | `SshAuth::Key { path, passphrase: None }`; patterns `SshAuth::Key { path, .. }`. Never (de)serialised |
| `MissingCredentials::NoPassphrase` added (#480); `AgentUnsupported` removed (#479) | Exhaustive matches on `MissingCredentials` | Handle the new reason; drop the removed one |

## Upgrading to `engine-v1.0.6`

Three changes to the public API. All three fail loudly at compile time except
the third, which is the one worth reading twice.

| Change | Breaks | What to do |
|--------|--------|------------|
| `ChatBlock::Summary` added | Exhaustive matches on `ChatBlock` | Send it to the model. See above — a `_ => None` arm here is a silent data loss |
| `summarise_history` returns `SummaryOutcome` instead of `Result<String>` | Direct callers | Match on `outcome.summary`; add `outcome.usage` to your cost accounting |
| `Session::folded_history` added | Struct literals constructing `Session` | `Vec::new()` for a fresh session. Build transcripts from it plus `messages` |

The first two stop the build. The third stops the build only if you construct
`Session` with a struct literal — if you deserialize sessions, it compiles and
runs, and your transcripts quietly lose the folded head.



`LlmConfig` supports optional parameters that are sent in the API request body:

| Field | Type | Range | Default |
|-------|------|-------|---------|
| `temperature` | `Option<f32>` | [0.0, 2.0] | `None` (provider default) |
| `top_p` | `Option<f32>` | (0.0, 1.0] | `None` (provider default) |
| `extra_body` | `Option<serde_json::Value>` | JSON object; non-objects are ignored | `None` |

All fields default to `None` — without them, the request body is byte-for-byte
identical to previous versions (backward compatible).

### extra_body merge rules

`extra_body` is merged into the JSON request body **after** serializing the base
fields. Only JSON objects are merged; non-object values are ignored with a
`warn!` log. Protected keys (`model`, `messages`, `tools`, `stream`) are also
ignored with a `warn!` log and cannot be overridden via `extra_body`. All
other keys (including `max_tokens`, `temperature`, `top_p`) are inserted or
overridden.

### Answers cut off by the output limit

`OpenAiCompatClient` completes an answer that ended with
`finish_reason: length` itself (#813) with up to three more requests per call
(a refused one counts; retries of transient network errors are apart, as
before). Each raises `max_tokens` ×4, up to 32768, and asks the same question
again if the answer is empty, or for the rest of a partial one. `on_delta` still receives every part once, and the
`LlmClient` signatures are unchanged. A single call may therefore cost several
requests: `ChatResponse::usage` is their sum, while an `Agent` emits one
`AgentEvent::TokenUsage` per request, the last one last. To keep the limit
fixed, set `max_tokens` (or `max_completion_tokens`) in `extra_body`. If the
answer still does not fit, its text ends with one `[filar: …]` remark; such
remarks are removed from the history before it is sent to the model.

### Config example

```toml
[llm]
model = "glm-5.2"
api_base_url = "https://open.bigmodel.cn/api/paas/v4"
max_tokens = 4096
temperature = 0.3
top_p = 0.9
[llm.extra_body]
thinking = { type = "disabled" }
```

### Provider-specific examples

- **GLM** (`thinking`): `{ "thinking": { "type": "disabled" } }`
- **OpenAI-compatible** (`reasoning_effort`): `{ "reasoning_effort": "low" }`
- **Ollama** (`options.num_ctx`): `{ "options": { "num_ctx": 8192 } }`

### Code example

```rust
use filar_core::LlmConfig;

let config = LlmConfig {
    model: "glm-5.2".into(),
    api_base_url: "https://open.bigmodel.cn/api/paas/v4".into(),
    max_tokens: 4096,
    temperature: Some(0.3),
    top_p: None,
    extra_body: Some(serde_json::json!({ "thinking": { "type": "disabled" } })),
};
```

## Using a local or third-party OpenAI-compatible model

`OpenAiCompatClient` is provider-agnostic: point `api_base_url` at any
OpenAI-compatible endpoint and supply the API key it expects. No code changes
are needed — only the config.

A local model served by [Ollama](https://ollama.com/) or LM Studio exposes an
OpenAI-compatible API at `http://localhost:11434/v1` (Ollama) or
`http://localhost:1234/v1` (LM Studio). Local servers usually do not check the
key, but filar requires a non-empty value — pass any placeholder:

```toml
[llm]
model = "llama3.1"
api_base_url = "http://localhost:11434/v1"
max_tokens = 4096
temperature = 0.3
```

```rust
use filar_core::LlmConfig;

let config = LlmConfig {
    model: "llama3.1".into(),
    api_base_url: "http://localhost:11434/v1".into(),
    max_tokens: 4096,
    temperature: Some(0.3),
    ..Default::default()
};
// Prefer a [[llm_profiles]] entry with key_env = "" (keyless); do not send a dummy key.
```

### Choosing the API key environment variable

By default the key is read from `FILAR_LLM_API_KEY` (the former name
`GLM_API_KEY` is still read as a fallback). A profile can override this with
`key_env` so each provider uses its own variable.

**Empty `key_env`** means the profile is keyless (local / air-gapped servers):
no key is resolved and the HTTP client does not send `Authorization`.

```toml
[[llm_profiles]]
name = "ollama"
model = "llama3.1"
api_base_url = "http://localhost:11434/v1"
key_env = ""                    # keyless — no Authorization header
temperature = 0.3
```

```toml
[[llm_profiles]]
name = "local-with-dummy"
model = "llama3.1"
api_base_url = "http://localhost:11434/v1"
key_env = "OLLAMA_KEY"          # non-empty: key required (env / keyring)
temperature = 0.3
```

Select it at launch with `--llm ollama` (or `Config::select_llm(Some("ollama"))`).

## Audit journal — `AuditRecord` / `AuditWriter` (#696)

`filar_core::audit` records command decisions as a local append-only JSONL
journal. Nothing leaves the machine: the writer only touches the file system.

- `AuditRecord` — one decision: `ts` (UTC RFC 3339), `session_id`, `target`
  (`AuditTarget`: kind, name, host, tags), `command`, `explanation`,
  `destructive`, `decision` (`AuditDecision`: approved / denied / auto /
  cancelled), `decision_source` (`AuditDecisionSource`: user / allowlist /
  never / policy), `risk_score`, `arbiter_verdict`, `arbiter_reason`,
  `arbiter_model`, `exit_code`, `duration_ms`, `proposal_id`, `run_id`
  (#700 review — identifier of the process run that wrote the record;
  `session_id` alone is a process-local tab counter and repeats across
  runs). Optional fields are `None` when the information was not available;
  records written before `run_id` existed carry `None` and the field is
  omitted from their serialization, so chained journals stay verifiable.
- `AuditWriter` — append-only writer. Files live in
  `dirs::data_local_dir()/filar/audit/` (`audit::default_dir()`), named
  `audit-<YYYY-MM-DD>.jsonl` from the record timestamp; when a file would
  exceed the size limit (`DEFAULT_AUDIT_MAX_BYTES`, 10 MiB) the writer rolls
  over to `audit-<YYYY-MM-DD>.<n>.jsonl`. Existing files are never rewritten.
  Sizes are checked against the file system (another writer's appends are
  seen), and a file whose last line is incomplete (a torn write) is
  preserved as-is and skipped in favour of a new indexed file.
- Secret values are masked before the line is written: pass the session's
  secret snapshot to `append` and known values become their slot names
  (`$FILAR_SECRET_*`) or `<secret>` — a value never reaches the disk.
  **Masking contract:** `append` takes an `Option<&StaticSecretProvider>` —
  an enumeration-complete snapshot of every secret resolved in this session;
  its keys are the masking scope. Build one with
  `audit::secret_snapshot(provider)` from a provider that enumerates the
  session's resolved secrets; it is fail-closed: if a listed name cannot be
  read (a vault locked after the value was resolved) it returns `Err` before
  anything is written. Completeness is the caller's responsibility: a
  non-enumerable store (e.g. `KeyringSecretProvider`) yields an empty
  snapshot that masks nothing — for such stores the caller must supply the
  names it resolved in this session explicitly
  (`StaticSecretProvider::with_secrets`).
- A write failure is returned as `Err`; the caller logs a warning and keeps
  going. Auditing never blocks or fails a command.
- `append` performs synchronous file I/O (the core crate is runtime-agnostic);
  async callers should offload it via `tokio::task::spawn_blocking` — the TUI
  collector does exactly that (#698, see below).
- `audit::read_records(path)` reads a file back in order; a malformed line
  is an error naming its number.
- `audit::journal_files(dir)` lists the well-formed journal files of a
  directory, oldest first (date, then numeric rollover index); a missing
  directory is an empty list, malformed names are skipped (#700).

```rust
use filar_core::{AuditDecision, AuditDecisionSource, AuditRecord, AuditTarget, AuditWriter};

let mut writer = AuditWriter::open_default()?;
let record = AuditRecord::new(
    "session-123",
    AuditTarget { kind: "ssh".into(), name: "web-1".into(), host: None, tags: vec![] },
    "systemctl restart nginx",
    AuditDecision::Approved,
    AuditDecisionSource::User,
);
// `secrets` is the session's secret snapshot (None = no known secrets);
// build it from the session provider with `filar_core::secret_snapshot`.
let secrets: Option<filar_core::StaticSecretProvider> = None;
writer.append(&record, secrets.as_ref())?;
# Ok::<(), filar_core::CoreError>(())
```

The hash chain (#697) is opt-in: `AuditWriter::new(dir).with_hash_chain(true)`
(default off, so existing journals keep their shape). Each journal file
carries its own chain: `prev_hash` of the first record is `GENESIS_HASH`
(64 hex zeros), every next record links to the previous record's `hash` —
SHA-256 (hex) of the record's canonical JSON without the `hash` field
(`prev_hash` included; masking happens before hashing). A file written in
the other chain mode is never extended (#699 review): the writer rolls over
to a new indexed file for the same date, so toggling the chain between runs
neither drops records nor mixes hashed and unhashed lines in one file —
existing lines are never rewritten. `filar_core::verify_chain(&records)` returns a
`ChainVerifyReport { records_checked, outcome }` with `ChainOutcome::Disabled`
(no hash fields at all), `Intact`, or `Broken { record, reason }` — the first
modified/deleted/reordered/inserted record (1-based record number; blank
lines are skipped). Tail truncation (dropping the
last records) is not detectable without an external anchor. Concurrent
writers are not serialized (as with the plain writer, #696): interleaved
appends can fork the chain, which verification then reports as broken.
The config switch `[audit].hash_chain` (#699) turns the chain on for the
TUI journal (see the configuration section below).

CLI: `filar audit verify [--path <file>]` — read-only check; without
`--path` it verifies every `audit-*.jsonl` in `audit::default_dir()`.
Exit codes: 0 — no errors (including "chain disabled"), 1 — corruption or
unreadable journal, 2 — usage error.

```rust
let mut writer = filar_core::AuditWriter::new("journal-dir").with_hash_chain(true);
let record = filar_core::AuditRecord::new(
    "session-123",
    filar_core::AuditTarget { kind: "ssh".into(), name: "web-1".into(), host: None, tags: vec![] },
    "uptime",
    filar_core::AuditDecision::Approved,
    filar_core::AuditDecisionSource::User,
);
let path = writer.append(&record, None)?;
let records = filar_core::audit::read_records(&path)?;
let report = filar_core::verify_chain(&records)?;
match report.outcome {
    filar_core::ChainOutcome::Intact => println!("{} records, chain OK", report.records_checked),
    filar_core::ChainOutcome::Disabled => println!("chain disabled"),
    filar_core::ChainOutcome::Broken { record, reason } => println!("record {record}: {reason}"),
}
# Ok::<(), filar_core::CoreError>(())
```

### Configuration — `[audit]` (#699)

The journal is opt-in. `Config::audit` (`filar_core::AuditConfig`,
`#[serde(default)]`) carries:

- `enabled: bool` — default `false`; when off, the TUI spawns no collector
  and writes nothing.
- `path: Option<PathBuf>` — journal directory; `None` (the default) means
  `audit::default_dir()` (the OS local data directory, see
  `docs/PLATFORM_NOTES.md`). An empty string is rejected by name.
- `retention_days: u32` — default 30; at start-up `audit::apply_retention`
  deletes `audit-*.jsonl` files whose file-name date is strictly older than
  `today - retention_days`. Today's file is never deleted, malformed names
  (including impossible calendar dates like `2025-02-31`) are never
  touched, `0` disables pruning, and a per-file delete error only warns.
- `max_file_mb: u32` — default 10; the writer's rollover size
  (`AuditWriter::with_max_bytes`). `0` is rejected by name at config load.
- `hash_chain: bool` — default `false`; enables the per-file SHA-256 chain
  (`AuditWriter::with_hash_chain`). Switching the flag between runs rolls
  over to a new indexed journal file for the same date — chained and
  unchained records never share a file.

`AuditConfig::validate()` runs inside `Config::load` and names the
offending field (`audit: max_file_mb …`, `audit: path …`).
`resolve_dir()` returns the configured path or the OS default.
`audit::ensure_writable_dir(dir)` creates the directory and proves it
writable with a probe file that is removed again — any failure is a hard
error naming the path, so an unusable journal directory fails start-up
loudly instead of silently disabling the journal. The TUI runner calls it
before spawning the collector; retention itself is best-effort (a failure
warns and the session starts).

```rust
let mut audit = filar_core::AuditConfig::default();
audit.enabled = true;
audit.validate()?;
let dir = audit.resolve_dir()?;
filar_core::audit::ensure_writable_dir(&dir)?;
filar_core::audit::apply_retention(&dir, audit.retention_days)?;
let writer = filar_core::AuditWriter::with_max_bytes(
    &dir,
    audit.max_file_mb as u64 * 1024 * 1024,
).with_hash_chain(audit.hash_chain);
# Ok::<(), filar_core::CoreError>(())
```

### Event collection in the TUI (#698)

The TUI fills the journal from the events it already sees: one collector
task per process (`filar_tui::audit`) assembles records with a pure state
machine and appends them via `spawn_blocking` in arrival order, so the
event loop never blocks on file I/O and a write failure only warns. The
queue is bounded (1024 observations, `try_send` — a full queue drops the
observation with a warning), and shutdown drops the senders and drains the
task, so held records and a quit mid-confirm reach the disk.
Recorded: the proposed command (explanation, destructiveness, the agent's
effective confirm mode at proposal time — a tag policy may tighten it
below the tab's setting), the arbiter verdict and the risk rating
(matched by `proposal_id`), the user's decision and its source (Ctrl+Z and
quit read `denied`/`user`; an F2 mode switch aborts the confirm and reads
`cancelled`/`user`), cancellations (`cancelled`, matched to the proposal
the turn was working on — a cancellation naming an already-finished
command still journals the cancelled turn), policy refusals
(`denied`/`policy` — the typed `CommandRefused` event, or a leading
refusal string only when a shell-execution tool's command carries no
execution metadata), the execution result (exit code, duration), one
record per fleet host with that host's exit code and the arbiter verdict
(a pod member journals the pod's own address), dropped hosts noted with
their state and reason, and one record per cluster change with the dry-run
window text as its explanation. An outcome consumes only its own proposal
(`proposal_id` identity): a late finish of an older proposal never eats a
newer pending one. A fleet summary matches its own operation's kept
context by the composition id (`FleetView.source` — the executor reopens
the tab's frozen fleet with a fresh run id per execution, so the run id
alone would never match the proposal); contexts of one composition queue
in proposal order, bounded per composition and overall. With a risk
scorer configured, records wait for their rating; a rating stays keyed by
proposal id until the command finish consumes it, so a cluster write's
trace and its finish both carry it. The turn's end (`Finished`/`Error`)
releases anything still held, retires the finished-command context a
post-finish cancellation could name, and journals a proposal left without
an outcome as `cancelled`/`policy` with an outcome-unknown note — a denial
is never guessed.
The user's own `!cmd` shell escape is journaled too: no proposal precedes
it, so the record carries the target captured at command start and reads
`approved`/`user` (a failed escape keeps the error text as its
explanation); it is not an agent turn and synthesizes no turn end.
Secret values are masked per record from a fresh snapshot (fail-closed);
masking runs on the complete field values first, and only then are they
cut to the journal bound (2048 chars per field; a confirmation's dry-run
preview is bounded separately so long prose never eats it) — truncating
before masking could leave a secret's prefix unmasked. An intake field
larger than 16 KiB is omitted whole instead (`[omitted: too large to
redact safely]`), keeping the masking pass off unbounded text on the
event-loop side.
The runner builds the masking set as a `MaskingUnion` of the in-memory
substitution provider, the `[secret_provider]` chain's inner links
(`ChainSecretProvider::links()`, flattened — a first-wins chain handle
would mask only one value of a colliding name) and the env
`FILAR_SECRET_*` names — every link's value for a name is masked, even
when two links answer it differently, and a listed secret that cannot be
resolved aborts the write — and resolves it inside
`spawn_blocking` so a password-manager CLI link never stalls the reactor.
The journal is opt-in (#699): the runner spawns the collector only when
`[audit].enabled` is set, builds the writer from `max_file_mb` and
`hash_chain`, and fails start-up with a clear error when the journal
directory is unusable (see the configuration section above).

`AgentEvent::CommandFinished` gained `exit_code: Option<i32>` and
`duration_ms: Option<u64>` (#698) — the execution result the journal
records. Patterns without `..` and hand-built events need the two fields;
both are `None` when the command did not run or the executor reported no
value. `filar_agent::tools::execute_tool_call_with_meta` returns them
alongside the output string (`execute_tool_call` delegates to it).
`CommandFinished` and `Cancelled` also carry `proposal_id: Option<u64>`
(#698 review) — the originating proposal's id, `None` for the user's own
shell escape or a turn that had not proposed; `Cancelled` became a struct
variant. `fleet_view::ViewGroup` gained `exits: Vec<Option<i32>>`, the
per-host exit codes aligned with the group's members (`None` for a host
that did not answer), and `FleetView` gained `source: OperationId` — the
frozen composition the run was reopened from, while `operation` is the
fresh per-run id (order and deduplicate by it, attribute by `source`).
`CommandProposed` gained
`confirm_mode: filar_core::CommandConfirmMode` (#698 review) — the agent's
effective mode, which a tag policy may tighten below the tab's setting;
hand-built events need the field. The new `AgentEvent::CommandRefused
{ proposal_id, reason }` reports a command the gate refused before anyone
was asked — no confirmation window opened and no `CommandFinished`
follows; `AgentEvent` is `#[non_exhaustive]`, so only exhaustive matches
need a new arm. Proposal ids are tracked per run, so overlapping
`Agent::run` calls never cross-attribute a cancellation.
`ChainSecretProvider::links()` exposes the chain's inner providers in
resolution order, for a consumer (like the audit masking union) that must
see every link's value rather than the first the chain returns.
