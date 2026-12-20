use super::*;

pub(super) use crate::context::DUPLICATE_POINTER_PREFIX;

pub(super) fn duplicate_pointer(tool_name: &str) -> String {
    format!(
        "{DUPLICATE_POINTER_PREFIX}{tool_name} result omitted; identical output already in context]"
    )
}

pub(super) fn tool_output_already_in_context(
    messages: &[ProviderMessage],
    tool_name: &str,
    output: &str,
) -> bool {
    // Consult the actual retained history, including resumed turns. A summary
    // or another omission marker is not a replacement for the original result.
    !output.starts_with(DUPLICATE_POINTER_PREFIX)
        && messages.iter().rev().any(|message| {
            message.role == "tool"
                && message.name.as_deref() == Some(tool_name)
                && message.content_blocks.is_empty()
                && message.content == output
        })
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct ElisionStats {
    pub(super) elided: u32,
    pub(super) original_bytes: u64,
    pub(super) emitted_bytes: u64,
}

pub(super) fn tool_call_path(arguments: &str) -> Option<(String, String)> {
    let raw = serde_json::from_str::<PathOnly>(arguments).ok()?.0?;
    let key = crate::tools::path_identity(Path::new(&raw));
    (!key.is_empty()).then_some((key, raw))
}

/// The string `path` of a JSON object argument (last duplicate wins, any other
/// type is `None`), read without building a `Value` of the whole argument: a
/// historical `write` carries its full content.
struct PathOnly(Option<String>);

impl<'de> serde::Deserialize<'de> for PathOnly {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::{IgnoredAny, MapAccess, SeqAccess, Visitor};

        struct IsPath(bool);
        impl<'de> Visitor<'de> for IsPath {
            type Value = Self;
            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("an object key")
            }
            fn visit_str<E: serde::de::Error>(self, key: &str) -> Result<Self, E> {
                Ok(Self(key == "path"))
            }
        }
        impl<'de> serde::Deserialize<'de> for IsPath {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                deserializer.deserialize_str(Self(false))
            }
        }

        struct StringOrOther(Option<String>);
        impl<'de> Visitor<'de> for StringOrOther {
            type Value = Self;
            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("any JSON value")
            }
            fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<Self, E> {
                Ok(Self(Some(text.to_owned())))
            }
            fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self, E> {
                Ok(Self(None))
            }
            fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self, E> {
                Ok(Self(None))
            }
            fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self, E> {
                Ok(Self(None))
            }
            fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self, E> {
                Ok(Self(None))
            }
            fn visit_unit<E: serde::de::Error>(self) -> Result<Self, E> {
                Ok(Self(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(Self(None))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self, A::Error> {
                while map.next_key::<IgnoredAny>()?.is_some() {
                    map.next_value::<IgnoredAny>()?;
                }
                Ok(Self(None))
            }
        }
        impl<'de> serde::Deserialize<'de> for StringOrOther {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                deserializer.deserialize_any(Self(None))
            }
        }

        struct Object;
        impl<'de> Visitor<'de> for Object {
            type Value = PathOnly;
            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("a JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<PathOnly, A::Error> {
                let mut path = None;
                while let Some(IsPath(is_path)) = map.next_key()? {
                    if is_path {
                        path = map.next_value::<StringOrOther>()?.0;
                    } else {
                        map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(PathOnly(path))
            }
        }
        deserializer.deserialize_map(Object)
    }
}

/// Replace retained tool outputs whose evidence a later mutation of the same
/// path provably superseded. A `read` observed before a successful whole-file
/// `write` describes bytes that no longer exist; a failed write/patch recovery
/// body embeds the old file and is dead weight once any later mutation of that
/// path succeeded. Only live wire content is elided — durable entries keep the
/// full output — and the pointer never outlives its usefulness (reads after
/// the last write and the mutation's own success result are preserved).
pub(super) fn elide_superseded_tool_outputs(messages: &mut [ProviderMessage]) -> ElisionStats {
    let plan = plan_elisions(messages);
    apply_elisions(messages, plan)
}

/// [`elide_superseded_tool_outputs`] for a history the provider already caches.
/// Rewriting a message changes the request from there on, so the rewrite is
/// made only when the bytes it saves outweigh the invalidated tail multiplied
/// by `write_penalty` (1 for uncached adapters; higher when cache writes cost
/// multiples of cache reads).
#[cfg(test)]
pub(super) fn elide_superseded_tool_outputs_if_it_pays(
    messages: &mut [ProviderMessage],
) -> ElisionStats {
    elide_superseded_tool_outputs_with_penalty(messages, 1)
}

pub(super) fn elide_superseded_tool_outputs_with_penalty(
    messages: &mut [ProviderMessage],
    write_penalty: usize,
) -> ElisionStats {
    let plan = plan_elisions(messages);
    if plan.is_empty() {
        return ElisionStats::default();
    }
    debug_assert!(plan.windows(2).all(|w| w[0].index < w[1].index));
    // Precompute wire bytes from the tail so every suffix `plan[k..]` can be
    // evaluated in O(1), eliding the largest profitable suffix without
    // invalidating a huge cached tail because of one older entry.
    let mut suffix_wire_bytes = vec![0_usize; messages.len() + 1];
    for index in (0..messages.len()).rev() {
        let message = &messages[index];
        let msg_bytes = message.content.len()
            + message
                .content_blocks
                .iter()
                .map(content_block_bytes)
                .sum::<usize>()
            + message
                .tool_calls
                .iter()
                .map(|call| super::mode::wire_argument_bytes(messages, index, call))
                .sum::<usize>()
            + message_reasoning_bytes(message);
        suffix_wire_bytes[index] = suffix_wire_bytes[index + 1].saturating_add(msg_bytes);
    }
    let mut remaining_saved: usize = plan
        .iter()
        .map(|planned| messages[planned.index].content.len() - planned.pointer.len())
        .sum();
    let penalty = write_penalty.max(1);
    let chosen_start = plan.iter().enumerate().find_map(|(k, planned)| {
        let invalidated = suffix_wire_bytes[planned.index + 1];
        if remaining_saved >= invalidated.saturating_mul(penalty) {
            Some(k)
        } else {
            remaining_saved -= messages[planned.index].content.len() - planned.pointer.len();
            None
        }
    });
    let Some(start) = chosen_start else {
        return ElisionStats::default();
    };
    apply_elisions(messages, plan.into_iter().skip(start).collect())
}

fn content_block_bytes(block: &crate::provider::ProviderContentBlock) -> usize {
    use crate::provider::ProviderContentBlock as Block;
    match block {
        Block::Text(text) => text.len(),
        Block::Image { media_type, data }
        | Block::Audio { media_type, data }
        | Block::File { media_type, data } => media_type.len() + data.len(),
        Block::Unsupported { kind } => kind.len(),
    }
}

/// A tool message and the pointer that replaces its content.
struct PlannedElision {
    index: usize,
    pointer: String,
}

/// Whether an output looks like a failure/recovery notice rather than fresh
/// superseding evidence.
fn is_error_like_tool_output(output: &str) -> bool {
    let trimmed = output.trim_start();
    let Some(first_line) = trimmed.lines().next() else {
        return true;
    };
    let lower = first_line.to_ascii_lowercase();
    lower.starts_with("error:")
        || lower.starts_with("failed")
        || lower.starts_with("invalid ")
        || lower.starts_with("[no output]")
        || lower.contains("does not exist")
        || lower.contains("is a directory")
        || lower.contains("not allowed")
        || lower.contains("timed out")
        || lower.contains("cancelled")
        || lower.contains("not available")
        || lower.contains("permission denied")
}

fn is_exact_superseding_tool(name: &str) -> bool {
    matches!(name, "read" | "list" | "search")
}

/// The rewrites [`elide_superseded_tool_outputs`] makes, in history order.
fn plan_elisions(messages: &[ProviderMessage]) -> Vec<PlannedElision> {
    // Call ids are only unique within one assistant turn (providers recycle
    // short ids), so a tool message resolves against the assistant before it.
    let mut call_paths = vec![None::<(String, String)>; messages.len()];
    let mut extra_patch_paths = std::collections::HashMap::<usize, Vec<String>>::new();
    let mut exact_calls = vec![None::<(&str, &str)>; messages.len()];
    // Per id, the calls of the turn in order: a provider that repeats an id
    // inside one turn answers them in the same order.
    type TurnCallEntry<'a> = (
        Option<(String, String)>,
        Option<(&'a str, &'a str)>,
        Option<Vec<String>>,
    );
    let mut turn_calls = std::collections::HashMap::<
        &str,
        std::collections::VecDeque<TurnCallEntry<'_>>,
    >::new();
    for (index, message) in messages.iter().enumerate() {
        match message.role.as_str() {
            "assistant" => {
                turn_calls.clear();
                for call in &message.tool_calls {
                    // A shell call is keyed by its canonical argv when free of
                    // shell metacharacters/quoting; the NUL keeps that key apart
                    // from every path identity.
                    let key = if call.name == "shell" {
                        Some((canonical_shell_key(&call.arguments), String::new()))
                    } else {
                        tool_call_path(&call.arguments)
                    };
                    let extra = (call.name == "patch" && call.arguments.contains("\"files\""))
                        .then(|| patch_extra_path_keys(&call.arguments))
                        .filter(|v| !v.is_empty());
                    let exact = is_exact_superseding_tool(&call.name)
                        .then_some((call.name.as_str(), call.arguments.as_str()));
                    turn_calls
                        .entry(call.id.as_str())
                        .or_default()
                        .push_back((key, exact, extra));
                }
            }
            "tool" => {
                if let Some((path_key, exact_key, extra)) = message
                    .tool_call_id
                    .as_deref()
                    .and_then(|call_id| turn_calls.get_mut(call_id))
                    .and_then(|calls| {
                        if calls.len() > 1 {
                            calls.pop_front()
                        } else {
                            calls.front().cloned()
                        }
                    })
                {
                    call_paths[index] = path_key;
                    exact_calls[index] = exact_key;
                    if let Some(extra) = extra {
                        extra_patch_paths.insert(index, extra);
                    }
                }
            }
            _ => {}
        }
    }
    let mut latest_write = std::collections::HashMap::<String, usize>::new();
    let mut latest_full_read = std::collections::HashMap::<String, usize>::new();
    let mut read_pointer = std::collections::HashMap::<String, usize>::new();
    let mut latest_mutation = std::collections::HashMap::<String, usize>::new();
    let mut latest_shell = std::collections::HashMap::<String, usize>::new();
    // The latest result of a command that is a pointer to an earlier run.
    let mut shell_pointer = std::collections::HashMap::<String, usize>::new();
    let mut latest_list = std::collections::HashMap::<String, usize>::new();
    let mut list_pointer = std::collections::HashMap::<String, usize>::new();
    let mut latest_exact = std::collections::HashMap::<(&str, &str), usize>::new();
    let mut exact_pointer = std::collections::HashMap::<(&str, &str), usize>::new();
    for (index, message) in messages.iter().enumerate() {
        if message.role != "tool" || !message.content_blocks.is_empty() {
            continue;
        }
        if let Some((name, args)) = exact_calls[index] {
            if message.name.as_deref() == Some(name) {
                if message.content.starts_with(DUPLICATE_POINTER_PREFIX) {
                    exact_pointer.insert((name, args), index);
                } else if !message.content.is_empty()
                    && !message.content.starts_with(SUPERSEDED_OUTPUT_PREFIX)
                    && !message.content.starts_with(PRUNED_OLD_OUTPUT_PREFIX)
                    && !write_output_is_recovery(&message.content)
                    && !is_error_like_tool_output(&message.content)
                {
                    latest_exact.insert((name, args), index);
                }
            }
        }
        let Some((key, _)) = &call_paths[index] else {
            continue;
        };
        match message.name.as_deref() {
            Some("write") if message.content.starts_with("written ") => {
                latest_write.insert(key.clone(), index);
                latest_mutation.insert(key.clone(), index);
            }
            Some("patch") if super::mode::is_patch_success_output(&message.content) => {
                latest_mutation.insert(key.clone(), index);
                if let Some(extras) = extra_patch_paths.get(&index) {
                    for extra in extras {
                        latest_mutation.insert(extra.clone(), index);
                    }
                }
            }
            Some("read") => {
                if message.content.starts_with(DUPLICATE_POINTER_PREFIX)
                    || message.content.starts_with("[diff vs earlier read")
                    || message.content.starts_with("[delta since previous read")
                {
                    read_pointer.insert(key.clone(), index);
                } else if !message.content.is_empty()
                    && !message.content.starts_with(SUPERSEDED_OUTPUT_PREFIX)
                    && !message.content.starts_with(PRUNED_OLD_OUTPUT_PREFIX)
                    && !is_error_like_tool_output(&message.content)
                    && exact_calls[index].is_some_and(|(_, args)| is_full_read_call(args))
                    && !message.content.contains("\n[showing lines ")
                    && !message.content.starts_with("[smart read:")
                    && !message.content.ends_with("\n[truncated]")
                {
                    latest_full_read.insert(key.clone(), index);
                }
            }
            Some("list") => {
                if message.content.starts_with(DUPLICATE_POINTER_PREFIX) {
                    list_pointer.insert(key.clone(), index);
                } else if !message.content.is_empty()
                    && !message.content.starts_with(SUPERSEDED_OUTPUT_PREFIX)
                    && !message.content.starts_with(PRUNED_OLD_OUTPUT_PREFIX)
                    && !is_error_like_tool_output(&message.content)
                {
                    latest_list.insert(key.clone(), index);
                }
            }
            // A duplicate pointer stands for one of the earlier runs: they stay.
            Some("shell") if message.content.starts_with(DUPLICATE_POINTER_PREFIX) => {
                shell_pointer.insert(key.clone(), index);
            }
            // Only a run that finished (not timed out or cancelled) supersedes.
            Some("shell") if shell_completed_status(&message.content).is_some() => {
                latest_shell.insert(key.clone(), index);
            }
            _ => {}
        }
    }
    if latest_write.is_empty()
        && latest_full_read.is_empty()
        && latest_mutation.is_empty()
        && latest_shell.is_empty()
        && latest_list.is_empty()
        && latest_exact.is_empty()
    {
        return Vec::new();
    }
    let mut plan = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        if message.role != "tool"
            || !message.content_blocks.is_empty()
            || message.content.starts_with(DUPLICATE_POINTER_PREFIX)
            || message.content.starts_with(SUPERSEDED_OUTPUT_PREFIX)
            || message.content.starts_with(PRUNED_OLD_OUTPUT_PREFIX)
        {
            continue;
        }
        let name = message.name.as_deref().unwrap_or("");
        let pointer = match (name, &call_paths[index]) {
            ("read", Some((key, raw)))
                if latest_write.get(key).is_some_and(|&later| later > index) =>
            {
                format!(
                    "[superseded read output elided; {raw} was overwritten by a later write]",
                    raw = raw.as_str()
                )
            }
            ("read", Some((key, raw)))
                if latest_full_read.get(key).is_some_and(|&later| later > index)
                    && !read_pointer.get(key).is_some_and(|&later| later > index) =>
            {
                format!(
                    "[superseded read output elided; {raw} was read in full later]",
                    raw = raw.as_str()
                )
            }
            ("patch", Some((key, raw)))
                if super::mode::is_patch_success_output(&message.content)
                    && message.content.len() > 256
                    && latest_write.get(key).is_some_and(|&later| later > index) =>
            {
                format!(
                    "[superseded patch output elided; {raw} was overwritten by a later write]",
                    raw = raw.as_str()
                )
            }
            ("write" | "patch", Some((key, raw)))
                if write_output_is_recovery(&message.content)
                    && latest_mutation.get(key).is_some_and(|&later| later > index) =>
            {
                format!(
                    "[superseded {name} failure output elided; {raw} was updated by a later mutation]",
                    raw = raw.as_str()
                )
            }
            ("list", Some((key, raw)))
                if latest_list.get(key).is_some_and(|&later| later > index)
                    && !list_pointer.get(key).is_some_and(|&later| later > index) =>
            {
                format!(
                    "[superseded list output elided; {raw} was listed again later]",
                    raw = raw.as_str()
                )
            }
            // The same command ran again later: only the latest run describes
            // the workspace. The status stays in the pointer as a record of the
            // attempt, behind the prefix every consumer of pointers knows.
            ("shell", Some((key, _)))
                if latest_shell.get(key).is_some_and(|&later| later > index)
                    && !shell_pointer.get(key).is_some_and(|&later| later > index) =>
            {
                match shell_status(&message.content) {
                    Some(status) => format!(
                        "[superseded shell output elided; {status}; the same command ran again later]"
                    ),
                    None => continue,
                }
            }
            _ => match exact_calls[index] {
                Some((exact_name, exact_args))
                    if exact_name == name
                        && latest_exact
                            .get(&(exact_name, exact_args))
                            .is_some_and(|&later| later > index)
                        && !exact_pointer
                            .get(&(exact_name, exact_args))
                            .is_some_and(|&later| later > index) =>
                {
                    format!("[superseded {name} output elided; the same call ran again later]")
                }
                _ => continue,
            },
        };
        if pointer.len() < message.content.len() {
            plan.push(PlannedElision { index, pointer });
        }
    }
    plan
}

fn apply_elisions(messages: &mut [ProviderMessage], plan: Vec<PlannedElision>) -> ElisionStats {
    let mut stats = ElisionStats::default();
    for PlannedElision { index, pointer } in plan {
        let message = &mut messages[index];
        stats.elided = stats.elided.saturating_add(1);
        stats.original_bytes = stats
            .original_bytes
            .saturating_add(u64::try_from(message.content.len()).unwrap_or(u64::MAX));
        stats.emitted_bytes = stats
            .emitted_bytes
            .saturating_add(u64::try_from(pointer.len()).unwrap_or(u64::MAX));
        message
            .recorded_content
            .get_or_insert_with(|| Arc::from(message.content.as_str()));
        message.content = pointer;
    }
    stats
}

/// The status of a shell run that finished with an exit code: not a timeout, a
/// cancellation or a run without one (`exit n/a`).
fn shell_completed_status(output: &str) -> Option<&str> {
    shell_status(output).filter(|status| {
        !status.contains('·')
            && status
                .strip_prefix("exit ")
                .is_some_and(|code| code.trim().parse::<i64>().is_ok())
    })
}

/// The status header of a completed shell result (`exit 0`, `exit 1 · timed out`).
fn shell_status(output: &str) -> Option<&str> {
    output
        .lines()
        .next()
        .filter(|line| line.starts_with("exit "))
}

fn patch_extra_path_keys(arguments: &str) -> Vec<String> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(arguments) else {
        return Vec::new();
    };
    let Some(files) = value.get("files").and_then(serde_json::Value::as_array) else {
        return Vec::new();
    };
    files
        .iter()
        .filter_map(|item| item.get("path").and_then(serde_json::Value::as_str))
        .map(|raw| crate::tools::path_identity(Path::new(raw)))
        .filter(|key| !key.is_empty())
        .collect()
}

fn canonical_shell_key(arguments: &str) -> String {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(arguments) else {
        return format!("\0{arguments}");
    };
    let Some(command) = value.get("command").and_then(serde_json::Value::as_str) else {
        return format!("\0{arguments}");
    };
    if let Some(args) = value.get("args") {
        let Some(items) = args.as_array() else {
            return format!("\0{arguments}");
        };
        let mut key = String::with_capacity(1 + command.len() + items.len() * 8);
        key.push('\0');
        key.push_str(command);
        for item in items {
            let Some(s) = item.as_str() else {
                return format!("\0{arguments}");
            };
            key.push('\0');
            key.push_str(s);
        }
        return key;
    }
    let has_meta_or_quote = command.bytes().any(|b| {
        matches!(
            b,
            b';' | b'|' | b'&' | b'>' | b'<' | b'`' | b'$' | b'\n' | b'\r' | b'\'' | b'"'
                | b'\\' | b'*' | b'?' | b'[' | b']' | b'~'
        )
    });
    if has_meta_or_quote {
        return format!("\0{arguments}");
    }
    let mut tokens = command.split_whitespace();
    let Some(first) = tokens.next() else {
        return format!("\0{arguments}");
    };
    let mut key = String::with_capacity(1 + command.len());
    key.push('\0');
    key.push_str(first);
    for tok in tokens {
        key.push('\0');
        key.push_str(tok);
    }
    key
}

pub(super) fn truncate_result(output: &str, max_bytes: usize) -> String {
    if output.len() <= max_bytes {
        return output.to_owned();
    }
    const MARKER: &str = "\n[truncated]";
    // The marker counts against the limit; below its size it is dropped.
    let (mut end, marker) = match max_bytes.checked_sub(MARKER.len()) {
        Some(budget) => (budget, MARKER),
        None => (max_bytes, ""),
    };
    while !output.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{marker}", &output[..end])
}

/// The tool-result sizes a history that still exceeds the window after
/// compaction is cut to, one step at a time.
const FIT_TOOL_RESULT_BYTES: [usize; 4] = [16 * 1024, 4 * 1024, 1024, 256];

const EARLIER_IMAGE_ELIDED_NOTE: &str = "[earlier image elided]";

/// Elides `ProviderContentBlock::Image` blocks on a `role == "tool"` message,
/// preserving the original blocks in `recorded_content_blocks` and original
/// text in `recorded_content`.
fn elide_tool_message_images(message: &mut ProviderMessage) -> Option<(u64, u64)> {
    if message.role != "tool"
        || !message
            .content_blocks
            .iter()
            .any(|block| matches!(block, crate::provider::ProviderContentBlock::Image { .. }))
    {
        return None;
    }
    let original_content_len = message.content.len() as u64;
    let removed_image_bytes: u64 = message
        .content_blocks
        .iter()
        .filter(|block| matches!(block, crate::provider::ProviderContentBlock::Image { .. }))
        .map(|block| content_block_bytes(block) as u64)
        .sum();
    message
        .recorded_content_blocks
        .get_or_insert_with(|| message.content_blocks.clone());
    message
        .recorded_content
        .get_or_insert_with(|| std::sync::Arc::from(message.content.as_str()));
    message
        .content_blocks
        .retain(|block| !matches!(block, crate::provider::ProviderContentBlock::Image { .. }));
    if !message.content.contains(EARLIER_IMAGE_ELIDED_NOTE) {
        if !message.content.is_empty() && !message.content.ends_with('\n') {
            message.content.push('\n');
        }
        message.content.push_str(EARLIER_IMAGE_ELIDED_NOTE);
    }
    Some((
        original_content_len.saturating_add(removed_image_bytes),
        message.content.len() as u64,
    ))
}

fn elide_earlier_tool_images(messages: &mut [ProviderMessage]) -> ElisionStats {
    let latest_user = messages
        .iter()
        .rposition(|message| message.role == "user")
        .unwrap_or(0);
    let mut stats = ElisionStats::default();
    for message in &mut messages[..latest_user] {
        if let Some((original_bytes, emitted_bytes)) = elide_tool_message_images(message) {
            stats.elided = stats.elided.saturating_add(1);
            stats.original_bytes = stats.original_bytes.saturating_add(original_bytes);
            stats.emitted_bytes = stats.emitted_bytes.saturating_add(emitted_bytes);
        }
    }
    if stats.elided > 0 {
        return stats;
    }
    // Single-prompt multi-turn tool loop: `latest_user == 0` leaves `..0` empty.
    // Elide tool images from all completed tool turns before the last assistant
    // message (keeping only the latest tool batch the model has not yet seen).
    let Some(last_assistant) = messages
        .iter()
        .rposition(|message| message.role == "assistant")
    else {
        return stats;
    };
    for message in &mut messages[..last_assistant] {
        if let Some((original_bytes, emitted_bytes)) = elide_tool_message_images(message) {
            stats.elided = stats.elided.saturating_add(1);
            stats.original_bytes = stats.original_bytes.saturating_add(original_bytes);
            stats.emitted_bytes = stats.emitted_bytes.saturating_add(emitted_bytes);
        }
    }
    stats
}

/// One step towards a history that fits the context window: first the
/// reasoning of every assistant message but the last (whose opaque state a
/// live continuation needs), then earlier tool-result images before the latest
/// user turn, then tool results cut to ever smaller sizes.
/// `step` advances past steps that change nothing; `None` once none is left.
/// The journal keeps each original (`recorded_content`, `recorded_content_blocks`).
pub(super) fn shrink_history_to_fit(
    messages: &mut [ProviderMessage],
    step: &mut usize,
) -> Option<ElisionStats> {
    while *step <= FIT_TOOL_RESULT_BYTES.len() + 1 {
        let current = *step;
        *step += 1;
        let stats = if current == 0 {
            drop_earlier_reasoning(messages)
        } else if current == 1 {
            elide_earlier_tool_images(messages)
        } else {
            cap_tool_results(messages, FIT_TOOL_RESULT_BYTES[current - 2])
        };
        if stats.elided > 0 {
            return Some(stats);
        }
    }
    None
}

fn json_value_estimated_bytes(value: &serde_json::Value) -> usize {
    match value {
        serde_json::Value::Null => 4,
        serde_json::Value::Bool(b) => if *b { 4 } else { 5 },
        serde_json::Value::Number(n) => {
            if n.is_i64() || n.is_u64() {
                8
            } else {
                12
            }
        }
        serde_json::Value::String(s) => s.len().saturating_add(2),
        serde_json::Value::Array(items) => items
            .iter()
            .map(|item| json_value_estimated_bytes(item).saturating_add(1))
            .sum::<usize>()
            .saturating_add(2),
        serde_json::Value::Object(map) => map
            .iter()
            .map(|(k, v)| {
                k.len()
                    .saturating_add(4)
                    .saturating_add(json_value_estimated_bytes(v))
            })
            .sum::<usize>()
            .saturating_add(2),
    }
}

pub(super) fn drop_earlier_reasoning(messages: &mut [ProviderMessage]) -> ElisionStats {
    let last_assistant = messages
        .iter()
        .rposition(|message| message.role == "assistant");
    let mut stats = ElisionStats::default();
    for (index, message) in messages.iter_mut().enumerate() {
        if message.role != "assistant" || Some(index) == last_assistant {
            continue;
        }
        let bytes = message
            .responses_reasoning
            .iter()
            .map(|reasoning| json_value_estimated_bytes(&reasoning.item))
            .sum::<usize>()
            + message.chat_reasoning.as_ref().map_or(0, |reasoning| {
                reasoning.content.len()
                    + reasoning
                        .details
                        .iter()
                        .map(json_value_estimated_bytes)
                        .sum::<usize>()
            });
        if bytes == 0 {
            continue;
        }
        message.responses_reasoning.clear();
        message.chat_reasoning = None;
        stats.elided += 1;
        stats.original_bytes += bytes as u64;
    }
    stats
}

fn cap_tool_results(messages: &mut [ProviderMessage], max_bytes: usize) -> ElisionStats {
    let mut stats = ElisionStats::default();
    for message in messages
        .iter_mut()
        .filter(|message| message.role == "tool" && message.content.len() > max_bytes)
    {
        // Preserve the receipt line of a successful `write` (`written ...;
        // bytes=...; sha256=...; exists=true;`) so `mode::project_call` never
        // re-expands a >4 KiB `write` argument on the wire during overflow.
        let cut = if message.name.as_deref() == Some("write")
            && message.content.starts_with("written ")
        {
            let first_line = message.content.lines().next().unwrap_or("");
            if first_line.contains("; sha256=") && first_line.contains("; exists=true;") {
                let kept_line = first_line.to_owned();
                if kept_line.len() < message.content.len() {
                    kept_line
                } else {
                    continue;
                }
            } else {
                truncate_result(&message.content, max_bytes)
            }
        } else {
            truncate_result(&message.content, max_bytes)
        };
        stats.elided += 1;
        stats.original_bytes += message.content.len() as u64;
        stats.emitted_bytes += cut.len() as u64;
        message
            .recorded_content
            .get_or_insert_with(|| std::sync::Arc::from(message.content.as_str()));
        message.content = cut;
    }
    stats
}

pub(super) fn write_output_is_recovery(output: &str) -> bool {
    output.contains("Current file is below")
        || output.contains("Current file edges are below")
        || output.contains("Suggested unique expected:")
        || output.contains("Closest text is at line")
        || output.contains("Nearest text is around line")
        || output.contains("Example context only for the first match at line ")
}

const MICRO_PRUNE_MIN_BYTES: usize = 512;
const MICRO_PRUNE_COMPACT_MIN_BYTES: usize = 256;
const PRUNED_OLD_OUTPUT_PREFIX: &str = "[pruned old ";
const SUPERSEDED_OUTPUT_PREFIX: &str = "[superseded ";

fn is_full_read_call(arguments: &str) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(arguments) else {
        return false;
    };
    let offset = value.get("offset").and_then(serde_json::Value::as_u64).unwrap_or(1);
    let has_limit = value.get("max_lines").is_some() || value.get("lines").is_some();
    let special = value.get("outline").and_then(serde_json::Value::as_bool).unwrap_or(false)
        || value.get("ranges").is_some_and(|v| !v.is_null())
        || value.get("symbols").is_some_and(|v| !v.is_null());
    offset <= 1 && !has_limit && !special
}

fn is_micro_prunable_read_tool(message: &ProviderMessage) -> bool {
    if message.role != "tool"
        || !message.content_blocks.is_empty()
        || message.content.starts_with(DUPLICATE_POINTER_PREFIX)
        || message.content.starts_with(SUPERSEDED_OUTPUT_PREFIX)
        || message.content.starts_with(PRUNED_OLD_OUTPUT_PREFIX)
        || message.content.contains("\n[pruned old ")
    {
        return false;
    }
    let Some(name) = message.name.as_deref() else {
        return false;
    };
    if matches!(
        name,
        "search" | "list" | "ls" | "subagent" | "history_recall"
    ) {
        return message.content.len() > MICRO_PRUNE_COMPACT_MIN_BYTES;
    }
    if name == "patch" {
        return message.content.len() > MICRO_PRUNE_MIN_BYTES
            && super::mode::is_patch_success_output(&message.content);
    }
    message.content.len() > MICRO_PRUNE_MIN_BYTES
        && (matches!(
            name,
            "read"
                | "grep"
                | "glob"
                | "find"
                | "artifact_read"
                | "mcp"
                | "shell_job"
        ) || name.starts_with("mcp__")
            || (name == "shell" && shell_completed_status(&message.content).is_some()))
}

pub(super) fn summarize_discovery_output(tool_name: &str, content: &str) -> String {
    if tool_name == "search" {
        let mut files = 0usize;
        let mut hits = 0usize;
        let mut files_only_entries = 0usize;
        for line in content.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty()
                || trimmed.starts_with("[showing ")
                || trimmed.starts_with("[search ")
                || (trimmed.starts_with("[pattern ") && trimmed.ends_with(']'))
                || trimmed.starts_with("[Snapshot")
                || trimmed.starts_with("[context ")
                || trimmed.starts_with("[+")
                || trimmed.starts_with("@@")
            {
                continue;
            }
            if trimmed.starts_with('[') && trimmed.ends_with(']') {
                files += 1;
            } else {
                let after_tag = if trimmed.starts_with("[pattern ") {
                    trimmed
                        .split_once("] ")
                        .map(|(_, rest)| rest)
                        .unwrap_or(trimmed)
                } else {
                    trimmed
                };
                if after_tag.starts_with(": ")
                    || after_tag
                        .split_once(": ")
                        .is_some_and(|(p, _)| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
                {
                    hits += 1;
                } else if files == 0 && trimmed.contains(" hit") && trimmed.ends_with(')') {
                    files_only_entries += 1;
                }
            }
        }
        if files > 0 {
            return format!("{files} files, {hits} hits");
        }
        if files_only_entries > 0 {
            return format!("{files_only_entries} files");
        }
        return format!("{} lines", content.lines().count());
    }
    let entries = content
        .lines()
        .filter(|l| {
            let t = l.trim();
            !t.is_empty() && !t.starts_with("[showing ")
        })
        .count();
    format!("{entries} entries")
}

/// Collapses old `list`/`search` tool results strictly before the last
/// assistant message into compact count-preserving stubs. Call ONLY on a
/// compaction clone so live prompt cache prefixes stay untouched.
pub(super) fn elide_explored_discovery_outputs(messages: &mut [ProviderMessage]) -> ElisionStats {
    let Some(last_assistant) = messages.iter().rposition(|m| m.role == "assistant") else {
        return ElisionStats::default();
    };
    let mut stats = ElisionStats::default();
    for message in messages.iter_mut().take(last_assistant) {
        if message.role != "tool" || !message.content_blocks.is_empty() {
            continue;
        }
        let Some(name) = message.name.as_deref() else {
            continue;
        };
        if !matches!(name, "list" | "search")
            || message.content.len() <= MICRO_PRUNE_COMPACT_MIN_BYTES
            || message.content.starts_with(DUPLICATE_POINTER_PREFIX)
            || message.content.starts_with(SUPERSEDED_OUTPUT_PREFIX)
            || message.content.starts_with(PRUNED_OLD_OUTPUT_PREFIX)
            || message.content.starts_with("[elided ")
            || is_error_like_tool_output(&message.content)
        {
            continue;
        }
        let original_bytes = message.content.len();
        let summary = summarize_discovery_output(name, &message.content);
        let stub = format!("[elided {name} output ({original_bytes}B; {summary})]");
        if stub.len() < original_bytes {
            stats.elided = stats.elided.saturating_add(1);
            stats.original_bytes = stats
                .original_bytes
                .saturating_add(u64::try_from(original_bytes).unwrap_or(u64::MAX));
            stats.emitted_bytes = stats
                .emitted_bytes
                .saturating_add(u64::try_from(stub.len()).unwrap_or(u64::MAX));
            message.content = stub;
        }
    }
    stats
}

fn pruned_old_output_note(tool_name: &str, content: &str, has_history_recall: bool) -> String {
    let original_bytes = content.len();
    let recall_hint = if has_history_recall {
        "use history_recall if needed"
    } else {
        "re-run if needed"
    };
    if matches!(tool_name, "search" | "list") {
        let summary = summarize_discovery_output(tool_name, content);
        return format!(
            "{PRUNED_OLD_OUTPUT_PREFIX}{tool_name} output ({original_bytes}B; {summary}); {recall_hint}]"
        );
    }
    if tool_name == "shell" {
        if let Some(status) = shell_completed_status(content) {
            return format!(
                "{PRUNED_OLD_OUTPUT_PREFIX}shell output ({original_bytes}B; {status}); {recall_hint}]"
            );
        }
    }
    if tool_name == "patch" && super::mode::is_patch_success_output(content) {
        let receipt = content.lines().next().unwrap_or("patched");
        return format!(
            "{receipt}\n{PRUNED_OLD_OUTPUT_PREFIX}patch output ({original_bytes}B); {recall_hint}]"
        );
    }
    if tool_name == "subagent" {
        return format!(
            "{PRUNED_OLD_OUTPUT_PREFIX}subagent output ({original_bytes}B; synthesized in assistant response); {recall_hint}]"
        );
    }
    if has_history_recall {
        format!(
            "{PRUNED_OLD_OUTPUT_PREFIX}{tool_name} output ({original_bytes}B); use history_recall or re-read]"
        )
    } else {
        format!("{PRUNED_OLD_OUTPUT_PREFIX}{tool_name} output ({original_bytes}B); re-read if needed]")
    }
}

/// Computes a safe cut index strictly before the recent working tail so
/// proactive observation masking preserves the last `keep_recent_turns`
/// assistant turns AND at least `keep_recent_tokens` verbatim, without ever
/// splitting an assistant tool-call message from its tool results.
pub(super) fn recent_working_tail_start(
    messages: &[ProviderMessage],
    keep_recent_turns: usize,
    keep_recent_tokens: u64,
) -> usize {
    if messages.is_empty() || keep_recent_turns == 0 {
        return 0;
    }
    let mut assistant_turns = 0usize;
    let mut kept_tokens = 0u64;
    let mut idx = messages.len();
    while idx > 0 {
        idx -= 1;
        let msg = &messages[idx];
        kept_tokens = kept_tokens.saturating_add(crate::context::estimate_tokens(msg));
        if msg.role == "assistant" {
            assistant_turns += 1;
            if assistant_turns >= keep_recent_turns && kept_tokens >= keep_recent_tokens {
                return idx;
            }
        }
    }
    0
}

fn message_reasoning_bytes(message: &ProviderMessage) -> usize {
    message
        .responses_reasoning
        .iter()
        .map(|reasoning| json_value_estimated_bytes(&reasoning.item))
        .sum::<usize>()
        + message.chat_reasoning.as_ref().map_or(0, |reasoning| {
            reasoning.content.len()
                + reasoning
                    .details
                    .iter()
                    .map(json_value_estimated_bytes)
                    .sum::<usize>()
        })
}

/// Estimates how many characters of old read/search/shell tool results and
/// earlier assistant reasoning strictly before `cut_index` can be deterministically
/// collapsed before running an LLM compaction, along with the earliest message
/// index that would be rewritten.
pub(super) fn estimate_micro_prune_plan(
    messages: &[ProviderMessage],
    cut_index: usize,
) -> (u64, Option<usize>) {
    let limit = cut_index.min(messages.len());
    let last_assistant = messages.iter().rposition(|message| message.role == "assistant");
    let mut total_savings = 0u64;
    let mut earliest_pruned = None;
    for (idx, message) in messages.iter().enumerate().take(limit) {
        let mut saved = 0u64;
        if message.role == "assistant" && Some(idx) != last_assistant {
            saved = message_reasoning_bytes(message) as u64;
        } else if message.role == "tool" {
            let img_count = message
                .content_blocks
                .iter()
                .filter(|block| matches!(block, crate::provider::ProviderContentBlock::Image { .. }))
                .count() as u64;
            if img_count > 0 {
                saved = img_count
                    .saturating_mul(crate::context::ESTIMATED_ATTACHMENT_CHARS)
                    .saturating_sub(EARLIER_IMAGE_ELIDED_NOTE.len() as u64 + 1);
            } else if is_micro_prunable_read_tool(message) {
                let name = message.name.as_deref().unwrap_or("tool");
                let note_len = pruned_old_output_note(name, &message.content, true).len();
                saved = message.content.len().saturating_sub(note_len) as u64;
            }
        }
        if saved > 0 {
            total_savings = total_savings.saturating_add(saved);
            earliest_pruned.get_or_insert(idx);
        }
    }
    (total_savings, earliest_pruned)
}

#[cfg(test)]
pub(super) fn estimate_micro_prune_savings_chars(
    messages: &[ProviderMessage],
    cut_index: usize,
) -> u64 {
    estimate_micro_prune_plan(messages, cut_index).0
}

/// Suffix-optimal, multi-turn amortized micro-prune planner.
///
/// Evaluates candidate start indices `start < cut_index` from the cut backwards
/// so an early small output never forces rewriting a large warm prefix. Returns
/// `(start_index, saved_tokens, suffix_tokens)` maximizing
/// `saved_tokens * expected_remaining_turns - suffix_tokens * penalty`.
pub(super) fn select_optimal_micro_prune_plan(
    messages: &[ProviderMessage],
    cut_index: usize,
    penalty: u64,
    expected_remaining_turns: u64,
) -> Option<(usize, u64, u64)> {
    let limit = cut_index.min(messages.len());
    if limit == 0 {
        return None;
    }
    let last_assistant = messages.iter().rposition(|message| message.role == "assistant");
    let mut per_msg_saved_chars = vec![0u64; limit];
    for (idx, message) in messages.iter().enumerate().take(limit) {
        let mut saved = 0u64;
        if message.role == "assistant" && Some(idx) != last_assistant {
            saved = message_reasoning_bytes(message) as u64;
        } else if message.role == "tool" {
            let img_count = message
                .content_blocks
                .iter()
                .filter(|block| matches!(block, crate::provider::ProviderContentBlock::Image { .. }))
                .count() as u64;
            if img_count > 0 {
                saved = img_count
                    .saturating_mul(crate::context::ESTIMATED_ATTACHMENT_CHARS)
                    .saturating_sub(EARLIER_IMAGE_ELIDED_NOTE.len() as u64 + 1);
            } else if is_micro_prunable_read_tool(message) {
                let name = message.name.as_deref().unwrap_or("tool");
                let note_len = pruned_old_output_note(name, &message.content, true).len();
                saved = message.content.len().saturating_sub(note_len) as u64;
            }
        }
        per_msg_saved_chars[idx] = saved;
    }

    let tail_tokens: u64 = messages[limit..]
        .iter()
        .map(crate::context::estimate_tokens)
        .sum();
    let turns = expected_remaining_turns.max(1);
    let eff_penalty = penalty.max(1);

    let mut suffix_tokens = tail_tokens;
    let mut cumulative_saved_chars = 0u64;
    let mut best: Option<(i128, usize, u64, u64)> = None;
    for idx in (0..limit).rev() {
        let saved_here = per_msg_saved_chars[idx];
        if saved_here > 0 {
            cumulative_saved_chars = cumulative_saved_chars.saturating_add(saved_here);
            let saved_tokens = cumulative_saved_chars / 4;
            let benefit = i128::from(saved_tokens) * i128::from(turns);
            let cost = i128::from(suffix_tokens) * i128::from(eff_penalty);
            let net = benefit - cost;
            if net >= 0 && best.is_none_or(|(best_net, _, _, _)| net > best_net) {
                best = Some((net, idx, saved_tokens, suffix_tokens));
            }
        }
        suffix_tokens = suffix_tokens.saturating_add(crate::context::estimate_tokens(&messages[idx]));
    }
    best.map(|(_, start_idx, saved_tokens, suffix)| (start_idx, saved_tokens, suffix))
}

/// Deterministically collapses large read/search/completed-shell tool outputs,
/// old tool-result images, and stale earlier assistant reasoning strictly inside
/// `start_index..cut_index` while preserving `recorded_content` and
/// `recorded_content_blocks` so the durable journal stays intact.
#[cfg(test)]
pub(super) fn micro_prune_before_cut(
    messages: &mut [ProviderMessage],
    cut_index: usize,
) -> ElisionStats {
    micro_prune_range(messages, 0, cut_index)
}

#[cfg(test)]
pub(super) fn micro_prune_range(
    messages: &mut [ProviderMessage],
    start_index: usize,
    cut_index: usize,
) -> ElisionStats {
    micro_prune_range_with_recall(messages, start_index, cut_index, true)
}

const DIFF_READ_POINTER_PREFIX: &str = "[diff vs earlier read";
const DELTA_READ_POINTER_PREFIX: &str = "[delta since previous read";

fn is_read_diff_or_delta_pointer(message: &ProviderMessage) -> bool {
    message.role == "tool"
        && message.name.as_deref() == Some("read")
        && (message.content.starts_with(DIFF_READ_POINTER_PREFIX)
            || message.content.starts_with(DELTA_READ_POINTER_PREFIX))
}

fn diff_read_pointer_path(content: &str) -> Option<String> {
    let rest = content.strip_prefix("[diff vs earlier read of ")?;
    let raw = rest.split_once("; ")?.0;
    let key = crate::tools::path_identity(Path::new(raw));
    (!key.is_empty()).then_some(key)
}

fn resolve_read_call_paths(messages: &[ProviderMessage]) -> Vec<Option<String>> {
    let mut read_paths = vec![None::<String>; messages.len()];
    let mut turn_calls =
        std::collections::HashMap::<&str, std::collections::VecDeque<Option<String>>>::new();
    for (index, message) in messages.iter().enumerate() {
        match message.role.as_str() {
            "assistant" => {
                turn_calls.clear();
                for call in &message.tool_calls {
                    let key = if call.name == "read" {
                        tool_call_path(&call.arguments).map(|(k, _)| k)
                    } else {
                        None
                    };
                    turn_calls
                        .entry(call.id.as_str())
                        .or_default()
                        .push_back(key);
                }
            }
            "tool" => {
                if let Some(key) = message
                    .tool_call_id
                    .as_deref()
                    .and_then(|call_id| turn_calls.get_mut(call_id))
                    .and_then(|calls| {
                        if calls.len() > 1 {
                            calls.pop_front()
                        } else {
                            calls.front().cloned()
                        }
                    })
                {
                    if message.name.as_deref() == Some("read") {
                        read_paths[index] = key;
                    }
                }
            }
            _ => {}
        }
    }
    read_paths
}

pub(super) fn micro_prune_range_with_recall(
    messages: &mut [ProviderMessage],
    start_index: usize,
    cut_index: usize,
    has_history_recall: bool,
) -> ElisionStats {
    let mut stats = ElisionStats::default();
    let limit = cut_index.min(messages.len());
    let start = start_index.min(limit);
    let last_assistant = messages.iter().rposition(|message| message.role == "assistant");
    let has_read_diff_or_delta = messages[start..].iter().any(is_read_diff_or_delta_pointer);
    let mut read_paths = Vec::new();
    let mut referenced_read_paths = std::collections::HashSet::<String>::new();
    let mut has_unscoped_read_ref = false;
    if has_read_diff_or_delta {
        read_paths = resolve_read_call_paths(messages);
        for (idx, message) in messages.iter().enumerate().skip(limit) {
            if is_read_diff_or_delta_pointer(message) {
                match read_paths[idx]
                    .clone()
                    .or_else(|| diff_read_pointer_path(&message.content))
                {
                    Some(key) => {
                        referenced_read_paths.insert(key);
                    }
                    None => {
                        has_unscoped_read_ref = true;
                    }
                }
            }
        }
    }
    for idx in (start..limit).rev() {
        let message = &mut messages[idx];
        if message.role == "assistant" && Some(idx) != last_assistant {
            let bytes = message_reasoning_bytes(message);
            if bytes > 0 {
                message.responses_reasoning.clear();
                message.chat_reasoning = None;
                stats.elided += 1;
                stats.original_bytes += bytes as u64;
            }
            continue;
        }
        if let Some((original_bytes, emitted_bytes)) = elide_tool_message_images(message) {
            stats.elided = stats.elided.saturating_add(1);
            stats.original_bytes = stats.original_bytes.saturating_add(original_bytes);
            stats.emitted_bytes = stats.emitted_bytes.saturating_add(emitted_bytes);
            continue;
        }
        let is_read_diff_delta = has_read_diff_or_delta && is_read_diff_or_delta_pointer(message);
        if has_read_diff_or_delta
            && !is_read_diff_delta
            && message.role == "tool"
            && message.name.as_deref() == Some("read")
            && (has_unscoped_read_ref
                || read_paths[idx]
                    .as_deref()
                    .is_some_and(|key| referenced_read_paths.contains(key)))
        {
            continue;
        }
        let mut pruned = false;
        if is_micro_prunable_read_tool(message) {
            let name = message.name.as_deref().unwrap_or("tool").to_owned();
            let original_len = message.content.len();
            let note = pruned_old_output_note(&name, &message.content, has_history_recall);
            if note.len() < original_len {
                stats.elided += 1;
                stats.original_bytes += original_len as u64;
                stats.emitted_bytes += note.len() as u64;
                message
                    .recorded_content
                    .get_or_insert_with(|| std::sync::Arc::from(message.content.as_str()));
                message.content = note;
                pruned = true;
            }
        }
        if is_read_diff_delta && !pruned {
            match read_paths[idx]
                .as_deref()
                .map(str::to_owned)
                .or_else(|| diff_read_pointer_path(&message.content))
            {
                Some(key) => {
                    referenced_read_paths.insert(key);
                }
                None => {
                    has_unscoped_read_ref = true;
                }
            }
        }
    }
    if stats.elided > 0 && limit < messages.len() {
        let (pruned_prefix, tail) = messages.split_at_mut(limit);
        crate::context::rewrite_stale_duplicate_pointers_after(pruned_prefix, tail);
    }
    stats
}

const STALE_TOOL_KEEP_RECENT: usize = 4;
const STALE_TOOL_TRIM_THRESHOLD: usize = 3_072;

/// Compaction-clone-only pruning for older, non-superseded tool outputs larger
/// than 3 KiB. Keeps the most recent 4 tool results verbatim and trims older
/// ones with line-aligned 1/3 head + 2/3 tail bounds. Never called on live
/// conversation history, so prompt caches remain intact.
pub(super) fn trim_stale_tool_outputs_for_compaction(
    messages: &mut [ProviderMessage],
) -> ElisionStats {
    let tool_indices: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter_map(|(idx, msg)| {
            (msg.role == "tool" && msg.content_blocks.is_empty()).then_some(idx)
        })
        .collect();
    if tool_indices.len() <= STALE_TOOL_KEEP_RECENT {
        return ElisionStats::default();
    }
    let cutoff = tool_indices.len() - STALE_TOOL_KEEP_RECENT;
    let mut stats = ElisionStats::default();
    for &idx in &tool_indices[..cutoff] {
        let msg = &mut messages[idx];
        if msg.content.len() <= STALE_TOOL_TRIM_THRESHOLD
            || msg.content.starts_with(DUPLICATE_POINTER_PREFIX)
            || msg.content.starts_with(SUPERSEDED_OUTPUT_PREFIX)
            || msg.content.starts_with("[elided ")
            || msg.content.starts_with("[compaction trimmed")
        {
            continue;
        }
        let (head_end, tail_start, _) =
            crate::tools::line_aligned_head_tail_bounds(&msg.content, STALE_TOOL_TRIM_THRESHOLD);
        if head_end >= tail_start {
            continue;
        }
        let omitted_bytes = tail_start - head_end;
        let replacement = format!(
            "{}\n... [compaction trimmed {omitted_bytes}B from older tool output] ...\n{}",
            &msg.content[..head_end],
            &msg.content[tail_start..]
        );
        if replacement.len() >= msg.content.len() {
            continue;
        }
        stats.elided += 1;
        stats.original_bytes += msg.content.len() as u64;
        stats.emitted_bytes += replacement.len() as u64;
        msg.content = replacement;
    }
    stats
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exchange(id: &str, name: &str, path: &str, output: String) -> [ProviderMessage; 2] {
        [
            ProviderMessage::assistant(
                "",
                vec![ProviderToolCall {
                    id: id.into(),
                    name: name.into(),
                    arguments: serde_json::json!({ "path": path }).to_string(),
                }],
            ),
            ProviderMessage::tool(name, id, output),
        ]
    }

    /// A read of `a.txt` that a later write supersedes, then `tail_bytes` of
    /// unrelated output.
    fn history(tail_bytes: usize) -> Vec<ProviderMessage> {
        let mut messages = vec![ProviderMessage::user("fix a")];
        messages.extend(exchange("r1", "read", "a.txt", "old ".repeat(1000)));
        messages.extend(exchange(
            "w1",
            "write",
            "a.txt",
            "written a.txt; bytes=5; sha256=abc; exists=true; do not re-read".into(),
        ));
        messages.extend(exchange("r2", "read", "b.txt", "b".repeat(tail_bytes)));
        messages
    }

    #[test]
    fn every_patch_recovery_lead_in_marks_the_output_as_recovery() {
        for lead_in in [
            "Current file is below:",
            "Current file edges are below:",
            "Suggested unique expected:",
            "Closest text is at line 3",
            "Nearest text is around line 3",
        ] {
            assert!(write_output_is_recovery(&format!("unchanged.\n{lead_in}")));
        }
        assert!(!write_output_is_recovery("patched a.txt; 1 edits applied"));
    }

    #[test]
    fn a_whole_file_rewrite_costs_its_receipt_not_its_content_when_elision_is_weighed() {
        use sha2::{Digest, Sha256};
        let old = "old line\n".repeat(2200);
        let new = "new line\n".repeat(2200);
        let hash = format!("{:x}", Sha256::digest(new.as_bytes()));
        let arguments = serde_json::json!({ "path": "a.txt", "content": new }).to_string();
        let mut messages = vec![ProviderMessage::user("rewrite a")];
        messages.extend(exchange("r1", "read", "a.txt", old.clone()));
        messages.push(ProviderMessage::assistant(
            "",
            vec![ProviderToolCall {
                id: "w1".into(),
                name: "write".into(),
                arguments: arguments.clone(),
            }],
        ));
        messages.push(ProviderMessage::tool(
            "write",
            "w1",
            format!(
                "written a.txt; bytes={}; sha256={}; exists=true; do not re-read",
                new.len(),
                &hash[..12]
            ),
        ));
        // Counted by the raw arguments the rewrite would look as costly as the
        // read it replaces; the provider is sent a receipt instead.
        assert!(arguments.len() > old.len());
        assert_eq!(
            elide_superseded_tool_outputs_if_it_pays(&mut messages).elided,
            1
        );
        assert!(messages[2].content.starts_with("[superseded read output"));
    }

    #[test]
    fn a_mid_run_elision_that_saves_more_than_it_invalidates_is_applied() {
        let mut messages = history(500);
        let stats = elide_superseded_tool_outputs_if_it_pays(&mut messages);
        assert_eq!(stats.elided, 1);
        assert!(messages[2].content.starts_with("[superseded read output"));
    }

    #[test]
    fn a_mid_run_elision_that_would_rewrite_more_cache_than_it_saves_is_deferred() {
        let mut messages = history(20_000);
        let original = messages.clone();
        assert_eq!(
            elide_superseded_tool_outputs_if_it_pays(&mut messages),
            ElisionStats::default()
        );
        assert_eq!(messages, original);
        // The unconditional pass (the seed of the next run) still elides it.
        assert_eq!(elide_superseded_tool_outputs(&mut messages).elided, 1);
    }

    #[test]
    fn a_history_is_shrunk_reasoning_first_and_keeps_the_last_answers_state() {
        let reasoning = || {
            Some(crate::provider::ChatReasoning {
                scope_id: 1,
                model: "m".into(),
                provenance: 0,
                content: "thinking".into(),
                details: Vec::new(),
            })
        };
        let mut earlier = ProviderMessage::assistant("earlier", Vec::new());
        earlier.chat_reasoning = reasoning();
        let mut last = ProviderMessage::assistant("last", Vec::new());
        last.chat_reasoning = reasoning();
        let big = "x".repeat(20 * 1024);
        let mut messages = vec![
            ProviderMessage::user("go"),
            earlier,
            ProviderMessage::tool("read", "call-1", big.clone()),
            last,
        ];
        let mut step = 0;

        let first = shrink_history_to_fit(&mut messages, &mut step).expect("reasoning");
        assert_eq!((first.elided, first.emitted_bytes), (1, 0));
        assert!(messages[1].chat_reasoning.is_none());
        assert!(messages[3].chat_reasoning.is_some());
        assert_eq!(messages[2].content, big);

        let second = shrink_history_to_fit(&mut messages, &mut step).expect("tool cut");
        assert_eq!(second.elided, 1);
        assert_eq!(messages[2].content.len(), 16 * 1024);
        assert_eq!(messages[2].recorded_content.as_deref(), Some(big.as_str()));

        while shrink_history_to_fit(&mut messages, &mut step).is_some() {}
        assert_eq!(messages[2].content.len(), 256);
        assert_eq!(messages[2].recorded_content.as_deref(), Some(big.as_str()));
        assert!(shrink_history_to_fit(&mut messages, &mut step).is_none());
    }

    #[test]
    fn micro_prune_before_cut_collapses_old_large_reads_and_keeps_recorded_content() {
        let large_read = "R".repeat(16 * 1024);
        let large_bash = "B".repeat(16 * 1024);
        let mut messages = vec![
            ProviderMessage::user("start"),
            ProviderMessage::tool("read", "t1", large_read.clone()),
            ProviderMessage::tool("shell", "t2", large_bash.clone()),
            ProviderMessage::user("kept turn"),
            ProviderMessage::tool("read", "t3", large_read.clone()),
        ];

        let estimated = estimate_micro_prune_savings_chars(&messages, 3);
        assert!(estimated > 15_000, "old large read must register substantial savings: {estimated}");

        let stats = micro_prune_before_cut(&mut messages, 3);
        assert_eq!(stats.elided, 1);
        assert!(messages[1].content.starts_with(PRUNED_OLD_OUTPUT_PREFIX));
        assert_eq!(messages[1].recorded_content.as_deref(), Some(large_read.as_str()));
        // Non-read tool before cut and read tool at/after cut are untouched.
        assert_eq!(messages[2].content, large_bash);
        assert_eq!(messages[4].content, large_read);
        // Second call is idempotent on already-pruned entries.
        assert_eq!(micro_prune_before_cut(&mut messages, 3).elided, 0);
    }

    #[test]
    fn suffix_optimal_elision_keeps_later_savings_when_early_tail_is_too_large() {
        let mut messages = vec![ProviderMessage::user("fix both")];
        // Early small superseded read followed by a huge live tail.
        messages.extend(exchange("r1", "read", "a.txt", "a".repeat(2_000)));
        messages.extend(exchange(
            "w1",
            "write",
            "a.txt",
            "written a.txt; bytes=1; sha256=abc; exists=true;".into(),
        ));
        messages.extend(exchange("r2", "read", "huge.txt", "h".repeat(30_000)));
        // Later large superseded read near the end (tiny tail after it).
        messages.extend(exchange("r3", "read", "b.txt", "b".repeat(12_000)));
        messages.extend(exchange(
            "w2",
            "write",
            "b.txt",
            "written b.txt; bytes=1; sha256=def; exists=true;".into(),
        ));

        let stats = elide_superseded_tool_outputs_with_penalty(&mut messages, 4);
        assert_eq!(stats.elided, 1);
        assert!(messages[2].content.starts_with("aaaa"));
        assert!(messages[8].content.starts_with("[superseded read output"));
    }

    #[test]
    fn repeated_exact_read_and_completed_shell_micro_prune_behave_cleanly() {
        let mut messages = vec![
            ProviderMessage::user("check"),
            ProviderMessage::assistant(
                "",
                vec![ProviderToolCall {
                    id: "s1".into(),
                    name: "search".into(),
                    arguments: r#"{"query":"needle"}"#.into(),
                }],
            ),
            ProviderMessage::tool("search", "s1", "old match\n".repeat(40)),
            ProviderMessage::assistant(
                "",
                vec![ProviderToolCall {
                    id: "s2".into(),
                    name: "search".into(),
                    arguments: r#"{"query":"needle"}"#.into(),
                }],
            ),
            ProviderMessage::tool("search", "s2", "new match\n".repeat(40)),
        ];
        let stats = elide_superseded_tool_outputs(&mut messages);
        assert_eq!(stats.elided, 1);
        assert!(messages[2]
            .content
            .starts_with("[superseded search output elided;"));

        let large_shell = format!("exit 0\n{}", "ok\n".repeat(3_000));
        let mut prune_msgs = vec![
            ProviderMessage::user("run"),
            ProviderMessage::tool("shell", "sh1", large_shell.clone()),
            ProviderMessage::user("recent"),
        ];
        let pruned = micro_prune_before_cut(&mut prune_msgs, 2);
        assert_eq!(pruned.elided, 1);
        assert!(prune_msgs[1].content.contains("exit 0"));
        assert_eq!(
            prune_msgs[1].recorded_content.as_deref(),
            Some(large_shell.as_str())
        );

        let mut reasoning_msgs = vec![
            ProviderMessage::user("first"),
            {
                let mut m = ProviderMessage::assistant("step 1", Vec::new());
                m.chat_reasoning = Some(crate::provider::ChatReasoning {
                    scope_id: 1,
                    model: "m".into(),
                    provenance: 0,
                    content: "old chain of thought".repeat(100),
                    details: Vec::new(),
                });
                m
            },
            ProviderMessage::user("second"),
            {
                let mut m = ProviderMessage::assistant("step 2", Vec::new());
                m.chat_reasoning = Some(crate::provider::ChatReasoning {
                    scope_id: 1,
                    model: "m".into(),
                    provenance: 0,
                    content: "latest reasoning".into(),
                    details: Vec::new(),
                });
                m
            },
        ];
        assert!(estimate_micro_prune_savings_chars(&reasoning_msgs, 4) > 0);
        let r_stats = micro_prune_before_cut(&mut reasoning_msgs, 4);
        assert_eq!(r_stats.elided, 1);
        assert!(reasoning_msgs[1].chat_reasoning.is_none());
        assert!(reasoning_msgs[3].chat_reasoning.is_some());
    }

    #[test]
    fn expanded_micro_prune_handles_patch_before_write_list_and_subagent() {
        let mut msgs = vec![
            ProviderMessage::user("start"),
            ProviderMessage::assistant(
                "",
                vec![ProviderToolCall {
                    id: "p1".into(),
                    name: "patch".into(),
                    arguments: r#"{"path":"a.rs","edits":[]}"#.into(),
                }],
            ),
            ProviderMessage::tool(
                "patch",
                "p1",
                format!("patched a.rs:1; {}", "detail ".repeat(60)),
            ),
            ProviderMessage::assistant(
                "",
                vec![ProviderToolCall {
                    id: "l1".into(),
                    name: "list".into(),
                    arguments: r#"{"path":"src","max_entries":50}"#.into(),
                }],
            ),
            ProviderMessage::tool("list", "l1", "old.rs\n".repeat(40)),
            ProviderMessage::assistant(
                "",
                vec![ProviderToolCall {
                    id: "w1".into(),
                    name: "write".into(),
                    arguments: r#"{"path":"a.rs","content":"new"}"#.into(),
                }],
            ),
            ProviderMessage::tool("write", "w1", "written a.rs; bytes=3; sha256=abc; exists=true;"),
            ProviderMessage::assistant(
                "",
                vec![ProviderToolCall {
                    id: "l2".into(),
                    name: "list".into(),
                    arguments: r#"{"path":"src","max_entries":100}"#.into(),
                }],
            ),
            ProviderMessage::tool("list", "l2", "new.rs\n".repeat(20)),
        ];
        let stats = elide_superseded_tool_outputs(&mut msgs);
        assert_eq!(stats.elided, 2);
        assert!(msgs[2].content.starts_with("[superseded patch output elided;"));
        assert!(msgs[4].content.starts_with("[superseded list output elided;"));

        let mut prune = vec![
            ProviderMessage::user("ask"),
            ProviderMessage::tool("search", "s1", "hit\n".repeat(700)),
            ProviderMessage::tool("subagent", "sa1", "report ".repeat(400)),
            ProviderMessage::assistant("synthesized summary", Vec::new()),
        ];
        let pruned = micro_prune_before_cut(&mut prune, 3);
        assert_eq!(pruned.elided, 2);
        assert!(prune[1].content.starts_with("[pruned old search output"));
        assert!(prune[2]
            .content
            .contains("synthesized in assistant response"));

        let img_msg = ProviderMessage::tool("read", "r-img", "x".repeat(5_000))
            .with_content_blocks(vec![crate::provider::ProviderContentBlock::image(
                "image/png",
                "AAAA",
            )]);
        assert!(!is_micro_prunable_read_tool(&img_msg));
    }

    #[test]
    fn micro_prune_before_cut_elides_old_tool_images_and_preserves_recorded_blocks() {
        use crate::provider::ProviderContentBlock;
        let old_blocks = vec![
            ProviderContentBlock::Text("caption".into()),
            ProviderContentBlock::image("image/png", "OLD_IMG_BASE64"),
        ];
        let recent_blocks = vec![ProviderContentBlock::image("image/jpeg", "NEW_IMG_BASE64")];
        let user_blocks = vec![ProviderContentBlock::image("image/png", "USER_IMG_BASE64")];
        let mut messages = vec![
            ProviderMessage::user("look").with_content_blocks(user_blocks.clone()),
            ProviderMessage::tool("read", "img1", "old shot")
                .with_content_blocks(old_blocks.clone()),
            ProviderMessage::user("next turn"),
            ProviderMessage::tool("read", "img2", "recent shot")
                .with_content_blocks(recent_blocks.clone()),
        ];

        let estimated = estimate_micro_prune_savings_chars(&messages, 2);
        assert_eq!(
            estimated,
            crate::context::ESTIMATED_ATTACHMENT_CHARS
                .saturating_sub(EARLIER_IMAGE_ELIDED_NOTE.len() as u64 + 1)
        );

        let stats = micro_prune_before_cut(&mut messages, 2);
        assert_eq!(stats.elided, 1);
        assert_eq!(
            messages[1].content,
            format!("old shot\n{EARLIER_IMAGE_ELIDED_NOTE}")
        );
        assert_eq!(messages[1].recorded_content.as_deref(), Some("old shot"));
        assert_eq!(
            messages[1].content_blocks,
            vec![ProviderContentBlock::Text("caption".into())]
        );
        assert_eq!(
            messages[1].recorded_content_blocks.as_deref(),
            Some(old_blocks.as_slice())
        );
        // User attachment before cut and tool image at/after cut stay intact.
        assert_eq!(messages[0].content_blocks, user_blocks);
        assert!(messages[0].recorded_content_blocks.is_none());
        assert_eq!(messages[3].content_blocks, recent_blocks);
        assert!(messages[3].recorded_content_blocks.is_none());
        // Idempotent on subsequent call.
        assert_eq!(micro_prune_before_cut(&mut messages, 2).elided, 0);
    }

    #[test]
    fn shrink_history_to_fit_elides_tool_images_older_than_latest_user_turn() {
        use crate::provider::ProviderContentBlock;
        let old_blocks = vec![ProviderContentBlock::image("image/png", "OLD_IMG_DATA")];
        let latest_blocks = vec![ProviderContentBlock::image("image/png", "LATEST_IMG_DATA")];
        let mut messages = vec![
            ProviderMessage::user("turn 1"),
            ProviderMessage::tool("mcp", "t1", "").with_content_blocks(old_blocks.clone()),
            ProviderMessage::user("turn 2"),
            ProviderMessage::tool("read", "t2", "kept").with_content_blocks(latest_blocks.clone()),
        ];
        let mut step = 0;

        let stats = shrink_history_to_fit(&mut messages, &mut step).expect("image elision step");
        assert_eq!(stats.elided, 1);
        assert_eq!(messages[1].content, EARLIER_IMAGE_ELIDED_NOTE);
        assert_eq!(messages[1].recorded_content.as_deref(), Some(""));
        assert!(messages[1].content_blocks.is_empty());
        assert_eq!(
            messages[1].recorded_content_blocks.as_deref(),
            Some(old_blocks.as_slice())
        );
        // Latest user turn's tool image stays untouched.
        assert_eq!(messages[3].content_blocks, latest_blocks);
        assert!(messages[3].recorded_content_blocks.is_none());
        assert!(shrink_history_to_fit(&mut messages, &mut step).is_none());

        // Durable entry construction preserves the original content_blocks.
        let durable = crate::session::DurableEntry::from_provider_message(
            "e1".into(),
            None,
            "op1".into(),
            messages[1].clone(),
        )
        .unwrap();
        assert_eq!(durable.content_blocks, old_blocks);
    }

    #[test]
    fn suffix_optimal_micro_prune_skips_early_small_turn_to_preserve_warm_prefix() {
        let msgs = vec![
            ProviderMessage::user("start"),
            // Turn 1: small prunable read (~2k bytes = 500 tokens)
            ProviderMessage::tool("read", "t1", "a".repeat(2_000)),
            // Turn 2: large unprunable assistant answer (~40k bytes = 10k tokens)
            ProviderMessage::assistant("x".repeat(40_000), Vec::new()),
            // Turn 3: huge prunable search (~80k bytes = 20k tokens)
            ProviderMessage::tool("search", "t2", "b".repeat(80_000)),
            // Working tail (kept verbatim, ~4k bytes = 1k tokens)
            ProviderMessage::assistant("y".repeat(4_000), Vec::new()),
        ];
        // Cut index = 4 keeps index 4 verbatim. Starting at index 3 saves ~20k tokens
        // while rewriting only ~1k tail tokens (huge net win), whereas starting at
        // index 1 would also rewrite the 10k assistant message at index 2!
        let plan = select_optimal_micro_prune_plan(&msgs, 4, 12, 6);
        assert!(plan.is_some(), "expected suffix-optimal plan to pay off");
        let (start_idx, saved_tokens, suffix_tokens) = plan.unwrap();
        assert_eq!(start_idx, 3, "should skip early small turn 1 to preserve cached prefix");
        assert!(saved_tokens >= 19_000);
        assert!(suffix_tokens <= 2_000);
    }

    #[test]
    fn micro_prune_without_recall_omits_history_recall_hint() {
        let mut msgs = vec![
            ProviderMessage::user("start"),
            ProviderMessage::tool("read", "r1", "x".repeat(2_000)),
            ProviderMessage::assistant("final", Vec::new()),
        ];
        let stats = micro_prune_range_with_recall(&mut msgs, 0, 2, false);
        assert_eq!(stats.elided, 1);
        assert!(msgs[1].content.starts_with(PRUNED_OLD_OUTPUT_PREFIX));
        assert!(!msgs[1].content.contains("history_recall"), "{}", msgs[1].content);
    }

    #[test]
    fn multi_file_patch_supersedes_extra_file_recovery_and_shell_key_unifies_script_and_args() {
        let mut msgs = vec![
            ProviderMessage::user("fix"),
            ProviderMessage::assistant(
                "",
                vec![ProviderToolCall {
                    id: "pf1".into(),
                    name: "patch".into(),
                    arguments: serde_json::json!({"path":"b.rs","edits":[]}).to_string(),
                }],
            ),
            ProviderMessage::tool(
                "patch",
                "pf1",
                format!("error: mismatch\nCurrent file is below:\n{}", "x".repeat(400)),
            ),
            ProviderMessage::assistant(
                "",
                vec![ProviderToolCall {
                    id: "pm1".into(),
                    name: "patch".into(),
                    arguments: serde_json::json!({
                        "path": "a.rs",
                        "edits": [],
                        "files": [{"path": "b.rs", "edits": []}]
                    })
                    .to_string(),
                }],
            ),
            ProviderMessage::tool(
                "patch",
                "pm1",
                format!("atomic multi-file patch (2 files):\n{}", "patched ok\n".repeat(60)),
            ),
            ProviderMessage::assistant(
                "",
                vec![ProviderToolCall {
                    id: "s1".into(),
                    name: "shell".into(),
                    arguments: r#"{"command":"cargo test -p slim-core"}"#.into(),
                }],
            ),
            ProviderMessage::tool("shell", "s1", format!("exit 0\n{}", "ok\n".repeat(120))),
            ProviderMessage::assistant(
                "",
                vec![ProviderToolCall {
                    id: "s2".into(),
                    name: "shell".into(),
                    arguments: r#"{"command":"cargo","args":["test","-p","slim-core"]}"#.into(),
                }],
            ),
            ProviderMessage::tool("shell", "s2", "exit 0\ndone"),
        ];
        let stats = elide_superseded_tool_outputs(&mut msgs);
        assert_eq!(stats.elided, 2, "{stats:?}");
        assert!(msgs[2].content.starts_with(SUPERSEDED_OUTPUT_PREFIX));
        assert!(msgs[6].content.starts_with(SUPERSEDED_OUTPUT_PREFIX));
        assert!(is_micro_prunable_read_tool(&msgs[4]));
    }

    #[test]
    fn elide_explored_discovery_outputs_collapses_old_search_and_list_with_counts() {
        let big_search = format!(
            "[src/a.rs]\n@@1\n  ctx\n: hit one\n: hit two\n\n[src/b.rs]\n10: hit three\n{}",
            "  extra padding line\n".repeat(20)
        );
        let big_list = (0..30).map(|i| format!("src/mod_{i:02}.rs\n")).collect::<String>();
        let mut msgs = vec![
            ProviderMessage::user("find"),
            ProviderMessage::assistant(
                "",
                vec![
                    ProviderToolCall {
                        id: "c1".into(),
                        name: "search".into(),
                        arguments: r#"{"query":"hit"}"#.into(),
                    },
                    ProviderToolCall {
                        id: "c2".into(),
                        name: "list".into(),
                        arguments: r#"{"path":"src"}"#.into(),
                    },
                ],
            ),
            ProviderMessage::tool("search", "c1", big_search),
            ProviderMessage::tool("list", "c2", big_list),
            ProviderMessage::assistant("found them", vec![]),
        ];
        let stats = elide_explored_discovery_outputs(&mut msgs);
        assert_eq!(stats.elided, 2, "{stats:?}");
        assert!(msgs[2].content.starts_with("[elided search output (") && msgs[2].content.contains("2 files, 3 hits"), "{}", msgs[2].content);
        assert!(msgs[3].content.starts_with("[elided list output (") && msgs[3].content.contains("30 entries"), "{}", msgs[3].content);
        assert!(pruned_old_output_note("list", "a\nb\nc\n", true).contains("3 entries"));
        let multi = "[pattern 1: alpha]\n[src/x.rs]\n@@1\n[pattern 1] : alpha one\n[pattern 2] 10: beta two\n";
        assert_eq!(summarize_discovery_output("search", multi), "1 files, 2 hits");
    }

    #[test]
    fn trim_stale_tool_outputs_preserves_recent_and_small_and_trims_old_large() {
        let large_body = (0..120)
            .map(|i| format!("line-{i:03}: payload content for testing compaction trimming\n"))
            .collect::<String>();
        assert!(large_body.len() > 3_072);
        let mut msgs = vec![
            ProviderMessage::user("go"),
            ProviderMessage::tool("shell", "t0", large_body.clone()),
            ProviderMessage::tool("shell", "t1", "small output"),
            ProviderMessage::tool("shell", "t2", large_body.clone()),
            ProviderMessage::tool("shell", "t3", large_body.clone()),
            ProviderMessage::tool("shell", "t4", large_body.clone()),
            ProviderMessage::tool("shell", "t5", large_body.clone()),
        ];
        let stats = trim_stale_tool_outputs_for_compaction(&mut msgs);
        assert_eq!(stats.elided, 1, "{stats:?}");
        assert!(msgs[1].content.starts_with("line-000:"));
        assert!(msgs[1].content.contains("[compaction trimmed "));
        assert!(msgs[1].content.contains("line-119:"));
        assert_eq!(msgs[2].content, "small output");
        // Last 4 tool outputs (t2..=t5) remain verbatim.
        for idx in 3..=6 {
            assert_eq!(msgs[idx].content, large_body);
        }
    }

    #[test]
    fn canonical_prefix_fingerprint_is_stable_across_elide_tool_message_images() {
        use crate::provider::ProviderContentBlock;
        let blocks = vec![
            ProviderContentBlock::Text("caption".into()),
            ProviderContentBlock::image("image/png", "IMG_BASE64"),
        ];
        let mut msgs = vec![
            ProviderMessage::user("look"),
            ProviderMessage::tool("read", "img1", "shot").with_content_blocks(blocks),
        ];
        let before = crate::context::canonical_prefix_fingerprint(&msgs);
        assert!(elide_tool_message_images(&mut msgs[1]).is_some());
        let after = crate::context::canonical_prefix_fingerprint(&msgs);
        assert_eq!(after, before);
    }

    #[test]
    fn micro_prune_protects_reads_referenced_by_diff_or_delta_and_rewrites_stale_duplicates() {
        let big_a = "A".repeat(2_000);
        let big_b = "B".repeat(2_000);
        let big_c = "C".repeat(2_000);
        let mut msgs = vec![ProviderMessage::user("check")];
        msgs.extend(exchange("ra1", "read", "a.rs", big_a.clone()));
        msgs.extend(exchange("rb1", "read", "b.rs", big_b.clone()));
        msgs.extend(exchange("rc1", "read", "c.rs", big_c.clone()));
        msgs.extend(exchange(
            "ra2",
            "read",
            "a.rs",
            "[diff vs earlier read of a.rs; raw:true for full]\n@@ -1 +1 @@\n-old\n+new".into(),
        ));
        msgs.extend(exchange(
            "rc2",
            "read",
            "c.rs",
            "[delta since previous read; 1 hunk(s); raw:true for full]\n+added".into(),
        ));
        let stats = micro_prune_range_with_recall(&mut msgs, 0, 7, true);
        assert_eq!(stats.elided, 1);
        assert_eq!(msgs[2].content, big_a);
        assert!(msgs[4].content.starts_with(PRUNED_OLD_OUTPUT_PREFIX));
        assert_eq!(msgs[6].content, big_c);

        // Without a tool call to scope a delta pointer, earlier reads stay intact.
        let mut unscoped = vec![
            ProviderMessage::user("start"),
            ProviderMessage::tool("read", "r1", big_a.clone()),
            ProviderMessage::user("later"),
            ProviderMessage::tool(
                "read",
                "r2",
                "[delta since previous read; 1 hunk(s); raw:true for full]\n+x",
            ),
        ];
        assert_eq!(
            micro_prune_range_with_recall(&mut unscoped, 0, 2, true).elided,
            0
        );
        assert_eq!(unscoped[1].content, big_a);

        // Pruning the only full output before the cut rewrites stale duplicate pointers after it.
        let dup_pointer = duplicate_pointer("grep");
        let mut dup_msgs = vec![
            ProviderMessage::user("start"),
            ProviderMessage::tool("grep", "g1", "match line\n".repeat(120)),
            ProviderMessage::user("later"),
            ProviderMessage::tool("grep", "g2", dup_pointer.clone()),
        ];
        let dup_stats = micro_prune_range_with_recall(&mut dup_msgs, 0, 2, true);
        assert_eq!(dup_stats.elided, 1);
        assert!(dup_msgs[1].content.starts_with(PRUNED_OLD_OUTPUT_PREFIX));
        assert!(dup_msgs[3].content.starts_with(DUPLICATE_POINTER_PREFIX));
        assert!(
            dup_msgs[3].content.contains("compacted away"),
            "{}",
            dup_msgs[3].content
        );
        assert_eq!(
            dup_msgs[3].recorded_content.as_deref(),
            Some(dup_pointer.as_str())
        );
    }
}
