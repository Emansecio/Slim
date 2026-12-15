use super::*;

impl Runtime {
    /// ask_question routes through the interaction channel (TUI/headless
    /// respond out-of-band); the result is the structured human answer.
    pub(super) async fn execute_ask_question(
        &mut self,
        invocation: ToolInvocation<'_>,
        next_seq: u64,
    ) -> Result<(ToolResult, u64), ProviderError> {
        self.ensure_not_cancelled()?;
        let mut seq = next_seq;
        let started_at = self.begin_tool(invocation, &mut seq)?;

        let route = self.interaction_route.clone();
        let cancellation = self.cancellation.clone();
        let mut result = match route {
            None => ToolResult::fail(
                invocation.name,
                "ask_question unavailable: no interaction route configured",
            ),
            Some(route) => match AskQuestion::parse(invocation.arguments) {
                Err(error) => ToolResult::fail(
                    invocation.name,
                    format!("invalid ask_question arguments: {error}"),
                ),
                Ok(question) => {
                    // The request id is the provider tool-call id. The TUI
                    // namespaces it by run only at the projection boundary.
                    match InteractionRequestId::new(invocation.call_id.to_owned()) {
                        Err(_) => {
                            ToolResult::fail(invocation.name, "invalid interaction request id")
                        }
                        Ok(base_id) => match route.register_unique(base_id) {
                            Err(error) => {
                                ToolResult::fail(invocation.name, format!("ask_question: {error}"))
                            }
                            Ok((request_id, pending)) => {
                                push_runtime_event(
                                    &mut self.app,
                                    &mut seq,
                                    crate::EventKind::QuestionRequired {
                                        request_id: request_id.as_str().to_owned(),
                                        question: question.question,
                                        options: question.options,
                                        persisted: false,
                                    },
                                )?;

                                let received = if let Some(cancellation) = cancellation.as_ref() {
                                    tokio::select! {
                                        biased;
                                        _ = cancellation.cancelled() => None,
                                        answer = pending.receive() => Some(answer),
                                    }
                                } else {
                                    Some(pending.receive().await)
                                };
                                let received = if cancellation
                                    .as_ref()
                                    .is_some_and(CancellationToken::is_cancelled)
                                {
                                    None
                                } else {
                                    received
                                };

                                match received {
                                    Some(Ok(answer)) => {
                                        let output =
                                            serde_json::to_string(&answer).map_err(|error| {
                                                ProviderError::InvalidResponse {
                                                    message: format!(
                                                    "failed to serialize question answer: {error}"
                                                ),
                                                }
                                            })?;
                                        push_runtime_event(
                                            &mut self.app,
                                            &mut seq,
                                            crate::EventKind::InteractionAcknowledged {
                                                request_id: request_id.as_str().to_owned(),
                                                accepted: true,
                                                message: "answer accepted".into(),
                                            },
                                        )?;
                                        ToolResult::ok(invocation.name, output)
                                    }
                                    Some(Err(error)) => {
                                        push_runtime_event(
                                            &mut self.app,
                                            &mut seq,
                                            crate::EventKind::InteractionAcknowledged {
                                                request_id: request_id.as_str().to_owned(),
                                                accepted: false,
                                                message: error.to_string(),
                                            },
                                        )?;
                                        ToolResult::fail(
                                            invocation.name,
                                            format!("interaction declined: {error}"),
                                        )
                                    }
                                    None => {
                                        push_runtime_event(
                                            &mut self.app,
                                            &mut seq,
                                            crate::EventKind::InteractionAcknowledged {
                                                request_id: request_id.as_str().to_owned(),
                                                accepted: false,
                                                message: "interaction cancelled".into(),
                                            },
                                        )?;
                                        ToolResult::fail(invocation.name, "ask_question cancelled")
                                    }
                                }
                            }
                        },
                    }
                }
            },
        };
        self.finish_tool(invocation, &mut result, started_at, &mut seq, None)?;
        Ok((result, seq))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn ask_question_disambiguates_reused_call_ids_across_turns() {
        let (route, responder) = crate::interaction_route();
        let mut runtime = Runtime::new();
        runtime.set_interaction_route(route);

        let responder_task = tokio::spawn({
            let responder = responder.clone();
            async move {
                tokio::time::sleep(std::time::Duration::from_millis(15)).await;
                responder
                    .answer(
                        InteractionRequestId::new("call_0").unwrap(),
                        crate::QuestionAnswer::custom("first").unwrap(),
                    )
                    .unwrap();
                tokio::time::sleep(std::time::Duration::from_millis(15)).await;
                responder
                    .answer(
                        InteractionRequestId::new("call_0:2").unwrap(),
                        crate::QuestionAnswer::custom("second").unwrap(),
                    )
                    .unwrap();
            }
        });

        let args = r#"{"question":"Pick one?"}"#;
        let (first, seq) = runtime
            .execute_ask_question(
                ToolInvocation {
                    batch_id: "b1",
                    call_id: "call_0",
                    name: "ask_question",
                    arguments: args,
                },
                1,
            )
            .await
            .unwrap();
        assert!(first.success, "{}", first.output);

        let (second, _) = runtime
            .execute_ask_question(
                ToolInvocation {
                    batch_id: "b2",
                    call_id: "call_0",
                    name: "ask_question",
                    arguments: args,
                },
                seq,
            )
            .await
            .unwrap();
        assert!(second.success, "{}", second.output);
        assert!(second.output.contains("second"));
        responder_task.await.unwrap();
    }

    #[tokio::test]
    async fn ask_question_cancelled_before_ack_does_not_emit_accepted_true() {
        let (route, responder) = crate::interaction_route();
        let cancel = CancellationToken::new();
        let mut runtime = Runtime::new();
        runtime.set_interaction_route(route);
        runtime.set_cancellation_token(cancel.clone());

        let (tx_ready, rx_ready) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let _ = tx_ready.send(());
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            cancel.cancel();
            let _ = responder.answer(
                InteractionRequestId::new("call_race").unwrap(),
                crate::QuestionAnswer::custom("late").unwrap(),
            );
        });
        let _ = rx_ready.await;

        let (result, _) = runtime
            .execute_ask_question(
                ToolInvocation {
                    batch_id: "b1",
                    call_id: "call_race",
                    name: "ask_question",
                    arguments: r#"{"question":"Continue?"}"#,
                },
                1,
            )
            .await
            .unwrap();
        assert!(!result.success);
        assert!(result.output.contains("cancelled"), "{}", result.output);
        assert!(!runtime.app.events().iter().any(|e| matches!(
            e.kind,
            crate::EventKind::InteractionAcknowledged { accepted: true, .. }
        )));
    }
}
