//! Durable capability dispatch contracts for the v2 harness.
//!
//! This module deliberately stops at a local dispatcher boundary.  It records
//! only capability identity, authorization and terminal status; arguments,
//! prompts, credentials and dispatcher output are never written to the
//! session.  Restoring a service rebuilds state but does not invoke anything.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::tools::ToolRegistry;
use crate::OperatingMode;

use super::repository::DurableRepo;
use super::schema_v2::{DurableFact, DurableRecord, ReplayPolicy};

pub const CAPABILITY_SCHEMA_VERSION: u32 = 1;
pub const MAX_CAPABILITY_ID_BYTES: usize = 256;
/// Base IDs reserve room for durable suffixes and session-scoped effect IDs.
pub const MAX_BASE_ID_BYTES: usize = 124;
pub const MAX_TASK_COLLECTION: usize = 128;
pub const MAX_TASK_TEXT_BYTES: usize = 4 * 1024;
pub const MAX_FACT_BYTES: usize = 16 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityKind {
    NativeTool,
    Skill,
    McpTool,
    McpResource,
    McpPrompt,
    ChildAgent,
    Todo,
    Plan,
    Goal,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthorizationRequirement {
    None,
    Trusted,
    Explicit,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthorizationGrant {
    None,
    Trusted,
    Explicit,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilitySelection {
    None,
    ExplicitMcpSelection,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CapabilityDescriptor {
    pub id: String,
    pub kind: CapabilityKind,
    pub allowed_modes: Vec<OperatingMode>,
    pub authorization: AuthorizationRequirement,
    pub replay_policy: ReplayPolicy,
    pub mutates_workspace: bool,
    pub selection: CapabilitySelection,
}

impl CapabilityDescriptor {
    pub fn allows_mode(&self, mode: OperatingMode) -> bool {
        self.allowed_modes.contains(&mode)
    }

    fn authorize_with_selection(
        &self,
        mode: OperatingMode,
        grant: AuthorizationGrant,
        selection_confirmed: bool,
    ) -> Result<(), CapabilityLedgerError> {
        if !self.allows_mode(mode) {
            return Err(CapabilityLedgerError::ModeDenied {
                capability_id: self.id.clone(),
                mode,
            });
        }
        let granted = match self.authorization {
            AuthorizationRequirement::None => true,
            AuthorizationRequirement::Trusted => {
                matches!(
                    grant,
                    AuthorizationGrant::Trusted | AuthorizationGrant::Explicit
                )
            }
            AuthorizationRequirement::Explicit => matches!(grant, AuthorizationGrant::Explicit),
        };
        if !granted {
            return Err(CapabilityLedgerError::AuthorizationRequired {
                capability_id: self.id.clone(),
            });
        }
        if self.selection == CapabilitySelection::ExplicitMcpSelection && !selection_confirmed {
            return Err(CapabilityLedgerError::SelectionRequired {
                capability_id: self.id.clone(),
            });
        }
        Ok(())
    }
}

/// One catalog for native tools, discoverable skills, MCP contracts and
/// state-management capabilities.  It contains metadata only; adding an
/// entry does not execute or connect to anything.
#[derive(Clone, Debug, Default)]
pub struct CapabilityCatalog {
    descriptors: BTreeMap<String, CapabilityDescriptor>,
}

impl CapabilityCatalog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_native_tools() -> Self {
        let mut catalog = Self::new();
        catalog
            .add_native_tools(&ToolRegistry::default())
            .expect("static native tool catalog");
        catalog
            .add_builtin_state_capabilities()
            .expect("static builtin capability catalog");
        catalog
    }

    pub fn add(&mut self, descriptor: CapabilityDescriptor) -> Result<(), CapabilityLedgerError> {
        validate_descriptor(&descriptor)?;
        if self.descriptors.contains_key(&descriptor.id) {
            return Err(CapabilityLedgerError::DuplicateCapability);
        }
        self.descriptors.insert(descriptor.id.clone(), descriptor);
        Ok(())
    }

    pub fn add_native_tools(
        &mut self,
        registry: &ToolRegistry,
    ) -> Result<(), CapabilityLedgerError> {
        let mut next = self.clone();
        for name in registry.names_for_mode(OperatingMode::Auto) {
            let read_only = !registry.mutates_workspace(name).unwrap_or(true);
            let allowed_modes = vec![OperatingMode::Auto];
            // Native tool names are supplied by the static registry and are
            // therefore already bounded and trusted.
            next.add(CapabilityDescriptor {
                id: format!("tool.{name}"),
                kind: CapabilityKind::NativeTool,
                allowed_modes,
                authorization: AuthorizationRequirement::None,
                replay_policy: ReplayPolicy::Never,
                mutates_workspace: !read_only,
                selection: CapabilitySelection::None,
            })?;
        }
        *self = next;
        Ok(())
    }

    pub fn add_skill(&mut self, name: impl Into<String>) -> Result<(), CapabilityLedgerError> {
        self.add_skill_with_trust(name, false)
    }

    pub fn add_skill_with_trust(
        &mut self,
        name: impl Into<String>,
        trusted: bool,
    ) -> Result<(), CapabilityLedgerError> {
        let name = name.into();
        validate_identifier(&name)?;
        self.add(CapabilityDescriptor {
            id: format!("skill.{name}"),
            kind: CapabilityKind::Skill,
            allowed_modes: vec![OperatingMode::Auto],
            authorization: if trusted {
                AuthorizationRequirement::Trusted
            } else {
                AuthorizationRequirement::Explicit
            },
            replay_policy: ReplayPolicy::Never,
            mutates_workspace: true,
            selection: CapabilitySelection::None,
        })
    }

    pub fn add_builtin_state_capabilities(&mut self) -> Result<(), CapabilityLedgerError> {
        let mut next = self.clone();
        for (id, kind) in [
            ("agent.child", CapabilityKind::ChildAgent),
            ("task.todo", CapabilityKind::Todo),
            ("task.plan", CapabilityKind::Plan),
            ("task.goal", CapabilityKind::Goal),
        ] {
            next.add(CapabilityDescriptor {
                id: id.into(),
                kind,
                allowed_modes: vec![OperatingMode::Auto],
                authorization: AuthorizationRequirement::Explicit,
                replay_policy: ReplayPolicy::Never,
                mutates_workspace: false,
                selection: CapabilitySelection::None,
            })?;
        }
        *self = next;
        Ok(())
    }

    pub fn descriptor(&self, id: &str) -> Option<&CapabilityDescriptor> {
        self.descriptors.get(id)
    }

    pub fn list(&self) -> Vec<&CapabilityDescriptor> {
        self.descriptors.values().collect()
    }

    pub fn authorize(
        &self,
        id: &str,
        mode: OperatingMode,
        grant: AuthorizationGrant,
    ) -> Result<&CapabilityDescriptor, CapabilityLedgerError> {
        let descriptor =
            self.descriptor(id)
                .ok_or_else(|| CapabilityLedgerError::UnknownCapability {
                    capability_id: id.into(),
                })?;
        descriptor.authorize_with_selection(mode, grant, false)?;
        Ok(descriptor)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskTodoStatus {
    Pending,
    InProgress,
    Completed,
    Blocked,
    Cancelled,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskGoalAssurance {
    Verified,
    Unverified,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum TaskMutation {
    TodoAdd {
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<TaskTodoStatus>,
    },
    TodoSetStatus {
        /// Older durable records omit the target and retain legacy selection.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<u64>,
        status: TaskTodoStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    PlanAddNode {
        node_id: String,
        dependencies: Vec<String>,
    },
    PlanApprove,
    GoalSetBudget {
        budget: Option<u64>,
    },
    GoalConsume {
        amount: u64,
    },
    GoalComplete {
        assurance: TaskGoalAssurance,
    },
}

impl TaskMutation {
    fn capability_id(&self) -> &'static str {
        match self {
            Self::TodoAdd { .. } | Self::TodoSetStatus { .. } => "task.todo",
            Self::PlanAddNode { .. } | Self::PlanApprove => "task.plan",
            Self::GoalSetBudget { .. } | Self::GoalConsume { .. } | Self::GoalComplete { .. } => {
                "task.goal"
            }
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TaskMutationRequest {
    pub idempotency_key: String,
    pub entity_id: String,
    pub revision: u64,
    pub mutation: TaskMutation,
}

#[derive(Clone, Debug)]
struct TaskState {
    revision: u64,
    mutations: Vec<TaskMutationRequest>,
}

#[derive(Default)]
struct TaskProjection {
    todo_statuses: Vec<TaskTodoStatus>,
    plan_nodes: BTreeMap<String, Vec<String>>,
    plan_approved: bool,
    goal_initialized: bool,
    goal_budget: Option<u64>,
    goal_used: u64,
    goal_paused: bool,
    goal_complete: bool,
}

impl TaskProjection {
    fn todo_index(&self, id: Option<u64>) -> Option<usize> {
        match id {
            Some(id) => usize::try_from(id)
                .ok()
                .filter(|id| *id < self.todo_statuses.len()),
            None => self
                .todo_statuses
                .iter()
                .position(|status| *status == TaskTodoStatus::Pending)
                .or_else(|| self.todo_statuses.len().checked_sub(1)),
        }
    }
}

#[derive(Debug)]
pub struct CapabilityService<R> {
    repo: R,
    catalog: CapabilityCatalog,
    tasks: BTreeMap<String, TaskState>,
    task_idempotency: BTreeMap<String, TaskMutationRequest>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CapabilityLedgerError {
    Persist(String),
    InvalidIdentifier(&'static str),
    DuplicateCapability,
    InvalidCapabilityPolicy(&'static str),
    UnknownCapability {
        capability_id: String,
    },
    ModeDenied {
        capability_id: String,
        mode: OperatingMode,
    },
    AuthorizationRequired {
        capability_id: String,
    },
    SelectionRequired {
        capability_id: String,
    },
    InvalidTaskTransition(&'static str),
    DuplicateMutation(String),
    RevisionConflict {
        entity_id: String,
        expected: u64,
        actual: u64,
    },
    InvalidRecords(String),
    SequenceOverflow,
}

impl fmt::Display for CapabilityLedgerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Persist(message) => write!(formatter, "capability persistence failed: {message}"),
            Self::InvalidIdentifier(field) => write!(formatter, "invalid capability {field}"),
            Self::DuplicateCapability => formatter.write_str("duplicate capability descriptor"),
            Self::InvalidCapabilityPolicy(field) => {
                write!(formatter, "invalid capability policy: {field}")
            }
            Self::UnknownCapability { capability_id } => {
                write!(formatter, "unknown capability: {capability_id}")
            }
            Self::ModeDenied {
                capability_id,
                mode,
            } => write!(
                formatter,
                "capability {capability_id} is unavailable in {mode:?}"
            ),
            Self::AuthorizationRequired { capability_id } => write!(
                formatter,
                "explicit authorization required for {capability_id}"
            ),
            Self::SelectionRequired { capability_id } => {
                write!(
                    formatter,
                    "explicit MCP selection required for {capability_id}"
                )
            }
            Self::InvalidTaskTransition(field) => {
                write!(formatter, "invalid task transition: {field}")
            }
            Self::DuplicateMutation(id) => {
                write!(formatter, "duplicate mutation idempotency key: {id}")
            }
            Self::RevisionConflict {
                entity_id,
                expected,
                actual,
            } => write!(
                formatter,
                "revision conflict for {entity_id}: expected {expected}, actual {actual}"
            ),
            Self::InvalidRecords(message) => {
                write!(formatter, "invalid capability records: {message}")
            }
            Self::SequenceOverflow => formatter.write_str("capability sequence overflowed"),
        }
    }
}

impl std::error::Error for CapabilityLedgerError {}

impl<R> CapabilityService<R> {
    pub fn new(repo: R, catalog: CapabilityCatalog) -> Result<Self, CapabilityLedgerError>
    where
        R: DurableRepo,
    {
        let mut service = Self {
            repo,
            catalog,
            tasks: BTreeMap::new(),
            task_idempotency: BTreeMap::new(),
        };
        validate_base_identifier(&service.repo.header().id)
            .map_err(|_| CapabilityLedgerError::InvalidIdentifier("session id"))?;
        service.restore_records()?;
        Ok(service)
    }

    pub fn repo(&self) -> &R {
        &self.repo
    }

    pub fn repo_mut(&mut self) -> &mut R {
        &mut self.repo
    }

    pub fn into_repo(self) -> R {
        self.repo
    }

    pub fn catalog(&self) -> &CapabilityCatalog {
        &self.catalog
    }

    pub fn apply_task_mutation(
        &mut self,
        request: TaskMutationRequest,
        mode: OperatingMode,
        authorization: AuthorizationGrant,
    ) -> Result<bool, CapabilityLedgerError>
    where
        R: DurableRepo,
    {
        validate_task_request(&request)?;
        let capability_id = request.mutation.capability_id();
        self.catalog.authorize(capability_id, mode, authorization)?;
        if let Some(previous) = self.task_idempotency.get(&request.idempotency_key) {
            if previous == &request {
                return Ok(false);
            }
            return Err(CapabilityLedgerError::DuplicateMutation(
                request.idempotency_key,
            ));
        }
        let actual = self
            .tasks
            .get(&request.entity_id)
            .map(|task| task.revision)
            .unwrap_or(0);
        if self.task_mutations(&request.entity_id).len() >= MAX_TASK_COLLECTION {
            return Err(CapabilityLedgerError::InvalidIdentifier("task mutations"));
        }
        let expected = actual
            .checked_add(1)
            .ok_or(CapabilityLedgerError::RevisionConflict {
                entity_id: request.entity_id.clone(),
                expected: u64::MAX,
                actual,
            })?;
        if request.revision != expected {
            return Err(CapabilityLedgerError::RevisionConflict {
                entity_id: request.entity_id,
                expected,
                actual,
            });
        }
        self.validate_task_transition(&request)?;
        self.append_fact(
            "task.v1",
            request.idempotency_key.clone(),
            json!({
                "schema_version": CAPABILITY_SCHEMA_VERSION,
                "kind": "mutation",
                "request": request,
                "capability_id": capability_id,
                "mode": mode,
                "authorization": authorization,
            }),
        )?;
        self.task_idempotency
            .insert(request.idempotency_key.clone(), request.clone());
        self.tasks
            .entry(request.entity_id.clone())
            .or_insert_with(|| TaskState {
                revision: 0,
                mutations: Vec::new(),
            })
            .mutations
            .push(request.clone());
        self.tasks
            .get_mut(&request.entity_id)
            .expect("task state inserted")
            .revision = request.revision;
        Ok(true)
    }

    pub fn task_revision(&self, entity_id: &str) -> u64 {
        self.tasks
            .get(entity_id)
            .map(|task| task.revision)
            .unwrap_or(0)
    }

    pub fn task_mutations(&self, entity_id: &str) -> Vec<&TaskMutationRequest> {
        self.tasks
            .get(entity_id)
            .map(|task| task.mutations.iter().collect())
            .unwrap_or_default()
    }

    pub fn task_mutation(&self, idempotency_key: &str) -> Option<&TaskMutationRequest> {
        self.task_idempotency.get(idempotency_key)
    }

    /// Authorize a task mutation without consulting idempotency or changing
    /// durable state. Runtime adapters use this before their local typed
    /// projection so an unauthorized replay cannot observe the idempotent
    /// result.
    pub fn authorize_task_mutation(
        &self,
        request: &TaskMutationRequest,
        mode: OperatingMode,
        authorization: AuthorizationGrant,
    ) -> Result<(), CapabilityLedgerError> {
        self.catalog
            .authorize(request.mutation.capability_id(), mode, authorization)
            .map(|_| ())
    }

    fn validate_task_transition(
        &self,
        request: &TaskMutationRequest,
    ) -> Result<(), CapabilityLedgerError> {
        let projection = self.task_projection(&request.entity_id);
        match &request.mutation {
            TaskMutation::TodoAdd { title, status } => {
                if title.chars().count() > MAX_TASK_TEXT_BYTES {
                    return Err(CapabilityLedgerError::InvalidTaskTransition(
                        "todo title too long",
                    ));
                }
                let _ = status;
                Ok(())
            }
            TaskMutation::TodoSetStatus { id, status, .. } => {
                let _target = projection.todo_index(*id).ok_or(
                    CapabilityLedgerError::InvalidTaskTransition("todo id not found"),
                )?;
                let _ = status;
                Ok(())
            }
            TaskMutation::PlanAddNode {
                node_id,
                dependencies,
            } => {
                if projection.plan_nodes.contains_key(node_id) {
                    return Err(CapabilityLedgerError::InvalidTaskTransition(
                        "duplicate plan node",
                    ));
                }
                if dependencies
                    .iter()
                    .any(|dependency| !projection.plan_nodes.contains_key(dependency))
                {
                    return Err(CapabilityLedgerError::InvalidTaskTransition(
                        "plan dependency not found",
                    ));
                }
                Ok(())
            }
            TaskMutation::PlanApprove => {
                if projection.plan_nodes.is_empty() {
                    return Err(CapabilityLedgerError::InvalidTaskTransition("empty plan"));
                }
                if projection.plan_approved {
                    return Err(CapabilityLedgerError::InvalidTaskTransition(
                        "plan already approved",
                    ));
                }
                Ok(())
            }
            TaskMutation::GoalSetBudget { budget: _ } => {
                if projection.goal_initialized {
                    return Err(CapabilityLedgerError::InvalidTaskTransition(
                        "goal budget already initialized",
                    ));
                }
                Ok(())
            }
            TaskMutation::GoalConsume { amount } => {
                if !projection.goal_initialized || projection.goal_budget.is_none() {
                    return Err(CapabilityLedgerError::InvalidTaskTransition(
                        "goal is not initialized",
                    ));
                }
                if projection.goal_complete {
                    return Err(CapabilityLedgerError::InvalidTaskTransition(
                        "goal already complete",
                    ));
                }
                if projection.goal_paused {
                    return Err(CapabilityLedgerError::InvalidTaskTransition(
                        "goal is paused",
                    ));
                }
                let budget = projection.goal_budget.unwrap_or(0);
                if projection.goal_used.saturating_add(*amount) > budget {
                    return Err(CapabilityLedgerError::InvalidTaskTransition(
                        "goal budget exceeded",
                    ));
                }
                Ok(())
            }
            TaskMutation::GoalComplete { .. } => {
                if !projection.goal_initialized {
                    return Err(CapabilityLedgerError::InvalidTaskTransition(
                        "goal is not initialized",
                    ));
                }
                if projection.goal_complete {
                    return Err(CapabilityLedgerError::InvalidTaskTransition(
                        "goal already complete",
                    ));
                }
                Ok(())
            }
        }
    }

    fn task_projection(&self, entity_id: &str) -> TaskProjection {
        self.tasks
            .get(entity_id)
            .map(|task| self.task_projection_from_mutations(&task.mutations))
            .unwrap_or_default()
    }

    /// Rebuilds the typed task state (todos, plan, goal) from an entity's
    /// mutation history. Pure and strictly ordered: later mutations overwrite
    /// earlier effects, matching the stored TaskProjection semantics.
    fn task_projection_from_mutations(&self, mutations: &[TaskMutationRequest]) -> TaskProjection {
        let mut projection = TaskProjection::default();
        for request in mutations {
            match &request.mutation {
                TaskMutation::TodoAdd { status, .. } => {
                    projection
                        .todo_statuses
                        .push(status.clone().unwrap_or(TaskTodoStatus::Pending));
                }
                TaskMutation::TodoSetStatus { id, status, .. } => {
                    if let Some(index) = projection.todo_index(*id) {
                        projection.todo_statuses[index] = status.clone();
                    }
                }
                TaskMutation::PlanAddNode {
                    node_id,
                    dependencies,
                } => {
                    projection
                        .plan_nodes
                        .insert(node_id.clone(), dependencies.clone());
                }
                TaskMutation::PlanApprove => {
                    projection.plan_approved = true;
                }
                TaskMutation::GoalSetBudget { budget } => {
                    projection.goal_initialized = true;
                    projection.goal_budget = *budget;
                    projection.goal_paused = budget.is_none();
                }
                TaskMutation::GoalConsume { amount } => {
                    projection.goal_used = projection.goal_used.saturating_add(*amount);
                    if projection
                        .goal_budget
                        .is_some_and(|budget| projection.goal_used >= budget)
                    {
                        projection.goal_paused = true;
                    }
                }
                TaskMutation::GoalComplete { .. } => {
                    projection.goal_complete = true;
                }
            }
        }
        projection
    }
}

fn validate_task_request(request: &TaskMutationRequest) -> Result<(), CapabilityLedgerError> {
    if request.entity_id.is_empty()
        || request.entity_id.len() > MAX_TASK_TEXT_BYTES
        || request.idempotency_key.is_empty()
        || request.idempotency_key.len() > MAX_TASK_TEXT_BYTES
    {
        return Err(CapabilityLedgerError::InvalidIdentifier("task request"));
    }
    let valid_text = |text: &str| !text.is_empty() && text.len() <= MAX_TASK_TEXT_BYTES;
    match &request.mutation {
        TaskMutation::TodoSetStatus {
            reason: Some(reason),
            ..
        } if reason.trim().is_empty() || reason.len() > 1024 => {
            return Err(CapabilityLedgerError::InvalidTaskTransition(
                "invalid todo reason",
            ));
        }
        TaskMutation::TodoAdd { title, .. } if !valid_text(title) => {
            return Err(CapabilityLedgerError::InvalidIdentifier("task mutation"));
        }
        TaskMutation::PlanAddNode {
            node_id,
            dependencies,
        } if !valid_text(node_id)
            || dependencies.len() > MAX_TASK_COLLECTION
            || dependencies
                .iter()
                .any(|dependency| !valid_text(dependency)) =>
        {
            return Err(CapabilityLedgerError::InvalidIdentifier("task mutation"));
        }
        _ => {}
    }
    Ok(())
}

impl<R> CapabilityService<R>
where
    R: DurableRepo,
{
    fn append_fact(
        &mut self,
        namespace: &str,
        key: String,
        value: Value,
    ) -> Result<(), CapabilityLedgerError> {
        let seq = match self.repo.records().last() {
            Some(record) => record
                .seq()
                .checked_add(1)
                .ok_or(CapabilityLedgerError::SequenceOverflow)?,
            None => 0,
        };
        let fact = DurableFact {
            namespace: namespace.to_owned(),
            key,
            value,
        };
        let fact_bytes = serde_json::to_vec(&fact)
            .map_err(|_| CapabilityLedgerError::InvalidIdentifier("fact"))?
            .len();
        if fact_bytes > MAX_FACT_BYTES {
            return Err(CapabilityLedgerError::InvalidIdentifier("fact"));
        }
        self.repo
            .append(DurableRecord::Fact { seq, fact })
            .map_err(|error| CapabilityLedgerError::Persist(error.to_string()))
    }

    fn restore_records(&mut self) -> Result<(), CapabilityLedgerError> {
        let records = self.repo.records().to_vec();
        for record in records {
            let DurableRecord::Fact { fact, .. } = record else {
                continue;
            };
            let fact_bytes = serde_json::to_vec(&fact)
                .map_err(|_| CapabilityLedgerError::InvalidRecords("fact encoding".into()))?
                .len();
            if fact_bytes > MAX_FACT_BYTES {
                return Err(CapabilityLedgerError::InvalidRecords(
                    "fact exceeds bound".into(),
                ));
            }
            if fact.key.len() > MAX_CAPABILITY_ID_BYTES * 4 {
                return Err(CapabilityLedgerError::InvalidRecords(
                    "fact key exceeds bound".into(),
                ));
            }
            match fact.namespace.as_str() {
                "task.v1" => {
                    let value = fact.value;
                    if value.get("schema_version").and_then(Value::as_u64)
                        != Some(CAPABILITY_SCHEMA_VERSION as u64)
                    {
                        return Err(CapabilityLedgerError::InvalidRecords(
                            "task schema version".into(),
                        ));
                    }
                    let request: TaskMutationRequest =
                        serde_json::from_value(value.get("request").cloned().unwrap_or_default())
                            .map_err(|_| {
                            CapabilityLedgerError::InvalidRecords("task mutation".into())
                        })?;
                    let capability_id = value
                        .get("capability_id")
                        .and_then(Value::as_str)
                        .unwrap_or("task.todo");
                    let mode: OperatingMode =
                        serde_json::from_value(value.get("mode").cloned().unwrap_or_default())
                            .map_err(|_| {
                                CapabilityLedgerError::InvalidRecords("task mode".into())
                            })?;
                    let authorization: AuthorizationGrant = serde_json::from_value(
                        value.get("authorization").cloned().unwrap_or_default(),
                    )
                    .map_err(|_| {
                        CapabilityLedgerError::InvalidRecords("task authorization".into())
                    })?;
                    self.catalog
                        .authorize(capability_id, mode, authorization)
                        .map_err(|_| {
                            CapabilityLedgerError::InvalidRecords(
                                "task authorization mismatch".into(),
                            )
                        })?;
                    self.task_idempotency
                        .insert(request.idempotency_key.clone(), request.clone());
                    self.tasks
                        .entry(request.entity_id.clone())
                        .or_insert_with(|| TaskState {
                            revision: 0,
                            mutations: Vec::new(),
                        })
                        .mutations
                        .push(request.clone());
                    if let Some(task) = self.tasks.get_mut(&request.entity_id) {
                        task.revision = request.revision;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
}

fn validate_identifier(id: &str) -> Result<(), CapabilityLedgerError> {
    if id.is_empty() || id.len() > MAX_CAPABILITY_ID_BYTES || id.chars().any(|c| c.is_control()) {
        return Err(CapabilityLedgerError::InvalidIdentifier("identifier"));
    }
    Ok(())
}

fn validate_base_identifier(id: &str) -> Result<(), CapabilityLedgerError> {
    if id.is_empty() || id.len() > MAX_BASE_ID_BYTES || id.chars().any(|c| c.is_control()) {
        return Err(CapabilityLedgerError::InvalidIdentifier("base identifier"));
    }
    Ok(())
}

fn validate_descriptor(descriptor: &CapabilityDescriptor) -> Result<(), CapabilityLedgerError> {
    validate_identifier(&descriptor.id)?;
    let id = descriptor.id.as_str();
    let kind_ok = match descriptor.kind {
        CapabilityKind::NativeTool => id.starts_with("tool."),
        CapabilityKind::Skill => id.starts_with("skill."),
        CapabilityKind::McpTool => id.starts_with("mcp."),
        CapabilityKind::McpResource => id.starts_with("mcp."),
        CapabilityKind::McpPrompt => id.starts_with("mcp."),
        CapabilityKind::ChildAgent => id == "agent.child",
        CapabilityKind::Todo => id == "task.todo",
        CapabilityKind::Plan => id == "task.plan",
        CapabilityKind::Goal => id == "task.goal",
    };
    if !kind_ok {
        return Err(CapabilityLedgerError::InvalidCapabilityPolicy(
            "capability kind does not match its id prefix",
        ));
    }
    Ok(())
}
