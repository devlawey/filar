//! Detect a password typed into the chat before the message is sent (#752).
//!
//! A password written in a chat message reaches the LLM provider, the feed,
//! the session export and the input history. The TUI runs [`detect`] on the
//! message and, on a hit, offers to turn the value into a Ctrl+P secret
//! (`$FILAR_SECRET_N`) before anything is sent.
//!
//! The heuristic is deliberately conservative in the other direction from a
//! classifier: a false positive costs the user one `n`, a miss leaks the
//! password. It looks for a password keyword (ru/en) directly followed — after
//! optional `:`, `=` or a dash — by one whitespace-free token that looks like a
//! password rather than a word: a digit, a symbol, or an uppercase letter past
//! the first character.

/// Keywords that introduce a password, matched case-insensitively as whole
/// words. Shell builtins that share a spelling (`pwd`) are excluded from the
/// token side instead: a path-like token is never a password.
pub const PASSWORD_KEYWORDS: &[&str] = &[
    "пароль",
    "пароля",
    "паролем",
    "паролю",
    "пасс",
    "password",
    "passwd",
    "passphrase",
    "pwd",
    "pass",
];

/// Shortest token that can be taken for a password.
const MIN_LEN: usize = 4;

/// One password found in a message: the byte range of the value in the text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatPassword {
    /// Byte range of the value inside the message.
    pub range: std::ops::Range<usize>,
}

impl ChatPassword {
    /// The value itself.
    pub fn value<'a>(&self, text: &'a str) -> &'a str {
        &text[self.range.clone()]
    }
}

/// Find passwords typed into `text`, in order, non-overlapping.
pub fn detect(text: &str) -> Vec<ChatPassword> {
    let mut found = Vec::new();
    let lower = lowercase_same_offsets(text);
    let haystack = lower.as_str();
    let mut from = 0;
    while from < haystack.len() {
        let Some((kw_end, _)) = next_keyword(haystack, from) else {
            break;
        };
        from = kw_end;
        if let Some(range) = token_after(text, kw_end) {
            from = range.end;
            found.push(ChatPassword { range });
        }
    }
    found
}

/// Lowercase `text` character by character, keeping every byte offset:
/// a character whose lowercase form has a different UTF-8 length (`İ`, some
/// ligatures) stays as is. Keywords are ASCII or Cyrillic, whose case pairs
/// have the same length, so matching stays case-insensitive for them and the
/// ranges found in the lowered text are valid in the original.
fn lowercase_same_offsets(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        let mut lower = c.to_lowercase();
        match (lower.next(), lower.next()) {
            (Some(l), None) if l.len_utf8() == c.len_utf8() => out.push(l),
            _ => out.push(c),
        }
    }
    out
}

/// The next keyword at or after `from` that stands as a whole word: its end
/// offset and the keyword.
fn next_keyword(haystack: &str, from: usize) -> Option<(usize, &'static str)> {
    let mut best: Option<(usize, usize, &'static str)> = None;
    for kw in PASSWORD_KEYWORDS {
        let mut search = from;
        while let Some(pos) = haystack[search..].find(kw) {
            let start = search + pos;
            let end = start + kw.len();
            if is_word_boundary(haystack, start, end) {
                // Earliest start wins; at the same start the longer keyword
                // (`password` over `pass`).
                let better = match best {
                    None => true,
                    Some((s, e, _)) => start < s || (start == s && end > e),
                };
                if better {
                    best = Some((start, end, kw));
                }
                break;
            }
            search = end;
        }
    }
    best.map(|(_, end, kw)| (end, kw))
}

fn is_word_boundary(text: &str, start: usize, end: usize) -> bool {
    let before = text[..start].chars().next_back();
    let after = text[end..].chars().next();
    !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric)
}

/// Connector words allowed between the keyword and the value: "пароль на
/// X", "set the password to X", "the password is X".
const CONNECTORS: &[&str] = &["на", "to", "is", "as"];

/// The password-like token right after a keyword ending at `kw_end`.
fn token_after(text: &str, kw_end: usize) -> Option<std::ops::Range<usize>> {
    let start = value_start(text, kw_end)?;
    if let Some(range) = token_at(text, start) {
        return Some(range);
    }
    // One connector word, then the value.
    let word_len = text[start..]
        .find(char::is_whitespace)
        .unwrap_or(text.len() - start);
    let word = text[start..start + word_len].to_lowercase();
    if CONNECTORS.contains(&word.as_str()) {
        let next = value_start(text, start + word_len)?;
        return token_at(text, next);
    }
    None
}

/// Where the value starts after a keyword (or connector) ending at `end`:
/// spaces, then an optional `:` / `=` / spaced dash, then spaces. `None` when
/// nothing separates them.
fn value_start(text: &str, end: usize) -> Option<usize> {
    let rest = &text[end..];
    let trimmed = rest.trim_start();
    let mut offset = rest.len() - trimmed.len();
    for sep in [":", "=", "-", "—", "–"] {
        if let Some(r) = trimmed.strip_prefix(sep) {
            // A dash must be followed by whitespace to be a separator, so it
            // cannot eat the first character of a value like `-x9Q`.
            if matches!(sep, "-" | "—" | "–") && !r.starts_with(char::is_whitespace) {
                continue;
            }
            offset += sep.len();
            offset += r.len() - r.trim_start().len();
            break;
        }
    }
    (offset > 0 && end + offset < text.len()).then_some(end + offset)
}

/// The password-like value starting at `start`: a quoted string (spaces
/// allowed, quotes excluded) or one whitespace-free token.
fn token_at(text: &str, start: usize) -> Option<std::ops::Range<usize>> {
    let rest = &text[start..];
    for (open, close) in [('"', '"'), ('\'', '\''), ('`', '`'), ('«', '»')] {
        if let Some(inner) = rest.strip_prefix(open) {
            let close_at = inner.find(close)?;
            let range = start + open.len_utf8()..start + open.len_utf8() + close_at;
            return looks_like_password(&text[range.clone()]).then_some(range);
        }
    }
    let len = rest.find(char::is_whitespace).unwrap_or(rest.len());
    if len == 0 {
        return None;
    }
    let end = start + len;
    // A sentence's own full stop, comma or semicolon is not part of the value
    // and cannot by itself make a word look like a password ("вчера,").
    if let Some(stripped) = text[start..end].strip_suffix(['.', ',', ';']) {
        return looks_like_password(stripped).then_some(start..end - 1);
    }
    looks_like_password(&text[start..end]).then_some(start..end)
}

/// Whether a token looks like a password rather than an ordinary word, a
/// path, a flag or an existing secret placeholder.
pub fn looks_like_password(token: &str) -> bool {
    if token.chars().count() < MIN_LEN || token.chars().count() > 128 {
        return false;
    }
    if token.starts_with('/')
        || token.starts_with('~')
        || token.starts_with('-')
        || token.starts_with('$')
        || token.starts_with("http://")
        || token.starts_with("https://")
    {
        return false;
    }
    let has_digit = token.chars().any(|c| c.is_ascii_digit());
    let has_symbol = token.chars().any(|c| !c.is_alphanumeric());
    let has_inner_upper = token.chars().skip(1).any(char::is_uppercase);
    has_digit || has_symbol || has_inner_upper
}

/// Replace each detected value in `text` with the matching name, back to
/// front so earlier ranges stay valid. `names` pairs with `found` by index.
pub fn replace_with(text: &str, found: &[ChatPassword], names: &[String]) -> String {
    let mut out = text.to_string();
    for (pw, name) in found.iter().zip(names).rev() {
        out.replace_range(pw.range.clone(), name);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values(text: &str) -> Vec<&str> {
        detect(text).iter().map(|p| p.value(text)).collect()
    }

    #[test]
    fn russian_keyword_then_value() {
        assert_eq!(values("пароль U1970nix(**^ - просто подставь"), ["U1970nix(**^"]);
        assert_eq!(values("Пароль: Abc(**^ подставь в файл"), ["Abc(**^"]);
        assert_eq!(values("новый пароль — Qwerty12, поменяй"), ["Qwerty12"]);
        assert_eq!(values("с паролем hunter2"), ["hunter2"]);
        assert_eq!(values("смени пароль на Qwe123! и перезапусти"), ["Qwe123!"]);
    }

    #[test]
    fn english_keyword_then_value() {
        assert_eq!(values("set the password to Pa55word"), ["Pa55word"]);
        assert_eq!(values("the password is Xy7#qwe"), ["Xy7#qwe"]);
        assert_eq!(values("password: hunter2"), ["hunter2"]);
        assert_eq!(values("passwd=Secret!x"), ["Secret!x"]);
        assert_eq!(values("PASSWORD \"s3cr3t pw\""), ["s3cr3t pw"], "a quoted value keeps its spaces, not its quotes");
        assert_eq!(values("use pass 'x9Q#rt'"), ["x9Q#rt"]);
    }

    #[test]
    fn ordinary_text_is_not_a_password() {
        for text in [
            "поменял пароль вчера",
            "пароль от сервера не подходит",
            "смени пароль root",
            "забыл пароль",
            "выполни pwd",
            "pwd /home/user",
            "pass the test",
            "password reset required",
            "используй пароль $FILAR_SECRET_1",
            "пароль -- ок",
            "пароль 12",
            "смени пароль на сервере",
            "set the password to something",
            "поменял пароль вчера, проверь логи",
            "пароль сменён.",
        ] {
            assert!(detect(text).is_empty(), "false positive on {text:?}: {:?}", values(text));
        }
    }

    #[test]
    fn sentence_punctuation_is_not_part_of_the_value() {
        assert_eq!(values("пароль Zx9!qq."), ["Zx9!qq"]);
        assert_eq!(values("пароль Zx9qq, а логин root"), ["Zx9qq"]);
    }

    #[test]
    fn a_length_changing_character_does_not_make_matching_case_sensitive() {
        // `İ` lowercases to two chars; the rest of the text must still match
        // case-insensitively and the range must point at the value.
        let text = "İstanbul: PASSWORD Xy7#qwe";
        assert_eq!(values(text), ["Xy7#qwe"]);
        assert_eq!(values("İ ПАРОЛЬ Ab9!zz"), ["Ab9!zz"]);
    }

    #[test]
    fn keyword_must_be_a_whole_word() {
        assert!(detect("passport X9q2zz").is_empty());
        assert!(detect("bypass X9q2zz").is_empty());
    }

    #[test]
    fn several_passwords_are_all_found_and_replaced() {
        let text = "пароль A1b2c3 и password: Z9y8x7!";
        let found = detect(text);
        assert_eq!(found.len(), 2);
        let names = vec!["$FILAR_SECRET_1".to_string(), "$FILAR_SECRET_2".to_string()];
        assert_eq!(
            replace_with(text, &found, &names),
            "пароль $FILAR_SECRET_1 и password: $FILAR_SECRET_2"
        );
    }

    #[test]
    fn keyword_list_is_stable() {
        // The list is part of the user-visible behaviour (USER_GUIDE).
        for kw in ["пароль", "password", "passwd", "pwd", "pass"] {
            assert!(PASSWORD_KEYWORDS.contains(&kw), "{kw}");
        }
    }
}
