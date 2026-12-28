//! `POST /v1/exec` handler and the command forwarding engine.

use crate::audit::AuditOrigin;
use crate::auth::AuthAccount;
use crate::error::ApiError;
use crate::policy::{self, Verdict};
use crate::rules;
use crate::servers::ServerEntry;
use crate::sessions::SessionRunError;
use crate::state::AppState;
use crate::wire::{ExecWireRequest, ExecWireResponse, PipelineSpec, BRIDGE_MAX_REQUEST_BYTES};
use axum::extract::{ConnectInfo, State};
use axum::http::HeaderMap;
use axum::Json;
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use redis::Value;
use redis_web_core::resp::parse_command_with_limit;
use serde_json::json;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

const READ_ONLY_REFUSAL: &str = "this account is read-only";

/// Decodes the base64 RESP command frames of an exec request.
pub fn decode_commands(commands: &[String]) -> Result<Vec<Vec<Vec<u8>>>, ApiError> {
    if commands.is_empty() {
        return Err(ApiError::BadRequest("no commands".to_string()));
    }
    let mut decoded = Vec::with_capacity(commands.len());
    for (index, frame) in commands.iter().enumerate() {
        let bytes = B64
            .decode(frame.as_bytes())
            .map_err(|e| ApiError::BadRequest(format!("command {index} is not base64: {e}")))?;
        let parsed = parse_command_with_limit(&bytes, BRIDGE_MAX_REQUEST_BYTES)
            .map_err(|e| ApiError::BadRequest(format!("command {index}: {e}")))?;
        let Some((args, consumed)) = parsed else {
            return Err(ApiError::BadRequest(format!(
                "command {index}: incomplete command frame"
            )));
        };
        if consumed != bytes.len() {
            return Err(ApiError::BadRequest(format!(
                "command {index}: trailing bytes after command"
            )));
        }
        if args.is_empty() {
            return Err(ApiError::BadRequest(format!(
                "command {index}: empty command"
            )));
        }
        decoded.push(args);
    }
    Ok(decoded)
}

/// Resolves a visible server entry by id; invisible entries look unknown.
pub fn resolve_server(
    state: &AppState,
    who: &AuthAccount,
    server_id: &str,
) -> Result<ServerEntry, ApiError> {
    let unknown = || ApiError::UnknownServer(format!("no server '{server_id}'"));
    let server = state.servers.get(server_id).ok_or_else(unknown)?;
    if !rules::visible(who, &server) {
        return Err(unknown());
    }
    Ok(server)
}

fn validate_framing(req: &ExecWireRequest, decoded: &[Vec<Vec<u8>>]) -> Result<(), ApiError> {
    if req.fanout.is_some() {
        if req.pipeline.is_some() {
            return Err(ApiError::BadRequest(
                "a fan-out cannot also be a pipeline".to_string(),
            ));
        }
        return Ok(());
    }
    match &req.pipeline {
        None => {
            if decoded.len() != 1 {
                return Err(ApiError::BadRequest(
                    "several commands are a pipeline; send them with its framing".to_string(),
                ));
            }
        }
        Some(spec) => {
            let expected = PipelineSpec::for_pipeline(decoded.len(), spec.atomic);
            if (spec.offset, spec.count) != (expected.offset, expected.count) {
                return Err(ApiError::BadRequest(format!(
                    "a pipeline of {} commands{} is framed as offset {}, count {}",
                    decoded.len(),
                    if spec.atomic { " in a transaction" } else { "" },
                    spec.offset,
                    spec.count
                )));
            }
        }
    }
    Ok(())
}

/// `POST /v1/exec`.
pub async fn exec(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<ExecWireRequest>,
) -> Result<Json<ExecWireResponse>, ApiError> {
    let who = state.auth.authorize(&headers, Some(peer.ip())).await?;
    let decoded = decode_commands(&req.commands)?;
    let server = resolve_server(&state, &who, &req.server)?;
    let response =
        execute_on_server(&state, &who, &server, Some(peer.ip()), &req, &decoded).await?;
    Ok(Json(response))
}

/// Resolves the server and runs an already-decoded request.
pub async fn execute_decoded(
    state: &AppState,
    who: &AuthAccount,
    req: &ExecWireRequest,
    decoded: &[Vec<Vec<u8>>],
) -> Result<ExecWireResponse, ApiError> {
    let server = resolve_server(state, who, &req.server)?;
    execute_on_server(state, who, &server, None, req, decoded).await
}

/// Runs an already-decoded request against a known server entry.
pub async fn execute_on_server(
    state: &AppState,
    who: &AuthAccount,
    server: &ServerEntry,
    peer: Option<IpAddr>,
    req: &ExecWireRequest,
    decoded: &[Vec<Vec<u8>>],
) -> Result<ExecWireResponse, ApiError> {
    let read_only = rules::is_read_only_on(who, server);
    let unlocked = state.unlocks.active(&who.name, &server.id);
    let origin = AuditOrigin::new(peer, None);

    if req.node.is_some() && req.fanout.is_some() {
        return Err(ApiError::BadRequest(
            "a single-node call cannot also fan out".to_string(),
        ));
    }

    if req.session.is_none() || req.fanout.is_some() {
        if let Some(args) = decoded.iter().find(|args| policy::holds_connection(args)) {
            return Err(ApiError::BadRequest(format!(
                "{} changes or holds the connection it runs on, which other callers share; open a session for it",
                policy::command_name(args)
            )));
        }
    }

    for args in decoded {
        let verdict = policy::check(
            server,
            args,
            req.confirm.as_deref(),
            read_only,
            unlocked,
            req.session.is_some(),
        );
        let refusal = match verdict {
            Verdict::Allow | Verdict::Confirmed { .. } => continue,
            Verdict::Deny => ApiError::Forbidden(READ_ONLY_REFUSAL.to_string()),
            Verdict::Confirm { kind, strictness } => ApiError::ConfirmationRequired {
                kind: kind.i18n_key().to_string(),
                strictness: strictness.as_str(),
            },
        };
        let extra = match &refusal {
            ApiError::ConfirmationRequired { kind, strictness } => json!({
                "server": server.id,
                "db": req.db,
                "command": policy::command_name(args),
                "kind": kind,
                "strictness": strictness,
                "error": refusal.describe(),
            }),
            _ => json!({
                "server": server.id,
                "db": req.db,
                "command": policy::command_name(args),
                "error": refusal.describe(),
            }),
        };
        state
            .audit
            .record(&who.name, &origin, "command_refused", extra);
        return Err(refusal);
    }

    validate_framing(req, decoded)?;

    let (values, nodes) = forward_values(state, who, server, req, decoded).await?;
    let replies = values
        .iter()
        .map(|value| {
            redis_web_core::resp::encode_to_vec(value)
                .map(|bytes| B64.encode(bytes))
                .map_err(|e| ApiError::Upstream(e.to_string()))
        })
        .collect::<Result<Vec<String>, ApiError>>()?;

    state.audit.record(
        &who.name,
        &origin,
        "command",
        json!({
            "server": server.id,
            "db": req.db,
            "desc": req.desc,
        }),
    );

    Ok(ExecWireResponse { replies, nodes })
}

/// Which commands each master is asked for, by label.
pub fn aim_at_nodes(master_labels: &[String], wanted: &[String]) -> Vec<Vec<usize>> {
    let mut aimed: Vec<Vec<usize>> = master_labels.iter().map(|_| Vec::new()).collect();
    for (index, label) in wanted.iter().enumerate() {
        if let Some(master) = master_labels.iter().position(|m| m == label) {
            aimed[master].push(index);
        }
    }
    aimed
}

fn frame_pipeline(
    values: Vec<Value>,
    spec: &PipelineSpec,
    command_len: usize,
) -> Result<Vec<Value>, ApiError> {
    // redis-rs's atomic pipeline returns the inner command replies flattened
    // from the EXEC array; the wire framing expects the single EXEC array.
    if spec.atomic && values.len() == command_len && command_len != spec.offset + spec.count {
        return Ok(vec![Value::Array(values)]);
    }
    let expected_raw = spec.offset + spec.count;
    if values.len() == expected_raw {
        let framed: Vec<Value> = values
            .into_iter()
            .skip(spec.offset)
            .take(spec.count)
            .collect();
        if framed.len() != spec.count {
            return Err(ApiError::Upstream(format!(
                "pipeline returned {} framed replies, expected {}",
                framed.len(),
                spec.count
            )));
        }
        Ok(framed)
    } else if values.len() == spec.count {
        // Some backends return the already-framed replies.
        Ok(values)
    } else {
        Err(ApiError::Upstream(format!(
            "pipeline returned {} replies, expected {}",
            values.len(),
            expected_raw
        )))
    }
}

fn map_session_error(error: SessionRunError) -> ApiError {
    match error {
        SessionRunError::Unknown => {
            ApiError::BadRequest("unknown or mismatched session".to_string())
        }
        SessionRunError::Upstream(message) => ApiError::Upstream(message),
    }
}

async fn forward_values(
    state: &AppState,
    who: &AuthAccount,
    server: &ServerEntry,
    req: &ExecWireRequest,
    decoded: &[Vec<Vec<u8>>],
) -> Result<(Vec<Value>, Vec<String>), ApiError> {
    if let Some(mode) = &req.fanout {
        if mode.is_empty() {
            return Err(ApiError::BadRequest(format!("unknown fanout \"{mode}\"")));
        }
        let masters = state
            .backend
            .masters(&server.id)
            .await
            .map_err(ApiError::Upstream)?;
        if req.fanout_nodes.is_empty() {
            if masters.is_empty() {
                return Err(ApiError::BadRequest("no masters to fan out to".to_string()));
            }
            if decoded.len() > masters.len() {
                return Err(ApiError::BadRequest(format!(
                    "a fan-out of {} commands has only {} masters; use fanout_nodes",
                    decoded.len(),
                    masters.len()
                )));
            }
            let mut values = Vec::with_capacity(masters.len());
            let mut nodes = Vec::with_capacity(masters.len());
            for (index, master) in masters.iter().enumerate() {
                let cmd_index = if index < decoded.len() { index } else { 0 };
                let mut conn = state
                    .backend
                    .connect_node(&server.id, req.db, master)
                    .await
                    .map_err(ApiError::Upstream)?;
                let value = conn
                    .exec(&decoded[cmd_index])
                    .await
                    .map_err(ApiError::Upstream)?;
                values.push(value);
                nodes.push(master.label.clone());
            }
            return Ok((values, nodes));
        }

        if req.fanout_nodes.len() != decoded.len() {
            return Err(ApiError::BadRequest(
                "fanout_nodes and commands must be the same length".to_string(),
            ));
        }
        let labels: Vec<String> = masters.iter().map(|master| master.label.clone()).collect();
        let aimed = aim_at_nodes(&labels, &req.fanout_nodes);
        if aimed.iter().all(Vec::is_empty) {
            return Err(ApiError::BadRequest("no masters to fan out to".to_string()));
        }
        let mut slots: Vec<Option<(Value, String)>> = (0..decoded.len()).map(|_| None).collect();
        for (master_index, indexes) in aimed.iter().enumerate() {
            if indexes.is_empty() {
                continue;
            }
            let mut conn = state
                .backend
                .connect_node(&server.id, req.db, &masters[master_index])
                .await
                .map_err(ApiError::Upstream)?;
            for &index in indexes {
                let value = conn
                    .exec(&decoded[index])
                    .await
                    .map_err(ApiError::Upstream)?;
                slots[index] = Some((value, masters[master_index].label.clone()));
            }
        }
        let mut values = Vec::new();
        let mut nodes = Vec::new();
        for slot in slots.into_iter().flatten() {
            values.push(slot.0);
            nodes.push(slot.1);
        }
        return Ok((values, nodes));
    }

    if let Some(token) = &req.session {
        let values = match &req.pipeline {
            None => {
                let value = state
                    .sessions
                    .exec(token, &who.name, &server.id, req.db, &decoded[0])
                    .await
                    .map_err(map_session_error)?;
                vec![value]
            }
            Some(spec) => {
                let raw = state
                    .sessions
                    .pipeline(token, &who.name, &server.id, req.db, decoded, spec.atomic)
                    .await
                    .map_err(map_session_error)?;
                frame_pipeline(raw, spec, decoded.len())?
            }
        };
        return Ok((values, Vec::new()));
    }

    let (node_label, node_target) = if let Some(label) = &req.node {
        let masters = state
            .backend
            .masters(&server.id)
            .await
            .map_err(ApiError::Upstream)?;
        if !masters.is_empty() && !masters.iter().any(|master| master.label == *label) {
            return Err(ApiError::BadRequest(format!("unknown node '{label}'")));
        }
        let target = masters
            .iter()
            .find(|master| master.label == *label)
            .cloned();
        (Some(label.clone()), target)
    } else {
        (None, None)
    };

    let mut conn = match &node_target {
        Some(node) => state
            .backend
            .connect_node(&server.id, req.db, node)
            .await
            .map_err(ApiError::Upstream)?,
        None => state
            .backend
            .connect_shared(&server.id, req.db)
            .await
            .map_err(ApiError::Upstream)?,
    };
    let values = match &req.pipeline {
        None => {
            let value = conn.exec(&decoded[0]).await.map_err(ApiError::Upstream)?;
            vec![value]
        }
        Some(spec) => {
            let raw = conn
                .pipeline(decoded, spec.atomic)
                .await
                .map_err(ApiError::Upstream)?;
            frame_pipeline(raw, spec, decoded.len())?
        }
    };
    let nodes = node_label.map(|label| vec![label]).unwrap_or_default();
    Ok((values, nodes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bulk(s: &str) -> Value {
        Value::BulkString(s.as_bytes().to_vec())
    }

    #[test]
    fn atomic_framing_wraps_flattened_inner_replies() {
        let spec = PipelineSpec::for_pipeline(2, true);
        let framed = frame_pipeline(vec![Value::Okay, bulk("v")], &spec, 2).unwrap();
        assert_eq!(framed.len(), 1);
        assert_eq!(framed[0], Value::Array(vec![Value::Okay, bulk("v")]));
    }

    #[test]
    fn atomic_framing_extracts_exec_array_from_raw_replies() {
        let spec = PipelineSpec::for_pipeline(2, true);
        let raw = vec![
            Value::Okay,
            Value::SimpleString("QUEUED".into()),
            Value::SimpleString("QUEUED".into()),
            Value::Array(vec![Value::Okay, bulk("v")]),
        ];
        let framed = frame_pipeline(raw, &spec, 2).unwrap();
        assert_eq!(framed.len(), 1);
        assert_eq!(framed[0], Value::Array(vec![Value::Okay, bulk("v")]));
    }

    #[test]
    fn non_atomic_framing_requires_offset_plus_count() {
        let spec = PipelineSpec::for_pipeline(2, false);
        assert!(frame_pipeline(vec![bulk("a")], &spec, 2).is_err());
        let framed = frame_pipeline(vec![bulk("a"), bulk("b")], &spec, 2).unwrap();
        assert_eq!(framed.len(), 2);
    }
}
