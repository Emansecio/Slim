//! Structured per-session working memory (`SessionScratchpad`).
//!
//! Tracks touched files, verified check commands, pinned user/agent facts, and
//! open TODO items so compaction and context inspection keep high-signal state
//! with minimal token overhead.

use std::fmt::Write as _;

const MAX_ITEMS: usize = 24;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SessionScratchpad {
    pub touched_files: Vec<String>,
    pub verified_commands: Vec<String>,
    pub pinned_facts: Vec<String>,
    pub open_todos: Vec<String>,
}

impl SessionScratchpad {
    #[cfg(test)]
    pub fn pin_fact(&mut self, fact: impl Into<String>) {
        let fact = fact.into().trim().to_owned();
        if fact.is_empty() || self.pinned_facts.contains(&fact) {
            return;
        }
        if self.pinned_facts.len() >= MAX_ITEMS {
            self.pinned_facts.remove(0);
        }
        self.pinned_facts.push(fact);
    }

    #[cfg(test)]
    pub fn unpin_fact(&mut self, index: usize) -> bool {
        if index < self.pinned_facts.len() {
            self.pinned_facts.remove(index);
            true
        } else {
            false
        }
    }

    #[cfg(test)]
    pub fn clear(&mut self) {
        self.touched_files.clear();
        self.verified_commands.clear();
        self.pinned_facts.clear();
        self.open_todos.clear();
    }

    /// Updates scratchpad state from a finished tool invocation.
    pub fn record_tool_outcome(
        &mut self,
        tool_name: &str,
        arguments: &str,
        success: bool,
        _output: &str,
    ) {
        let Ok(val) = serde_json::from_str::<serde_json::Value>(arguments) else {
            return;
        };
        match tool_name {
            "write" | "patch" if success => {
                if let Some(path) = val.get("path").and_then(|v| v.as_str()) {
                    push_unique_bounded(&mut self.touched_files, path.to_owned(), MAX_ITEMS);
                }
            }
            "shell" if success => {
                if let Some(cmd) = val.get("command").and_then(|v| v.as_str()) {
                    let trimmed = cmd.trim();
                    if is_check_command(trimmed) {
                        push_unique_bounded(
                            &mut self.verified_commands,
                            compact_check_command(trimmed),
                            12,
                        );
                    }
                }
            }
            "todo" if success => {
                if let Some(todos) = val.get("todos").and_then(|v| v.as_array()) {
                    let has_ids = todos.iter().any(|item| {
                        item.get("id")
                            .and_then(|v| v.as_str())
                            .is_some_and(|s| !s.trim().is_empty())
                    });
                    if !has_ids {
                        self.open_todos.clear();
                    }
                    for item in todos {
                        let status = item
                            .get("status")
                            .and_then(|v| v.as_str())
                            .unwrap_or("pending");
                        let label = item
                            .get("title")
                            .or_else(|| item.get("content"))
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        let id = item
                            .get("id")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        if let Some(id) = id {
                            let prefix = format!("#{id}:");
                            self.open_todos.retain(|entry| !entry.starts_with(&prefix));
                            if !matches!(status, "completed" | "cancelled") {
                                let line = format!("#{id}: [{status}] {}", label.unwrap_or(id));
                                push_unique_bounded(&mut self.open_todos, line, MAX_ITEMS);
                            }
                        } else if !matches!(status, "completed" | "cancelled") {
                            if let Some(label) = label {
                                let line = format!("[{status}] {label}");
                                push_unique_bounded(&mut self.open_todos, line, MAX_ITEMS);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    pub fn record_codemode_step(
        &mut self,
        tool_name: &str,
        target_paths: &[std::path::PathBuf],
        cwd: &std::path::Path,
        command: Option<&str>,
    ) {
        match tool_name {
            "write" | "patch" => {
                for abs in target_paths {
                    let rel = crate::tools::display_path(cwd, abs)
                        .to_string_lossy()
                        .replace('\\', "/");
                    push_unique_bounded(&mut self.touched_files, rel, MAX_ITEMS);
                }
            }
            "shell" => {
                if let Some(cmd) = command.map(str::trim).filter(|c| is_check_command(c)) {
                    push_unique_bounded(
                        &mut self.verified_commands,
                        compact_check_command(cmd),
                        12,
                    );
                }
            }
            _ => {}
        }
    }

    pub fn render_compact(&self, max_bytes: usize) -> Option<String> {
        if self.touched_files.is_empty()
            && self.verified_commands.is_empty()
            && self.pinned_facts.is_empty()
            && self.open_todos.is_empty()
        {
            return None;
        }
        let mut out = String::new();
        if !self.pinned_facts.is_empty() {
            out.push_str("Pinned facts:\n");
            for f in &self.pinned_facts {
                let _ = writeln!(out, "- {f}");
            }
        }
        if !self.touched_files.is_empty() {
            let _ = writeln!(out, "Touched files: {}", self.touched_files.join(", "));
        }
        if !self.verified_commands.is_empty() {
            let _ = writeln!(
                out,
                "Verified checks: {}",
                self.verified_commands.join(" ; ")
            );
        }
        if !self.open_todos.is_empty() {
            out.push_str("Open tasks:\n");
            for t in &self.open_todos {
                let _ = writeln!(out, "- {t}");
            }
        }
        if out.len() > max_bytes {
            out.truncate(floor_char_boundary(&out, max_bytes));
        }
        Some(out.trim_end().to_owned())
    }
}

fn floor_char_boundary(text: &str, max_bytes: usize) -> usize {
    let mut end = max_bytes.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    end
}

fn compact_check_command(cmd: &str) -> String {
    if cmd.len() > 96 {
        format!("{}...", &cmd[..floor_char_boundary(cmd, 93)])
    } else {
        cmd.to_owned()
    }
}

fn push_unique_bounded(list: &mut Vec<String>, item: String, max: usize) {
    if item.is_empty() {
        return;
    }
    if let Some(pos) = list.iter().position(|existing| existing == &item) {
        list.remove(pos);
    }
    if list.len() >= max {
        list.remove(0);
    }
    list.push(item);
}

fn is_check_command(cmd: &str) -> bool {
    let lower = cmd.to_ascii_lowercase();
    lower.contains("test")
        || lower.contains("check")
        || lower.contains("clippy")
        || lower.contains("lint")
        || lower.contains("pytest")
        || lower.contains("tsc")
        || lower.contains("build")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_files_verified_checks_todos_and_pins() {
        let mut pad = SessionScratchpad::default();
        pad.record_tool_outcome("patch", r#"{"path":"src/main.rs","edits":[]}"#, true, "patched src/main.rs");
        pad.record_tool_outcome("shell", r#"{"command":"cargo test -p slim-core"}"#, true, "exit_code=0");
        pad.record_tool_outcome(
            "todo",
            r#"{"todos":[{"content":"done","status":"completed"},{"content":"next step","status":"in_progress"}]}"#,
            true,
            "ok",
        );
        pad.pin_fact("Always run targeted tests");
        let rendered = pad.render_compact(2048).expect("rendered");
        assert!(rendered.contains("Pinned facts:\n- Always run targeted tests"));
        assert!(rendered.contains("Touched files: src/main.rs"));
        assert!(rendered.contains("Verified checks: cargo test -p slim-core"));
        assert!(rendered.contains("Open tasks:\n- [in_progress] next step"));
        assert!(!rendered.contains("done"));
        assert!(pad.unpin_fact(0));
        assert!(!pad.unpin_fact(0));
        pad.clear();
        assert!(pad.render_compact(2048).is_none());
    }

    #[test]
    fn multibyte_check_command_truncates_on_utf8_boundary() {
        let mut pad = SessionScratchpad::default();
        let long_cmd = format!("cargo test --filter {}", "á".repeat(60));
        assert!(long_cmd.len() > 96);
        pad.record_tool_outcome(
            "shell",
            &serde_json::json!({ "command": long_cmd }).to_string(),
            true,
            "ok",
        );
        assert_eq!(pad.verified_commands.len(), 1);
        assert!(pad.verified_commands[0].ends_with("..."));
    }

    #[test]
    fn todo_tracks_title_and_preserves_open_tasks_on_id_updates() {
        let mut pad = SessionScratchpad::default();
        pad.record_tool_outcome(
            "todo",
            r#"{"todos":[{"id":"1","title":"first step","status":"in_progress"},{"id":"2","title":"second step","status":"pending"}]}"#,
            true,
            "ok",
        );
        pad.record_tool_outcome(
            "todo",
            r#"{"todos":[{"id":"1","status":"completed"}]}"#,
            true,
            "ok",
        );
        let rendered = pad.render_compact(2048).expect("rendered");
        assert!(rendered.contains("#2: [pending] second step"), "{rendered}");
        assert!(!rendered.contains("first step"), "{rendered}");
    }
}
