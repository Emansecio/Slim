use slim_core::session::{
    AuthorizationGrant, AuthorizationRequirement, CapabilityCatalog, CapabilityDescriptor,
    CapabilityKind, CapabilityLedgerError, CapabilitySelection, CapabilityService, DurableFact,
    DurableRecord, DurableRepo, DurableSessionHeader, JsonlRepo, MemoryRepo, ReplayPolicy,
    TaskGoalAssurance, TaskMutation, TaskMutationRequest, TaskTodoStatus, MAX_CAPABILITY_ID_BYTES,
};
use slim_core::OperatingMode;
use std::fs;
use std::time::{SystemTime, UNIX_EPOCH};

fn service() -> CapabilityService<MemoryRepo> {
    CapabilityService::new(
        MemoryRepo::new(DurableSessionHeader::new(
            "capability-test",
            "now",
            "D:\\Slim",
            None,
            None,
        )),
        catalog(),
    )
    .expect("service")
}

fn catalog() -> CapabilityCatalog {
    let mut catalog = CapabilityCatalog::with_native_tools();
    catalog.add_skill("review").expect("skill");
    catalog
}

fn service_from_repo(repo: MemoryRepo) -> CapabilityService<MemoryRepo> {
    CapabilityService::new(repo, catalog()).expect("reopen")
}

#[test]
fn catalog_composes_native_and_skill_policy_without_transport() {
    let mut catalog = CapabilityCatalog::with_native_tools();
    catalog.add_skill("review").expect("skill");

    assert!(catalog
        .descriptor("tool.read")
        .expect("read")
        .allows_mode(OperatingMode::Auto));
    assert!(!catalog
        .descriptor("tool.write")
        .expect("write")
        .allows_mode(OperatingMode::Auto));
    assert!(catalog
        .authorize(
            "skill.review",
            OperatingMode::Auto,
            AuthorizationGrant::Explicit
        )
        .is_ok());
}

#[test]
fn jsonl_e2e_task_reopens_without_replay() {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let root = std::env::temp_dir().join(format!("slim-capabilities-{stamp}"));
    fs::create_dir(&root).expect("temp root");
    let path = root.join("session.jsonl");
    let mut service = CapabilityService::new(
        JsonlRepo::create(
            &path,
            DurableSessionHeader::new("jsonl", "now", "D:\\Slim", None, None),
        )
        .expect("jsonl create"),
        catalog(),
    )
    .expect("service");
    assert!(service
        .apply_task_mutation(
            TaskMutationRequest {
                idempotency_key: "plan-1".into(),
                entity_id: "plan".into(),
                revision: 1,
                mutation: TaskMutation::PlanAddNode {
                    node_id: "root".into(),
                    dependencies: Vec::new(),
                },
            },
            OperatingMode::Auto,
            AuthorizationGrant::Explicit
        )
        .expect("task"));
    assert!(service
        .apply_task_mutation(
            TaskMutationRequest {
                idempotency_key: "plan-2".into(),
                entity_id: "plan".into(),
                revision: 2,
                mutation: TaskMutation::PlanApprove,
            },
            OperatingMode::Auto,
            AuthorizationGrant::Explicit,
        )
        .expect("plan approval"));
    drop(service.into_repo());

    let reopened =
        CapabilityService::new(JsonlRepo::open(&path).expect("jsonl reopen"), catalog())
            .expect("restore");
    assert_eq!(reopened.task_revision("plan"), 2);
    drop(reopened);
    fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn typed_task_mutations_are_revisioned_idempotent_and_restorable() {
    let mut service = service();
    let first = TaskMutationRequest {
        idempotency_key: "todo-add-1".into(),
        entity_id: "todo".into(),
        revision: 1,
        mutation: TaskMutation::TodoAdd {
            status: None,
            title: "offline task".into(),
        },
    };
    assert!(service
        .apply_task_mutation(
            first.clone(),
            OperatingMode::Auto,
            AuthorizationGrant::Explicit
        )
        .expect("add"));
    assert!(!service
        .apply_task_mutation(first, OperatingMode::Auto, AuthorizationGrant::Explicit)
        .expect("idempotent retry"));
    assert_eq!(service.task_revision("todo"), 1);
    assert!(matches!(
        service.apply_task_mutation(
            TaskMutationRequest {
                idempotency_key: "todo-add-2".into(),
                entity_id: "todo".into(),
                revision: 3,
                mutation: TaskMutation::TodoSetStatus {
                    reason: None,
                    id: None,
                    status: TaskTodoStatus::Completed,
                },
            },
            OperatingMode::Auto,
            AuthorizationGrant::Explicit
        ),
        Err(CapabilityLedgerError::RevisionConflict { .. })
    ));
    let restored = service_from_repo(service.into_repo());
    assert_eq!(restored.task_revision("todo"), 1);
    assert_eq!(restored.task_mutations("todo").len(), 1);
}

#[test]
fn task_mutations_require_policy() {
    let mut service = service();
    assert!(matches!(
        service.apply_task_mutation(
            TaskMutationRequest {
                idempotency_key: "unauthorized-task".into(),
                entity_id: "todo".into(),
                revision: 1,
                mutation: TaskMutation::TodoAdd {
                    title: "x".into(),
                    status: None
                },
            },
            OperatingMode::Auto,
            AuthorizationGrant::None,
        ),
        Err(CapabilityLedgerError::AuthorizationRequired { .. })
    ));
    assert!(matches!(
        service.apply_task_mutation(
            TaskMutationRequest {
                idempotency_key: "oversized-task".into(),
                entity_id: "todo".into(),
                revision: 1,
                mutation: TaskMutation::TodoAdd {
                    status: None,
                    title: "x".repeat(5 * 1024),
                },
            },
            OperatingMode::Auto,
            AuthorizationGrant::Explicit,
        ),
        Err(CapabilityLedgerError::InvalidIdentifier(_))
    ));
}

#[test]
fn catalog_rejects_untrusted_duplicates_and_oversized_skill_ids() {
    let mut catalog = CapabilityCatalog::new();
    catalog.add_skill("skill").expect("skill");
    assert!(matches!(
        catalog.add_skill("skill"),
        Err(CapabilityLedgerError::DuplicateCapability)
    ));
    assert!(matches!(
        catalog.add_skill("bad\nname"),
        Err(CapabilityLedgerError::InvalidIdentifier(_))
    ));
    assert!(matches!(
        catalog.authorize(
            "skill.skill",
            OperatingMode::Auto,
            AuthorizationGrant::Trusted
        ),
        Err(CapabilityLedgerError::AuthorizationRequired { .. })
    ));
    assert!(matches!(
        catalog.add(CapabilityDescriptor {
            id: "manual.resource".into(),
            kind: CapabilityKind::McpResource,
            allowed_modes: vec![OperatingMode::Auto],
            authorization: AuthorizationRequirement::None,
            replay_policy: ReplayPolicy::Never,
            mutates_workspace: false,
            selection: CapabilitySelection::None,
        }),
        Err(CapabilityLedgerError::InvalidCapabilityPolicy(_))
    ));
    assert!(matches!(
        catalog.add_skill("é".repeat(MAX_CAPABILITY_ID_BYTES)),
        Err(CapabilityLedgerError::InvalidIdentifier(_))
    ));
}

#[test]
fn task_fact_payload_is_bounded_before_append() {
    let mut service = service();
    let mut dependencies = Vec::new();
    for revision in 1..=6 {
        let node_id = format!("{revision}{}", "x".repeat(3_000));
        service
            .apply_task_mutation(
                TaskMutationRequest {
                    idempotency_key: format!("large-node-{revision}"),
                    entity_id: "large-plan".into(),
                    revision,
                    mutation: TaskMutation::PlanAddNode {
                        node_id: node_id.clone(),
                        dependencies: Vec::new(),
                    },
                },
                OperatingMode::Auto,
                AuthorizationGrant::Explicit,
            )
            .expect("bounded root node");
        dependencies.push(node_id);
    }

    assert!(matches!(
        service.apply_task_mutation(
            TaskMutationRequest {
                idempotency_key: "oversized-plan-fact".into(),
                entity_id: "large-plan".into(),
                revision: 7,
                mutation: TaskMutation::PlanAddNode {
                    node_id: "final".into(),
                    dependencies,
                },
            },
            OperatingMode::Auto,
            AuthorizationGrant::Explicit,
        ),
        Err(CapabilityLedgerError::InvalidIdentifier("fact"))
    ));
    assert_eq!(service.task_revision("large-plan"), 6);
}

#[test]
fn task_projection_enforces_todo_plan_and_goal_invariants() {
    let mut service = service();
    let add_todo = |id: &str, entity: &str| TaskMutationRequest {
        idempotency_key: id.into(),
        entity_id: entity.into(),
        revision: 1,
        mutation: TaskMutation::TodoAdd {
            status: None,
            title: "todo".into(),
        },
    };
    service
        .apply_task_mutation(
            add_todo("todo-a-add", "todo-a"),
            OperatingMode::Auto,
            AuthorizationGrant::Explicit,
        )
        .expect("todo a add");
    service
        .apply_task_mutation(
            TaskMutationRequest {
                idempotency_key: "todo-a-progress".into(),
                entity_id: "todo-a".into(),
                revision: 2,
                mutation: TaskMutation::TodoSetStatus {
                    reason: None,
                    id: None,
                    status: TaskTodoStatus::InProgress,
                },
            },
            OperatingMode::Auto,
            AuthorizationGrant::Explicit,
        )
        .expect("todo a progress");
    service
        .apply_task_mutation(
            add_todo("todo-b-add", "todo-b"),
            OperatingMode::Auto,
            AuthorizationGrant::Explicit,
        )
        .expect("todo b add");
    assert!(matches!(
        service.apply_task_mutation(
            TaskMutationRequest {
                idempotency_key: "todo-b-progress".into(),
                entity_id: "todo-b".into(),
                revision: 2,
                mutation: TaskMutation::TodoSetStatus {
                    reason: None,
                    id: None,
                    status: TaskTodoStatus::InProgress,
                },
            },
            OperatingMode::Auto,
            AuthorizationGrant::Explicit,
        ),
        Err(CapabilityLedgerError::InvalidTaskTransition(_))
    ));

    assert!(matches!(
        service.apply_task_mutation(
            TaskMutationRequest {
                idempotency_key: "plan-missing-dep".into(),
                entity_id: "plan".into(),
                revision: 1,
                mutation: TaskMutation::PlanAddNode {
                    node_id: "child".into(),
                    dependencies: vec!["missing".into()],
                },
            },
            OperatingMode::Auto,
            AuthorizationGrant::Explicit,
        ),
        Err(CapabilityLedgerError::InvalidTaskTransition(_))
    ));
    for (key, revision, mutation) in [
        (
            "plan-root",
            1,
            TaskMutation::PlanAddNode {
                node_id: "root".into(),
                dependencies: Vec::new(),
            },
        ),
        (
            "plan-child",
            2,
            TaskMutation::PlanAddNode {
                node_id: "child".into(),
                dependencies: vec!["root".into()],
            },
        ),
        ("plan-approve", 3, TaskMutation::PlanApprove),
    ] {
        service
            .apply_task_mutation(
                TaskMutationRequest {
                    idempotency_key: key.into(),
                    entity_id: "plan".into(),
                    revision,
                    mutation,
                },
                OperatingMode::Auto,
                AuthorizationGrant::Explicit,
            )
            .expect("valid plan mutation");
    }
    assert!(matches!(
        service.apply_task_mutation(
            TaskMutationRequest {
                idempotency_key: "plan-approve-again".into(),
                entity_id: "plan".into(),
                revision: 4,
                mutation: TaskMutation::PlanApprove,
            },
            OperatingMode::Auto,
            AuthorizationGrant::Explicit,
        ),
        Err(CapabilityLedgerError::InvalidTaskTransition(_))
    ));

    for (key, revision, mutation) in [
        (
            "goal-budget",
            1,
            TaskMutation::GoalSetBudget { budget: Some(5) },
        ),
        ("goal-consume-a", 2, TaskMutation::GoalConsume { amount: 3 }),
        ("goal-consume-b", 3, TaskMutation::GoalConsume { amount: 2 }),
    ] {
        service
            .apply_task_mutation(
                TaskMutationRequest {
                    idempotency_key: key.into(),
                    entity_id: "goal".into(),
                    revision,
                    mutation,
                },
                OperatingMode::Auto,
                AuthorizationGrant::Explicit,
            )
            .expect("valid goal mutation");
    }
    assert!(matches!(
        service.apply_task_mutation(
            TaskMutationRequest {
                idempotency_key: "goal-over-budget".into(),
                entity_id: "goal".into(),
                revision: 4,
                mutation: TaskMutation::GoalConsume { amount: 1 },
            },
            OperatingMode::Auto,
            AuthorizationGrant::Explicit,
        ),
        Err(CapabilityLedgerError::InvalidTaskTransition(_))
    ));
    service
        .apply_task_mutation(
            TaskMutationRequest {
                idempotency_key: "goal-complete".into(),
                entity_id: "goal".into(),
                revision: 4,
                mutation: TaskMutation::GoalComplete {
                    assurance: TaskGoalAssurance::Verified,
                },
            },
            OperatingMode::Auto,
            AuthorizationGrant::Explicit,
        )
        .expect("complete goal");
}

#[test]
fn builtin_capabilities_are_immutable_and_kind_policy_is_checked() {
    let mut catalog = CapabilityCatalog::new();
    assert!(matches!(
        catalog.add(CapabilityDescriptor {
            id: "agent.child".into(),
            kind: CapabilityKind::Skill,
            allowed_modes: vec![OperatingMode::Auto, OperatingMode::Auto],
            authorization: AuthorizationRequirement::Explicit,
            replay_policy: ReplayPolicy::Never,
            mutates_workspace: false,
            selection: CapabilitySelection::None,
        }),
        Err(CapabilityLedgerError::InvalidCapabilityPolicy(_))
    ));
    catalog.add_builtin_state_capabilities().expect("builtins");
    assert!(matches!(
        catalog.add_builtin_state_capabilities(),
        Err(CapabilityLedgerError::DuplicateCapability)
    ));
}

#[test]
fn restore_rejects_oversized_fact_key_before_using_payload() {
    let mut repo = MemoryRepo::new(DurableSessionHeader::new(
        "fact-key", "now", "D:\\Slim", None, None,
    ));
    repo.append(DurableRecord::Fact {
        seq: 0,
        fact: DurableFact {
            namespace: "task.v1".into(),
            key: "k".repeat(MAX_CAPABILITY_ID_BYTES * 4 + 1),
            value: serde_json::json!({
                "schema_version": 1,
                "kind": "unknown",
                "payload": "must not be used"
            }),
        },
    })
    .expect("append fixture");
    assert!(matches!(
        CapabilityService::new(repo, catalog()),
        Err(CapabilityLedgerError::InvalidRecords(_))
    ));
}

#[test]
fn restore_reauthorizes_task_facts() {
    let task_request = TaskMutationRequest {
        idempotency_key: "forged-task".into(),
        entity_id: "todo".into(),
        revision: 1,
        mutation: TaskMutation::TodoAdd {
            status: None,
            title: "task".into(),
        },
    };
    let mut task_repo = MemoryRepo::new(DurableSessionHeader::new(
        "reauth-task",
        "now",
        "D:\\Slim",
        None,
        None,
    ));
    task_repo
        .append(DurableRecord::Fact {
            seq: 0,
            fact: DurableFact {
                namespace: "task.v1".into(),
                key: "forged-task".into(),
                value: serde_json::json!({
                    "schema_version": 1,
                    "kind": "mutation",
                    "request": task_request,
                    "capability_id": "task.todo",
                    "mode": "plan",
                    "authorization": "none",
                }),
            },
        })
        .expect("task fact");
    assert!(matches!(
        CapabilityService::new(task_repo, catalog()),
        Err(CapabilityLedgerError::InvalidRecords(_))
    ));
}
