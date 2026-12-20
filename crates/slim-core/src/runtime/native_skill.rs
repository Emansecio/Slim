use super::*;

pub(super) fn skill_tool_definition() -> Value {
    json!({
        "name": "skill",
        "description": "List skills ({list:true}) or load SKILL.md by name.",
        "input_schema": {
            "type": "object",
            "properties": {
                "name": {"type": "string"},
                "list": {"type": "boolean"},
                "script": {"type": "string"}
            },
            "additionalProperties": false
        }
    })
}

pub(super) fn render_skill_list(discovery: &DiscoveryResult) -> ToolResult {
    let mut lines: Vec<String> = discovery
        .active_entries()
        .iter()
        .map(|entry| format!("{}: {}", entry.name, entry.metadata.description))
        .collect();
    if lines.is_empty() {
        lines.push("no skills found".into());
    }
    lines.extend(discovery.diagnostic_lines());
    ToolResult::ok("skill", lines.join("\n"))
}

pub(super) fn run_skill_dispatch(
    mode: crate::OperatingMode,
    cwd: &Path,
    arguments: &str,
    cached: Option<DiscoveryResult>,
) -> ToolResult {
    run_skill_dispatch_with_error(mode, cwd, arguments, cached, None)
}

pub(super) fn run_skill_dispatch_with_error(
    mode: crate::OperatingMode,
    cwd: &Path,
    arguments: &str,
    cached: Option<DiscoveryResult>,
    cached_error: Option<&str>,
) -> ToolResult {
    let args: Value = match serde_json::from_str(arguments) {
        Ok(args) => args,
        Err(error) => {
            return ToolResult::fail("skill", format!("invalid skill arguments: {error}"))
        }
    };
    let list = match args.get("list") {
        None => false,
        Some(Value::Bool(value)) => *value,
        Some(_) => {
            return ToolResult::fail("skill", "invalid skill arguments: list must be a boolean")
        }
    };
    let script = match args.get("script") {
        None => None,
        Some(Value::String(value)) => Some(value.as_str()),
        Some(_) => {
            return ToolResult::fail("skill", "invalid skill arguments: script must be a string")
        }
    };
    if list {
        return match cached {
            Some(discovery) => render_skill_list(&discovery),
            None => {
                if let Some(error) = cached_error {
                    return ToolResult::fail("skill", format!("skill discovery failed: {error}"));
                }
                match discover_workspace(cwd) {
                    Ok(discovery) => render_skill_list(&discovery),
                    Err(error) => {
                        ToolResult::fail("skill", format!("skill discovery failed: {error}"))
                    }
                }
            }
        };
    }
    let Some(name) = args
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
    else {
        return ToolResult::fail("skill", "skill needs a name (or list:true)");
    };
    let discovery = match cached {
        Some(discovery) => discovery,
        None => {
            if let Some(error) = cached_error {
                return ToolResult::fail("skill", format!("skill discovery failed: {error}"));
            }
            let Ok(discovery) = discover_workspace(cwd) else {
                return ToolResult::fail("skill", format!("skill discovery failed for {name}"));
            };
            discovery
        }
    };
    let Some(entry) = discovery.active(name) else {
        return ToolResult::fail("skill", format!("skill not found: {name}"));
    };
    if script.is_none() {
        return match crate::skills::read_body(entry.path.join("SKILL.md")) {
            Ok(body) => ToolResult::ok("skill", body),
            Err(error) => ToolResult::fail("skill", format!("skill instructions failed: {error}")),
        };
    }
    let script = crate::skills::default_skill_script(script);
    match crate::skills::fallback_skill_body_checked(&entry.path, script) {
        Ok(Some(body)) => return ToolResult::ok("skill", body),
        Ok(None) => {}
        Err(error) => {
            return ToolResult::fail("skill", format!("skill instructions failed: {error}"));
        }
    }
    // The model cannot grant user trust, so a script never runs from here.
    let error = crate::skills::validate_invocation(mode, false)
        .err()
        .unwrap_or(crate::skills::SkillInvocationError::TrustRequired);
    ToolResult::fail("skill", format!("skill failed: {error}"))
}

struct CachedSkillDiscovery {
    fs_epoch: u64,
    roots_mtime: [Option<std::time::SystemTime>; 3],
    built_at: std::time::Instant,
    result: Result<DiscoveryResult, String>,
}

const SKILL_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(10);
const SKILL_CACHE_MAX_ENTRIES: usize = 32;

static SKILL_DISCOVERY_CACHE: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, CachedSkillDiscovery>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

fn dir_mtime(path: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(path).ok().and_then(|m| m.modified().ok())
}

fn skill_roots_mtime(cwd: &Path) -> [Option<std::time::SystemTime>; 3] {
    [
        dir_mtime(cwd),
        dir_mtime(&cwd.join(".slim/skills")),
        dir_mtime(&cwd.join(".agents/skills")),
    ]
}

/// Process-wide cached `discover_workspace` keyed by canonical cwd, `fs_epoch`,
/// root/skills directory mtimes, and a 10s TTL.
pub(super) fn discover_workspace_cached(cwd: &Path) -> Result<DiscoveryResult, String> {
    let canonical = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let daemon = crate::project_index::existing_for_workspace(&canonical);
    let fs_epoch = daemon.as_ref().map_or(0, |d| d.fs_epoch());
    let watcher_active = daemon.as_ref().is_some_and(|d| d.watcher_active());
    let roots_mtime = skill_roots_mtime(&canonical);
    let now = std::time::Instant::now();
    {
        let cache = SKILL_DISCOVERY_CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = cache.get(&canonical) {
            let fresh = if watcher_active {
                entry.fs_epoch == fs_epoch && entry.roots_mtime == roots_mtime
            } else {
                entry.fs_epoch == fs_epoch
                    && entry.roots_mtime == roots_mtime
                    && now.saturating_duration_since(entry.built_at) <= SKILL_CACHE_TTL
            };
            if fresh {
                return entry.result.clone();
            }
        }
    }
    let result = discover_workspace(cwd).map_err(|error| error.to_string());
    let mut cache = SKILL_DISCOVERY_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if cache.len() >= SKILL_CACHE_MAX_ENTRIES {
        cache.clear();
    }
    cache.insert(
        canonical,
        CachedSkillDiscovery {
            fs_epoch,
            roots_mtime,
            built_at: std::time::Instant::now(),
            result: result.clone(),
        },
    );
    result
}

/// Populates the process-wide skill discovery cache off the critical path.
pub(super) fn prewarm_skill_discovery(cwd: &Path) {
    if cwd.is_dir() {
        let _ = discover_workspace_cached(cwd);
    }
}

impl Runtime {
    /// Skill discovery memoized for the current loop run, keyed by cwd.
    /// Caches errors too so broken roots are not re-scanned on every tool call.
    #[cfg(test)]
    pub(super) fn cached_skill_discovery(&mut self, cwd: &Path) -> Option<DiscoveryResult> {
        if let Some((dir, discovery)) = self.skill_discovery_cache.as_ref() {
            if dir == cwd {
                return discovery.clone();
            }
        }
        match discover_workspace_cached(cwd) {
            Ok(discovery) => {
                self.skill_discovery_error = None;
                self.skill_discovery_cache = Some((cwd.to_path_buf(), Some(discovery.clone())));
                Some(discovery)
            }
            Err(error) => {
                self.skill_discovery_error = Some((cwd.to_path_buf(), error));
                self.skill_discovery_cache = Some((cwd.to_path_buf(), None));
                None
            }
        }
    }

    /// Async counterpart to [`Self::cached_skill_discovery`] that offloads
    /// directory scans onto `spawn_blocking`.
    pub(super) async fn cached_skill_discovery_async(
        &mut self,
        cwd: &Path,
    ) -> Option<DiscoveryResult> {
        if let Some((dir, discovery)) = self.skill_discovery_cache.as_ref() {
            if dir == cwd {
                return discovery.clone();
            }
        }
        let cwd_owned = cwd.to_path_buf();
        let outcome = tokio::task::spawn_blocking(move || discover_workspace_cached(&cwd_owned)).await;
        match outcome {
            Ok(Ok(discovery)) => {
                self.skill_discovery_error = None;
                self.skill_discovery_cache = Some((cwd.to_path_buf(), Some(discovery.clone())));
                Some(discovery)
            }
            Ok(Err(error)) => {
                self.skill_discovery_error = Some((cwd.to_path_buf(), error));
                self.skill_discovery_cache = Some((cwd.to_path_buf(), None));
                None
            }
            Err(error) => {
                self.skill_discovery_error =
                    Some((cwd.to_path_buf(), format!("skill discovery task failed: {error}")));
                self.skill_discovery_cache = Some((cwd.to_path_buf(), None));
                None
            }
        }
    }

    pub(super) async fn execute_skill(
        &mut self,
        mode: crate::OperatingMode,
        cwd: &Path,
        invocation: ToolInvocation<'_>,
        next_seq: u64,
    ) -> Result<(ToolResult, u64), ProviderError> {
        self.ensure_not_cancelled()?;
        let mut seq = next_seq;
        let started_at = self.begin_tool(invocation, &mut seq)?;
        let cached_discovery = self.cached_skill_discovery_async(cwd).await;
        let cached_error = self
            .skill_discovery_error
            .as_ref()
            .filter(|(dir, _)| dir == cwd)
            .map(|(_, error)| error.clone());
        let cwd_owned = cwd.to_path_buf();
        let raw_arguments = invocation.arguments.to_owned();
        let native_work = self
            .cancellation
            .as_ref()
            .map(CancellationToken::track_native_work);
        let mut result = tokio::task::spawn_blocking(move || {
            let _work = native_work;
            run_skill_dispatch_with_error(
                mode,
                &cwd_owned,
                &raw_arguments,
                cached_discovery,
                cached_error.as_deref(),
            )
        })
        .await
        .unwrap_or_else(|error| ToolResult::fail("skill", format!("skill task failed: {error}")));
        if self.is_cancelled() {
            result.success = false;
        }
        self.finish_tool(invocation, &mut result, started_at, &mut seq, None)?;
        Ok((result, seq))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_skill_body_error_does_not_mask_as_trust_required() {
        let root = std::env::temp_dir().join(format!(
            "slim-skill-fallback-err-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let skill_dir = root.join(".slim/skills/broken-body");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: broken-body\ndescription: valid frontmatter\n---\nbody\n",
        )
        .unwrap();
        let discovery = crate::skills::discover(&[crate::skills::SkillRoot::new(
            root.join(".slim/skills"),
            0,
        )])
        .unwrap();
        // Corrupt SKILL.md after discovery (invalid frontmatter/body) and request default script fallback.
        std::fs::write(skill_dir.join("SKILL.md"), "corrupted-no-frontmatter").unwrap();
        let res = run_skill_dispatch(
            crate::OperatingMode::Auto,
            &root,
            r#"{"name":"broken-body","script":"./"}"#,
            Some(discovery),
        );
        assert!(!res.success);
        assert!(
            res.output.contains("skill instructions failed"),
            "must surface read_body error rather than TrustRequired: {}",
            res.output
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn discover_workspace_cached_invalidates_when_skill_added() {
        let root = std::env::temp_dir().join(format!(
            "slim-skill-cache-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let skills_dir = root.join(".slim/skills");
        std::fs::create_dir_all(&skills_dir).unwrap();

        let first = discover_workspace_cached(&root).expect("initial discovery");
        assert!(first.active("cached-demo").is_none());

        // Second call hits cache with identical result.
        let second = discover_workspace_cached(&root).expect("cached discovery");
        assert!(second.active("cached-demo").is_none());

        // Adding a skill directory updates `.slim/skills` mtime and invalidates cache.
        std::thread::sleep(std::time::Duration::from_millis(20));
        let demo_dir = skills_dir.join("cached-demo");
        std::fs::create_dir_all(&demo_dir).unwrap();
        std::fs::write(
            demo_dir.join("SKILL.md"),
            "---\nname: cached-demo\ndescription: demo skill\n---\nbody\n",
        )
        .unwrap();

        let third = discover_workspace_cached(&root).expect("invalidated discovery");
        assert!(third.active("cached-demo").is_some());
        let _ = std::fs::remove_dir_all(&root);
    }
}
