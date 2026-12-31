//! Compaction over whole turns (#819): the request is sent by the key, run by
//! the spawned agent and its events are handled by the app — nothing here
//! calls `apply_compaction` or sets the compaction flags by hand.

use super::*;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const THRESHOLD: u64 = 1_000;

/// Answers every turn and every summary; `prompt_tokens` is the size of what
/// it was sent, one per character of the conversation.
#[derive(Default)]
struct Model {
    /// Sizes of the turns' requests, in order.
    turns: Mutex<Vec<u64>>,
    summaries: AtomicUsize,
    /// Summaries fail while set.
    broken: AtomicBool,
    /// The next summary never comes.
    hang: AtomicBool,
    /// Report this size for the second request of a turn that ran a command.
    after_command: Mutex<Option<u64>>,
    pending_fill: Mutex<Option<u64>>,
}

#[async_trait::async_trait]
impl LlmClient for Model {
    async fn chat(
        &self,
        request: &filar_agent::ChatRequest,
    ) -> filar_core::Result<filar_agent::ChatResponse> {
        let size = |m: &[filar_agent::ChatMessage]| m.iter().map(|m| m.content.len() as u64).sum();
        let mut response = if request.tools.is_empty() {
            self.summaries.fetch_add(1, Ordering::SeqCst);
            if self.hang.swap(false, Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            if self.broken.load(Ordering::SeqCst) {
                return Err(CoreError::Other("provider is down".into()));
            }
            filar_agent::ChatResponse::text("The user asked several questions about the host.")
        } else {
            filar_agent::ChatResponse::text("a".repeat(100))
        };
        let mut prompt: u64 = size(&request.messages[1..]);
        if !request.tools.is_empty() {
            if let Some(filled) = self.after_command.lock().unwrap().take() {
                // First the honest size, then the one a command's output made.
                self.turns.lock().unwrap().push(prompt);
                response = filar_agent::ChatResponse::text(String::new());
                response.tool_calls = vec![filar_agent::ToolCall {
                    id: "c1".into(),
                    name: "no_such_tool".into(),
                    arguments: serde_json::json!({}),
                }];
                *self.pending_fill.lock().unwrap() = Some(filled);
            } else {
                if let Some(filled) = self.pending_fill.lock().unwrap().take() {
                    prompt = filled;
                }
                self.turns.lock().unwrap().push(prompt);
            }
        }
        response.usage = Some(filar_agent::TokenUsage {
            prompt_tokens: Some(prompt),
            completion_tokens: Some(1),
            ..Default::default()
        });
        Ok(response)
    }
}

struct NoExecutor;

#[async_trait::async_trait]
impl CommandExecutor for NoExecutor {
    async fn run(&self, _: &str) -> filar_core::Result<filar_transport::CommandResult> {
        Err(CoreError::Other("no command runs in these tests".into()))
    }

    async fn cancel(&self) -> filar_core::Result<()> {
        Ok(())
    }
}

/// The model never asks it anything.
struct EmptyCluster;

#[async_trait::async_trait]
impl ClusterApi for EmptyCluster {
    async fn list_pods(&self, _: Option<&str>, _: Option<&str>, _: Option<&str>) -> filar_core::Result<Vec<filar_transport::PodInfo>> {
        unreachable!()
    }

    async fn get_pod(&self, _: &str, _: &str) -> filar_core::Result<filar_transport::PodInfo> {
        unreachable!()
    }

    async fn list_events(&self, _: Option<&str>, _: Option<&str>) -> filar_core::Result<Vec<filar_transport::EventInfo>> {
        unreachable!()
    }

    async fn pod_logs(&self, _: &str, _: &str, _: Option<&str>, _: bool, _: Option<Duration>, _: u32, _: usize) -> filar_core::Result<filar_transport::PodLogs> {
        unreachable!()
    }

    async fn list_workloads(&self, _: Option<&str>, _: filar_transport::WorkloadKind) -> filar_core::Result<Vec<filar_transport::WorkloadInfo>> {
        unreachable!()
    }

    async fn rollout_history(&self, _: &str, _: &str) -> filar_core::Result<Vec<filar_transport::RolloutRevision>> {
        unreachable!()
    }

    async fn list_nodes(&self) -> filar_core::Result<Vec<filar_transport::NodeInfo>> {
        unreachable!()
    }

    async fn top_pods(&self, _: Option<&str>) -> filar_core::Result<Vec<filar_transport::ResourceMetrics>> {
        unreachable!()
    }

    async fn top_nodes(&self) -> filar_core::Result<Vec<filar_transport::ResourceMetrics>> {
        unreachable!()
    }

    async fn list_services(&self, _: Option<&str>) -> filar_core::Result<Vec<filar_transport::ServiceInfo>> {
        unreachable!()
    }

    async fn list_endpoints(&self, _: Option<&str>) -> filar_core::Result<Vec<filar_transport::EndpointInfo>> {
        unreachable!()
    }

    async fn list_ingresses(&self, _: Option<&str>) -> filar_core::Result<Vec<filar_transport::IngressInfo>> {
        unreachable!()
    }

    async fn list_configmaps(&self, _: Option<&str>) -> filar_core::Result<Vec<filar_transport::ConfigMapInfo>> {
        unreachable!()
    }

    async fn namespaces(&self) -> filar_core::Result<Vec<filar_transport::NamespaceInfo>> {
        unreachable!()
    }
}

struct Tab {
    app: App,
    model: Arc<Model>,
    tx: mpsc::UnboundedSender<TuiEvent>,
    rx: mpsc::UnboundedReceiver<TuiEvent>,
    cluster: bool,
}

impl Tab {
    fn new(cluster: bool) -> Self {
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.profiles = vec![filar_core::LlmProfile {
            name: "p".into(),
            model: "m".into(),
            api_base_url: "u".into(),
            max_tokens: 4096,
            key_env: "k".into(),
            temperature: None,
            top_p: None,
            extra_body: None,
            compact_at_tokens: THRESHOLD,
        }];
        app.default_profile_name = "p".into();
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            app,
            model: Arc::default(),
            tx,
            rx,
            cluster,
        }
    }

    /// Type a question and start its run, as the event loop does.
    fn ask(&mut self, question: &str) {
        let app = &mut self.app;
        app.input = question.into();
        app.cursor_pos = question.len();
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let input = app.take_input().expect("the question is sent");
        let cancel = CancellationToken::new();
        app.cancellation = Some(cancel.clone());
        let session = app.active_session();
        let (sid, epoch) = (session.id, session.history_epoch);
        let (exhausted, pending) = (session.compaction_exhausted, session.pending_compaction);
        let secrets = Arc::new(StaticSecretProvider::new());
        if self.cluster {
            spawn_kube_agent(
                self.model.clone(),
                KubeAgentTarget::Cluster {
                    api: Arc::new(EmptyCluster),
                    writer: None,
                    target: filar_core::KubeCluster {
                        name: "c".into(),
                        context: "c".into(),
                        ..Default::default()
                    },
                    namespace: None,
                },
                app.confirm_mode,
                Vec::new(),
                input,
                app.messages.clone(),
                epoch,
                self.tx.clone(),
                cancel,
                secrets,
                sid,
                "p".into(),
                exhausted,
                pending,
                None,
                (None, "p".into()),
                false,
                None,
            );
        } else {
            spawn_agent(
                self.model.clone(),
                None,
                None,
                false,
                "p".into(),
                Arc::new(NoExecutor),
                app.confirm_mode,
                input,
                app.messages.clone(),
                epoch,
                self.tx.clone(),
                true,
                None,
                cancel,
                secrets,
                sid,
                "p".into(),
                exhausted,
                pending,
                false,
                None,
                None,
                false,
                None,
                None,
                (Vec::new(), Vec::new()),
                None,
                false,
            );
        }
        // The event loop hands the compaction over to the run.
        app.active_session_mut().pending_compaction = None;
    }

    /// Handle the run's events until it is over.
    async fn settle(&mut self) {
        while self.app.agent_running {
            let event = tokio::time::timeout(Duration::from_secs(5), self.rx.recv())
                .await
                .expect("the run must end")
                .unwrap();
            self.app.handle_agent_event(event);
        }
    }

    async fn turn(&mut self, question: &str) {
        self.ask(question);
        self.settle().await;
    }

    /// Ask until a turn's request reaches the threshold.
    async fn fill(&mut self) {
        while self.last_size() < THRESHOLD {
            self.turn("question").await;
        }
        assert_eq!(self.summaries(), 0);
    }

    fn last_size(&self) -> u64 {
        self.model.turns.lock().unwrap().last().copied().unwrap_or(0)
    }

    fn summaries(&self) -> usize {
        self.model.summaries.load(Ordering::SeqCst)
    }

    fn feed_has(&self, text: &str) -> bool {
        self.app
            .messages
            .iter()
            .any(|b| matches!(b, ChatBlock::System(s) if s.contains(text)))
    }
}

#[tokio::test]
async fn a_compacted_history_stays_compacted_on_the_next_turns() {
    for cluster in [false, true] {
        let mut tab = Tab::new(cluster);
        tab.fill().await;
        let asked = tab.app.full_history().len();

        tab.turn("over the threshold").await;
        let folded = tab.last_size();
        assert_eq!(tab.summaries(), 1);
        assert!(folded < THRESHOLD);
        assert!(!tab.app.active_session().folded_history.is_empty());
        assert!(matches!(tab.app.messages.first(), Some(ChatBlock::Summary { .. })));
        assert!(tab.feed_has("History compacted"));

        tab.turn("and the next one").await;
        assert_eq!(tab.summaries(), 1, "no second summary in a row");
        assert!(
            tab.last_size() < folded + 200,
            "cluster={cluster}: grew from {folded} to {}: the full history went out again",
            tab.last_size()
        );
        assert!(tab.app.full_history().len() > asked, "nothing is lost");
    }
}

/// Folding goes on for as long as it helps: each crossing gets one summary.
#[tokio::test]
async fn a_long_session_is_compacted_again_and_again() {
    let mut tab = Tab::new(false);
    for _ in 0..40 {
        tab.turn("question").await;
    }
    assert!(tab.summaries() >= 3, "{}", tab.summaries());
    assert!(!tab.feed_has("cannot be reduced further"));
    let sizes = tab.model.turns.lock().unwrap().clone();
    assert!(sizes.iter().all(|s| *s < THRESHOLD + 200), "{sizes:?}");
}

/// The compaction helped, then the same turn's commands filled the context:
/// that is not a history that cannot be reduced.
#[tokio::test]
async fn commands_after_a_compaction_do_not_count_against_it() {
    let mut tab = Tab::new(false);
    tab.fill().await;
    *tab.model.after_command.lock().unwrap() = Some(THRESHOLD * 2);
    tab.turn("compacts, then runs a lot").await;
    assert_eq!(tab.summaries(), 1);
    assert_eq!(tab.last_size(), THRESHOLD * 2);

    tab.turn("next").await;
    assert_eq!(tab.summaries(), 2);
    assert!(!tab.feed_has("cannot be reduced further"));
}

#[tokio::test]
async fn a_manual_compaction_lasts() {
    let mut tab = Tab::new(false);
    for _ in 0..8 {
        tab.turn("question").await;
    }
    let before = tab.last_size();
    tab.app
        .handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL));
    tab.turn("one").await;
    tab.turn("two").await;
    assert_eq!(tab.summaries(), 1);
    assert!(tab.last_size() < before);
    assert!(!tab.app.active_session().folded_history.is_empty());
}

#[tokio::test]
async fn a_failed_summary_is_tried_again_on_the_next_turn() {
    let mut tab = Tab::new(false);
    tab.fill().await;
    tab.model.broken.store(true, Ordering::SeqCst);
    let before = tab.app.full_history().len();
    tab.turn("first try").await;
    assert!(tab.feed_has("compaction failed"));
    assert!(tab.app.active_session().folded_history.is_empty());
    assert!(tab.app.full_history().len() > before);

    tab.model.broken.store(false, Ordering::SeqCst);
    tab.turn("second try").await;
    assert_eq!(tab.summaries(), 2);
    assert!(!tab.app.active_session().folded_history.is_empty());
}

#[tokio::test]
async fn a_cancelled_summary_changes_nothing_and_the_next_turn_compacts() {
    for cluster in [false, true] {
        let mut tab = Tab::new(cluster);
        tab.fill().await;
        tab.model.hang.store(true, Ordering::SeqCst);
        tab.ask("stopped");
        while tab.summaries() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        while let Ok(event) = tab.rx.try_recv() {
            tab.app.handle_agent_event(event);
        }
        assert_eq!(tab.app.mode, AppMode::Thinking);
        tab.app.cancel_work();
        // What the cancelled run had already queued is handled after the key.
        tokio::time::sleep(Duration::from_millis(50)).await;
        while let Ok(event) = tab.rx.try_recv() {
            tab.app.handle_agent_event(event);
        }
        assert_eq!(tab.app.active_session().pending_compaction, None);
        assert!(tab.app.active_session().folded_history.is_empty());

        // The input works at once, without a second Ctrl+Z.
        assert_eq!(tab.app.mode, AppMode::Normal);
        assert!(!tab.app.agent_running);
        tab.turn("again").await;
        assert_eq!(tab.summaries(), 2);
        assert!(!tab.app.active_session().folded_history.is_empty());
    }
}

/// The summary lands in the tab it was made for, whichever is on screen.
#[tokio::test]
async fn a_summary_finds_its_tab() {
    let mut tab = Tab::new(false);
    tab.fill().await;
    let own = tab.app.active;
    tab.ask("over the threshold");
    tab.app
        .handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL));
    assert_ne!(tab.app.active, own, "another tab is on screen");
    while tab.app.sessions[own].agent_running {
        let event = tokio::time::timeout(Duration::from_secs(5), tab.rx.recv())
            .await
            .expect("the run must end")
            .unwrap();
        tab.app.handle_agent_event(event);
    }
    assert!(!tab.app.sessions[own].folded_history.is_empty());
    assert!(tab.app.active_session().folded_history.is_empty());
}
