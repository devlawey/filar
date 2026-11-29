//! `SecretSubstitutingExecutor` — wraps a [`CommandExecutor`] to expose
//! `$FILAR_SECRET_N` as a real shell variable and sanitise output through a
//! [`SecretProvider`].
//!
//! Before executing a command, every secret whose name occurs in the
//! command as a whole word is set as a real variable in the target shell
//! with safe quoting (`NAME='…'; export NAME` on POSIX, #749). The shell
//! itself then expands `$NAME`, `${NAME}` and `${#NAME}` with normal shell
//! semantics: a single-quoted `'$NAME'` stays literal, and the value is
//! never re-parsed as shell code (no injection through `"`, `` ` ``,
//! `$(…)`). A bare name occurrence (e.g. `os.environ["FILAR_SECRET_1"]`
//! inside `python3 -c`) also sets the variable, so the child environment
//! carries it. After the command the variables are unset, leaving the
//! command's own exit code for the marker protocol.
//!
//! After execution, any occurrence of a secret value in stdout/stderr (or
//! in an error message) is masked to the display marker
//! `‹secret FILAR_SECRET_N›` ([`filar_core::secret_marker`], #750), so the
//! LLM never sees the real secret and a masked value stays distinguishable
//! from an unsubstituted `$FILAR_SECRET_N` literal. A command that itself
//! contains a marker is rejected before execution with an explanation.

use std::sync::Arc;

use filar_core::{CoreError, Result, SecretProvider};

use crate::shell_protocol::SECRET_RC_VAR;
use crate::CommandExecutor;

// ---------------------------------------------------------------------------
// Shell syntax
// ---------------------------------------------------------------------------

/// Shell syntax of the target a [`SecretSubstitutingExecutor`] drives.
///
/// The wrapper must set the secret variable in the syntax the target shell
/// understands: a POSIX shell for SSH, pod exec and Unix local execution;
/// PowerShell for Windows local execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ShellSyntax {
    /// POSIX `sh`/`bash`: `NAME='…'; export NAME`, unset afterwards.
    #[default]
    Posix,
    /// Windows PowerShell: `$NAME = '…'; $env:NAME = '…'`. Each local command
    /// runs in a fresh process, so the variables die with it — no unset.
    PowerShell,
}

// ---------------------------------------------------------------------------
// Reference detection and quoting
// ---------------------------------------------------------------------------

/// Whether `command` mentions the secret `bare` (its name without the
/// leading `$`) as a whole word: identifier boundaries on both sides, so
/// `FILAR_SECRET_1` does not match inside `FILAR_SECRET_10` or
/// `XFILAR_SECRET_1`.
///
/// The occurrence may sit anywhere in the command — `$NAME`, `${NAME}`,
/// `${#NAME}`, `$env:NAME`, or a bare name inside a quoted program body
/// (`python3 -c 'import os; os.environ["FILAR_SECRET_1"]'`). Quoting is
/// deliberately ignored: setting a variable the shell will not expand is
/// harmless (it is unset right after), and the `os.environ` acceptance
/// criterion of #749 requires the variable for a name that only appears
/// inside single quotes. The read-only gate stays fail-closed: the envelope
/// it sees is not allowlisted, so a read-only target refuses any command
/// that mentions a secret — the same stance the fleet gate takes by name.
///
/// `ignore_case` follows the target shell's case rules: PowerShell variable
/// names are case-insensitive (`$filar_secret_1` is `$FILAR_SECRET_1`),
/// POSIX names are exact.
fn is_referenced(command: &str, bare: &str, ignore_case: bool) -> bool {
    let b = command.as_bytes();
    let name = bare.as_bytes();
    if name.is_empty() {
        return false;
    }
    let mut i = 0;
    while i + name.len() <= b.len() {
        let matches = if ignore_case {
            b[i..i + name.len()]
                .iter()
                .zip(name)
                .all(|(a, n)| a.eq_ignore_ascii_case(n))
        } else {
            b[i..].starts_with(name)
        };
        if matches {
            let before_ok = i == 0 || !is_ident_byte(b[i - 1]);
            let after_ok = match b.get(i + name.len()) {
                None => true,
                Some(&c) => !is_ident_byte(c),
            };
            if before_ok && after_ok {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// A byte that can continue a shell identifier (letters, digits, `_`).
fn is_ident_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

/// POSIX single-quoting: wrap in `'…'`, turning every `'` into `'\''`.
/// The shell takes the content byte for byte — nothing is re-parsed.
fn posix_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// PowerShell single-quoting: wrap in `'…'`, doubling every quote
/// character. Windows PowerShell 5.1 also accepts the smart single quotes
/// `‘` `’` `‚` `‛` as string delimiters, so each of them is doubled too —
/// otherwise a value like `x’; …` could close the literal and inject code.
/// Ordinary values pass through byte for byte.
pub fn powershell_quote(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for c in value.chars() {
        escaped.push(c);
        if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
            escaped.push(c);
        }
    }
    format!("'{escaped}'")
}

/// Replace every occurrence of the given `(pattern, replacement)` pairs in
/// `text`, matching **only on the original text**: all match spans are
/// collected first (including self-overlapping occurrences), overlapping
/// spans are merged into one, and the result is built in one pass. A merged
/// span takes the placeholder of the longest contributing match (ties by
/// earlier start, then by placeholder text — deterministic). Any text
/// touched by a secret match is masked as a whole, so a second value
/// overlapping the first cannot leave a fragment of itself visible.
/// Inserted replacements are never re-scanned. Empty patterns are skipped.
pub fn mask_spans(text: &str, replacements: &[(String, String)]) -> String {
    let merged = merged_spans(text, replacements);
    if merged.is_empty() {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    for (start, end, _, replacement) in merged {
        out.push_str(&text[cursor..start]);
        out.push_str(replacement);
        cursor = end;
    }
    out.push_str(&text[cursor..]);
    out
}

/// Merged byte spans of all pattern occurrences in `text` — the same
/// collection (including self-overlapping occurrences) and overlap merging
/// as [`mask_spans`], without building the masked text. The replacement
/// strings do not affect the spans; pass the same pairs as to `mask_spans`.
/// Live-output masking uses this to keep a holdback boundary from splitting
/// a complete match.
pub fn match_spans(text: &str, replacements: &[(String, String)]) -> Vec<(usize, usize)> {
    merged_spans(text, replacements)
        .into_iter()
        .map(|(start, end, _, _)| (start, end))
        .collect()
}

/// Collect every pattern occurrence (including self-overlapping ones),
/// sort by start and merge overlapping spans. A merged span keeps the
/// placeholder of the longest contributing match (ties: earlier start,
/// then placeholder text — deterministic).
fn merged_spans<'a>(
    text: &str,
    replacements: &'a [(String, String)],
) -> Vec<(usize, usize, usize, &'a str)> {
    // (start, end, pattern length, replacement)
    let mut spans: Vec<(usize, usize, usize, &str)> = Vec::new();
    for (pattern, replacement) in replacements {
        if pattern.is_empty() {
            continue;
        }
        let mut from = 0;
        while from < text.len() {
            let Some(pos) = text[from..].find(pattern.as_str()) else {
                break;
            };
            let start = from + pos;
            spans.push((start, start + pattern.len(), pattern.len(), replacement.as_str()));
            // Advance by one character, not by the match length, so
            // self-overlapping occurrences (`abab` in `ababab`) are found.
            from = start + 1;
            while from < text.len() && !text.is_char_boundary(from) {
                from += 1;
            }
        }
    }
    spans.sort_unstable_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.3.cmp(b.3))
    });
    let mut merged: Vec<(usize, usize, usize, &str)> = Vec::new();
    for span in spans {
        if let Some(last) = merged.last_mut() {
            if span.0 < last.1 {
                last.1 = last.1.max(span.1);
                if span.2 > last.2 {
                    last.2 = span.2;
                    last.3 = span.3;
                }
                continue;
            }
        }
        merged.push(span);
    }
    merged
}

/// Secrets from `provider` whose names `command` mentions as whole words,
/// as `(name without $, value)` pairs, longest name first.
///
/// Only `$`-prefixed names (the command-secret form, e.g. `$FILAR_SECRET_1`)
/// with a non-empty value are returned — an API key stored without the `$`
/// prefix is never injected into a command. Shared by the wrapper and by
/// local background-job spawning, which injects the same pairs as the
/// child's environment.
pub fn referenced_secrets(
    command: &str,
    provider: &dyn SecretProvider,
) -> Vec<(String, String)> {
    referenced_secrets_for_syntax(command, provider, ShellSyntax::Posix)
}

/// Like [`referenced_secrets`], but detection follows the target shell's
/// case rules: PowerShell matches secret names case-insensitively (its
/// variables are case-insensitive), POSIX matches exactly.
pub fn referenced_secrets_for_syntax(
    command: &str,
    provider: &dyn SecretProvider,
    syntax: ShellSyntax,
) -> Vec<(String, String)> {
    let ignore_case = matches!(syntax, ShellSyntax::PowerShell);
    let mut names: Vec<String> = provider
        .secret_names()
        .into_iter()
        .filter(|n| n.starts_with('$'))
        .collect();
    // Deterministic order across providers (longest name first, ties by
    // name) so the prelude and the `unset` list are stable. Output masking
    // resolves overlaps on the original text and does not rely on order.
    names.sort_unstable_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    let mut out = Vec::new();
    for name in names {
        let bare = &name[1..];
        if !is_referenced(command, bare, ignore_case) {
            continue;
        }
        if let Ok(value) = provider.get(&name) {
            if !value.is_empty() {
                out.push((bare.to_string(), value));
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// SecretSubstitutingExecutor
// ---------------------------------------------------------------------------

/// [`CommandExecutor`] wrapper that exposes `$FILAR_SECRET_N` placeholders
/// as real shell variables and sanitises output via a [`SecretProvider`].
///
/// **Variable injection (#749):** before passing the command to the inner
/// executor, every referenced secret is set as a real variable with safe
/// quoting and exported for the duration of the command, then unset — the
/// command's own exit code is preserved for the marker protocol. The value
/// is never spliced into the command text, so the shell cannot re-parse it
/// as code.
///
/// **Sanitisation:** after execution, any occurrence of a secret value in
/// stdout/stderr (or an error message) is replaced back with its placeholder
/// name, so the LLM never sees the real secret.
pub struct SecretSubstitutingExecutor {
    inner: Arc<dyn CommandExecutor>,
    provider: Arc<dyn SecretProvider>,
    syntax: ShellSyntax,
}

impl SecretSubstitutingExecutor {
    /// Create a new `SecretSubstitutingExecutor` wrapping `inner` with the
    /// given secret `provider`. The target shell syntax defaults to
    /// [`ShellSyntax::Posix`]; use [`with_syntax`](Self::with_syntax) for a
    /// Windows local (PowerShell) target.
    pub fn new(inner: Arc<dyn CommandExecutor>, provider: Arc<dyn SecretProvider>) -> Self {
        Self {
            inner,
            provider,
            syntax: ShellSyntax::Posix,
        }
    }

    /// Set the shell syntax of the wrapped target.
    pub fn with_syntax(mut self, syntax: ShellSyntax) -> Self {
        self.syntax = syntax;
        self
    }

    /// Build the command the inner executor receives: the secret prelude,
    /// the original command verbatim, and (POSIX) the cleanup suffix that
    /// unsets the variables while restoring the command's exit code.
    fn wrap_command(&self, command: &str, used: &[(String, String)]) -> String {
        if used.is_empty() {
            return command.to_string();
        }
        match self.syntax {
            ShellSyntax::Posix => {
                let prelude = used
                    .iter()
                    .map(|(n, v)| format!("{n}={}; export {n}", posix_quote(v)))
                    .collect::<Vec<_>>()
                    .join("; ");
                let names = used
                    .iter()
                    .map(|(n, _)| n.as_str())
                    .collect::<Vec<_>>()
                    .join(" ");
                // `unset` resets `$?`, so the command's code is saved first
                // and restored by a final subshell exit — the marker printf
                // in `shell_protocol::command_payload` then reads the
                // command's own code. The helper variable itself is removed
                // by the payload right after the marker.
                format!(
                    "{prelude}\n{command}\n{SECRET_RC_VAR}=$?; unset {names}; (exit \"${SECRET_RC_VAR}\")"
                )
            }
            ShellSyntax::PowerShell => {
                // A PowerShell variable for `$NAME` and an environment
                // variable for `$env:NAME` / child processes. Each local
                // command runs in a fresh process, so nothing persists.
                let prelude = used
                    .iter()
                    .map(|(n, v)| {
                        let q = powershell_quote(v);
                        format!("${n} = {q}; $env:{n} = {q}")
                    })
                    .collect::<Vec<_>>()
                    .join("; ");
                format!("{prelude}\n{command}")
            }
        }
    }

    /// Mask every secret value (and the quoted form the prelude used) to
    /// its display marker `‹secret NAME›` (#750) — never to the `$NAME`
    /// placeholder itself, so a masked value cannot be mistaken for an
    /// unsubstituted literal. All patterns are matched on the original
    /// text in one pass ([`mask_spans`]): the quoted form of a value starts
    /// earlier and is longer than the raw value, so it wins where both
    /// match, and overlapping values cannot corrupt each other's matches.
    /// Both the raw and the quoted form of every value captured **before**
    /// execution are included: if the provider rotates a secret while the
    /// command runs, the value actually sent to the shell stays masked.
    fn mask(&self, text: &str, used: &[(String, String)]) -> String {
        let mut replacements: Vec<(String, String)> = Vec::new();
        for (n, v) in used {
            let quoted = match self.syntax {
                ShellSyntax::Posix => posix_quote(v),
                ShellSyntax::PowerShell => powershell_quote(v),
            };
            let marker = filar_core::secret_marker(n);
            replacements.push((quoted, marker.clone()));
            replacements.push((v.clone(), marker));
        }
        for name in self.provider.secret_names() {
            if !name.starts_with('$') {
                continue;
            }
            if let Ok(value) = self.provider.get(&name) {
                if !value.is_empty() {
                    replacements.push((value, filar_core::secret_marker(&name)));
                }
            }
        }
        mask_spans(text, &replacements)
    }
}

#[async_trait::async_trait]
impl CommandExecutor for SecretSubstitutingExecutor {
    async fn run(&self, command: &str) -> Result<crate::CommandResult> {
        // A masked-secret marker copied from earlier output is display
        // text, not the value: running it would write the marker itself
        // into the target. Reject with an explanation for the model (#750).
        if filar_core::contains_secret_marker(command) {
            return Err(CoreError::Other(
                "command contains a masked-secret marker (‹secret …›): it is a \
                 display placeholder for a hidden value, not the value itself. \
                 Do not copy it into commands or files — reference the secret \
                 by its $FILAR_SECRET_N variable instead."
                    .to_string(),
            ));
        }
        let used = referenced_secrets_for_syntax(command, self.provider.as_ref(), self.syntax);
        let actual_command = self.wrap_command(command, &used);

        // Capture the result so we can sanitise the error path too —
        // error messages may embed the wrapped command with real secrets.
        let run_result = self.inner.run(&actual_command).await;
        let mut result = match run_result {
            Ok(r) => r,
            Err(e) => {
                let msg = self.mask(&e.to_string(), &used);
                // Preserve the error's classification through sanitisation —
                // `ConnectionLost` must survive so the transport's reconnect
                // logic (and `is_connection_lost`) still recognises it.
                return Err(match e {
                    CoreError::ConnectionLost(_) => CoreError::ConnectionLost(msg),
                    _ => CoreError::Other(msg),
                });
            }
        };

        // Sanitise output — replace any secret value with its placeholder.
        result.stdout = self.mask(&result.stdout, &used);
        result.stderr = self.mask(&result.stderr, &used);

        Ok(result)
    }

    async fn cancel(&self) -> Result<()> {
        self.inner.cancel().await
    }

    async fn set_cwd(&self, path: &str) -> Result<()> {
        self.inner.set_cwd(path).await
    }

    async fn current_cwd(&self) -> Option<String> {
        self.inner.current_cwd().await
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use filar_core::{EnvSecretProvider, StaticSecretProvider};
    use std::sync::Mutex;

    /// A simple mock executor that records the last command and returns a
    /// canned result.
    struct MockExecutor {
        last_command: Mutex<String>,
        stdout: String,
        stderr: String,
    }

    impl MockExecutor {
        fn new(stdout: &str) -> Self {
            Self {
                last_command: Mutex::new(String::new()),
                stdout: stdout.to_string(),
                stderr: String::new(),
            }
        }
    }

    #[async_trait::async_trait]
    impl CommandExecutor for MockExecutor {
        async fn run(&self, command: &str) -> Result<crate::CommandResult> {
            *self.last_command.lock().unwrap() = command.to_string();
            Ok(crate::CommandResult {
                stdout: self.stdout.clone(),
                stderr: self.stderr.clone(),
                exit_code: Some(0),
                duration: std::time::Duration::from_millis(1),
                cwd: None,
            })
        }
        async fn cancel(&self) -> Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn substitution_with_static_provider() {
        let provider = Arc::new(StaticSecretProvider::new());
        provider.insert("$FILAR_SECRET_1", "s3cr3t-p@ss");
        let provider_trait: Arc<dyn SecretProvider> = provider;

        // The mock returns the secret in stdout (simulating e.g.
        // `echo $FILAR_SECRET_1` where the shell already expanded it).
        let mock = Arc::new(MockExecutor::new("user:s3cr3t-p@ss"));
        let exec = SecretSubstitutingExecutor::new(mock.clone(), provider_trait);

        let result = exec.run("echo user:$FILAR_SECRET_1").await.unwrap();

        // The inner executor received the variable prelude, the command
        // verbatim (the shell expands the reference itself) and the cleanup.
        let executed = mock.last_command.lock().unwrap().clone();
        assert!(
            executed.starts_with("FILAR_SECRET_1='s3cr3t-p@ss'; export FILAR_SECRET_1\n"),
            "prelude missing: {executed}"
        );
        assert!(executed.contains("echo user:$FILAR_SECRET_1\n"), "{executed}");
        assert!(
            executed.ends_with("__FILAR_rc=$?; unset FILAR_SECRET_1; (exit \"$__FILAR_rc\")"),
            "cleanup suffix missing: {executed}"
        );

        // The output is sanitised — the actual secret is replaced with the
        // display marker, distinct from the placeholder literal (#750).
        assert_eq!(result.stdout, "user:‹secret FILAR_SECRET_1›");
    }

    #[tokio::test]
    async fn sanitisation_masks_secret_in_stderr() {
        let static_provider = StaticSecretProvider::new();
        static_provider.insert("$FILAR_SECRET_1", "my-secret");
        let provider: Arc<dyn SecretProvider> = Arc::new(static_provider);

        let mut mock = MockExecutor::new("");
        mock.stderr = "error: auth failed for my-secret".into();
        let mock = Arc::new(mock);

        let exec = SecretSubstitutingExecutor::new(mock, provider);
        let result = exec.run("some-cmd").await.unwrap();

        assert_eq!(result.stderr, "error: auth failed for ‹secret FILAR_SECRET_1›");
    }

    #[tokio::test]
    async fn no_secrets_passes_command_through() {
        let provider: Arc<dyn SecretProvider> = Arc::new(StaticSecretProvider::new());
        let mock = Arc::new(MockExecutor::new("hello"));
        let exec = SecretSubstitutingExecutor::new(mock.clone(), provider);

        let result = exec.run("echo hello").await.unwrap();

        assert_eq!(*mock.last_command.lock().unwrap(), "echo hello");
        assert_eq!(result.stdout, "hello");
    }

    #[tokio::test]
    async fn unreferenced_secret_is_not_set() {
        // A secret the command never mentions must not be injected (#749):
        // only referenced names are set.
        let provider = Arc::new(StaticSecretProvider::new());
        provider.insert("$FILAR_SECRET_1", "unused");
        let provider_trait: Arc<dyn SecretProvider> = provider;
        let mock = Arc::new(MockExecutor::new("ok"));
        let exec = SecretSubstitutingExecutor::new(mock.clone(), provider_trait);

        exec.run("echo hello").await.unwrap();
        assert_eq!(*mock.last_command.lock().unwrap(), "echo hello");
    }

    #[tokio::test]
    async fn dynamic_secret_insertion_visible_to_executor() {
        let provider = Arc::new(StaticSecretProvider::new());
        let provider_trait: Arc<dyn SecretProvider> = provider.clone();

        let mock = Arc::new(MockExecutor::new("pw=mypassword"));
        let exec = SecretSubstitutingExecutor::new(mock.clone(), provider_trait);

        // Insert a secret AFTER creating the executor — it should be visible
        // because StaticSecretProvider uses shared interior mutability.
        provider.insert("$FILAR_SECRET_2", "mypassword");

        let result = exec.run("echo pw=$FILAR_SECRET_2").await.unwrap();

        let executed = mock.last_command.lock().unwrap().clone();
        assert!(executed.contains("FILAR_SECRET_2='mypassword'; export FILAR_SECRET_2"));
        assert_eq!(result.stdout, "pw=‹secret FILAR_SECRET_2›");
    }

    #[tokio::test]
    async fn multiple_secrets_substituted_and_sanitised() {
        let provider = Arc::new(StaticSecretProvider::new());
        provider.insert("$FILAR_SECRET_1", "alice");
        provider.insert("$FILAR_SECRET_2", "bob");
        let provider_trait: Arc<dyn SecretProvider> = provider;

        let mock = Arc::new(MockExecutor::new("alice and bob are here"));
        let exec = SecretSubstitutingExecutor::new(mock.clone(), provider_trait);

        let result = exec
            .run("echo $FILAR_SECRET_1 and $FILAR_SECRET_2")
            .await
            .unwrap();

        let executed = mock.last_command.lock().unwrap().clone();
        assert!(executed.contains("FILAR_SECRET_1='alice'; export FILAR_SECRET_1"));
        assert!(executed.contains("FILAR_SECRET_2='bob'; export FILAR_SECRET_2"));
        assert!(executed.contains("unset FILAR_SECRET_1 FILAR_SECRET_2"));
        assert_eq!(result.stdout, "‹secret FILAR_SECRET_1› and ‹secret FILAR_SECRET_2› are here");
    }

    /// A provider that rotates its value after the first read: the first
    /// `get` (reference resolution, before the command runs) returns the
    /// old value, every later one (output masking) the new value.
    struct RotatingProvider {
        read: std::sync::atomic::AtomicBool,
    }

    impl SecretProvider for RotatingProvider {
        fn get(&self, _name: &str) -> Result<String> {
            if self.read.swap(true, std::sync::atomic::Ordering::AcqRel) {
                Ok("new-value".to_string())
            } else {
                Ok("old-value".to_string())
            }
        }
        fn secret_names(&self) -> Vec<String> {
            vec!["$FILAR_SECRET_1".to_string()]
        }
    }

    #[tokio::test]
    async fn value_captured_before_run_stays_masked_after_rotation() {
        // The provider rotates while the command runs: masking must still
        // cover the raw value actually sent to the shell, not only the
        // provider's current one (#749 review).
        let provider: Arc<dyn SecretProvider> = Arc::new(RotatingProvider {
            read: std::sync::atomic::AtomicBool::new(false),
        });
        let mock = Arc::new(MockExecutor::new("leak: old-value"));
        let exec = SecretSubstitutingExecutor::new(mock, provider);
        let result = exec
            .run("printf '%s' \"$FILAR_SECRET_1\"")
            .await
            .unwrap();
        assert_eq!(result.stdout, "leak: ‹secret FILAR_SECRET_1›");
    }

    #[tokio::test]
    async fn masked_value_is_distinct_from_an_unsubstituted_literal() {
        // #750: `cat` of a file holding the real value shows the marker;
        // `echo '$FILAR_SECRET_1'` shows the literal. The two must differ.
        let provider = Arc::new(StaticSecretProvider::new());
        provider.insert("$FILAR_SECRET_1", "s3cr3t");
        let provider_trait: Arc<dyn SecretProvider> = provider;
        let mock = Arc::new(MockExecutor::new("value: s3cr3t literal: $FILAR_SECRET_1"));
        let exec = SecretSubstitutingExecutor::new(mock, provider_trait);
        let result = exec.run("cat f; echo '$FILAR_SECRET_1'").await.unwrap();
        assert_eq!(
            result.stdout,
            "value: ‹secret FILAR_SECRET_1› literal: $FILAR_SECRET_1"
        );
    }

    #[tokio::test]
    async fn command_with_a_marker_is_rejected_before_execution() {
        // #750: the model copied the marker from earlier output into a
        // command — it must not run, and the error must explain why.
        let provider = Arc::new(StaticSecretProvider::new());
        provider.insert("$FILAR_SECRET_1", "s3cr3t");
        let provider_trait: Arc<dyn SecretProvider> = provider;
        let mock = Arc::new(MockExecutor::new(""));
        let exec = SecretSubstitutingExecutor::new(mock.clone(), provider_trait);
        let err = exec
            .run("printf '%s' '‹secret FILAR_SECRET_1›' > f")
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("masked-secret marker"), "{msg}");
        assert!(msg.contains("$FILAR_SECRET_N"), "explains the way out: {msg}");
        assert!(
            mock.last_command.lock().unwrap().is_empty(),
            "the inner executor must not see the command"
        );
    }

    /// A mock executor that always returns an error containing the
    /// command it received (simulating a shell error that embeds the
    /// command line).
    struct FailingMockExecutor {
        last_command: Mutex<String>,
    }

    #[async_trait::async_trait]
    impl CommandExecutor for FailingMockExecutor {
        async fn run(&self, command: &str) -> Result<crate::CommandResult> {
            *self.last_command.lock().unwrap() = command.to_string();
            Err(filar_core::CoreError::Other(format!(
                "command failed: {command}"
            )))
        }
        async fn cancel(&self) -> Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn error_path_is_sanitised() {
        let provider = Arc::new(StaticSecretProvider::new());
        provider.insert("$FILAR_SECRET_1", "s3cr3t");
        let provider_trait: Arc<dyn SecretProvider> = provider;

        let mock = Arc::new(FailingMockExecutor {
            last_command: Mutex::new(String::new()),
        });
        let exec = SecretSubstitutingExecutor::new(mock, provider_trait);

        let result = exec.run("echo $FILAR_SECRET_1").await;

        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert!(
            !err_msg.contains("s3cr3t"),
            "secret leaked in error: {err_msg}"
        );
        assert!(
            err_msg.contains("‹secret FILAR_SECRET_1›"),
            "marker missing in error: {err_msg}"
        );
    }

    #[tokio::test]
    async fn error_path_masks_quoted_form_of_exotic_value() {
        // A value with `'` is escaped in the prelude (`x'\''y`); an error
        // embedding the wrapped command must not leak either spelling.
        let provider = Arc::new(StaticSecretProvider::new());
        provider.insert("$FILAR_SECRET_1", "x'y");
        let provider_trait: Arc<dyn SecretProvider> = provider;
        let mock = Arc::new(FailingMockExecutor {
            last_command: Mutex::new(String::new()),
        });
        let exec = SecretSubstitutingExecutor::new(mock, provider_trait);

        let err = exec.run("echo \"$FILAR_SECRET_1\"").await.unwrap_err();
        let msg = err.to_string();
        assert!(!msg.contains("x'y"), "raw value leaked: {msg}");
        assert!(!msg.contains("x'\\''y"), "escaped value leaked: {msg}");
        assert!(msg.contains("‹secret FILAR_SECRET_1›"), "{msg}");
    }

    #[tokio::test]
    async fn substring_collision_with_10_plus_secrets() {
        let provider = Arc::new(StaticSecretProvider::new());
        provider.insert("$FILAR_SECRET_1", "one");
        provider.insert("$FILAR_SECRET_10", "ten");
        let provider_trait: Arc<dyn SecretProvider> = provider;

        let mock = Arc::new(MockExecutor::new("one and ten"));
        let exec = SecretSubstitutingExecutor::new(mock.clone(), provider_trait);

        let result = exec
            .run("echo $FILAR_SECRET_1 and $FILAR_SECRET_10")
            .await
            .unwrap();

        let executed = mock.last_command.lock().unwrap().clone();
        assert!(executed.contains("FILAR_SECRET_1='one'"));
        assert!(executed.contains("FILAR_SECRET_10='ten'"));
        assert_eq!(result.stdout, "‹secret FILAR_SECRET_1› and ‹secret FILAR_SECRET_10›");
    }

    #[tokio::test]
    async fn api_key_not_substituted() {
        let provider = Arc::new(StaticSecretProvider::new());
        provider.insert("GLM_API_KEY", "sk-1234567890");
        provider.insert("$FILAR_SECRET_1", "runtime-secret");
        let provider_trait: Arc<dyn SecretProvider> = provider;

        let mock = Arc::new(MockExecutor::new(""));
        let exec = SecretSubstitutingExecutor::new(mock.clone(), provider_trait);

        let _ = exec.run("echo GLM_API_KEY").await.unwrap();

        // GLM_API_KEY is NOT injected because it lacks the $ prefix.
        assert_eq!(*mock.last_command.lock().unwrap(), "echo GLM_API_KEY");
    }

    #[tokio::test]
    async fn substitution_with_env_provider() {
        std::env::set_var("FILAR_SECRET_TESTENV", "env-pw-42");
        let provider: Arc<dyn SecretProvider> = Arc::new(EnvSecretProvider::new());

        let mock = Arc::new(MockExecutor::new("auth=env-pw-42"));
        let exec = SecretSubstitutingExecutor::new(mock.clone(), provider);

        let result = exec
            .run("echo auth=$FILAR_SECRET_TESTENV")
            .await
            .unwrap();

        let executed = mock.last_command.lock().unwrap().clone();
        assert!(executed.contains("FILAR_SECRET_TESTENV='env-pw-42'; export FILAR_SECRET_TESTENV"));
        assert_eq!(result.stdout, "auth=‹secret FILAR_SECRET_TESTENV›");

        std::env::remove_var("FILAR_SECRET_TESTENV");
    }

    // ── Reference detection ──────────────────────────────────────────────

    #[test]
    fn detection_forms_and_boundaries() {
        assert!(is_referenced("echo $FILAR_SECRET_1", "FILAR_SECRET_1", false));
        assert!(is_referenced("echo ${FILAR_SECRET_1}", "FILAR_SECRET_1", false));
        assert!(is_referenced("echo ${#FILAR_SECRET_1}", "FILAR_SECRET_1", false));
        assert!(is_referenced("echo \"${FILAR_SECRET_1:-x}\"", "FILAR_SECRET_1", false));
        // A bare name inside a quoted program body counts too — the
        // `os.environ` acceptance criterion of #749.
        assert!(is_referenced(
            "python3 -c 'import os; print(os.environ[\"FILAR_SECRET_1\"])'",
            "FILAR_SECRET_1",
            false
        ));
        // A single-quoted reference sets the variable as well; the shell
        // keeps the quoted text literal, so nothing expands there.
        assert!(is_referenced("echo '$FILAR_SECRET_1'", "FILAR_SECRET_1", false));
        assert!(is_referenced("echo '${#FILAR_SECRET_1}'", "FILAR_SECRET_1", false));
        // A longer identifier is not a reference to the shorter name,
        // on either side.
        assert!(!is_referenced("echo $FILAR_SECRET_10", "FILAR_SECRET_1", false));
        assert!(!is_referenced("echo $FILAR_SECRET_1X", "FILAR_SECRET_1", false));
        assert!(!is_referenced("echo XFILAR_SECRET_1", "FILAR_SECRET_1", false));
        assert!(!is_referenced("echo FILAR_SECRET_10", "FILAR_SECRET_1", false));
        // Double quotes expand.
        assert!(is_referenced("echo \"$FILAR_SECRET_1\"", "FILAR_SECRET_1", false));
        // POSIX names are case-sensitive.
        assert!(!is_referenced("echo $filar_secret_1", "FILAR_SECRET_1", false));
    }

    #[test]
    fn detection_powershell_forms() {
        assert!(is_referenced("Write-Output $FILAR_SECRET_1", "FILAR_SECRET_1", true));
        assert!(is_referenced("Write-Output $env:FILAR_SECRET_1", "FILAR_SECRET_1", true));
        assert!(is_referenced("Write-Output ${env:FILAR_SECRET_1}", "FILAR_SECRET_1", true));
        assert!(is_referenced("Write-Output ${FILAR_SECRET_1}", "FILAR_SECRET_1", true));
        assert!(is_referenced("Write-Output '$FILAR_SECRET_1'", "FILAR_SECRET_1", true));
        assert!(!is_referenced("Write-Output $FILAR_SECRET_10", "FILAR_SECRET_1", true));
        // PowerShell variables are case-insensitive: a lower-case spelling
        // references the same secret, with the same word boundaries.
        assert!(is_referenced("Write-Output $filar_secret_1", "FILAR_SECRET_1", true));
        assert!(is_referenced("Write-Output $env:Filar_Secret_1", "FILAR_SECRET_1", true));
        assert!(!is_referenced("Write-Output $filar_secret_10", "FILAR_SECRET_1", true));
    }

    #[test]
    fn detection_follows_the_target_shell_case_rules() {
        let provider = StaticSecretProvider::new();
        provider.insert("$FILAR_SECRET_1", "v");
        let ps = referenced_secrets_for_syntax(
            "Write-Output $filar_secret_1",
            &provider,
            ShellSyntax::PowerShell,
        );
        assert_eq!(ps, vec![("FILAR_SECRET_1".to_string(), "v".to_string())]);
        let posix =
            referenced_secrets_for_syntax("echo $filar_secret_1", &provider, ShellSyntax::Posix);
        assert!(posix.is_empty());
    }

    #[test]
    fn quoting_is_byte_safe() {
        assert_eq!(posix_quote("p(**^\"x"), "'p(**^\"x'");
        assert_eq!(posix_quote("x'y"), "'x'\\''y'");
        assert_eq!(powershell_quote("x'y"), "'x''y'");
        assert_eq!(powershell_quote("a\"b"), "'a\"b'");
    }

    #[test]
    fn powershell_quote_doubles_smart_apostrophes() {
        // Windows PowerShell 5.1 treats ‘ ’ ‚ ‛ as single-quote delimiters:
        // each must be doubled so the value cannot close the literal.
        assert_eq!(powershell_quote("x\u{2019}y"), "'x\u{2019}\u{2019}y'");
        assert_eq!(powershell_quote("x\u{2018}y"), "'x\u{2018}\u{2018}y'");
        assert_eq!(powershell_quote("x\u{201A}y"), "'x\u{201A}\u{201A}y'");
        assert_eq!(powershell_quote("x\u{201B}y"), "'x\u{201B}\u{201B}y'");
        // An injection attempt through a smart apostrophe stays inside the
        // literal; ordinary values are untouched byte for byte.
        assert_eq!(
            powershell_quote("x\u{2019}; Write-Output INJECTED; #"),
            "'x\u{2019}\u{2019}; Write-Output INJECTED; #'"
        );
        assert_eq!(powershell_quote("plain-value"), "'plain-value'");
    }

    #[tokio::test]
    async fn overlapping_values_are_masked_on_the_original_text() {
        // FILAR_SECRET_10's value is a prefix of FILAR_SECRET_1's value:
        // masking the shorter one first must not corrupt the longer match.
        let provider = Arc::new(StaticSecretProvider::new());
        provider.insert("$FILAR_SECRET_10", "prefix");
        provider.insert("$FILAR_SECRET_1", "prefix-credential");
        let provider_trait: Arc<dyn SecretProvider> = provider;
        let mock = Arc::new(MockExecutor::new("prefix-credential and prefix"));
        let exec = SecretSubstitutingExecutor::new(mock, provider_trait);

        let result = exec
            .run("echo $FILAR_SECRET_1 $FILAR_SECRET_10")
            .await
            .unwrap();
        assert_eq!(result.stdout, "‹secret FILAR_SECRET_1› and ‹secret FILAR_SECRET_10›");
    }

    #[test]
    fn mask_spans_never_rescans_inserted_placeholders() {
        // One secret's value equals another secret's placeholder text: the
        // inserted placeholder must not be masked a second time.
        let replacements = vec![
            ("abc".to_string(), "$FILAR_SECRET_1".to_string()),
            ("$FILAR_SECRET_1".to_string(), "$FILAR_SECRET_2".to_string()),
        ];
        assert_eq!(mask_spans("abc", &replacements), "$FILAR_SECRET_1");
        assert_eq!(
            mask_spans("$FILAR_SECRET_1", &replacements),
            "$FILAR_SECRET_2"
        );
        assert_eq!(mask_spans("nothing here", &replacements), "nothing here");
        assert_eq!(mask_spans("abc", &[]), "abc");
    }

    #[test]
    fn mask_spans_merges_overlapping_matches() {
        // A match starting inside an earlier one must not leave its tail
        // visible: the merged span is masked whole with the longer match's
        // placeholder.
        let replacements = vec![
            ("abc".to_string(), "$A".to_string()),
            ("bcdef".to_string(), "$B".to_string()),
        ];
        assert_eq!(mask_spans("abcdef", &replacements), "$B");
        // Self-overlapping occurrences are found and merged too.
        let self_overlap = vec![("abab".to_string(), "$A".to_string())];
        assert_eq!(mask_spans("ababab", &self_overlap), "$A");
        assert_eq!(mask_spans("abab", &self_overlap), "$A");
        // A chain of equal-length overlaps resolves deterministically.
        let chain = vec![
            ("abc".to_string(), "$A".to_string()),
            ("bcd".to_string(), "$B".to_string()),
            ("cde".to_string(), "$C".to_string()),
        ];
        assert_eq!(mask_spans("abcde", &chain), "$A");
        // Adjacent (non-overlapping) matches stay separate.
        assert_eq!(mask_spans("abcabc", &[("abc".to_string(), "$A".to_string())]), "$A$A");
    }

    // ── PowerShell syntax ────────────────────────────────────────────────

    #[tokio::test]
    async fn powershell_syntax_sets_variable_and_env() {
        let provider = Arc::new(StaticSecretProvider::new());
        provider.insert("$FILAR_SECRET_1", "p@ss");
        let provider_trait: Arc<dyn SecretProvider> = provider;
        let mock = Arc::new(MockExecutor::new("p@ss"));
        let exec = SecretSubstitutingExecutor::new(mock.clone(), provider_trait)
            .with_syntax(ShellSyntax::PowerShell);

        let result = exec.run("Write-Output $FILAR_SECRET_1").await.unwrap();

        let executed = mock.last_command.lock().unwrap().clone();
        assert!(
            executed.starts_with("$FILAR_SECRET_1 = 'p@ss'; $env:FILAR_SECRET_1 = 'p@ss'\n"),
            "prelude missing: {executed}"
        );
        assert!(executed.contains("Write-Output $FILAR_SECRET_1"));
        // No POSIX cleanup suffix in PowerShell mode.
        assert!(!executed.contains("unset"));
        assert_eq!(result.stdout, "‹secret FILAR_SECRET_1›");
    }

    // ── #364: heredoc commands and the real local executor path ────────

    #[tokio::test]
    async fn heredoc_multiline_command_substitution() {
        let provider = Arc::new(StaticSecretProvider::new());
        provider.insert("$FILAR_SECRET_2", "hunter2");
        let provider_trait: Arc<dyn SecretProvider> = provider;

        let mock = Arc::new(MockExecutor::new(""));
        let exec = SecretSubstitutingExecutor::new(mock.clone(), provider_trait);

        // Command shape from #364: secret pipe + `sudo -S` + quoted heredoc.
        let cmd = "printf '%s\n' \"$FILAR_SECRET_2\" | sudo -S tee /tmp/f >/dev/null <<'EOF'\nline1\nline2\nEOF\necho done";
        exec.run(cmd).await.unwrap();

        let executed = mock.last_command.lock().unwrap().clone();
        assert!(
            executed.contains("FILAR_SECRET_2='hunter2'; export FILAR_SECRET_2"),
            "prelude missing: {executed}"
        );
        // The command itself survives verbatim — the shell expands the
        // double-quoted reference; the quoted heredoc body stays literal.
        assert!(executed.contains("printf '%s\n' \"$FILAR_SECRET_2\" | sudo -S tee"));
        assert!(executed.contains("<<'EOF'\nline1\nline2\nEOF"));
    }

    #[cfg(all(unix, feature = "local"))]
    #[tokio::test]
    async fn real_local_executor_substitutes_secret_via_pipeline() {
        // #364 DoD: substitution through the real local `sh -c` executor.
        let provider = Arc::new(StaticSecretProvider::new());
        provider.insert("$FILAR_SECRET_1", "p@ss-w0rd-364");
        let provider_trait: Arc<dyn SecretProvider> = provider;

        let local = Arc::new(crate::LocalExecutor::new().await.unwrap());
        let exec = SecretSubstitutingExecutor::new(local, provider_trait);

        let result = exec
            .run("printf '%s\n' \"$FILAR_SECRET_1\" | cat")
            .await
            .unwrap();

        assert_eq!(result.exit_code, Some(0));
        // The shell received the real secret and printed it; sanitisation
        // masked it to the display marker for the LLM.
        assert_eq!(result.stdout.trim(), "‹secret FILAR_SECRET_1›");
        assert!(!result.stdout.contains("p@ss-w0rd-364"));
    }

    #[cfg(all(unix, feature = "local"))]
    #[tokio::test]
    async fn real_local_executor_quoted_heredoc_keeps_placeholder_literal() {
        // #749: a quoted heredoc body is literal to the shell — the
        // placeholder is NOT expanded there (normal shell semantics).
        let dir = std::env::temp_dir().join(format!("filar-749-qh-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("plist");

        let provider = Arc::new(StaticSecretProvider::new());
        provider.insert("$FILAR_SECRET_2", "secret-in-heredoc");
        let provider_trait: Arc<dyn SecretProvider> = provider;

        let local = Arc::new(crate::LocalExecutor::new().await.unwrap());
        let exec = SecretSubstitutingExecutor::new(local, provider_trait);

        let cmd = format!(
            "cat > {} <<'EOF'\npassword=$FILAR_SECRET_2\nEOF\necho written",
            path.display()
        );
        let result = exec.run(&cmd).await.unwrap();
        assert_eq!(result.exit_code, Some(0));

        let body = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_dir_all(&dir).ok();
        assert!(
            body.contains("password=$FILAR_SECRET_2"),
            "quoted heredoc must stay literal: {body}"
        );
        assert!(!body.contains("secret-in-heredoc"));
    }

    #[cfg(all(unix, feature = "local"))]
    #[tokio::test]
    async fn real_local_executor_unquoted_heredoc_expands_secret() {
        // An unquoted heredoc body IS expanded by the shell (#749).
        let dir = std::env::temp_dir().join(format!("filar-749-uh-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("plist");

        let provider = Arc::new(StaticSecretProvider::new());
        provider.insert("$FILAR_SECRET_2", "secret-in-heredoc");
        let provider_trait: Arc<dyn SecretProvider> = provider;

        let local = Arc::new(crate::LocalExecutor::new().await.unwrap());
        let exec = SecretSubstitutingExecutor::new(local, provider_trait);

        let cmd = format!(
            "cat > {} <<EOF\npassword=$FILAR_SECRET_2\nEOF\necho written",
            path.display()
        );
        let result = exec.run(&cmd).await.unwrap();
        assert_eq!(result.exit_code, Some(0));

        let body = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_dir_all(&dir).ok();
        assert!(
            body.contains("password=secret-in-heredoc"),
            "unquoted heredoc must expand: {body}"
        );
    }

    // ── #749 acceptance criteria on the real local executor ─────────────

    #[cfg(all(unix, feature = "local"))]
    async fn local_exec_with_secret(value: &str) -> SecretSubstitutingExecutor {
        let provider = Arc::new(StaticSecretProvider::new());
        provider.insert("$FILAR_SECRET_1", value);
        let provider_trait: Arc<dyn SecretProvider> = provider;
        let local = Arc::new(crate::LocalExecutor::new().await.unwrap());
        SecretSubstitutingExecutor::new(local, provider_trait)
    }

    #[cfg(all(unix, feature = "local"))]
    #[tokio::test]
    async fn length_form_equals_value_length() {
        let exec = local_exec_with_secret("p@ss-w0rd-364").await; // 13 chars
        let result = exec
            .run("printf '%s' \"${#FILAR_SECRET_1}\"")
            .await
            .unwrap();
        assert_eq!(result.exit_code, Some(0));
        assert_eq!(result.stdout, "13");
    }

    #[cfg(all(unix, feature = "local"))]
    #[tokio::test]
    async fn python_os_environ_sees_the_secret() {
        let exec = local_exec_with_secret("env-visible-42").await;
        // This acceptance test requires a `python3` binary on PATH (present
        // on the CI runner images); state the prerequisite explicitly and
        // skip where it is absent instead of failing on a missing tool.
        let probe = exec.run("command -v python3").await.unwrap();
        if probe.exit_code != Some(0) {
            eprintln!("skipping python_os_environ_sees_the_secret: python3 not on PATH");
            return;
        }
        let result = exec
            .run("python3 -c 'import os; print(os.environ[\"FILAR_SECRET_1\"])'")
            .await
            .unwrap();
        assert_eq!(result.exit_code, Some(0), "stderr: {}", result.stderr);
        // The value reached the child environment; sanitisation masks it.
        assert_eq!(result.stdout.trim(), "‹secret FILAR_SECRET_1›");
        assert!(!result.stdout.contains("env-visible-42"));
    }

    #[cfg(all(unix, feature = "local"))]
    #[tokio::test]
    async fn single_quoted_placeholder_stays_literal() {
        let exec = local_exec_with_secret("do-not-expand").await;
        let result = exec
            .run("printf '%s' '$FILAR_SECRET_1'")
            .await
            .unwrap();
        assert_eq!(result.exit_code, Some(0));
        assert_eq!(result.stdout, "$FILAR_SECRET_1");
    }

    #[cfg(all(unix, feature = "local"))]
    #[tokio::test]
    async fn exotic_values_pass_byte_for_byte_and_execute_nothing() {
        // Each value is written to a file through `"$FILAR_SECRET_1"` and
        // read back raw: byte-for-byte equality proves the shell neither
        // re-parsed nor executed any part of it (#749 injection criterion).
        let dir = std::env::temp_dir().join(format!("filar-749-exotic-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for (i, value) in [
            "a\"b",
            "a`id`b",
            "$(echo pwn)",
            "x'y",
            "p(**^",
            "p(**^\"x",
            "a;touch /tmp/filar-749-pwned",
            "a&b|c>d",
        ]
        .iter()
        .enumerate()
        {
            let path = dir.join(format!("v{i}"));
            let exec = local_exec_with_secret(value).await;
            let cmd = format!("printf '%s' \"$FILAR_SECRET_1\" > {}", path.display());
            let result = exec.run(&cmd).await.unwrap();
            assert_eq!(result.exit_code, Some(0), "value {value:?}: {}", result.stderr);
            let written = std::fs::read(&path).unwrap();
            assert_eq!(written, value.as_bytes(), "value {value:?} was altered");
        }
        std::fs::remove_dir_all(&dir).ok();
        assert!(
            !std::path::Path::new("/tmp/filar-749-pwned").exists(),
            "part of a secret value was executed as code"
        );
    }

    #[cfg(all(unix, feature = "local"))]
    #[tokio::test]
    async fn variable_is_gone_after_the_command() {
        let exec = local_exec_with_secret("transient-749").await;
        let first = exec
            .run("printf '%s' \"$FILAR_SECRET_1\"")
            .await
            .unwrap();
        assert_eq!(first.exit_code, Some(0));
        // A later command probes exactly the injected name, constructed at
        // runtime so the command text never contains the whole word (no new
        // envelope is added). Unrelated FILAR_SECRET_* variables inherited
        // from the environment cannot affect the check.
        let second = exec
            .run("n=\"FILAR_SECRET_\"\"1\"; printenv \"$n\"")
            .await
            .unwrap();
        assert_eq!(second.exit_code, Some(1));
        assert!(second.stdout.trim().is_empty());
    }

    #[cfg(all(unix, feature = "local"))]
    #[tokio::test]
    async fn command_exit_code_is_preserved() {
        let exec = local_exec_with_secret("rc-check").await;
        let result = exec
            .run("printf '%s' \"$FILAR_SECRET_1\" >/dev/null; sh -c 'exit 7'")
            .await
            .unwrap();
        assert_eq!(result.exit_code, Some(7));
        let ok = exec
            .run("printf '%s' \"$FILAR_SECRET_1\" >/dev/null")
            .await
            .unwrap();
        assert_eq!(ok.exit_code, Some(0));
    }

    #[cfg(all(unix, feature = "local"))]
    #[tokio::test]
    async fn cd_still_persists_through_the_wrapper() {
        // The cleanup suffix must not swallow the shell's final directory
        // (the local executor reports it after the command, #493).
        let exec = local_exec_with_secret("cwd-check").await;
        let dir = std::env::temp_dir().join(format!("filar-749-cwd-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let result = exec
            .run(&format!(
                "printf '%s' \"$FILAR_SECRET_1\" >/dev/null; cd '{}'",
                dir.display()
            ))
            .await
            .unwrap();
        assert_eq!(result.exit_code, Some(0));
        assert!(
            result.cwd.as_deref().is_some_and(|c| c.contains("filar-749-cwd")),
            "cwd not reported: {:?}",
            result.cwd
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}