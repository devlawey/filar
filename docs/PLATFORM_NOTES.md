# Platform Notes

Known platform-specific behaviours that affect development or runtime.
Add findings here whenever a platform difference is discovered.

**1.0.0 dual-platform summary** (Windows + macOS; Linux not a release target):

| Topic | Section | Issues |
|--------|---------|--------|
| App data dirs | [Application data directory](#application-data-directory) | #291 |
| macOS Ctrl vs ⌘, Fn+F1 | [macOS shortcuts](#macos-shortcuts) | #292 |
| Windows console missing `⌘` glyph | [TUI help overlay glyphs](#tui-help-overlay-glyphs) | #310 |
| GUI launcher paste / show password | [GUI launcher secrets](#gui-launcher-secrets-macos) | #312 |
| Interactive PTY shell | [Local interactive shell](#local-interactive-shell-ctrlt) | #293, #313, #338 |
| Release assets / packaging | [Release binaries (CI)](#release-binaries-ci) | #289, #297, #80 |
| Chat wrap display columns | [Chat display width vs char count](#chat-display-width-vs-char-count-333) | #333 |
| Command output emoji | [Command output emoji](#command-output-emoji-758) | #758 |
| Child processes drawing on filar's console | [Child console isolation](#child-console-isolation-523) | #329, #523 |
| Ctrl+letter on a Cyrillic layout | [Ctrl keys and keyboard layout](#ctrl-keys-and-keyboard-layout-528) | #528 |
| File panels: path styles, Windows drive list | [Пути и диски в `FileTransfer`](#пути-и-диски-в-filetransfer-532) | #532 |
| Audit journal directory | [Audit journal data directory](#audit-journal-data-directory-699) | #699 |
| Network device CLIs | [Network device CLIs](#network-device-clis-714) | #712, #714, #715 |

## Clipboard

| Platform | `arboard::get_text()` | Bracketed paste |
|----------|----------------------|-----------------|
| Windows  | Instant (Win32 `GetClipboardData`) | Yes (Windows Terminal 1.18+) |
| Linux    | May block (X11 clipboard protocol) | Terminal-dependent |
| macOS    | Instant (`NSPasteboard`) | Terminal-dependent |

> On Windows, `arboard::Clipboard::get_text()` is synchronous but effectively
> instant — it reaches the local Win32 clipboard API. On Linux/X11, the
> clipboard owner can be a remote process and the call may block; when a Linux
> build becomes supported, the clipboard read in `handle_key` (#153) should be
> wrapped in `tokio::task::spawn_blocking`.
>
> GUI launcher secret fields (API key / SSH password) do **not** take the raw
> egui paste: see [GUI launcher secrets](#gui-launcher-secrets-macos).
>
> Terminal mode (`Ctrl+T`, #494): `Ctrl+V` / `Ctrl+Shift+V` read the
> clipboard with `arboard` and write it to the PTY; before #494 the key went
> through as a raw `0x16`, which shells show as `^V` and which the Windows
> console never turns into a paste. An empty or unreadable clipboard still
> sends `0x16` (vim visual block, readline quoted-insert). A paste the outer
> terminal delivers itself as bracketed paste (`Event::Paste`: macOS and
> Linux terminals, tmux `paste-buffer -p`) takes the same path; on Windows
> crossterm reads console input records and does not produce `Event::Paste`.
> Line breaks are sent as `\r` (Enter). When the application in the PTY has
> enabled bracketed paste (DECSET 2004 — bash/zsh readline, also over SSH)
> the text is wrapped in `ESC[200~ … ESC[201~` and a multi-line
> paste is inserted, not run; ESC is dropped from the text so it cannot end
> the bracket early. `cmd.exe` and Windows PowerShell 5.1 do not enable it
> through ConPTY: a multi-line paste there runs line by line, as in a plain
> console.

## GUI launcher secrets (macOS)

On macOS, copying an API token or SSH password from Keychain Access or a
browser puts **UTF-8 text plus a trailing newline** (sometimes a BOM) on
`NSPasteboard`. egui 0.29 `TextEdit::singleline` then replaces `\n`/`\r` with
a space, so the field becomes `"token "` and LLM auth / SSH login fail.
Typing the same value by hand works because it has no newline (#312).

The launcher therefore:

1. Intercepts `Event::Paste` on focused secret fields **before** TextEdit, and
   stores `sanitize_secret_clipboard` (first line, drop BOM / ZWSP / controls;
   surrounding ASCII spaces are kept so SSH passwords are not altered).
2. Sanitizes again on Launch and when reading/writing the OS keyring (newlines /
   BOM only — surrounding spaces are kept).
3. Offers **Show password** / **Show** (API key) checkboxes (not persisted) so
   the pasted value can be verified. Secrets are still never written to
   `settings.json`, `pending_launch.json`, or `config.toml`.

Windows is not the original report, but the same sanitizer runs there (browser
copy can also include a trailing newline).

## Terminal features

| Feature          | Windows Terminal | Linux (foot/alacritty) | macOS (iTerm2/Terminal) |
|------------------|------------------|------------------------|-------------------------|
| Mouse capture    | Yes              | Yes                    | Yes                     |
| Bracketed paste  | Yes              | Yes                    | Yes                     |
| Ctrl+H vs BS     | Same (BS)        | Same (BS)              | Same (BS)               |
| F1 in raw mode   | Yes              | Yes                    | Fn+F1 may differ        |

> `Ctrl+H` is indistinguishable from `Backspace` on all tested terminals
> (both arrive as `KeyCode::Backspace` or `0x08`). For this reason the help
> overlay is bound only to `F1` (#142), and `Ctrl+H` is not reserved.
> On macOS see [macOS shortcuts](#macos-shortcuts) for Fn+F1 and Ctrl vs ⌘.

## Key mapping (Russian ЙЦУКЕН)

| Latin key | Russian char | C shortcut |
|-----------|-------------|------------|
| T         | е           | ^T         |
| C         | с           | Not used   |
| W         | ц           | ^W         |
| N         | т           | ^N         |
| P         | з           | ^P         |
| Q         | й           | ^Q         |
| Z         | я           | ^Z         |
| V         | м           | ^V (paste) |

Mapped via `ctrl_key(en, ru)` helper in `crates/tui/src/app.rs`.

## macOS shortcuts

TUI bindings use **Control**, not Command (⌘). This matches Windows/Linux and
is intentional for 1.0.0 (#292); remapping to ⌘ is out of scope.

| Topic | Behaviour on macOS |
|-------|---------------------|
| Modifier | `KeyModifiers::CONTROL` only. ⌘+letter is **not** a filar shortcut (often claimed by the terminal or the OS). |
| Help (`F1`) | Apple keyboards often need **Fn+F1** (Touch Bar / “Use F1, F2, etc. as standard function keys” off). If F1 does nothing, try Fn+F1 or enable standard F-keys in System Settings → Keyboard. |
| Paste (`Ctrl+V`) | Uses `arboard` (`NSPasteboard`) — works in Terminal.app / iTerm2 when the terminal forwards Ctrl+V. Bracketed paste also works when the terminal enables it. |
| Quit / terminal / tabs | `Ctrl+Q`, `Ctrl+T`, `Ctrl+N`/`W`/`Tab` — same as other platforms; use the **Control** key, not ⌘. |
| Russian ЙЦУКЕН | Same `ctrl_key(en, ru)` mapping as elsewhere; verify in the terminal you use (Terminal.app / iTerm2). |

**Known limitation:** if the terminal swallows Ctrl+letter or F-keys before
crossterm sees them, filar cannot receive the shortcut — that is a terminal
configuration issue, not a silent failure inside filar.

## TUI help overlay glyphs

Windows console fonts (conhost / many raster and TrueType faces) do not include
`⌘`. Ratatui then shows `?` in the F1 overlay (#310).

The help registry therefore uses `overlay_desc_macos` in
`crates/tui/src/ui/help.rs`: macOS keeps `⌘` / Fn+F1 wording; Windows and
Linux use ASCII (`Cmd`). Markdown docs (`USER_GUIDE`, this file) may still
use `⌘` because they are not rendered in the Windows console.

## Async blockers

- `arboard::Clipboard::get_text()` — synchronous on Windows/macOS, may require
  `spawn_blocking` on Linux/X11 (discussion in PR review of #153).

## Command output encoding (Windows)

| Platform | Default console code page | filar behaviour |
|----------|--------------------------|-----------------|
| Windows  | OEM console CP (e.g. CP866, CP437/CP850) or ANSI CP (CP1251/CP1252), host-config-dependent | `[Console]::OutputEncoding = UTF8` prepended + `2>&1` stderr redirect |
| Unix     | UTF-8                    | No conversion needed |

> PowerShell on Windows encodes its own console output using the active code
> page: OEM pages (CP866 for Russian locales, CP437/CP850 for Western) for
> legacy 8-bit console APIs, or ANSI pages (CP1251/CP1252) for the .NET text
> layer — which one applies depends on host configuration and locale.
> `chcp 65001` (via `SetConsoleOutputCP`) is **ineffective for piped output**:
> .NET caches the console encoding at startup and ignores later `chcp` calls.
> Instead, filar sets `[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new()`,
> which directly changes the .NET property PowerShell uses to encode its own
> output (cmdlet output, error messages) to UTF-8. This does **not** touch the
> console active code page, so it avoids font-switch/resize events on the
> parent console (#246). `2>&1` redirects stderr through stdout so PowerShell
> error messages are also decoded correctly (#243). `String::from_utf8_lossy`
> then decodes the bytes (#228).
>
> **Note:** this covers PowerShell's *own* output. Native programs writing raw
> bytes to the pipe in the OEM code page may still be mis-decoded; that is a
> separate, harder problem and is not handled here.

## Command output emoji (#758)

| Terminal | Command output behaviour |
|----------|--------------------------|
| Legacy Windows conhost (no modern-terminal markers) | Each unsupported extended grapheme is replaced by one single-cell `·`; VS15/VS16, ZWJ and skin-tone modifiers stay inside that grapheme |
| Windows Terminal and other recognised modern Windows terminals | Original emoji are retained; wrapping and truncation measure the same extended graphemes as ratatui |
| Linux / macOS | Original emoji are retained; these platforms use the Unicode glyph path rather than the legacy Windows fallback |

The branch uses the same `Glyphs::detect()` decision as the theme (`WT_SESSION`,
`TERM_PROGRAM`, `COLORTERM` and platform). Replacement happens only in the final
render copy of command-output rows. The cached source, selection/clipboard,
session export, audit journal and model input retain the original text. Cyrillic,
box drawing, arrows and the supported `✓`/`✗` status glyphs are not replaced.

## Child console isolation (#523)

| Platform | How a local child could draw over the TUI | filar behaviour |
|----------|-------------------------------------------|-----------------|
| Windows  | A console child inherits filar's console and writes to its screen buffer directly, past the stdout/stderr pipes — PowerShell's progress pane (`Write-Progress`: yellow on dark cyan, `Test-NetConnection`, `Test-Connection`, `Invoke-WebRequest`) | `CREATE_NO_WINDOW`: the child gets its own hidden console; plus `$ProgressPreference = 'SilentlyContinue'` in the wrapper |
| Unix     | A child that opens the controlling TTY (`sudo` writing `Password:` to `/dev/tty`) | `setsid` — no controlling TTY (#329) |

> The TUI's diff renderer cannot see writes it did not make: cells painted by
> a child stay on screen until something redraws them, which is why the
> progress pane left dark-cyan fragments behind. Over SSH the remote shell has
> no access to the local console, so only local mode was affected. Applies to
> the agent's `LocalExecutor` and to local background jobs; the interactive
> Ctrl+T terminal runs in its own pseudo-console and is unaffected.

## Ctrl keys and keyboard layout (#528)

| Platform | What Ctrl+C arrives as | filar behaviour |
|----------|------------------------|-----------------|
| Windows (conhost, Windows Terminal) | `Char(<letter of the key in the layout>)` + CONTROL — on a Russian layout Ctrl+`с` (U+0441) | Ctrl terminal keys are mapped to the Latin letter of the same key (ЙЦУКЕН, Ukrainian і/ї/є) before the control code is computed |
| Unix terminals | The control byte itself (`0x03`), parsed by crossterm as Ctrl+`c` | Layout-independent; no mapping needed |

> The Windows console delivers Ctrl+C as `uChar = 0x03`; crossterm 0.28
> recovers the key's character with `ToUnicodeEx` on the active layout. Under
> conhost it cannot see the window's current layout and uses the one the
> thread had when filar started — so whether Ctrl+C worked in the Ctrl+T
> terminal depended on the layout at launch. The agent-mode hotkeys already
> accepted both layouts (`ctrl_key('t', 'е')`); the terminal path now does too.
> Alt+letter is not mapped.

## Release binaries (CI)

`.github/workflows/release.yml` builds and attaches assets on release publish:

| Platform | Runner | Asset name |
|----------|--------|------------|
| Windows  | `windows-latest` | `filar-{tag}-windows-x86_64.exe` |
| macOS    | `macos-15` (arm64) | `filar-{tag}-macos-aarch64` |

### Packaging decision for 1.0.0 (#297)

**Chosen: binary-only** (same shape as Windows `.exe` — one downloadable
file, no installer). macOS asset is the raw Mach-O executable
`filar-{tag}-macos-aarch64`, **not** a `.app` bundle and **not** notarized.

| Option | 1.0.0 |
|--------|--------|
| Raw binary | **Yes** (this release) |
| `.app` + zip | Follow-up after 1.0.0 |
| Notarization / staple | Follow-up after 1.0.0 (OSS cost/complexity) |
| Intel (`x86_64`) / universal | Out of scope (still Apple Silicon only, #289) |

### Unsigned OSS policy (macOS Gatekeeper + Windows SmartScreen)

Release builds are **unsigned** open-source binaries. Users may see OS
warnings; that is expected until code-signing / notarization land.

| Platform | Typical warning | User workaround |
|----------|----------------|-----------------|
| macOS | Gatekeeper quarantine / “cannot be opened” | `chmod +x` + `xattr -d com.apple.quarantine …` (below) |
| Windows | SmartScreen / “Windows protected your PC” | “More info” → Run anyway (tracked in [#80](https://github.com/devlawey/filar/issues/80)) |

Same policy on both platforms: document the bypass; do not pretend the
build is signed.

> **Arch (#289):** macOS ships **one** architecture — `aarch64` (Apple Silicon).
> The job pins `macos-15` and asserts `uname -m == arm64` before packaging.
> (`macos-14` until its scheduled retirement on 2026-11-02.)

After downloading the macOS asset from GitHub Releases:

```bash
chmod +x filar-*-macos-aarch64 && xattr -d com.apple.quarantine filar-*-macos-aarch64
```

### Release notes snippet (for `/prepare-release`)

Include under Downloads (adapt version):

```markdown
## Downloads
- Windows: `filar-vX.Y.Z-windows-x86_64.exe` (unsigned; SmartScreen may warn — see #80)
- macOS (Apple Silicon): `filar-vX.Y.Z-macos-aarch64` (raw binary, not a `.app`; not notarized)
  ```bash
  chmod +x filar-vX.Y.Z-macos-aarch64 && xattr -d com.apple.quarantine filar-vX.Y.Z-macos-aarch64
  ```
```

## Application data directory

Decision for [#291](https://github.com/devlawey/filar/issues/291): use the OS
user **data** directory via `dirs::data_dir()` as the **parent** returned by
`default_base_dir()`, then join `filar/` in callers (`SessionStore::new` does
the same). `settings.json`, `pending_launch.json`, `config.toml`, `sessions/`,
and `logs/` all share this single app root.

| Platform | Base (`default_base_dir()`) | App root |
|----------|------------------------------|----------|
| Windows  | `%APPDATA%` (Roaming) | `%APPDATA%\filar\` |
| macOS    | `~/Library/Application Support` | `~/Library/Application Support/filar/` |
| Linux    | `$XDG_DATA_HOME` or `~/.local/share` | `~/.local/share/filar/` |

> **Legacy Unix path:** before 1.0.0, non-Windows builds used `$HOME/filar/`.
> On first run, if `$HOME/filar` exists and the new app root does not, filar
> renames it into the new location (best-effort). Windows paths are unchanged.

## Local interactive shell (Ctrl+T)

| Platform | Default PTY shell |
|----------|-------------------|
| Unix / macOS | `$SHELL` if set to an existing file; otherwise `sh` |
| Windows | `cmd.exe` (PowerShell as default is out of scope) |

> Agent command execution (`LocalExecutor`) is separate: Unix still uses
> `sh -c`, Windows PowerShell. Only the interactive PTY follows `$SHELL`
> ([#293](https://github.com/devlawey/filar/issues/293)).
>
> Cwd sync (#313, #338, #482): **hiding** interactive (`Ctrl+T`) or fully
> leaving it takes the PTY directory and applies `CommandExecutor::set_cwd`,
> so the status bar and agent/`!` commands share it. How the directory is
> learned depends on the **PTY shell**, not on the client OS:
>
> | PTY shell | How the cwd is reported |
> |---|---|
> | POSIX (`sh`, `bash`, `zsh`; local Unix/macOS, any SSH) | on hide, a `printf` OSC 7 probe is typed into the shell; a stale enter-time cwd does not skip it |
> | `cmd.exe` (Windows local default) | started with `PROMPT=$E]7;file://filar-raw/$P$E\<prompt>`: every prompt emits OSC 7, nothing is typed; a user `PROMPT` is kept after the OSC part |
> | PowerShell 5.1 / 7 (`powershell.exe`, `pwsh`) | started with `-NoLogo -NoExit -Command` defining `prompt` (`[char]27`, not `` `e ``, for 5.1) that emits OSC 7 with `ProviderPath`; it replaces a prompt from the user's profile |
>
> filar's own OSC 7 (these prompts and the POSIX probe) uses the host
> `filar-raw`: its path is raw and is **not** percent-decoded, so a directory
> literally named `build%20final` survives; a shell's own OSC 7 (`localhost`,
> a hostname) is decoded as usual. On hide, a self-reporting shell's output is
> read until it goes quiet (80 ms, at most 500 ms), so a prompt still on its
> way after a last-moment `cd` is not missed.
>
> The OSC 7 payload of cmd/PowerShell is the raw path (`C:\dir with spaces\Кириллица`),
> not percent-encoded; the reader accepts both. Entering interactive still
> spawns the shell with `CommandBuilder::cwd` = the tab cwd (reverse direction).
>
> Known limit: the TUI terminal model does not answer cursor-position
> queries (DSR `ESC[6n`). PSReadLine in `pwsh` on **Unix** waits for them and
> takes no input in the PTY view; on Windows, ConPTY handles the console
> side. The PowerShell prompt itself is verified with a real `pwsh`
> (`#[ignore]` `powershell_reports_its_cwd_as_osc7`).

## Agent local commands: persistent cwd (#493)

`LocalExecutor` starts a new process per command, so a `cd` used to be lost
between agent and `!` commands. Now the wrapper reports the final directory
on a one-off marker line (random per command, stripped from stdout) and the
next command starts there. Env and variables still do not persist.

| Platform | Wrapper | Notes |
|----------|---------|-------|
| Unix / macOS | `sh -c '<cmd>\n__filar_rc=$?; printf <marker>"$(pwd)"; exit $__filar_rc'` | `sh` no longer `exec`s a lone command, so cancel/timeout SIGKILLs the whole process group (the shell is a `setsid` leader) — the command does not outlive its shell |
| Windows (PowerShell 5.1/7) | `. { <cmd>\n$global:__filar_ok = $? } 2>&1 \| Out-Default`, then the marker with `(Get-Location -PSProvider FileSystem).ProviderPath`, then `exit` | see below |

> PowerShell buffers table output in its formatter (`Get-Location`,
> `Get-ChildItem`, …) and an explicit `exit` at the end of `-Command`
> **drops** it — hence the explicit `| Out-Default` before the marker. The
> exit code is 0 when the command's last statement succeeded, otherwise the
> native `$LASTEXITCODE`, otherwise 1. `2>&1` now covers the whole command,
> not only its last statement. After `cd HKLM:` / `cd Env:` the FileSystem
> location is reported, so the next process can start in it.
>
> Testing on Unix with `pwsh`: without `TERM` set, `pwsh` with redirected
> stdout prints tables as blank lines — set `TERM` (the
> `#[ignore]` `powershell_command_against_real_pwsh` test does).
>
> Hidden terminal (`Ctrl+T` kept alive, #338): when the agent or `!` moved the
> tab cwd while the PTY was hidden, showing it again types `cd` into the shell
> — POSIX `cd '…'`, cmd `cd /d "…"`, PowerShell `Set-Location -LiteralPath
> '…'` (Enter = `\r` for Windows shells). Only when the shell is known to sit
> at an empty prompt: it reported OSC 7 (prompt or hide probe) after the
> user's last keystroke; a program left running there (`top`, an editor) or a
> half-typed line (cmd.exe would submit it with the `cd` appended) gets nothing.
>
> `sudo -i` / `sudo su -` in the terminal (SSH or local): the probe then
> reports the root shell's directory (e.g. `/root`), and the agent's next
> command starts with `cd /root && …`, which an unprivileged agent shell
> cannot do — the command fails with `Permission denied` rather than running
> elsewhere. The reverse direction works: the `cd` is typed into the root
> shell.

## Agent local commands and controlling TTY (#329)

| Surface | Controlling TTY | Password prompts |
|---------|-----------------|------------------|
| Local agent `LocalExecutor` (Unix/macOS) | Child runs after `setsid` — **no** controlling TTY | `sudo`/`passwd` cannot paint `Password:` over the filar TUI; they fail fast (e.g. “terminal is required”) → agent guidance: Ctrl+P / `$FILAR_SECRET_N` + `sudo -S` |
| Local agent `LocalExecutor` (Windows) | No POSIX `setsid`; PowerShell `-NonInteractive` | Interactive secure-string prompts are uncommon; same Ctrl+P / secret substitution contract |
| Interactive Ctrl+T PTY | Full PTY — prompts allowed | Shell/`sudo` password UI is expected here |
| SSH agent channel | Remote shell PTY (persistent channel) | Bare `sudo` can still block until timeout; Allowlist never auto-approves `sudo`; prompt + `sudo -S` + secrets |

> Before #329, Unix local agent children inherited the TUI’s controlling
> terminal, so macOS `sudo` wrote `Password:` on top of ratatui while the
> session stayed in Thinking.

## Chat display width vs char count (#333)

Chat wrap/pad (#325 follow-up) measure lines in **unicode display columns**
(same `unicode-width` 0.1 as ratatui), not `chars().count()`. Tabs in
command output are expanded to spaces (tab stop 8) before wrap so
columnar tools (`ps`, aligned tables) stay consistent.

| Concern | Note |
|---------|------|
| CJK / wide glyphs | Two columns each; char-count wrap overflowed the viewport and left ghosts after scroll |
| Ambiguous width (e.g. some box-drawing) | Follow unicode-width/ratatui; Terminal.app vs Windows Terminal can still differ for East-Asian Ambiguous characters — report if still visible after #333 |
| Interactive PTY scrollback | Separate `TerminalModel` path; not changed by #333 |

## TUI path picker (#351, #359)

Agent input path picker (`/`, `Ctrl+Shift+F`, `Ctrl+Shift+D`) is an in-TUI
overlay listing the **active tab's target** filesystem:

| Tab | Listing source | Path algebra |
|-----|----------------|--------------|
| Local | Client `read_dir` | Host-native (`std::path`) |
| SSH | Readonly remote `ls -1Ap` via session executor (zero-install) | **POSIX string join/parent** (not Windows `Path`) |

Native OS file dialogs (`rfd`) are no longer used in the TUI; the GUI launcher
Browse button still uses `rfd` locally.

Remote listing requires a live SSH executor on the tab; large directories are
capped at 500 entries with a truncation warning.

Selection cursor is ASCII `>` — Unicode ▶ rendered as `?` on many Windows
consoles (#359, same class as #310 help glyphs).

## Разрешение системных часов в тестах: macOS грубее Linux

**Где:** `crates/core/src/config.rs` (тесты), обнаружено в CI по #424.

Два теста строили имя временного файла из `std::process::id()` и
`SystemTime::now().as_nanos()`. На Linux это годами не сталкивалось, на
macOS-раннере (`macos-aarch64`) два параллельных теста получили **одинаковое**
значение `as_nanos()` и записали в один путь.

`SystemTime::now()` не обязан иметь наносекундное разрешение — он лишь
выражен в наносекундах. На macOS фактическая гранулярность заметно грубее,
поэтому два вызова из разных потоков в пределах одного тика возвращают
одно и то же число.

Последствие было тихим, а не громким: `std::fs::write` сначала усекает файл,
и проигравший гонку тест читал нулевой размер. Пустой `config.toml` —
**валидная** конфигурация (все поля `#[serde(default)]`), проходит
`validate()`, поэтому тест, ожидавший `is_err()`, получал `Ok` и падал с
сообщением про temperature.

**Правило:** уникальность имени временного файла или каталога в тестах
нельзя закладывать на часы. Используйте process-wide счётчик
(`AtomicU64`) плюс метку теста — счётчик столкнуться не может, а
таймстамп может. Очистку вешайте на `Drop`, а не на последнюю строку
теста: при панике assert'а она не выполнится.

То же касается имён временных файлов: имя из pid и наносекунд совпадало у
параллельных тестов на macOS, и один тест удалял файл другого (#480,
тестовые ключи). Уникальность — счётчиком (`AtomicUsize`) или `uuid`.

## busybox `df` (Alpine) не принимает `--output`

**Где:** `crates/core/src/builtin_fleet_checks.toml`, `crates/agent/src/preprocess.rs`.

GNU coreutils `df` принимает `--output=source,size,used,avail,pcent,target`,
что фиксирует набор колонок независимо от того, какие колонки конкретная
сборка печатает по умолчанию. busybox `df` на Alpine такой флаг отвергает
целиком.

Поэтому встроенная проверка `disk-usage` — первая и пока единственная, у
которой есть вариант команды под ОС (#425): `default` использует
`--output=`, `alpine` — голый `df`. Обе формы печатают одни и те же шесть
колонок, и `DfPreprocessor` читает обе, так что таблица для сравнения между
хостами получается одинаковая, а не вторая по форме.

**Правило:** прежде чем закладывать GNU-флаг в команду флот-проверки,
проверьте busybox-эквивалент. Если он отличается — это вариант под
`alpine`, а не повод отказаться от флага везде.

## Определение семейства ОС: `ID` и `ID_LIKE`

**Где:** `crates/core/src/os_family.rs`.

Семейство определяется по `/etc/os-release`: сначала `ID`, затем `ID_LIKE`.
Второе поле существует ровно для производных дистрибутивов — Alma, Rocky и
Oracle объявляют `ID_LIKE="rhel centos fedora"`, поэтому попадают в
RHEL-семейство без перечисления каждой пересборки в коде.

Значения бывают и в кавычках (`ID="alpine"`), и без (`ID=alpine`); обе формы
встречаются в реальных файлах, обе принимаются. Регистр игнорируется —
правило спецификации про нижний регистр реальные файлы нарушают.

Хост, который не удалось отнести ни к одному семейству, получает
`OsFamily::Unknown`. Это значение, а не ошибка: проверка с `default`-командой
на нём выполняется, проверка без — помечается неприменимой. Угадывать
семейство по частичному совпадению нельзя: неверный вариант — это неверная
команда на живом хосте.

## `Ctrl+J` — это перевод строки (#431)

**Где:** `crates/tui/src/app.rs::handle_side_panel_key`.

`Ctrl+J` посылает байт `0x0A` (LF). Unix-терминал в raw-режиме отдаёт его
как есть, и crossterm 0.28 сообщает `Char('j')` + `CONTROL`: ветка
`b'\n' => Enter` в его парсере срабатывает только **вне** raw-режима. TUI
работает в raw-режиме, поэтому `Ctrl+J` отличим от `Enter` (`0x0D`). На
Windows консоль отдаёт событие клавиши с виртуальным кодом `J` и флагом Ctrl.
На случай консоли, которая передаст управляющий символ без маппинга,
обработчик принимает и `Char('\n')` с `CONTROL`. Русская раскладка —
`Ctrl+о`, как у остальных хоткеев.


## Хранилище учёток ОС и флот (#436)

Во флоте пароль хоста с `auth = "password"` без значения в конфиге берётся
**только** из хранилища ОС (`ssh_target:<имя>`), без отката на общий
`SSH_PASSWORD`. Доступность хранилища зависит от платформы:

| Платформа | Хранилище | Если его нет |
|---|---|---|
| Windows | Credential Manager — есть всегда | — |
| macOS | Keychain — есть всегда | — |
| Linux | Secret Service через D-Bus | `get` → `CoreError::Other` (не `Secret`) |

На Linux без D-Bus-сессии (headless, контейнер, SSH без агента keyring)
каждый password-хост флота выпадает как `skipped` с причиной `OS credential
store unavailable` — не «пароля нет»: пароль там может лежать, и совет
сохранить его заново был бы ложным. Флот при этом работает на key-хостах. Это
ожидаемо, а не баг: подставить общий `SSH_PASSWORD` значило бы отдать один
секрет всем хостам группы. Проверено живым прогоном в Linux-контейнере.

## Прерывание команды по SSH без PTY (#437)

Шелл сессии запускается **без PTY** (чистый вывод без эха). Без терминала нет
line discipline, которая превращает Ctrl-C в `SIGINT`, поэтому запись байта
`0x03` в stdin шелла **ничего не прерывала**: команда доходила до конца, а байт
склеивался с началом следующей команды, и та падала (`\x03uname: not found`).
Так было и в обычной вкладке (Ctrl+Z, таймаут команды), и во флоте.

Теперь при подключении сессия узнаёт PID своего шелла (`$$`), а `cancel()`
открывает отдельный `exec`-канал на том же соединении и шлёт `SIGINT` прямым
потомкам шелла: `ps -A -o pid= -o ppid=` + `awk` + `kill`. Это POSIX, `pkill`
не нужен, на диск хоста ничего не пишется.

| Случай | Поведение |
|---|---|
| Внешняя команда или конвейер (`ping`, `sleep`, `cmd1 \| cmd2`) | прерывается; шелл печатает маркер с кодом прерывания и готов к следующей команде |
| Встроенный цикл шелла (`while :; do :; done`) | **не прерывается**: у него нет дочернего процесса; команду ограничивает только таймаут |
| Программа игнорирует `SIGINT` | не прерывается этим сигналом (как и Ctrl-C в терминале) |
| Шелл не сообщил PID при подключении | `cancel()` возвращает ошибку, команда не прерывается (в лог — WARN) |

Проверено живым прогоном на Linux (OpenSSH, `/bin/sh` = dash): `ping -c 30`
убивается в пределах секунды, следующая команда чистая.

## SSH-агент: сокет и named pipe (#479)

`type = "agent"` ходит к агенту по-разному на разных ОС. filar только просит
у агента подпись — приватный ключ не читается.

| Платформа | Куда подключается | Если не вышло |
|---|---|---|
| Linux / macOS | Unix-сокет из `SSH_AUTH_SOCK` | `SSH agent unavailable: SSH_AUTH_SOCK is not set` / `cannot open agent socket …` с подсказкой `eval "$(ssh-agent)" && ssh-add` |
| Windows | named pipe из `SSH_AUTH_SOCK` — только он, без отката (другой агент подписал бы другим набором ключей); если переменная не задана — `\\.\pipe\openssh-ssh-agent` (служба «OpenSSH Authentication Agent»), при неудаче — Pageant | ошибка называет pipe и просит включить службу и выполнить `ssh-add` |

- На macOS `SSH_AUTH_SOCK` задаёт launchd, но у приложения, запущенного не
  из терминала (Finder/Dock), его может не быть в окружении — тогда агент
  «недоступен», хотя в терминале `ssh-add -l` работает.
- Pageant — запасной путь на Windows; вживую он не проверялся.
- Как и OpenSSH-клиент по умолчанию, filar предлагает хосту **все** ключи
  агента: сервер, отклонивший их, узнаёт их публичные части (не приватные).
  Чтобы хост видел один ключ — `type = "key"` или отдельный агент с нужным
  ключом в `SSH_AUTH_SOCK`.
- Ключи перебираются по очереди. Сервер с маленьким `MaxAuthTries`
  (по умолчанию 6) может оборвать вход, если в агенте много ключей раньше
  нужного — как и у OpenSSH-клиента.
- Путь Unix-сокета ограничен `SUN_LEN`: 104 байта на macOS, 108 на Linux.
  `$TMPDIR` на macOS (`/var/folders/…/T/`) длинный, поэтому тест с фейковым
  агентом создаёт сокет под `/tmp`, а не в `temp_dir()`.

## Ввод парольной фразы без эха (#480)

При `--target` фраза зашифрованного ключа спрашивается до запуска TUI, в
обычном терминале: crossterm переводит его в raw mode и читает нажатия.

| Платформа | Особенность |
|---|---|
| Linux / macOS | raw mode выключает эхо и построчный режим; `Ctrl+C` в raw mode — это клавиша, а не `SIGINT`, поэтому она отменяет ввод явно |
| Windows | консоль присылает и нажатие, и отпускание клавиши — учитываются только нажатия, иначе каждый символ удваивается |
| Любая, stdin не терминал | запроса нет (не зависаем на пайпе): ошибка с подсказкой про хранилище ОС / `SSH_KEY_PASSPHRASE` |

Сохранение фразы в хранилище ОС на headless-Linux без Secret Service не
срабатывает (в лог — WARN), вход при этом проходит.


## Каталог терминала без ввода в оболочку (#499)

В терминальном режиме каталог POSIX-оболочки узнаётся не пробой, а со стороны:
у процесса переднего плана терминала читается рабочий каталог.

| Где оболочка | Способ |
|---|---|
| Локально, Linux | `/proc/<pid>/cwd`, pid — группа переднего плана PTY |
| Локально, macOS | `/proc` нет: `lsof -a -d cwd -Fn -p <pid>` (входит в систему) |
| Локально, Windows | не нужно: cmd.exe и PowerShell сообщают OSC 7 из приглашения (#482) |
| По SSH, Linux (в т.ч. busybox) | второй канал соединения, `sh -c` читает `/proc` |
| По SSH, macOS / BSD | `/proc` нет — ответа нет, каталог обновляется как раньше, при скрытии терминала |

Каталог чужого процесса (`sudo -i`) прочитать нельзя — берётся каталог
оболочки, из которой он запущен.

## Запись known_hosts (#521)

Новая запись в `known_hosts` filar дописывается одним вызовом `write` в файл,
открытый на дозапись: на Linux и macOS (`O_APPEND`) и на Windows
(`FILE_APPEND_DATA`) такая запись не перемешивается с параллельной, в том числе
из другого процесса. Проверка и запись ключа сериализованы только **внутри
процесса**: межпроцессной блокировки нет (`File::lock` требует Rust 1.89, MSRV —
1.85). Два экземпляра filar, одновременно впервые подключающиеся к одному
`host:port`, могут оба записать ключ; если ключи разные, при следующем
подключении один из них даст «HOST KEY MISMATCH».

## Пути и диски в `FileTransfer` (#532)

`FileTransfer` (файловые панели, 2.0.5) передаёт пути строками, а не `Path`:
удалённая сторона по SFTP всегда POSIX, даже если клиент на Windows.

| Сторона | `PathStyle` | Верх дерева |
|---|---|---|
| SSH-хост (любой клиент) | `Posix` | `/` — у него нет родителя |
| Локально, Linux / macOS | `Posix` | `/` |
| Локально, Windows | `Windows` | `""` — виртуальный корень над дисками |

На Windows родитель `C:\` — пустая строка, и `list_dir("")` возвращает
существующие диски (`C:\`, `D:\`, …) как каталоги: из корня диска можно
подняться и перейти на другой. Разделители `\` и `/` принимаются оба.

`rename` поверх существующего файла заменяет его на всех ОС:
`std::fs::rename` на Windows вызывает `MoveFileExW` с
`MOVEFILE_REPLACE_EXISTING` (проверено тестом в CI `windows-x86_64`). Права
(`set_permissions`) на Windows — no-op: POSIX-битов там нет.

### Замена содержимого файла (#824)

`replace_content` переносит на новый файл то, что сторона умеет сообщить:

| | Локально, Linux / macOS | SSH-хост (SFTP v3) | Локально, Windows |
|---|---|---|---|
| Владелец и группа | да | да, если сервер их сообщает (OpenSSH — да) | нет такого понятия |
| Права | да | да | новый файл наследует права каталога |
| Число жёстких ссылок | известно, filar предупредит | SFTP его не сообщает | не проверяется |
| ACL, xattr, SELinux | не переносятся | не переносятся | особые права самого файла не переносятся |

На Windows файл с атрибутом «только чтение» или открытый другой программой
заменить нельзя: `rename` вернёт отказ в доступе, старый файл останется.
`canonicalize` на Windows возвращает путь вида `\\?\C:\…`; префикс снимается.

## Ctrl+G — файловые панели (#535)

Ctrl+G приходит как `0x07` (BEL) и в raw-режиме Unix-терминала, и в консоли
Windows (`KEY_EVENT` с `uChar = 0x07`); ни Windows Terminal, ни conhost,
ни Terminal.app / iTerm2, ни tmux его по умолчанию не перехватывают. На
русской раскладке Windows отдаёт символ клавиши — `п`, он обрабатывается так же
(как Ctrl+O/`щ`). Проверено вживую: Linux, tmux. Windows и macOS — по SMOKE.

### Просмотр файла: символы вне набора старой консоли (#823)

Лента выбрасывает символы, которых conhost не рисует (#758). В просмотре по `F3`
это скрыло бы часть файла, поэтому в старой консоли Windows (та же проверка, что
выбирает ASCII-глифы, `Glyphs::detect`) вместо них стоит `?` той же ширины. В
Windows Terminal, на macOS и Linux символы показаны как есть.

## Подсказки лаунчера: ширина и масштаб (#632)

Ширина серой подсказки в поле лаунчера зависит от шрифта и масштаба экрана.
На Windows при 125–150 % DPI подсказка, подобранная по скриншоту с Linux,
обрезалась на середине слова. Поэтому ширину поля считает сам лаунчер
(`hint_width` через `Fonts::layout_no_wrap`), а не задаёт её числом.

Тесты меряют ширину при `pixels_per_point` 1.0 и 1.5, DoD снимается под Xvfb с
`WINIT_X11_SCALE_FACTOR=1.5`.

Всплывающие подсказки (`on_hover_text`) под голым Xvfb, без оконного менеджера,
не появляются, даже если навести курсор на кнопку Check. Это ограничение
стенда, а не лаунчера. Наличие таких подсказок проверяется по коду и тестом
текстов, а их показ — вживую на Windows и macOS.

## Таймаут CLI менеджеров паролей: kill не убивает дерево процессов (#691)

`Child::kill()` на Windows завершает только сам процесс. Если CLI запущен
через `.cmd`/`.bat` (так работают тестовые заглушки `op`), убивается
`cmd.exe`, а его потомок (например `ping`) продолжает жить и держит
унаследованный handle stderr-pipe. Потомок может держать pipe и после
штатного выхода самого CLI (`start /b` на Windows, `cmd &` на Unix).
Поэтому `run_secret_cli` (`crates/core/src/secrets.rs`) никогда не делает
безусловный `join` читателей pipe: они копируют вывод chunk-за-chunk-ом в
общие буферы под мьютексом и сразу затирают свой chunk; ожидание
читателей после штатного выхода CLI ограничено тем же дедлайном. По
таймауту (и при ошибке ожидания) abort-путь затирает общие буферы под тем
же локом немедленно — частичный секрет не остаётся в памяти даже если
читатель ещё заблокирован в `read()` на удерживаемом внуком pipe; сам
поток может жить до EOF, но секретных байтов вне общего буфера не держит.
На Unix одиночный `sh`-процесс закрывает pipe сразу при kill; поведение
тем не менее унифицировано. Проверено тестами
`op_provider_timeout_kills_the_cli`,
`op_provider_grandchild_holding_pipe_is_bounded_by_deadline`,
`op_provider_timeout_with_partial_output_and_held_pipe`,
`abort_pipe_readers_wipes_partial_data_without_eof` (Windows локально,
macOS в CI) и `op_provider_timeout_wipes_output_stored_before_abort`
(Unix).

## KeePassXC CLI: наличие и поведение по ОС (#693)

`keepassxc-cli` не всегда лежит в `PATH`: на Windows он ставится вместе с
KeePassXC (обычно `C:\Program Files\KeePassXC\keepassxc-cli.exe`) и в `PATH`
по умолчанию не добавляется; на macOS бинарник находится внутри бандла
(`/Applications/KeePassXC.app/Contents/MacOS/keepassxc-cli`); на Linux
бинарник `/usr/bin/keepassxc-cli` входит в пакет `keepassxc` (Debian/
Ubuntu, Fedora, Arch) — отдельного пакета `keepassxc-cli` в этих
дистрибутивах нет. Отсутствие CLI — понятная ошибка с именем провайдера и
подсказкой установить его или убрать звено из `secret_provider.order`.

Поведение `show -a <attribute>`: значение печатается в stdout с ровно одним
завершающим переводом строки (`Qt::endl` пишет `\n`), провайдер снимает
именно его. На Windows текстовый режим stdout (CRT) превращает добавленный
`\n` в `\r\n` — снимается пара; на Unix разделитель — одиночный `\n`, и
хвостовой `\r` самого хранимого значения сохраняется (снятие `\r` после
`\n` на Unix съедало бы часть секрета). Хвостовой newline самого значения
сохраняется на обеих платформах. Приглашение пароля
(«Enter password to unlock …») идёт в stderr, пароль читается из stdin
одной строкой — поэтому пароль передаётся через pipe stdin, без временных
файлов, и stdout остаётся чистым значением. Неверный пароль — stderr
«Invalid credentials were provided…», отсутствующая entry — «Could not find
entry with path …»: это разные классифицированные ошибки провайдера.

## Audit journal data directory (#699)

The audit journal (`[audit]`, #699) defaults to `dirs::data_local_dir()/filar/audit`
(`filar_core::audit::default_dir`) — the **local** (non-roaming) data directory,
not the `data_dir()` app root used for `config.toml`/sessions. The journal is
machine-local evidence and must not roam with a Windows profile.

| Platform | `data_local_dir()` | Default journal directory |
|----------|--------------------|---------------------------|
| Windows  | `%LOCALAPPDATA%` (Local) | `%LOCALAPPDATA%\filar\audit\` |
| macOS    | `~/Library/Application Support` | `~/Library/Application Support/filar/audit/` |
| Linux    | `$XDG_DATA_HOME` or `~/.local/share` | `~/.local/share/filar/audit/` |

> Contrast with the [app root](#application-data-directory): on Windows the
> app root is `%APPDATA%` (Roaming) while the journal is `%LOCALAPPDATA%`
> (Local); on macOS and Linux the two parents coincide. An explicit
> `[audit].path` overrides the default on every platform. When
> `data_local_dir()` cannot be resolved (no home directory), enabling the
> journal is a hard start-up error naming the problem — it is never silently
> disabled. Retention deletes only `audit-<YYYY-MM-DD>[.<n>].jsonl` files whose
> name date is older than the cutoff; the current day's file and any
> unparseable name are left untouched on all platforms.

## WinRM / PowerShell remoting defaults (#706)

Research findings for the future `WinrmExecutor`; see `docs/plans/WINRM.md` for
the architecture and sources.

| Platform | PowerShell remoting default | Setup implication |
|----------|-----------------------------|-------------------|
| Windows Server 2016+ | Usually enabled, subject to local policy | Verify the listener and session configuration; HTTPS is not automatically provisioned |
| Windows 10/11 | Not enabled by default | Run `Enable-PSRemoting` elevated in Windows PowerShell 5.1 and account for firewall/network profile |

- The default Windows PowerShell session configuration is
  `Microsoft.PowerShell`, resource URI
  `http://schemas.microsoft.com/powershell/Microsoft.PowerShell`. PowerShell 7
  endpoints are separate and cannot be assumed to exist.
- `winrm quickconfig` configures the WinRM service/listener/firewall; it is not
  a substitute for enabling a disabled PowerShell session endpoint.
- HTTP uses 5985 and HTTPS uses 5986. Basic and CredSSP are disabled on the
  service by default. HTTPS requires a suitable trusted server certificate.
- NTLM message sealing over HTTP protects ongoing communication but does not
  authenticate server identity. Use Kerberos or verified HTTPS when server
  identity is required; `TrustedHosts` only suppresses the identity error.

**Pending validation:** these are documentation/source-review findings, not a
completed interoperability run. Real Windows Server 2016+ and Windows 10/11
checks for HTTP/HTTPS, auth, streaming, cancellation, timeouts, cwd persistence
and reconnect remain manual acceptance coverage for #708.

## WinRM executor implementation notes (#708)

Findings from implementing `WinrmExecutor` (`crates/transport/src/winrm/`,
feature `winrm`); wire formats verified against the `pypsrp` source.

- **PSRP over WSMan shape (aligned with pypsrp 0.9.1).** A runspace pool rides
  inside one WSMan shell: the client opens the shell (`transfer/Create`) whose
  `creationXml` carries the packed fragments of PSRP SESSION_CAPABILITY +
  INIT_RUNSPACEPOOL (pypsrp `Fragmenter.fragment_multiple`, concatenated, one
  base64 stream); the shell id *is* the pool id. A Receive loop then polls until
  RUNSPACEPOOL_STATE reports Opened. Each command is a separate WSMan
  `shell/Command`: the CommandLine Arguments carry the base64 of the first
  packed CREATE_PIPELINE fragment (`WINRS_SKIP_CMD_SHELL FALSE`), the
  remaining fragments follow over `shell/Send` (Stream `stdin`), and the
  server-assigned WSMan command id selects Receive/Signal. It is independent of
  the PSRP pipeline GUID embedded in messages, which is client-chosen at
  CREATE_PIPELINE and filters pipeline output/errors.
- **Message layout.** PSRP message header: 40 bytes — destination u32 LE
  (1=client, 2=server), message type u32 LE, rpid 16 bytes, pid 16 bytes, both
  as .NET GUIDs (little-endian byte order, `uuid::Uuid::to_bytes_le`). Each
  message is one or more fragments: 21-byte big-endian header (object id u64,
  fragment id u64, flags u8 — 0x01 start, 0x02 end — then length u32); the
  fragment data is a slice of the *complete* packed message, so fragment 0
  always begins with the 40-byte message header. One WSMan `Stream` element
  may carry several concatenated base64 PSRP messages; a fragmented message
  may span several `Stream` elements; the reassembler is strict about
  in-order fragment ids per object.
- **Encrypted multipart.** Under [MS-WSMV] 3.1.4.5 the `application/octet-
  stream` part is a single binary blob — `u32le(header length)` + security
  trailer + ciphertext, no base64 — with exactly one CRLF after the part
  headers.
- **CLIXML strings.** Escapes are exactly `_xHHHH_` (four hex digits); UTF-16
  surrogate pairs appear as two consecutive escapes (`_xD83D__xDE00_`, 14
  chars). Output arrives as `<S>`/`<ToString>` text; errors as ERROR_RECORD
  with `<S N="Message">`.
- **SSPI sealing.** NTLM/Kerberos legs run through the `sspi` crate generator;
  its boxed future is not `Send`, so legs resolve via the synchronous
  `resolve_with_client` inside one poll (KDC sockets have timeouts; NTLM does
  no network I/O). Sequence numbers are strict, and every sealed response —
  a Signal's included — advances the receive sequence (for NTLM, the RC4
  keystream), so no sealed response may be discarded undecrypted. Every
  request therefore holds the context mutex for the full round trip. A
  cancel does not queue behind the in-flight Receive (#777): the run drops
  that Receive, the session is retired at once (its sealed reply can never
  reach a live session), and Signal + Delete go over a newly authenticated
  client — a WinRM shell belongs to the user, not to the connection that
  created it. The cancel returns locally at once instead of after up to
  20 s of `OperationTimeout` plus 15 s of HTTP slack; stopping on the host
  is best effort and follows within one fresh authentication. The cleanup
  authenticates with the password the session opened with (kept zeroized
  in memory), so a password source that stopped answering does not block
  it. If that authentication fails, neither Signal nor Delete is sent and
  the shell lives until the server's idle timeout; if the Signal fails,
  the Delete is still attempted. Both outcomes are logged. An unencrypted response to a sealed request,
  or any 200/500 reply while the handshake is incomplete, is rejected.
- **Faults are HTTP 500.** WSMan returns SOAP faults with status 500, the
  benign Receive operation timeout (`2150858793`) included; on sealed
  sessions the 500 body is encrypted too. The client reads and decrypts 500
  bodies, retries only that Receive fault, and gives each Receive an
  `OperationTimeout` of min(remaining budget, 20 s) with a client-side HTTP
  timeout of that value plus 15 s — equal client and server timeouts would
  race and turn a quiet command into a lost connection.
- **Abandoned requests.** Dropping an in-flight request (a dropped run
  future, a client-side timeout) can leave a sealed session out of step with
  the server, so such a session is retired: its shell is deleted best-effort
  and the next command opens a new one.
- **One connection per session (#777).** pypsrp and pywinrm keep one HTTP
  connection per session; Windows may bind an authenticated SSPI context to
  the TCP connection, so a request on a second connection could get a 401.
  A session's requests are sequential, and the client keeps at most one idle
  connection (`pool_max_idle_per_host(1)`). Whether the server really binds
  the context is not verified on a live host yet: the manual check sends
  parallel and sequential requests over HTTP+NTLM (and Kerberos) and reuses
  connections.
- **Output objects (#782).** WinRM delivers a pipeline's output as
  objects, one PSRP `PIPELINE_OUTPUT` message each, with no separator
  between them, whereas an SSH shell delivers a byte stream. The executor
  ends each object's text with `\n` unless it already ends with one, as the
  PowerShell console prints every object on its own line: `Get-Service |
  Select -ExpandProperty Name` gives one name per line, and `Out-String`
  output keeps its own line breaks without an extra empty line. Formatting
  (tables, `Format-List`) is not applied to objects: a complex object shows
  its `ToString()`, so `list_dir` keeps `| Out-String` for the table.
- **Status record.** Commands run as an Invoke-Expression wrapper that ends
  with a single line `__FILAR_<uuid>__<base64(ok|exit|cwd)>__END__`; the
  client strips that record from stdout and uses it for cwd/exit semantics.
  Output may be split at arbitrary byte boundaries, so the filter is
  line-based with marker-prefix buffering.
- **Interop caveat.** The mock server tests cover the wire protocol, but a
  real Windows matrix (Server 2016+/Windows 10/11, HTTP+NTLM, HTTPS+Basic,
  Kerberos with a KDC) remains the manual acceptance run — see the ignored
  `real_windows_winrm_roundtrip` test for the exact procedure.

## PowerShell read-only gate (#709)

- **Typographic quotes are quotes.** PowerShell's tokenizer treats `‘ ’ ‚ ‛`
  like `'` and `“ ” „` like `"`, and en/em dashes like `-` for parameters.
  A gate that only knows ASCII quotes would disagree with the host about
  where a string ends, so `check_read_only_powershell` refuses these
  characters outside single quotes and the quote look-alikes inside them.
- **Aliases differ by edition.** `sort`, `diff`, `curl`, `wget` are
  PowerShell aliases on Windows PowerShell 5.1 but may resolve to native
  executables elsewhere (`sort.exe /O` writes a file). The gate admits only
  aliases that resolve to an allowed cmdlet on every edition; for the rest
  the cmdlet name is required.
- **Strings are never script blocks.** Parameter binding does not convert a
  string into a `ScriptBlock`, so a quoted argument cannot run code; script
  blocks need `{…}`, which the gate refuses.

## PowerShell versions and Windows editions (#710)

What the WinRM agent prompt assumes and why:

- **Windows PowerShell 5.1 is the floor.** Every supported Windows Server
  (2016+) and Windows 10/11 ships 5.1 as the WinRM endpoint
  (`Microsoft.PowerShell`); PowerShell 7 registers its own endpoints
  (`PowerShell.7`) that filar does not target. 5.1 lacks the pipeline chain
  operators `&&`/`||`, the ternary `? :`, `??`/`??=`,
  `ForEach-Object -Parallel` and `Get-Error`, and its `ConvertTo-Json`
  defaults to depth 2; the prompt asks the model to avoid all of them.
- **Encoding.** Cmdlet output travels as .NET strings over PSRP — Unicode-
  safe. Native console programs (`ipconfig`, `netstat`, `cmd /c`) write
  bytes in the console/OEM code page, which PowerShell decodes with
  `[Console]::OutputEncoding`; non-ASCII text from them may be garbled,
  hence "prefer cmdlets".
- **Rights.** A remote session runs with the authenticating user's token.
  For a *local* account in Administrators, UAC remote restrictions
  (`LocalAccountTokenFilterPolicy` = 0, the default) give a filtered,
  non-elevated token; domain accounts in Administrators get a full token.
  There is no `sudo`/`runas` equivalent inside a remote session.
- **Runspace scope.** filar creates pipelines with `UseLocalScope = false`,
  so `Invoke-Expression` runs in the global scope and variables/functions
  persist between commands — until the session is reopened after a
  cancel, a timeout or a connection error. The wrapper removes
  `FILAR_SECRET_*` variables (PowerShell and environment) in a `finally`
  block after each command's `$?` is recorded, and re-emits a caught error
  only afterwards with `-ErrorAction Continue` — under a user's
  `$ErrorActionPreference = 'Stop'`, `Write-Error` would otherwise become
  terminating and skip the cleanup. A pipeline stopped by a Signal skips
  the wrapper entirely, so a cancelled or timed-out command retires its
  session (Signal, then shell Delete) instead of leaving its runspace — and
  possibly its secrets — to the next command.
- **Server Core / Nano.** Server Core has the same PowerShell 5.1 but no
  GUI tools; Nano Server is unsupported by WinRM PSRP in practice. Not
  probed: the prompt states only what holds across editions.

## Network device CLIs (#714)

`PromptExecutor` (#712) talks to vendor CLIs over an SSH PTY. Their
differences live in data (`PromptProfile::for_vendor`), not in executor
branches:

| | Cisco IOS / IOS-XE | Cisco NX-OS | Juniper Junos | MikroTik RouterOS |
|---|---|---|---|---|
| Prompt | `host>` (user), `host#` (privileged), `host(config-if)#` | `host#` only (no user EXEC) | `user@host>` (operational), `user@host#` (configuration) | `[user@identity] >`, `[user@identity] /ip address>` in a menu; in safe mode `<SAFE>` replaces the final `>` (`[admin@MikroTik] /ip/route<SAFE>`) |
| Pager off for the session | `terminal length 0` | `terminal length 0` | `set cli screen-length 0` | no command: terminal options in the login name, `admin+ct511w4098h` (no colours, no detection, 511×4098) |
| Pager marker and erasure | ` --More-- `, erased with backspaces, spaces, backspaces | same as IOS | `---(more 45%)---`, erased with `\r`, spaces, `\r` | `-- [Q quit\|D dump\|down]`, `d` dumps the rest; erased with `\r` |
| Error lines | `% Invalid input detected…`, `% Ambiguous command…`, `% Incomplete command` | `% Invalid command at '^' marker.` | `syntax error, expecting <command>.`, `error: …`, `unknown command.` | no prefix: `bad command name …`, `no such item`, `input does not match …`, `failure: …` |
| Privileged mode | `enable` + `Password:` with the enable secret | none (roles) | none (login class) | none (user groups) |
| Configuration model | running config changes as typed; `write memory` / `copy run start` saves | same as IOS | candidate config: `configure`, edits, `show \| compare`, `commit` | changes apply at once and persist; safe mode (Ctrl+X) undoes them if the session drops — not commands that need a reboot (`reset-configuration`), and not at all past 100 changes (safe mode ends) |
| Noise lines | — | — | `{master:0}` before every prompt on multi-RE chassis (stripped) | — |
| Command echo | the command | the command | the command plus a trailing space | the command |
| Line ending | `\n` | `\n` | `\n` | `\r\n` |
| Model / version | — | — | — | `/system resource print`: `board-name`, `version` |

Consequences worth knowing:

- A bare `\r` (not part of `\r\n`) returns to the start of the line, so the
  Junos pager erasure does not leave 40 spaces in the output.
- Junos `[edit …]` lines stay in the output: in `show | compare` they are
  the diff headers, including a bare `[edit]` for top-level changes.
- `commit` (Junos) and `write memory` / `copy … startup-config` / `reload`
  (Cisco) are flagged by `is_destructive` and always need confirmation; on
  Cisco, configuration commands change the running config immediately, so
  the gate above the executor must treat configuration mode itself with
  care (#716).
- Privileged mode is entered only through `PromptExecutor::enable`, on an
  explicit user action. A reconnect starts unprivileged again.
- RouterOS: a change is saved the moment it is typed, there is no separate
  save step. `remove`, `disable`, `enable`, `reboot`, `shutdown`,
  `reset-configuration`, package downgrades and user/password changes are
  flagged destructive, with spaces or slashes between path components
  (`/system/package/downgrade`);
  safe mode is worth mentioning before any change (#716 explains it).
  RouterOS error lines have no common prefix, so the error heuristic lists
  them one by one; an unlisted message counts as output.

## Ctrl+arrows: split panes (#728)

- **macOS:** Mission Control takes Ctrl+arrows by default (Ctrl+Left/Right
  switch desktops, Ctrl+Up/Down show windows), so the terminal never sees
  them. Use `/split v` / `/split h`, or turn the shortcuts off in System
  Settings → Keyboard → Keyboard Shortcuts → Mission Control.
- **Windows / Linux:** terminals normally pass them through; some terminals
  and window managers bind them to their own panes. `/split` works anywhere.
- In an open terminal (Ctrl+T) Ctrl+arrows go to the shell (word jumps) on
  every platform.

## Alt+arrows: focus between panes (#731)

- filar takes Alt+arrows only while two panes are on screen; otherwise they
  go where they always did, an open terminal's shell included.
- **Windows Terminal** binds Alt+arrows to moving between its own panes. If
  the key does not arrive, remove the `moveFocus` bindings in its settings,
  or click the pane.
- **macOS:** many terminals send Option+Left/Right as `Esc b` / `Esc f` (word
  jumps), which arrive as Alt+b / Alt+f. filar takes these as the same keys,
  but not in an open terminal, where they belong to the shell: there, click
  the pane or map Option+arrows to the plain Alt sequences in the terminal's
  settings.
- A click on a pane works in every terminal that reports the mouse. While a
  window of the app is open (F1, Ctrl+O, the path picker, …) neither the key
  nor a click moves the focus: close the window first.

## Session list cursor (#812)

The session list (F3) used to draw `▶` (U+25B6) and `↑↓` directly. The legacy
Windows console font has no `▶` and shows a boxed question mark instead. Like
the other lists, it now takes its marks from `theme.glyphs()`: `>` and `^v`
where `Glyphs::detect()` finds no modern terminal (Windows without
`WT_SESSION`, `COLORTERM=truecolor` or a known `TERM_PROGRAM`), the Unicode
marks elsewhere. New overlays should do the same.
