mod prepare;

use super::{partial::PartialReply, *};

pub(super) enum Failure {
    Aborted,
    Failed(&'static str),
}
use Failure::{Aborted, Failed};
type TurnResult<T> = std::result::Result<T, Failure>;

// Producers never wait on an observer. Bound the total per-turn data, including tiny events.
const EVENT_BUDGET: usize = 64 * 1024 * 1024;
pub(super) struct Events<'a> {
    channel: &'a mpsc::UnboundedSender<Event>,
    bytes: Mutex<usize>,
}
impl<'a> Events<'a> {
    pub(super) fn new(channel: &'a mpsc::UnboundedSender<Event>) -> Self {
        Self {
            channel,
            bytes: Mutex::new(0),
        }
    }
    fn check_budget(&self) -> TurnResult<()> {
        if *self.bytes.lock().expect("event budget poisoned") > EVENT_BUDGET {
            Err(Failed("EVENT_LIMIT"))
        } else {
            Ok(())
        }
    }
    fn cost(event: &Event) -> usize {
        serde_json::to_vec(event)
            .map_or(EVENT_BUDGET, |bytes| bytes.len())
            .saturating_add(128)
    }
    /// Hold space for an event that will be published after the first result.
    /// Failure leaves the budget unchanged so the first call can run serially.
    fn reserve_deferred(&self, event: &Event) -> bool {
        let mut total = self.bytes.lock().expect("event budget poisoned");
        let next = total.saturating_add(Self::cost(event));
        if next > EVENT_BUDGET {
            return false;
        }
        *total = next;
        true
    }
    fn reserve(&self, event: &Event) -> TurnResult<()> {
        let mut total = self.bytes.lock().expect("event budget poisoned");
        if *total <= EVENT_BUDGET {
            *total = total.saturating_add(Self::cost(event));
        }
        if *total > EVENT_BUDGET {
            Err(Failed("EVENT_LIMIT"))
        } else {
            Ok(())
        }
    }
    fn send(&self, event: Event) {
        if self.reserve(&event).is_ok() {
            let _ = self.channel.send(event);
        }
    }
}

fn running(cancel: &CancellationToken) -> TurnResult<()> {
    if cancel.is_cancelled() {
        Err(Aborted)
    } else {
        Ok(())
    }
}

/// Reject ambiguous, repeated or incomplete intents before admission of new side effects.
pub(super) fn validate_history(history: &[Message]) -> TurnResult<HashSet<String>> {
    let mut seen = HashSet::new();
    let mut pending = HashMap::new();
    for message in history {
        match message {
            Message::Tool { call_id, name, .. } => {
                if pending.remove(call_id) != Some(name) {
                    return Err(Failed("INVALID_TOOL_HISTORY"));
                }
            }
            _ if !pending.is_empty() => return Err(Failed("UNFINISHED_TOOL_HISTORY")),
            Message::Assistant { blocks } => {
                for block in blocks {
                    if let Block::ToolCall { call } = block {
                        if call.id.trim().is_empty()
                            || call.name.trim().is_empty()
                            || !seen.insert(call.id.clone())
                        {
                            return Err(Failed("INVALID_TOOL_HISTORY"));
                        }
                        pending.insert(&call.id, &call.name);
                    }
                }
            }
            _ => (),
        }
    }
    if pending.is_empty() {
        Ok(seen)
    } else {
        Err(Failed("UNFINISHED_TOOL_HISTORY"))
    }
}

fn projected(message: Message) -> Message {
    match message {
        Message::Assistant { mut blocks } => {
            blocks.retain(|b| !matches!(b, Block::Thinking { .. }));
            Message::Assistant { blocks }
        }
        Message::Custom(custom) => Message::User {
            content: custom.content,
        },
        other => other,
    }
}
pub(super) fn model_projection(history: Vec<Message>) -> Vec<Message> {
    let mut messages = Vec::with_capacity(history.len());
    for message in history {
        if let Message::Aborted { .. } = message {
            let marker = Block::Text { text: "The user cancelled the previous task. Do not resume it unless the user explicitly asks again.".into() };
            // A late abort can arrive while a complete assistant message is being committed.
            if let Some(Message::Assistant { blocks }) = messages.last_mut() {
                blocks.push(marker);
            } else {
                messages.push(Message::Assistant {
                    blocks: vec![marker],
                });
            }
        } else {
            messages.push(projected(message));
        }
    }
    messages
}

impl EmbeddedEngine {
    pub(super) async fn turn(
        &self,
        opts: &RunOptions,
        events: &Events<'_>,
        cancel: &CancellationToken,
        input: &TurnInput,
    ) -> TurnResult<()> {
        running(cancel)?;
        let snapshot = self.store.load(&opts.session_id).await;
        running(cancel)?;
        let snapshot = snapshot.map_err(|_| Failed("SESSION_LOAD"))?;
        let seen = validate_history(&snapshot.messages)?;
        let user = Message::User {
            content: opts.content.clone(),
        };
        let request = ModelRequest {
            purpose: RequestPurpose::Generation,
            session_id: opts.session_id.clone(),
            run_id: Some(opts.run_id.clone()),
            settings: opts.settings.clone(),
            model: opts.model.clone(),
            system_prompt: opts.system_prompt.clone(),
            tools: Vec::new(),
            messages: model_projection(snapshot.messages),
        };
        let mut turn = Turn {
            engine: self,
            opts,
            revision: snapshot.revision,
            user_saved: false,
            partial: Mutex::default(),
            events,
            cancel,
        };
        let result = turn.drive(request, user, seen, input).await;
        if matches!(result, Ok(()) | Err(Aborted)) && self.close_abort_window(&opts.session_id) {
            if turn.user_saved {
                let partial =
                    std::mem::take(turn.partial.get_mut().expect("partial reply poisoned"))
                        .into_blocks();
                turn.save(&[Entry::Message(Message::Aborted {
                    run_id: opts.run_id.clone(),
                    partial,
                })])
                .await?;
            }
            return Err(Aborted);
        }
        result
    }
}

impl Turn<'_> {
    async fn drive(
        &mut self,
        mut request: ModelRequest,
        user: Message,
        mut seen: HashSet<String>,
        input: &TurnInput,
    ) -> TurnResult<()> {
        let cancel = self.cancel;
        let events = self.events;
        let mut rounds = crate::model_loop::ModelLoop::new(self.opts.max_requests);
        let mut request_required = true;
        while let Some(batch) = input.claim(request_required) {
            rounds.next(cancel).map_err(|reason| match reason {
                crate::model_loop::Stop::Cancelled => Aborted,
                crate::model_loop::Stop::Limit => Failed("REQUEST_LIMIT"),
            })?;
            self.prepare_request(&mut request, &user, batch, &mut seen)
                .await?;
            running(cancel)?;
            let emit = |delta| {
                anyhow::ensure!(!cancel.is_cancelled(), "cancelled");
                // Serialize concurrent emits so the archive follows the same order as the stream.
                let mut draft = self.partial.lock().expect("partial reply poisoned");
                let event = match &delta {
                    ModelDelta::Text { block_id, delta } => Event::Text {
                        block_id: block_id.clone(),
                        delta: delta.clone(),
                    },
                    ModelDelta::Thinking { block_id, delta } => Event::Thinking {
                        block_id: block_id.clone(),
                        delta: delta.clone(),
                    },
                };
                events.send(event);
                events
                    .check_budget()
                    .map_err(|_| anyhow::anyhow!("event budget exceeded"))?;
                draft.push(&delta);
                Ok(())
            };
            let reply = self
                .engine
                .model
                .complete(&request, &emit, cancel.child_token())
                .await;
            running(cancel)?;
            events.check_budget()?;
            let reply = reply.map_err(|_| Failed("MODEL_COMPLETE"))?;
            let calls = validate_reply(&reply, &request.tools, &mut seen)?;
            let assistant = Message::Assistant {
                blocks: reply.blocks,
            };
            let mut entries = vec![Entry::Message(assistant.clone())];
            if let Some(usage) = reply.usage {
                entries.push(Entry::Usage(usage));
            }
            self.save(&entries).await?;
            *self.partial.get_mut().expect("partial reply poisoned") = PartialReply::default();
            request.messages.push(projected(assistant));
            if let Some(usage) = reply.usage {
                events.send(Event::Usage { usage });
            }
            request_required = !calls.is_empty();
            if request_required {
                let failure = (!rounds.can_continue()).then_some("REQUEST_LIMIT");
                self.dispatch(calls, failure, &mut request.messages).await?;
            } else {
                running(cancel)?;
                events.check_budget()?;
                if !rounds.can_continue() {
                    break;
                }
            }
        }
        Ok(())
    }
}

fn validate_reply(
    reply: &ModelReply,
    tools: &[ToolDefinition],
    seen: &mut HashSet<String>,
) -> TurnResult<Vec<ToolCall>> {
    let mut calls = Vec::new();
    for block in &reply.blocks {
        if let Block::ToolCall { call } = block {
            if call.id.trim().is_empty()
                || !seen.insert(call.id.clone())
                || !tools.iter().any(|t| t.name == call.name)
            {
                return Err(Failed("INVALID_TOOL_CALL"));
            }
            calls.push(call.clone());
        }
    }
    Ok(calls)
}

struct Turn<'a> {
    engine: &'a EmbeddedEngine,
    opts: &'a RunOptions,
    revision: String,
    user_saved: bool,
    partial: Mutex<PartialReply>,
    events: &'a Events<'a>,
    cancel: &'a CancellationToken,
}
impl Turn<'_> {
    async fn save(&mut self, entries: &[Entry]) -> TurnResult<()> {
        self.revision = self
            .engine
            .store
            .append(&self.opts.session_id, &self.revision, entries)
            .await
            .map_err(|_| Failed("SESSION_APPEND"))?;
        Ok(())
    }
    async fn dispatch(
        &mut self,
        calls: Vec<ToolCall>,
        mut failure: Option<&'static str>,
        messages: &mut Vec<Message>,
    ) -> TurnResult<()> {
        let opts = self.opts;
        let mut calls = calls
            .into_iter()
            .map(|call| Invocation {
                session_id: opts.session_id.clone(),
                run_id: opts.run_id.clone(),
                call,
            })
            .peekable();
        while let Some(first) = calls.next() {
            self.events.send(Event::ToolCall {
                call: first.call.clone(),
            });
            if self.events.check_budget().is_err() {
                failure.get_or_insert("EVENT_LIMIT");
            }
            let result = if self.cancel.is_cancelled() {
                Err("ABORTED")
            } else if failure.is_some() {
                Err("TOOL_NOT_EXECUTED")
            } else if let Some(second) = calls.peek()
                && self.engine.tools.can_read_pair(&first, second)
                && self.events.reserve_deferred(&Event::ToolCall {
                    call: second.call.clone(),
                })
            {
                self.dispatch_pair(&first, second, &mut failure, messages)
                    .await?;
                let _ = calls.next();
                continue;
            } else {
                self.invoke(&first).await
            };
            self.record_result(&first.call, result, &mut failure, messages)
                .await?;
        }
        running(self.cancel)?;
        self.events.check_budget()?;
        failure.map_or(Ok(()), |code| Err(Failed(code)))
    }
    async fn record_result(
        &mut self,
        call: &ToolCall,
        result: Result<ToolResult, &'static str>,
        failure: &mut Option<&'static str>,
        messages: &mut Vec<Message>,
    ) -> TurnResult<()> {
        let result = result.unwrap_or_else(|code| {
            failure.get_or_insert(code);
            ToolResult {
                content: vec![Content::Text { text: code.into() }],
                details: serde_json::Value::Null,
                is_error: true,
            }
        });
        let message = Message::Tool {
            call_id: call.id.clone(),
            name: call.name.clone(),
            result: result.clone(),
        };
        self.save(&[Entry::Message(message.clone())]).await?;
        messages.push(message);
        self.events.send(Event::ToolResult {
            call_id: call.id.clone(),
            result,
        });
        Ok(())
    }
    async fn dispatch_pair(
        &mut self,
        first: &Invocation,
        second: &Invocation,
        failure: &mut Option<&'static str>,
        messages: &mut Vec<Message>,
    ) -> TurnResult<()> {
        let tools = &self.engine.tools;
        let skipped = "TOOL_NOT_EXECUTED";
        let slots = if let Err(code) = self.review(first).await {
            [Err(code), Err(skipped)]
        } else if let Err(code) = self.review(second).await {
            failure.get_or_insert(code);
            [Err(skipped), Err(code)]
        } else {
            match tools
                .execute_read_pair(first, second, self.cancel.child_token())
                .await
            {
                Ok(pair) => pair.map(Ok),
                Err(_) => {
                    failure.get_or_insert("TOOL_EXECUTION");
                    [Err(skipped), Err(skipped)]
                }
            }
        };
        for (index, (call, slot)) in [&first.call, &second.call]
            .into_iter()
            .zip(slots)
            .enumerate()
        {
            if index == 1 {
                // Already charged before either review, even if the first result
                // exhausted the remaining event budget.
                let _ = self
                    .events
                    .channel
                    .send(Event::ToolCall { call: call.clone() });
            }
            let result = match slot {
                Ok(finish) => finish.await.map_err(|_| {
                    failure.get_or_insert("TOOL_EXECUTION");
                    "TOOL_RESULT_UNKNOWN"
                }),
                Err(code) => Err(code),
            };
            self.record_result(call, result, failure, messages).await?;
        }
        Ok(())
    }
    async fn review(&self, call: &Invocation) -> Result<(), &'static str> {
        if self.cancel.is_cancelled() {
            return Err("ABORTED");
        }
        let approved = self
            .engine
            .tools
            .review(call, self.cancel.child_token())
            .await;
        if self.cancel.is_cancelled() {
            return Err("ABORTED");
        }
        let approved = approved.map_err(|_| "TOOL_REVIEW")?;
        if !approved {
            return Err("TOOL_DENIED");
        }
        Ok(())
    }
    async fn invoke(&self, call: &Invocation) -> Result<ToolResult, &'static str> {
        self.review(call).await?;
        let update = |result| {
            anyhow::ensure!(!self.cancel.is_cancelled(), "cancelled");
            self.events.send(Event::ToolUpdate {
                call_id: call.call.id.clone(),
                result,
            });
            self.events
                .check_budget()
                .map_err(|_| anyhow::anyhow!("event budget exceeded"))
        };
        self.engine
            .tools
            .execute(call, &update, self.cancel.child_token())
            .await
            .map_err(|_| {
                if self.cancel.is_cancelled() {
                    "ABORTED"
                } else {
                    "TOOL_EXECUTION"
                }
            })
    }
}
