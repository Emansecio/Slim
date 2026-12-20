//! Summary requests, the summary message and its assembly.
//!
//! Port of Pi's `generateSummaryWithUsage`, `generateTurnPrefixSummary`, the
//! split-turn merge in `compact`, and the `compactionSummary` conversion in
//! `messages.ts` (`packages/coding-agent/src/core/`), Copyright (c) 2025 Mario
//! Zechner, MIT License (https://github.com/earendil-works/pi). Everything here
//! is pure: the runtime sends the requests and feeds the answers back.

use super::cut::CompactionPreparation;
use super::prompts::{
    COMPACTION_SUMMARY_PREFIX, COMPACTION_SUMMARY_SUFFIX, IN_PLACE_SUMMARY_PREAMBLE,
    SUMMARIZATION_PROMPT, SUMMARIZATION_SYSTEM_PROMPT, TURN_PREFIX_SUMMARIZATION_PROMPT,
    UPDATE_SUMMARIZATION_PROMPT,
};
use super::serialize::serialize_conversation_for_summary;
use crate::provider::ProviderMessage;

/// Caps the initial output reservation of serialized history summaries (Pi's 80%
/// of default 16,384 reserve) so 400k-1M windows with enlarged `reserve_tokens`
/// never ask for 160,000 output tokens.
pub const INITIAL_HISTORY_SUMMARY_MAX_TOKENS: u64 = 13_107;

/// Caps the initial output reservation of `in_place` summaries to keep high-fill
/// 200k-1M sessions eligible for prompt-cached in-place summarization; rare
/// oversized summaries double cleanly via `raised_summary_limit`.
pub const INITIAL_IN_PLACE_SUMMARY_MAX_TOKENS: u64 = 8_192;

/// Caps the initial output reservation of a split-turn prefix summary.
pub const INITIAL_TURN_PREFIX_SUMMARY_MAX_TOKENS: u64 = 8_192;

/// Stands in for the history summary of a split turn that has neither history
/// nor a previous summary.
pub const NO_PRIOR_HISTORY: &str = "No prior history.";

/// One summarization call: a single user message under the summarization
/// system prompt. Tools, prompt-cache writes and sampling options are the
/// caller's to switch off, as in Pi.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SummaryRequest {
    pub system_prompt: &'static str,
    /// Text of the only user message.
    pub prompt: String,
    /// Output cap derived from the reserve. The model's own limit lowers it
    /// when the request is prepared for the wire
    /// (`HttpProviderClient::prepare_compaction_messages`).
    pub max_output_tokens: u64,
    /// Byte range of the serialized conversation inside `prompt`.
    conversation: std::ops::Range<usize>,
}

/// Replaces the middle of an oversized conversation.
const CONVERSATION_BOUNDED_MARKER: &str = "\n...[conversation bounded]...\n";

impl SummaryRequest {
    /// The request's messages (the system prompt travels separately).
    pub fn messages(&self) -> Vec<ProviderMessage> {
        vec![ProviderMessage::user(self.prompt.clone())]
    }

    /// Bytes the prompt can lose to [`Self::bound_conversation`].
    pub fn conversation_bytes(&self) -> usize {
        self.conversation.len()
    }

    /// Shrinks the prompt to at most `max_prompt_bytes` by keeping the head
    /// and the tail of the serialized conversation around a marker. A prompt
    /// that already fits is untouched. The fixed parts of the prompt (the
    /// instructions and the previous summary) are never cut; when they alone
    /// exceed the limit the conversation is reduced to the marker.
    pub fn bound_conversation(&mut self, max_prompt_bytes: usize) {
        if self.prompt.len() <= max_prompt_bytes {
            return;
        }
        let conversation = &self.prompt[self.conversation.clone()];
        let fixed = self.prompt.len() - conversation.len();
        let keep = max_prompt_bytes
            .saturating_sub(fixed)
            .saturating_sub(CONVERSATION_BOUNDED_MARKER.len());
        let head_end = floor_char_boundary(conversation, keep / 2);
        let tail_start = ceil_char_boundary(
            conversation,
            conversation.len().saturating_sub(keep - keep / 2),
        );
        let bounded = if conversation.len() <= CONVERSATION_BOUNDED_MARKER.len()
            || head_end >= tail_start
        {
            conversation.to_owned()
        } else {
            let candidate = format!(
                "{}{CONVERSATION_BOUNDED_MARKER}{}",
                &conversation[..head_end],
                &conversation[tail_start..]
            );
            if candidate.len() >= conversation.len() {
                conversation.to_owned()
            } else {
                candidate
            }
        };
        let end = self.conversation.end;
        self.conversation = self.conversation.start..self.conversation.start + bounded.len();
        self.prompt
            .replace_range(self.conversation.start..end, &bounded);
    }
}

fn floor_char_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn ceil_char_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index += 1;
    }
    index
}

/// The calls a compaction needs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SummaryRequests {
    /// The history summary. `None` when a split turn has no history of its own
    /// (the previous summary is then carried over unchanged).
    pub history: Option<SummaryRequest>,
    /// The summary of a split turn's prefix.
    pub turn_prefix: Option<SummaryRequest>,
}

/// Output cap of a summary call: `percent` of the reserve.
fn max_output_tokens(reserve_tokens: u64, percent: u64) -> u64 {
    reserve_tokens.saturating_mul(percent) / 100
}

/// Request for the history summary: the first summary, or an update of
/// `previous_summary` when there is one. Empty instructions or an empty
/// previous summary count as absent, as in Pi.
pub fn build_history_summary_request<'a>(
    messages: impl IntoIterator<Item = &'a ProviderMessage>,
    reserve_tokens: u64,
    custom_instructions: Option<&str>,
    previous_summary: Option<&str>,
) -> SummaryRequest {
    let previous_summary = previous_summary
        .map(super::file_ops::strip_file_operation_blocks)
        .filter(|summary| !summary.is_empty());
    let mut base_prompt = if previous_summary.is_some() {
        UPDATE_SUMMARIZATION_PROMPT.to_owned()
    } else {
        SUMMARIZATION_PROMPT.to_owned()
    };
    if let Some(instructions) = custom_instructions.filter(|text| !text.is_empty()) {
        base_prompt = format!("{base_prompt}\n\nAdditional focus: {instructions}");
    }

    let conversation = serialize_conversation_for_summary(messages);
    let conversation_start = "<conversation>\n".len();
    let conversation_range = conversation_start..conversation_start + conversation.len();
    let mut prompt = format!("<conversation>\n{conversation}\n</conversation>\n\n");
    if let Some(summary) = previous_summary.as_deref() {
        prompt.push_str(&format!(
            "<previous-summary>\n{summary}\n</previous-summary>\n\n"
        ));
    }
    prompt.push_str(&base_prompt);

    SummaryRequest {
        system_prompt: SUMMARIZATION_SYSTEM_PROMPT,
        prompt,
        max_output_tokens: max_output_tokens(reserve_tokens, 80)
            .min(INITIAL_HISTORY_SUMMARY_MAX_TOKENS),
        conversation: conversation_range,
    }
}

/// Builds a fast Map-Reduce merge request that combines ordered chunk summaries
/// (and any prior summary) into one canonical structured checkpoint.
pub fn build_chunk_merge_summary_request(
    chunk_summaries: &[String],
    reserve_tokens: u64,
    custom_instructions: Option<&str>,
    previous_summary: Option<&str>,
) -> SummaryRequest {
    let previous_summary = previous_summary
        .map(super::file_ops::strip_file_operation_blocks)
        .filter(|summary| !summary.is_empty());
    let mut base_prompt = if previous_summary.is_some() {
        UPDATE_SUMMARIZATION_PROMPT.to_owned()
    } else {
        SUMMARIZATION_PROMPT.to_owned()
    };
    if let Some(instructions) = custom_instructions.filter(|text| !text.is_empty()) {
        base_prompt = format!("{base_prompt}\n\nAdditional focus: {instructions}");
    }
    let total = chunk_summaries.len();
    let combined = chunk_summaries
        .iter()
        .enumerate()
        .map(|(index, summary)| format!("### Chunk {}/{total}\n{summary}", index + 1))
        .collect::<Vec<_>>()
        .join("\n\n");
    let conversation_start = "<conversation>\n".len();
    let conversation_range = conversation_start..conversation_start + combined.len();
    let mut prompt = format!("<conversation>\n{combined}\n</conversation>\n\n");
    if let Some(summary) = previous_summary.as_deref() {
        prompt.push_str(&format!(
            "<previous-summary>\n{summary}\n</previous-summary>\n\n"
        ));
    }
    prompt.push_str(&base_prompt);

    SummaryRequest {
        system_prompt: SUMMARIZATION_SYSTEM_PROMPT,
        prompt,
        max_output_tokens: max_output_tokens(reserve_tokens, 80)
            .min(INITIAL_HISTORY_SUMMARY_MAX_TOKENS),
        conversation: conversation_range,
    }
}

/// Request for the summary of a split turn's prefix. It gets half of the
/// history summary's budget.
pub fn build_turn_prefix_summary_request<'a>(
    messages: impl IntoIterator<Item = &'a ProviderMessage>,
    reserve_tokens: u64,
) -> SummaryRequest {
    let conversation = serialize_conversation_for_summary(messages);
    let conversation_start = "# Conversation\n".len();
    SummaryRequest {
        system_prompt: SUMMARIZATION_SYSTEM_PROMPT,
        conversation: conversation_start..conversation_start + conversation.len(),
        prompt: format!(
            "# Conversation\n{conversation}\n\n# Instructions\n{TURN_PREFIX_SUMMARIZATION_PROMPT}"
        ),
        max_output_tokens: max_output_tokens(reserve_tokens, 50)
            .min(INITIAL_TURN_PREFIX_SUMMARY_MAX_TOKENS),
    }
}

/// Joins the history summary and the turn-prefix summary of a split turn.
pub fn merge_split_turn_summary(history_summary: &str, turn_prefix_summary: &str) -> String {
    format!("{history_summary}\n\n---\n\n**Turn Context (split turn):**\n\n{turn_prefix_summary}")
}

impl CompactionPreparation {
    /// Whether the compaction summarizes a split turn's prefix separately.
    fn summarizes_turn_prefix(&self) -> bool {
        self.is_split_turn && !self.turn_prefix_messages.is_empty()
    }

    /// The history summary asked for as the next message of the session's
    /// own conversation, cut before `first_kept_index`: the provider then
    /// reads that history from its prompt cache instead of a serialized copy.
    /// Supports both complete turns and split turns in a single cached call.
    pub fn in_place_summary_prompt(
        &self,
        custom_instructions: Option<&str>,
    ) -> Option<(String, u64)> {
        if self.messages_to_summarize.is_empty() && !self.summarizes_turn_prefix() {
            return None;
        }
        let previous_summary = self
            .previous_summary
            .as_deref()
            .map(super::file_ops::strip_file_operation_blocks)
            .filter(|summary| !summary.is_empty());
        let mut prompt = IN_PLACE_SUMMARY_PREAMBLE.to_owned();
        if let Some(summary) = previous_summary.as_deref() {
            prompt.push_str(&format!(
                "<previous-summary>\n{summary}\n</previous-summary>\n\n"
            ));
            prompt.push_str(UPDATE_SUMMARIZATION_PROMPT);
        } else {
            prompt.push_str(SUMMARIZATION_PROMPT);
        }
        if self.summarizes_turn_prefix() {
            prompt.push_str(
                "\n\n---\n\nThe latest turn in the conversation above is still in progress (later messages of that turn are kept verbatim after this checkpoint). Append a section titled `**Turn Context (split turn):**` covering:\n",
            );
            prompt.push_str(TURN_PREFIX_SUMMARIZATION_PROMPT);
        }
        if let Some(instructions) = custom_instructions.filter(|text| !text.is_empty()) {
            prompt.push_str(&format!("\n\nAdditional focus: {instructions}"));
        }
        Some((
            prompt,
            max_output_tokens(self.settings.reserve_tokens, 80)
                .min(INITIAL_IN_PLACE_SUMMARY_MAX_TOKENS),
        ))
    }

    pub fn summary_requests(&self, custom_instructions: Option<&str>) -> SummaryRequests {
        let reserve_tokens = self.settings.reserve_tokens;
        let history = |this: &Self| {
            build_history_summary_request(
                &this.messages_to_summarize,
                reserve_tokens,
                custom_instructions,
                this.previous_summary.as_deref(),
            )
        };
        if self.summarizes_turn_prefix() {
            SummaryRequests {
                history: (!self.messages_to_summarize.is_empty()).then(|| history(self)),
                turn_prefix: Some(build_turn_prefix_summary_request(
                    &self.turn_prefix_messages,
                    reserve_tokens,
                )),
            }
        } else {
            SummaryRequests {
                history: Some(history(self)),
                turn_prefix: None,
            }
        }
    }

    /// The summary text from the answers to [`Self::summary_requests`], before
    /// the file lists are appended. A split turn merges both answers and, when
    /// it had no history call, carries the previous summary over (or
    /// [`NO_PRIOR_HISTORY`]).
    pub fn assemble_summary(
        &self,
        history_text: Option<&str>,
        turn_prefix_text: Option<&str>,
    ) -> Result<String, &'static str> {
        if self.summarizes_turn_prefix() {
            let stripped_previous;
            let history = if self.messages_to_summarize.is_empty() {
                match self.previous_summary.as_deref() {
                    Some(previous) => {
                        stripped_previous =
                            super::file_ops::strip_file_operation_blocks(previous);
                        if stripped_previous.trim().is_empty() {
                            NO_PRIOR_HISTORY
                        } else {
                            stripped_previous.as_str()
                        }
                    }
                    None => NO_PRIOR_HISTORY,
                }
            } else {
                history_text.ok_or("missing history summary")?
            };
            let turn_prefix = turn_prefix_text.ok_or("missing turn prefix summary")?;
            Ok(merge_split_turn_summary(history, turn_prefix))
        } else {
            history_text
                .map(str::to_owned)
                .ok_or("missing history summary")
        }
    }
}

/// Content of the user message that stands in for compacted history.
pub fn compaction_summary_content(summary: &str) -> String {
    format!("{COMPACTION_SUMMARY_PREFIX}{summary}{COMPACTION_SUMMARY_SUFFIX}")
}

/// Prefix of the pointer that replaces a tool result identical to one already
/// in context (`runtime::history_elision`).
pub const DUPLICATE_POINTER_PREFIX: &str = "[duplicate ";

/// Prefix of the pointer that replaces a tool output a later mutation made
/// obsolete.
const SUPERSEDED_POINTER_PREFIX: &str = "[superseded ";

/// Prefix of the stub that replaces a pruned older tool output.
const PRUNED_OLD_POINTER_PREFIX: &str = "[pruned old ";

/// Prefix of the stub that replaces an elided discovery output.
const ELIDED_POINTER_PREFIX: &str = "[elided ";

fn is_full_tool_output(content: &str) -> bool {
    !content.starts_with(DUPLICATE_POINTER_PREFIX)
        && !content.starts_with(SUPERSEDED_POINTER_PREFIX)
        && !content.starts_with(PRUNED_OLD_POINTER_PREFIX)
        && !content.starts_with(ELIDED_POINTER_PREFIX)
}

/// Rewrites the duplicate-result pointers in `kept` that no longer point at
/// anything.
///
/// A duplicate pointer names only its tool, and says the identical output is
/// already in context. When a compaction summarizes the original output away
/// and keeps the pointer, that claim is false and the model would trust
/// content it does not have. A pointer stays only while an earlier kept result
/// of the same tool still holds a full output; every other one says the output
/// was compacted away. The match is by tool name, so an earlier result of the
/// same tool that is a different output keeps a pointer that should have been
/// rewritten; the rewrite errs the other way only. The journal keeps the
/// original text (`recorded_content`), so its fingerprint is unchanged.
pub fn rewrite_stale_duplicate_pointers(kept: &mut [ProviderMessage]) {
    rewrite_stale_duplicate_pointers_after(&[], kept);
}

/// [`rewrite_stale_duplicate_pointers`] for `tail` as if it followed `seen` in
/// one slice. `seen` is not changed: only the tools whose full output it holds
/// count, which the rewrite never alters (a rewritten pointer is still a
/// pointer), so `seen` may be a slice this rewrite already processed.
pub fn rewrite_stale_duplicate_pointers_after(
    seen: &[ProviderMessage],
    tail: &mut [ProviderMessage],
) {
    let mut with_full_output = std::collections::HashSet::<String>::new();
    for message in seen {
        if message.role == "tool" && is_full_tool_output(&message.content) {
            if let Some(name) = &message.name {
                with_full_output.insert(name.clone());
            }
        }
    }
    for message in tail.iter_mut() {
        if message.role != "tool" {
            continue;
        }
        let Some(name) = message.name.clone() else {
            continue;
        };
        if message.content.starts_with(DUPLICATE_POINTER_PREFIX) {
            if with_full_output.contains(&name) {
                continue;
            }
            let note = compacted_duplicate_note(&name);
            if message.content != note {
                message
                    .recorded_content
                    .get_or_insert_with(|| std::sync::Arc::from(message.content.as_str()));
                message.content = note;
            }
        } else if is_full_tool_output(&message.content) {
            with_full_output.insert(name);
        }
    }
}

fn compacted_duplicate_note(tool_name: &str) -> String {
    format!(
        "{DUPLICATE_POINTER_PREFIX}{tool_name} result omitted; the identical output was compacted away; call the tool again if you need it]"
    )
}

/// The user message the model sees in place of the compacted history.
pub fn compaction_summary_message(summary: &str) -> ProviderMessage {
    ProviderMessage::user(compaction_summary_content(summary))
}

/// The summary carried by a compaction summary message, `None` for any other
/// message.
pub fn compaction_summary_text(message: &ProviderMessage) -> Option<&str> {
    if message.role != "user" || !message.content_blocks.is_empty() {
        return None;
    }
    message
        .content
        .strip_prefix(COMPACTION_SUMMARY_PREFIX)?
        .strip_suffix(COMPACTION_SUMMARY_SUFFIX)
}

/// Index of the latest compaction summary message.
pub(super) fn last_compaction_summary_index(messages: &[ProviderMessage]) -> Option<usize> {
    messages
        .iter()
        .rposition(|message| compaction_summary_text(message).is_some())
}

/// The history after compacting: the system and developer messages found
/// before the cut (they are not conversation and never summarized), the
/// summary message, and the messages from `first_kept_index` on.
pub fn apply_compaction(
    messages: &[ProviderMessage],
    first_kept_index: usize,
    summary: &str,
) -> Vec<ProviderMessage> {
    let first_kept_index = first_kept_index.min(messages.len());
    let mut compacted: Vec<ProviderMessage> = messages[..first_kept_index]
        .iter()
        .filter(|message| matches!(message.role.as_str(), "system" | "developer"))
        .cloned()
        .collect();
    compacted.push(compaction_summary_message(summary));
    let kept_from = compacted.len();
    compacted.extend(messages[first_kept_index..].iter().cloned());
    rewrite_stale_duplicate_pointers(&mut compacted[kept_from..]);
    compacted
}

/// Deterministically verifies that all `modified_files` and `open_todos` appear
/// in `summary`. Any omitted items are appended in a compact state footer.
pub fn validate_and_repair_summary(
    summary: &str,
    modified_files: &[String],
    open_todos: &[String],
) -> String {
    let missing_files: Vec<&str> = modified_files
        .iter()
        .map(String::as_str)
        .filter(|path| {
            if summary.contains(path) {
                return false;
            }
            if !path.contains('/') {
                return true;
            }
            // Only accept a bare basename match when no other tracked path shares
            // the same basename and the summary does not mention it under a
            // different directory path.
            let basename = path.rsplit('/').next().unwrap_or(path);
            if basename.is_empty() {
                return true;
            }
            let colliding = modified_files
                .iter()
                .filter(|other| other.as_str() != *path && other.rsplit('/').next() == Some(basename))
                .count()
                > 0;
            if colliding {
                return true;
            }
            let slash_basename = format!("/{basename}");
            if summary.contains(&slash_basename) {
                return true;
            }
            !summary.contains(basename)
        })
        .collect();
    let lower_summary = summary.to_ascii_lowercase();
    let missing_todos: Vec<&str> = open_todos
        .iter()
        .map(String::as_str)
        .filter(|todo| {
            let trimmed = todo.trim();
            if trimmed.is_empty() {
                return false;
            }
            let needle = trimmed
                .strip_prefix('[')
                .and_then(|rest| rest.split_once("] "))
                .map(|(_, body)| body.trim())
                .unwrap_or(trimmed);
            !needle.is_empty() && !lower_summary.contains(&needle.to_ascii_lowercase())
        })
        .collect();
    if missing_files.is_empty() && missing_todos.is_empty() {
        return summary.to_owned();
    }
    const HEADER: &str = "### Preserved State (auto-verified)";
    if let Some(header_pos) = summary.find(HEADER) {
        let after_header = header_pos + HEADER.len();
        let tail = &summary[after_header..];
        // Skip leading blank lines right after the heading so `\n\n` after the
        // heading does not truncate the section to empty and duplicate bullets.
        let leading_newlines = tail.bytes().take_while(|&b| b == b'\n').count();
        let body_start = after_header + leading_newlines;
        let section_end = summary[body_start..]
            .find("\n\n")
            .map_or(summary.len(), |rel| body_start + rel);
        let mut section = summary[after_header..section_end].to_owned();
        if !missing_files.is_empty() {
            if let Some(line_start) = section.find("\n- Modified files: ") {
                let line_end = section[line_start + 1..]
                    .find('\n')
                    .map_or(section.len(), |rel| line_start + 1 + rel);
                let suffix = format!(", {}", missing_files.join(", "));
                section.insert_str(line_end, &suffix);
            } else {
                section.push_str("\n- Modified files: ");
                section.push_str(&missing_files.join(", "));
            }
        }
        if !missing_todos.is_empty() {
            if let Some(line_start) = section.find("\n- Open tasks: ") {
                let line_end = section[line_start + 1..]
                    .find('\n')
                    .map_or(section.len(), |rel| line_start + 1 + rel);
                let suffix = format!("; {}", missing_todos.join("; "));
                section.insert_str(line_end, &suffix);
            } else {
                section.push_str("\n- Open tasks: ");
                section.push_str(&missing_todos.join("; "));
            }
        }
        let mut repaired = String::with_capacity(summary.len() + 64);
        repaired.push_str(&summary[..after_header]);
        repaired.push_str(&section);
        repaired.push_str(&summary[section_end..]);
        return repaired;
    }
    let mut repaired = summary.trim_end().to_owned();
    repaired.push_str("\n\n");
    repaired.push_str(HEADER);
    if !missing_files.is_empty() {
        repaired.push_str("\n- Modified files: ");
        repaired.push_str(&missing_files.join(", "));
    }
    if !missing_todos.is_empty() {
        repaired.push_str("\n- Open tasks: ");
        repaired.push_str(&missing_todos.join("; "));
    }
    repaired
}

#[cfg(test)]
mod tests {
    use super::super::estimate::ContextUsage;
    use super::super::file_ops::FileOperations;
    use super::super::{prepare_compaction, CompactionSettings, DEFAULT_COMPACTION_SETTINGS};
    use super::*;

    fn preparation(
        messages_to_summarize: Vec<ProviderMessage>,
        turn_prefix_messages: Vec<ProviderMessage>,
        is_split_turn: bool,
        previous_summary: Option<&str>,
        reserve_tokens: u64,
    ) -> CompactionPreparation {
        CompactionPreparation {
            first_kept_index: 0,
            messages_to_summarize,
            turn_prefix_messages,
            is_split_turn,
            tokens_before: 100,
            previous_summary: previous_summary.map(str::to_owned),
            file_ops: FileOperations::new(),
            settings: CompactionSettings {
                enabled: true,
                reserve_tokens,
                keep_recent_tokens: 20,
            },
        }
    }

    #[test]
    fn the_first_summary_prompt_wraps_the_conversation() {
        let messages = [ProviderMessage::user("Summarize this.")];
        let request = build_history_summary_request(&messages, 16_384, None, None);
        assert_eq!(request.system_prompt, SUMMARIZATION_SYSTEM_PROMPT);
        assert_eq!(
            request.prompt,
            format!("<conversation>\n[User]: Summarize this.\n</conversation>\n\n{SUMMARIZATION_PROMPT}")
        );
        assert_eq!(
            request.messages(),
            vec![ProviderMessage::user(request.prompt.as_str())]
        );
    }

    #[test]
    fn the_in_place_prompt_asks_for_the_summary_of_the_history_above() {
        let messages = vec![ProviderMessage::user("work")];
        let first = preparation(messages.clone(), Vec::new(), false, None, 1_000);
        let (prompt, cap) = first.in_place_summary_prompt(None).unwrap();
        assert_eq!(
            prompt,
            format!("{IN_PLACE_SUMMARY_PREAMBLE}{SUMMARIZATION_PROMPT}")
        );
        assert_eq!(cap, 800);
        let update = preparation(
            messages.clone(),
            Vec::new(),
            false,
            Some("## Goal\nold"),
            1_000,
        );
        let (prompt, _) = update.in_place_summary_prompt(Some("tests")).unwrap();
        assert_eq!(
            prompt,
            format!(
                "{IN_PLACE_SUMMARY_PREAMBLE}<previous-summary>\n## Goal\nold\n</previous-summary>\n\n{UPDATE_SUMMARIZATION_PROMPT}\n\nAdditional focus: tests"
            )
        );
        // A split turn now also supports a single cache-friendly in-place summary;
        // nothing to summarize still yields None.
        let split = preparation(
            messages,
            vec![ProviderMessage::user("prefix")],
            true,
            None,
            1_000,
        );
        let (split_prompt, _) = split
            .in_place_summary_prompt(None)
            .expect("split turn supports cache-friendly in-place summary");
        assert!(split_prompt.contains("Turn Context (split turn)"));
        let empty = preparation(Vec::new(), Vec::new(), false, None, 1_000);
        assert!(empty.in_place_summary_prompt(None).is_none());
    }

    #[test]
    fn an_update_prompt_carries_the_previous_summary() {
        let messages = [ProviderMessage::user("more work")];
        let request = build_history_summary_request(&messages, 16_384, None, Some("## Goal\nold"));
        assert_eq!(
            request.prompt,
            format!(
                "<conversation>\n[User]: more work\n</conversation>\n\n<previous-summary>\n## Goal\nold\n</previous-summary>\n\n{UPDATE_SUMMARIZATION_PROMPT}"
            )
        );
    }

    #[test]
    fn an_oversized_conversation_is_bounded_head_and_tail_only_when_needed() {
        let text = format!("{}{}", "α".repeat(400), "ω".repeat(400));
        let messages = [ProviderMessage::user(text)];
        let request = build_history_summary_request(&messages, 100, None, Some("old"));

        let mut fits = request.clone();
        fits.bound_conversation(request.prompt.len());
        assert_eq!(fits, request);

        let limit = request.prompt.len() - 300;
        let mut bounded = request.clone();
        bounded.bound_conversation(limit);
        assert!(bounded.prompt.len() <= limit);
        assert!(bounded.prompt.contains("...[conversation bounded]..."));
        assert!(bounded.prompt.starts_with("<conversation>\n[User]: α"));
        assert!(bounded
            .prompt
            .contains("ω\n</conversation>\n\n<previous-summary>\nold\n"));
        assert!(bounded.prompt.ends_with(UPDATE_SUMMARIZATION_PROMPT));
        assert!(bounded.conversation_bytes() < request.conversation_bytes());

        // The fixed parts alone over the limit leave only the marker.
        let mut hopeless = request;
        hopeless.bound_conversation(10);
        assert!(hopeless
            .prompt
            .starts_with("<conversation>\n\n...[conversation bounded]...\n\n</conversation>"));
    }

    #[test]
    fn custom_instructions_are_appended_as_additional_focus() {
        let messages = [ProviderMessage::user("x")];
        let first = build_history_summary_request(&messages, 100, Some("auth flow"), None);
        assert!(first.prompt.ends_with(&format!(
            "{SUMMARIZATION_PROMPT}\n\nAdditional focus: auth flow"
        )));
        let update = build_history_summary_request(&messages, 100, Some("auth flow"), Some("p"));
        assert!(update.prompt.ends_with(&format!(
            "{UPDATE_SUMMARIZATION_PROMPT}\n\nAdditional focus: auth flow"
        )));
    }

    #[test]
    fn empty_instructions_and_summaries_count_as_absent() {
        let messages = [ProviderMessage::user("x")];
        let request = build_history_summary_request(&messages, 100, Some(""), Some(""));
        assert_eq!(
            request,
            build_history_summary_request(&messages, 100, None, None)
        );
        assert!(!request.prompt.contains("previous-summary"));
        assert!(!request.prompt.contains("Additional focus"));
    }

    #[test]
    fn prompts_keep_pis_wording() {
        assert!(
            SUMMARIZATION_SYSTEM_PROMPT.starts_with("You are a context summarization assistant.")
        );
        assert!(SUMMARIZATION_SYSTEM_PROMPT.ends_with("ONLY output the structured summary."));
        assert!(
            SUMMARIZATION_PROMPT.starts_with("The messages above are a conversation to summarize.")
        );
        assert!(SUMMARIZATION_PROMPT.contains("## Constraints & Preferences"));
        assert!(SUMMARIZATION_PROMPT.ends_with(
            "Keep each section concise. Preserve exact file paths, function names, and error messages."
        ));
        assert!(UPDATE_SUMMARIZATION_PROMPT.starts_with(
            "The messages above are NEW conversation messages to incorporate into the existing summary provided in <previous-summary> tags.\n\nUpdate the existing structured summary with new information. RULES:\n- PRESERVE all existing information from the previous summary\n"
        ));
        assert!(UPDATE_SUMMARIZATION_PROMPT
            .contains("- [x] [Include previously done items AND newly completed items]"));
        assert!(UPDATE_SUMMARIZATION_PROMPT.ends_with(
            "Keep each section concise. Preserve exact file paths, function names, and error messages."
        ));
        assert!(TURN_PREFIX_SUMMARIZATION_PROMPT.starts_with(
            "The messages above are earlier context from an ongoing conversation. Later messages are stored separately and do not need to be reconstructed.\n\n"
        ));
        assert!(TURN_PREFIX_SUMMARIZATION_PROMPT.ends_with(
            "Only summarize information explicitly present above. Do not infer or recreate later messages."
        ));
        assert_eq!(
            COMPACTION_SUMMARY_PREFIX,
            "The conversation history before this point was compacted into the following summary:\n\n<summary>\n"
        );
        assert_eq!(COMPACTION_SUMMARY_SUFFIX, "\n</summary>");
    }

    // Pi: compaction-summary-reasoning.test.ts
    #[test]
    fn a_split_turn_without_history_skips_the_history_call_and_keeps_the_previous_summary() {
        let messages = vec![ProviderMessage::user("Summarize this.")];
        let preparation = preparation(
            Vec::new(),
            messages,
            true,
            Some("previous checkpoint"),
            2000,
        );
        let requests = preparation.summary_requests(None);

        assert_eq!(requests.history, None);
        let turn_prefix = requests.turn_prefix.expect("turn prefix call");
        assert!(turn_prefix
            .prompt
            .contains("# Conversation\n[User]: Summarize this."));
        assert!(turn_prefix.prompt.contains(
            "# Instructions\nThe messages above are earlier context from an ongoing conversation."
        ));
        let summary = preparation
            .assemble_summary(None, Some("turn text"))
            .unwrap();
        assert_eq!(
            summary,
            "previous checkpoint\n\n---\n\n**Turn Context (split turn):**\n\nturn text"
        );
    }

    #[test]
    fn a_split_turn_without_any_history_uses_the_placeholder() {
        let preparation = preparation(
            Vec::new(),
            vec![ProviderMessage::user("q")],
            true,
            None,
            2000,
        );
        assert_eq!(
            preparation.assemble_summary(None, Some("turn")).unwrap(),
            "No prior history.\n\n---\n\n**Turn Context (split turn):**\n\nturn"
        );
    }

    #[test]
    fn a_split_turn_merges_history_and_turn_prefix_with_pis_separator() {
        let preparation = preparation(
            vec![ProviderMessage::user("old")],
            vec![ProviderMessage::user("q")],
            true,
            None,
            2000,
        );
        let requests = preparation.summary_requests(Some("focus"));
        let history = requests.history.expect("history call");
        assert!(history.prompt.contains("[User]: old"));
        assert!(history.prompt.ends_with("Additional focus: focus"));
        // Custom instructions apply to the history call only.
        assert!(!requests
            .turn_prefix
            .unwrap()
            .prompt
            .contains("Additional focus"));
        assert_eq!(
            preparation
                .assemble_summary(Some("## Goal\nhistory"), Some("## Original Request\nturn"))
                .unwrap(),
            "## Goal\nhistory\n\n---\n\n**Turn Context (split turn):**\n\n## Original Request\nturn"
        );
        assert_eq!(
            merge_split_turn_summary("a", "b"),
            "a\n\n---\n\n**Turn Context (split turn):**\n\nb"
        );
    }

    #[test]
    fn a_plain_compaction_has_one_history_call_and_needs_its_text() {
        let preparation = preparation(
            vec![ProviderMessage::user("old")],
            Vec::new(),
            false,
            None,
            2000,
        );
        let requests = preparation.summary_requests(None);
        assert!(requests.history.is_some());
        assert_eq!(requests.turn_prefix, None);
        assert_eq!(
            preparation.assemble_summary(Some("text"), None).unwrap(),
            "text"
        );
        assert!(preparation.assemble_summary(None, None).is_err());
    }

    #[test]
    fn a_split_turn_needs_both_answers() {
        let preparation = preparation(
            vec![ProviderMessage::user("old")],
            vec![ProviderMessage::user("q")],
            true,
            None,
            2000,
        );
        assert!(preparation.assemble_summary(None, Some("t")).is_err());
        assert!(preparation.assemble_summary(Some("h"), None).is_err());
    }

    #[test]
    fn a_split_flag_without_prefix_messages_is_a_plain_compaction() {
        let preparation = preparation(
            vec![ProviderMessage::user("old")],
            Vec::new(),
            true,
            None,
            2000,
        );
        let requests = preparation.summary_requests(None);
        assert!(requests.history.is_some() && requests.turn_prefix.is_none());
        assert_eq!(preparation.assemble_summary(Some("h"), None).unwrap(), "h");
    }

    #[test]
    fn output_caps_are_a_share_of_the_reserve() {
        let messages = [ProviderMessage::user("x")];
        assert_eq!(
            build_history_summary_request(&messages, 16_384, None, None).max_output_tokens,
            13_107
        );
        assert_eq!(
            build_turn_prefix_summary_request(&messages, 16_384).max_output_tokens,
            8_192
        );
        // Pi's clamp to the model output cap happens on the wire request
        // (tests/provider_http.rs), not here.
        assert_eq!(
            build_history_summary_request(&messages, 1_000, None, None).max_output_tokens,
            800
        );
    }

    #[test]
    fn summary_messages_round_trip() {
        let message = compaction_summary_message("## Goal\nx");
        assert_eq!(message.role, "user");
        assert_eq!(
            message.content,
            "The conversation history before this point was compacted into the following summary:\n\n<summary>\n## Goal\nx\n</summary>"
        );
        assert_eq!(compaction_summary_text(&message), Some("## Goal\nx"));
        assert_eq!(
            compaction_summary_text(&ProviderMessage::user("hello")),
            None
        );
        let mut assistant = message.clone();
        assistant.role = "assistant".into();
        assert_eq!(compaction_summary_text(&assistant), None);
        assert_eq!(
            last_compaction_summary_index(&[
                ProviderMessage::user("a"),
                message,
                ProviderMessage::user("b")
            ]),
            Some(1)
        );
    }

    #[test]
    fn a_kept_duplicate_pointer_whose_original_was_summarized_away_is_rewritten() {
        let pointer = "[duplicate read result omitted; identical output already in context]";
        let messages = vec![
            ProviderMessage::user("task"),
            ProviderMessage::tool("read", "c1", "full file output"),
            ProviderMessage::assistant("noted", Vec::new()),
            ProviderMessage::user("again"),
            ProviderMessage::tool("read", "c2", pointer),
            ProviderMessage::assistant("done", Vec::new()),
        ];
        // The cut falls between the original result and its pointer.
        let compacted = apply_compaction(&messages, 3, "S");
        let rewritten = &compacted[2];
        assert_eq!(rewritten.role, "tool");
        assert!(rewritten.content.starts_with(DUPLICATE_POINTER_PREFIX));
        assert!(rewritten.content.contains("compacted away"));
        assert_ne!(rewritten.content, pointer);
        // The journal still recorded the original pointer.
        assert_eq!(rewritten.recorded_content.as_deref(), Some(pointer));
        // Compacting again leaves the note as it is.
        let again = apply_compaction(&compacted, 1, "S2");
        assert_eq!(again[2].content, rewritten.content);
    }

    #[test]
    fn a_duplicate_pointer_keeps_its_claim_while_a_full_output_is_still_kept() {
        let pointer = "[duplicate read result omitted; identical output already in context]";
        let messages = vec![
            ProviderMessage::user("task"),
            ProviderMessage::tool("read", "c1", "full file output"),
            ProviderMessage::tool("read", "c2", pointer),
            ProviderMessage::tool("grep", "c3", pointer.replace("read", "grep")),
        ];
        let compacted = apply_compaction(&messages, 1, "S");
        // The original `read` is kept, so its pointer stays; the `grep` one
        // has no kept original.
        assert_eq!(compacted[2].content, pointer);
        assert_eq!(compacted[2].recorded_content, None);
        assert!(compacted[3].content.contains("compacted away"));
    }

    #[test]
    fn apply_compaction_keeps_system_messages_and_the_kept_tail() {
        let mut system = ProviderMessage::user("rules");
        system.role = "system".into();
        let messages = [
            system.clone(),
            ProviderMessage::user("old"),
            ProviderMessage::assistant("old answer", Vec::new()),
            ProviderMessage::user("kept"),
            ProviderMessage::assistant("kept answer", Vec::new()),
        ];
        let compacted = apply_compaction(&messages, 3, "S");
        assert_eq!(
            compacted,
            vec![
                system,
                compaction_summary_message("S"),
                messages[3].clone(),
                messages[4].clone()
            ]
        );
    }

    #[test]
    fn compacting_twice_replaces_the_previous_summary() {
        let mut messages = vec![ProviderMessage::user("task")];
        for index in 0..8 {
            messages.push(ProviderMessage::assistant(
                format!("answer {index} {}", "w".repeat(80)),
                Vec::new(),
            ));
            messages.push(ProviderMessage::user(format!(
                "question {index} {}",
                "w".repeat(80)
            )));
        }
        let settings = CompactionSettings {
            keep_recent_tokens: 60,
            ..DEFAULT_COMPACTION_SETTINGS
        };
        let first = prepare_compaction(&messages, &settings, ContextUsage::default()).unwrap();
        let compacted = apply_compaction(&messages, first.first_kept_index, "first");
        assert_eq!(compaction_summary_text(&compacted[0]), Some("first"));

        let mut grown = compacted;
        for index in 0..8 {
            grown.push(ProviderMessage::assistant(
                format!("later answer {index} {}", "z".repeat(80)),
                Vec::new(),
            ));
            grown.push(ProviderMessage::user(format!(
                "later question {index} {}",
                "z".repeat(80)
            )));
        }
        let second = prepare_compaction(&grown, &settings, ContextUsage::default()).unwrap();
        assert_eq!(second.previous_summary.as_deref(), Some("first"));
        assert!(second
            .messages_to_summarize
            .iter()
            .all(|message| compaction_summary_text(message).is_none()));
        let recompacted = apply_compaction(&grown, second.first_kept_index, "second");
        let summaries = recompacted
            .iter()
            .filter(|message| compaction_summary_text(message).is_some())
            .count();
        assert_eq!(summaries, 1);
        assert_eq!(compaction_summary_text(&recompacted[0]), Some("second"));
    }

    #[test]
    fn large_reserve_tokens_clamp_initial_summary_output_caps() {
        let messages = vec![ProviderMessage::user("old")];
        assert_eq!(
            build_history_summary_request(&messages, 200_000, None, None).max_output_tokens,
            INITIAL_HISTORY_SUMMARY_MAX_TOKENS
        );
        assert_eq!(
            build_turn_prefix_summary_request(&messages, 200_000).max_output_tokens,
            INITIAL_TURN_PREFIX_SUMMARY_MAX_TOKENS
        );
        let prep = preparation(messages, vec![ProviderMessage::user("split")], true, None, 200_000);
        let (_, in_place_cap) = prep.in_place_summary_prompt(None).expect("in-place prompt");
        assert_eq!(in_place_cap, INITIAL_IN_PLACE_SUMMARY_MAX_TOKENS);
    }

    #[test]
    fn chunk_merge_summary_request_formats_chunks_and_caps_output() {
        let chunks = vec!["chunk one details".to_owned(), "chunk two details".to_owned()];
        let request = build_chunk_merge_summary_request(
            &chunks,
            200_000,
            Some("keep API decisions"),
            Some("prior summary line"),
        );
        assert_eq!(request.max_output_tokens, INITIAL_HISTORY_SUMMARY_MAX_TOKENS);
        assert!(request.prompt.contains("### Chunk 1/2\nchunk one details"));
        assert!(request.prompt.contains("### Chunk 2/2\nchunk two details"));
        assert!(request.prompt.contains("<previous-summary>\nprior summary line\n</previous-summary>"));
        assert!(request.prompt.ends_with("Additional focus: keep API decisions"));
    }

    #[test]
    fn validate_and_repair_summary_appends_only_missing_files_and_todos() {
        let base = "Implemented API handler in src/api.rs.\nNext: deploy.";
        let unchanged = validate_and_repair_summary(
            base,
            &["src/api.rs".into()],
            &["[in_progress] deploy".into()],
        );
        assert_eq!(unchanged, base);

        let repaired = validate_and_repair_summary(
            base,
            &["src/api.rs".into(), "src/config.rs".into()],
            &["[pending] write integration test".into()],
        );
        assert!(repaired.contains("### Preserved State (auto-verified)"));
        assert!(!repaired.contains("Modified files: src/api.rs,"));
        assert!(repaired.contains("Modified files: src/config.rs"));
        assert!(repaired.contains("Open tasks: [pending] write integration test"));
    }

    #[test]
    fn validate_and_repair_summary_is_idempotent_and_merges_without_duplicate_heading() {
        let base = "Implemented API handler.";
        let first = validate_and_repair_summary(
            base,
            &["src/api.rs".into()],
            &["[in_progress] add tests".into()],
        );
        let second_same = validate_and_repair_summary(
            &first,
            &["src/api.rs".into()],
            &["[in_progress] add tests".into()],
        );
        assert_eq!(second_same, first);

        let second_new = validate_and_repair_summary(
            &first,
            &["src/api.rs".into(), "src/db.rs".into()],
            &[
                "[in_progress] add tests".into(),
                "[pending] run lint".into(),
            ],
        );
        assert_eq!(
            second_new.matches("### Preserved State (auto-verified)").count(),
            1
        );
        assert!(second_new.contains("Modified files: src/api.rs, src/db.rs"));
        assert!(second_new.contains("Open tasks: [in_progress] add tests; [pending] run lint"));
    }

    #[test]
    fn lote1_split_turn_strips_previous_xml_blocks_bounds_short_text_and_repairs_colliding_basenames() {
        // C2: split-turn with empty messages_to_summarize must strip XML blocks from previous_summary.
        let prep = CompactionPreparation {
            first_kept_index: 2,
            messages_to_summarize: Vec::new(),
            turn_prefix_messages: vec![ProviderMessage::user("work")],
            is_split_turn: true,
            tokens_before: 1000,
            previous_summary: Some(
                "Prior summary.\n\n<read-files>\na.rs\n</read-files>\n\n<modified-files>\nb.rs\n</modified-files>".into(),
            ),
            file_ops: FileOperations::new(),
            settings: DEFAULT_COMPACTION_SETTINGS,
        };
        let assembled = prep.assemble_summary(None, Some("Prefix work.")).unwrap();
        assert!(!assembled.contains("<read-files>"), "{assembled}");
        assert!(!assembled.contains("<modified-files>"), "{assembled}");
        assert!(assembled.contains("Prior summary."));

        // C9: bound_conversation never expands a short conversation (< 30 B) past its original length.
        let mut req = SummaryRequest {
            system_prompt: "sys",
            prompt: "prefix [tiny] suffix".into(),
            conversation: 7..13,
            max_output_tokens: 500,
        };
        let orig_len = req.prompt.len();
        req.bound_conversation(10);
        assert_eq!(req.prompt.len(), orig_len);

        // C10: colliding basenames (crates/a/src/mod.rs vs crates/b/src/mod.rs) and blank line after heading.
        let with_blank = "Edited crates/a/src/mod.rs.\n\n### Preserved State (auto-verified)\n\n- Modified files: crates/a/src/mod.rs";
        let repaired = validate_and_repair_summary(
            with_blank,
            &["crates/a/src/mod.rs".into(), "crates/b/src/mod.rs".into()],
            &[],
        );
        assert!(repaired.contains("crates/b/src/mod.rs"), "{repaired}");
        assert_eq!(repaired.matches("- Modified files:").count(), 1, "{repaired}");
    }

    #[test]
    fn pruned_and_elided_outputs_do_not_satisfy_duplicate_pointers() {
        let read_dup = "[duplicate read result omitted; identical output already in context]";
        let search_dup = "[duplicate search result omitted; identical output already in context]";
        let seen = vec![
            ProviderMessage::tool(
                "read",
                "r1",
                "[pruned old read output (2000B); re-read if needed]",
            ),
            ProviderMessage::tool(
                "search",
                "s1",
                "[elided search output (900B; 2 files, 3 hits)]",
            ),
        ];
        let mut tail = vec![
            ProviderMessage::tool("read", "r2", read_dup),
            ProviderMessage::tool("search", "s2", search_dup),
        ];
        rewrite_stale_duplicate_pointers_after(&seen, &mut tail);
        assert!(tail[0].content.contains("compacted away"), "{}", tail[0].content);
        assert!(tail[1].content.contains("compacted away"), "{}", tail[1].content);

        let mut inline = vec![
            ProviderMessage::tool(
                "read",
                "r1",
                "[pruned old read output (2000B); re-read if needed]",
            ),
            ProviderMessage::tool(
                "search",
                "s1",
                "[elided search output (900B; 2 files, 3 hits)]",
            ),
            ProviderMessage::tool("read", "r2", read_dup),
            ProviderMessage::tool("search", "s2", search_dup),
        ];
        rewrite_stale_duplicate_pointers(&mut inline);
        assert!(
            inline[2].content.contains("compacted away"),
            "{}",
            inline[2].content
        );
        assert!(
            inline[3].content.contains("compacted away"),
            "{}",
            inline[3].content
        );
    }
}
