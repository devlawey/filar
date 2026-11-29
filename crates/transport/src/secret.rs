//! `SecretSubstitutingExecutor` — wraps a [`CommandExecutor`] to expose
//! `$FILAR_SECRET_N` as a real shell variable and sanitise output through a
//! [`SecretProvider`].
//!
//! Before executing a command, every secret the command references in an
//! expandable position is set as a real variable in the target shell with
//! safe quoting (`NAME='…'; export NAME` on POSIX, #749). The shell itself
//! then expands `$NAME`, `${NAME}` and `${#NAME}` with normal shell
//! semantics: a single-quoted `'$NAME'` stays literal, and the value is
//! never re-parsed as shell code (no injection through `"`, `` ` ``,
//! `$(…)`). After the command the variables are unset, leaving the
//! command's own exit code for the marker protocol.
//!
//! After execution, any occurrence of a secret value in stdout/stderr (or
//! in an error message) is masked back to its placeholder name, so the LLM
//! never sees the real secret.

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

/// Whether `command` references the secret `bare` (its name without the
/// leading `$`) in a position the shell would expand: outside single quotes
/// and not backslash-escaped (backtick-escaped in PowerShell).
///
/// Recognised forms: `$NAME`, `${NAME}`, `${#NAME}` (POSIX length), and
/// `$env:NAME` / `${env:NAME}` in PowerShell. A name embedded in a longer
/// identifier (`$FILAR_SECRET_10` for `FILAR_SECRET_1`) is not a reference.
///
/// Single-quote state is tracked with a naive toggle, which handles both
/// POSIX `'…'\''…'` and PowerShell `'…''…'` spellings correctly. Heredoc
/// bodies with a quoted delimiter are treated as expandable text: setting a
/// variable the shell will not actually expand is harmless (it is unset
/// right after), and read-only hosts refuse heredocs outright anyway.
fn is_referenced(command: &str, bare: &str, syntax: ShellSyntax) -> bool {
    let b = command.as_bytes();
    let escape: u8 = match syntax {
        ShellSyntax::Posix => b'\\',
        ShellSyntax::PowerShell => b'`',
    };
    let mut in_single = false;
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if in_single {
            if c == b'\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if c == escape {
            // Skip the escaped character. A multi-byte character's
            // continuation bytes never equal an ASCII metacharacter, so
            // landing inside one is harmless.
            i += 2;
            continue;
        }
        if c == b'\'' {
            in_single = true;
            i += 1;
            continue;
        }
        if c == b'$' && reference_at(b, i + 1, bare, syntax) {
            return true;
        }
        i += 1;
    }
    false
}

/// Whether the bytes after a `$` (starting at `start`) spell a reference to
/// the secret `name`.
fn reference_at(b: &[u8], start: usize, name: &str, syntax: ShellSyntax) -> bool {
    let name = name.as_bytes();
    let mut p = start;
    if syntax == ShellSyntax::PowerShell && b[p..].starts_with(b"env:") {
        return name_matches(b, p + 4, name);
    }
    if b.get(p) == Some(&b'{') {
        p += 1;
        if syntax == ShellSyntax::PowerShell && b[p..].starts_with(b"env:") {
            p += 4;
        } else if b.get(p) == Some(&b'#') {
            // `${#NAME}` — the POSIX length form.
            p += 1;
        }
    }
    name_matches(b, p, name)
}

/// Whether `name` appears at `p` and ends on a non-identifier boundary (so
/// `FILAR_SECRET_1` does not match inside `FILAR_SECRET_10`).
fn name_matches(b: &[u8], p: usize, name: &[u8]) -> bool {
    if !b[p..].starts_with(name) {
        return false;
    }
    match b.get(p + name.len()) {
        None => true,
        Some(&c) => !(c.is_ascii_alphanumeric() || c == b'_'),
    }
}

/// POSIX single-quoting: wrap in `'…'`, turning every `'` into `'\''`.
/// The shell takes the content byte for byte — nothing is re-parsed.
fn posix_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// PowerShell single-quoting: wrap in `'…'`, doubling every `'`.
fn powershell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Secrets from `provider` that `command` references in an expandable
/// position, as `(name without $, value)` pairs, longest name first.
///
/// Only `$`-prefixed names (the command-secret form, e.g. `$FILAR_SECRET_1`)
/// with a non-empty value are returned — an API key stored without the `$`
/// prefix is never injected into a command. Shared by the wrapper and by
/// local background-job spawning, which injects the same pairs as the
/// child's environment.
pub fn referenced_secrets(
    command: &str,
    provider: &dyn SecretProvider,
    syntax: ShellSyntax,
) -> Vec<(String, String)> {
    let mut names: Vec<String> = provider
        .secret_names()
        .into_iter()
        .filter(|n| n.starts_with('$'))
        .collect();
    // Longest first so `$FILAR_SECRET_10` is not shadowed by `$FILAR_SECRET_1`
    // during output masking; equal lengths break ties by name so the
    // prelude and the `unset` list are deterministic across providers.
    names.sort_unstable_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    let mut out = Vec::new();
    for name in names {
        let bare = &name[1..];
        if !is_referenced(command, bare, syntax) {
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

    /// Mask every secret value (and the quoted form the prelude used) back
    /// to its placeholder name. The quoted form is masked first: it contains
    /// the raw value plus quoting, and a value with `'` in it differs from
    /// its escaped spelling in the command text.
    fn mask(&self, text: &str, used: &[(String, String)]) -> String {
        let mut t = text.to_string();
        for (n, v) in used {
            let quoted = match self.syntax {
                ShellSyntax::Posix => posix_quote(v),
                ShellSyntax::PowerShell => powershell_quote(v),
            };
            t = t.replace(&quoted, &format!("${n}"));
        }
        let mut names: Vec<String> = self
            .provider
            .secret_names()
            .into_iter()
            .filter(|n| n.starts_with('$'))
            .collect();
        names.sort_unstable_by_key(|n| std::cmp::Reverse(n.len()));
        for name in &names {
            if let Ok(value) = self.provider.get(name) {
                if !value.is_empty() {
                    t = t.replace(&value, name);
                }
            }
        }
        t
    }
}

#[async_trait::async_trait]
impl CommandExecutor for SecretSubstitutingExecutor {
    async fn run(&self, command: &str) -> Result<crate::CommandResult> {
        let used = referenced_secrets(command, self.provider.as_ref(), self.syntax);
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
        // placeholder name.
        assert_eq!(result.stdout, "user:$FILAR_SECRET_1");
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

        assert_eq!(result.stderr, "error: auth failed for $FILAR_SECRET_1");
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
        assert_eq!(result.stdout, "pw=$FILAR_SECRET_2");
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
        assert_eq!(result.stdout, "$FILAR_SECRET_1 and $FILAR_SECRET_2 are here");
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
            err_msg.contains("$FILAR_SECRET_1"),
            "placeholder missing in error: {err_msg}"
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
        assert!(msg.contains("$FILAR_SECRET_1"), "{msg}");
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
        assert_eq!(result.stdout, "$FILAR_SECRET_1 and $FILAR_SECRET_10");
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
        assert_eq!(result.stdout, "auth=$FILAR_SECRET_TESTENV");

        std::env::remove_var("FILAR_SECRET_TESTENV");
    }

    // ── Reference detection ──────────────────────────────────────────────

    #[test]
    fn detection_forms_and_boundaries() {
        let posix = ShellSyntax::Posix;
        assert!(is_referenced("echo $FILAR_SECRET_1", "FILAR_SECRET_1", posix));
        assert!(is_referenced("echo ${FILAR_SECRET_1}", "FILAR_SECRET_1", posix));
        assert!(is_referenced("echo ${#FILAR_SECRET_1}", "FILAR_SECRET_1", posix));
        assert!(is_referenced("echo \"${FILAR_SECRET_1:-x}\"", "FILAR_SECRET_1", posix));
        // A longer identifier is not a reference to the shorter name.
        assert!(!is_referenced("echo $FILAR_SECRET_10", "FILAR_SECRET_1", posix));
        assert!(!is_referenced("echo $FILAR_SECRET_1X", "FILAR_SECRET_1", posix));
        // Single quotes keep the reference literal — no variable is set.
        assert!(!is_referenced("echo '$FILAR_SECRET_1'", "FILAR_SECRET_1", posix));
        assert!(!is_referenced("echo '${#FILAR_SECRET_1}'", "FILAR_SECRET_1", posix));
        // An escaped dollar is literal too.
        assert!(!is_referenced("echo \\$FILAR_SECRET_1", "FILAR_SECRET_1", posix));
        // Double quotes expand.
        assert!(is_referenced("echo \"$FILAR_SECRET_1\"", "FILAR_SECRET_1", posix));
        // An escaped quote outside single quotes (`'a'\'`): the double-quoted
        // reference that follows expands…
        assert!(is_referenced("echo 'a'\\'\"$FILAR_SECRET_1\"", "FILAR_SECRET_1", posix));
        // …but the `'…'\''…'` idiom re-opens single quotes, so the reference
        // inside them stays literal.
        assert!(!is_referenced("echo 'a'\\''$FILAR_SECRET_1'", "FILAR_SECRET_1", posix));
    }

    #[test]
    fn detection_powershell_forms() {
        let ps = ShellSyntax::PowerShell;
        assert!(is_referenced("Write-Output $FILAR_SECRET_1", "FILAR_SECRET_1", ps));
        assert!(is_referenced("Write-Output $env:FILAR_SECRET_1", "FILAR_SECRET_1", ps));
        assert!(is_referenced("Write-Output ${env:FILAR_SECRET_1}", "FILAR_SECRET_1", ps));
        assert!(is_referenced("Write-Output ${FILAR_SECRET_1}", "FILAR_SECRET_1", ps));
        assert!(!is_referenced("Write-Output '$FILAR_SECRET_1'", "FILAR_SECRET_1", ps));
        // PowerShell escapes with a backtick, not a backslash.
        assert!(!is_referenced("Write-Output `$FILAR_SECRET_1", "FILAR_SECRET_1", ps));
        assert!(!is_referenced("Write-Output $FILAR_SECRET_10", "FILAR_SECRET_1", ps));
    }

    #[test]
    fn quoting_is_byte_safe() {
        assert_eq!(posix_quote("p(**^\"x"), "'p(**^\"x'");
        assert_eq!(posix_quote("x'y"), "'x'\\''y'");
        assert_eq!(powershell_quote("x'y"), "'x''y'");
        assert_eq!(powershell_quote("a\"b"), "'a\"b'");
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
        assert_eq!(result.stdout, "$FILAR_SECRET_1");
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
        // masked it back to the placeholder for the LLM.
        assert_eq!(result.stdout.trim(), "$FILAR_SECRET_1");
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
        let result = exec
            .run("python3 -c 'import os; print(os.environ[\"FILAR_SECRET_1\"])'")
            .await
            .unwrap();
        assert_eq!(result.exit_code, Some(0), "stderr: {}", result.stderr);
        // The value reached the child environment; sanitisation masks it.
        assert_eq!(result.stdout.trim(), "$FILAR_SECRET_1");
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
        // A later command that does not reference the secret sees no variable.
        let second = exec.run("printenv FILAR_SECRET_1").await.unwrap();
        assert_eq!(second.exit_code, Some(1));
        assert!(second.stdout.is_empty());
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