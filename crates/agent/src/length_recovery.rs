//! Recovery of an answer the provider cut off at the output limit (#813).
//!
//! `finish_reason: length` rarely means the answer was long: a reasoning
//! model spends `max_tokens` on its reasoning first, and on a long
//! conversation may reach the limit before a single word of the answer. The
//! client ([`crate::openai_compat`]) then asks again by itself: with a higher
//! limit when nothing was written, or for the rest of the answer when a part
//! of it is already on the screen. This module holds the decisions; the
//! requests are the client's.

use std::sync::{Arc, Mutex};

use crate::TokenUsage;

/// Most extra requests for one answer.
pub(crate) const MAX_RECOVERIES: u32 = 3;
/// Highest `max_tokens` recovery raises to by itself. A higher value set in
/// the profile is kept.
pub(crate) const MAX_RAISED_LIMIT: u64 = 32_768;
/// Each raise multiplies the limit by this.
const RAISE_FACTOR: u64 = 4;

/// Asks the model for the rest of its own cut-off message.
pub(crate) const CONTINUE_PROMPT: &str = "Your previous message was cut off by the output token \
    limit. Continue it from exactly where it stopped, in the same language and format. Do not \
    repeat what is already written and do not comment on the interruption. If you were about to \
    call a tool, call it now.";

/// Shown when recovery gave up with a part of the answer.
pub(crate) const PARTIAL_NOTICE: &str = "\n\n[filar: the model's answer was cut off by the output \
    limit (finish_reason: length) and could not be completed. Raise max_tokens in the LLM profile, \
    or compact the history with Ctrl+K]";
/// Shown when recovery gave up without any answer.
pub(crate) const EMPTY_NOTICE: &str = "[filar: the model spent its whole output limit without \
    writing an answer (finish_reason: length). Raise max_tokens in the LLM profile, or compact the \
    history with Ctrl+K]";
/// Shown when the provider's filter ended the answer (#525).
pub(crate) const FILTER_NOTICE: &str = "\n\n[filar: the model's answer was cut off (finish_reason: \
    content_filter) — it may be incomplete]";
/// Shown when the stream just closed (#688).
pub(crate) const UNMARKED_END_NOTICE: &str = "\n\n[filar: the stream ended without a completion \
    marker — the answer may be incomplete]";
/// The text of 3.8.0 and earlier, still present in saved sessions.
const OLD_LENGTH_NOTICE: &str = "\n\n[filar: the model's answer was cut off (finish_reason: \
    length) — it may be incomplete]";

/// `text` of an earlier answer without the remarks filar put after it: they
/// are for the person, and the model would take them for its own words. The
/// same words quoted inside an answer stay.
pub(crate) fn without_notices(text: &str) -> &str {
    let mut text = text;
    while let Some(rest) = [
        PARTIAL_NOTICE,
        FILTER_NOTICE,
        UNMARKED_END_NOTICE,
        OLD_LENGTH_NOTICE,
    ]
    .iter()
    .find_map(|notice| text.strip_suffix(notice))
    {
        text = rest;
    }
    if text.trim() == EMPTY_NOTICE {
        return "";
    }
    text
}

/// What to do about a cut-off attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Next {
    /// Ask again with this `max_tokens`.
    Retry(u64),
    /// Show what there is and say why.
    GiveUp,
}

/// The attempts made for one answer.
#[derive(Debug)]
pub(crate) struct Recovery {
    limit: u64,
    /// Whether the limit may still be raised.
    can_raise: bool,
    made: u32,
    /// The limit before the last raise, until an answer came with the new one.
    before_raise: Option<u64>,
    /// An attempt that wrote nothing was already repeated at the same limit.
    repeated: bool,
}

impl Recovery {
    /// `fixed`: the limit comes from the profile's `extra_body` and is never
    /// changed.
    pub(crate) fn new(limit: u64, fixed: bool) -> Self {
        Self {
            limit,
            can_raise: !fixed,
            made: 0,
            before_raise: None,
            repeated: false,
        }
    }

    /// The `max_tokens` of the current attempt.
    pub(crate) fn limit(&self) -> u64 {
        self.limit
    }

    /// Whether any extra request was made.
    pub(crate) fn started(&self) -> bool {
        self.made > 0
    }

    /// Decide after an attempt ended with `finish_reason: length`.
    /// `progress`: it added visible text; `completion`: its output tokens.
    pub(crate) fn after_cut(&mut self, progress: bool, completion: Option<u64>) -> Next {
        self.before_raise = None;
        if self.made >= MAX_RECOVERIES {
            return Next::GiveUp;
        }
        // Clearly fewer tokens than allowed: something else ended the answer
        // (a full context, the provider's own cap), a raise will not help.
        let our_limit = completion
            .is_none_or(|used| u128::from(used) * 10 >= u128::from(self.limit) * 9);
        let raised = if self.can_raise && our_limit {
            self.limit.saturating_mul(RAISE_FACTOR).min(MAX_RAISED_LIMIT).max(self.limit)
        } else {
            self.limit
        };
        if raised > self.limit {
            self.before_raise = Some(self.limit);
            self.limit = raised;
        } else if !progress {
            // Reasoning differs from run to run, so one more try is worth
            // it; paying for more of the same is not.
            if self.repeated {
                return Next::GiveUp;
            }
            self.repeated = true;
        }
        self.made += 1;
        Next::Retry(self.limit)
    }

    /// The provider refused the request (a 4xx). If it was the first one
    /// with a raised limit, returns the previous limit to go on with. That
    /// request is one of the [`MAX_RECOVERIES`] too.
    pub(crate) fn after_refusal(&mut self) -> Option<u64> {
        let previous = self.before_raise.take()?;
        self.can_raise = false;
        self.limit = previous;
        if self.made >= MAX_RECOVERIES {
            return None;
        }
        self.made += 1;
        Some(previous)
    }
}

/// Longest repeated beginning looked for, in characters.
const SEAM_CHARS: usize = 200;
/// Fewest letters a repetition must have to be one.
const SEAM_MIN_LETTERS: usize = 4;
/// Letters from which a repetition is one even between whole words. Shorter
/// ones may be data that really repeats: `[true,` + `true, false]`.
const SEAM_SURE_LETTERS: usize = 16;

/// Joins a continuation to the text before it: models often start by
/// repeating the last words, which are already on the screen.
///
/// Holds the first [`SEAM_CHARS`] of the continuation back, drops the
/// repeated beginning, then lets everything through.
#[derive(Debug)]
pub(crate) struct Seam {
    /// End of the text already shown; `None` once the seam is passed.
    tail: Option<String>,
    held: String,
}

impl Seam {
    /// `shown`: the text already shown; empty means there is no seam.
    pub(crate) fn new(shown: &str) -> Self {
        let skip = shown.chars().count().saturating_sub(SEAM_CHARS);
        Self {
            tail: (!shown.is_empty()).then(|| shown.chars().skip(skip).collect()),
            held: String::new(),
        }
    }

    /// Take the next piece; returns what may be shown now.
    pub(crate) fn push(&mut self, delta: &str) -> String {
        if self.tail.is_none() {
            return delta.to_string();
        }
        self.held.push_str(delta);
        if self.held.chars().count() < SEAM_CHARS {
            return String::new();
        }
        self.finish()
    }

    /// The continuation is over, or long enough to decide.
    pub(crate) fn finish(&mut self) -> String {
        let held = std::mem::take(&mut self.held);
        match self.tail.take() {
            Some(tail) => held[repeated_len(&tail, &held)..].to_string(),
            None => held,
        }
    }
}

/// Bytes at the start of `head` that repeat the end of `tail`: the longest
/// such run that starts at a word and cannot be the text itself — it either
/// completes the word `tail` was cut in, or is long.
fn repeated_len(tail: &str, head: &str) -> usize {
    let mut before: Option<char> = None;
    for (at, c) in tail.char_indices() {
        let word_start = !(c.is_alphanumeric() && before.is_some_and(char::is_alphanumeric));
        before = Some(c);
        let end = &tail[at..];
        if !word_start || !head.starts_with(end) {
            continue;
        }
        let letters = end.chars().filter(|c| c.is_alphabetic()).count();
        let inside_word = tail.chars().next_back().is_some_and(char::is_alphabetic)
            && head[end.len()..].chars().next().is_some_and(char::is_alphabetic);
        if letters >= SEAM_SURE_LETTERS || (inside_word && letters >= SEAM_MIN_LETTERS) {
            return end.len();
        }
    }
    0
}

/// Sum of two usage reports; a field neither has stays absent.
pub(crate) fn add_usage(a: Option<TokenUsage>, b: Option<TokenUsage>) -> Option<TokenUsage> {
    fn sum<T: std::ops::Add<Output = T>>(a: Option<T>, b: Option<T>) -> Option<T> {
        match (a, b) {
            (Some(a), Some(b)) => Some(a + b),
            (a, b) => a.or(b),
        }
    }
    match (a, b) {
        (Some(a), Some(b)) => Some(TokenUsage {
            prompt_tokens: sum(a.prompt_tokens, b.prompt_tokens),
            completion_tokens: sum(a.completion_tokens, b.completion_tokens),
            total_tokens: sum(a.total_tokens, b.total_tokens),
            cost: sum(a.cost, b.cost),
        }),
        (a, b) => a.or(b),
    }
}

type Collected = Arc<Mutex<Vec<TokenUsage>>>;

tokio::task_local! {
    static SPENT: Collected;
}

/// Run a model call and return, beside its result, the usage of the cut-off
/// attempts behind it, one entry per request.
///
/// The response's own usage is then the last request alone, whose
/// `prompt_tokens` is the size of the context: that is what compaction is
/// decided on, and a sum over attempts would trigger it early. The entries
/// are complete even if the call failed or was cancelled.
pub(crate) async fn with_spent_usage<F: std::future::Future>(
    call: F,
) -> (F::Output, Vec<TokenUsage>) {
    let spent = Collected::default();
    let output = SPENT.scope(spent.clone(), call).await;
    let spent = std::mem::take(&mut *spent.lock().unwrap_or_else(|e| e.into_inner()));
    (output, spent)
}

/// Report a cut-off attempt's usage to [`with_spent_usage`]. Returns it back
/// when nobody collects: the caller then adds it to the response's own.
pub(crate) fn report_spent(usage: Option<TokenUsage>) -> Option<TokenUsage> {
    let usage = usage?;
    match SPENT.try_with(Arc::clone) {
        Ok(spent) => {
            spent.lock().unwrap_or_else(|e| e.into_inner()).push(usage);
            None
        }
        Err(_) => Some(usage),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_limit_grows_to_the_cap_and_attempts_are_bounded() {
        let mut r = Recovery::new(4096, false);
        assert!(!r.started());
        assert_eq!(r.after_cut(false, Some(4096)), Next::Retry(16_384));
        assert_eq!(r.after_cut(false, Some(16_384)), Next::Retry(32_768));
        assert_eq!(r.after_cut(false, None), Next::Retry(32_768));
        assert_eq!(r.after_cut(true, None), Next::GiveUp);
        assert!(r.started());
    }

    #[test]
    fn a_limit_above_the_cap_is_never_lowered() {
        let mut r = Recovery::new(64_000, false);
        assert_eq!(r.after_cut(true, Some(64_000)), Next::Retry(64_000));
    }

    #[test]
    fn an_empty_answer_is_repeated_once_when_the_limit_cannot_grow() {
        // Fixed by `extra_body`, or not the limit that ended the answer.
        for (mut r, used) in [
            (Recovery::new(4096, true), 4096),
            (Recovery::new(4096, false), 700),
        ] {
            assert_eq!(r.after_cut(false, Some(used)), Next::Retry(4096));
            assert_eq!(r.after_cut(false, Some(used)), Next::GiveUp);
        }
        // Text keeps coming: every attempt is used.
        let mut r = Recovery::new(4096, true);
        for _ in 0..MAX_RECOVERIES {
            assert_eq!(r.after_cut(true, None), Next::Retry(4096));
        }
        assert_eq!(r.after_cut(true, None), Next::GiveUp);
    }

    #[test]
    fn a_refused_raise_goes_back_and_is_not_tried_again() {
        let mut r = Recovery::new(4096, false);
        assert_eq!(r.after_refusal(), None, "nothing was raised");
        assert_eq!(r.after_cut(false, None), Next::Retry(16_384));
        assert_eq!(r.after_refusal(), Some(4096));
        assert_eq!(r.after_refusal(), None);
        // Refused and repeated: two of the three requests are spent.
        assert_eq!(r.after_cut(true, None), Next::Retry(4096));
        assert_eq!(r.after_cut(true, None), Next::GiveUp);
        // Refused as the last one: nothing is left for the way back.
        let mut r = Recovery::new(1024, false);
        for limit in [4096, 16_384, 32_768] {
            assert_eq!(r.after_cut(true, None), Next::Retry(limit));
        }
        assert_eq!(r.after_refusal(), None);
    }

    #[test]
    fn odd_numbers_from_a_provider_do_not_overflow() {
        let mut r = Recovery::new(u64::MAX, false);
        assert_eq!(r.after_cut(true, Some(u64::MAX)), Next::Retry(u64::MAX));
    }

    fn join(shown: &str, pieces: &[&str]) -> String {
        let mut seam = Seam::new(shown);
        let mut out = shown.to_string();
        for p in pieces {
            out.push_str(&seam.push(p));
        }
        out.push_str(&seam.finish());
        out
    }

    #[test]
    fn a_continuation_is_joined_without_a_repeated_beginning() {
        assert_eq!(join("Проверьте конфи", &["гурацию nginx"]), "Проверьте конфигурацию nginx");
        assert_eq!(
            join("Проверьте файл конфигу", &["конфи", "гурации и"]),
            "Проверьте файл конфигурации и"
        );
        assert_eq!(
            join("1. Откройте порт.\n2. Перезапу", &["2. Перезапустите sshd."]),
            "1. Откройте порт.\n2. Перезапустите sshd."
        );
        let line = "Скопируйте файл в каталог /etc/ssh.";
        assert_eq!(join(line, &[&format!("{line} Готово.")]), format!("{line} Готово."));
        // Data that really repeats is kept.
        assert_eq!(join("[1000,", &["1000,2000]"]), "[1000,1000,2000]");
        assert_eq!(join("[true,", &["true,false]"]), "[true,true,false]");
        assert_eq!(join("PIN 1234", &["12345"]), "PIN 123412345");
        // Too short to be a repetition, or marks that only look alike.
        assert_eq!(join("да", &["да и нет"]), "дада и нет");
        assert_eq!(join("| --- |", &["--- | --- |"]), "| --- |--- | --- |");
        // No text before: nothing is held back.
        assert_eq!(Seam::new("").push("x"), "x");
    }

    #[test]
    fn a_long_continuation_flows_after_the_seam() {
        let mut seam = Seam::new("начало");
        let long = "ж".repeat(SEAM_CHARS);
        assert_eq!(seam.push(&long), long);
        assert_eq!(seam.push("a"), "a", "streams on");
        assert_eq!(seam.finish(), "");
    }

    #[test]
    fn remarks_are_removed_from_an_earlier_answer() {
        for notice in [PARTIAL_NOTICE, FILTER_NOTICE, UNMARKED_END_NOTICE, OLD_LENGTH_NOTICE] {
            assert!(notice.starts_with("\n\n[filar: ") && notice.ends_with(']'));
            assert_eq!(without_notices(&format!("Ответ{notice}")), "Ответ");
        }
        assert_eq!(without_notices(EMPTY_NOTICE), "");
        for quoted in [
            format!("print(\"{EMPTY_NOTICE}\")"),
            format!("Было:{OLD_LENGTH_NOTICE}\nи дальше"),
        ] {
            assert_eq!(without_notices(&quoted), quoted, "a quotation stays");
        }
        assert_eq!(without_notices("[filar: свой текст]"), "[filar: свой текст]");
    }

    #[tokio::test]
    async fn spent_usage_is_collected_only_inside_the_scope() {
        let usage = || {
            Some(TokenUsage {
                prompt_tokens: Some(10),
                ..Default::default()
            })
        };
        assert!(report_spent(usage()).is_some(), "nobody collects");
        let ((), spent) = with_spent_usage(async {
            assert!(report_spent(usage()).is_none());
            assert!(report_spent(None).is_none());
        })
        .await;
        assert_eq!(spent.len(), 1);
        let sum = add_usage(usage(), usage()).unwrap();
        assert_eq!((sum.prompt_tokens, sum.cost), (Some(20), None));
    }
}
