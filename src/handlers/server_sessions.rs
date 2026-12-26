//! Firebird server session monitoring (`MON$ATTACHMENTS` / `MON$STATEMENTS`).

use std::collections::{HashMap, HashSet};

use rsfbclient_core::SqlType;
use serde_json::{json, Value};

use crate::{
    client::Client,
    error::PluginError,
    handlers::metadata::{connect, respond},
    models::{inner_params, ConnectionParams},
};

const LIST_SESSIONS_SQL: &str = r#"
SELECT
    A.MON$ATTACHMENT_ID AS "id",
    TRIM(COALESCE(A.MON$USER, '')) AS "user",
    TRIM(COALESCE(A.MON$REMOTE_ADDRESS, '')) AS "host",
    TRIM(COALESCE(D.MON$DATABASE_NAME, '')) AS "database",
    S.MON$STATE AS "stmt_state",
    SUBSTRING(S.MON$SQL_TEXT FROM 1 FOR 4000) AS "query",
    CASE
        WHEN S.MON$TIMESTAMP IS NOT NULL
        THEN CAST(DATEDIFF(MILLISECOND, S.MON$TIMESTAMP, CURRENT_TIMESTAMP) AS BIGINT)
        ELSE NULL
    END AS "duration_ms"
FROM MON$ATTACHMENTS A
LEFT JOIN MON$DATABASE D ON 1 = 1
LEFT JOIN MON$STATEMENTS S
    ON S.MON$ATTACHMENT_ID = A.MON$ATTACHMENT_ID
    AND S.MON$STATE IN (1, 2)
WHERE COALESCE(A.MON$SYSTEM_FLAG, 0) = 0
    AND A.MON$ATTACHMENT_ID <> CURRENT_CONNECTION
ORDER BY A.MON$ATTACHMENT_ID, S.MON$STATE, S.MON$TIMESTAMP
"#;

const CANCEL_SESSION_SQL: &str =
    "DELETE FROM MON$STATEMENTS WHERE MON$ATTACHMENT_ID = ? AND MON$STATE IN (1, 2)";

const TERMINATE_SESSION_SQL: &str = "DELETE FROM MON$ATTACHMENTS WHERE MON$ATTACHMENT_ID = ?";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerSession {
    pub id: String,
    pub user: String,
    pub host: Option<String>,
    pub database: Option<String>,
    pub command: Option<String>,
    pub state: Option<String>,
    pub duration_ms: Option<u64>,
    pub query: Option<String>,
    pub is_current: bool,
}

impl ServerSession {
    pub fn to_value(&self) -> Value {
        json!({
            "id": self.id,
            "user": self.user,
            "host": self.host,
            "database": self.database,
            "command": self.command,
            "state": self.state,
            "duration_ms": self.duration_ms,
            "query": self.query,
            "is_current": self.is_current,
        })
    }
}

/// Validates a Firebird `MON$ATTACHMENT_ID` strictly before opening an
/// attachment. Attachment IDs are positive 64-bit integers.
pub fn parse_attachment_id(raw: &str) -> Result<i64, PluginError> {
    if raw.is_empty()
        || !raw.bytes().all(|b| b.is_ascii_digit())
        || (raw.len() > 1 && raw.starts_with('0'))
    {
        return Err(PluginError::invalid_params(format!(
            "Invalid Firebird session_id '{raw}': expected a positive integer attachment ID"
        )));
    }
    let id = raw.parse::<i64>().map_err(|_| {
        PluginError::invalid_params(format!(
            "Invalid Firebird session_id '{raw}': expected a positive integer attachment ID"
        ))
    })?;
    if id <= 0 {
        return Err(PluginError::invalid_params(format!(
            "Invalid Firebird session_id '{raw}': expected a positive integer attachment ID"
        )));
    }
    Ok(id)
}

fn require_attachment_id(params: &Value) -> Result<i64, PluginError> {
    let raw = params
        .get("session_id")
        .and_then(Value::as_str)
        .ok_or_else(|| PluginError::invalid_params("session_id must be a non-empty string"))?;
    parse_attachment_id(raw)
}

fn non_empty_str(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(ToString::to_string)
}

fn value_as_i64(value: Option<&Value>) -> Option<i64> {
    let value = value?;
    if let Some(n) = value.as_i64() {
        return Some(n);
    }
    if let Some(n) = value.as_u64() {
        return i64::try_from(n).ok();
    }
    value.as_str().and_then(|s| s.trim().parse::<i64>().ok())
}

fn value_as_non_negative_u64(value: Option<&Value>) -> Option<u64> {
    if let Some(n) = value_as_i64(value) {
        return u64::try_from(n).ok();
    }
    // Firebird scaled NUMERIC values (e.g. from DATEDIFF before CAST) arrive as decimal strings like "5000.0".
    let text = value?.as_str()?.trim();
    let (whole, frac) = text.split_once('.')?;
    if !frac.is_empty() && frac.bytes().all(|b| b.is_ascii_digit()) {
        whole
            .parse::<i64>()
            .ok()
            .and_then(|n| u64::try_from(n).ok())
    } else {
        None
    }
}

fn activity_rank(state: Option<&str>) -> u8 {
    match state {
        Some("active") => 2,
        Some("stalled") => 1,
        _ => 0,
    }
}

/// Maps `MON$ATTACHMENTS` + `MON$STATEMENTS` rows into deduplicated
/// [`ServerSession`] entries. Attachments with multiple active/stalled
/// statements collapse to one row, preferring `active` over `stalled` over
/// `idle` and rows with query text.
pub fn parse_session_rows(rows: &[Value], owned_ids: &HashSet<i64>) -> Vec<ServerSession> {
    let mut order: Vec<String> = Vec::new();
    let mut by_id: HashMap<String, ServerSession> = HashMap::new();

    for row in rows {
        let Some(att_id) = value_as_i64(row.get("id")).filter(|&n| n > 0) else {
            continue;
        };
        let id = att_id.to_string();
        let user = non_empty_str(row.get("user")).unwrap_or_default();
        let host = non_empty_str(row.get("host"));
        let database = non_empty_str(row.get("database"));
        let stmt_state = value_as_i64(row.get("stmt_state"));
        let is_current = owned_ids.contains(&att_id);

        let (command, state, duration_ms, query) = match stmt_state {
            Some(1) => (
                Some("EXECUTE".to_string()),
                Some("active".to_string()),
                value_as_non_negative_u64(row.get("duration_ms")),
                non_empty_str(row.get("query")),
            ),
            Some(2) => (
                Some("FETCH".to_string()),
                Some("stalled".to_string()),
                value_as_non_negative_u64(row.get("duration_ms")),
                non_empty_str(row.get("query")),
            ),
            _ => (None, Some("idle".to_string()), None, None),
        };

        let candidate = ServerSession {
            id: id.clone(),
            user,
            host,
            database,
            command,
            state,
            duration_ms,
            query,
            is_current,
        };

        if let Some(existing) = by_id.get_mut(&id) {
            let existing_rank = activity_rank(existing.state.as_deref());
            let candidate_rank = activity_rank(candidate.state.as_deref());
            if candidate_rank > existing_rank
                || (candidate_rank == existing_rank
                    && existing.query.is_none()
                    && candidate.query.is_some())
            {
                *existing = candidate;
            }
        } else {
            order.push(id.clone());
            by_id.insert(id, candidate);
        }
    }

    order
        .into_iter()
        .filter_map(|id| by_id.remove(&id))
        .collect()
}

pub fn list(id: Value, params: &Value) -> Value {
    respond(
        id,
        (|| {
            // Always read MON$SQL_TEXT over UTF8 so non-UTF8 connection charsets
            // (such as WIN1252) do not fail transliterating another session's SQL.
            let mut config = ConnectionParams::from_value(inner_params(params))?;
            let owned = crate::sessions::owned_attachment_ids(&config);
            config.charset = "UTF8";
            let mut client = Client::connect(config)?;
            let rows = client.query_objects(LIST_SESSIONS_SQL, vec![])?;
            let sessions: Vec<Value> = parse_session_rows(&rows, &owned)
                .into_iter()
                .map(|session| session.to_value())
                .collect();
            Ok(Value::Array(sessions))
        })(),
    )
}

pub fn cancel(id: Value, params: &Value) -> Value {
    respond(
        id,
        (|| {
            let attachment_id = require_attachment_id(params)?;
            let mut client = connect(params)?;
            client.execute(
                CANCEL_SESSION_SQL,
                vec![SqlType::Integer(attachment_id)],
                0,
                None,
                None,
            )?;
            Ok(Value::Null)
        })(),
    )
}

pub fn terminate(id: Value, params: &Value) -> Value {
    respond(
        id,
        (|| {
            let attachment_id = require_attachment_id(params)?;
            let mut client = connect(params)?;
            let result = client.execute(
                TERMINATE_SESSION_SQL,
                vec![SqlType::Integer(attachment_id)],
                0,
                None,
                None,
            )?;
            if result["affected_rows"].as_u64() == Some(0) {
                return Err(PluginError::internal(format!(
                    "Firebird session {attachment_id} was not found or is already closed"
                )));
            }
            Ok(Value::Null)
        })(),
    )
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::{parse_attachment_id, parse_session_rows, ServerSession};
    use crate::rpc::handle_line;
    use serde_json::{json, Value};

    #[test]
    fn validates_attachment_ids_strictly() {
        assert_eq!(parse_attachment_id("1").unwrap(), 1);
        assert_eq!(parse_attachment_id("42").unwrap(), 42);
        assert_eq!(
            parse_attachment_id("9223372036854775807").unwrap(),
            i64::MAX
        );

        for invalid in [
            "",
            "0",
            "01",
            "-5",
            "+5",
            " 42",
            "42 ",
            "42; DELETE FROM MON$ATTACHMENTS",
            "abc",
            "9223372036854775808",
        ] {
            let err = parse_attachment_id(invalid).unwrap_err();
            assert_eq!(err.code, -32602, "expected -32602 for '{invalid}'");
        }
    }

    #[test]
    fn parses_active_stalled_idle_decimal_duration_and_owned_sessions() {
        let rows = vec![
            json!({
                "id": 10,
                "user": "SYSDBA",
                "host": "127.0.0.1:54321",
                "database": "/firebird/data/app.fdb",
                "stmt_state": null,
                "query": null,
                "duration_ms": null
            }),
            json!({
                "id": 11,
                "user": "APP",
                "host": "",
                "database": "/firebird/data/app.fdb",
                "stmt_state": 0,
                "query": "SELECT 1 FROM RDB$DATABASE",
                "duration_ms": 15
            }),
            json!({
                "id": 12,
                "user": "REPORTER",
                "host": "10.0.0.9:51111",
                "database": "/firebird/data/app.fdb",
                "stmt_state": 2,
                "query": "SELECT * FROM LARGE_LOG",
                "duration_ms": "5000.0"
            }),
            json!({
                "id": 42,
                "user": "SYSDBA",
                "host": "10.0.0.8:51000",
                "database": "/firebird/data/app.fdb",
                "stmt_state": 2,
                "query": "SELECT * FROM ITEMS",
                "duration_ms": 100
            }),
            json!({
                "id": 42,
                "user": "SYSDBA",
                "host": "10.0.0.8:51000",
                "database": "/firebird/data/app.fdb",
                "stmt_state": 1,
                "query": "SELECT * FROM ORDERS",
                "duration_ms": 2300
            }),
        ];
        let owned: HashSet<i64> = [42].into_iter().collect();

        assert_eq!(
            parse_session_rows(&rows, &owned),
            vec![
                ServerSession {
                    id: "10".to_string(),
                    user: "SYSDBA".to_string(),
                    host: Some("127.0.0.1:54321".to_string()),
                    database: Some("/firebird/data/app.fdb".to_string()),
                    command: None,
                    state: Some("idle".to_string()),
                    duration_ms: None,
                    query: None,
                    is_current: false,
                },
                ServerSession {
                    id: "11".to_string(),
                    user: "APP".to_string(),
                    host: None,
                    database: Some("/firebird/data/app.fdb".to_string()),
                    command: None,
                    state: Some("idle".to_string()),
                    duration_ms: None,
                    query: None,
                    is_current: false,
                },
                ServerSession {
                    id: "12".to_string(),
                    user: "REPORTER".to_string(),
                    host: Some("10.0.0.9:51111".to_string()),
                    database: Some("/firebird/data/app.fdb".to_string()),
                    command: Some("FETCH".to_string()),
                    state: Some("stalled".to_string()),
                    duration_ms: Some(5000),
                    query: Some("SELECT * FROM LARGE_LOG".to_string()),
                    is_current: false,
                },
                ServerSession {
                    id: "42".to_string(),
                    user: "SYSDBA".to_string(),
                    host: Some("10.0.0.8:51000".to_string()),
                    database: Some("/firebird/data/app.fdb".to_string()),
                    command: Some("EXECUTE".to_string()),
                    state: Some("active".to_string()),
                    duration_ms: Some(2300),
                    query: Some("SELECT * FROM ORDERS".to_string()),
                    is_current: true,
                },
            ]
        );
    }

    #[test]
    fn rpc_rejects_invalid_session_ids_before_connecting() {
        for method in ["cancel_server_session", "terminate_server_session"] {
            for params in [
                json!({ "params": {} }),
                json!({ "params": {}, "session_id": "" }),
                json!({ "params": {}, "session_id": "0" }),
                json!({ "params": {}, "session_id": "abc" }),
            ] {
                let req = json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": method,
                    "params": params
                });
                let resp = handle_line(&req.to_string());
                assert_eq!(
                    resp["error"]["code"], -32602,
                    "expected -32602 for {method} with {params}"
                );
            }
        }
    }

    #[test]
    #[ignore = "requires a live Firebird server; run tests/live-firebird.sh"]
    fn live_server_sessions_list_cancel_and_terminate() {
        let config: Value = serde_json::from_str(
            &std::fs::read_to_string(std::env::var("FIREBIRD_TEST_CONFIG").unwrap()).unwrap(),
        )
        .unwrap();
        let params = crate::models::ConnectionParams::from_value(&config).unwrap();

        // Retain an editor transaction and verify list_server_sessions marks it is_current.
        let begin = handle_line(
            &json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "execute_query",
                "params": { "params": config, "query": "BEGIN READ ONLY", "session_id": "live-cur" }
            })
            .to_string(),
        );
        assert!(begin.get("error").is_none(), "{begin}");
        let cur_row = handle_line(
            &json!({
                "jsonrpc": "2.0",
                "id": 11,
                "method": "execute_query",
                "params": {
                    "params": config,
                    "query": "SELECT CURRENT_CONNECTION FROM RDB$DATABASE",
                    "session_id": "live-cur"
                }
            })
            .to_string(),
        );
        let retained_id = cur_row["result"]["result"]["rows"][0][0]
            .as_i64()
            .unwrap()
            .to_string();

        // Start a heavy query on a separate attachment so we can verify duration_ms and cancel.
        let mut runner = crate::client::Client::connect(params.clone()).unwrap();
        let runner_id = runner
            .query("SELECT CURRENT_CONNECTION FROM RDB$DATABASE", 0, None)
            .unwrap()["rows"][0][0]
            .as_i64()
            .unwrap()
            .to_string();
        let runner_handle = std::thread::spawn(move || {
            let heavy = "WITH RECURSIVE N(I) AS (SELECT 1 FROM RDB$DATABASE UNION ALL SELECT I+1 FROM N WHERE I<1000) SELECT SUM(CAST(A.I AS BIGINT)*B.I*C.I) FROM N A CROSS JOIN N B CROSS JOIN N C";
            let res = runner.query(heavy, 0, None);
            (runner, res)
        });

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut saw_active_with_duration = false;
        while std::time::Instant::now() < deadline {
            let listed = handle_line(
                &json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "list_server_sessions",
                    "params": { "params": config }
                })
                .to_string(),
            );
            assert!(listed.get("error").is_none(), "{listed}");
            let sessions = listed["result"].as_array().unwrap();
            assert!(
                sessions
                    .iter()
                    .any(|s| s["id"] == retained_id && s["is_current"] == json!(true)),
                "expected retained session {retained_id} with is_current=true in {sessions:?}"
            );
            if sessions.iter().any(|s| {
                s["id"] == runner_id
                    && s["state"] == json!("active")
                    && s["duration_ms"].as_u64().is_some()
            }) {
                saw_active_with_duration = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert!(
            saw_active_with_duration,
            "expected active query with numeric duration_ms for {runner_id}"
        );

        let cancelled = handle_line(
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "cancel_server_session",
                "params": { "params": config, "session_id": runner_id }
            })
            .to_string(),
        );
        assert!(cancelled.get("error").is_none(), "{cancelled}");
        let (mut runner, heavy_res) = runner_handle.join().unwrap();
        assert!(
            heavy_res.is_err(),
            "expected cancelled query to return an error"
        );
        // Cancel must leave the attachment usable.
        runner.test_connection().unwrap();

        let terminated = handle_line(
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "terminate_server_session",
                "params": { "params": config, "session_id": runner_id }
            })
            .to_string(),
        );
        assert!(terminated.get("error").is_none(), "{terminated}");

        let missing = handle_line(
            &json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "terminate_server_session",
                "params": { "params": config, "session_id": "999999999" }
            })
            .to_string(),
        );
        assert!(
            missing.get("error").is_some(),
            "expected error for missing session"
        );

        let _ = handle_line(
            &json!({
                "jsonrpc": "2.0",
                "id": 12,
                "method": "release_session",
                "params": { "session_id": "live-cur" }
            })
            .to_string(),
        );
        drop(runner);
    }
}
