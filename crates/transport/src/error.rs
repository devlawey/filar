//! Transport-level error classification.
//!
//! SSH channel/session teardown can surface through several distinct error
//! values (a typed [`CoreError::ConnectionLost`] raised before dispatch, or a
//! stringly-typed [`CoreError::Other`] coming from `russh` / the reader task).
//! [`is_connection_lost`] centralises that decision so the rest of the code
//! never matches raw substrings inline.

use filar_core::CoreError;

/// Substrings that mark an error as "the SSH channel or session went away".
///
/// Kept lowercase; matching is case-insensitive. These are matched against the
/// generic [`CoreError::Other`] message because `russh` and the reader task
/// report closure as free-form text.
const CONNECTION_LOST_MARKERS: &[&str] = &[
    "channel task closed",
    "channel closed",
    "connection lost",
    "connection reset",
    "broken pipe",
    "session closed",
    "disconnected",
    "not connected",
];

/// Returns `true` when `err` represents a lost SSH connection/channel.
///
/// The typed [`CoreError::ConnectionLost`] always qualifies. For the generic
/// [`CoreError::Other`] variant the message is scanned for known markers so
/// that errors bubbling up from `russh` are still recognised.
pub fn is_connection_lost(err: &CoreError) -> bool {
    match err {
        CoreError::ConnectionLost(_) => true,
        CoreError::Other(msg) => {
            let lower = msg.to_ascii_lowercase();
            CONNECTION_LOST_MARKERS
                .iter()
                .any(|marker| lower.contains(marker))
        }
        _ => false,
    }
}

/// Marker every login refusal of this crate carries: `password
/// authentication rejected`, `publickey authentication rejected`, `SSH agent
/// authentication rejected: …` ([`crate::auth`]).
pub const AUTH_REJECTED_MARKER: &str = "authentication rejected";

/// Whether `err` says the server refused the login (#718) — as opposed to a
/// host that could not be reached at all. A fleet reports the two as
/// different outcomes. The message is matched whatever variant carries it,
/// since a fleet wraps a failed connection into a connection-lost error.
pub fn is_auth_rejected(err: &CoreError) -> bool {
    err.to_string().to_ascii_lowercase().contains(AUTH_REJECTED_MARKER)
}

/// Marker of a network device command that did not get its prompt back in
/// time (`PromptExecutor`).
pub const DEVICE_TIMEOUT_MARKER: &str = "timeout waiting for the device prompt";

/// Whether `err` is a device command's own timeout (#718 review): the same
/// outcome as a fleet deadline expiring, so a fleet classifies it as a
/// timeout, not as an error the device printed.
pub fn is_device_timeout(err: &CoreError) -> bool {
    err.to_string().contains(DEVICE_TIMEOUT_MARKER)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_login_is_told_apart_from_a_lost_connection() {
        for msg in [
            "password authentication rejected",
            "publickey authentication rejected",
            "SSH agent authentication rejected: the server accepted none of the agent's 2 key(s)",
        ] {
            assert!(is_auth_rejected(&CoreError::Other(msg.into())), "{msg}");
            assert!(is_auth_rejected(&CoreError::ConnectionLost(format!("connection lost: {msg}"))));
        }
        assert!(!is_auth_rejected(&CoreError::ConnectionLost("connection refused".into())));
    }

    #[test]
    fn typed_connection_lost_is_detected() {
        assert!(is_connection_lost(&CoreError::ConnectionLost(
            "ssh channel task closed".into()
        )));
    }

    #[test]
    fn other_with_marker_is_detected() {
        assert!(is_connection_lost(&CoreError::Other(
            "channel closed before command marker received".into()
        )));
        assert!(is_connection_lost(&CoreError::Other(
            "channel task closed".into()
        )));
        // Case-insensitive.
        assert!(is_connection_lost(&CoreError::Other(
            "Connection Reset by peer".into()
        )));
    }

    #[test]
    fn unrelated_errors_are_not_connection_lost() {
        assert!(!is_connection_lost(&CoreError::Other(
            "timeout waiting for command marker `__FILAR_req_1`".into()
        )));
        assert!(!is_connection_lost(&CoreError::Config("bad config".into())));
        assert!(!is_connection_lost(&CoreError::Secret("missing key".into())));
    }
}
