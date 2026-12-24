//! Pictures and documents of a message stay in the conversation: they are in
//! the log, so the next message, a restart and a compaction still have them.

use async_trait::async_trait;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use teumi_core::testing::{InMemoryStore, StaticSelector};
use teumi_core::{
    Attachment, CompactionPolicy, Engine, EngineConfig, Error, Message, ModelProvider, Result,
    SessionStore, StopReason, ToolRegistry, TurnRequest, TurnResponse, Usage,
};

const SEES: &str = "claude-opus-5-6";
const TEXT_ONLY: &str = "text-only-model";

/// Answers every request, but refuses one that holds the picture "refused",
/// as a provider does with one it cannot read.
#[derive(Default)]
struct Provider(Mutex<Vec<Arc<TurnRequest>>>);

#[async_trait]
impl ModelProvider for Provider {
    fn id(&self) -> &str {
        "mock"
    }

    async fn turn(&self, req: Arc<TurnRequest>) -> Result<TurnResponse> {
        self.0.lock().unwrap().push(Arc::clone(&req));
        if sent(&req.messages).contains(&"image:refused".to_string()) {
            return Err(Error::Session("400: could not process image".into()));
        }
        Ok(TurnResponse {
            text: "an answer".into(),
            tool_calls: vec![],
            usage: Usage::default(),
            stop_reason: StopReason::EndTurn,
            provider_blocks: Vec::new(),
        })
    }
}

fn image(data: &str) -> Attachment {
    Attachment::Image {
        media_type: "image/png".into(),
        data: data.into(),
    }
}

fn document(name: &str) -> Attachment {
    Attachment::Document {
        name: name.into(),
        text: "the notes".into(),
    }
}

fn label(attachment: &Attachment) -> String {
    match attachment {
        Attachment::Image { data, .. } => format!("image:{data}"),
        Attachment::Document { name, .. } => format!("document:{name}"),
    }
}

/// Every attachment of a request, oldest first.
fn sent(messages: &[Message]) -> Vec<String> {
    let all = messages.iter().flat_map(|m| m.attachments.iter());
    all.map(label).collect()
}

struct Rig {
    provider: Arc<Provider>,
    store: Arc<InMemoryStore>,
}

impl Rig {
    fn new() -> Self {
        Self {
            provider: Arc::default(),
            store: Arc::new(InMemoryStore::new()),
        }
    }

    /// A Teumi that has just started: nothing but the log is left of before.
    fn engine(&self, model: &str) -> Engine {
        let provider: Arc<dyn ModelProvider> = self.provider.clone();
        Engine {
            selector: Arc::new(StaticSelector::new(model, "mock")),
            providers: HashMap::from([("mock".to_string(), provider)]),
            tools: Arc::new(ToolRegistry::new()),
            store: self.store.clone(),
            config: EngineConfig {
                working_dir: PathBuf::from("/nonexistent/teumi-attachments-test"),
                system: "You are a test agent.".into(),
                default_model: model.into(),
                compaction: CompactionPolicy {
                    tail_messages: 2,
                    bitmap_compaction: false,
                    ..CompactionPolicy::default()
                },
                ..EngineConfig::default()
            },
        }
    }

    fn last(&self) -> Arc<TurnRequest> {
        Arc::clone(self.provider.0.lock().unwrap().last().expect("a request"))
    }

    /// What the model got with the newest message.
    fn last_sent(&self) -> Vec<String> {
        sent(&self.last().messages)
    }
}

#[tokio::test]
async fn a_resumed_session_still_has_the_pictures_and_documents() {
    let rig = Rig::new();
    let run = rig.engine(SEES);
    let first = run.run_task_with_attachments("what is this?", vec![image("a"), document("n")]);
    let id = first.await.unwrap().session_id;

    let resumed = rig.engine(SEES);
    resumed.run_task_resuming(id, "and now?").await.unwrap();
    assert_eq!(rig.last_sent(), ["image:a", "document:n"]);
    let first = &rig.last().messages[0];
    assert_eq!(first.content, "what is this?");
    assert_eq!(first.attachments.len(), 2, "on the message they came with");

    // One that joins later is kept as well, and a fork has all of them.
    let more = rig.engine(SEES);
    more.run_task_resuming_with_attachments(id, "and this?", vec![image("b")])
        .await
        .unwrap();
    let fork = rig.store.fork_at(id, None).await.unwrap();
    let forked = rig.engine(SEES);
    forked
        .run_task_resuming(fork, "compare them")
        .await
        .unwrap();
    assert_eq!(rig.last_sent(), ["image:a", "document:n", "image:b"]);
}

/// `/compact`, then a restart: the picture of a summarized message rides on
/// the summary, as it does while a run compacts itself, and a document is
/// named there.
#[tokio::test]
async fn a_picture_outlives_a_compaction_and_a_restart() {
    let rig = Rig::new();
    let run = rig.engine(SEES);
    let first = run.run_task_with_attachments("what is this?", vec![image("a"), document("n")]);
    let id = first.await.unwrap().session_id;
    for task in ["go on", "and on"] {
        rig.engine(SEES).run_task_resuming(id, task).await.unwrap();
    }
    let done = rig.engine(SEES).compact_session(id, None).await.unwrap();
    assert!(done.compacted, "{done:?}");

    let resumed = rig.engine(SEES);
    resumed.run_task_resuming(id, "and now?").await.unwrap();
    let request = rig.last();
    assert!(request.messages[0]
        .content
        .starts_with("Conversation compacted;"));
    assert!(request.messages[0]
        .content
        .ends_with("need it: attachment:n"));
    assert_eq!(sent(&request.messages[..1]), ["image:a"]);
    assert_eq!(sent(&request.messages), ["image:a"], "once");
}

/// Some providers refuse a whole request for one picture. The user may
/// change the model at any time, so an earlier one is not sent to a model
/// that may not read it. One of the current message is.
#[tokio::test]
async fn a_text_model_gets_only_the_pictures_of_the_message_itself() {
    let rig = Rig::new();
    let run = rig.engine(TEXT_ONLY);
    let first = run.run_task_with_attachments("what is this?", vec![image("a"), document("n")]);
    let id = first.await.unwrap().session_id;
    assert_eq!(rig.last_sent(), ["image:a", "document:n"]);

    let resumed = rig.engine(TEXT_ONLY);
    resumed.run_task_resuming(id, "and now?").await.unwrap();
    assert_eq!(rig.last_sent(), ["document:n"]);
    let first = rig.last().messages[0].content.clone();
    assert!(
        first.contains("a picture was attached") && first.ends_with("what is this?"),
        "{first}"
    );

    // Back on a model that sees, it is there again.
    let resumed = rig.engine(SEES);
    resumed.run_task_resuming(id, "and now?").await.unwrap();
    assert_eq!(rig.last_sent(), ["image:a", "document:n"]);
}

/// A picture the provider refuses goes out once more, in case the failure was
/// another, and then no longer: the session can go on.
#[tokio::test]
async fn a_refused_picture_does_not_block_the_session() {
    let rig = Rig::new();
    let id = rig.engine(SEES).run_task("hello").await.unwrap().session_id;
    let run = rig.engine(SEES);
    let refused = run.run_task_resuming_with_attachments(id, "look", vec![image("refused")]);
    assert!(refused.await.is_err());
    assert!(rig
        .engine(SEES)
        .run_task_resuming(id, "again")
        .await
        .is_err());
    for _ in 0..2 {
        let run = rig.engine(SEES);
        run.run_task_resuming(id, "without it then").await.unwrap();
        assert!(rig.last_sent().is_empty());
    }
}

/// Providers limit how many pictures and bytes one request may have.
#[tokio::test]
async fn a_request_holds_no_more_pictures_than_providers_take() {
    let rig = Rig::new();
    let id = rig.engine(SEES).run_task("hello").await.unwrap().session_id;
    for n in 0..25 {
        let run = rig.engine(SEES);
        run.run_task_resuming_with_attachments(id, "look", vec![image(&n.to_string())])
            .await
            .unwrap();
    }
    let kept = rig.last_sent();
    assert_eq!(kept.len(), 20);
    assert_eq!(kept.last().unwrap(), "image:24", "the newest ones");

    let big = "x".repeat(9 * 1024 * 1024);
    for _ in 0..2 {
        let run = rig.engine(SEES);
        run.run_task_resuming_with_attachments(id, "look", vec![image(&big)])
            .await
            .unwrap();
    }
    let kept = rig.last_sent();
    let bigs = kept.iter().filter(|label| label.len() > 1024).count();
    assert_eq!(bigs, 1, "two of them are too much for one request");
}
