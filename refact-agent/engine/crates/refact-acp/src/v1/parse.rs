//! What a v1 client declares and sends, in the core's terms.

use std::path::PathBuf;
use std::time::Duration;

use agent_client_protocol::v1::schema::{
    ClientCapabilities, ContentBlock, EmbeddedResourceResource, InitializeRequest,
    McpServer as WireServer, Meta, SessionConfigOptionValue, SystemPrompt,
};
use agent_client_protocol::{Error, ErrorCode};
use serde_json::Value;

use super::air;
use crate::core::{McpServer, SERVERS_WAIT};
use crate::features::{ChildSessions, Features, OpenFiles, TerminalOutput};
use crate::ids::SessionId;
use crate::update::{Block, ConfigValue, Link, ResourceBody};

/// Clients whose source shows that they read and write an open file through its buffer, by
/// `clientInfo.name`: Zed, emagent for Emacs, and the ACP client of Pulsar. ACP asks that of
/// everyone, but some read the disk and then replace the buffer, which loses what the user has not
/// saved. The README says why agent-shell is not here.
const BUFFER_CLIENTS: [&str; 3] = ["zed", "emagent-acp", "pulsar-acp-agent"];

pub(super) fn invalid(message: impl Into<String>) -> Error {
    let mut error = Error::invalid_params();
    error.message = message.into();
    error
}

/// The id comes back as the client sent it.
pub(super) fn session_not_found(id: &str) -> Error {
    Error::from(ErrorCode::RESOURCE_NOT_FOUND).data(serde_json::json!({"sessionId": id}))
}

pub(super) fn features(request: &InitializeRequest, open_files: OpenFiles) -> Features {
    let ClientCapabilities {
        fs,
        session,
        subagents,
        plan,
        elicitation,
        ..
    } = &request.client_capabilities;
    let info = request.client_info.as_ref();
    let session = session.as_ref();
    let air = air::declared(request.client_capabilities.meta.as_ref());
    let air_has = |name: &str| air.as_ref().is_some_and(|names| names.contains(name));
    let declares = |key: &str| {
        let meta = request.client_capabilities.meta.as_ref();
        meta.and_then(|meta| meta.get(key)) == Some(&Value::Bool(true))
    };
    let name = info.map(|info| info.name.as_str()).unwrap_or_default();
    let through_client = match open_files {
        OpenFiles::Auto => BUFFER_CLIENTS.contains(&name),
        OpenFiles::On => true,
        OpenFiles::Off => false,
    };
    if !through_client && (fs.read_text_file || fs.write_text_file) {
        tracing::info!(
            client = name,
            ?open_files,
            "chats work on disk, not on the open files"
        );
    }
    Features {
        client_id: info.map(|info| info.name.clone()).unwrap_or_default(),
        client_name: info
            .map(|info| info.title.clone().unwrap_or_else(|| info.name.clone()))
            .unwrap_or_default(),
        client_version: info.map(|info| info.version.clone()).unwrap_or_default(),
        read_files: through_client && fs.read_text_file,
        write_files: through_client && fs.write_text_file,
        terminal_output: if declares("terminal_output_delta") {
            TerminalOutput::JetBrains
        } else if declares("terminal_output") {
            TerminalOutput::Zed
        } else {
            TerminalOutput::None
        },
        child_sessions: match subagents.is_some() || air_has("nativeSubagentSessions") {
            // Air shows both forms, but the task of a child only in its own.
            true if air.is_some() => ChildSessions::AirDraft,
            true => ChildSessions::Standard,
            false => ChildSessions::None,
        },
        forms: elicitation.as_ref().is_some_and(|e| e.form.is_some()),
        urls: elicitation.as_ref().is_some_and(|e| e.url.is_some()),
        boolean_options: session
            .and_then(|session| session.config_options.as_ref())
            .is_some_and(|options| options.boolean.is_some()),
        notices: session.is_some_and(|session| session.notices.is_some()),
        compaction: session.is_some_and(|session| session.compaction.is_some()),
        plan_updates: plan.is_some(),
        failures: air_has("sessionFailure"),
        air,
    }
}

pub(super) fn session_id(
    id: &agent_client_protocol::v1::schema::SessionId,
) -> Result<SessionId, Error> {
    air::child_of(&id.0)
        .or_else(|| id.0.parse().ok())
        .ok_or_else(|| session_not_found(&id.0))
}

pub(super) fn blocks(prompt: Vec<ContentBlock>) -> Result<Vec<Block>, Error> {
    prompt.into_iter().map(block).collect()
}

fn block(block: ContentBlock) -> Result<Block, Error> {
    Ok(match block {
        ContentBlock::Text(text) => Block::Text(text.text),
        ContentBlock::Image(image) => Block::Image {
            mime_type: image.mime_type,
            data: image.data,
        },
        ContentBlock::ResourceLink(link) => Block::Link(Link {
            uri: link.uri,
            name: link.name,
            title: link.title,
            description: link.description,
            mime_type: link.mime_type,
        }),
        ContentBlock::Resource(resource) => match resource.resource {
            EmbeddedResourceResource::TextResourceContents(text) => Block::Resource {
                uri: text.uri,
                mime_type: text.mime_type,
                body: ResourceBody::Text(text.text),
            },
            EmbeddedResourceResource::BlobResourceContents(blob) => Block::Resource {
                uri: blob.uri,
                mime_type: blob.mime_type,
                body: ResourceBody::Blob(blob.blob),
            },
            _ => return Err(invalid("Refact cannot read this kind of resource")),
        },
        _ => return Err(invalid("Refact cannot read this kind of content")),
    })
}

pub(super) fn servers(servers: Vec<WireServer>) -> Result<Vec<McpServer>, Error> {
    servers.into_iter().map(server).collect()
}

fn server(server: WireServer) -> Result<McpServer, Error> {
    match server {
        WireServer::Stdio(server) => Ok(McpServer::Stdio {
            name: server.name,
            command: server.command,
            args: server.args,
            env: server
                .env
                .into_iter()
                .map(|variable| (variable.name, variable.value))
                .collect(),
        }),
        WireServer::Http(server) => Ok(McpServer::Http {
            name: server.name,
            url: server.url,
            headers: server
                .headers
                .into_iter()
                .map(|header| (header.name, header.value))
                .collect(),
        }),
        _ => Err(invalid(
            "Refact connects to MCP servers over stdio or HTTP only",
        )),
    }
}

/// JetBrains' `mcpStartupAwaitTimeoutMs`.
pub(super) fn servers_wait(meta: Option<&Meta>) -> Duration {
    meta.and_then(|meta| meta.get("mcpStartupAwaitTimeoutMs"))
        .and_then(Value::as_u64)
        .map_or(SERVERS_WAIT, Duration::from_millis)
}

/// JetBrains' `additionalRoots`: folders with the skills that are enabled in the IDE.
pub(super) fn skill_roots(meta: Option<&Meta>) -> Option<Vec<PathBuf>> {
    let roots = meta?.get("additionalRoots")?.as_array()?;
    Some(
        roots
            .iter()
            .filter_map(Value::as_str)
            .map(PathBuf::from)
            .collect(),
    )
}

/// Session setup that Refact did not advertise. Ignoring it would mislead the user.
pub(super) fn refuse_unsupported(
    additional_directories: &[PathBuf],
    system_prompt: Option<&SystemPrompt>,
) -> Result<(), Error> {
    if !additional_directories.is_empty() {
        return Err(invalid(
            "A Refact session works in one directory: additionalDirectories is not supported",
        ));
    }
    if system_prompt.is_some() {
        return Err(invalid("Refact does not support systemPrompt"));
    }
    Ok(())
}

pub(super) fn option_value(value: SessionConfigOptionValue) -> Result<ConfigValue, Error> {
    match value {
        SessionConfigOptionValue::Boolean {
            value, ..
        } => Ok(ConfigValue::Toggle(value)),
        SessionConfigOptionValue::ValueId {
            value, ..
        } => Ok(ConfigValue::Choice(value.0.to_string())),
        _ => Err(invalid("Refact does not know this kind of option value")),
    }
}
