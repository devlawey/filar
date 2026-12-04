//! Read-only allowlist for PowerShell targets (#709).
//!
//! The POSIX catalog in [`crate::readonly`] is meaningless on a WinRM
//! target: `Get-ChildItem` would be refused and `ls` (a POSIX binary) does
//! not exist there. This module is the PowerShell counterpart, selected by
//! [`ReadOnlyCatalog::PowerShell`](crate::readonly::ReadOnlyCatalog). Like
//! the POSIX one it is compiled in and deliberately not configurable: it is
//! a security boundary.
//!
//! The gate validates **literal text only** and is conservative — anything
//! it does not understand is refused (fail-closed):
//!
//! - Commands are split into segments on `|`, `;`, `&&` and `||`; every
//!   segment must start with an allowlisted command: a `Get-*` cmdlet
//!   (minus [`GET_DENIED`]), one of [`ALLOWED_CMDLETS`], one of the
//!   [`ALIASES`] of those, or a read-only native tool from
//!   [`ALLOWED_NATIVE`].
//! - Constructs that can run or hide code are refused outright, wherever
//!   they appear outside single quotes: script blocks `{…}`, parentheses
//!   (sub-expressions, method calls), `$(…)`/`@(…)`/`@{…}`/splatting, type
//!   literals `[…]` (static .NET calls), the call / background operator
//!   `&`, assignment `=`, the escape character `` ` ``, comments `#`, line
//!   breaks, input redirection `<` and the stop-parsing token `--%`.
//! - Output redirection is refused except to `$null` (`2>$null`) and stream
//!   merging into success output (`2>&1`).
//! - Single-quoted strings are literal; double-quoted ones are accepted only
//!   when they contain nothing PowerShell would expand (`$`, `` ` ``).
//! - Any non-ASCII character outside single quotes is refused, and inside a
//!   single-quoted string the typographic quotes PowerShell also treats as
//!   quote characters (`‘ ’ ‚ ‛`) are refused: otherwise the gate and the
//!   host would disagree about where a string ends.
//! - Variables are accepted only as plain reads (`$null`, `$env:TEMP`,
//!   `$x.Property`).
//!
//! Over-strictness is intentional: `Where-Object { $_.CPU -gt 10 }` is
//! refused (script block) while the simplified `Where-Object CPU -gt 10` is
//! accepted.
//!
//! # Accepted risk: the `Get` verb
//!
//! `Get-*` is admitted by verb, as #709 specifies, minus [`GET_DENIED`].
//! "Get reads" is a PowerShell naming convention (approved verbs), not a
//! runtime guarantee: a third-party module could ship a `Get-*` cmdlet with
//! a side effect, and some readers block (`Get-Content -Wait`,
//! `Get-Counter -Continuous`) or reach other hosts (`-ComputerName`). The
//! risk is accepted because the built-in and Microsoft-module `Get-*`
//! cmdlets follow the convention, a blocking reader is bounded by the
//! command timeout, and this gate is the second layer under the
//! confirmation gate. A `Get-*` cmdlet found to change state belongs in
//! [`GET_DENIED`], with the reason shown to the user.

/// Cmdlets that only read or reshape pipeline data, beyond the `Get-*` verb.
///
/// Deliberately absent: `ForEach-Object` (`ForEach-Object Delete` invokes a
/// method on every input object), `Invoke-*`, `Start-*`, `Tee-Object`,
/// `Out-File`, `Export-*`, `Measure-Command` (runs a script block).
pub const ALLOWED_CMDLETS: &[&str] = &[
    "select-string",
    "test-path",
    "resolve-path",
    "split-path",
    "join-path",
    "measure-object",
    "format-table",
    "format-list",
    "format-wide",
    "out-string",
    "out-null",
    "select-object",
    "sort-object",
    "group-object",
    "where-object",
    "compare-object",
    "convertto-json",
    "convertto-csv",
    "convertto-xml",
    "convertfrom-json",
    "convertfrom-csv",
    "write-output",
];

/// `Get-*` cmdlets that are refused although their verb is `Get` (see
/// "Accepted risk" in the module docs). Extend this list, with a reason,
/// for any `Get-*` cmdlet found to change state or to wait for input.
pub const GET_DENIED: &[(&str, &str)] = &[(
    "get-credential",
    "Get-Credential prompts for input interactively",
)];

/// Built-in aliases of allowed cmdlets (Windows PowerShell 5.1 and
/// PowerShell 7 on Windows). Aliases that may resolve to a native
/// executable with write options on some editions (`sort`, `diff`) are not
/// listed; use the cmdlet name.
pub const ALIASES: &[(&str, &str)] = &[
    ("gci", "get-childitem"),
    ("ls", "get-childitem"),
    ("dir", "get-childitem"),
    ("gc", "get-content"),
    ("cat", "get-content"),
    ("type", "get-content"),
    ("gi", "get-item"),
    ("gp", "get-itemproperty"),
    ("gl", "get-location"),
    ("pwd", "get-location"),
    ("gps", "get-process"),
    ("ps", "get-process"),
    ("gsv", "get-service"),
    ("gcm", "get-command"),
    ("gm", "get-member"),
    ("gal", "get-alias"),
    ("gdr", "get-psdrive"),
    ("gwmi", "get-wmiobject"),
    ("gcim", "get-ciminstance"),
    ("gv", "get-variable"),
    ("gu", "get-unique"),
    ("ghy", "get-history"),
    ("select", "select-object"),
    ("where", "where-object"),
    ("group", "group-object"),
    ("measure", "measure-object"),
    ("ft", "format-table"),
    ("fl", "format-list"),
    ("fw", "format-wide"),
    ("sls", "select-string"),
    ("echo", "write-output"),
    ("write", "write-output"),
    ("compare", "compare-object"),
    ("rvpa", "resolve-path"),
];

/// Read-only native tools, with an optional argument whitelist (`None`:
/// any arguments; `Some(list)`: every argument must be in it,
/// case-insensitively). A `.exe` suffix is tolerated; a path is not.
pub const ALLOWED_NATIVE: &[(&str, Option<&[&str]>)] = &[
    ("whoami", None),
    ("hostname", Some(&[])),
    ("systeminfo", None),
    ("tasklist", None),
    ("netstat", None),
    // `ipconfig /release`, `/renew`, `/flushdns`, … change the host.
    ("ipconfig", Some(&["/all"])),
];

/// Typographic quotes PowerShell accepts in place of `'`.
const SINGLE_QUOTE_LIKE: &[char] = &['\u{2018}', '\u{2019}', '\u{201A}', '\u{201B}'];
/// Typographic quotes PowerShell accepts in place of `"`.
const DOUBLE_QUOTE_LIKE: &[char] = &['\u{201C}', '\u{201D}', '\u{201E}'];

/// Validate `command` against the PowerShell read-only allowlist.
///
/// `Ok(())` means the command may be forwarded verbatim; `Err(reason)`
/// explains the first violation.
pub fn check_read_only_powershell(command: &str) -> std::result::Result<(), String> {
    let cmd = command.trim();
    if cmd.is_empty() {
        return Err("empty command".into());
    }
    let tokens = lex(cmd)?;
    let mut segment: Vec<Token> = Vec::new();
    for token in tokens {
        match token {
            Token::Separator(separator) => {
                if segment.is_empty() {
                    return Err(format!("empty command before `{separator}`"));
                }
                check_segment(&segment)?;
                segment.clear();
            }
            other => segment.push(other),
        }
    }
    if segment.is_empty() {
        return Err("the command ends with a separator".into());
    }
    check_segment(&segment)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    /// An unquoted word (validated by [`check_word`]).
    Word(String),
    /// A complete single- or double-quoted string literal.
    Quoted,
    /// `,` between array elements.
    Comma,
    /// `|`, `;`, `&&` or `||`.
    Separator(&'static str),
}

/// Why a character outside quotes is refused, if it is.
fn forbidden_outside_quotes(ch: char) -> Option<&'static str> {
    Some(match ch {
        '{' | '}' => "script blocks `{…}` can run arbitrary code",
        '(' | ')' => "parentheses (sub-expressions, method calls) are not allowed",
        '[' | ']' => "type literals and index expressions `[…]` are not allowed",
        '@' => "`@` (array/hashtable expressions, splatting, here-strings) is not allowed",
        '`' => "the escape character ` is not allowed",
        '#' => "comments `#` are not allowed",
        '<' => "input redirection `<` is not allowed",
        '=' => "assignment `=` is not allowed",
        '\r' | '\n' => "line breaks are not allowed",
        _ if !ch.is_ascii() => "non-ASCII characters outside single quotes are not allowed",
        _ if ch.is_ascii_control() && ch != '\t' => "control characters are not allowed",
        _ => return None,
    })
}

fn lex(cmd: &str) -> std::result::Result<Vec<Token>, String> {
    let chars: Vec<char> = cmd.chars().collect();
    let mut tokens = Vec::new();
    let mut word = String::new();
    let mut i = 0;
    let flush = |word: &mut String, tokens: &mut Vec<Token>| {
        if !word.is_empty() {
            tokens.push(Token::Word(std::mem::take(word)));
        }
    };
    while i < chars.len() {
        let ch = chars[i];
        match ch {
            ' ' | '\t' => flush(&mut word, &mut tokens),
            '\'' | '"' => {
                if !word.is_empty() {
                    return Err("a quote glued to other text is not allowed".into());
                }
                i = read_quoted(&chars, i)?;
                tokens.push(Token::Quoted);
                // The literal must end the word.
                if let Some(&next) = chars.get(i + 1) {
                    if !matches!(next, ' ' | '\t' | '|' | ';' | ',' | '&') {
                        return Err("a quote glued to other text is not allowed".into());
                    }
                }
            }
            '|' => {
                flush(&mut word, &mut tokens);
                if chars.get(i + 1) == Some(&'|') {
                    i += 1;
                    tokens.push(Token::Separator("||"));
                } else {
                    tokens.push(Token::Separator("|"));
                }
            }
            ';' => {
                flush(&mut word, &mut tokens);
                tokens.push(Token::Separator(";"));
            }
            '&' => {
                // `2>&1` is a redirection, part of the current word.
                if word.ends_with('>') {
                    word.push(ch);
                } else if chars.get(i + 1) == Some(&'&') {
                    flush(&mut word, &mut tokens);
                    i += 1;
                    tokens.push(Token::Separator("&&"));
                } else {
                    return Err(
                        "the call/background operator `&` can run arbitrary code".into()
                    );
                }
            }
            ',' => {
                flush(&mut word, &mut tokens);
                tokens.push(Token::Comma);
            }
            _ if SINGLE_QUOTE_LIKE.contains(&ch) || DOUBLE_QUOTE_LIKE.contains(&ch) => {
                return Err("typographic quotes are not allowed".into());
            }
            _ => {
                if let Some(reason) = forbidden_outside_quotes(ch) {
                    return Err(reason.into());
                }
                word.push(ch);
            }
        }
        i += 1;
    }
    flush(&mut word, &mut tokens);
    Ok(tokens)
}

/// Read a quoted literal starting at `start`; returns the index of the
/// closing quote.
fn read_quoted(chars: &[char], start: usize) -> std::result::Result<usize, String> {
    let quote = chars[start];
    let mut i = start + 1;
    while i < chars.len() {
        let ch = chars[i];
        if ch == quote {
            // A doubled quote is PowerShell's escape for a literal quote;
            // refuse it rather than track it.
            if chars.get(i + 1) == Some(&quote) {
                return Err("doubled quotes inside a string are not allowed".into());
            }
            return Ok(i);
        }
        if quote == '\'' && SINGLE_QUOTE_LIKE.contains(&ch) {
            return Err("typographic quotes inside a string are not allowed".into());
        }
        if quote == '"' {
            if DOUBLE_QUOTE_LIKE.contains(&ch) {
                return Err("typographic quotes inside a string are not allowed".into());
            }
            if ch == '$' || ch == '`' {
                return Err(
                    "a double-quoted string with `$` or ` is expanded by PowerShell; use single quotes"
                        .into(),
                );
            }
        }
        if ch == '\r' || ch == '\n' || ch == '\0' {
            return Err("line breaks are not allowed".into());
        }
        i += 1;
    }
    Err("unclosed quote".into())
}

fn check_segment(segment: &[Token]) -> std::result::Result<(), String> {
    let Some(Token::Word(name)) = segment.first() else {
        return Err("each command must start with an allowlisted command name".into());
    };
    if name.contains('>') {
        // A leading redirection must not shift the command out of the
        // name position: every segment is validated by its command name.
        return Err("a command cannot start with a redirection".into());
    }
    let args = &segment[1..];
    // Arguments proper, without redirections: native tools check these.
    let mut plain: Vec<Token> = Vec::new();
    let mut previous_was_redirect = false;
    for (index, token) in args.iter().enumerate() {
        if let Token::Word(word) = token {
            if previous_was_redirect {
                if !word.eq_ignore_ascii_case("$null") {
                    return Err(format!(
                        "output redirection to `{word}` is not allowed (only to $null)"
                    ));
                }
                previous_was_redirect = false;
                continue;
            }
            if is_bare_redirect(word) {
                if index + 1 == args.len() {
                    return Err("a redirection without a target is not allowed".into());
                }
                previous_was_redirect = true;
                continue;
            }
            check_word(word)?;
            if word.contains('>') {
                // A validated `2>$null` / `2>&1`.
                continue;
            }
        } else if previous_was_redirect {
            return Err("output redirection to a file is not allowed (only to $null)".into());
        }
        plain.push(token.clone());
    }
    check_command_name(name, &plain)
}

fn check_command_name(name: &str, args: &[Token]) -> std::result::Result<(), String> {
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    {
        return Err(format!(
            "`{name}` is not a plain command name (paths, variables and expressions cannot start a command)"
        ));
    }
    let lower = name.to_ascii_lowercase();
    if let Some(native) = lower.strip_suffix(".exe") {
        return check_native(native, name, args);
    }
    if lower.contains('.') {
        return Err(format!("`{name}` is not a plain command name"));
    }
    let canonical = ALIASES
        .iter()
        .find(|(alias, _)| *alias == lower)
        .map(|(_, cmdlet)| *cmdlet)
        .unwrap_or(lower.as_str());
    if let Some((_, reason)) = GET_DENIED.iter().find(|(cmdlet, _)| *cmdlet == canonical) {
        return Err(format!("`{name}` is not allowed: {reason}"));
    }
    if let Some(noun) = canonical.strip_prefix("get-") {
        if !noun.is_empty() && noun.chars().all(|c| c.is_ascii_alphanumeric()) {
            return Ok(());
        }
    }
    if ALLOWED_CMDLETS.contains(&canonical) {
        return Ok(());
    }
    if ALLOWED_NATIVE.iter().any(|(tool, _)| *tool == canonical) {
        return check_native(canonical, name, args);
    }
    Err(refusal_reason(name, canonical))
}

fn check_native(native: &str, name: &str, args: &[Token]) -> std::result::Result<(), String> {
    let Some((_, allowed_args)) = ALLOWED_NATIVE.iter().find(|(tool, _)| *tool == native) else {
        return Err(format!(
            "`{name}` is not in the PowerShell read-only allowlist"
        ));
    };
    if let Some(allowed_args) = allowed_args {
        for arg in args {
            let ok = match arg {
                Token::Word(word) => allowed_args.iter().any(|a| a.eq_ignore_ascii_case(word)),
                _ => false,
            };
            if !ok {
                return Err(if allowed_args.is_empty() {
                    format!("`{name}` is allowed only without arguments")
                } else {
                    format!(
                        "`{name}` is allowed only with: {}",
                        allowed_args.join(", ")
                    )
                });
            }
        }
    }
    Ok(())
}

/// Human-readable reason for a command outside the allowlist.
fn refusal_reason(name: &str, canonical: &str) -> String {
    const EXECUTES: &[&str] = &[
        "iex", "invoke-expression", "icm", "invoke-command", "invoke-item", "ii", "start",
        "saps", "start-process", "start-job", "foreach-object", "foreach", "%",
        "powershell", "pwsh", "cmd", "measure-command", "invoke-webrequest", "iwr",
        "invoke-restmethod", "irm", "curl", "wget",
    ];
    const WRITE_VERBS: &[&str] = &[
        "set-", "remove-", "new-", "add-", "clear-", "copy-", "move-", "rename-", "out-file",
        "export-", "tee-object", "install-", "uninstall-", "register-", "unregister-",
        "enable-", "disable-", "update-", "write-", "import-",
    ];
    const CONTROL_VERBS: &[&str] = &[
        "stop-", "restart-", "suspend-", "resume-", "kill", "restart-computer",
    ];
    if EXECUTES.contains(&canonical) {
        format!("`{name}` runs other code and is not allowed on a read-only target")
    } else if WRITE_VERBS.iter().any(|verb| canonical.starts_with(verb)) {
        format!("`{name}` changes the target and is not allowed on a read-only target")
    } else if CONTROL_VERBS.iter().any(|verb| canonical.starts_with(verb)) {
        format!("`{name}` controls processes or services and is not allowed on a read-only target")
    } else {
        format!("`{name}` is not in the PowerShell read-only allowlist")
    }
}

/// `>`, `2>`, `*>` … standing alone, to be followed by `$null`.
fn is_bare_redirect(word: &str) -> bool {
    matches!(
        word,
        ">" | "1>" | "2>" | "3>" | "4>" | "5>" | "6>" | "*>"
    )
}

/// Validate one unquoted argument word.
fn check_word(word: &str) -> std::result::Result<(), String> {
    if word == "--%" {
        return Err("the stop-parsing token `--%` is not allowed".into());
    }
    if word.contains('>') {
        return check_redirect(word);
    }
    // `-Name:value` — validate the value part on its own.
    if let Some(rest) = word.strip_prefix('-') {
        if let Some((_, value)) = rest.split_once(':') {
            return if value.is_empty() { Ok(()) } else { check_value(value) };
        }
        return if rest.contains('$') {
            Err(format!("`{word}` is not a plain parameter name"))
        } else {
            Ok(())
        };
    }
    check_value(word)
}

fn check_value(value: &str) -> std::result::Result<(), String> {
    if value.contains('>') {
        return Err("output redirection to a file is not allowed (only to $null)".into());
    }
    match value.find('$') {
        None => Ok(()),
        Some(0) if is_plain_variable(value) => Ok(()),
        _ => Err(format!(
            "`{value}`: variables are allowed only as plain reads such as $env:NAME or $x.Property"
        )),
    }
}

/// `$name`, `$env:NAME`, optionally followed by `.Property` accesses.
fn is_plain_variable(value: &str) -> bool {
    let Some(rest) = value.strip_prefix('$') else {
        return false;
    };
    let rest = rest
        .strip_prefix("env:")
        .or_else(|| rest.strip_prefix("Env:"))
        .or_else(|| rest.strip_prefix("ENV:"))
        .unwrap_or(rest);
    let identifier = |part: &str| {
        let mut chars = part.chars();
        chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    rest.split('.').all(identifier)
}

/// Redirection words: only into `$null` or merging a stream into output.
fn check_redirect(word: &str) -> std::result::Result<(), String> {
    let lower = word.to_ascii_lowercase();
    let stream = |s: &str| matches!(s, "" | "1" | "2" | "3" | "4" | "5" | "6" | "*");
    if let Some(source) = lower.strip_suffix(">$null") {
        if stream(source) {
            return Ok(());
        }
    }
    if let Some(source) = lower.strip_suffix(">&1") {
        if matches!(source, "2" | "3" | "4" | "5" | "6" | "*") {
            return Ok(());
        }
    }
    Err(format!(
        "`{word}`: output redirection to a file is not allowed (only to $null or 2>&1)"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allowed(cmd: &str) {
        if let Err(reason) = check_read_only_powershell(cmd) {
            panic!("{cmd:?} must be allowed: {reason}");
        }
    }

    fn refused(cmd: &str) -> String {
        match check_read_only_powershell(cmd) {
            Ok(()) => panic!("{cmd:?} must be refused"),
            Err(reason) => reason,
        }
    }

    #[test]
    fn read_only_commands_pass() {
        for cmd in [
            "Get-ChildItem",
            "Get-ChildItem -Path C:\\Windows -Recurse -Filter *.log",
            "get-childitem c:\\temp",
            "Get-Content C:\\logs\\app.log -Tail 50",
            "Get-Content 'C:\\Program Files\\app\\app.log' -Tail 20",
            "Get-Process | Sort-Object CPU -Descending | Select-Object -First 5",
            "Get-Service | Where-Object Status -eq Running | Format-Table -AutoSize",
            "Get-Service -Name 'W32Time','WinRM' | Format-List *",
            "Get-WinEvent -LogName System -MaxEvents 20 | Out-String",
            "Get-CimInstance Win32_OperatingSystem | Select-Object Caption, Version",
            "Get-ItemProperty -Path HKLM:\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion",
            "Select-String -Path C:\\logs\\*.log -Pattern 'ERROR' -SimpleMatch",
            "Test-Path C:\\temp; Test-Path -Path $env:TEMP",
            "Get-ChildItem $env:TEMP | Measure-Object -Property Length -Sum",
            "Get-Item . | Format-List FullName, Length",
            "Get-ChildItem 2>$null",
            "Get-ChildItem 2> $null",
            "Get-Process -Name nope 2>&1 | Out-String",
            "Get-Process -ErrorAction:SilentlyContinue",
            "Get-Date; Get-Location",
            "Get-Date && Get-Location",
            "Get-Item missing || Get-Location",
            "ls; dir; gci -Force; cat C:\\x.txt; ps; gsv; pwd",
            "Get-Content \"C:\\logs\\app.log\" -Tail 5",
            "Get-Process | ConvertTo-Json -Depth 2",
            "Write-Output 'done'",
            "whoami /all",
            "whoami.exe /groups",
            "hostname",
            "systeminfo",
            "tasklist /v",
            "netstat -ano",
            "ipconfig",
            "ipconfig /all",
            "Get-Content 'C:\\данные\\журнал.log'",
        ] {
            allowed(cmd);
        }
    }

    #[test]
    fn writers_and_executors_are_refused_with_a_reason() {
        for (cmd, needle) in [
            ("Remove-Item C:\\temp\\x", "changes the target"),
            ("Set-Content C:\\x.txt hi", "changes the target"),
            ("New-Item C:\\x.txt", "changes the target"),
            ("Out-File C:\\x.txt", "changes the target"),
            ("Get-Process | Export-Csv C:\\x.csv", "changes the target"),
            ("Copy-Item a b", "changes the target"),
            ("Stop-Service WinRM", "controls processes"),
            ("Get-Process notepad | Stop-Process", "controls processes"),
            ("Restart-Computer", "controls processes"),
            ("Invoke-Expression 'Remove-Item x'", "runs other code"),
            ("iex 'Remove-Item x'", "runs other code"),
            ("Get-Date | iex", "runs other code"),
            ("Invoke-Command -ScriptBlock x", "runs other code"),
            ("Start-Process notepad", "runs other code"),
            ("start notepad", "runs other code"),
            ("Get-ChildItem | ForEach-Object Delete", "runs other code"),
            ("Get-ChildItem | % Delete", "not a plain command name"),
            ("powershell -c Remove-Item x", "runs other code"),
            ("cmd /c del x", "runs other code"),
            ("Invoke-WebRequest http://x -OutFile y", "runs other code"),
            ("curl http://x", "runs other code"),
            ("Get-Credential", "prompts"),
            ("sort C:\\x /o y", "not in the PowerShell read-only allowlist"),
            ("ipconfig /release", "only with"),
            ("hostname newname", "only without arguments"),
        ] {
            let reason = refused(cmd);
            assert!(reason.contains(needle), "{cmd:?}: {reason}");
        }
    }

    #[test]
    fn code_smuggling_constructs_are_refused() {
        for cmd in [
            "Get-Date; & 'Remove-Item' x",
            "& Remove-Item x",
            "Get-Date &",
            ". .\\evil.ps1",
            ".\\evil.ps1",
            "C:\\Windows\\System32\\whoami.exe",
            "Get-ChildItem $(Remove-Item x)",
            "Get-ChildItem (Remove-Item x)",
            "Get-ChildItem @(Remove-Item x)",
            "Get-Item \"$(Remove-Item x)\"",
            "Get-Item \"`$x\"",
            "Get-Item `n",
            "Where-Object { Remove-Item x }",
            "Get-Process | Where-Object { $_.Kill() }",
            "[IO.File]::WriteAllText('x','y')",
            "Get-Date | Select-Object -Property @{n='x';e={Remove-Item y}}",
            "$x = Get-Date",
            "Get-Item $x.Delete()",
            "Get-Item ${x}",
            "Get-Date # comment",
            "Get-Date <# block #> ; Remove-Item x",
            "Get-Date\nRemove-Item x",
            "Get-Date\rRemove-Item x",
            "Get-Content < x",
            "Get-Date --% ; Remove-Item x",
            "whoami --% & del x",
        ] {
            refused(cmd);
        }
    }

    #[test]
    fn redirection_is_limited_to_null_and_stream_merging() {
        for cmd in [
            "Get-Process > C:\\x.txt",
            "Get-Process >> C:\\x.txt",
            "Get-Process 2> C:\\x.txt",
            "Get-Process *>C:\\x.txt",
            "Get-Process>C:\\x.txt",
            "Get-Process 2>&2",
            "Get-Process >",
            "Get-Process > 'C:\\x.txt'",
        ] {
            let reason = refused(cmd);
            assert!(reason.contains("redirection"), "{cmd:?}: {reason}");
        }
        allowed("Get-Process *>$null");
        allowed("Get-Process 3>&1 | Out-String");
        // A leading redirection cannot hide the command from the gate.
        for cmd in [
            "2>$null Remove-Item C:\\x",
            ">$null iex 'x'",
            "Get-Date; 2>&1 Stop-Service WinRM",
            "2> $null Remove-Item C:\\x",
            "2>$null Get-Date",
        ] {
            assert!(refused(cmd).contains("cannot start with a redirection"), "{cmd}");
        }
        allowed("Get-Process 2>$null");
        // Redirections are not arguments of a native tool.
        allowed("ipconfig /all 2>&1");
        allowed("ipconfig /all 2> $null");
        allowed("hostname 2>$null");
        assert!(refused("hostname x 2>$null").contains("only without arguments"));
    }

    #[test]
    fn quoting_cannot_hide_a_separator_from_the_gate() {
        // Typographic quotes are quote characters to PowerShell: if the gate
        // did not refuse them, it would disagree with the host about where a
        // string ends.
        refused("Get-Date \u{2018} '; Remove-Item x; '");
        refused("Get-Date '\u{2019}; Remove-Item x'");
        refused("Get-Date \u{201C}x\u{201D}");
        refused("Get-Content 'a''b'");
        refused("Get-Content \"a\"\"b\"");
        refused("Get-Content x'y'");
        refused("Get-Content 'x'y");
        refused("Get-Content 'unclosed");
        // A separator inside a literal is just text.
        allowed("Select-String -Path x -Pattern 'a;b|c&d'");
        // Unicode dashes and look-alikes outside quotes are refused.
        refused("Get-Process \u{2013}Name x");
    }

    #[test]
    fn variables_are_plain_reads_only() {
        allowed("Get-ChildItem $env:windir");
        allowed("Get-ChildItem -Path:$env:TEMP");
        allowed("Get-Item $PSHOME");
        allowed("Get-Item $x.FullName");
        refused("Get-Item a$x");
        refused("Get-Item $env:");
        refused("Get-Item $1x");
        refused("Get-Item -$x");
    }

    #[test]
    fn segments_must_start_with_a_command() {
        assert!(refused("'Remove-Item'").contains("must start"));
        assert!(refused("$env:x").contains("plain command name"));
        assert!(refused("Get-Date |").contains("ends with a separator"));
        assert!(refused("| Get-Date").contains("empty command"));
        assert!(refused("Get-Date ;; Get-Date").contains("empty command"));
        assert!(refused("   ").contains("empty"));
        refused("Get-");
        refused("Get-Content-Extra.ps1");
    }
}
