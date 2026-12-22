use crate::tools::hash_fields;
use std::collections::{HashMap, HashSet};

/// Detects a model repeating a failed call.
///
/// `shell`, `write` and `patch` are serial: an immediate identical repetition
/// is blocked (`last_serial`), and repeating the exact same failing serial call
/// 4 times without an intervening successful mutation/shell (e.g. an
/// alternating `patch -> read -> patch` cycle) is also blocked. Any other tool
/// is blocked on a repeated (arguments, error) pair, remembered as a digest.
#[derive(Debug, Default)]
pub struct LoopGuard {
    failed_calls: HashSet<String>,
    /// `tool\narguments` of the previous failed serial call.
    last_serial: Option<String>,
    /// Counts repeated failures of the same serial call across alternating turns
    /// since the last successful serial/interactive tool call.
    serial_failure_counts: HashMap<String, u32>,
}

/// Number of identical non-consecutive serial failures allowed before stopping
/// an alternating failure cycle (`patch -> read -> patch -> read -> ...`).
const ALTERNATING_SERIAL_FAILURE_LIMIT: u32 = 4;

fn canonical_arguments(tool: &str, arguments: &str) -> String {
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(arguments) else {
        return arguments.trim().to_string();
    };
    if tool == "shell" {
        if let Some(serde_json::Value::String(command)) = value.get_mut("command") {
            *command = command.trim().to_string();
        }
    }
    value.to_string()
}

impl LoopGuard {
    pub fn accept(&mut self, tool: &str, arguments: &str, error: &str) -> bool {
        let arguments = canonical_arguments(tool, arguments);
        self.accept_key(tool, &arguments, error)
    }

    /// Like [`accept`](Self::accept) for arguments that are already canonical,
    /// such as a prepared call fingerprint.
    pub(crate) fn accept_key(&mut self, tool: &str, arguments: &str, error: &str) -> bool {
        if matches!(tool, "shell" | "write" | "patch") {
            let key = format!("{tool}\n{arguments}");
            if self.last_serial.as_deref() == Some(key.as_str()) {
                return false;
            }
            let count = self.serial_failure_counts.entry(key.clone()).or_insert(0);
            *count = count.saturating_add(1);
            if *count >= ALTERNATING_SERIAL_FAILURE_LIMIT {
                return false;
            }
            self.last_serial = Some(key);
            true
        } else {
            self.last_serial = None;
            self.failed_calls.insert(hash_fields(&[
                tool.as_bytes(),
                arguments.as_bytes(),
                error.as_bytes(),
            ]))
        }
    }

    pub fn record_success(&mut self, tool: &str) {
        if matches!(tool, "shell" | "write" | "patch" | "ask_question") {
            self.last_serial = None;
            self.serial_failure_counts.clear();
            self.failed_calls.clear();
        }
    }

    /// Clears the remembered serial failure for `tool` so an explicit retry
    /// invited by `RunGuards` is not immediately killed as `RepeatedFailedTool`.
    pub(crate) fn clear_serial_for(&mut self, tool: &str) {
        let prefix = format!("{tool}\n");
        if self
            .last_serial
            .as_deref()
            .is_some_and(|entry| entry.starts_with(&prefix))
        {
            self.last_serial = None;
        }
        self.serial_failure_counts
            .retain(|entry, _| !entry.starts_with(&prefix));
    }
}

#[cfg(test)]
mod tests {
    use super::LoopGuard;

    #[test]
    fn serial_tools_only_block_immediate_identical_repetition() {
        let mut guard = LoopGuard::default();
        assert!(guard.accept("shell", r#"{"command":"cargo test"}"#, "e1"));
        assert!(guard.accept("write", r#"{"path":"a"}"#, "e"));
        assert!(
            guard.accept("shell", r#"{"command":"cargo test"}"#, "e2"),
            "an intervening mutation reopens the shell command"
        );
        assert!(guard.accept("patch", r#"{"path":"a"}"#, "e"));
        assert!(
            guard.accept("write", r#"{"path":"a"}"#, "e"),
            "the same arguments under another tool are a different call"
        );
        assert!(!guard.accept("write", r#"{"path":"a"}"#, "e"));
        assert!(guard.accept("read", "{}", "missing"));
        assert!(guard.accept("write", r#"{"path":"a"}"#, "e"));
    }

    #[test]
    fn shell_command_whitespace_is_canonical() {
        let mut guard = LoopGuard::default();
        assert!(guard.accept("shell", r#"{"command":" cargo test "}"#, "e"));
        assert!(!guard.accept("shell", r#"{"command":"cargo test"}"#, "e"));
        assert!(guard.accept("shell", r#"{"command":42}"#, "e"));
        assert!(guard.accept("shell", "not json ", "e"));
        assert!(!guard.accept("shell", " not json", "e"));
    }

    #[test]
    fn failed_calls_keep_a_bounded_digest_not_the_error_text() {
        let mut guard = LoopGuard::default();
        let error = "x".repeat(100_000);
        assert!(guard.accept("read", "{}", &error));
        assert!(!guard.accept("read", "{}", &error));
        assert!(guard.accept("read", "{}", "another error"));
        assert!(guard.failed_calls.iter().all(|entry| entry.len() == 64));
    }

    #[test]
    fn alternating_serial_failure_cycle_blocks_on_fourth_repeat() {
        let mut guard = LoopGuard::default();
        assert!(guard.accept("patch", r#"{"path":"a"}"#, "no match"));
        assert!(guard.accept("read", r#"{"path":"a"}"#, "err1"));
        assert!(guard.accept("patch", r#"{"path":"a"}"#, "no match"));
        assert!(guard.accept("read", r#"{"path":"a"}"#, "err2"));
        assert!(guard.accept("patch", r#"{"path":"a"}"#, "no match"));
        assert!(guard.accept("read", r#"{"path":"a"}"#, "err3"));
        assert!(
            !guard.accept("patch", r#"{"path":"a"}"#, "no match"),
            "fourth alternating failure of the same patch must stop the cycle"
        );
        guard.record_success("patch");
        assert!(
            guard.accept("patch", r#"{"path":"a"}"#, "no match"),
            "successful mutation resets alternating failure history"
        );
    }
}
