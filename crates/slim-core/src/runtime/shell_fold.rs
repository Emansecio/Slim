//! Deterministic semantic folding for verbose build/test/lint shell outputs.
//!
//! Keeps raw outputs intact in session artifacts when materialized, while
//! collapsing repetitive compiler/passing-test noise on the provider wire.

use std::fmt::Write as _;

const MIN_FOLD_BYTES: usize = 512;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CommandFlavor {
    Cargo,
    Pytest,
    JsTest,
    GoTest,
    Tsc,
    Eslint,
    SwiftXcode,
    PythonLint,
    JsBuild,
    Docker,
    Git,
    Generic,
}

fn detect_flavor(command: &str, body: &str) -> CommandFlavor {
    let lower_cmd = command.to_ascii_lowercase();
    if lower_cmd.contains("cargo ")
        && (lower_cmd.contains(" test")
            || lower_cmd.contains(" check")
            || lower_cmd.contains(" clippy")
            || lower_cmd.contains(" build"))
    {
        return CommandFlavor::Cargo;
    }
    if lower_cmd.contains("pytest") || lower_cmd.contains("py.test") {
        return CommandFlavor::Pytest;
    }
    if lower_cmd.contains("jest")
        || lower_cmd.contains("vitest")
        || lower_cmd.contains("npm test")
        || lower_cmd.contains("pnpm test")
        || lower_cmd.contains("bun test")
        || lower_cmd.contains("playwright")
        || lower_cmd.contains("mocha")
    {
        return CommandFlavor::JsTest;
    }
    if lower_cmd.contains("go test") {
        return CommandFlavor::GoTest;
    }
    if lower_cmd.contains("tsc") || body.contains("): error TS") {
        return CommandFlavor::Tsc;
    }
    if lower_cmd.contains("eslint") {
        return CommandFlavor::Eslint;
    }
    if lower_cmd.contains("swift test")
        || lower_cmd.contains("swift build")
        || lower_cmd.contains("xcodebuild")
    {
        return CommandFlavor::SwiftXcode;
    }
    if lower_cmd.contains("ruff")
        || lower_cmd.contains("mypy")
        || lower_cmd.contains("pip ")
        || lower_cmd.contains("uv ")
    {
        return CommandFlavor::PythonLint;
    }
    if lower_cmd.contains("npm ")
        || lower_cmd.contains("pnpm ")
        || lower_cmd.contains("yarn ")
        || lower_cmd.contains("bun ")
        || lower_cmd.contains("vite")
        || lower_cmd.contains("next ")
        || lower_cmd.contains("webpack")
        || lower_cmd.contains("turbo")
    {
        return CommandFlavor::JsBuild;
    }
    if lower_cmd.contains("docker ") {
        return CommandFlavor::Docker;
    }
    if lower_cmd.starts_with("git ") || lower_cmd.contains(" git ") {
        return CommandFlavor::Git;
    }
    CommandFlavor::Generic
}

/// Attempts to compress verbose build/test/lint shell output. Returns `None`
/// when output is small or folding does not save >=35%.
pub(crate) fn fold_shell_output(command: &str, raw_output: &str, success: bool) -> Option<String> {
    if raw_output.len() < MIN_FOLD_BYTES {
        return None;
    }
    let flavor = detect_flavor(command, raw_output);
    let (header, rest) = match raw_output.split_once('\n') {
        Some((first, rest))
            if first.starts_with("exit ") || first.starts_with("exit_code=") =>
        {
            (Some(first), rest)
        }
        _ => (None, raw_output),
    };
    let folded_body = match flavor {
        CommandFlavor::Cargo => fold_cargo(rest, success),
        CommandFlavor::Pytest => fold_pytest(rest, success),
        CommandFlavor::JsTest => fold_js_test(rest, success),
        CommandFlavor::GoTest => fold_go_test(rest, success),
        CommandFlavor::Tsc | CommandFlavor::Eslint => fold_lint_or_tsc(rest, success),
        CommandFlavor::SwiftXcode => fold_swift_or_xcode(rest, success),
        CommandFlavor::PythonLint => fold_lint_or_tsc(rest, success),
        CommandFlavor::JsBuild => fold_js_build(rest, success),
        CommandFlavor::Docker => fold_docker(rest, success),
        CommandFlavor::Git => fold_git(rest, success),
        CommandFlavor::Generic => super::distill::distill_json_for_model(rest)
            .map(|d| d.text)
            .or_else(|| super::distill::distill_generic_log(rest)),
    }
    .or_else(|| super::distill::distill_json_for_model(rest).map(|d| d.text))
    .or_else(|| super::distill::distill_generic_log(rest))?;
    let mut out = String::with_capacity(folded_body.len() + 64);
    if let Some(h) = header {
        out.push_str(h);
        out.push('\n');
    }
    out.push_str(folded_body.trim_end());
    let orig_len = raw_output.len();
    let approx_final = out.len() + 48;
    if approx_final > orig_len.saturating_mul(85) / 100 {
        return None;
    }
    let _ = write!(
        out,
        "\n[folded {}->{}B; full in artifact]",
        orig_len,
        out.len() + 36
    );
    Some(out)
}

fn is_cargo_noise(trimmed: &str) -> bool {
    trimmed.starts_with("Compiling ")
        || trimmed.starts_with("Checking ")
        || trimmed.starts_with("Downloading ")
        || trimmed.starts_with("Downloaded ")
        || trimmed.starts_with("Updating ")
        || trimmed.starts_with("Fresh ")
        || trimmed.starts_with("Locking ")
        || trimmed.starts_with("Adding ")
        || trimmed.starts_with("Packaging ")
        || trimmed.starts_with("Blocking waiting for file lock")
}

fn cluster_failures(entries: &[(String, String)], max_names: usize) -> Vec<String> {
    let mut order: Vec<String> = Vec::new();
    let mut groups: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    for (test_name, err) in entries {
        let key = err.trim().to_owned();
        let entry = groups.entry(key.clone()).or_insert_with(|| {
            order.push(key);
            Vec::new()
        });
        entry.push(test_name.clone());
    }
    let mut out = Vec::new();
    for sig in order {
        let Some(names) = groups.get(&sig) else {
            continue;
        };
        if names.len() > 1 {
            out.push(format!("[{}x] {sig}", names.len()));
            let shown: Vec<&str> = names.iter().take(max_names).map(String::as_str).collect();
            let extra = names.len().saturating_sub(max_names);
            if extra > 0 {
                out.push(format!("  tests: {} (+{extra} more)", shown.join(", ")));
            } else {
                out.push(format!("  tests: {}", shown.join(", ")));
            }
        } else {
            out.push(format!("{}: {sig}", names[0]));
        }
    }
    out
}

fn has_duplicate_signatures(entries: &[(String, String)]) -> bool {
    let mut seen = std::collections::HashSet::new();
    entries.iter().any(|(_, sig)| !seen.insert(sig.trim()))
}

fn unwrap_banner(trimmed: &str, ch: char) -> Option<&str> {
    let lead = trimmed.chars().take_while(|&c| c == ch).count();
    let trail = trimmed.chars().rev().take_while(|&c| c == ch).count();
    if lead < 3 || trail < 3 || lead + trail >= trimmed.len() {
        return None;
    }
    let byte_start = trimmed
        .char_indices()
        .nth(lead)
        .map(|(i, _)| i)?;
    let byte_end = trimmed
        .char_indices()
        .rev()
        .nth(trail.saturating_sub(1))
        .map(|(i, _)| i)?;
    if byte_start >= byte_end {
        return None;
    }
    let inner = trimmed[byte_start..byte_end].trim();
    (!inner.is_empty()).then_some(inner)
}

fn trim_panic_column(loc: &str) -> &str {
    let trimmed = loc.trim().trim_end_matches(':');
    if let Some((before_col, col)) = trimmed.rsplit_once(':') {
        if !col.is_empty() && col.bytes().all(|b| b.is_ascii_digit()) {
            // Only strip trailing column when a line number remains before it.
            if let Some((_, line)) = before_col.rsplit_once(':') {
                if !line.is_empty() && line.bytes().all(|b| b.is_ascii_digit()) {
                    return before_col;
                }
            }
        }
    }
    trimmed
}

fn fold_cargo(body: &str, success: bool) -> Option<String> {
    let mut compiled = 0usize;
    let mut warnings = 0usize;
    let mut passed_tests = 0usize;
    let mut keep = Vec::<String>::new();
    let mut panic_entries = Vec::<(String, String)>::new();
    let mut pending_panic_reason = false;
    let mut test_results = Vec::<String>::new();
    let mut finished_line = None::<String>;
    let mut in_error_block = false;
    let mut error_lines = 0usize;

    for line in body.lines() {
        let trimmed = line.trim_start();
        if pending_panic_reason {
            pending_panic_reason = false;
            if !trimmed.is_empty()
                && !trimmed.starts_with("note:")
                && !trimmed.starts_with("stack backtrace:")
                && !trimmed.starts_with("thread '")
                && !trimmed.starts_with("test result:")
            {
                if let Some(last) = panic_entries.last_mut() {
                    let reason: String = trimmed.chars().take(120).collect();
                    last.1.push_str(" — ");
                    last.1.push_str(&reason);
                }
            }
        }
        if is_cargo_noise(trimmed) {
            compiled += 1;
            in_error_block = false;
            continue;
        }
        if trimmed.starts_with("warning:") || trimmed.starts_with("warning[") {
            warnings += 1;
            if !success && keep.len() < 40 {
                keep.push(line.to_owned());
            }
            in_error_block = false;
            continue;
        }
        if trimmed.starts_with("test ") && trimmed.ends_with(" ... ok") {
            passed_tests += 1;
            in_error_block = false;
            continue;
        }
        if !success && trimmed.starts_with("thread '") {
            if let Some(rest) = trimmed.strip_prefix("thread '") {
                if let Some((name, after)) = rest.split_once("' panicked at ") {
                    let loc = trim_panic_column(after);
                    panic_entries.push((name.to_owned(), format!("panicked at {loc}")));
                    pending_panic_reason = true;
                }
            }
            in_error_block = true;
            error_lines = 0;
            keep.push(line.to_owned());
            continue;
        }
        if trimmed.starts_with("error")
            || trimmed.starts_with("failures:")
            || trimmed.starts_with("panicked at")
        {
            in_error_block = true;
            error_lines = 0;
            keep.push(line.to_owned());
            continue;
        }
        if in_error_block {
            if trimmed.is_empty() && error_lines > 8 {
                in_error_block = false;
            } else if error_lines < 40 {
                keep.push(line.to_owned());
                error_lines += 1;
                continue;
            }
        }
        if trimmed.starts_with("test result:") {
            test_results.push(line.to_owned());
            continue;
        }
        if trimmed.starts_with("Finished ") {
            finished_line = Some(line.to_owned());
            continue;
        }
        if trimmed.starts_with("Running ")
            || trimmed.starts_with("Doc-tests ")
            || (!success && trimmed.starts_with("---- ") && trimmed.ends_with(" ----"))
            || (!success && trimmed.ends_with(" ... FAILED"))
        {
            if !(success && warnings == 0) {
                keep.push(line.to_owned());
            }
        }
    }

    if compiled == 0 && passed_tests == 0 && warnings < 3 && panic_entries.is_empty() {
        return None;
    }

    if success && warnings == 0 {
        let mut summary = format!("[cargo: ok; crates={compiled}, passed={passed_tests}]\n");
        if let Some(last) = test_results.last() {
            summary.push_str(last);
            summary.push('\n');
        } else if let Some(fin) = finished_line {
            summary.push_str(&fin);
            summary.push('\n');
        }
        return Some(summary);
    }

    let mut summary = String::new();
    if compiled > 0 || warnings > 0 || passed_tests > 0 {
        let _ = writeln!(
            summary,
            "[cargo summary: compiled/checked_crates={compiled}, passed_tests={passed_tests}, warnings={warnings}]"
        );
    }
    if has_duplicate_signatures(&panic_entries) {
        let _ = writeln!(
            summary,
            "[cargo failures clustered: {} panicked tests]",
            panic_entries.len()
        );
        for line in cluster_failures(&panic_entries, 8) {
            summary.push_str(&line);
            summary.push('\n');
        }
        for line in keep.iter().filter(|l| {
            let t = l.trim_start();
            t.starts_with("error") || t.starts_with("warning")
        }) {
            summary.push_str(line);
            summary.push('\n');
        }
    } else {
        for line in keep {
            summary.push_str(&line);
            summary.push('\n');
        }
    }
    for line in test_results {
        summary.push_str(&line);
        summary.push('\n');
    }
    if let Some(fin) = finished_line {
        summary.push_str(&fin);
        summary.push('\n');
    }
    Some(summary)
}

fn fold_pytest(body: &str, success: bool) -> Option<String> {
    let mut passed = 0usize;
    let mut keep = Vec::new();
    let mut failed_entries: Vec<(String, String)> = Vec::new();
    let mut summary_lines: Vec<String> = Vec::new();
    let mut current_fail_test: Option<String> = None;
    let mut first_traceback: Vec<String> = Vec::new();
    let mut capturing_first_tb = false;
    let mut capturing = false;
    let mut captured = 0usize;
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.ends_with(" PASSED") || (trimmed.ends_with(" [100%]") && success) {
            passed += 1;
            continue;
        }
        if let Some(inner) = unwrap_banner(trimmed, '=') {
            if inner.contains(" passed") || inner.contains(" failed") || inner.contains(" error") {
                summary_lines.push(inner.to_owned());
                capturing = false;
                capturing_first_tb = false;
                continue;
            }
            if inner.starts_with("FAILURES") || inner.starts_with("ERRORS") {
                capturing = true;
                captured = 0;
                keep.push(line.to_owned());
                continue;
            }
            if inner.starts_with("short test summary") {
                capturing = false;
                capturing_first_tb = false;
                keep.push(line.to_owned());
                continue;
            }
        }
        if let Some(rest) = unwrap_banner(trimmed, '_') {
            current_fail_test = Some(rest.to_owned());
            if first_traceback.is_empty() {
                capturing_first_tb = true;
                first_traceback.push(line.to_owned());
            } else {
                capturing_first_tb = false;
            }
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("FAILED ") {
            let (test_id, err) = match rest.split_once(" - ") {
                Some((id, msg)) => (id.trim().to_owned(), msg.trim().to_owned()),
                None => (rest.trim().to_owned(), "failed".to_owned()),
            };
            let short_name = test_id.rsplit("::").next().unwrap_or(&test_id);
            if let Some(existing) = failed_entries
                .iter_mut()
                .find(|(t, _)| t == &test_id || t == short_name)
            {
                existing.0 = test_id;
                existing.1 = err;
            } else {
                failed_entries.push((test_id, err));
            }
            capturing = true;
            captured = 0;
            keep.push(line.to_owned());
            continue;
        }
        if let Some(err) = trimmed.strip_prefix("E   ") {
            if let Some(test_id) = current_fail_test.take() {
                let short_name = test_id.rsplit("::").next().unwrap_or(&test_id);
                if !failed_entries.iter().any(|(t, _)| {
                    t == &test_id || t.rsplit("::").next() == Some(short_name)
                }) {
                    failed_entries.push((test_id, err.trim().to_owned()));
                }
            }
            if capturing_first_tb && first_traceback.len() < 12 {
                first_traceback.push(line.to_owned());
            }
            capturing = true;
            captured = 0;
            keep.push(line.to_owned());
            continue;
        }
        if !success && capturing_first_tb && first_traceback.len() < 12 {
            first_traceback.push(line.to_owned());
        }
        if !success && capturing && captured < 40 {
            keep.push(line.to_owned());
            captured += 1;
        }
    }
    if keep.is_empty() && passed == 0 && failed_entries.is_empty() && summary_lines.is_empty() {
        return None;
    }
    if success {
        if let Some(last_summary) = summary_lines.last() {
            return Some(format!("[pytest: ok; {last_summary}]\n"));
        }
        return Some(format!("[pytest: ok; {passed} passed]\n"));
    }
    if has_duplicate_signatures(&failed_entries) {
        let mut out = if passed > 0 {
            format!(
                "[pytest: {passed} passed, {} failed (clustered)]\n",
                failed_entries.len()
            )
        } else {
            format!("[pytest: {} failed (clustered)]\n", failed_entries.len())
        };
        for line in cluster_failures(&failed_entries, 8) {
            out.push_str(&line);
            out.push('\n');
        }
        if !first_traceback.is_empty() {
            out.push_str("[first failure traceback]\n");
            for line in first_traceback {
                out.push_str(&line);
                out.push('\n');
            }
        }
        if let Some(last_summary) = summary_lines.last() {
            let _ = writeln!(out, "{last_summary}");
        }
        return Some(out);
    }
    let mut out = if passed > 0 {
        format!("[pytest: {passed} passed lines collapsed]\n")
    } else {
        String::new()
    };
    for line in keep {
        out.push_str(&line);
        out.push('\n');
    }
    for line in summary_lines {
        out.push_str(&line);
        out.push('\n');
    }
    Some(out)
}

fn fold_js_test(body: &str, success: bool) -> Option<String> {
    let mut pass_lines = 0usize;
    let mut keep = Vec::new();
    let mut summary_lines = Vec::new();
    let mut fail_entries: Vec<(String, String)> = Vec::new();
    let mut current_fail: Option<String> = None;
    let mut in_fail = false;
    let mut fail_lines = 0usize;
    for line in body.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("PASS ") || trimmed.starts_with("✓ ") || trimmed.starts_with("✔ ") {
            pass_lines += 1;
            in_fail = false;
            current_fail = None;
            continue;
        }
        if trimmed.starts_with("FAIL ") || trimmed.starts_with("✕ ") || trimmed.starts_with("FAILURES") {
            in_fail = true;
            fail_lines = 0;
            current_fail = Some(trimmed.to_owned());
            keep.push(line.to_owned());
            continue;
        }
        if trimmed.starts_with("Test Suites:")
            || trimmed.starts_with("Test Files")
            || trimmed.starts_with("Tests:")
            || trimmed.starts_with("Tests ")
            || trimmed.starts_with("Duration")
            || trimmed.starts_with("Snapshots:")
        {
            in_fail = false;
            current_fail = None;
            summary_lines.push(line.to_owned());
            continue;
        }
        if !success && in_fail {
            if let Some(name) = current_fail.as_ref() {
                if trimmed.starts_with("Error:")
                    || trimmed.starts_with("TypeError:")
                    || trimmed.starts_with("AssertionError:")
                    || trimmed.starts_with("Expected:")
                {
                    fail_entries.push((name.clone(), trimmed.to_owned()));
                    current_fail = None;
                }
            }
            if fail_lines < 40 {
                keep.push(line.to_owned());
                fail_lines += 1;
            }
        }
    }
    if pass_lines < 3 && keep.is_empty() && summary_lines.is_empty() {
        return None;
    }
    if success {
        let mut out = format!("[js-test: ok; {pass_lines} passed]\n");
        for line in summary_lines {
            out.push_str(&line);
            out.push('\n');
        }
        return Some(out);
    }
    if has_duplicate_signatures(&fail_entries) {
        let mut out = format!(
            "[js-test: {pass_lines} passed, {} failed (clustered)]\n",
            fail_entries.len()
        );
        for line in cluster_failures(&fail_entries, 8) {
            out.push_str(&line);
            out.push('\n');
        }
        for line in summary_lines {
            out.push_str(&line);
            out.push('\n');
        }
        return Some(out);
    }
    let mut out = format!("[js-test: {pass_lines} passed entries collapsed]\n");
    for line in keep {
        out.push_str(&line);
        out.push('\n');
    }
    for line in summary_lines {
        out.push_str(&line);
        out.push('\n');
    }
    Some(out)
}

fn fold_go_test(body: &str, success: bool) -> Option<String> {
    let mut ok_pkgs = 0usize;
    let mut keep = Vec::new();
    for line in body.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("ok ") || trimmed.starts_with("--- PASS:") || trimmed.starts_with("=== RUN ") {
            ok_pkgs += 1;
            continue;
        }
        if trimmed.starts_with("FAIL")
            || trimmed.starts_with("--- FAIL:")
            || !success && (trimmed.contains("_test.go:") || trimmed.starts_with("panic:"))
        {
            if keep.len() < 80 {
                keep.push(line.to_owned());
            }
        }
    }
    if ok_pkgs < 3 && keep.is_empty() {
        return None;
    }
    let mut out = format!("[go test: {ok_pkgs} passing test/package lines collapsed]\n");
    for line in keep {
        out.push_str(&line);
        out.push('\n');
    }
    Some(out)
}

fn fold_lint_or_tsc(body: &str, _success: bool) -> Option<String> {
    let mut kept = Vec::new();
    let mut omitted = 0usize;
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.contains("error TS")
            || trimmed.contains(" error ")
            || trimmed.contains(" problems (")
            || trimmed.starts_with("Found ")
        {
            if kept.len() < 60 {
                kept.push(line.to_owned());
            } else {
                omitted += 1;
            }
        } else if !trimmed.is_empty() {
            omitted += 1;
        }
    }
    if kept.is_empty() || omitted < 8 {
        return None;
    }
    let mut out = kept.join("\n");
    let _ = write!(out, "\n[{omitted} non-error/excess lint lines omitted]");
    Some(out)
}

fn fold_swift_or_xcode(body: &str, success: bool) -> Option<String> {
    let mut compiled = 0usize;
    let mut passed = 0usize;
    let mut kept = Vec::new();
    for line in body.lines() {
        let t = line.trim();
        if t.starts_with("Compiling ")
            || t.starts_with("CompileSwift")
            || t.starts_with("CompileC ")
            || t.starts_with("Ld ")
            || t.starts_with("Build complete!")
        {
            compiled += 1;
            continue;
        }
        if t.contains(" passed (") || t.contains("Test Case ") && t.contains(" passed") {
            passed += 1;
            continue;
        }
        if !success
            || t.contains("error:")
            || t.contains("FAILED")
            || t.contains("Executed ")
            || t.starts_with("warning:")
        {
            kept.push(line);
        }
    }
    if compiled + passed < 6 {
        return None;
    }
    let mut out = String::new();
    let _ = writeln!(
        out,
        "[swift/xcode: {compiled} build steps, {passed} passing test lines omitted]"
    );
    for line in kept.into_iter().take(120) {
        out.push_str(line);
        out.push('\n');
    }
    Some(out)
}

fn fold_js_build(body: &str, success: bool) -> Option<String> {
    let mut skipped = 0usize;
    let mut kept = Vec::new();
    for line in body.lines() {
        let t = line.trim();
        let is_noise = t.starts_with("added ")
            || t.starts_with("Progress:")
            || t.starts_with("Packages:")
            || t.starts_with("transforming (")
            || t.starts_with("rendering chunks")
            || t.starts_with("computing gzip size")
            || t.starts_with("✓ ")
            || t.starts_with("dist/");
        if is_noise && success {
            skipped += 1;
            continue;
        }
        if t.to_ascii_lowercase().contains("error")
            || t.to_ascii_lowercase().contains("warn")
            || t.contains("built in ")
            || t.contains("Compiled ")
            || !success
        {
            kept.push(line);
        } else {
            skipped += 1;
        }
    }
    if skipped < 12 {
        return None;
    }
    let mut out = String::new();
    let _ = writeln!(out, "[js-build: {skipped} progress/asset lines omitted]");
    for line in kept.into_iter().take(100) {
        out.push_str(line);
        out.push('\n');
    }
    Some(out)
}

fn fold_docker(body: &str, success: bool) -> Option<String> {
    let mut cached = 0usize;
    let mut steps = 0usize;
    let mut kept = Vec::new();
    for line in body.lines() {
        let t = line.trim();
        if t.contains("CACHED") && t.starts_with('#') {
            cached += 1;
            continue;
        }
        if t.starts_with('#') && (t.contains(" DONE ") || t.contains(" sha256:") || t.contains(" transferring ")) {
            steps += 1;
            continue;
        }
        if !success || t.contains("ERROR") || t.contains("error") || t.starts_with("naming to ") || t.starts_with("exporting ") {
            kept.push(line);
        } else {
            steps += 1;
        }
    }
    if cached + steps < 10 {
        return None;
    }
    let mut out = String::new();
    let _ = writeln!(out, "[docker: {steps} layer/transfer lines, {cached} cached steps omitted]");
    for line in kept.into_iter().take(120) {
        out.push_str(line);
        out.push('\n');
    }
    Some(out)
}

fn is_lockfile_or_generated(path: &str) -> bool {
    let base = path.rsplit('/').next().unwrap_or(path);
    matches!(
        base,
        "Cargo.lock"
            | "package-lock.json"
            | "pnpm-lock.yaml"
            | "yarn.lock"
            | "bun.lock"
            | "bun.lockb"
            | "poetry.lock"
            | "uv.lock"
            | "Gemfile.lock"
            | "composer.lock"
            | "go.sum"
            | "Podfile.lock"
    ) || base.ends_with(".min.js")
        || base.ends_with(".min.css")
        || base.ends_with(".map")
        || base.ends_with(".snap")
}

fn head_tail_lines(lines: &[&str], max_lines: usize, label: &str) -> String {
    let head = max_lines / 3;
    let tail = max_lines.saturating_sub(head);
    let mut out = String::new();
    for line in lines.iter().take(head) {
        out.push_str(line);
        out.push('\n');
    }
    let omitted = lines.len().saturating_sub(head + tail);
    let _ = writeln!(out, "[{label}: ... {omitted} middle lines omitted ...]");
    for line in lines.iter().skip(lines.len().saturating_sub(tail)) {
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn fold_git(body: &str, _success: bool) -> Option<String> {
    if body.contains("diff --git ") {
        let mut out = String::new();
        let mut changed_any = false;
        let mut sections = body.split("diff --git ");
        let preamble = sections.next().unwrap_or("");
        if !preamble.is_empty() {
            out.push_str(preamble);
            if !out.ends_with('\n') {
                out.push('\n');
            }
        }
        for section in sections {
            let Some((header, rest)) = section.split_once('\n') else {
                out.push_str("diff --git ");
                out.push_str(section);
                continue;
            };
            let path = header
                .rsplit_once(" b/")
                .map(|(_, p)| p.trim_matches('"'))
                .or_else(|| {
                    header
                        .split_whitespace()
                        .nth(1)
                        .map(|p| p.strip_prefix("b/").unwrap_or(p).trim_matches('"'))
                })
                .unwrap_or(header);
            if is_lockfile_or_generated(path) {
                let mut added = 0usize;
                let mut removed = 0usize;
                for line in rest.lines() {
                    if line.starts_with('+') && !line.starts_with("+++ ") {
                        added += 1;
                    } else if line.starts_with('-') && !line.starts_with("--- ") {
                        removed += 1;
                    }
                }
                let _ = writeln!(
                    out,
                    "[git diff: {path} omitted (+{added}/-{removed} lines; lockfile/generated; full in artifact)]"
                );
                changed_any = true;
                continue;
            }
            let _ = writeln!(out, "=== {path} ===");
            changed_any = true;
            for line in rest.lines() {
                if line.starts_with("index ")
                    || line.starts_with("--- a/")
                    || line.starts_with("+++ b/")
                {
                    continue;
                }
                out.push_str(line);
                out.push('\n');
            }
        }
        let folded_lines: Vec<&str> = out.lines().collect();
        if folded_lines.len() > 120 {
            return Some(head_tail_lines(&folded_lines, 120, "git diff"));
        }
        return changed_any.then_some(out);
    }

    let lines: Vec<&str> = body.lines().collect();
    let status_lines = lines
        .iter()
        .filter(|l| {
            let b = l.as_bytes();
            b.len() >= 4
                && matches!(b[0], b' ' | b'M' | b'A' | b'D' | b'R' | b'C' | b'U' | b'?')
                && matches!(b[1], b' ' | b'M' | b'A' | b'D' | b'R' | b'C' | b'U' | b'?')
                && b[2] == b' '
        })
        .count();
    if status_lines >= 40 && status_lines.saturating_mul(2) >= lines.len() {
        let mut out = String::new();
        for line in lines.iter().take(25) {
            out.push_str(line);
            out.push('\n');
        }
        let mut counts: std::collections::BTreeMap<String, usize> =
            std::collections::BTreeMap::new();
        let mut rest_count = 0usize;
        for line in lines.iter().skip(25) {
            let path = line.get(3..).unwrap_or(line).trim();
            let dir = match path.split_once('/') {
                Some((top, _)) => format!("{top}/"),
                None => "(root)".to_owned(),
            };
            *counts.entry(dir).or_insert(0) += 1;
            rest_count += 1;
        }
        let summary = counts
            .into_iter()
            .take(10)
            .map(|(dir, n)| format!("{dir}: {n}"))
            .collect::<Vec<_>>()
            .join(", ");
        let _ = writeln!(
            out,
            "[git status: +{rest_count} more entries ({summary})]"
        );
        return Some(out);
    }

    if lines.len() < 60 {
        return None;
    }
    Some(head_tail_lines(&lines, 50, "git"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cargo_test_success_folds_compiling_and_passing_lines_while_preserving_exit_header() {
        let mut raw = String::from("exit_code=0\nstdout:\nstderr:\n");
        for i in 0..40 {
            raw.push_str(&format!("   Compiling dep-{i} v0.1.0\n"));
        }
        for i in 0..35 {
            raw.push_str(&format!("test mod::case_{i} ... ok\n"));
        }
        raw.push_str("test result: ok. 35 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.42s\n");

        let folded = fold_shell_output("cargo test -p slim-core", &raw, true).expect("should fold");
        assert!(folded.starts_with("exit_code=0\n"));
        assert!(folded.contains("[cargo: ok; crates=40, passed=35]"), "{folded}");
        assert!(folded.contains("test result: ok. 35 passed"));
        assert!(folded.len() < raw.len() / 2);
    }

    #[test]
    fn cargo_test_failure_keeps_error_details_and_collapses_noise() {
        let mut raw = String::from("exit_code=101\nstdout:\n");
        for i in 0..35 {
            raw.push_str(&format!("   Compiling crate-{i} v0.1.0\n"));
            raw.push_str(&format!("test suite::ok_{i} ... ok\n"));
        }
        raw.push_str("failures:\n---- suite::broken stdout ----\nthread 'suite::broken' panicked at src/lib.rs:42:\nassertion failed: 1 == 2\ntest result: FAILED. 35 passed; 1 failed\n");

        let folded = fold_shell_output("cargo test", &raw, false).expect("should fold");
        assert!(folded.starts_with("exit_code=101\n"));
        assert!(folded.contains("panicked at src/lib.rs:42"));
        assert!(folded.contains("assertion failed: 1 == 2"));
        assert!(folded.contains("test result: FAILED"));
    }

    #[test]
    fn small_output_is_returned_unfolded() {
        let small = "exit_code=0\nstdout:\ntest result: ok. 1 passed\n";
        assert!(fold_shell_output("cargo test", small, true).is_none());
    }

    #[test]
    fn json_shell_output_is_distilled_preserving_exit_header() {
        let items: Vec<serde_json::Value> = (1..=15)
            .map(|i| {
                serde_json::json!({
                    "number": i,
                    "state": "OPEN",
                    "author": "thiago",
                    "title": format!("Task item {i}")
                })
            })
            .collect();
        let raw = format!(
            "exit 0\n{}",
            serde_json::to_string_pretty(&serde_json::Value::Array(items)).unwrap()
        );
        let folded = fold_shell_output("gh issue list --json number,state,author,title", &raw, true)
            .expect("JSON shell output should distill");
        assert!(folded.starts_with("exit 0\n"));
        assert!(folded.contains("author=thiago") && folded.contains("state=OPEN"), "{folded}");
        assert!(folded.len() * 100 < raw.len() * 50);
    }

    #[test]
    fn pytest_clusters_duplicate_failures_and_quiets_success() {
        let mut ok_raw = String::from("exit 0\n");
        for i in 0..30 {
            ok_raw.push_str(&format!("tests/test_a.py::test_{i} PASSED\n"));
        }
        ok_raw.push_str("=== 30 passed in 0.42s ===\n");
        let ok_folded = fold_shell_output("pytest", &ok_raw, true).expect("fold pytest ok");
        assert!(ok_folded.contains("[pytest: ok; 30 passed in 0.42s]"), "{ok_folded}");

        let mut fail_raw = String::from("exit 1\n=== FAILURES ===\n");
        for i in 0..10 {
            fail_raw.push_str(&format!(
                "___ test_case_{i} ___\nE   KeyError: 'missing_key'\n{}\n",
                "    traceback line\n".repeat(4)
            ));
        }
        for i in 0..10 {
            fail_raw.push_str(&format!(
                "FAILED tests/test_b.py::test_case_{i} - KeyError: 'missing_key'\n"
            ));
        }
        fail_raw.push_str("=== 10 failed in 0.55s ===\n");
        let fail_folded = fold_shell_output("pytest", &fail_raw, false).expect("fold pytest fail");
        assert!(fail_folded.contains("[10x] KeyError: 'missing_key'"), "{fail_folded}");
        assert!(fail_folded.contains("(+2 more)"), "{fail_folded}");
    }

    #[test]
    fn cargo_and_js_test_cluster_failures_and_quiet_success() {
        let mut cargo_ok = String::from("exit 0\n");
        for i in 0..25 {
            cargo_ok.push_str(&format!("   Compiling crate-{i} v0.1.0\n"));
        }
        for i in 0..20 {
            cargo_ok.push_str(&format!("test suite::case_{i} ... ok\n"));
        }
        cargo_ok.push_str("test result: ok. 20 passed; 0 failed; 0 ignored\n");
        let folded_ok = fold_shell_output("cargo test", &cargo_ok, true).expect("fold cargo ok");
        assert!(folded_ok.contains("[cargo: ok; crates=25, passed=20]"), "{folded_ok}");

        let mut cargo_fail = String::from("exit 101\n");
        for i in 0..10 {
            cargo_fail.push_str(&format!(
                "thread 'mod::t_{i}' panicked at src/lib.rs:42:9:\nboom\n\n"
            ));
        }
        cargo_fail.push_str("test result: FAILED. 0 passed; 10 failed\n");
        let folded_fail =
            fold_shell_output("cargo test", &cargo_fail, false).expect("fold cargo fail");
        assert!(folded_fail.contains("[10x] panicked at src/lib.rs:42"), "{folded_fail}");
        assert!(folded_fail.contains("(+2 more)"), "{folded_fail}");

        let mut js_ok = String::from("exit 0\n");
        for i in 0..35 {
            js_ok.push_str(&format!("✓ src/module/suite.test.ts > test item {i}\n"));
        }
        js_ok.push_str("Tests: 35 passed, 35 total\n");
        let js_folded = fold_shell_output("vitest run", &js_ok, true).expect("fold js ok");
        assert!(js_folded.contains("[js-test: ok; 35 passed]"), "{js_folded}");
    }

    #[test]
    fn fold_git_omits_lockfiles_collapses_headers_and_summarizes_status() {
        let mut diff = String::from("exit 0\n");
        diff.push_str("diff --git a/Cargo.lock b/Cargo.lock\nindex 111..222 100644\n--- a/Cargo.lock\n+++ b/Cargo.lock\n@@ -1,3 +1,3 @@\n");
        for _ in 0..30 {
            diff.push_str("-old = \"1\"\n+new = \"2\"\n");
        }
        diff.push_str("diff --git a/src/main.rs b/src/main.rs\nindex 333..444 100644\n--- a/src/main.rs\n+++ b/src/main.rs\n@@ -1,2 +1,2 @@\n-fn a() {}\n+fn b() {}\n");
        let folded_diff = fold_shell_output("git diff", &diff, true).expect("fold git diff");
        assert!(
            folded_diff.contains("[git diff: Cargo.lock omitted (+30/-30 lines; lockfile/generated; full in artifact)]"),
            "{folded_diff}"
        );
        assert!(folded_diff.contains("=== src/main.rs ==="), "{folded_diff}");
        assert!(!folded_diff.contains("index 333..444"), "{folded_diff}");
        assert!(folded_diff.contains("+fn b() {}"), "{folded_diff}");

        let mut status = String::from("exit 0\n");
        for i in 0..30 {
            status.push_str(&format!(" M src/file_{i}.rs\n"));
        }
        for i in 0..20 {
            status.push_str(&format!("?? docs/doc_{i}.md\n"));
        }
        let folded_status =
            fold_shell_output("git status --short", &status, true).expect("fold git status");
        assert!(folded_status.contains("[git status: +25 more entries"), "{folded_status}");
        assert!(folded_status.contains("docs/: 20"), "{folded_status}");
    }

    #[test]
    fn pytest_wide_banners_cargo_multiline_panic_windows_path_and_git_spaces() {
        let mut pytest_wide = String::from("exit 1\n");
        pytest_wide.push_str("==================== FAILURES ====================\n");
        for i in 0..3 {
            pytest_wide.push_str(&format!(
                "____________________ test_wide_{i} ____________________\nE   ValueError: bad input\n    trace\n"
            ));
        }
        pytest_wide.push_str("================ short test summary info ================\n");
        for i in 0..3 {
            pytest_wide.push_str(&format!(
                "FAILED tests/test_w.py::test_wide_{i} - ValueError: bad input\n"
            ));
        }
        pytest_wide.push_str("==================== 3 failed in 0.12s ====================\n");
        pytest_wide.push_str(&" ".repeat(120));
        let py_out = fold_shell_output("pytest", &pytest_wide, false).expect("wide pytest");
        assert!(py_out.contains("[3x] ValueError: bad input"), "{py_out}");
        assert!(py_out.contains("3 failed in 0.12s"), "{py_out}");

        let mut cargo_win = String::from("exit 101\n");
        for i in 0..8 {
            cargo_win.push_str(&format!(
                "thread 'win::t_{i}' panicked at C:\\repo\\src\\lib.rs:42:9:\nassertion failed: x == y\n\n"
            ));
        }
        cargo_win.push_str("test result: FAILED. 0 passed; 8 failed\n");
        let c_out = fold_shell_output("cargo test", &cargo_win, false).expect("cargo win panic");
        assert!(
            c_out.contains("[8x] panicked at C:\\repo\\src\\lib.rs:42 — assertion failed: x == y"),
            "{c_out}"
        );

        let mut spaced_diff = String::from("exit 0\n");
        spaced_diff.push_str("diff --git a/my docs/Cargo.lock b/my docs/Cargo.lock\nindex 1..2 100644\n--- a/my docs/Cargo.lock\n+++ b/my docs/Cargo.lock\n@@ -1 +1 @@\n");
        for _ in 0..100 {
            spaced_diff.push_str("-old_lock_entry\n+new_lock_entry\n");
        }
        let g_out = fold_shell_output("git diff", &spaced_diff, true).expect("spaced diff");
        assert!(g_out.contains("[git diff: my docs/Cargo.lock omitted (+100/-100 lines"), "{g_out}");
    }
}
