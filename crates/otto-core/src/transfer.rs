//! A session as one file, to continue it on another machine (`session.export`, `session.import`):
//! its whole transcript as stored (reasoning and compaction checkpoints included), its settings
//! and its attachments. Usage, undo history, sub-agents and spilled tool output stay behind.
use std::collections::HashSet;
use std::io::Write;
use std::path::Path;

use otto_llm::{Item, Part, ResultPart, Role};
use otto_proto::{ContextUse, SessionExported, SessionInfo};
use otto_tools::attachments::{self, Attachment};
use serde::{Deserialize, Serialize};

use crate::{Error, Result, Runtime, SessionHandle};

const FORMAT: &str = "otto-session";
const VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
struct Header {
    format: String,
    version: u32,
}

#[derive(Serialize, Deserialize)]
struct Exported {
    #[serde(flatten)]
    header: Header,
    session: SessionInfo,
    items: Vec<Item>,
    #[serde(default)]
    attachments: Vec<File>,
}

#[derive(Serialize, Deserialize)]
struct File {
    #[serde(flatten)]
    attachment: Attachment,
    data_base64: String,
}

/// `items` with a result for every call that has none (exported mid-turn): providers refuse a call without one.
fn answered(mut items: Vec<Item>) -> Vec<Item> {
    let results: HashSet<&str> = items
        .iter()
        .flat_map(|i| &i.parts)
        .filter_map(|p| if let Part::ToolResult { call_id, .. } = p { Some(call_id.as_str()) } else { None })
        .collect();
    let missing: Vec<Part> = items
        .iter()
        .flat_map(Item::tool_calls)
        .filter(|(id, _, _)| !results.contains(id))
        .map(|(id, _, _)| Part::ToolResult {
            call_id: id.into(),
            content: vec![ResultPart::text("outcome unknown: the session was exported while this tool ran; it was not re-run")],
            is_error: true,
        })
        .collect();
    if !missing.is_empty() {
        items.push(Item::new(crate::id(), Role::Tool, missing));
    }
    items
}

fn read(path: &Path) -> Result<Exported> {
    let bytes = std::fs::read(path)?;
    let invalid = |e: serde_json::Error| Error::Invalid(format!("not an exported session: {e}"));
    // The header first: a later version's file says so instead of failing on its fields.
    let header: Header = serde_json::from_slice(&bytes).map_err(invalid)?;
    if header.format != FORMAT {
        return Err(Error::Invalid("not an exported session".into()));
    }
    if header.version != VERSION {
        return Err(Error::Invalid(format!(
            "the session was exported by another otto version (format {}, this one reads {VERSION})",
            header.version
        )));
    }
    serde_json::from_slice(&bytes).map_err(invalid)
}

/// Transcripts are private, and an existing file is never replaced.
fn write(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path) {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Err(Error::Invalid(format!("{} already exists", path.display()))),
        other => other?,
    };
    if let Err(error) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        let _ = std::fs::remove_file(path);
        return Err(error.into());
    }
    Ok(())
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f).await.map_err(|e| Error::Invalid(e.to_string()))?
}

fn absolute(path: &str) -> Result<std::path::PathBuf> {
    let path = std::path::PathBuf::from(path);
    if path.is_absolute() { Ok(path) } else { Err(Error::Invalid("path must be absolute".into())) }
}

impl Runtime {
    /// Write session `id` to the new file `path` on this host (`session.export`). A running turn is
    /// exported as far as it is stored.
    pub async fn export(&self, id: &str, path: &str) -> Result<SessionExported> {
        let path = absolute(path)?;
        let session = self.session(id).await?.view().await?.info;
        let owned = id.to_owned();
        let items = answered(self.db(move |s| Ok(crate::legacy::items(s.items(&owned)?))).await?);
        let dir = attachments::dir(&self.attachments_root(), id);
        blocking(move || {
            let attachments = attachments::list(&dir)
                .into_iter()
                .map(|a| {
                    let (attachment, file) = attachments::get(&dir, &a.id)?;
                    Ok(File { data_base64: attachments::encode(&std::fs::read(file)?), attachment })
                })
                .collect::<Result<Vec<_>>>()?;
            let done =
                SessionExported { path: path.to_string_lossy().into_owned(), items: items.len() as u64, attachments: attachments.len() as u64 };
            let header = Header { format: FORMAT.into(), version: VERSION };
            write(&path, &serde_json::to_vec(&Exported { header, session, items, attachments })?)?;
            Ok(done)
        })
        .await
    }

    /// A new session of project `project_id` from the file `path` on this host (`session.import`),
    /// with the exported one's model, agent, effort and approval mode.
    pub async fn import(&self, path: &str, project_id: &str) -> Result<SessionHandle> {
        let path = absolute(path)?;
        let (Exported { session, mut items, .. }, files) = blocking(move || {
            let mut exported = read(&path)?;
            let files = std::mem::take(&mut exported.attachments)
                .into_iter()
                .map(|f| {
                    if !attachments::is_valid(&f.attachment) {
                        return Err(Error::Invalid(format!("invalid attachment {:?}", f.attachment.id)));
                    }
                    Ok((attachments::decode(&f.data_base64).map_err(Error::Invalid)?, f.attachment))
                })
                .collect::<Result<Vec<_>>>()?;
            Ok((exported, files))
        })
        .await?;
        let project = project_id.to_owned();
        let project =
            self.db(move |s| Ok(s.project(&project)?)).await?.ok_or_else(|| otto_store::Error::NotFound(format!("project {project_id}")))?;
        let agents = crate::agents::discover(Path::new(&project.root), &self.0.config.user_config_dir);
        // An agent this machine doesn't define: the default one.
        let agent = agents
            .iter()
            .find(|a| a.name == session.agent)
            .or_else(|| agents.iter().find(|a| a.name == "build"))
            .ok_or_else(|| Error::Invalid(format!("unknown agent {}", session.agent)))?;
        // Signed out here, it still opens; the tools are granted again whenever it does.
        let model = self.0.config.models.resolve(&session.provider, &session.model).ok();
        let family = model.as_ref().map_or_else(|| "generic".into(), |m| crate::session::family(m.as_ref()));
        let window = model.as_ref().map_or(session.context.window, |m| m.info().caps.context_window);
        let (tools, loadable, denied) = self.grants(agent, &family, None, None).await?;
        let text = format!(
            "This session was moved here from another otto: it worked in {} and now works in {}. Earlier paths refer to the old folder, \
             whose files may differ or be missing here, and its background commands and sub-agents did not come along.",
            session.cwd, project.root
        );
        items.push(Item::new(crate::id(), Role::System, vec![Part::System { text }]));
        let new = otto_store::NewSession {
            project_id: project.id,
            parent_id: None,
            agent: agent.name.clone(),
            model: session.model,
            provider: session.provider,
            title: session.title,
            cwd: project.root,
            meta: serde_json::json!({
                "tools": tools,
                "loadable": loadable,
                "denied_tools": denied,
                "effort": session.effort,
                "approval_mode": session.approval_mode,
                "native_compaction": self.defaults().native_compaction,
                "context": ContextUse { used: session.context.used, window },
            }),
        };
        let id = self.db(move |s| Ok(s.import_session(&new, items)?)).await?;
        let dir = attachments::dir(&self.attachments_root(), &id);
        blocking(move || {
            for (bytes, attachment) in &files {
                attachments::restore(&dir, attachment, bytes)?;
            }
            Ok(())
        })
        .await?;
        let handle = self.session(&id).await?;
        self.changed();
        Ok(handle)
    }
}
