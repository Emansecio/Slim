use serde_json::{json, Value};

// Provider presentation only. Native admission keeps accepting legacy forms.
pub(crate) fn compact_provider_definitions(tools: &mut [Value]) {
    hide_legacy_fields(tools);
    deduplicate_descriptions(tools);
    strip_redundant_validation_keywords(tools);
}

fn hide_legacy_fields(tools: &mut [Value]) {
    for tool in tools {
        match tool["name"].as_str() {
            Some("read") => {
                tool["input_schema"]["properties"]
                    .as_object_mut()
                    .unwrap()
                    .remove("lines");
            }
            Some("patch") => {
                let properties = tool["input_schema"]["properties"].as_object_mut().unwrap();
                properties.remove("expected");
                properties.remove("replacement");
                tool["input_schema"]
                    .as_object_mut()
                    .unwrap()
                    .remove("oneOf");
                tool["input_schema"]["required"] = json!(["path", "edits"]);
                tool["description"] = Value::String(
                    tool["description"]
                        .as_str()
                        .unwrap()
                        .replace("edits OR top-level expected/replacement", "edits"),
                );
            }
            _ => {}
        }
    }
}

fn deduplicate_descriptions(tools: &mut [Value]) {
    for tool in tools {
        match tool["name"].as_str() {
            Some("read") => {
                tool["description"] = Value::String(
                    "Read UTF-8 text (<=1000 lines/call; follow offset) or image. Supports outline:true, symbols:[...] (+references:true), ranges:[[s,e]] (neg from EOF), or raw:true. Full read authorizes overwrite; prefer search+patch for local edits.".into(),
                );
                strip_property_descriptions(&mut tool["input_schema"]);
                if let Some(offset) = tool
                    .pointer_mut("/input_schema/properties/offset")
                    .and_then(Value::as_object_mut)
                {
                    offset.insert(
                        "description".into(),
                        Value::String("1-based line offset.".into()),
                    );
                }
            }
            Some("list") => {
                tool["description"] = Value::String(
                    "List directory page (default workspace root); resume with cursor.".into(),
                );
                strip_property_descriptions(&mut tool["input_schema"]);
            }
            Some("search") => {
                tool["description"] = Value::String(
                    "Literal UTF-8 search (query/patterns, optional glob). Single hits `N: `; blocks `@@N` (`: ` hit, `  ` ctx). Strip prefixes for patch.expected; never patch [truncated]. Repeat args with cursor.".into(),
                );
                strip_property_descriptions(&mut tool["input_schema"]);
                if let Some(ctx) = tool
                    .pointer_mut("/input_schema/properties/context_lines")
                    .and_then(Value::as_object_mut)
                {
                    ctx.insert("description".into(), Value::String("Capped at 3.".into()));
                }
            }
            Some("patch") => {
                tool["description"] = Value::String(
                    "Apply ordered edits to path (and optional atomic files:[{path,edits}]). Match unique raw text from read/search (strip `N: `/`N- ` prefixes; never line numbers, headers or [truncated]). Unique search hits need no complete read; LF matches CRLF. Partial batch keeps matched edits and returns rejected ones with recovery text (resend only those; then_run skipped). Success authorizes overwrite; no confirmation read. Independent paths may share a turn. Attach any check/test as then_run on the last edit instead of a separate shell call; it runs after success and reports both results (a failed check keeps the edit unless rollback_on_check_fail:true). Add then_run.final to finish immediately on exit 0.".into(),
                );
                strip_property_descriptions(&mut tool["input_schema"]);
            }
            Some("write") => {
                tool["description"] = Value::String(
                    "Write full UTF-8 file (creates parents). Omit expected to create or after full read/write/patch; stale content rejected. Prefer patch for local edits. No confirmation read; independent paths may share a turn. Attach any check/test as then_run on the last edit instead of a separate shell call; it runs after success and reports both results (a failed check keeps the edit). Add then_run.final to finish immediately on exit 0.".into(),
                );
                strip_property_descriptions(&mut tool["input_schema"]);
            }
            Some("shell") => {
                let is_windows = tool["description"]
                    .as_str()
                    .is_some_and(|d| d.contains("PowerShell"));
                let interp = if is_windows {
                    "Run in workspace. No args: PowerShell script (save $LASTEXITCODE and exit it); with args: literal exec. Prefer command+args."
                } else {
                    "Run in workspace. No args: bash -c (use &&/set -e/pipefail); with args: literal exec. Prefer command+args."
                };
                tool["description"] = Value::String(format!(
                    "{interp} Use file tools for edits. Past yield_ms (background=true: at once; last pending call awaits <=30s) it becomes a job whose completion arrives automatically; use shell_job to inspect/read/wait/cancel, never poll. For persistent servers/daemons, start with `nohup CMD > /tmp/name.log 2>&1 &`. stdin=true pipes stdin (feed via shell_job input, eof closes)."
                ));
                strip_property_descriptions(&mut tool["input_schema"]);
            }
            _ => {}
        }
        condense_job_and_check_guidance(tool);
    }
}

fn strip_property_descriptions(schema: &mut Value) {
    match schema {
        Value::Object(map) => {
            map.remove("description");
            for child in map.values_mut() {
                strip_property_descriptions(child);
            }
        }
        Value::Array(items) => {
            for child in items {
                strip_property_descriptions(child);
            }
        }
        _ => {}
    }
}

/// Strips JSON Schema validation keywords that Slim enforces natively in Rust
/// admission/deserialization (`additionalProperties`, `minimum`, `maximum`,
/// `minLength`, `maxLength`, `minItems`, `maxItems`, `default`). Saves ~2 KB
/// (~500 tokens) per turn across all advertised tools without altering types
/// or required fields.
fn strip_redundant_validation_keywords(tools: &mut [Value]) {
    fn strip_value(schema: &mut Value) {
        match schema {
            Value::Object(map) => {
                for key in [
                    "additionalProperties",
                    "minimum",
                    "maximum",
                    "minLength",
                    "maxLength",
                    "minItems",
                    "maxItems",
                    "default",
                ] {
                    map.remove(key);
                }
                for child in map.values_mut() {
                    strip_value(child);
                }
            }
            Value::Array(items) => {
                for child in items {
                    strip_value(child);
                }
            }
            _ => {}
        }
    }
    for tool in tools {
        if let Some(schema) = tool.get_mut("input_schema") {
            strip_value(schema);
        }
    }
}

// Same rules in fewer tokens: these schemas ride on every provider turn.
fn condense_job_and_check_guidance(tool: &mut Value) {
    let replacements: &[(&str, &str)] = match tool["name"].as_str() {
        Some("write" | "patch") => &[(
            "When a check or test command exists, attach it as then_run on the last edit instead of a separate shell call: it runs only after the write succeeds, waits, and reports both results; a failed command leaves the edit applied.",
            "Attach any check/test as then_run on the last edit instead of a separate shell call; it runs after success and reports both results (a failed check keeps the edit).",
        ), (
            "When a check or test command exists, attach it as then_run on the last edit instead of a separate shell call: it runs only after the patch succeeds, waits, and reports both results; a failed command leaves the edit applied.",
            "Attach any check/test as then_run on the last edit instead of a separate shell call; it runs after success and reports both results (a failed check keeps the edit).",
        )],
        Some("shell") => &[(
            "In the agent loop, returns a job after yield_ms; continue independent work. Completion is delivered automatically; use shell_job to list, inspect, read output, wait, interrupt or cancel; do not poll. background=true yields immediately. stdin=true pipes the job's stdin; feed it with shell_job input (eof closes it). TUI jobs survive responses within the session; headless waits. Run cancellation stops jobs launched by that run; do not detach child processes.",
            "Past yield_ms (background=true: at once) it becomes a job whose completion is delivered automatically; continue independent work, use shell_job to inspect, read output, wait or cancel, and never poll or detach child processes. stdin=true pipes the job's stdin; feed it with shell_job input (eof closes it).",
        )],
        _ => &[],
    };
    let Some(description) = tool["description"].as_str() else {
        return;
    };
    let mut condensed = description.to_owned();
    for (long, short) in replacements {
        condensed = condensed.replace(long, short);
    }
    tool["description"] = Value::String(condensed);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_candidates_reduce_bytes_without_changing_native_contracts() {
        let registry = crate::tools::ToolRegistry::default();
        let baseline = registry.definitions_for_mode(crate::OperatingMode::Auto);
        let mut aliases = baseline.clone();
        hide_legacy_fields(&mut aliases);
        let mut prose = aliases.clone();
        deduplicate_descriptions(&mut prose);
        let sizes =
            [&baseline, &aliases, &prose].map(|tools| serde_json::to_vec(tools).unwrap().len());
        eprintln!(
            "native_schema_bytes baseline={} aliases={} aliases_and_prose={}",
            sizes[0], sizes[1], sizes[2]
        );
        assert!(sizes[2] < sizes[1] && sizes[1] < sizes[0]);
        assert_eq!(
            registry.definitions_for_mode(crate::OperatingMode::Auto),
            baseline
        );
        let patch = prose.iter().find(|tool| tool["name"] == "patch").unwrap();
        assert_eq!(patch["input_schema"]["required"], json!(["path", "edits"]));
        assert_eq!(
            patch["input_schema"]["properties"]["edits"]["items"]["required"],
            json!(["expected", "replacement"])
        );
        let description = patch["description"].as_str().unwrap();
        for rule in [
            "ordered edits",
            "unique raw text",
            "read/search",
            "`N: `/`N- `",
            "never line numbers",
            "[truncated]",
            "no complete read",
            "CRLF",
            "rejected",
            "recovery",
            "no confirmation read",
            "Independent paths",
        ] {
            assert!(description.contains(rule), "missing {rule}");
        }
        let mut description_free_baseline = aliases;
        let mut description_free_candidate = prose;
        fn strip_descriptions(value: &mut Value) {
            match value {
                Value::Object(map) => {
                    map.remove("description");
                    for child in map.values_mut() {
                        strip_descriptions(child);
                    }
                }
                Value::Array(items) => {
                    for child in items {
                        strip_descriptions(child);
                    }
                }
                _ => {}
            }
        }
        for tool in description_free_baseline
            .iter_mut()
            .chain(&mut description_free_candidate)
        {
            strip_descriptions(tool);
        }
        assert_eq!(description_free_baseline, description_free_candidate);
    }

    #[test]
    fn job_and_check_guidance_is_condensed_without_dropping_rules() {
        let registry = crate::tools::ToolRegistry::default();
        let native = registry.definitions_for_mode(crate::OperatingMode::Auto);
        let mut provider = native.clone();
        compact_provider_definitions(&mut provider);
        let description = |tools: &[Value], name: &str| {
            tools
                .iter()
                .find(|tool| tool["name"] == name)
                .and_then(|tool| tool["description"].as_str())
                .unwrap_or_default()
                .to_owned()
        };
        for (name, rules) in [
            (
                "write",
                &[
                    "then_run",
                    "last edit",
                    "instead of a separate shell call",
                    "keeps the edit",
                    "then_run.final",
                ][..],
            ),
            (
                "patch",
                &[
                    "then_run",
                    "last edit",
                    "instead of a separate shell call",
                    "keeps the edit",
                    "then_run.final",
                ][..],
            ),
            (
                "shell",
                &[
                    "yield_ms",
                    "background=true",
                    "shell_job",
                    "never poll",
                    "nohup",
                    "Use file tools for edits",
                    "stdin=true",
                ][..],
            ),
        ] {
            let condensed = description(&provider, name);
            assert!(
                !condensed.contains("When a check or test command exists"),
                "{name} kept the long guidance"
            );
            assert!(
                !condensed.contains("TUI jobs survive"),
                "{name} kept the long guidance"
            );
            assert!(
                condensed.len() < description(&native, name).len(),
                "{name} did not shrink"
            );
            for rule in rules {
                assert!(condensed.contains(rule), "{name} lost {rule}");
            }
        }
    }

    #[test]
    fn compact_provider_definitions_strips_redundant_validation_keywords() {
        let registry = crate::tools::ToolRegistry::default();
        let baseline = registry.definitions_for_mode(crate::OperatingMode::Auto);
        let mut compacted = baseline.clone();
        compact_provider_definitions(&mut compacted);
        let baseline_bytes = serde_json::to_vec(&baseline).unwrap().len();
        let compacted_bytes = serde_json::to_vec(&compacted).unwrap().len();
        eprintln!(
            "compact_provider_definitions baseline={baseline_bytes} compacted={compacted_bytes} saved_pct={:.1}%",
            (1.0 - (compacted_bytes as f64 / baseline_bytes as f64)) * 100.0
        );
        // Native 6 tools shrink by >45% from baseline.
        assert!(
            compacted_bytes * 100 <= baseline_bytes * 55,
            "expected >=45% reduction: baseline={baseline_bytes}, compacted={compacted_bytes}"
        );
        let json_str = serde_json::to_string(&compacted).unwrap();
        for forbidden in [
            "\"additionalProperties\"",
            "\"minimum\"",
            "\"maximum\"",
            "\"minLength\"",
            "\"maxLength\"",
            "\"minItems\"",
            "\"maxItems\"",
            "\"default\"",
        ] {
            assert!(
                !json_str.contains(forbidden),
                "compacted schema still contains {forbidden}"
            );
        }
    }
}
