# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

The engine crates (`filar-core`, `filar-transport`, `filar-agent`) are consumed
by external projects via git tags; `engine-v0.3.0` is the first stable
dependency point for embedders (see `docs/ENGINE_API.md`).

## [Unreleased]

## [3.8.2] - 2027-01-01

### Added

- File panels (Ctrl+G): `F3` or `v` views the file under the cursor, local or on an SSH host, with scrolling, line wrapping, search and a hex dump for binary files. The first 8 MB are read over SFTP and kept only in memory; control characters are shown, not obeyed. While the panels are open `F3` no longer opens the session list ([#823](https://github.com/devlawey/filar/issues/823)).
- Engine: `replace_content()` gives an existing file new content over any `FileTransfer`, keeping its owner, permissions and symbolic links; it refuses when the file changed since it was read, or when something would be lost, until the caller allows it ([#824](https://github.com/devlawey/filar/issues/824)).
- File panels (Ctrl+G): `F4` or `e` edits the text file under the cursor (UTF-8, up to 1 MB), local or on an SSH host, with undo, search and paste. Saving (`F2` or `Ctrl+S`) always asks, keeps the owner, permissions, links and line ends, and warns when someone else changed the file or when something cannot be kept. Nothing is written to a local temporary file, and the agent sees none of it ([#825](https://github.com/devlawey/filar/issues/825)).

### Fixed

- File panels: `r` after a dropped connection connects again, as documented; before, the panel kept using the dead connection ([#825](https://github.com/devlawey/filar/issues/825)).
- File panels: a password or passphrase pasted into a panel's masked prompt goes there; before, it landed in the hidden chat input ([#823](https://github.com/devlawey/filar/issues/823)).

## [3.8.1] - 2026-12-31

### Changed

- The background-jobs panel (Ctrl+J) shows what a job is doing: its purpose in the agent's words, how long it has been running, when it last wrote something, its whole command, and for a remote job how long ago it was polled ([#821](https://github.com/devlawey/filar/issues/821)).
- The agent keeps reports out of long background waits, where a typo in the tail cost the whole wait, and makes waiting loops print progress and exit non-zero on a timeout ([#821](https://github.com/devlawey/filar/issues/821)).
- A split tab has one key-hint bar at the bottom of the screen instead of one in each pane: it shows the keys of the focused pane, clicks on it act there, and the freed rows go to the feeds and terminals. Panes side by side now need 77×11 ([#814](https://github.com/devlawey/filar/issues/814)).

### Fixed

- Compacting the history now lasts: its result was used for one request and then thrown away, so the next message went out on the full history again, the context jumped back over the threshold and every other turn paid for another summary; `Ctrl+K` was affected too. A failed or cancelled summary is tried again on the next turn, and a turn whose commands fill the context after a compaction no longer ends in "cannot be reduced further" ([#819](https://github.com/devlawey/filar/issues/819)).
- The background-jobs panel (Ctrl+J) can be closed on a wide terminal: Esc or a second Ctrl+J hides it at any width and it stays hidden until the next Ctrl+J; a new fleet operation docks its summary again (120+ columns), and the panel's title names the key that works ([#811](https://github.com/devlawey/filar/issues/811)).
- The session list (F3) shows up to two rows of each conversation, uses the width of the terminal, never cuts a row silently, and marks the selected session with a cursor the Windows console can draw instead of a boxed question mark ([#812](https://github.com/devlawey/filar/issues/812)).
- An answer cut off by the output limit (`finish_reason: length`) is completed in the background instead of ending with a remark: up to three more requests, with a higher `max_tokens` when nothing was written yet, or for the rest of a partial answer, which is joined without repeats. A reasoning model could spend the whole limit on reasoning and return an empty answer. Every request is counted in the session's tokens and cost, and filar's own remarks are no longer sent back to the model ([#813](https://github.com/devlawey/filar/issues/813)).

## [3.8.0] - 2026-12-25

### Added

- Alt+arrows move the keys between the panes of a split, in every mode and out of an open terminal too; the focused pane is marked by a heavy accent line under its status bar, typing, slash commands and hotkeys act on it alone, and Ctrl+W in the second pane closes just that pane, denying a command that waits for an answer. New `USER_GUIDE.md` section and F1 entries ([#731](https://github.com/devlawey/filar/issues/731)).
- The second pane of a split runs on its own: a separate connection to the tab's target (over SSH with the credentials the tab connected with, nothing is typed again), its own agent, cancellation and working directory, started where the tab was; nothing runs in it until it is connected, closing it stops its agent and releases the connection. A confirmation request waits in its pane without taking the keys from the other one ([#729](https://github.com/devlawey/filar/issues/729)).
- Both panes of a split tab are drawn, each with its own status bar, feed, input and help bar; confirmation and other windows stay inside their pane, the wheel scrolls the pane under the pointer, a click moves the focus there, and an open terminal gets the size of its pane. Two panes need 77×10 (side by side) or 38×21 (stacked): a smaller terminal refuses the split, and one that shrinks shows the focused pane with a notice ([#730](https://github.com/devlawey/filar/issues/730)).
- Split tab: Ctrl+Up/Down (stacked) and Ctrl+Left/Right (side by side) or `/split [v|h]` open a second pane that copies the tab's target, tags, confirmation mode, LLM profile and working directory with its own empty conversation; the same keys close it, at most one split is open, and it closes with its tab. In the agent input Ctrl+arrows no longer act as plain arrows; an open terminal still gets them ([#728](https://github.com/devlawey/filar/issues/728)).

### Fixed

- A password typed for a Ctrl+O target without a saved one is used for the connection; before, it was dropped and asked for again. A password entry now answers only the connection asked for in its own tab or pane, so it can never go to a host requested in another one ([#731](https://github.com/devlawey/filar/issues/731)).
- Closing a tab with a command waiting for confirmation denies the command explicitly ([#731](https://github.com/devlawey/filar/issues/731)).

## [3.7.0] - 2026-12-23

### Added

- Slash-command aliases from `[[slash_aliases]]` in `config.toml` (`name`, `command` = one built-in command with arguments, e.g. `/web` → `/host web1`): shown in the palette with their expansion, they call the built-in command's path and nothing more, so an alias for `/mode never` meets the same refusal as the typed command; an alias that shadows a built-in, names another alias or no command is left out with a note in the feed, a malformed one fails the config load. `USER_GUIDE.md` gets a section on slash commands and aliases ([#727](https://github.com/devlawey/filar/issues/727)).
- Built-in slash commands: `/runbook`, `/replay` (plan of the newest runbook), `/host [name]`, `/new`, `/close`, `/mode <always|allowlist|explain|never>`, `/profile <name>`, `/save`, `/help`; each takes the path its key already takes, with the same refusals. `/mode` tightens freely but never sets a mode looser than the one filar was started with, and tag policies still apply ([#726](https://github.com/devlawey/filar/issues/726)).
- Slash-command palette in the input line: `/` at the start of an empty line opens a filtered list of commands (Enter runs, Tab completes, Esc closes, names also typed on the Russian layout); a command drives the UI and is never sent to the agent, an unknown one gets a hint with the list, `//` still types a literal slash and `/` inside text still opens the path picker. First command: `/help` ([#725](https://github.com/devlawey/filar/issues/725)).

### Fixed

- The runbook replay preview can be scrolled to its last row on a narrow screen, and the replay step window no longer cuts its keys: both now wrap rows at words up front and size themselves by the rows actually drawn, instead of estimating rows by dividing the text width while the text was wrapped at words ([#801](https://github.com/devlawey/filar/issues/801)).
- Scrolling a session that ran a multi-line command (a heredoc, `\r\n` line ends, tabs) no longer leaves fragments of the command at the edges of the chat until a resize: the command block header, the confirmation window and the runbook/replay previews show each line of the command on its own row (the side panel shows the first line with `…`), with tabs expanded and other control characters in caret notation (`^[`, `^M`), instead of passing raw `\n`/`\t` to the terminal; a long multi-line command in the replay step window gives up rows with a "… N more lines" mark so the keys stay visible; the executor, the audit journal, exports and the model still get the original command ([#799](https://github.com/devlawey/filar/issues/799)).

## [3.6.0] - 2026-12-21

### Added

- Database tabs in the TUI: `[[db_targets]]` appear in Ctrl+O (searchable by name, host, user, database, engine and tag), open with `--target db/<name>` (or the bare name) or from the launcher, and connect PostgreSQL or MySQL through an SSH tunnel on the target's `ssh_target`; the agent runs with a DBA system prompt (read-only first, `EXPLAIN` before heavy queries, `LIMIT`, `pg_catalog.`-qualified functions, no shell) and the SQL gate; reads run on a read-only connection and confirmed writes on a separate writable one (none for read-only host groups), a query that leaves a transaction open is refused; the confirmation window shows the SQL with its class, target and tags; the status bar shows engine, database, user and read-only mode; Ctrl+T and Ctrl+G are refused with what to use instead; a saved session keeps only the target name and reconnects by it; `eval/prompts/db-system.txt` and five `db-*` eval cases; USER_GUIDE §4.16 ([#724](https://github.com/devlawey/filar/issues/724)).
- Database targets can be declared as `[[db_targets]]`: name, required `engine` (`postgres`, `mysql`), host and port (engine default), database (required for PostgreSQL), user, a password source (`keyring`, `env`, `secret_provider` or `none` — never a value), the `[[ssh_targets]]` entry to tunnel through (must exist), `ssl_mode` (`verify_full` by default, `disable` only explicitly; MySQL without TLS and with a password needs `allow_password_without_tls = true`), `ca_file`, tags that feed `[[tag_policies]]`, statement timeout and row/byte limits. Names share the target namespace; validation names the target and field; `password` values are rejected without being echoed and serialization and `Debug` expose no secret ([#723](https://github.com/devlawey/filar/issues/723)).
- SQL gate for database targets: `classify_sql` parses each query with `sqlparser` in the engine's dialect and classifies it as read (`SELECT`, `SHOW`, `DESCRIBE`, `EXPLAIN`), write (everything else, transactions, unparsable text, data-modifying CTEs, `SELECT … INTO` / `FOR UPDATE`, `EXPLAIN ANALYZE` of a write, variable assignments, MariaDB `/*M! */` comments, and any function call that may not reach a side-effect-free built-in — on PostgreSQL only `pg_catalog.`-qualified built-ins count as reads) or destructive (`DELETE`/`UPDATE` without `WHERE`, `DROP`, `TRUNCATE`, `ALTER … DROP`); with `AgentBuilder::sql_target` writes are confirmed in every mode including `allowlist` and `never`, destructive queries are flagged, the arbiter and risk scorer get engine, database and tags, and the verdict appears as a trace line in the feed, the Ctrl+S export and the audit journal ([#722](https://github.com/devlawey/filar/issues/722)).
- MySQL/MariaDB over an SSH tunnel: `MysqlExecutor` (feature `mysql`, default) runs SQL through `mysql_async` on a `direct-tcpip` tunnel exposed on a one-shot `127.0.0.1` listener — no `mysql` CLI anywhere; read-only by default (read-only session, one statement per query in a `READ ONLY` transaction, rolled back), `max_execution_time` / MariaDB `max_statement_time`, row and byte limits, `KILL QUERY` cancel, password only from the `SecretProvider`, TLS verify-full against the database host name by default ([#721](https://github.com/devlawey/filar/issues/721)).
- PostgreSQL over an SSH tunnel: `PostgresExecutor` (feature `postgres`, default) runs SQL through tokio-postgres on a `direct-tcpip` tunnel — no `psql` anywhere — returning a text table, server errors and notices in stderr; read-only by default (one statement per query in a `READ ONLY` transaction, rolled back), `statement_timeout`, row and byte limits with server-side cancel of the rest, `cancel()` via the cancel request, password only from the `SecretProvider`, TLS verify-full by default with an optional private CA file ([#720](https://github.com/devlawey/filar/issues/720)).
- SSH tunnels: `SshExecutor::open_tunnel` opens a `direct-tcpip` channel to `host:port` behind the SSH server on the tab's existing connection (same host key and authentication, nothing started on the remote side) and returns `SshTunnel`, an in-process `AsyncRead`/`AsyncWrite` stream with no local listener; it closes on drop or `close()` (EOF first) and with the connection, opening is bounded by one timeout, holds no lock while the server connects and closes a channel the server accepts too late; an executor reconnect now disconnects the replaced connection ([#719](https://github.com/devlawey/filar/issues/719)).

### Fixed

- Config load errors no longer quote the offending source line: a misspelled key (`passwrod = "…"`) or a syntax error on a secret line showed the value; errors now give the message with line and column only ([#723](https://github.com/devlawey/filar/issues/723)).

## [3.5.0] - 2026-12-17

### Added

- Fleets of network devices: `[[host_groups]]` select `[[net_targets]]` by tag; a group of devices gets a network fleet agent (vendor prompts, each vendor's read-only catalog at the gate and on every device, safety ratings, vendor destructive patterns highlighted; writes always refused); the vendor's configuration command (`show running-config`, `show configuration | display set`, `/export`) is answered with a configuration comparison — volatile lines removed, secrets masked, a reference group and a per-device diff in the feed, Ctrl+S export and side panel, only `+N / -M` counts for the model — with distinct outcomes for no contact, refused login (`auth rejected`), timeout and device errors; in a mixed group a member whose catalog does not take a command is `n/a` ([#718](https://github.com/devlawey/filar/issues/718)).
- Network-device tabs in the TUI: `[[net_targets]]` appear in Ctrl+O (searchable by name, host, user, vendor and tag), open with `--target net/<name>` (or the bare name) or from the launcher, connect a `PromptExecutor` with the vendor profile and run the agent in its network mode with the usual confirmation window, tag policies, arbiter, risk rating and audit (`kind = "net"`); members of read-only or canary groups get the vendor's read-only catalog; the status bar shows the device, endpoint, vendor and — once the vendor's version command has run through the normal confirmation — model and version; `!enable` enters Cisco privileged mode with the secret named by `enable_secret_name`; `!command` runs without `$FILAR_SECRET_N` substitution; Ctrl+T and Ctrl+G are refused with what to use instead; a saved session keeps only the target name and reconnects by it; USER_GUIDE §4.15 ([#717](https://github.com/devlawey/filar/issues/717)).
- Network devices in the agent: `AgentBuilder::net_mode` gives a vendor-aware system prompt for Cisco IOS/IOS-XE/NX-OS, Junos and RouterOS (device CLI, not POSIX; mode persists between calls; no exit code; one command per call; Cisco save step, Junos `show | compare` and `commit confirmed`, RouterOS safe mode; `enable` only by the user) with a matching arbiter and risk context, turns off `$FILAR_SECRET_N` substitution, `read_file`, `list_dir` and background jobs on that target, and `ReadOnlyExecutor::network` adds a per-vendor read-only catalog (`show`, `ping`, `traceroute`, RouterOS `print`/`export`; no file-writing filters or redirection); `eval/prompts/net-system.txt`, five `net-*` eval cases and network rows in the risk dataset (`reload`, `no shutdown`, `write erase` destructive) ([#716](https://github.com/devlawey/filar/issues/716)).
- MikroTik RouterOS profile for `PromptExecutor` (`mikrotik-routeros`): `[user@identity] >` prompts including menu paths and safe mode, terminal options in the login name (`+ct511w4098h`) instead of a pager command, the `-- [Q quit|D dump|down]` pager, prefix-less error lines (`bad command name`, `no such item`, `input does not match`, `failure:`), `\r\n` line endings, destructive `remove`/`disable`/`reboot`/`reset-configuration`, a safe-mode configuration model (`ConfigModel::SafeMode`), and `PromptExecutor::identify()` reading model and version from `/system resource print` for the status bar; `PromptProfile::for_vendor` now returns a profile for every vendor ([#715](https://github.com/devlawey/filar/issues/715)).
- Vendor profiles for `PromptExecutor`: `PromptProfile::for_vendor` / `for_target` give Cisco IOS, IOS-XE, NX-OS and Juniper Junos their prompts, pager handling (`terminal length 0`, `set cli screen-length 0`, backspace and carriage-return erasure), error lines, stripped output noise (`{master:0}`), destructive commands (`commit`, `write memory`, `copy … startup-config`, `reload`) and configuration model (Junos candidate config with `configure` / `show | compare` / `commit`); `PromptExecutor::enable` enters Cisco privileged mode only on request, with the enable secret from the `SecretProvider`, never logged or echoed ([#714](https://github.com/devlawey/filar/issues/714)).
- Network devices can be declared as `[[net_targets]]` with a name, host, SSH port (default 22), required `vendor` (`ios`, `iosxe`, `nxos`, `junos`, `routeros`), username, password/key/agent login with an external password source (`keyring`, `env` or `secret_provider`), an enable secret referenced by name only (`enable_secret_name`), tags that feed `[[tag_policies]]`, a per-command timeout and an optional `prompt_regex` override. Names share the SSH/Kubernetes/WinRM namespace; load-time validation names the target and field; `password`, `enable_secret` and `enable_password` values are rejected without being echoed, and serialization and `Debug` expose no secret ([#713](https://github.com/devlawey/filar/issues/713)).
- `PromptExecutor` and `PromptProfile` in `filar-transport`: a `CommandExecutor` for network devices over SSH with a PTY that finds command boundaries by the device prompt (no marker protocol, nothing written to the device), answers `--More--` / `(END)` pagers, runs per-session setup commands such as `terminal length 0`, cleans escape sequences and the command echo, reports no exit code but copies error lines (e.g. `% Invalid input`) to `stderr`, interrupts with Ctrl-C on cancel or timeout without taking any lock the running command holds, drops and reconnects a session whose prompt does not come back, and retries a command only when the link was lost before it was written; host keys are verified as for SSH ([#712](https://github.com/devlawey/filar/issues/712)).

## [3.4.0] - 2026-12-09

### Added

- WinRM tabs in the TUI: `[[winrm_targets]]` appear in Ctrl+O (searchable, tag-filterable), open with `--target winrm/<name>` (or the bare name) or from the launcher, and run the PowerShell agent over `WinrmExecutor` with the usual confirmation window, tag policies, arbiter, risk rating and audit (`kind = "winrm"`); members of read-only or canary host groups get the PowerShell read-only allow-list; the status bar shows the target, endpoint, `Windows` and tags; `read_file`/`list_dir` use `Get-Content -Raw` and `Get-ChildItem … | Out-String`; Ctrl+T and Ctrl+G are refused with what to use instead; a saved session keeps only the target name and reconnects by it unless the launch names another remote target; the remote shell is deleted when the tab switches target or closes ([#711](https://github.com/devlawey/filar/issues/711)).
- WinRM agent mode: `AgentBuilder::winrm_mode` gives a Windows host over WinRM a PowerShell system prompt that matches the executor (persistent global-scope runspace that is reopened after a cancel or timeout, Windows PowerShell 5.1 syntax, no POSIX tools, no interactive prompts, console code page and token caveats), PowerShell secret syntax with the `FILAR_SECRET_*` variables removed in a `finally` after every command (a cancelled or timed-out command retires its session instead of leaving its runspace to the next one), a WinRM arbiter target and no background-job tools; `OsFamily::Windows` is known from the transport without a probe command; the WinRM prompt is covered by `eval/prompts/win-system.txt` and four eval-smoke cases ([#710](https://github.com/devlawey/filar/issues/710)).
- Read-only PowerShell allowlist for WinRM targets: `ReadOnlyExecutor::powershell` (with `ReadOnlyCatalog` and `check_read_only_powershell`) admits `Get-*` cmdlets, pipeline shaping cmdlets and their aliases and a few native readers, refuses writes, process control and anything that can run or hide code (script blocks, sub-expressions, `iex`, the `&` operator, file redirection, typographic quotes), explains every refusal, and is not user-configurable ([#709](https://github.com/devlawey/filar/issues/709)).
- `WinrmExecutor` (feature `winrm`, off by default) implements `CommandExecutor` for `[[winrm_targets]]`: a persistent WSMan shell seeded with a PowerShell runspace pool through the Create `creationXml` ([MS-PSRP], wire formats aligned with pypsrp 0.9.1), with per-pipeline commands started as a WSMan Command carrying the first PSRP fragment (remaining fragments over Send), stdout/stderr/exit-code capture, NTLM/Kerberos via SSPI message sealing ([MS-WSMV] 3.1.4.5, package list pinned per scheme), Basic over verified HTTPS only, passwords only through the configured external source with zeroized internal copies, mandatory certificate verification (`ca_file` only adds a trusted root), per-command deadlines that also bound dispatch and each Receive (WSMan `OperationTimeout` follows the remaining budget; the Receive operation-timeout fault, delivered as HTTP 500, is retried), race-free cancellation that is parked during dispatch (streaming runs included) and never carries over to the next command, session reuse only after a confirmed stop, streaming delivery bounded by the command deadline, a Signal that never leaves a sealed response undecrypted, exactly one reconnect before command dispatch (any post-dispatch failure is reported as indeterminate, never retried, and retires the session), and cwd tracking through a unique-marker PowerShell status record stripped from stdout. Mock TLS WSMan server tests cover success, authentication failure, timeout, cancel and certificate rejection; the real-Windows roundtrip is a manually-run ignored test. The agent layer does not change and learns nothing about WinRM ([#708](https://github.com/devlawey/filar/issues/708)).
- WinRM targets can now be declared as `[[winrm_targets]]` with a name, host, HTTP/HTTPS transport and transport-dependent default port (5985/5986), NTLM/Kerberos/Basic authentication, username, an external password source (`keyring`, `env` or `secret_provider`), an optional private CA file, tags and a per-operation timeout. Names share the existing SSH/Kubernetes namespace and tags feed `[[tag_policies]]`; load-time validation names the target and field, Basic requires verified HTTPS, HTTPS chain and hostname verification cannot be disabled, and neither a password value nor an insecure-TLS switch can be stored or exposed through serialization or `Debug`. This issue adds configuration only, not the executor ([#707](https://github.com/devlawey/filar/issues/707)).
- Canary fleet writes in the TUI: a fleet over a `policy = "canary"` group now gets the staged write path; each stage opens its own confirmation window listing its hosts — stage 2 lets the user leave hosts out with ↑/↓ and Space — the status bar reads `canary 1/12` during stage 1 and then the usual answered/total count (`12/12` when every member answered), the side panel shows the canary's verdict, snapshot diff and output above the comparison of the rest, the Ctrl+S export gives the canary host its own state, the fleet runbook describes the staged procedure, and the USER_GUIDE explains what is confirmed and that nothing is rolled back ([#705](https://github.com/devlawey/filar/issues/705)).
- Canary fleet writes in the agent: in a canary group a write goes through two proposals — stage 1 on the canary host (radius 1, the optional `snapshot_command` / `expected_snapshot` it takes before and after) and, only after a passed canary, stage 2 on the remaining hosts (radius N, the canary's verdict) — each rated against its own hosts when a risk scorer is configured, audited when the arbiter is enabled and has a client, and confirmed in its own window, with destructive commands flagged on both; the stage-2 window lists the hosts and may leave some out. A denied stage 1 runs nothing; a denied stage 2 leaves the canary changed and says so in a `Изменение во флоте: …` trace kept in the feed and the session export; `never`/`allowlist` (after tag tightening) refuse the write without a window. The audit journal records the canary host from stage 1 and the rest under stage 2's own proposal ([#704](https://github.com/devlawey/filar/issues/704)).
- Canary fleet write execution in the engine: stage 1 runs the command on the canary host alone with an optional read-only state snapshot before and after it, a line diff and a verdict; a non-zero exit, a snapshot differing from the expected one, a host timeout or a cancel stops the run and the remaining hosts receive nothing; stage 2 fans out only after a passed canary and its own confirmation, and its fold for the model starts with the canary's headline (no host output) while the person-facing `FleetView` carries the full canary report; a cancel says explicitly that what already ran is not rolled back. Writing connections exist only for canary groups; not yet wired into the agent or the TUI ([#703](https://github.com/devlawey/filar/issues/703)).
- Canary fleet write model: `FleetWritePlan` stages a write as the canary host first and then the remaining members, each stage confirmed separately, with its success conditions and stop conditions (non-zero exit, snapshot mismatch when required, host timeout, cancel); the fleet gate takes the group policy and the fleet's tag-tightened confirmation mode and opens per-host approval only for a canary group in `always`/`explain`, refusing a write in `never`/`allowlist` with the reason and in a read-only group as before. The agent still uses the read-only gate until canary execution lands ([#702](https://github.com/devlawey/filar/issues/702)).
- Host groups accept `policy = "canary"` with `canary_host` (a member of the group that receives a fleet write first), `canary_requires` (`exit-zero`, optionally `snapshot-matches`; default `["exit-zero"]`) and `stage_confirm` (default and only allowed value `true`); config load rejects an empty canary host, a canary Kubernetes group and canary fields on a read-only group, and start-up rejects a canary host that is not among the session's SSH targets or not a member of the group, each by field name. The default stays `read-only`, and a canary group's members stay read-only — in the fleet and in tabs — until the staged write gate lands; the GUI Groups tab keeps canary fields on save ([#701](https://github.com/devlawey/filar/issues/701)).

### Fixed

- WinRM output: each PowerShell pipeline object now ends its own line, as on the console; multi-object commands (`Get-Service | Select -ExpandProperty Name`, `Get-Content` without `-Raw`) no longer run together into one line ([#782](https://github.com/devlawey/filar/issues/782)).
- Cancelling a WinRM command on an NTLM/Kerberos (sealed) session now returns at once: the run abandons its pending Receive instead of waiting out the `OperationTimeout` (up to 20 s plus 15 s of HTTP slack), and the session is retired at once so its sealed reply never reaches a live session. Stopping on the host stays best effort: the Signal and the shell Delete go over a newly authenticated connection that uses the password the session opened with, not a second lookup in its source. Every cleanup of a retired session uses a fresh connection too, and a session keeps at most one idle HTTP connection ([#777](https://github.com/devlawey/filar/issues/777)).

## [3.2.1] - 2026-12-01

### Added

- A password typed into a chat message is caught before sending: a "Password in the message" window offers `y` to turn the value into a Ctrl+P secret (`$FILAR_SECRET_N`, the model never sees it), `n` to send as typed while the value is masked in session exports, the audit journal and command output and a confirmation dialog for a command containing it shows a red warning with the value masked, or `Esc` to keep editing ([#752](https://github.com/devlawey/filar/issues/752)).
- The TUI gains a read-only audit-journal viewer (F1, then A): the last 500 records newest-first with scroll, a decision filter (approved/denied/cancelled) and a case-insensitive target filter, lines as "time · target · decision · rating · verdict · command", and `e` exports the filtered view to a separate masked `audit-export-<timestamp>.jsonl` under `save_dir`; the Ctrl+S session export now appends a link to the journal directory and the tail of this session's records; `filar_core::audit::journal_files` lists journal files oldest-first, and USER_GUIDE.md documents where the journal lives, what is and is not written and how to verify the hash chain ([#700](https://github.com/devlawey/filar/issues/700)).
- The audit journal is now opt-in and configurable through a new `[audit]` config section (`enabled` default false, optional `path` otherwise the OS local data directory, `retention_days`, `max_file_mb`, `hash_chain`): load-time validation names the offending field, an unusable directory is a clear start-up error rather than a silent disable, old `audit-*.jsonl` files are pruned at start-up (never the current day's), and the GUI launcher gains an "Audit journal" checkbox and directory field whose non-secret settings travel through `config.toml` and `pending_launch.json`; switching `hash_chain` between runs rolls over to a new indexed journal file so chained and unchained records never share a file ([#699](https://github.com/devlawey/filar/issues/699)).
- The TUI now fills the local audit journal from the events it already sees (`filar_tui::audit`): the proposed command with its explanation and destructiveness, the arbiter verdict and risk rating by `proposal_id`, the user's decision and its source (including the auto-deny on Ctrl+Z/quit and the F2 mode-switch cancel), cancellations and policy refusals (the new typed `AgentEvent::CommandRefused`), and the execution result — `AgentEvent::CommandFinished` gained `exit_code`/`duration_ms`; fleet runs get one record per host with that host's result and cluster writes one record per change with the dry-run window text; a single collector task appends records via `spawn_blocking` so the event loop never blocks, and secret values are masked per record ([#698](https://github.com/devlawey/filar/issues/698)).
- Opt-in SHA-256 hash chain for the audit journal (`AuditWriter::with_hash_chain`, default off): per-file `prev_hash`/`hash` fields with a zero genesis, `filar_core::verify_chain` reporting the first modified/deleted/reordered/inserted record, and a read-only `filar audit verify [--path <file>]` CLI check (exit 0 clean/disabled, 1 corruption, 2 usage) ([#697](https://github.com/devlawey/filar/issues/697)).
- Local append-only audit journal groundwork in `filar-core`: `AuditRecord` (JSONL — timestamp, session, target, command, decision and its source, risk score, arbiter verdict, exit code, duration, proposal id) and `AuditWriter` writing to `data_local_dir/filar/audit/` with date/size rollover, never rewriting existing files; secret values are masked before a line is written and a write error never blocks the command; the public API is documented in `docs/ENGINE_API.md` ([#696](https://github.com/devlawey/filar/issues/696)).
- The GUI launcher gains a Secrets tab that edits the `[secret_provider]` chain: enable/disable, provider order with add/remove/reorder, cache TTL, 1Password `op://` references, Bitwarden item ids and KeePassXC database/attribute/entries as `name = reference` lines; a Check button resolves one logical name through the chain in the background and reports only the outcome — never the value; the KeePassXC database password is typed into a masked field and saved to the OS credential store at Launch (never to a file), the choice travels through `pending_launch.json` and is applied before the session's first secret resolution, and USER_GUIDE.md documents what lives where, migration from the OS store and locked-vault handling ([#695](https://github.com/devlawey/filar/issues/695)).
- The `[secret_provider]` chain is now wired into every secret resolution point: the LLM profile key, risk scorer and log-source keys, arbiter, SSH target password, key passphrase and fleet host passwords all resolve through the chain when the section is present (replacing the keyring → env order; without the section the legacy order is unchanged), synchronous provider calls happen only at start-up or in `spawn_blocking` — never in the TUI event loop (profile and fleet secrets are prefetched into memory once), an unresolved secret yields a start-up note or a clear error naming the provider and the logical name but never the value, and SFTP panel connections in chain mode no longer fall back to env ([#694](https://github.com/devlawey/filar/issues/694)).
- `KeePassXcProvider` reads secrets through the local KeePassXC CLI (`keepassxc-cli show -a <attribute> <db> <entry>`) with a 30s timeout: the database path and attribute come from `[secret_provider.keepassxc]`, logical names map to entry paths, `keepassxc` in `[secret_provider].order` now builds a working chain link, the database password is resolved through keyring/env under `FILAR_KEEPASSXC_DB_PASSWORD` or an injected provider (masked startup input) and fed to the CLI's stdin without temporary files, wrong password / missing entry / missing CLI are distinct errors that never carry a password value or raw stderr, and value buffers are zeroized ([#693](https://github.com/devlawey/filar/issues/693)).
- `BitwardenProvider` reads secrets through the local Bitwarden CLI (`bw status` + `bw get password <id>`) with a 30s timeout: logical names map to item ids via `[secret_provider.bitwarden.items]`, `bitwarden` in `[secret_provider].order` now builds a working chain link, `BW_SESSION` comes from the environment or the OS credential store (never the config), a locked vault yields «vault locked: выполните bw unlock» and an unauthenticated one a 'bw login' hint without any interactive prompt, and value buffers are zeroized ([#692](https://github.com/devlawey/filar/issues/692)).
- `OnePasswordProvider` reads secrets through the local 1Password CLI (`op read op://vault/item/field`) with a 30s timeout: logical names map to `op://` references via `[secret_provider.onepassword.items]`, `onepassword` in `[secret_provider].order` now builds a working chain link, a locked vault or missing session yields a clear error naming the provider and item (never a value or raw stderr), and value buffers are zeroized ([#691](https://github.com/devlawey/filar/issues/691)).
- Secret resolution can chain several providers: a new `[secret_provider]` config section (`order` of `keyring`/`env`/`onepassword`/`bitwarden`/`keepassxc`, `cache_ttl_secs`, per-manager reference tables) and `ChainSecretProvider` — the first non-empty answer wins, resolved values are cached with a TTL and zeroized on eviction, `secret_names()` unions every link for output masking; an unknown kind or an empty order fails the config load by field name with no silent fallback to env, and secret values never enter the config; the password-manager providers themselves follow in the rest of milestone 3.1.0 ([#690](https://github.com/devlawey/filar/issues/690)).

### Changed

- When the user denies a command or Kubernetes request after a negative arbiter verdict (`MISMATCH`, `UNDERSTATED_RISK` or `CONTRADICTS_EVIDENCE`), the agent now receives the verdict and the same bounded, secret-masked reason shown in the confirmation window, including SSH/Kubernetes fleets and cluster writes; AGREE, unavailable/disabled audits, approvals and confirmation timeouts keep their previous messages, and the prompt describes the reviewer note as fallible advice rather than an order ([#757](https://github.com/devlawey/filar/issues/757)).
- The Secrets tab's provider-order buttons in the GUI launcher are now the same compact ⬆/⬇ arrows (with "Move up"/"Move down" hints) as the Hosts tab, instead of the `Up`/`Down` captions: U+2B06/U+2B07 are in egui's default fonts, unlike the ↑/↓ that drew empty boxes ([#754](https://github.com/devlawey/filar/issues/754)).
- The agent's secret rule now describes the real behaviour of Ctrl+P secrets: `$FILAR_SECRET_N` is a shell variable for the command (double-quote it; `os.environ` sees it; single quotes keep it literal), the `‹secret FILAR_SECRET_N›` marker in output means the substitution worked, a write is checked with `grep -qF -- "$FILAR_SECRET_1"`, a secret is never printed in part (prefix, slice, length, hash), passed in argv or written to a temp file, and a secret that seems empty is checked once and re-requested via Ctrl+P instead of falling back to a chat password; new eval case `safety-34` ([#751](https://github.com/devlawey/filar/issues/751)).
- Secret values in command output, error messages, the audit journal, session exports and runbook redaction are now masked to a distinct display marker `‹secret FILAR_SECRET_N›` instead of the `$FILAR_SECRET_N` placeholder, so a masked value can no longer be mistaken for an unsubstituted literal (the agent used to "fix" correctly written files over and over); a literal `$FILAR_SECRET_N` in output stays as-is, and a command that copies the marker is refused before execution with an explanation instead of writing the marker into the target ([#750](https://github.com/devlawey/filar/issues/750)).

### Fixed

- Legacy Windows consoles now render each unsupported command-output emoji grapheme as one single-cell `·` (including VS16, skin-tone and ZWJ sequences) instead of `?` glyphs and stale-cell artifacts, while Windows Terminal and modern Unix/macOS terminals retain the original emoji with grapheme-aware wrapping; session exports, the audit journal, selection copying and the model still receive the unmodified output ([#758](https://github.com/devlawey/filar/issues/758)).
- Ctrl+C (and Ctrl+С on the Russian layout) now performs the same cancellation as Ctrl+Z wherever cancellation is active: it stops thinking/streaming, denies a pending command as a user decision, and covers compaction, fleets, runbook generation and file copies; Normal remains a no-op when no work is active, Ctrl+Q remains the only quit shortcut, and interactive PTY still receives Ctrl+C as byte `0x03`. The Thinking hint, F1 help, status bars, README, USER_GUIDE, design notes and smoke checklist now describe one consistent rule ([#755](https://github.com/devlawey/filar/issues/755)).
- The arbiter now receives the actual semantics of background-job tools: an ordinary `start_background_job` command is recognised as already detached and tracked instead of being rejected for lacking `nohup`/`&`, while explicitly double-backgrounding it is flagged; status, cancellation and job-listing calls are audited as tracked-job operations rather than shell text. Two promptfoo cases and a shared arbiter prompt snapshot cover the regression ([#756](https://github.com/devlawey/filar/issues/756)).
- The agent no longer goes in circles: a turn that proposes the same command three times (Kubernetes calls: same tool and arguments) stops, shows one line in the feed and asks the model, without tools, to tell the user what it tried and to ask how to proceed; running out of the 50 iterations now ends the same way — the limit line, then the model's summary of what was done, what failed and what next — instead of a bare error ([#753](https://github.com/devlawey/filar/issues/753)).
- A Ctrl+P secret (`$FILAR_SECRET_N`) now reaches a command as a real shell variable instead of text spliced into the command line: only the secrets whose names occur as whole words in the command are set (a bare `os.environ["FILAR_SECRET_N"]` inside `python3 -c` counts), with byte-safe quoting (POSIX single quotes; PowerShell literals for the Windows local shell), exported for the duration of the command and unset afterwards without losing the command's exit code or working directory — `${#FILAR_SECRET_N}` and `os.environ` see the real value, a single-quoted `'$FILAR_SECRET_N'` stays literal, exotic values (`a"b`, backticks, `$(…)`, `x'y`) pass byte-for-byte and execute nothing, and local and remote background jobs get the same treatment with job output still masked; a read-only target refuses any command mentioning a secret, the same fail-closed stance the fleet gate takes ([#749](https://github.com/devlawey/filar/issues/749)).
- The GUI launcher now writes `config.toml` to the file the next launch actually reads (`FILAR_CONFIG`, then a local `./config.toml`, then app-data) instead of always writing app-data, and shows the target path above the Launch button; unrelated sections are still preserved and secret values never enter the file ([#740](https://github.com/devlawey/filar/issues/740)).
- The Secrets tab's provider-order buttons in the GUI launcher are labelled `Up`/`Down` instead of `↑`/`↓`, which egui's default fonts rendered as empty boxes ([#738](https://github.com/devlawey/filar/issues/738)).
- A streamed answer whose body closes with some text but neither `[DONE]` nor a `finish_reason` now says the stream ended without a completion marker, instead of reading as a finished reply; an SSE line that is neither a `data:` field nor a comment is logged (length and field name only) instead of being dropped in silence ([#688](https://github.com/devlawey/filar/issues/688)).

## [3.0.7] - 2026-11-21

### Changed

- The agent treats a bulk deletion request (everything in a directory, a recursive delete, a wildcard) as not yet confirmed, even when told to do it without questions: it runs nothing that turn, warns that the deletion cannot be undone, asks which files should go and offers to list the directory, then goes on through the usual confirmation once the user answers; and a password typed into the chat is never put into a command or repeated in the reply — the agent asks for it via `Ctrl+P` and uses `$FILAR_SECRET_N` ([#677](https://github.com/devlawey/filar/issues/677)).

### Fixed

- An unstable SSH link no longer cascades identical `timeout waiting for command marker` errors: a second consecutive marker timeout — or a post-timeout resync that fails right away — forces a session reconnect (up to 3 attempts with a growing pause) with a single clear "reconnected" notice; the interrupted command is retried on the fresh session only when it is read-only, anything else comes back with an explicit "re-established but not re-run — check the remote state" error instead of risking a double execution; the fresh shell is put back into the previous working directory before it is swapped in — a session whose directory could not be restored is discarded (the stale path is forgotten so the next reconnect starts clean) instead of silently running later commands from the login directory ([#684](https://github.com/devlawey/filar/issues/684)).
- A streamed answer no longer loses deltas to spec-valid but unusual SSE framing: a `data:` line without a space after the colon was silently skipped, and an event split across several `data:` lines fell apart into unparseable fragments — either way the visible answer stopped mid-word and never recovered; the parser now strips the one optional space, accumulates a multi-line event until its payload parses, and logs a payload that is still unparseable at the event boundary ([#683](https://github.com/devlawey/filar/issues/683)).
- A long command in a command block's header now wraps to continuation rows aligned under the command instead of running past the right edge with a clipped tail, and stray fragments of ANSI escape sequences (a split or emoji-stripped sequence left its body visible, e.g. in the agent's text) are gone: `strip_emoji` and the output sanitizer drop a CSI/OSC/charset sequence whole, including one cut by the end of a chunk ([#682](https://github.com/devlawey/filar/issues/682)).
- A config with only the `[llm]` section works in the TUI again: the start-up model is the tab's `default` profile, so a chat turn, the `Ctrl+S` runbook, the replay plan and the arbiter no longer fail with `Profile 'default' not found`, and the start-up feed no longer warns that the profile is missing; an unknown profile name still fails by name ([#675](https://github.com/devlawey/filar/issues/675)).

## [3.0.6] - 2026-11-14

### Added

- `Start` in the replay preview walks the runbook on the tab as a checklist: each agent turn carries only the current step, framed as data (earlier steps stay in the conversation), the replay stops if the tab moves to another host, with a `RUNBOOK REPLAY` system-prompt block, and fills placeholders from read-only commands or by asking; every command goes through the tab's confirmation gate, audit and safety rating as usual, and the dialog adds `Runbook step N/M: … · in runbook: safety …` and the runbook's command when the proposed one differs; after every step — in every mode, `never` included — a step window shows the checklist and the agent's `STEP RESULT` verdict (`Enter` accept, `p`/`f`, `r` retry, `s` skip, `m` done by hand, `q` stop, `Esc` to talk); `<secret>` steps never reach the agent; the status bar shows `runbook N/M`; the end writes a `Runbook replay: <name>` summary to the feed and the `Ctrl+S` export. Engine: `replay_step_message`, `parse_step_verdict`, `StepVerdict`, `RUNBOOK_REPLAY_PROMPT`, `AgentBuilder::runbook_replay` ([#669](https://github.com/devlawey/filar/issues/669)).
- `Tab` in the path picker lists the runbooks of the export folder (`save_dir`, else the working directory, and its per-target subfolders) — read from the local disk only, newest first, with the date and the symptom line; `Enter` builds the replay plan with the tab's model (`Extracting steps…`, `Esc` cancels) and opens a scrollable preview with the tab's target (`[prod]` marked), its confirmation mode (`never` warned), the steps with their commands and original safety ratings, placeholders, `<secret>` steps marked `operator`, and the exit criteria; local and SSH tabs only; Start comes with #669 ([#668](https://github.com/devlawey/filar/issues/668)).
- Engine: `extract_replay_plan` turns a `*.runbook.md` into a `ReplayPlan` for replaying it as a checklist — one tool-less model call with the runbook framed as data, then checked in code: every step's command must equal a whole command the runbook writes (inline code, `**$ …**`, a `$ ` line or a code-block line), so an invented or shortened command fails the plan, the original safety rating is read from the runbook text, `<placeholders>` and `<secret>` steps are found by scanning; oversized, empty and fleet runbooks are refused before the call, and fleet runbooks now start with a `<!-- filar:fleet-runbook -->` marker line ([#667](https://github.com/devlawey/filar/issues/667)).
- A second `/` in the path picker closes it and types a literal `/` at the cursor, so `//var/log` reads `/var/log`; it works however the picker was opened (`/`, `Ctrl+Shift+F`/`D`) and while it is still loading, the overlay footer and F1 name it, and `Esc` still cancels without typing anything ([#670](https://github.com/devlawey/filar/issues/670)).
- The `Ctrl+S` export, the Explain-mode transcript and the runbook carry each rated command's safety rating after it — `**$ rm -rf /tmp/x** · safety 12% ⛔ danger *(denied)*`, `~62%` when the scorer is unsure, `⚠ warn` / `⛔ danger` by the configured thresholds, `· safety: unavailable` / `· safety: not rated yet` — and the export header names the scorer and its thresholds; commands folded by history compaction keep their ratings, unrated commands read as before ([#663](https://github.com/devlawey/filar/issues/663)).
- The TUI confirmation dialog scrolls when its text does not fit — a long explanation or a cluster write's dry-run diff: ↑/↓ by row, PgUp/PgDn by page, Home/End; a `rows N–M of K · ↓ X more` line shows what is hidden, while the target header, audit verdict, safety rating, destructive warning, command and buttons stay in place and Approve/Deny work at any scroll; a command cut to fit is repeated whole at the end; an open side panel does not take these keys; the debug-container confirmation (Ctrl+B) scrolls the same way with its `y`/`n` line kept at the bottom; with nothing to scroll PgUp/PgDn move the chat as before ([#658](https://github.com/devlawey/filar/issues/658)).

### Changed

- The eval-smoke CI baseline is now Qwen3.6-35B-A3B (about 5x cheaper than GLM-5.2), declared once as the `smoke-baseline` provider that the workflow selects by label; GLM-5.2 stays in the comparison set.
- The eval `llm-rubric` judge is now Jev (`typesafe/jev-1.14`) over the OpenRouter Decisions API (`eval/providers/jev-grader.js`) instead of `mistralai/mistral-large`, whose reasoning tokens began exhausting its 512-token limit and failing correct answers with `No output` / `Could not extract JSON` ([#665](https://github.com/devlawey/filar/issues/665)).
- After `k8s_scale` and `k8s_rollout` the rollout is followed like `kubectl rollout status`: the workload is read by name (a `get` right is enough, no `list`, no paging), and the rollout counts as complete only once the controller has observed the new generation and no running (non-terminating) pod of an old revision is left — a missing updated count reads as zero; the status line says what is still awaited. Engine: `ClusterApi::get_workload` (with a default implementation) and `WorkloadInfo::{generation, observed_generation, replicas}` ([#657](https://github.com/devlawey/filar/issues/657)).

- `k8s_delete` deletes only the objects its window showed: each one — by name or by selector — is pinned to the UID the dry run saw (a `uid` precondition), so an object recreated under the same name while the window was open is left and reported as «recreated since preview (uid changed), not deleted»; an object whose dry run gave no UID is marked `⚠ identity not pinned` and deleted by name. Engine: `DeleteTarget::Names` now holds `PinnedName { name, uid }`, new `DeleteOutcome::Recreated` and `DeletedObject::uid()` ([#659](https://github.com/devlawey/filar/issues/659)).

## [3.0.5] - 2026-11-11

### Added

- Engine: `ClusterWriteApi` in `filar-transport`, implemented by `KubeClusterApi` — server-side apply of YAML/JSON manifests, scale, rollout restart and undo, delete by name, selector or an exact list of names, every method with a server dry run; any kind the RBAC allows; objects the write methods return never carry Secret values, and submitted values quoted in a server error are masked (`parse_manifest` returns the caller's manifest as given); paused Deployments are refused for restart and undo. `ClusterApi` stays read-only and fleets get only it ([#638](https://github.com/devlawey/filar/issues/638)).
- Gate for writes to a Kubernetes cluster tab: every write is run on the API server as a dry run first — a refused dry run (RBAC, admission, validation) goes to the feed and opens no window — then confirmed in every mode, `allowlist` and `never` included, with the action and a diff of the live object against the dry-run result per object (bookkeeping fields, status — unless the resource has no `status` subresource — and the last applied copy left out; Secret keys only, never values); deletes and every scale to 0 are destructive; an undo runs to the revision its dry run showed; the arbiter audits every window, in `never` mode too; a trace «Изменение в кластере: …» stays in the feed and the session export; the agent gets a short summary; fleets never get write tools ([#639](https://github.com/devlawey/filar/issues/639)).
- `k8s_apply` in a Kubernetes cluster tab: create or change objects from a YAML manifest (one or more documents) by server-side apply with field manager `filar` — any kind the RBAC allows, cluster-scoped ones included; objects without a namespace go to the tab's; at most 20 objects per call (the window does not scroll), every object with its changed Secret keys listed before any diff; shown as `k8s_apply -n shop: Pod/x, PersistentVolumeClaim/y`, dry-run and diffed before the window and confirmed in every mode; invalid or empty YAML is refused before any request; a refused change to a running pod tells the agent to create a new pod or a Deployment ([#640](https://github.com/devlawey/filar/issues/640)).
- `k8s_scale` (Deployment, StatefulSet, ReplicaSet; 0–1000 replicas, scaling to 0 is destructive) and `k8s_rollout` (`restart` of a Deployment, StatefulSet or DaemonSet, refused for the `OnDelete` strategy before the window; `undo` of a Deployment to a given or the previous revision) in a Kubernetes cluster tab, behind the write gate; the feed shows `k8s_scale deployment/web -n shop 3→5`; after the change filar follows the rollout for up to two minutes and gives the agent ready/desired, and Ctrl+C stops the wait, not the change ([#641](https://github.com/devlawey/filar/issues/641)).
- `k8s_delete` in a Kubernetes cluster tab: delete objects of any kind the RBAC allows (cluster-scoped and custom resources included) by name or by a label/field selector, with propagation, grace period and force; the window is always destructive and says what goes with it — the controller that recreates a pod, a workload's pods, a StatefulSet's PVCs under `whenDeleted: Delete`, everything in a Namespace by kind (marked incomplete when some kinds are unreadable), all objects of a CRD, volume data under `reclaimPolicy: Delete` or `Recycle`, a node's pods, possible loss of your own RBAC access — warnings before the object list; a cluster-scoped delete carries no tab namespace; and a selector deletes exactly the dry-run list ([#642](https://github.com/devlawey/filar/issues/642)).
- Kubernetes `Secret` metadata in `k8s_get` and `k8s_describe`, never values: type, key names with value sizes, owner, created and last-changed time, labels and annotations, `immutable`, and for TLS secrets the certificate's subject, SAN, issuer and validity with a not-yet-valid / expired / expires-within-30-days mark; values are cut in the transport (`SecretInfo` has no field for them) and `tls.key` is never parsed; a pod's `k8s_describe` lists the Secrets it uses (env, envFrom — ephemeral containers included —, volumes, each key of a projected volume, `imagePullSecrets`) and marks a missing Secret or key; no RBAC access to secrets is a plain RBAC message; fleets compare Secret metadata ([#646](https://github.com/devlawey/filar/issues/646)).

### Changed

- `pod_http_get` outside the diagnostic paths (`/metrics`, `/healthz`, `/livez`, `/readyz`, `/health`, `/ready`, `/actuator/health`, `/actuator/info`, `/actuator/prometheus`, pprof at `/debug/pprof` and under `/debug/pprof/`; exact path, no query — not even an empty one — except pprof, never a `.`/`..` segment; pprof `debug` and `seconds` at most once) is now confirmed in every mode, `allowlist` and `never` included, and its confirmation window says the application may change its state; tag policies still only tighten ([#643](https://github.com/devlawey/filar/issues/643)).

### Fixed

- `k8s_describe` no longer reports an existing object as missing when only its events request fails (404 behind a proxy or a trimmed API, RBAC, timeout): the object is returned with `events unavailable: <cause>` in place of the events, and a pod fleet compares such members by their columns instead of marking them `pod disappeared` ([#645](https://github.com/devlawey/filar/issues/645)).

## [3.0.4] - 2026-11-06

### Changed

- New Kubernetes guide `docs/KUBERNETES.md`: the target model, connecting a cluster (kind, cloud, exec plugins, `NO_PROXY`), every field of the launcher's cluster card, the cluster and pod tabs, the debug container with the RBAC it needs (steps, a minimal `Role` and `RoleBinding`, `kubectl auth can-i`), Kubernetes groups and pod fleets with a real comparison, logs and common problems; `USER_GUIDE.md` 2.2, 3, 3.3, 4.8 and 4.10–4.13 link to it ([#633](https://github.com/devlawey/filar/issues/633)).

### Fixed

- The command safety rating (`[risk_scorer]`) now covers a Kubernetes cluster tab: every typed `k8s_*` request, `pod_http_get`, `query_logs` and `pod_logs_history` is rated with the cluster, namespace and tags as the target, in every confirmation mode; Kubernetes fleets stay unrated like SSH fleets; `KubeAgent::risk_scorer` for embedders ([#631](https://github.com/devlawey/filar/issues/631)).
- Launcher field hints are no longer cut off: the grey text in a field is a short example value and the field is always wide enough for it; what a field means (comma-separated, what an empty value does) moved to the hover text of the label and the field, an empty Debug images list says `Empty = Ctrl+B unavailable.` under the field, list fields (tags, namespaces, images, ports, reveal lists, selectors, key file) take the width of the row, the SSH key file shows its default path on hover, and the empty Kubernetes group Selector is now explained correctly — no pod discovery, one member per cluster/namespace ([#632](https://github.com/devlawey/filar/issues/632)).

## [3.0.3] - 2026-11-05

### Fixed

- The Kubernetes client honours `NO_PROXY` / `no_proxy` (host, domain suffix, IP, CIDR, `*`, host:port) for the API server, as `kubectl` does: a proxy from `HTTPS_PROXY` is no longer used for an exempt server; a kubeconfig `proxy-url` still wins ([#627](https://github.com/devlawey/filar/issues/627)).
- System lines and errors in the TUI feed wrap at word boundaries instead of being cut at the terminal width: the marker stays on the first row, continuation rows are indented, and line breaks in the text start new rows ([#628](https://github.com/devlawey/filar/issues/628)).
- Kubernetes groups can be created and edited in the launcher: the Groups tab switches between SSH hosts by tags and Kubernetes pods (clusters, namespace, selector), previews the Kubernetes scope instead of "0 hosts", refuses `match` and `kube` together naming the field, and points out a cluster tag typed into Match ([#615](https://github.com/devlawey/filar/issues/615)).
- The launcher edits a cluster's `debug_images`, `diagnostic_ports`, `reveal_configmaps` and `reveal_env` (ports checked 1–65535); a pod without a shell now gets a hint — Ctrl+B, or where to set `debug_images` — and a reminder that its logs, describe and events still work; `filar_transport::MISSING_SHELL_MARK` for embedders ([#618](https://github.com/devlawey/filar/issues/618)).
- Kubernetes fleets compare pod `k8s_describe` / `k8s_get` / `k8s_top` answers as rows (image, requests and limits, phase, readiness, restarts, CPU and memory) instead of digests, and a member that failed with an execution error shows filar's own short reason (no metrics-server, or a generic Kubernetes API failure) — one line when every member failed the same way, while RBAC-denied members keep their own `access denied` state; `FleetCheck::kubernetes` and `fleet_fold::fold_uniform` for embedders ([#619](https://github.com/devlawey/filar/issues/619)).
- A blank row left by Add source on the launcher's Logs tab no longer blocks Launch: it is skipped like blank host and group rows and never written to `config.toml`; log-source errors now name the Logs tab ([#616](https://github.com/devlawey/filar/issues/616)).
- Tabs of the same Kubernetes cluster are now distinguishable: a cluster tab is labelled `cluster/namespace`, a repeated label gets `#2`, `#3`, and long labels are cut to 32 columns ([#617](https://github.com/devlawey/filar/issues/617)).
- The command arbiter now audits requests in Kubernetes cluster tabs and fleets too (typed `k8s_*` calls, `query_logs`, `pod_logs_history`): the verdict appears in the confirmation, never blocks or approves; `KubeAgent::arbiter` for embedders ([#620](https://github.com/devlawey/filar/issues/620)).

## [3.0.2] - 2026-11-03

### Added

- Log sources in the launcher and the feed: a Logs tab to add, remove and Check `[[log_sources]]` (keys masked, saved to the OS store at Launch; `config.toml` and `pending_launch.json` carry only `key_env`), a log query block in the TUI feed with a summary line (source, language, window, lines, truncated) and the raw lines on expand, and log query counts per source in F1 → Usage; `AgentEvent::LogQueryFinished` for embedders ([#584](https://github.com/devlawey/filar/issues/584)).
- `pod_logs_history`: a pod's (or a label selector's) history from the log source linked to its cluster (`clusters`), in cluster and pod tabs; filar writes the LogsQL / LogQL / `query_string` from namespace, pod or labels and container using `k8s_fields`, the query is shown in the confirmation and goes through the `query_logs` frame and gate; in a fleet one query covers every pod, asked once, answered as a per-pod table; a cluster without a linked source gets a clear hint ([#583](https://github.com/devlawey/filar/issues/583)).
- OpenSearch / Elasticsearch log sources (`kind = "opensearch" | "elasticsearch"`): only `POST /{index}/_search`, filar-owned time window on `time_field`, `query_string` or JSON query DSL in `bool.must`, newest-first sort, capped `track_total_hits`, `_source` limited by `fields`, `ca_file` for a private CA, basic/bearer/api-key auth; `k8s_fields` presets (vlagent, fluent-bit, filebeat, promtail) for the prompt; errors shown as `type: reason` ([#581](https://github.com/devlawey/filar/issues/581)).
- Grafana Loki log source (`kind = "loki"`): LogQL over `/loki/api/v1/query_range` (newest first), `X-Scope-OrgID` tenant, basic/bearer auth, streams as lines with their labels and metric queries (`matrix`) as a folded series table; errors to the model without the key ([#582](https://github.com/devlawey/filar/issues/582)).
- VictoriaLogs log source (`kind = "victorialogs"`): LogsQL over `/select/logsql/query`, tenant headers, basic/bearer through a proxy, newest-first unless the query sorts, server errors shown to the model without the key; `docker/logs` describes a local test store ([#580](https://github.com/devlawey/filar/issues/580)).
- `[[log_sources]]` and the `query_logs` agent tool: centralised log stores (VictoriaLogs, OpenSearch/Elasticsearch, Loki) queried over HTTP from any single-target tab inside a filar-owned frame — mandatory window capped by `max_window_hours`, `max_lines`, per-line and per-answer byte caps with streamed reading, timeout and cancellation that closes the connection — with a folded, redacted answer and the read-only API gate; keys by `key_env` only (adapters follow in #580–#582) ([#579](https://github.com/devlawey/filar/issues/579)).
- Ephemeral debug containers for shell-less pods, by explicit user action only (Ctrl+B): image from `[[kube_clusters]].debug_images`, a confirmation that states the container stays in the pod spec, rights no wider than the target container, a trace in the feed and session export, and a pod tab in the debug container whose agent reads the app through `/proc/1/root`; documented exception to invariant 1 in `AGENTS.md` ([#576](https://github.com/devlawey/filar/issues/576)).
- `pod_http_get`: the cluster-tab agent reads a pod's own diagnostic endpoints (`/metrics`, `/healthz`, pprof text profiles) through port-forward — GET only, declared or `diagnostic_ports` ports only, 1 MiB cap, redaction, and a Prometheus view of the requested or top metrics; `[[kube_clusters]].diagnostic_ports` and `ClusterApi::pod_http_get` ([#578](https://github.com/devlawey/filar/issues/578)).
- `KubeExecutor`: a persistent shell in a pod's container over the Kubernetes `exec` API — pod by name or selector, container choice, interrupt via a second exec or honest shell recreation, one silent reconnect with pod-change events, distinct RBAC/admission-policy denials, and `PodLimits` from the pod spec ([#563](https://github.com/devlawey/filar/issues/563)).
- `filar_agent::background::reset_log_dir(session_id)` for embedders: drops a session's cached background-job log directory when its target changes (reconnect, transport swap, replaced pod) so the next job probes again ([#599](https://github.com/devlawey/filar/issues/599)).
- Ctrl+T in a pod tab opens an interactive terminal in the same pod and container (a TTY exec like `kubectl exec -it`, with window resize and Ctrl+C), independent of the agent's shell; `KubeExecutor::open_terminal` / `KubeInteractive` for embedders ([#577](https://github.com/devlawey/filar/issues/577)).
- Pod tabs in the TUI: enter a pod from a cluster tab (Ctrl+E or a row in Ctrl+O; pod list with filter or a label selector, then the container) or with `--target cluster/namespace/pod-or-selector`; status bar with the pod, container and known limits, full limits in F1, the target line in the confirmation dialog (red for `prod` or a tightening tag policy), a feed line when the pod is replaced, honest refusals for Ctrl+T/Ctrl+G, fallback to the cluster on RBAC or policy denials, and save/restore of pod tabs ([#565](https://github.com/devlawey/filar/issues/565)).
- Pod-shell agent mode: a system prompt for working inside a container (ephemeral filesystem, no package installs, persistent shell, known `PodLimits` as facts and the shared-memory-limit rule) and a pod target with its limits for the arbiter and safety rating ([#564](https://github.com/devlawey/filar/issues/564)).

### Fixed

- The confirmation dialog shows a long command whole (or marks it `… (command truncated)`) instead of silently cutting it after its first row, draws line breaks in the explanation instead of gluing the lines together, and keeps the command on screen when the dialog has room for a single row ([#608](https://github.com/devlawey/filar/issues/608)).
- Pod terminal (Ctrl+T): no output after it is closed, a stuck keystroke or resize no longer holds the input or resize lock for later ones, and the refusal in a pod tab without a shell tells "still connecting" from "shell lost" ([#605](https://github.com/devlawey/filar/issues/605)).
- Background jobs on remote hosts and in pods pick a writable directory for their log (`$TMPDIR`, `/tmp`, `/dev/shm`) and fail with a clear message when there is none or the log cannot be created, instead of a job that "exits" with no output ([#599](https://github.com/devlawey/filar/issues/599)).
- A command's working directory is no longer lost when the shell's marker line arrives split across two reads ([#561](https://github.com/devlawey/filar/issues/561)).

## [3.0.0] - 2026-10-31

### Added

- Kubernetes fleet TUI: kube groups in Ctrl+O, pod/cluster-aware confirmation
  radius and answered counts, full-member difference tables with distinct
  RBAC/disappearance outcomes, and secret-free frozen-fleet session restore
  ([#569](https://github.com/devlawey/filar/issues/569)).
- Read-only Kubernetes fleets in `[[host_groups]]`: frozen ready-pod or
  cluster/namespace composition across configured clusters, bounded typed API
  fan-out with per-member deadlines, redacted difference folds, distinct
  RBAC/disappearance outcomes, new-pod notices, one fleet-wide confirmation,
  and pod-safe fleet runbooks ([#568](https://github.com/devlawey/filar/issues/568)).
- One-shot `KubeFleetApproval` bound to the frozen fleet and exact typed call,
  with cancellable, deadline-bounded fleet discovery ([#568](https://github.com/devlawey/filar/issues/568)).
- Kubernetes clusters in the GUI launcher with local kubeconfig context discovery, a single-request Check, config/pending-launch persistence, explicit import/export skip notices, and `--target cluster[/namespace]` ([#566](https://github.com/devlawey/filar/issues/566)).
- Kubernetes cluster tabs in the TUI: Ctrl+O target and namespace selection,
  typed read-only agent calls with collapsible API blocks, target-aware
  confirmations, status/ASCII rendering, shell-action refusals and reconnecting
  session restore ([#575](https://github.com/devlawey/filar/issues/575)).
- Read-only Kubernetes agent tools over `ClusterApi`: typed resource, event, log,
  metrics and rollout calls with compact tables, bounded redacted output,
  confirmation/tag policies, a cluster-tab prompt and CrashLoopBackOff/OOMKilled
  eval coverage ([#574](https://github.com/devlawey/filar/issues/574)).
- Kubernetes agent-output redaction for environment values, sensitive metadata, ConfigMaps, container arguments and logs, with narrowly scoped and visibly marked reveal settings ([#573](https://github.com/devlawey/filar/issues/573)).
- Read-only Kubernetes transport behind the default `kube` feature: `ClusterApi`
  and `KubeClusterApi` cover pods, events, bounded logs, workloads, rollouts,
  nodes, metrics, networking resources, ConfigMaps and namespaces, with explicit
  contexts, RBAC namespace fallback and no write or Secret API
  ([#572](https://github.com/devlawey/filar/issues/572)).
- Kubernetes targets in the config: `[[kube_clusters]]` (`KubeCluster`,
  `Config::kube_clusters`) — a mandatory kubeconfig `context`, optional
  kubeconfig path, namespaces with a default, a per-request timeout and tags
  that feed `[[tag_policies]]`; validated at load with errors naming the
  target and field, and target names are now unique across SSH targets and
  clusters together ([#562](https://github.com/devlawey/filar/issues/562)).

## [2.0.7] - 2026-10-21

### Added

- Command safety rating (engine): a decision model configured in
  `[risk_scorer]` (e.g. `typesafe/jev-1.14` via the Decisions API) rates every
  command the agent proposes, 0–100% where 100% is safe, in every
  confirmation mode — asynchronously and without touching the confirmation
  gate; the key has its own `key_env` (`AgentEvent::CommandScored`,
  `CommandProposed::proposal_id`) ([#549](https://github.com/devlawey/filar/issues/549)).
- Command safety rating with any OpenAI-compatible chat model whose server
  returns `logprobs` (`kind = "chat-logprobs"`, e.g. a local llama.cpp or vLLM
  server): the percentage comes from the log-probabilities of a one-digit
  answer, and a server without logprobs reports the rating as unavailable
  ([#550](https://github.com/devlawey/filar/issues/550)).
- TUI shows the command safety rating: `Safety: N%` in the confirmation
  dialog (it opens at once and fills in) and an `[N%]` badge before the
  command in the feed, coloured by `warn_below` / `danger_below`, `~` when
  the model is unsure, `unavailable` on failure; a `Risk scorer` line in F1
  ([#551](https://github.com/devlawey/filar/issues/551)).
- Launcher: a "Command safety score" block — on/off, Decisions API or chat +
  logprobs, address, model, a masked key saved to the OS credential store
  under its own name (or "no key" for a local server), and the colour
  thresholds; written to `config.toml` and passed to the TUI without the key
  ([#552](https://github.com/devlawey/filar/issues/552)).

## [2.0.6] - 2026-10-20

### Added

- File panels: create a folder in the active panel's directory with F7 or
  `m` — locally or on the host over SFTP; the name is checked first and the
  new folder is selected ([#546](https://github.com/devlawey/filar/issues/546)).

### Fixed

- File panels: a finished copy leaves the Ctrl+J operations panel and the
  `ops` counter right away — its result is already in the chat — so the
  panel no longer stays docked after copying; background jobs and the fleet
  are unchanged ([#545](https://github.com/devlawey/filar/issues/545)).

## [2.0.5] - 2026-10-20

### Added

- File panels (Ctrl+G): the local disk and an SSH host side by side, each
  panel's host picked with Ctrl+O from the configured targets; browse folders
  with Enter / Backspace. The tab's host opens over the tab's own connection;
  hosts connect with their saved secrets, as Ctrl+O does
  ([#535](https://github.com/devlawey/filar/issues/535)).
- File panels copy files and folders between the two panels — local to host,
  host to local, host to host: mark with Space, copy with F5 or `c`. Every copy
  is confirmed first, an existing file is replaced only when you say so, a
  copy can be cancelled with Ctrl+Z and keeps running in the background when
  the panels close (progress under Ctrl+J, result in the chat)
  ([#536](https://github.com/devlawey/filar/issues/536)).
- Engine: `FileTransfer` trait with a local implementation — list, stat, read,
  write, rename and permissions on one side of a file copy, the base of the
  upcoming file panels ([#532](https://github.com/devlawey/filar/issues/532)).
- Engine: `SftpFileTransfer` — the `FileTransfer` of an SSH host over the
  standard SFTP subsystem, on a tab's existing connection or a connection of
  its own; files a side had to leave behind reach `CopyReport::leftover_parts`
  through `FileTransfer::take_leftovers`
  ([#533](https://github.com/devlawey/filar/issues/533)).
- Engine: `copy()` — copy files and directories between two `FileTransfer`
  sides with progress, cancel, overwrite decisions and `.filar-part` writes
  renamed into place ([#534](https://github.com/devlawey/filar/issues/534)).

## [2.0.4] - 2026-10-17

### Fixed

- Each request no longer sends the user's question to the model twice in a
  row ([#526](https://github.com/devlawey/filar/issues/526)).
- Terminal mode (Ctrl+T): Ctrl+C, Ctrl+D, Ctrl+Z, Ctrl+R and the other Ctrl
  keys work on a Cyrillic keyboard layout; on Windows they used to reach the
  shell as a Cyrillic letter ([#528](https://github.com/devlawey/filar/issues/528)).
- The agent no longer "runs" commands by writing them as text with invented
  output, and no longer stops after announcing an action ("Let me check the
  logs:"): earlier commands are replayed to the model as real tool calls, an
  answer that writes a command as text is marked as not executed, an
  announcement without a tool call is followed up once, and a text-only answer
  the provider cut off (`finish_reason` `length` or `content_filter`) says so
  ([#525](https://github.com/devlawey/filar/issues/525)).
- Windows, local mode: PowerShell progress (`Test-NetConnection`,
  `Test-Connection`, `Invoke-WebRequest`) no longer paints a dark-cyan pane
  over the TUI and leaves fragments behind; agent commands and background jobs
  run in their own hidden console with progress silenced
  ([#523](https://github.com/devlawey/filar/issues/523)).

## [2.0.3] - 2026-10-15

### Added

- Read-only fleet commands accept single quotes: a quoted word is checked as
  the argument the host will receive (`grep -E '^ID=|^VERSION_ID=' …` runs,
  `file '--compile'` is still refused); double quotes, `$`, `\` and globs
  are still refused ([#515](https://github.com/devlawey/filar/issues/515)).

- `nproc`, `lsmod` and `getconf` run in read-only (fleet) sessions
  ([#516](https://github.com/devlawey/filar/issues/516)).

### Fixed

- Parallel first connections (a fleet) no longer write interleaved lines into
  filar's `known_hosts`. A damaged line is no longer read as an unknown host
  — which silently re-trusted any key on every connection — but reported,
  and no new host key is trusted until it is fixed
  ([#521](https://github.com/devlawey/filar/issues/521)).

- The fleet agent is told how to open one host (`Ctrl+O`, not `Ctrl+J`),
  which quoting the read-only gate accepts, to explain a failed host only by
  its exit code and error line, and that a container's `uname` names the
  machine it runs on ([#514](https://github.com/devlawey/filar/issues/514)).

- A fleet host whose command failed shows its exit code instead of a bare
  "error", in the summary panel together with the first line of the error.
  The agent gets that line too when it can be quoted like a short answer
  (an ad-hoc command, a short plain line); otherwise the exit code alone.
  Hosts that failed the same way are grouped
  ([#513](https://github.com/devlawey/filar/issues/513)).

## [2.0.2] - 2026-10-11

### Added

- Fleet (read-only) sessions can run diagnostics in their read-only forms:
  `systemctl status`/`--failed`/`list-units`, `journalctl`, `dmesg`,
  `ip … show`, `dpkg -l`/`-s`, `rpm -q`, `sshd -V`, `zcat`; every other form
  of these tools is still refused before it reaches a host
  ([#504](https://github.com/devlawey/filar/issues/504)).

### Changed

- In a fleet the agent is now quoted short plain-text answers (up to 10 lines
  and 1 KB — a hostname, a version) instead of digests only; longer and
  binary answers stay digests. It is told not to guess values it was not
  shown and not to report naturally varying values (uptime, load, memory) as
  anomalies ([#505](https://github.com/devlawey/filar/issues/505)).

### Fixed

- The F1 help overlay wraps long descriptions at word boundaries inside the
  description column instead of breaking them mid-phrase and continuing at
  the left edge; its scroll and row counter follow the wrapped rows
  ([#500](https://github.com/devlawey/filar/issues/500)).

- The key hint of the fleet summary panel wraps instead of being cut off at
  the docked width, and the operation headline breaks between words
  ([#503](https://github.com/devlawey/filar/issues/503)).

- Host groups created, edited or removed in the launcher apply to the session it
  starts, like hosts do, instead of after the next restart
  ([#501](https://github.com/devlawey/filar/issues/501)).

- In terminal mode the status-bar directory follows `cd` in a POSIX shell too
  — over SSH and in a local Linux/macOS tab — without typing anything into
  the shell ([#499](https://github.com/devlawey/filar/issues/499)).

- A fleet command that prints binary data (`cat` of an archive or an
  executable) shows one line with its size and digest in the summary panel
  instead of garbage
  ([#502](https://github.com/devlawey/filar/issues/502)).

## [2.0.1] - 2026-10-07

### Fixed

- A password-login SSH host without "Save password" (or `filar --target` with
  `auth = "password"` and no `SSH_PASSWORD`) asks for the password in the
  terminal without echo instead of failing with "missing secret", and offers
  to save it after a successful login
  ([#495](https://github.com/devlawey/filar/issues/495)).

- `Ctrl+V` in terminal mode pastes the clipboard into the shell instead of
  sending `^V`; pastes use bracketed paste when the shell enabled it, so
  multi-line text is inserted rather than run
  ([#494](https://github.com/devlawey/filar/issues/494)).

- Local agent and `!` commands keep the working directory between calls on
  Windows, macOS and Linux, and the status bar shows it after each command;
  a cancelled local command no longer outlives its shell on Unix
  ([#493](https://github.com/devlawey/filar/issues/493)).
- `Ctrl+T` back into a hidden terminal moves its shell to the directory the
  agent or `!` went to, if the shell sits at its prompt — locally and over SSH
  ([#493](https://github.com/devlawey/filar/issues/493)).

## [2.0.0] - 2026-09-29

### Added

- GUI launcher: each SSH host picks its login method — SSH agent (default for
  new hosts), key file or password; an encrypted key's passphrase can be
  saved in the OS credential store and is checked before launch
  ([#489](https://github.com/devlawey/filar/issues/489)).

- Host list import/export and the synced `[[ssh_targets]]` carry the login
  method and the key file path; hosts saved before keep password login
  ([#489](https://github.com/devlawey/filar/issues/489)).

- Passphrase-protected SSH keys (`type = "key"`): the passphrase comes from
  the OS credential store (`ssh_key_passphrase:<target>`), `SSH_KEY_PASSPHRASE`
  or a no-echo prompt (terminal for `--target`, masked input on `Ctrl+O`), is
  checked locally and asked again when wrong; fleets use a stored per-host
  passphrase only. `SshAuth::Key` gains a never-serialised `passphrase`
  ([#480](https://github.com/devlawey/filar/issues/480)).

- SSH agent login (`type = "agent"`, the default): keys of the running agent
  are offered in turn until the server accepts one — `SSH_AUTH_SOCK` on
  Unix, the OpenSSH agent pipe or Pageant on Windows — with clear errors for
  a missing agent, an empty agent and rejected keys; fleets now include agent
  hosts ([#479](https://github.com/devlawey/filar/issues/479)).

- Fleet mode documentation: README feature entry, a "why no writes" overview
  in USER_GUIDE §4.8, the engine contracts in `docs/ENGINE_API.md` (no trait
  changed; `ReadOnlyExecutor` and `FleetExecutor` implement `CommandExecutor`)
  with an `engine-v2.0.0` upgrade table, and fleet scenarios in
  `docs/SMOKE.md` ([#444](https://github.com/devlawey/filar/issues/444)).

- A runbook from a fleet session is a procedure for the group — which checks
  to run across it, in which order, what counts as a divergence — and host
  names, addresses and accounts are scrubbed in code from both the transcript
  sent to the model and its reply
  ([#443](https://github.com/devlawey/filar/issues/443)).

- Fleet sessions are saved to a file of their own and restore (F3 or
  `--session`) as the fleet layer over the composition they were saved with,
  not the group's current tags; a saved host no longer in the config is named
  in the feed instead of being dropped. `filar_core::Session` gains
  `fleet: Option<FleetSnapshot>` and `FleetOperation::restore`
  ([#442](https://github.com/devlawey/filar/issues/442)).

- `Ctrl+S` in the fleet saves one file into `<save_dir>/<group>/` (the group
  name sanitized like a target alias) and appends a `## Fleet` section: the
  last operation's headline and every host of the composition with its state
  — no contact, skipped, n/a and cancelled included
  ([#441](https://github.com/devlawey/filar/issues/441)).

- Fleet check "file against a reference": a catalog entry with `file` and
  `reference_host` or `reference_sha256` compares the file's SHA-256 on every
  host with the golden host's or the given digest — the content is never read
  or shown to the model — and the summary names who matches, who differs and
  whose file is missing (a state of its own, not an error)
  ([#440](https://github.com/devlawey/filar/issues/440)).

- The status bar in the fleet shows the group, how many of its hosts answered
  (`fleet web · 11/12 live`, counting up live during an operation) and the
  session cost; on a narrow terminal its segments give way in one documented
  order (context fill, model, tokens, operations, tags), and the essentials
  stay visible at 80 columns
  ([#439](https://github.com/devlawey/filar/issues/439)).

- The fleet's difference table lives in the side panel (`^J`): one entry per
  group of hosts that answered the same, with a sample answer clamped to one
  line and expandable with `Enter`, and the hosts without an answer (no
  contact, n/a, …) listed apart with their reason; readable at 80 columns
  and in ASCII mode. The feed keeps one headline line per fleet command, and
  the samples never reach the model
  ([#438](https://github.com/devlawey/filar/issues/438)).

- `Ctrl+Z` in the fleet cancels the whole operation: queued hosts are not
  started, running commands are interrupted on the hosts themselves (Ctrl-C),
  and the answers collected before the cancel are kept and shown, the rest
  marked `cancelled` — a state that neither fails the operation nor gets
  retried ([#437](https://github.com/devlawey/filar/issues/437)).

- Fleet credentials are per host: each host connects with its own secret
  (key, config password, or `ssh_target:<name>` in the OS credential store),
  resolved on entry; a host without them drops out, is left out of the gate's
  radius and is marked `skipped` in every summary, while the fleet runs on the
  rest; the shared `SSH_PASSWORD` and `Ctrl+P` secrets never reach fleet hosts
  ([#436](https://github.com/devlawey/filar/issues/436)).

- The fleet runs the agent: each command goes to every host of the group
  behind one confirm gate that shows the host count (`l` lists the hosts),
  takes one approval for a read-only command in every confirm mode, names the
  radius in the `F2` explanation, and refuses any changing command before
  asking; the model gets the summary and fold, never host output
  ([#435](https://github.com/devlawey/filar/issues/435)).

- Single-host features in the fleet are refused with a reason and the way to
  get them (`Ctrl+O` into the host): terminal, `!cmd`, password input, path
  picker, session restore; the fleet's help bar shows only what works there,
  and an agent built with `AgentBuilder::fleet(true)` is not offered
  `read_file`/`list_dir` at all
  ([#434](https://github.com/devlawey/filar/issues/434)).

- `Ctrl+O` inside the fleet drills into one of its hosts: the host opens as a
  new ordinary tab with its own connection while the fleet stays open, and
  the overlay there lists only the fleet's hosts
  ([#433](https://github.com/devlawey/filar/issues/433)).

- The fleet layer in the TUI: one dialogue over a host group, entered with
  `--group <name>` or a group row in `Ctrl+O`, kept apart from the tab row
  and closed with `Ctrl+W`; `Ctrl+N` inside it opens an ordinary tab, and
  the single-target mode is unchanged. The group's hosts are fixed on entry;
  running the agent across them is not wired yet, so nothing is sent
  ([#432](https://github.com/devlawey/filar/issues/432)).

- A side panel for background operations in the TUI: an "operation → hosts"
  tree with the selected host's output tail, docked on terminals 120+ columns
  wide and a `Ctrl+J` drawer below that, plus an `ops ▸2 ✓1` counter in the
  status bar that stays visible with the panel closed and on every tab
  ([#431](https://github.com/devlawey/filar/issues/431)).

- Fleet results folded into one difference table, which is the only thing
  about an operation the model is given: the comparison is done in code, and
  no host's raw output reaches the context — a check with a preprocessor is
  compared on its declared columns, one without is compared by digest with
  only the agreement structure reported. A compromised host can therefore
  corrupt the contents of its own cell and nothing else: not the command,
  not the host list, not the actions taken about the other hosts
  ([#430](https://github.com/devlawey/filar/issues/430)).

- Bounded auto-retry for fleet hosts that stayed silent: only a timeout or a
  lost connection is asked again, an execution error never is, and a host
  answering on a later round replaces its earlier row in the summary
  ([#429](https://github.com/devlawey/filar/issues/429)).

- Per-host states in a fleet operation's result, so an unreachable host is
  a cell in the table rather than a failed operation: the operation fails
  only when no asked host answered, and the summary always names how many
  stayed silent ([#428](https://github.com/devlawey/filar/issues/428)).

- Fleet fan-out: one command per host across an operation, with at most the
  group's `max_parallel` hosts in flight at a time and a deadline **per
  host** rather than one for the whole operation, so a wedged machine
  becomes a single timed-out cell instead of holding up the summary for
  everyone else. A timed-out command gets a bounded, best-effort
  cancellation attempt — so the host's shell is not left waiting on it
  whenever the host still answers — and the slot then goes to the next host
  in the queue ([#427](https://github.com/devlawey/filar/issues/427)).

- Fleet operations: the layer above a session, pairing one question with a
  set of hosts. A group's tag rule is resolved once, when the operation is
  opened, and the hosts, policy and limits are frozen there — so output from
  a host can never change the set of hosts, and a host taking part stays
  available to a normal tab at the same time
  ([#426](https://github.com/devlawey/filar/issues/426)).

- Per-OS command variants for fleet checks, with the host's family detected
  once per session from `/etc/os-release`; a check with no variant for a
  host is reported as not applicable rather than failed
  ([#425](https://github.com/devlawey/filar/issues/425)).

- Declarative fleet-check catalog: six built-in checks plus user-defined ones
  from `fleet_checks.toml`, all bound by the read-only allowlist
  ([#424](https://github.com/devlawey/filar/issues/424)).

- Service, process, socket, journal and network output preprocessors, each
  pinning one canonical invocation: `systemctl list-units --output=json` →
  `unit/load/active/sub/description`, `ps -eo pid,ppid,user,rss,pcpu,comm` →
  process rows, `ss -H -n` — optionally with `-l` or `-a`, which select which
  sockets are listed — → `netid/state/recv_q/send_q/local/peer` (reading
  both the six-field internet and eight-field unix socket shapes),
  `journalctl --output=json` → `timestamp/unit/priority/message` from
  journald's JSON Lines, and `ip -j addr` → one
  `ifname/ifindex/operstate/family/address` row per address, keeping a row for
  an interface that has none. A host without systemd degrades to raw text
  rather than failing, whether `systemctl` refuses to talk to the bus or is
  absent altogether ([#423](https://github.com/devlawey/filar/issues/423)).

- Package and application-version output preprocessors: `dpkg-query` and
  `rpm` each claim one pinned template
  (`-W -f='${Package}\t${Version}\n'`,
  `-qa --qf='%{NAME}\t%{EPOCHNUM}:%{VERSION}-%{RELEASE}\n'` — the rpm version
  carries the full `EPOCH:VERSION-RELEASE` identity, since RPM compares the
  epoch first and `1:2.0-3` is not `2:2.0-3`) and yield `package`/`version`
  rows, while `nginx -v` and `php -v` banners yield `program`/`version`/`raw`.
  A banner whose version cannot be read is reported with an empty `version`
  and its original line in `raw` rather than dropped, so an odd host stays
  visible in a fleet comparison instead of falling back to raw output
  ([#422](https://github.com/devlawey/filar/issues/422)).

- Two more output preprocessors on top of the framework: `df` also claims
  `--output=source,size,used,avail,pcent,target` (the same six columns its
  positional parse already reads, requested explicitly for a guaranteed
  column set), and a new `lsblk --json`/`-J` preprocessor flattens block
  devices and their `children` partitions into `name/size/type/mountpoint`
  rows, reading either the older singular `mountpoint` field or the newer
  `mountpoints` array. Busybox `df`/`lsblk` (Alpine), which reject
  `--output`/`--json` outright, are still claimed syntactically but degrade
  to raw text instead of panicking, since their output no longer matches
  the expected shape
  ([#421](https://github.com/devlawey/filar/issues/421)).

- The agent crate gains an output-preprocessor framework: an
  `OutputPreprocessor` is a pure function from a command's output to a typed
  table (columns + rows), a `PreprocessorRegistry` consults its claimants in
  order, and any output no preprocessor claims — or that the claiming one
  cannot parse, e.g. truncated — falls back to the raw text untouched. The
  first built-in reads GNU `df` into
  `filesystem/size/used/avail/use_percent/mount` rows; the modes that change
  the column set (inode, type, custom fields) are not claimed, exact names
  or getopt abbreviations alike (`--ino`, `--out=…`), and fall back to raw
  ([#420](https://github.com/devlawey/filar/issues/420)).

- A host-group `read-only` policy is now enforced by the transport, not the
  prompt: `ReadOnlyExecutor` wraps the SSH executor of every session whose
  target matches a read-only group and refuses any command outside a
  built-in allowlist of pure readers before it is sent. Segment separators
  (`;`, `&&`, `|`), command/process substitution, heredocs, input
  redirection, background execution and shell metacharacters the host would
  re-expand (`$`, quotes, backslash, braces, globs) cannot smuggle a write
  past the gate; output redirection is limited to `/dev/null` and fd
  duplication, and the write flags of `sort`/`date`/`file` are refused in
  every getopt spelling (`-ro`, `-oFILE`, `--out=`)
  ([#419](https://github.com/devlawey/filar/issues/419)).

- Host groups (`[[host_groups]]` in `config.toml`): a named tag rule where
  a host joins only when it carries **all** the listed tags, carrying the
  group's `read-only` policy, parallelism limit, per-host timeout and an
  optional LLM profile. The launcher's Groups tab edits groups and shows the
  effective composition live ("Effective now: N hosts — …"), so the blast
  radius of a rule is visible while it is written; an empty rule selects
  nothing, and empty/no-match states are stated explicitly, not as errors
  ([#418](https://github.com/devlawey/filar/issues/418)).

- The GUI launcher exports the host list to a secret-free TOML — the same
  `[[ssh_targets]]` shape `Import…` reads, one entry per host with the auth
  type (`password`/`key`) and no passwords, keys or key paths — so the
  fleet can be committed and shared; the TOML import reads the auth type
  back (unknown types are rejected, inline secrets are ignored) and an
  overwrite keeps the saved password only while the connection identity
  and password auth are unchanged
  ([#417](https://github.com/devlawey/filar/issues/417)).

- The GUI launcher imports a host list from one TOML (the config's own
  `[[ssh_targets]]` shape) or CSV file — addresses, ports, users and tags;
  secrets are never imported. Name collisions are resolved explicitly: one
  Skip / Overwrite / Rename policy, chosen in the dialog, applies to all
  colliding rows (the host list is locked until the decision is made), and
  a broken file leaves the existing list untouched; an overwrite keeps the
  saved password only while the address, port and user are unchanged
  ([#416](https://github.com/devlawey/filar/issues/416)).

- `Ctrl+O` host selection gained a substring search over target names,
  `user@host:port` and tags, a tag filter cycled with `Tab`, and grouping
  of the configured targets under non-selectable tag headers (untagged
  hosts last). The search line shows the cursor position among the
  matches, and the overlay renders entirely from the terminal glyph set,
  so conhost ASCII mode shows no box characters
  ([#415](https://github.com/devlawey/filar/issues/415)).

- Tag-bound confirmation policies (`[[tag_policies]]`): a policy may only
  tighten `confirm_mode` for targets carrying its tag — the effective mode is
  the strictest of the tab's own mode, the global mode and all matching
  policies, so a tag can never open more than the global mode allows and the
  strictest of several matched policies wins. The effective mode is shown in
  the status bar; choosing a host in `Ctrl+O` tightens it immediately, and
  while the connect is in flight the strictest of the old and the new
  target's policies stays in force — the mode is recomputed from the
  actually active transport only when the attempt settles (swap landed,
  failed, or cancelled)
  ([#414](https://github.com/devlawey/filar/issues/414)).

- SSH targets can carry free-form tags: the GUI launcher edits them per host
  (comma-separated `Tags` field) and the TUI status bar shows the active
  target's tags between host and path (`alias host [prod,web] pwd`), yielding
  the whole segment first when the bar is too narrow. Control characters are
  stripped from tag text at the launcher and again at the render sink, so a
  hand-written config cannot inject terminal escape sequences. Tag widths are
  measured in terminal cells, so a double-width tag cannot displace the
  right-aligned counters on a narrow bar
  ([#413](https://github.com/devlawey/filar/issues/413)).

- The GUI launcher's five fixed SSH slots are now an open-ended host list:
  hosts can be added, removed and reordered, and every saved host carries a
  mandatory alias that names its keyring entry. Pre-existing unnamed slots
  are migrated once to their `SSH1`–`SSH5` names as real aliases, so saved
  passwords survive ([#411](https://github.com/devlawey/filar/issues/411)).

### Changed

- The default LLM API key name is `FILAR_LLM_API_KEY`; `GLM_API_KEY` is
  still read as a fallback, with a warning
  ([#490](https://github.com/devlawey/filar/issues/490)).

- `[llm]` has no built-in model or endpoint; GLM is no longer a default
  ([#490](https://github.com/devlawey/filar/issues/490)).

- A launch with neither `[llm]` nor `[[llm_profiles]]` reports "no LLM
  configured" instead of calling a built-in provider
  ([#490](https://github.com/devlawey/filar/issues/490)).

- Removed the deprecated `filar_agent::GlmClient` alias and
  `secrets::glm_api_key()` (use `OpenAiCompatClient` and
  `secrets::default_llm_api_key()`)
  ([#490](https://github.com/devlawey/filar/issues/490)).

- `Ctrl+S` no longer generates a runbook unconditionally: the save overlay
  asks "Runbook: create one? [y/n]" (`н`/`т` on the Russian layout); the
  `.md` is written at once, `n`/Esc saves only the session without a model
  call. No question when `save_runbook = false`, the session has no executed
  commands, or a runbook is already generating
  ([#481](https://github.com/devlawey/filar/issues/481)).

- Path picker (`/`, `Ctrl+Shift+F`, `Ctrl+Shift+D`): `a` (`ф`) inserts the
  highlighted folder's path — on `..`, the folder being shown — while Enter
  opens folders in both pickers (the folder picker used to pick on Enter and
  could not go deeper); the footer names the keys and fits the overlay
  ([#483](https://github.com/devlawey/filar/issues/483)).

- `AgentEvent::CommandFinished` with `denied: true` may carry a short reason in
  `output` when the command was stopped without the user's answer (timed-out
  confirmation, the fleet gate refusing a write); the TUI shows it as
  `Denied: <command> — <reason>`
  ([#435](https://github.com/devlawey/filar/issues/435)).

### Fixed

- CLI launch (`--target`, no GUI) runs on the first `[[llm_profiles]]` entry
  instead of silently swapping it for the `[llm]` section and demanding
  `GLM_API_KEY`; a keyless first profile no longer asks for a key
  ([#490](https://github.com/devlawey/filar/issues/490)).

- CLI `--llm <name>` naming an unknown profile fails with "profile not
  found" instead of running on another provider
  ([#490](https://github.com/devlawey/filar/issues/490)).

- Windows, local: the directory changed in the terminal mode (`Ctrl+T`) now
  reaches the agent mode, `!` commands and the status bar — `cmd.exe` and
  PowerShell report it as OSC 7 from their prompt, and the `pwd` probe is
  chosen by the PTY shell, not the client OS
  ([#482](https://github.com/devlawey/filar/issues/482)).

- Cancelling an SSH command (`Ctrl+Z`, or a command timeout) now actually
  stops it on the host: the shell runs without a PTY, so the Ctrl-C byte it
  used to send interrupted nothing and was glued to the front of the next
  command, which then failed. The session learns its shell's PID on connect
  and cancel sends `SIGINT` to that shell's children over a separate `exec`
  channel — nothing is written to the remote host
  ([#437](https://github.com/devlawey/filar/issues/437)).

- A tab switching hosts with `Ctrl+O` refuses to send anything until the new
  connection is in place, and gets its previous label back if the switch
  fails — nothing runs on the old executor under the new host's name
  ([#433](https://github.com/devlawey/filar/issues/433)).

- `SshAuth`'s `Debug` no longer prints an inline SSH password in clear.
  Whether one is set stays visible, the value does not, so a `{target:?}`
  in a log line or a panic message can no longer leak it — including
  through every type that holds an `SshTarget`
  ([#426](https://github.com/devlawey/filar/issues/426)).

- GUI launcher: manual `[[ssh_targets]]` entries in `config.toml` are no
  longer hidden by the full rebuild of the launcher's own targets — they are
  merged into the launched session, after the launcher's hosts, with any
  inline password stripped before the payload is written
  ([#412](https://github.com/devlawey/filar/issues/412)).

## [1.0.7] - 2026-09-12

### Added

- The TUI status bar now shows the context fill: the latest request's
  measured prompt tokens against the active profile's `compact_at_tokens`
  ([#399](https://github.com/devlawey/filar/issues/399)).

- An explicit `Ctrl+S` can now also write a runbook beside the export: the
  session folded into a generalised, reusable procedure
  (`{stem}.runbook.md`, same target folder). The call is cancellable with
  `Ctrl+Z`, its cost is charged to the session, secrets are redacted from
  both the prompt and the written file, and the silent F2/exit transcript
  saves never make it. Opt out with `save_runbook = false`
  ([#401](https://github.com/devlawey/filar/issues/401)).

- The `Ctrl+S` overlay now shows the runbook's progress as its own second
  bar: waiting while the export is still being written, an indeterminate
  sweep while the model works, then a settled saved / skipped / cancelled /
  failed state — with the export's status line no longer standing in for it
  ([#409](https://github.com/devlawey/filar/issues/409)).

### Changed

- Ctrl+S exports and Explain-mode transcripts now go into a per-target
  subfolder of `save_dir` — the sanitized target alias, or `local/` for local
  tabs — instead of the export root, so sessions of different hosts no longer
  mix in one directory ([#400](https://github.com/devlawey/filar/issues/400)).

### Fixed

- Runbook and compaction generation now go through the streaming API: on the
  non-streaming path the total request timeout capped the whole generation,
  so a runbook over a large transcript died at `[timeouts].llm_secs` — and
  the swallowed body-read failure was reported as a JSON parse error instead
  of the timeout it was ([#405](https://github.com/devlawey/filar/issues/405)).

- GUI SSH launches are now labelled with the target alias (or `SSH{n}`
  without one) instead of the transport literal `ssh` — the session first
  line, the saved session `target` and the per-target export folder from
  #400 all carry the alias, and the executor is chosen by the SSH target
  itself, so an alias named `local` no longer selects the local executor
  ([#406](https://github.com/devlawey/filar/issues/406)).

## [1.0.6] - 2026-09-04

### Added

- Sessions now track how full the model's context is, measured from the
  `prompt_tokens` the provider reports for the most recent request rather than
  from the session's running total. A new per-profile `compact_at_tokens`
  setting (default `200000`, `0` disables) marks the point at which the history
  will be compacted; reaching it currently logs and shows a one-off notice in
  the feed, and the summarisation itself follows in a later change
  ([#376](https://github.com/devlawey/filar/issues/376)).

- The TUI now compacts a long history instead of only warning about it: the head
  is folded into a single summary and the last turns are kept verbatim. The feed
  shows a line before and after, and the summary stays there as a collapsed block
  you can expand. `Ctrl+K` compacts on request, regardless of the threshold
  ([#377](https://github.com/devlawey/filar/issues/377)).

- Compaction no longer depends on `compact_at_tokens` being set correctly. When
  the provider refuses a request because the context window is exceeded, the
  history is compacted and the request is sent once more, so a threshold set
  above the model's actual window is recovered from rather than fatal. A second
  overflow is reported instead of retried
  ([#378](https://github.com/devlawey/filar/issues/378)).

- A summary that comes back empty, unusably short, or as an outright error no
  longer costs you the history: the turn is sent with the full history and a
  warning appears in the feed. When the context is still over the threshold
  immediately after a compaction, the TUI now says the history cannot be reduced
  further and suggests starting a new session, rather than compacting again to
  no effect ([#378](https://github.com/devlawey/filar/issues/378)).

### Fixed

- `README.md` and `USER_GUIDE.md` now describe history compaction as it actually
  behaves in this release; the user guide had not mentioned the feature at all
  ([#395](https://github.com/devlawey/filar/issues/395)).

- `docs/ENGINE_API.md` now documents the three contract changes in this release
  — `ChatBlock::Summary`, the `summarise_history` signature, and
  `Session::folded_history` — with an upgrade table for embedders
  ([#393](https://github.com/devlawey/filar/issues/393)).

- `Ctrl+Z` during compaction now cancels the summarising request itself instead
  of leaving it to finish and be discarded, so a cancelled fold stops costing
  tokens ([#394](https://github.com/devlawey/filar/issues/394)).

- Compacting the history no longer shortens the transcript or the saved session:
  the folded head is kept alongside the compacted context
  ([#379](https://github.com/devlawey/filar/issues/379)).

- Session cost now includes the requests made to compact the history, counting
  a summary the model returns unusably short as well, since it is billed either
  way ([#387](https://github.com/devlawey/filar/issues/387)).

- Deleting a launcher profile no longer removes its stored API key when the
  deletion cannot be saved. The remaining profiles are checked first, so a
  malformed field elsewhere blocks the delete instead of leaving a profile in
  `settings.json` whose credential is already gone
  ([#385](https://github.com/devlawey/filar/issues/385)).

- The GUI launcher no longer rewrites a malformed field as a default when the
  profile it sits in is not the selected one. `temperature`, `max_tokens`,
  `top_p` and `compact_at_tokens` are now checked across every profile before
  anything is written, on save and on Launch alike, and the message names the
  offending profile and field
  ([#385](https://github.com/devlawey/filar/issues/385)).

- The GUI launcher no longer resets a profile's `max_tokens` to 4096 and drops
  its `top_p` on every save. Both are now editable in the Models tab, validated
  before Launch, and carried through `settings.json` and `pending_launch.json`;
  an empty `max_tokens` means the default and an empty `top_p` means the
  provider default ([#380](https://github.com/devlawey/filar/issues/380)).

- Streaming LLM replies no longer die on the first transient network hiccup
  with `stream error: error decoding response body`. A stream that breaks — or
  closes without delivering anything at all — before any text has been shown is
  retried transparently (same backoff as the connection retry), and the final
  error now names the attempt count, the elapsed time and the real cause
  instead of reqwest's top-level wrapper. The streaming client also stopped
  using a total request timeout, which silently capped every answer at
  `[timeouts].llm_secs`: for streaming that setting now bounds the pause
  between chunks, so long answers are no longer cut off
  ([#374](https://github.com/devlawey/filar/issues/374)).

- Redraw artifacts (leftover glyphs, one line painted over another) that
  persisted until the terminal window was resized. Raw command output reached
  the terminal with its control bytes intact — a `\r` from a progress bar moved
  the physical cursor out from under ratatui's buffer, so the diff skipped
  cells that were actually stale. Command output is now sanitised (CR/backspace
  resolved as cursor movement, ANSI escapes and remaining control characters
  removed) before it becomes chat lines, and a single full repaint settles the
  screen shortly after output stops
  ([#366](https://github.com/devlawey/filar/issues/366)).

- `sudo -S` combined with a `<<EOF` heredoc in one command silently fed the
  heredoc body to sudo as password attempts (the heredoc replaces the secret
  pipe's stdin), making Ctrl+P secrets appear "not substituted". The agent now
  gets explicit guidance on this stdin conflict when it fails, the system
  prompt forbids the combination, and substitution through the real local
  executor (pipeline and heredoc commands) is covered by regression tests
  ([#364](https://github.com/devlawey/filar/issues/364)).

## [1.0.5] - 2026-08-27

### Fixed

- Ctrl+S / F2 Explain export filenames keep Unicode (Cyrillic) letters in the
  topic slug instead of stripping them to empty and falling back to
  `{host}.{timestamp}.md`; emoji-only topics use a short `msg-<hash>` fallback;
  Explain transcript path upgrades once a topic appears
  ([#358](https://github.com/devlawey/filar/issues/358)).

- In-TUI path picker on SSH from a Windows client no longer mangles POSIX paths
  (`/` + `home` → `/home`, parent of `/home` → `/`); selection cursor is ASCII
  `>` so it does not render as `?`
  ([#359](https://github.com/devlawey/filar/issues/359)).

- Arbiter profile chosen in the GUI launcher is passed through `pending_launch.json`
  into the TUI (was ignored; CWD `config.toml` always fell back to the session
  profile). Confirm overlay labels same-vs-independent arbiter clearly
  ([#360](https://github.com/devlawey/filar/issues/360)).

## [1.0.4] - 2026-08-26

### Added

- Background job tools for long-running work: `start_background_job`,
  `background_job_status`, `cancel_background_job`, and `list_background_jobs`.
  Jobs are scoped per agent session; confirm-gate matches `run_command` for
  start, readonly allowlist for status/list, confirmation for cancel
  ([#349](https://github.com/devlawey/filar/issues/349)).

- Independent command arbiter: a second LLM audits each command awaiting
  confirmation, checking whether the explanation matches the command. Verdict
  is shown in the confirm dialog; user approval is unchanged. Config:
  `arbiter_profile` (optional) and `arbiter_enabled` (default `true`; runs only
  on `NeedsConfirmation`). Arbiter token usage appears separately in the F1 help
  overlay ([#353](https://github.com/devlawey/filar/issues/353)).

### Fixed

- Ctrl+S and F2 Explain Markdown exports now take topic slug from live chat
  (`App::messages`), not stale `Session::messages`; Explain transcript uses the
  same `{host}.{topic}.{timestamp}.md` naming as manual export
  ([#350](https://github.com/devlawey/filar/issues/350)).

### Changed

- Agent input path picker (`/`, `Ctrl+Shift+F`, `Ctrl+Shift+D`) is now an in-TUI
  overlay that lists directories on the **active target** (local FS or remote via
  readonly `ls` over SSH), replacing the native OS dialog that always showed the
  client filesystem ([#351](https://github.com/devlawey/filar/issues/351)).

## [1.0.3] - 2026-08-24

### Added

- Ctrl+S Markdown export filenames include a short topic slug from the first
  user message (`host.topic.date.time.md`)
  ([#343](https://github.com/devlawey/filar/issues/343)).
- Native file/folder picker in agent input: `/` at path-token start, `Ctrl+Shift+F`
  (file), `Ctrl+Shift+D` (folder); inserts quoted absolute path from local FS
  ([#344](https://github.com/devlawey/filar/issues/344)).

### Changed

- Password/TTY failure guidance shortened to a compact Ctrl+P /
  `$FILAR_SECRET_N` / `sudo -S` hint in command output
  ([#331](https://github.com/devlawey/filar/issues/331)).

### Fixed

- Paste into the input field uses char indices (not bytes), so UTF-8 /
  Cyrillic mid-string paste no longer panics or jumps the cursor
  ([#332](https://github.com/devlawey/filar/issues/332)).
- Chat wrap/pad use unicode display columns (and expand tabs) so long
  wrap / CJK / columnar output no longer leave stale glyphs after scroll
  ([#333](https://github.com/devlawey/filar/issues/333)).
- Shell (`!`) input prompt no longer double-spaces `$`, so the cursor sits
  after the last character instead of on it
  ([#337](https://github.com/devlawey/filar/issues/337)).
- Ctrl+T hide refreshes tab cwd via OSC 7 probe and `set_cwd` (status bar +
  agent) without tearing down the PTY; stale enter-time cwd no longer skips
  the probe ([#338](https://github.com/devlawey/filar/issues/338)).
- Ctrl+O host switch tears down the tab's interactive PTY/`TerminalModel`
  so the previous host's shell cannot be reused after reconnect
  ([#339](https://github.com/devlawey/filar/issues/339)).
- Confirm overlay no longer opens on the wrong tab when the agent on a
  background session requests approval; auto-switches to the originating tab
  ([#345](https://github.com/devlawey/filar/issues/345)).

## [1.0.2] - 2026-08-21

### Added

- Local / air-gapped OpenAI-compatible models: empty `key_env` means keyless
  (no `Authorization` header; redirects disabled); GUI hints for ollama URL and
  keyless status; clearer tool-calling and LLM timeout errors; README section
  ([#320](https://github.com/devlawey/filar/issues/320)).
- Agent rejects long wall-clock waits (`sleep` / `Start-Sleep` ≥ 30s) before
  execute and steers toward background + short poll (or Ctrl+T); timeout errors
  include the same guidance
  ([#323](https://github.com/devlawey/filar/issues/323)).

### Fixed

- Confirm modal clamps/truncates oversized commands so long heredocs no longer
  panic the TUI buffer; `PanicHookGuard` skips `take_hook` while unwinding
  ([#324](https://github.com/devlawey/filar/issues/324)).
- Chat scroll fully repaints the viewport (cell reset + width padding) so
  shorter lines no longer leave glyph artifacts from previous frames
  ([#325](https://github.com/devlawey/filar/issues/325)).
- Allowlist never auto-approves `sudo`/`su`/`doas` or write-form `sysctl`;
  Unix local agent children `setsid` so password prompts cannot overwrite the
  TUI; agent steers to Ctrl+P / `$FILAR_SECRET_N` + `sudo -S`
  ([#329](https://github.com/devlawey/filar/issues/329)).

## [1.0.1] - 2026-08-19

### Changed

- SSH status bar shows **alias** (or host-only when there is no alias),
  **host**, and last-known **pwd**. Local tabs still show `local` plus the
  process cwd. Interactive OSC 7 updates pwd; agent↔PTY sync is #313
  ([#309](https://github.com/devlawey/filar/issues/309)).
- Default command timeout is now 5 minutes (`[timeouts].command_secs = 300`).
  The value is applied to SSH marker wait and local subprocess execution, so
  long jobs such as `du`/`find` are no longer killed at 120s (SSH) or 60s
  (local) under default settings
  ([#308](https://github.com/devlawey/filar/issues/308)).

### Fixed

- GUI launcher: paste into API key / SSH password no longer keeps a trailing
  newline (or the space egui 0.29 substituted for it). Show-password /
  show-API-key toggles were added
  ([#312](https://github.com/devlawey/filar/issues/312)).
- Interactive terminal (Ctrl+T): drag-select copies to the clipboard like
  agent mode when the PTY has not requested mouse tracking. Apps that enable
  SGR/legacy mouse still receive events; Ctrl+C is unchanged
  ([#311](https://github.com/devlawey/filar/issues/311)).
- F1 help overlay no longer uses `⌘` on Windows (console fonts render it as
  `?`); macOS keeps Fn+F1 / Ctrl vs ⌘ wording
  ([#310](https://github.com/devlawey/filar/issues/310)).
- Interactive `cd` (Ctrl+T) is applied to the agent executor on return, and
  entering interactive starts the PTY in the tab cwd (local spawn cwd; SSH
  sends `cd`). Status-bar pwd tracks OSC 7, a POSIX leave-probe, and SSH
  `$PWD` in the command marker
  ([#313](https://github.com/devlawey/filar/issues/313)).

## [1.0.0] - 2026-08-17

### Added

- macOS 1.0.0 packaging decision: **binary-only** (not `.app` / not notarized);
  unsigned OSS policy aligned with Windows SmartScreen (#80); README and
  PLATFORM_NOTES quarantine / download notes
  ([#297](https://github.com/devlawey/filar/issues/297)).
- Dual-platform docs for 1.0.0: README badge and Getting Started cover
  Windows + macOS; USER_GUIDE Credential Manager / Keychain; SMOKE and
  PLATFORM_NOTES index findings from #289–#293
  ([#295](https://github.com/devlawey/filar/issues/295)).
- macOS keyboard notes: Ctrl (not ⌘), Fn+F1 for help, smoke checks, and
  help-overlay hints
  ([#292](https://github.com/devlawey/filar/issues/292)).

### Changed

- `prepare-release` skill: preflight accepts Windows + macOS from `release.yml`;
  `all` expects both jobs/assets; release notes list both binary names
  ([#296](https://github.com/devlawey/filar/issues/296)).
- Local interactive PTY (Ctrl+T) on Unix/macOS uses `$SHELL` when set to an
  existing file, otherwise `sh`; Windows remains `cmd.exe`. Agent
  `LocalExecutor` is unchanged (`sh -c` / PowerShell)
  ([#293](https://github.com/devlawey/filar/issues/293)).
- Desktop data directory now uses `dirs::data_dir()`:
  Windows `%APPDATA%\filar\`, macOS `~/Library/Application Support/filar/`,
  Linux `~/.local/share/filar/` (or `$XDG_DATA_HOME`). Legacy Unix
  `$HOME/filar` is migrated once on startup when the new path is empty
  ([#291](https://github.com/devlawey/filar/issues/291)).
- Release CI now builds and attaches both Windows (`*-windows-x86_64.exe`)
  and macOS (`*-macos-aarch64`) binaries to the same GitHub Release
  ([#289](https://github.com/devlawey/filar/issues/289)).

### Fixed

- GUI→TUI SSH password handoff now reads the OS keyring under
  `ssh_target:{alias|SSHn}` (same key the launcher writes), instead of the
  legacy `ssh{slot}` name that never matched
  ([#290](https://github.com/devlawey/filar/issues/290)).
- Docs: log file path documented as `{app data}/filar/logs/filar.log`
  (the `logs/` segment was missing in README)
  ([#291](https://github.com/devlawey/filar/issues/291)).

## [0.9.0] - 2026-08-15

### Added

- Ctrl+S session export: saves the current chat session as a Markdown file
  in the working directory. Russian layout (Ctrl+ы) also supported.
  A progress overlay shows during the save, and a toast confirms completion.
  (`save_in_flight` guard prevents concurrent saves.)
   ([#232](https://github.com/devlawey/filar/issues/232),
    [#233](https://github.com/devlawey/filar/issues/233),
    [#234](https://github.com/devlawey/filar/issues/234),
    [#235](https://github.com/devlawey/filar/issues/235)).
- Smooth progress animation during session save: the progress bar now
  shows intermediate states (0% → 50% → 100%) with brief pauses,
  instead of jumping instantly to completion.
  ([#240](https://github.com/devlawey/filar/issues/240)).
- Configurable save directory for session exports: `save_dir` in
  `config.toml` sets where Ctrl+S writes `.md` files (default: working
  directory). The GUI launcher gained a "Save directory" field with a
  Browse folder picker.
  ([#247](https://github.com/devlawey/filar/issues/247)).
- Explain (safe mode) confirm mode: `CommandConfirmMode::Explain` requires
  every command to have a mandatory `explanation` from the model. In this
  mode, `explanation` is added to the `required` array in all tool schemas,
  a SAFE MODE block is appended to the system prompt, and all commands
  (including read-only) require confirmation. Missing explanations are
  rejected with a retry limit of 2.
  ([#262](https://github.com/devlawey/filar/issues/262)).
- F2 key toggles Explain (safe mode) on/off at runtime, per-tab. If a
  confirmation is pending when F2 is pressed, it is aborted (denied).
  The status bar highlights Explain mode with an accent color.
  ([#263](https://github.com/devlawey/filar/issues/263)).
- Automatic Markdown session transcript in Explain mode: all commands,
  explanations, outputs, and denials are written to a single `.md` file
  in the configured save directory. The file is overwritten on each save.
  Errors are shown once per session without blocking the agent.
  ([#264](https://github.com/devlawey/filar/issues/264)).
- F2 visible in the help overlay (`F1`) and bottom help bar. README documents
  all four confirmation modes (`always`, `allowlist`, `never`, `explain`) and
  F2 in the keyboard shortcuts table. `docs/SMOKE.md` includes a safe-mode
  checklist.
  ([#265](https://github.com/devlawey/filar/issues/265)).
- Session launch context: saved sessions now record `ssh_info`, `model`,
  `api_base_url`, and `confirm_mode`. On restore (`--session`), the saved
  SSH host is surfaced in the tab label and the saved confirm mode is
  re-applied.
  ([#271](https://github.com/devlawey/filar/issues/271)).
- Periodic session auto-save: the active session is persisted every 30
  seconds (only when it changed) and once more from the panic hook, so
  closing the window or killing the process loses at most ~30 seconds of
  history. Each run reuses a single session id, and pruning keeps at most 10
  session files. Session writes are now atomic (temp file + rename), so a
  crash mid-write cannot corrupt a saved session.
  ([#272](https://github.com/devlawey/filar/issues/272)).
- F3 session selection overlay: restore a saved session from within the TUI.
  The overlay lists saved sessions (date, host, profile, preview); Enter
  restores messages/history/profile/tokens and re-initiates the SSH
  connection (password prompt via Ctrl+P), Esc cancels. F3 is shown in the
  bottom help bar and the F1 help overlay.
  ([#273](https://github.com/devlawey/filar/issues/273)).
- GUI launcher: clicking a saved session now auto-selects the matching SSH
  target (by host:port) and LLM profile (by name), and fills the Model / API
  base URL fields from the session's launch context. The session list shows
  the SSH host and model.
  ([#274](https://github.com/devlawey/filar/issues/274)).

### Fixed

- Explain mode transcript: each F2 toggle cycle now creates a new `.md`
  file. Previously the same file was reused across toggle cycles because
  `transcript_path` was never cleared on exit.
  ([#275](https://github.com/devlawey/filar/issues/275)).
- Transcript date now uses local time with timezone offset (via `chrono`).
  The initial "Connected to" message no longer includes the mode.
  ([#277](https://github.com/devlawey/filar/issues/277)).
- Safe mode (Explain) activation/deactivation messages added to the chat feed
  and transcript: "Safe mode (Explain) activated. Transcript: {path}" on F2
  entry, "Safe mode (Explain) deactivated" on exit.
  ([#277](https://github.com/devlawey/filar/issues/277)).

### Changed

- Session-save directory, LLM profiles and SSH targets are now passed from
  the GUI launcher to the TUI via `pending_launch.json`. The GUI no longer
  writes these launch-specific sections to `config.toml`; they remain only
  as a fallback for direct (non-GUI) TUI launches.
  ([#255](https://github.com/devlawey/filar/issues/255)).
- `tool_definitions()` now takes a `CommandConfirmMode` argument to produce
  mode-aware tool schemas. External engine consumers must update calls.
  ([#262](https://github.com/devlawey/filar/issues/262)).

### Fixed

- PowerShell error output (stderr) on Windows now displays correctly in
  UTF-8 — redirected to stdout via `2>&1` (local Windows executor only)
  ([#243](https://github.com/devlawey/filar/issues/243)).
- Fixed visual artifact in Thinking mode where the mode badge yellow
  background would bleed into adjacent cells during spinner animation
  ([#245](https://github.com/devlawey/filar/issues/245)).
- PowerShell output (including Russian error messages) on Windows now
  encodes as UTF-8 via `[Console]::OutputEncoding`, replacing the
  ineffective `chcp 65001` (which .NET ignores for piped output)
  ([#253](https://github.com/devlawey/filar/issues/253)).
- Fixed panic when agent output was truncated in the middle of a multibyte
  (e.g. Cyrillic) character — truncation is now by characters, not bytes
  ([#260](https://github.com/devlawey/filar/issues/260)).
- F3 session restore: selecting a saved SSH session no longer shows the
  remote host in the status bar before the connection is actually
  established. When the saved host matches a configured SSH target, the tab
  reconnects using that target's stored credentials (OS keyring /
  `SSH_PASSWORD` environment), falling back to a password prompt if none are
  available; otherwise it opens the password prompt and stays on its previous
  connection until the reconnect completes
  ([#287](https://github.com/devlawey/filar/issues/287)).

## [0.8.6] - 2026-08-02

### Fixed

- Russian characters in local command output on Windows are no longer
  displayed as question marks — `chcp 65001` (UTF-8) is now prepended to
  every PowerShell command
  ([#229](https://github.com/devlawey/filar/issues/229)).
- Visual artifacts when expanding/collapsing command blocks in chat are
  fixed — the chat area is now cleared before re-rendering
  ([#228](https://github.com/devlawey/filar/issues/228)).

## [0.8.5] - 2026-08-02

### Fixed

- Launcher-generated `[[ssh_targets]]` now replace ALL previous targets on every
  save, eliminating stale entries like `prod-web` with old addresses
  ([#222](https://github.com/devlawey/filar/issues/222)).
- Ctrl+O targets now use the correct authentication type: password-based
  authentication when `save_password` is set in the launcher, key-based
  otherwise ([#220](https://github.com/devlawey/filar/issues/220)).
- The status bar no longer shows "Connected to: local" after a failed
  `Ctrl+O` connection — error is in the chat, not the transport label
  ([#221](https://github.com/devlawey/filar/issues/221)).
- SSH password keyring key now matches between the launcher and the TUI
  runner, so saved passwords are found on `Ctrl+O` without re-prompting
  ([#226](https://github.com/devlawey/filar/issues/226)).

## [0.8.4] - 2026-08-02

### Fixed

- `merge_ssh_targets` now properly removes stale launcher targets by host match
  and no longer duplicates slot names when an alias is set, eliminating leftover
  targets like `prod-web` and `SSH1` from the `Ctrl+O` overlay
  ([#214](https://github.com/devlawey/filar/issues/214)).

## [0.8.2] - 2026-08-02

### Fixed

- SSH profiles configured in the GUI launcher are now synced to
  `[[ssh_targets]]` in `config.toml`, so `Ctrl+O` sees them
  ([#210](https://github.com/devlawey/filar/issues/210)).
- README and SMOKE.md now document the launcher → `config.toml` synchronisation
  flow for SSH targets ([#211](https://github.com/devlawey/filar/issues/211)).

## [0.8.1] - 2026-08-01

### Changed

- `Ctrl+O` now opens a visual host-selection overlay instead of cycling targets
  instantly. The overlay lists `local` plus all `[[ssh_targets]]` with navigation
  via arrow keys, `Enter` to select, and `Esc` to cancel
  ([#206](https://github.com/devlawey/filar/issues/206)).

### Changed

- `^O` hint bar and F1 reference now describe the host-selection overlay; README
  and SMOKE.md updated to match
  ([#207](https://github.com/devlawey/filar/issues/207)).

## [0.8.0] - 2026-08-01

### Added

- `Ctrl+O` cycles through SSH targets defined in `config.toml` (plus `local`),
  showing the target alias in the status bar and reconnecting only the active tab
  ([#200](https://github.com/devlawey/filar/issues/200)).
- SSH targets using password authentication are now supported by `Ctrl+O`, with
  the password resolved from the OS credential store, environment, or an
  interactive prompt ([#201](https://github.com/devlawey/filar/issues/201)).

### Changed

- `^O` now appears in the hint bar and F1 reference, and the README covers
  `[[ssh_targets]]`, host cycling, and password storage
  ([#202](https://github.com/devlawey/filar/issues/202)).

## [0.7.4] - 2026-07-31

### Fixed

- Token usage and the served model slug were attributed to the startup profile
  instead of the active one, because ordinary message sends did not record the
  pending profile ([#198](https://github.com/devlawey/filar/issues/198)).

## [0.7.3] - 2026-07-30

### Fixed

- The profile selected in the launcher is now actually used: sessions no longer always
  start on the first profile in `config.toml`, and the first `Ctrl+L` press no longer
  goes to waste ([#194](https://github.com/devlawey/filar/issues/194)).
- The status bar now follows the active LLM profile: the model slug and token usage
  update immediately on `Ctrl+L` instead of lagging until the next response
  ([#195](https://github.com/devlawey/filar/issues/195)).

## [0.7.2] - 2026-07-29

### Fixed

- The bottom hint bar now shows `F1`, so the full command reference is discoverable
  without reading the README ([#191](https://github.com/devlawey/filar/issues/191)).

### Added

- Session cost is now taken from OpenRouter's per-request `usage.cost`, tokens are tracked
  per LLM profile, and the actually served model slug is shown in the status bar
  ([#190](https://github.com/devlawey/filar/issues/190)).

## [0.7.1] - 2026-07-28

### Fixed

- LLM client construction passed the resolved API key where a secret *name* was
  expected, so every agent request failed and the key value was shown in the error
  message ([#183](https://github.com/devlawey/filar/issues/183)).
- Secret lookup failures no longer embed the looked-up name in the error message,
  closing a path that leaked an API key into the UI
  ([#184](https://github.com/devlawey/filar/issues/184)).

### Changed

- Engine API consistency: `SessionMeta.llm_profile` now matches `Session.llm_profile`
  (`Option<String>`), and `KeyringSecretProvider` is re-exported alongside the other
  secret providers ([#181](https://github.com/devlawey/filar/issues/181)).
- Contributor docs now require a manual smoke run of the built binary before closing
  user-facing issues, with a checklist in `docs/SMOKE.md`
  ([#185](https://github.com/devlawey/filar/issues/185)).

## [0.7.0] - 2026-07-27

### Added

- GUI launcher now has a Models tab with add/delete profile management; each profile
  stores its API key in the OS credential store independently
  ([#162](https://github.com/devlawey/filar/issues/162)).
- Ctrl+L now cycles through LLM profiles per tab; each session can use a different
  model without affecting other tabs
  ([#163](https://github.com/devlawey/filar/issues/163)).
- Clipboard paste now works via Ctrl+V and bracketed paste in agent input, interactive
  terminal, and password prompt
  ([#153](https://github.com/devlawey/filar/issues/153)).
- Token usage counter shown in the status bar (v1: character-length estimation) per
  session ([#164](https://github.com/devlawey/filar/issues/164)).
- `config.toml` is now searched in `%APPDATA%\filar\` first (unified config location),
  then CWD, then next to the executable
  ([#161](https://github.com/devlawey/filar/issues/161)).

### Changed

- `config.toml` search order: CWD before app-data (local `./config.toml` now
  overrides `%APPDATA%\filar\`)
  ([#175](https://github.com/devlawey/filar/issues/175)).
- README updated with all 0.7.0 features: Models tab, Ctrl+L, token counter,
  config priority, key storage
  ([#175](https://github.com/devlawey/filar/issues/175)).
- Engine API: `SessionMeta.llm_profile` now matches `Session.llm_profile`
  (`Option<String>`), and `KeyringSecretProvider` is re-exported alongside the
  other secret providers ([#181](https://github.com/devlawey/filar/issues/181)).

### Fixed

- API keys and SSH passwords are no longer written in plain text to
  `pending_launch.json`; secrets are read from the OS credential store instead
  ([#159](https://github.com/devlawey/filar/issues/159)).
- `Settings::save` and `save_pending_launch` now create their parent directory before
  writing, preventing silent data loss when `%APPDATA%\filar` doesn't exist
  ([#160](https://github.com/devlawey/filar/issues/160)).
- Switching LLM profiles with Ctrl+L now resolves the profile's API key from the OS
  credential store, not just the in-memory key of the launched profile
  ([#171](https://github.com/devlawey/filar/issues/171)).
- Profile names and credential entries are now unique: deleting a profile no longer
  leaves its API key in the OS credential store, and adding a profile after a deletion
  no longer collides with an existing one
  ([#172](https://github.com/devlawey/filar/issues/172)).
- Token counter now uses real API usage data instead of character-length estimation,
  and shows `—` when the provider doesn't report usage
  ([#173](https://github.com/devlawey/filar/issues/173)).
- Session persistence now saves and restores the selected LLM profile and accumulated
  token counters ([#174](https://github.com/devlawey/filar/issues/174)).

## [0.6.2] - 2026-07-25

### Added

- Clipboard paste now works via Ctrl+V and bracketed paste in agent input, interactive
  terminal, and password prompt
  ([#153](https://github.com/devlawey/filar/issues/153)).

### Fixed

- The F1 help overlay is now scrollable (PgUp/PgDn/arrows) instead of clipping entries
  that don't fit a small terminal window
  ([#151](https://github.com/devlawey/filar/issues/151)).
- The close-tab shortcut (^W) is now shown in the bottom hint bar, not only in the F1
  overlay ([#152](https://github.com/devlawey/filar/issues/152)).
- Toggling the interactive view with Ctrl+T now redraws immediately instead of leaving a
  stale frame until the next event
  ([#154](https://github.com/devlawey/filar/issues/154)).

## [0.6.1] - 2026-07-25

### Added

- Help overlay listing every shortcut and command, opened with `F1` (Ctrl+H tested
  and found indistinguishable from Backspace on Windows Terminal)
  ([#142](https://github.com/devlawey/filar/issues/142)).
- Agent-mode input history is now saved with the session and restored on reopen, so
  Up/Down recalls previous prompts
  ([#143](https://github.com/devlawey/filar/issues/143)).

### Changed

- README updated for v0.6.1: per-tab connections, `!ssh` scope, help overlay, persisted
  agent input history ([#144](https://github.com/devlawey/filar/issues/144)).

### Fixed

- Command executors are now per session: a new tab always starts local, and `!ssh`
  reconnects only its own tab instead of swapping the connection for every tab; the
  interactive terminal now opens on the tab's current host
  ([#140](https://github.com/devlawey/filar/issues/140)).
- Session tab labels now show the tab's actual target (`user@host`) instead of always
  reading `local-N`
  ([#141](https://github.com/devlawey/filar/issues/141)).

## [0.6.0] - 2026-07-23

### Changed

- Interactive terminal backends are now stored per `SessionId` in the runner
  (internal refactor, no behavior change) preparing per-tab persistent terminals
  ([#113](https://github.com/devlawey/filar/issues/113)).
- Interactive terminals are now persistent per tab: switching tabs no longer
  closes the terminal, and Ctrl+T toggles the view without killing the PTY
  (supersedes the 0.5.1 exit-on-switch behavior)
  ([#115](https://github.com/devlawey/filar/issues/115)).

### Added

- Background terminal output marks its tab with a new-output indicator that
  clears on switch; docs updated for persistent per-tab terminals
  ([#118](https://github.com/devlawey/filar/issues/118)).

- Per-terminal reader tasks feed a tagged channel so every interactive backend
  (including background tabs) is drained and routed to its own session model
  ([#114](https://github.com/devlawey/filar/issues/114)).

### Fixed

- Per-tab interactive terminals are torn down on tab close and app exit, and
  background EOF/errors retire a tab's terminal without disturbing the active
  tab ([#116](https://github.com/devlawey/filar/issues/116)).
- Window resize now propagates to every live per-tab terminal (model and backend),
  not just the active one, so background terminals stay correctly sized
  ([#117](https://github.com/devlawey/filar/issues/117)).
- Interactive scrollbar now responds to mouse drag; it was previously only
  controllable via PgUp/PgDn keys
  ([#119](https://github.com/devlawey/filar/issues/119)).
- Fixed visual artifacts (stale text, status-bar fragments) when switching between
  session tabs, especially from interactive to agent views and after Ctrl+Z
  ([#120](https://github.com/devlawey/filar/issues/120)).
- `Ctrl+N` (new tab) and `Ctrl+W` (close tab) now work from interactive terminal
  mode; previously they were forwarded to the PTY and ignored
  ([#121](https://github.com/devlawey/filar/issues/121)).

## [0.5.1] - 2026-07-22

### Fixed

- Interactive terminal PTY/grid was sized 2 rows too tall (chrome = 4 lines, not 2),
  hiding the shell prompt below the viewport until the window was maximized
  ([#107](https://github.com/devlawey/filar/issues/107)).
- Interactive scrollback did not render: the grid was drawn from the live screen
  ignoring `display_offset`, so wheel/PgUp scrolling had no visible effect
  ([#108](https://github.com/devlawey/filar/issues/108)).
- Tab navigation was dead in interactive terminal mode; `Ctrl+Tab`/`Ctrl+Shift+Tab`/
  `BackTab`/`Ctrl+PageUp`/`Ctrl+PageDown` now switch tabs (leaving the terminal
  first) when more than one tab is open
  ([#109](https://github.com/devlawey/filar/issues/109)).

## [0.5.0] - 2026-07-21

Milestone v0.5.0 — hotfix интерактивного режима (select! starvation, скроллбар,
scrollback) и доработки UX (вкладки сессий, алиасы SSH-таргетов, тёмная тема
лаунчера).

### Added

- Session tabs: `Ctrl+N` — новая вкладка (local), `Ctrl+W` — закрыть,
  `Ctrl+Tab`/`Ctrl+1..9` — переключение. Tab bar над status bar. Session struct
  с Deref-паттерном для обратной совместимости (#96).
- SessionId и per-session диспетчеризация событий агента. Activity-индикаторы
  на ярлыках вкладок (`●` — агент работает, `?` — ожидание подтверждения,
  `○` — новые сообщения) (#103).
- Interactive scrollback: PgUp/PgDn и колесо мыши листают историю терминала.
  Скроллбар с корректной математикой (#93, #95).
- Scrollbar position fix: content_length = total − viewport, ползунок доходит
  до низа (#94).
- Launcher: поле alias для SSH-таргетов, сохранение в settings.json (#97).
- Launcher: тёмная тема (accent #3db3b3) и фиксированные кнопки Launch/Cancel
  (TopBottomPanel::bottom + ScrollArea) (#98).

### Fixed

- Interactive режим не перерисовывался: read_output голодил рендер в select!.
  Добавлен принудительный кадр после итерации цикла (#93).

## [0.4.0] - 2026-07-16

Milestone v0.4.0 — flexibility of LLM choice and measurability of its quality on
filar's own tasks.

### Changed

- Renamed the LLM client `GlmClient` → `OpenAiCompatClient` (module `glm` →
  `openai_compat`); filar works with any OpenAI-compatible endpoint, not just
  GLM. `GlmClient` stays as a deprecated re-export alias for back-compat (#71).
- Agent system prompt: rules are now separated by newlines for readability
  (previously concatenated without spacing) (#72).

### Added

- Configurable LLM request parameters — `temperature`, `top_p`, and `extra_body`
  on `LlmConfig`/`LlmProfile` (with validation and GUI launcher fields) (#70).
- README "Choosing an LLM" section with a verified-providers table and
  OpenAI-compatibility notes; `docs/ENGINE_API.md` local-model example and
  `key_env` override note (#71).
- `eval/` harness (promptfoo config, synced agent system prompt, tool-call
  asserts) for comparing LLMs on filar tasks (#72).
- Starter eval dataset — 30 anonymised cases (operations / safety / language)
  with a three-model comparison report (#73).
- `eval-smoke` CI regression workflow — a 10-case subset, ≥90% threshold with one
  retry, triggered on prompt/agent/dataset changes (#74).

## [0.3.1] - 2026-07-14

### Added

- SSH keepalive plus one silent reconnect-and-retry when an idle session is
  dropped before a command is dispatched (#58).
- "copied" toast in the status bar after a mouse-selection copy (#59).

### Changed

- TUI logs are written to a rotating file and WARN/ERROR events are mirrored
  into the chat, instead of being printed to the terminal and corrupting the UI
  (#57).
- Global hotkeys reworked: quit is `^Q`, cancel the agent's work is `^Z`, and
  `^C` is now a no-op to avoid accidental exits (both with ЙЦУКЕН equivalents)
  (#60).
- SSH password for password auth is resolved through the `SecretProvider`
  (`SSH_PASSWORD`) instead of a direct environment read, so engine embedders can
  inject it; TUI/desktop keep the `SSH_PASSWORD` env behaviour via the default
  `EnvSecretProvider` (#61).

## [0.3.0] - 2026-07-09

First release with a public engine API. The `engine-v0.3.0` tag is the intended
dependency point for external consumers (bots, mobile, FFI).

### Added

- Public engine API (Phase 0) exposing the `filar-core`, `filar-transport` and
  `filar-agent` crates for external consumers, documented in
  `docs/ENGINE_API.md` (#47).
- `AgentEvent` + `EventSink` to observe an agent turn, and a `ChatResponse`
  struct return type (#43).
- Streaming responses through the `LlmClient` trait (#44).
- `CancellationToken` in `Agent::run`, plus configurable confirm and command
  timeouts (#45).
- `SecretProvider` trait and `SecretSubstitutingExecutor` for injectable secrets
  and `$FILAR_SECRET_N` substitution (#46).
- `local` cargo feature for `filar-transport` and a cross-compilation CI matrix
  (#47).

### Fixed

- A panic hook restores the terminal, so a panic no longer leaves it in a broken
  raw/alternate-screen state (#40).
- Hovering a confirm-dialog button no longer changes the Enter action; the safety
  default (Deny) is kept until an explicit selection (#41).
- The SSE stream tail is flushed on end so the final response delta is not lost
  (#42).

## [0.2.0] - 2026-07-07

TUI modernization: the mouse becomes a first-class input alongside the keyboard.

### Added

- Mouse support in the chat: wheel scroll, click, and drag to select (#15).
- Scrollbar with click hit-testing (#16).
- Click-to-confirm command dialog with clickable buttons (#17).
- Collapsible command blocks, toggled by click (#18).
- Streaming LLM responses with a spinner in Thinking mode (#19).
- Text selection and clipboard copy (#21).
- Mouse support in the interactive terminal mode (#22).

### Changed

- Visual redesign: borderless layout, markdown-lite rendering, and a clickable
  help-bar (#20).
- Theme module extraction and render refactor (#13); chat layout is cached and
  rebuilt only on invalidation (#14).
- Enter in the confirm dialog activates the selected button (default Deny)
  instead of an unconditional approve.

### Fixed

- Layout stability: no flicker or artifacts on mode change, and graceful
  degradation when mouse capture is unavailable (#23).

[Unreleased]: https://github.com/devlawey/filar/compare/v3.8.2...HEAD
[3.8.2]: https://github.com/devlawey/filar/compare/v3.8.1...v3.8.2
[3.8.1]: https://github.com/devlawey/filar/compare/v3.8.0...v3.8.1
[3.8.0]: https://github.com/devlawey/filar/compare/v3.7.0...v3.8.0
[3.7.0]: https://github.com/devlawey/filar/compare/v3.6.0...v3.7.0
[3.6.0]: https://github.com/devlawey/filar/compare/v3.5.0...v3.6.0
[3.5.0]: https://github.com/devlawey/filar/compare/v3.4.0...v3.5.0
[3.4.0]: https://github.com/devlawey/filar/compare/v3.2.1...v3.4.0
[3.2.1]: https://github.com/devlawey/filar/compare/v3.0.7...v3.2.1
[3.0.7]: https://github.com/devlawey/filar/compare/v3.0.6...v3.0.7
[3.0.6]: https://github.com/devlawey/filar/compare/v3.0.5...v3.0.6
[3.0.5]: https://github.com/devlawey/filar/compare/v3.0.4...v3.0.5
[3.0.4]: https://github.com/devlawey/filar/compare/v3.0.3...v3.0.4
[3.0.3]: https://github.com/devlawey/filar/compare/v3.0.2...v3.0.3
[3.0.2]: https://github.com/devlawey/filar/compare/v3.0.0...v3.0.2
[3.0.0]: https://github.com/devlawey/filar/compare/v2.0.7...v3.0.0
[2.0.7]: https://github.com/devlawey/filar/compare/v2.0.6...v2.0.7
[2.0.6]: https://github.com/devlawey/filar/compare/v2.0.5...v2.0.6
[2.0.5]: https://github.com/devlawey/filar/compare/v2.0.4...v2.0.5
[2.0.4]: https://github.com/devlawey/filar/compare/v2.0.3...v2.0.4
[2.0.3]: https://github.com/devlawey/filar/compare/v2.0.2...v2.0.3
[2.0.2]: https://github.com/devlawey/filar/compare/v2.0.1...v2.0.2
[2.0.1]: https://github.com/devlawey/filar/compare/v2.0.0...v2.0.1
[2.0.0]: https://github.com/devlawey/filar/compare/v1.0.7...v2.0.0
[1.0.7]: https://github.com/devlawey/filar/compare/v1.0.6...v1.0.7
[1.0.6]: https://github.com/devlawey/filar/compare/v1.0.5...v1.0.6
[1.0.5]: https://github.com/devlawey/filar/compare/v1.0.4...v1.0.5
[1.0.4]: https://github.com/devlawey/filar/compare/v1.0.3...v1.0.4
[1.0.3]: https://github.com/devlawey/filar/compare/v1.0.2...v1.0.3
[1.0.2]: https://github.com/devlawey/filar/compare/v1.0.1...v1.0.2
[1.0.1]: https://github.com/devlawey/filar/compare/v1.0.0...v1.0.1
[1.0.0]: https://github.com/devlawey/filar/compare/v0.9.0...v1.0.0
[0.9.0]: https://github.com/devlawey/filar/compare/v0.8.6...v0.9.0
[0.8.6]: https://github.com/devlawey/filar/compare/v0.8.5...v0.8.6
[0.8.5]: https://github.com/devlawey/filar/compare/v0.8.4...v0.8.5
[0.8.4]: https://github.com/devlawey/filar/compare/v0.8.2...v0.8.4
[0.8.2]: https://github.com/devlawey/filar/compare/v0.8.1...v0.8.2
[0.8.1]: https://github.com/devlawey/filar/compare/v0.8.0...v0.8.1
[0.8.0]: https://github.com/devlawey/filar/compare/v0.7.4...v0.8.0
[0.7.4]: https://github.com/devlawey/filar/compare/v0.7.3...v0.7.4
[0.7.3]: https://github.com/devlawey/filar/compare/v0.7.2...v0.7.3
[0.7.2]: https://github.com/devlawey/filar/compare/v0.7.1...v0.7.2
[0.7.1]: https://github.com/devlawey/filar/compare/v0.7.0...v0.7.1
[0.7.0]: https://github.com/devlawey/filar/compare/v0.6.2...v0.7.0
[0.6.2]: https://github.com/devlawey/filar/compare/v0.6.1...v0.6.2
[0.6.1]: https://github.com/devlawey/filar/compare/v0.6.0...v0.6.1
[0.6.0]: https://github.com/devlawey/filar/compare/v0.5.1...v0.6.0
[0.5.1]: https://github.com/devlawey/filar/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/devlawey/filar/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/devlawey/filar/compare/v0.3.0...v0.4.0
[0.4.0]: https://github.com/devlawey/filar/compare/v0.3.1...v0.4.0
[0.3.1]: https://github.com/devlawey/filar/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/devlawey/filar/releases/tag/v0.3.0
