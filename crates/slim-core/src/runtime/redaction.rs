use super::*;

#[derive(Clone, Default)]
pub(super) struct SensitiveValues(
    pub(super) Vec<String>,
    Option<Arc<aho_corasick::AhoCorasick>>,
);

impl SensitiveValues {
    fn rebuild_matcher(&mut self) {
        self.1 = (!self.0.is_empty()).then(|| {
            aho_corasick::AhoCorasick::builder()
                .match_kind(aho_corasick::MatchKind::LeftmostLongest)
                .build(&self.0)
                .ok()
                .map(Arc::new)
        }).flatten();
    }

    fn contains_match(&self, input: &str) -> bool {
        if self.0.is_empty() {
            return false;
        }
        match &self.1 {
            Some(ac) => ac.find(input).is_some(),
            None => self.0.iter().any(|v| !v.is_empty() && input.contains(v.as_str())),
        }
    }

    fn redact_in_place(&self, input: &mut String) {
        if self.0.is_empty() {
            return;
        }
        match &self.1 {
            Some(ac) => {
                if ac.find(input.as_str()).is_none() {
                    return;
                }
                let mut out = String::with_capacity(input.len());
                ac.replace_all_with(input.as_str(), &mut out, |_, _, dst| {
                    dst.push_str("[REDACTED]");
                    true
                });
                *input = out;
            }
            None => redact_in_place(&self.0, input),
        }
    }

    fn redact_str(&self, input: &str) -> String {
        if self.0.is_empty() {
            return input.to_owned();
        }
        match &self.1 {
            Some(ac) => {
                if ac.find(input).is_none() {
                    return input.to_owned();
                }
                let mut out = String::with_capacity(input.len());
                ac.replace_all_with(input, &mut out, |_, _, dst| {
                    dst.push_str("[REDACTED]");
                    true
                });
                out
            }
            None => redact_values(&self.0, input),
        }
    }
}

pub(super) fn redact_task_value(value: &mut Value, sensitive_values: &[String]) {
    if sensitive_values.is_empty() {
        return;
    }
    match value {
        Value::String(text) => redact_in_place(sensitive_values, text),
        Value::Array(values) => values
            .iter_mut()
            .for_each(|value| redact_task_value(value, sensitive_values)),
        Value::Object(values) => values
            .values_mut()
            .for_each(|value| redact_task_value(value, sensitive_values)),
        _ => {}
    }
}

fn build_matcher(sensitive_values: &[String]) -> Option<aho_corasick::AhoCorasick> {
    let active: Vec<&str> = sensitive_values
        .iter()
        .map(String::as_str)
        .filter(|value| !value.is_empty())
        .collect();
    if active.len() <= 2 {
        return None;
    }
    aho_corasick::AhoCorasick::builder()
        .match_kind(aho_corasick::MatchKind::LeftmostLongest)
        .build(active)
        .ok()
}

pub(crate) fn redact_in_place(sensitive_values: &[String], input: &mut String) {
    if sensitive_values.is_empty() {
        return;
    }
    if let Some(ac) = build_matcher(sensitive_values) {
        if ac.find(input.as_str()).is_none() {
            return;
        }
        let mut out = String::with_capacity(input.len());
        ac.replace_all_with(input.as_str(), &mut out, |_, _, dst| {
            dst.push_str("[REDACTED]");
            true
        });
        *input = out;
        return;
    }
    let active = || sensitive_values.iter().filter(|value| !value.is_empty());
    if !active().any(|value| input.contains(value.as_str())) {
        return;
    }
    for value in active() {
        if input.contains(value.as_str()) {
            *input = input.replace(value, "[REDACTED]");
        }
    }
}

pub(crate) fn redact_values(sensitive_values: &[String], input: &str) -> String {
    if sensitive_values.is_empty() {
        return input.to_owned();
    }
    if let Some(ac) = build_matcher(sensitive_values) {
        if ac.find(input).is_none() {
            return input.to_owned();
        }
        let mut out = String::with_capacity(input.len());
        ac.replace_all_with(input, &mut out, |_, _, dst| {
            dst.push_str("[REDACTED]");
            true
        });
        return out;
    }
    // An empty value matches everywhere and would splice the marker between
    // every character.
    let active = || sensitive_values.iter().filter(|value| !value.is_empty());
    if !active().any(|value| input.contains(value.as_str())) {
        return input.to_owned();
    }
    active().fold(input.to_owned(), |redacted, value| {
        if redacted.contains(value.as_str()) {
            redacted.replace(value, "[REDACTED]")
        } else {
            redacted
        }
    })
}

impl Runtime {
    /// Registers an exact value that must not cross a runtime boundary.
    ///
    /// Runtime diagnostics intentionally omit the storage so they can never
    /// print the secret itself.
    pub fn register_sensitive_value(&mut self, value: impl Into<String>) {
        let value = value.into();
        if !value.is_empty() && !self.sensitive_values.0.iter().any(|item| item == &value) {
            self.sensitive_values.0.push(value);
            self.sensitive_values
                .0
                .sort_by_key(|value| std::cmp::Reverse(value.len()));
            self.sensitive_values.rebuild_matcher();
        }
    }

    /// Replaces every exact registered sensitive value in `input`.
    pub fn redact_sensitive(&self, input: &str) -> String {
        self.sensitive_values.redact_str(input)
    }

    /// Replaces registered sensitive values in `input` in place without
    /// allocating when no sensitive values are registered or matched.
    pub(crate) fn redact_sensitive_in_place(&self, input: &mut String) {
        self.sensitive_values.redact_in_place(input);
    }

    /// The display diff quotes file lines, so it is redacted like output.
    pub(super) fn redacted_edit_diff(
        &self,
        diff: Option<&crate::ToolEditDiff>,
    ) -> Option<crate::ToolEditDiff> {
        if self.sensitive_values.0.is_empty() {
            return diff.cloned();
        }
        let redact_lines = |lines: &[String]| {
            lines
                .iter()
                .map(|line| self.redact_sensitive(line))
                .collect::<Vec<_>>()
        };
        diff.map(|diff| crate::ToolEditDiff {
            path: self.redact_sensitive(&diff.path),
            hunks: diff
                .hunks
                .iter()
                .map(|hunk| crate::ToolEditHunk {
                    start_line: hunk.start_line,
                    removed: redact_lines(&hunk.removed),
                    added: redact_lines(&hunk.added),
                })
                .collect(),
            truncated: diff.truncated,
        })
    }

    pub(super) fn redact_provider_error(&self, error: ProviderError) -> ProviderError {
        crate::provider::redact_provider_error_values(error, &self.sensitive_values.0)
    }

    pub(super) fn redact_message(&self, mut message: ProviderMessage) -> ProviderMessage {
        if self.sensitive_values.0.is_empty() {
            return message;
        }
        self.redact_sensitive_in_place(&mut message.content);
        if let Some(recorded) = message.recorded_content.as_ref() {
            if self.sensitive_values.contains_match(recorded) {
                message.recorded_content = Some(Arc::from(self.redact_sensitive(recorded)));
            }
        }
        if let Some(name) = message.name.as_mut() {
            self.redact_sensitive_in_place(name);
        }
        if let Some(call_id) = message.tool_call_id.as_mut() {
            self.redact_sensitive_in_place(call_id);
        }
        for call in &mut message.tool_calls {
            self.redact_sensitive_in_place(&mut call.id);
            self.redact_sensitive_in_place(&mut call.name);
            self.redact_sensitive_in_place(&mut call.arguments);
        }
        for block in &mut message.content_blocks {
            match block {
                crate::provider::ProviderContentBlock::Text(text)
                | crate::provider::ProviderContentBlock::Unsupported { kind: text } => {
                    self.redact_sensitive_in_place(text);
                }
                crate::provider::ProviderContentBlock::Image { .. }
                | crate::provider::ProviderContentBlock::Audio { .. }
                | crate::provider::ProviderContentBlock::File { .. } => {}
            }
        }
        message
            .responses_reasoning
            .retain(|block| !block.contains_any_secret(&self.sensitive_values.0));
        message
    }

    pub(super) fn redact_messages(&self, messages: &[ProviderMessage]) -> Vec<ProviderMessage> {
        if self.sensitive_values.0.is_empty() {
            return messages.to_vec();
        }
        messages
            .iter()
            .cloned()
            .map(|message| self.redact_message(message))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::ProviderContentBlock;

    #[test]
    fn redact_message_preserves_image_base64_payloads() {
        let mut runtime = Runtime::new();
        runtime.register_sensitive_value("SECRET");
        let msg = ProviderMessage::tool("read", "c1", "token=SECRET").with_content_blocks(vec![
            ProviderContentBlock::Text("note SECRET".into()),
            ProviderContentBlock::image("image/png", "AAASECRETBBB"),
        ]);
        let redacted = runtime.redact_message(msg);
        assert_eq!(redacted.content, "token=[REDACTED]");
        assert_eq!(
            redacted.content_blocks,
            vec![
                ProviderContentBlock::Text("note [REDACTED]".into()),
                ProviderContentBlock::image("image/png", "AAASECRETBBB"),
            ]
        );
    }

    #[test]
    fn aho_corasick_redaction_prefers_longest_match_and_reuses_clean_arc() {
        let mut runtime = Runtime::new();
        runtime.register_sensitive_value("tok");
        runtime.register_sensitive_value("token_long");
        runtime.register_sensitive_value("other_secret");
        assert_eq!(
            runtime.redact_sensitive("a=token_long b=tok c=other_secret"),
            "a=[REDACTED] b=[REDACTED] c=[REDACTED]"
        );

        let clean_recorded: Arc<str> = Arc::from("no secrets here");
        let mut msg = ProviderMessage::tool("read", "c1", "plain output");
        msg.recorded_content = Some(Arc::clone(&clean_recorded));
        let redacted = runtime.redact_message(msg);
        assert!(Arc::ptr_eq(
            redacted.recorded_content.as_ref().unwrap(),
            &clean_recorded
        ));
    }
}
