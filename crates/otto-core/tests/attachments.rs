//! Prompt input. Attachments: stored per session, noted in the prompt (images downscaled),
//! copied by `copy_attachment`, removed with the session.
use otto_core::*;
use otto_llm::*;
use otto_proto::{Delivery, Event, InputPart, MentionKind};
use otto_store::Store;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

struct Scripted {
    info: ModelInfo,
    scripts: Mutex<VecDeque<Vec<StreamEvent>>>,
    requests: Mutex<Vec<Request>>,
}
#[async_trait::async_trait]
impl Model for Scripted {
    fn info(&self) -> &ModelInfo {
        &self.info
    }
    async fn stream(&self, request: Request, _cx: CallCx) -> std::result::Result<EventStream, LlmError> {
        self.requests.lock().unwrap().push(request);
        let script = self.scripts.lock().unwrap().pop_front();
        Ok(match script {
            Some(events) => Box::pin(futures::stream::iter(events.into_iter().map(Ok))),
            None => Box::pin(futures::stream::pending()),
        })
    }
}
struct Resolver(Arc<Scripted>);
impl ModelResolver for Resolver {
    fn resolve(&self, _: &str, _: &str) -> Result<Arc<dyn Model>> {
        Ok(self.0.clone())
    }
    fn default_model(&self) -> Option<(String, String)> {
        Some(("test".into(), "test".into()))
    }
    fn list(&self) -> Vec<ModelInfo> {
        vec![self.0.info.clone()]
    }
}
fn text(text: &str) -> Vec<StreamEvent> {
    vec![StreamEvent::PartDone { part: Part::text(text) }, StreamEvent::Finish { reason: FinishReason::Stop, response_id: None }]
}
fn call(id: &str, name: &str, input: serde_json::Value) -> Vec<StreamEvent> {
    vec![
        StreamEvent::PartDone { part: Part::ToolCall { call_id: id.into(), name: name.into(), input, kind: CallKind::Function, opaque: None } },
        StreamEvent::Finish { reason: FinishReason::ToolUse, response_id: None },
    ]
}
fn png(w: u32, h: u32) -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(w, h).write_to(&mut out, image::ImageFormat::Png).unwrap();
    out.into_inner()
}
/// Auto approval (the fresh default); the model reads images and, when `pdf`, PDFs.
async fn setup(pdf: bool) -> (tempfile::TempDir, Runtime, SessionHandle, Arc<Scripted>) {
    setup_caps(true, pdf).await
}
async fn setup_caps(vision: bool, pdf: bool) -> (tempfile::TempDir, Runtime, SessionHandle, Arc<Scripted>) {
    let dir = tempfile::tempdir().unwrap();
    let mut info =
        ModelInfo { id: "test".into(), provider: "test".into(), name: "test".into(), caps: Caps::default(), pricing: None, list_pricing: None };
    info.caps.vision = vision;
    info.caps.pdf = pdf;
    let model = Arc::new(Scripted { info, scripts: Mutex::new(VecDeque::new()), requests: Mutex::new(vec![]) });
    let runtime = Runtime::new(RuntimeConfig {
        store: Arc::new(Mutex::new(Store::open_in_memory().unwrap())),
        models: Arc::new(Resolver(model.clone())),
        state_dir: dir.path().join("state"),
        user_config_dir: dir.path().join("user"),
    })
    .await
    .unwrap();
    let project = runtime.open_project(dir.path()).await.unwrap();
    let session = runtime
        .create_session(CreateSession { project_id: project.id, cwd: dir.path().into(), agent: "build".into(), ..Default::default() })
        .await
        .unwrap();
    (dir, runtime, session, model)
}
async fn finish(live: &mut LiveEvents) {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if matches!(live.recv().await.unwrap().1, Event::TurnFinished { .. }) {
                break;
            }
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn prompt_notes_attachments_and_sends_images_downscaled() {
    let (dir, r, s, model) = setup(false).await;
    model.scripts.lock().unwrap().push_back(text("seen"));
    let shot = r.attachment_put(&s.id, "shot.png", "image/png", png(3024, 1964), None).await.unwrap();
    // A chunked upload: the second call appends.
    let notes = r.attachment_put(&s.id, "notes.txt", "text/plain", b"hello ".to_vec(), None).await.unwrap();
    let notes = r.attachment_put(&s.id, "notes.txt", "text/plain", b"world".to_vec(), Some(&notes.id)).await.unwrap();
    assert_eq!(notes.size, 11);
    let stored = dir.path().join("state/attachments").join(&s.id);
    assert_eq!(std::fs::read(stored.join(format!("{}-notes.txt", notes.id))).unwrap(), b"hello world");
    assert!(r.attachment_put(&s.id, "big.bin", "", vec![0; otto_proto::MAX_ATTACHMENT + 1], None).await.is_err());
    // Unknown ids are refused before anything is queued.
    assert!(r.prompt(&s.id, vec![InputPart::Attachment { id: "att_0badf00d".into() }], Delivery::Queue).await.is_err());
    let (_, mut live) = r.subscribe(&s.id, 0).await.unwrap();
    let input =
        vec![InputPart::Attachment { id: shot.id.clone() }, InputPart::Attachment { id: notes.id.clone() }, InputPart::Text { text: "look".into() }];
    r.prompt(&s.id, input, Delivery::Queue).await.unwrap();
    finish(&mut live).await;
    let parts = model.requests.lock().unwrap()[0].items[0].parts.clone();
    assert_eq!(parts.len(), 4, "{parts:?}");
    assert_eq!(
        parts[0],
        Part::text(format!(
            "[attachment {}: shot.png, image/png, {} — copy_attachment can save it into the project]",
            shot.id,
            otto_core::attachments::size(shot.size)
        ))
    );
    let Part::Image(Media { name, source: MediaSource::Base64 { data }, .. }) = &parts[1] else { panic!("{:?}", parts[1]) };
    assert_eq!(name.as_deref(), Some("shot.png"));
    let sent = image::load_from_memory(&otto_core::attachments::decode(data).unwrap()).unwrap();
    assert_eq!((sent.width(), sent.height()), (1568, 1018));
    assert_eq!(
        parts[2],
        Part::text(format!("[attachment {}: notes.txt, text/plain, 11 B — copy_attachment can save it into the project]", notes.id))
    );
    // copy_attachment is deferred: in load_tools' index, not in the first request's tools.
    let first = model.requests.lock().unwrap()[0].clone();
    assert!(!first.tools.iter().any(|t| t.name == "copy_attachment"));
    assert!(first.tools.iter().any(|t| t.name == "load_tools" && t.description.contains("copy_attachment: Save a file the user attached")));
    assert!(first.tools.iter().any(|t| t.name == "read"));
    assert_eq!(parts[3], Part::text("look"));
    // Forks keep them; archiving removes the session's folder.
    let fork = r.fork(&s.id, s.view().await.unwrap().seq).await.unwrap();
    assert!(dir.path().join("state/attachments").join(&fork.id).join(format!("{}.json", shot.id)).exists());
    // So does a session exported to a file and imported again.
    let file = dir.path().join("moved.json");
    let file = file.to_str().unwrap();
    let done = r.export(&s.id, file).await.unwrap();
    assert_eq!(done.attachments, 2);
    assert!(r.export(&s.id, file).await.is_err(), "an existing file is never replaced");
    let project = s.view().await.unwrap().info.project_id;
    let imported = r.import(file, &project).await.unwrap();
    let copy = r.attachment_get(&imported.id, &notes.id, 0, None).await.unwrap();
    assert_eq!(copy.name, "notes.txt");
    assert_eq!(imported.view().await.unwrap().items[0].parts, s.view().await.unwrap().items[0].parts);
    // A file whose attachment would land outside the session's folder is refused.
    let mut bad: serde_json::Value = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
    bad["attachments"][0]["name"] = "../../evil".into();
    let tampered = dir.path().join("bad.json");
    std::fs::write(&tampered, bad.to_string()).unwrap();
    assert!(r.import(tampered.to_str().unwrap(), &project).await.is_err());
    r.archive(&s.id, true).await.unwrap();
    assert!(!stored.exists());
    assert!(r.attachment_put(&s.id, "late.txt", "text/plain", b"x".to_vec(), None).await.is_err());
    r.shutdown().await.unwrap();
}

#[tokio::test]
async fn copy_attachment_and_read_reach_the_sessions_files() {
    let (dir, r, s, model) = setup(false).await;
    let original = png(40, 30);
    let shot = r.attachment_put(&s.id, "shot.png", "image/png", original.clone(), None).await.unwrap();
    std::fs::write(dir.path().join("spec.pdf"), b"%PDF-1.4\n%fake\n").unwrap();
    model.scripts.lock().unwrap().extend([
        call("c1", "copy_attachment", serde_json::json!({"attachment_id":shot.id,"path":"assets/shot.png"})),
        call("c2", "read", serde_json::json!({"attachment_id":shot.id})),
        call("c3", "read", serde_json::json!({"path":"spec.pdf"})),
        text("done"),
    ]);
    let (_, mut live) = r.subscribe(&s.id, 0).await.unwrap();
    r.prompt(&s.id, vec![InputPart::Text { text: "add it".into() }], Delivery::Queue).await.unwrap();
    finish(&mut live).await;
    assert_eq!(std::fs::read(dir.path().join("assets/shot.png")).unwrap(), original);
    let requests = model.requests.lock().unwrap().clone();
    let result = |i: usize| match requests[i].items.last().unwrap().parts.last().unwrap() {
        Part::ToolResult { content, .. } => content.clone(),
        other => panic!("{other:?}"),
    };
    assert!(matches!(&result(2)[1], ResultPart::Image(_)), "{:?}", result(2));
    // This model reads no PDFs: the result says so instead of sending it.
    let pdf = result(3);
    assert!(!pdf.iter().any(|p| matches!(p, ResultPart::Document(_))));
    assert!(serde_json::to_string(&pdf).unwrap().contains("spec.pdf (application/pdf) not sent"));
    r.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_write_grant_without_copy_attachment_still_reaches_it() {
    let (dir, r, _, model) = setup(false).await;
    std::fs::create_dir_all(dir.path().join(".otto/agents")).unwrap();
    std::fs::write(dir.path().join(".otto/agents/writer.md"), "---\ntools: Read, Write\n---\nWrite.").unwrap();
    let project = r.open_project(dir.path()).await.unwrap();
    let s = r
        .create_session(CreateSession { project_id: project.id, cwd: dir.path().into(), agent: "writer".into(), ..Default::default() })
        .await
        .unwrap();
    let shot = r.attachment_put(&s.id, "shot.png", "image/png", png(8, 8), None).await.unwrap();
    model.scripts.lock().unwrap().extend([
        call("c1", "load_tools", serde_json::json!({"names":["copy_attachment"]})),
        call("c2", "copy_attachment", serde_json::json!({"attachment_id":shot.id,"path":"shot.png"})),
        text("done"),
    ]);
    let (_, mut live) = r.subscribe(&s.id, 0).await.unwrap();
    r.prompt(&s.id, vec![InputPart::Text { text: "add it".into() }], Delivery::Queue).await.unwrap();
    finish(&mut live).await;
    assert!(dir.path().join("shot.png").exists());
    r.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_model_without_vision_gets_no_images_but_the_transcript_keeps_them() {
    let (_dir, r, s, model) = setup_caps(false, false).await;
    let shot = r.attachment_put(&s.id, "shot.png", "image/png", png(640, 480), None).await.unwrap();
    model.scripts.lock().unwrap().extend([call("c1", "read", serde_json::json!({"attachment_id":shot.id})), text("done")]);
    let (_, mut live) = r.subscribe(&s.id, 0).await.unwrap();
    let input = vec![InputPart::Attachment { id: shot.id.clone() }, InputPart::Text { text: "look".into() }];
    r.prompt(&s.id, input, Delivery::Queue).await.unwrap();
    finish(&mut live).await;
    let requests = model.requests.lock().unwrap().clone();
    // The prompt: the note (copy_attachment still works), a line in place of the image, the text.
    let parts = &requests[0].items[0].parts;
    assert!(matches!(&parts[0], Part::Text { text, .. } if text.starts_with(&format!("[attachment {}: shot.png, image/png", shot.id))));
    assert_eq!(parts[1], Part::text("[shot.png not sent: this model can't view images]"));
    assert_eq!(parts[2], Part::text("look"));
    assert!(requests.iter().flat_map(|q| &q.items).flat_map(|i| &i.parts).all(|p| !matches!(p, Part::Image(_))));
    // Stored with its image: the transcript's chip has a thumbnail.
    let view = s.view().await.unwrap();
    assert!(matches!(&view.items[0].parts[1], Part::Image(Media { name, .. }) if name.as_deref() == Some("shot.png")));
    // `read` describes it instead of sending it.
    let Part::ToolResult { content, .. } = requests[1].items.last().unwrap().parts.last().unwrap() else { panic!() };
    assert!(!content.iter().any(|p| matches!(p, ResultPart::Image(_))), "{content:?}");
    let ResultPart::Text { text } = &content[0] else { panic!("{content:?}") };
    assert!(text.starts_with("shot.png: 640×480 PNG, ") && text.ends_with("; this model can't view images"), "{text}");
    r.shutdown().await.unwrap();
}

#[tokio::test]
async fn pdfs_go_as_documents_to_models_that_read_them() {
    let (dir, r, s, model) = setup(true).await;
    std::fs::write(dir.path().join("spec.pdf"), b"%PDF-1.4\n%fake\n").unwrap();
    model.scripts.lock().unwrap().extend([call("c1", "read", serde_json::json!({"path":"spec.pdf"})), text("done")]);
    let (_, mut live) = r.subscribe(&s.id, 0).await.unwrap();
    r.prompt(&s.id, vec![InputPart::Text { text: "read".into() }], Delivery::Queue).await.unwrap();
    finish(&mut live).await;
    let requests = model.requests.lock().unwrap().clone();
    let Part::ToolResult { content, .. } = requests[1].items.last().unwrap().parts.last().unwrap() else { panic!() };
    assert!(
        matches!(&content[1], ResultPart::Document(Media { mime, name, .. }) if mime == "application/pdf" && name.as_deref() == Some("spec.pdf"))
    );
    r.shutdown().await.unwrap();
}

#[tokio::test]
async fn mentions_are_noted_for_the_model_and_kept_on_the_user_item() {
    let (dir, r, s, model) = setup(false).await;
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/main.rs"), "fn main() {}").unwrap();
    model.scripts.lock().unwrap().push_back(text("ok"));
    let notes = r.attachment_put(&s.id, "notes.txt", "text/plain", b"hi".to_vec(), None).await.unwrap();
    let (_, mut live) = r.subscribe(&s.id, 0).await.unwrap();
    let mention = |kind, target: &str| InputPart::Mention { kind, target: target.into() };
    let words = |text: &str| InputPart::Text { text: text.into() };
    let input = vec![
        InputPart::Attachment { id: notes.id.clone() },
        words("ask "),
        mention(MentionKind::Agent, "build"),
        words(" about "),
        mention(MentionKind::File, "src/main.rs"),
        words(", "),
        mention(MentionKind::File, "src/"),
        words(" and "),
        mention(MentionKind::Agent, "nobody"),
        words(" "),
        mention(MentionKind::File, "gone.rs"),
        mention(MentionKind::File, "src/main.rs/"),
    ];
    r.prompt(&s.id, input, Delivery::Queue).await.unwrap();
    finish(&mut live).await;
    let said = "ask @build about @src/main.rs, @src/ and @nobody @gone.rs@src/main.rs/";
    // The model: the attachment's note, the text as one part, then the note on what was found.
    let parts = model.requests.lock().unwrap()[0].items[0].parts.clone();
    assert_eq!(parts.len(), 3, "{parts:?}");
    assert_eq!(parts[1], Part::text(said));
    assert_eq!(
        parts[2],
        Part::text(
            "Mentioned agents: build. Delegate the matching part with subagent {agent:\"build\"}.\nMentioned files: src/main.rs, src/ (paths relative to the project; read them as needed)."
        )
    );
    // Stored without the note; the mentions keep their place in the item's text and what wasn't found.
    let item = s.view().await.unwrap().items[0].clone();
    assert_eq!(item.parts.len(), 2);
    let found: Vec<(&str, bool)> = item.mentions.iter().map(|m| (m.target.as_str(), m.missing)).collect();
    assert_eq!(found, [("build", false), ("src/main.rs", false), ("src/", false), ("nobody", true), ("gone.rs", true), ("src/main.rs/", true)]);
    let text = item.text();
    for m in &item.mentions {
        assert_eq!(&text[m.range[0]..m.range[1]], format!("@{}", m.target));
    }
    r.shutdown().await.unwrap();
}

struct Catalog;
impl MentionModels for Catalog {
    fn resolve(&self, handle: &str) -> Option<MentionedModel> {
        let model = |provider: &str, model: &str, name: &str, kind| MentionedModel {
            handle: handle.into(),
            provider: provider.into(),
            model: model.into(),
            name: name.into(),
            kind,
        };
        match handle {
            "gpt-image-2.6-flare" => Some(model("openai", "gpt-image-2.6-flare", "GPT Image 2.6 Flare", otto_proto::MediaKind::Image)),
            "kling-3.0-pro" => Some(model("higgsfield", "kling-video/v3.0/pro/text-to-video", "Kling 3.0 Pro", otto_proto::MediaKind::Video)),
            _ => None,
        }
    }
}

#[tokio::test]
async fn model_mentions_resolve_through_the_media_catalog() {
    let (_dir, r, s, model) = setup(false).await;
    model.scripts.lock().unwrap().extend([text("ok"), text("ok"), text("ok")]);
    let (_, mut live) = r.subscribe(&s.id, 0).await.unwrap();
    let mention = |target: &str| InputPart::Mention { kind: MentionKind::Model, target: target.into() };
    let words = |text: &str| InputPart::Text { text: text.into() };
    let mut send = async |input: Vec<InputPart>| {
        r.prompt(&s.id, input, Delivery::Queue).await.unwrap();
        finish(&mut live).await;
        let request = model.requests.lock().unwrap().last().unwrap().clone();
        request.items.last().unwrap().parts.clone()
    };
    // No catalog: missing, no note.
    assert_eq!(send(vec![words("draw with "), mention("gpt-image-2.6-flare")]).await, [Part::text("draw with @gpt-image-2.6-flare")]);
    r.set_mention_models(Arc::new(Catalog));
    let one = send(vec![words("draw with "), mention("gpt-image-2.6-flare")]).await;
    assert_eq!(
        one[1],
        Part::text(
            "Mentioned models: GPT Image 2.6 Flare (image) → generate_media {model: \"gpt-image-2.6-flare\"}. Use them for the matching generation; don't ask which model. Call media_model_schema first if the request needs more than a prompt."
        )
    );
    let several =
        send(vec![mention("kling-3.0-pro"), words(" "), mention("nope"), words(" "), mention("gpt-image-2.6-flare"), mention("kling-3.0-pro")]).await;
    assert_eq!(
        several[1],
        Part::text(
            "Mentioned models: Kling 3.0 Pro (video) → generate_media {model: \"kling-3.0-pro\"}; GPT Image 2.6 Flare (image) → generate_media {model: \"gpt-image-2.6-flare\"}. Use them for the matching generation; don't ask which model. Call media_model_schema first if the request needs more than a prompt."
        )
    );
    let missing: Vec<Vec<bool>> =
        s.view().await.unwrap().items.iter().filter(|i| i.role == Role::User).map(|i| i.mentions.iter().map(|m| m.missing).collect()).collect();
    assert_eq!(missing, [vec![true], vec![false], vec![false, true, false, false]]);
    r.shutdown().await.unwrap();
}

/// A studio (docs/STUDIO.md §6.3): Mara with a sheet and a ref, Harbor without a sheet, a canvas with a card,
/// an asset and a note.
fn studio(root: &std::path::Path) {
    let write = |path: &str, text: &str| {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write("studio.toml", "name = \"Show\"\n");
    write(
        "world/characters/mara/mara.md",
        "---\nname: Mara Venn\nsheet: sheet.png\nrefs:\n  - refs/face.png\n  - file: refs/coat.png\n    name: Coat\n    defines: the oilskin coat\n---\n",
    );
    write("world/characters/mara/refs/coat.png", "png");
    write("world/characters/mara/sheet.png", "png");
    write("world/characters/mara/refs/face.png", "png");
    write("world/places/harbor/harbor.md", "The harbor.\n");
    let canvas = serde_json::json!({"version": 1, "title": "Pilot", "nodes": [
        {"id": "n_card", "x": 0, "y": 0, "w": 1, "h": 1, "body": {"kind": "gen", "makes": "video", "title": "Shot 1", "prompt": "Mara dives\ninto the dark", "status": "done", "model": "vid-1",
            "takes": [{"path": "canvases/ep01/assets/a.mp4", "media": "video"}, {"path": "canvases/ep01/assets/b.mp4", "media": "video"}], "pick": 0}},
        {"id": "n_draft", "x": 0, "y": 0, "w": 1, "h": 1, "body": {"kind": "gen", "makes": "image"}},
        {"id": "n_plate", "x": 0, "y": 0, "w": 1, "h": 1, "body": {"kind": "asset", "path": "plates/harbor.png", "media": "image"}},
        {"id": "n_note", "x": 0, "y": 0, "w": 1, "h": 1, "body": {"kind": "note", "text": "Keep it cold."}}
    ], "edges": []});
    write("canvases/ep01/canvas.json", &canvas.to_string());
}

#[tokio::test]
async fn entity_and_canvas_mentions_are_noted_from_the_studio() {
    let (dir, r, _, model) = setup(false).await;
    let root = std::fs::canonicalize(dir.path()).unwrap().join("show");
    studio(&root);
    std::fs::create_dir_all(root.join("canvases/ep01/assets")).unwrap();
    let project = r.open_project(&root).await.unwrap();
    // A cwd inside a studio subfolder still finds the studio.
    let s = r
        .create_session(CreateSession { project_id: project.id, cwd: root.join("canvases/ep01/assets"), agent: "build".into(), ..Default::default() })
        .await
        .unwrap();
    model.scripts.lock().unwrap().extend([text("ok"), text("ok")]);
    let (_, mut live) = r.subscribe(&s.id, 0).await.unwrap();
    let mention = |kind, target: &str| InputPart::Mention { kind, target: target.into() };
    let input = vec![
        mention(MentionKind::Entity, "characters/mara"),
        mention(MentionKind::Entity, "places/harbor"),
        mention(MentionKind::Entity, "characters/nobody"),
        mention(MentionKind::Entity, "characters/mara#coat"),
        mention(MentionKind::Entity, "characters/mara#nope"),
        mention(MentionKind::Canvas, "ep01"),
        mention(MentionKind::Canvas, "ep01#n_card"),
        mention(MentionKind::Canvas, "ep01#n_draft"),
        mention(MentionKind::Canvas, "ep01#n_plate"),
        mention(MentionKind::Canvas, "ep01#n_note"),
        mention(MentionKind::Canvas, "ep01#n_gone"),
        mention(MentionKind::Canvas, "ep99"),
    ];
    r.prompt(&s.id, input, Delivery::Queue).await.unwrap();
    finish(&mut live).await;
    let parts = model.requests.lock().unwrap()[0].items[0].parts.clone();
    assert_eq!(
        parts[1],
        Part::text(
            "Mentioned world entities:\n\
             - Mara Venn (character): world/characters/mara/mara.md; sheet world/characters/mara/sheet.png; refs world/characters/mara/refs/face.png, world/characters/mara/refs/coat.png. Pass the sheet (and refs that fit) as references when generating them; read the file for details.\n\
             - harbor (place): world/places/harbor/harbor.md. No sheet yet; read the file for details.\n\
             - Mara Venn, Coat (character reference characters/mara#coat): world/characters/mara/refs/coat.png; defines the oilskin coat. Pass this file as a reference when generating them (a card prompt's @characters/mara#coat wires it and states its job); entity file world/characters/mara/mara.md.\n\
             Mentioned canvases and nodes:\n\
             - ep01: canvas \"Pilot\", 4 nodes; canvas_read {canvas: \"ep01\"} shows it.\n\
             - ep01#n_card: video card \"Shot 1\"; status done; model vid-1; take canvases/ep01/assets/a.mp4 (1 of 2); prompt \"Mara dives into the dark\"\n\
             - ep01#n_draft: image card; status draft\n\
             - ep01#n_plate: image asset plates/harbor.png\n\
             - ep01#n_note: note \"Keep it cold.\""
        )
    );
    let item = s.view().await.unwrap().items[0].clone();
    let missing: Vec<(&str, bool)> = item.mentions.iter().map(|m| (m.target.as_str(), m.missing)).collect();
    assert_eq!(
        missing,
        [
            ("characters/mara", false),
            ("places/harbor", false),
            ("characters/nobody", true),
            ("characters/mara#coat", false),
            ("characters/mara#nope", true),
            ("ep01", false),
            ("ep01#n_card", false),
            ("ep01#n_draft", false),
            ("ep01#n_plate", false),
            ("ep01#n_note", false),
            ("ep01#n_gone", true),
            ("ep99", true)
        ]
    );
    r.shutdown().await.unwrap();
}

#[tokio::test]
async fn studio_mentions_outside_a_studio_are_missing_without_a_note() {
    let (_dir, r, s, model) = setup(false).await;
    model.scripts.lock().unwrap().push_back(text("ok"));
    let (_, mut live) = r.subscribe(&s.id, 0).await.unwrap();
    let input = vec![
        InputPart::Text { text: "see ".into() },
        InputPart::Mention { kind: MentionKind::Entity, target: "characters/mara".into() },
        InputPart::Mention { kind: MentionKind::Canvas, target: "ep01".into() },
    ];
    r.prompt(&s.id, input, Delivery::Queue).await.unwrap();
    finish(&mut live).await;
    assert_eq!(model.requests.lock().unwrap()[0].items[0].parts, [Part::text("see @characters/mara@ep01")]);
    let item = s.view().await.unwrap().items[0].clone();
    assert!(item.mentions.iter().all(|m| m.missing));
    r.shutdown().await.unwrap();
}

#[tokio::test]
async fn skill_mentions_read_as_slash_names_and_unlock_user_only_skills() {
    let (dir, r, s, model) = setup(false).await;
    let write = |path: &str, text: &str| {
        let path = dir.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write(".otto/skills/fight/SKILL.md", "---\nname: fight\ndescription: Fights\n---\nFight steps.");
    write(".otto/skills/secret/SKILL.md", "---\nname: secret\ndescription: Hidden\ndisable-model-invocation: true\n---\nSecret steps.");
    // A command of the same name: a leading skill mention isn't expanded as one.
    write(".otto/commands/fight.md", "Command body");
    model.scripts.lock().unwrap().extend([
        text("ok"),
        call("c1", "skill", serde_json::json!({"name": "secret"})),
        text("refused"),
        call("c2", "skill", serde_json::json!({"name": "secret"})),
        text("loaded"),
    ]);
    let (_, mut live) = r.subscribe(&s.id, 0).await.unwrap();
    let skill = |target: &str| InputPart::Mention { kind: MentionKind::Skill, target: target.into() };
    let words = |text: &str| InputPart::Text { text: text.into() };
    r.prompt(&s.id, vec![skill("fight"), words(" the quay "), skill("nope")], Delivery::Queue).await.unwrap();
    finish(&mut live).await;
    let parts = model.requests.lock().unwrap()[0].items[0].parts.clone();
    assert_eq!(
        parts,
        [
            Part::text("/fight the quay /nope"),
            Part::text(
                "Mentioned skills: fight. Load it with skill {name: \"fight\"} before you answer, unless it is already loaded in this conversation, and follow it."
            )
        ]
    );
    let item = s.view().await.unwrap().items[0].clone();
    let text = item.text();
    let found: Vec<(&str, bool)> = item.mentions.iter().map(|m| (&text[m.range[0]..m.range[1]], m.missing)).collect();
    assert_eq!(found, [("/fight", false), ("/nope", true)]);
    // The model can't load a user-only skill on its own…
    r.prompt(&s.id, vec![words("go")], Delivery::Queue).await.unwrap();
    finish(&mut live).await;
    let refused = serde_json::to_string(&model.requests.lock().unwrap()[2].items).unwrap();
    assert!(refused.contains("skill secret is the user's to invoke") && !refused.contains("Secret steps."), "{refused}");
    // …but once the user mentions it, it loads.
    r.prompt(&s.id, vec![words("use "), skill("secret"), words(" and "), skill("fight")], Delivery::Queue).await.unwrap();
    finish(&mut live).await;
    let requests = model.requests.lock().unwrap().clone();
    assert_eq!(
        requests[3].items.last().unwrap().parts[1],
        Part::text(
            "Mentioned skills: secret, fight. Load each with skill {name: \"<name>\"} before you answer, unless it is already loaded in this conversation, and follow them."
        )
    );
    assert!(serde_json::to_string(&requests[4].items).unwrap().contains("Secret steps."));
    r.shutdown().await.unwrap();
}
