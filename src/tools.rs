use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use similar::TextDiff;

use crate::store::{self, Event};
use crate::watchers;

const MAX_TOOL_OUTPUT_CHARS: usize = 8000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProposedFix {
    pub action_type: String,
    pub target: String,
    pub reason: String,
    pub risk_level: String,
}

pub enum ToolOutcome {
    Text(String),
    Proposal(ProposedFix),
}

pub fn tool_definitions() -> Value {
    json!([
        {
            "type": "function",
            "function": {
                "name": "get_recent_events",
                "description": "List recorded system events (file changes, etc.) from the last N minutes, oldest first.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "minutes": { "type": "integer", "description": "How many minutes back to look (e.g. 15, max 60)." }
                    },
                    "required": ["minutes"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "get_file_diff",
                "description": "Show a unified diff between the stored pre-change snapshot of a file and its current content on disk.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Absolute path of the file, exactly as shown in the events." }
                    },
                    "required": ["path"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "check_port",
                "description": "Check which process (PID and name) is using a TCP or UDP port.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "port": { "type": "integer", "description": "Port number (1-65535)." }
                    },
                    "required": ["port"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "propose_fix",
                "description": "Propose one concrete fix for the human to approve. Does NOT execute anything; the user must approve or reject it.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "action_type": { "type": "string", "enum": ["kill_process", "restore_file"] },
                        "target": { "type": "string", "description": "PID for kill_process, or the absolute file path for restore_file." },
                        "reason": { "type": "string", "description": "Short explanation of why this fix resolves the problem." },
                        "risk_level": { "type": "string", "enum": ["LOW", "MEDIUM", "HIGH"] }
                    },
                    "required": ["action_type", "target", "reason", "risk_level"]
                }
            }
        }
    ])
}

fn str_arg(args: &Value, key: &str) -> Result<String, String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| format!("missing required string argument '{key}'"))
}

fn truncate(mut text: String) -> String {
    if text.chars().count() <= MAX_TOOL_OUTPUT_CHARS {
        return text;
    }
    let cut = text
        .char_indices()
        .nth(MAX_TOOL_OUTPUT_CHARS)
        .map(|(i, _)| i)
        .unwrap_or(text.len());
    text.truncate(cut);
    text.push_str("\n...[truncated]");
    text
}

fn summarize_events(events: &[Event], minutes: u32) -> String {
    if events.is_empty() {
        return format!("No events recorded in the last {minutes} minute(s).");
    }
    let mut out = format!("{} event(s) in the last {} minute(s):\n", events.len(), minutes);
    for e in events {
        let snapshot = if e.prev_snapshot.is_some() {
            " [previous snapshot stored]"
        } else {
            ""
        };
        let file = e.file_path.as_deref().unwrap_or("-");
        out.push_str(&format!(
            "#{} [{}] {}: {} (file: {}){}\n",
            e.id, e.timestamp, e.category, e.detail, file, snapshot
        ));
    }
    truncate(out)
}

pub fn execute_tool(name: &str, args: &Value, conn: &Connection) -> Result<ToolOutcome, String> {
    match name {
        "get_recent_events" => {
            let minutes = args
                .get("minutes")
                .and_then(Value::as_u64)
                .unwrap_or(15)
                .clamp(1, store::MAX_EVENT_AGE_MINUTES as u64) as u32;
            let events = store::get_recent_events(conn, minutes).map_err(|e| e.to_string())?;
            Ok(ToolOutcome::Text(summarize_events(&events, minutes)))
        }
        "get_file_diff" => {
            let path = str_arg(args, "path")?;
            let current = std::fs::read_to_string(&path).ok();
            let new = current.as_deref().unwrap_or("");
            // Prefer the latest known content when it differs from disk (covers unrecorded edits);
            // otherwise fall back to the most recent pre-change snapshot that differs from disk.
            let stored = store::get_stored_snapshot(conn, &path).map_err(|e| e.to_string())?;
            let has_stored = stored.is_some();
            let old = match stored.filter(|snapshot| snapshot != new) {
                Some(snapshot) => Some(snapshot),
                None => store::get_latest_file_snapshot_differing_from(conn, &path, new)
                    .map_err(|e| e.to_string())?,
            };
            let Some(old) = old else {
                let has_snapshot = has_stored
                    || store::get_latest_file_snapshot(conn, &path)
                        .map_err(|e| e.to_string())?
                        .is_some();
                if has_snapshot {
                    return Ok(ToolOutcome::Text(format!(
                        "No differences for {path}: current content matches the latest stored snapshot."
                    )));
                }
                return Ok(ToolOutcome::Text(format!(
                    "No stored snapshot for {path}. It was not modified during recording, or no previous small text content was captured."
                )));
            };
            let diff = TextDiff::configure()
                .diff_lines(old.as_str(), new)
                .unified_diff()
                .context_radius(3)
                .header("stored snapshot (before)", "current on disk")
                .to_string();
            let note = if current.is_none() {
                " (file is currently missing or unreadable)"
            } else {
                ""
            };
            Ok(ToolOutcome::Text(truncate(format!(
                "Diff for {path}{note}:\n{diff}"
            ))))
        }
        "check_port" => {
            let port = args
                .get("port")
                .and_then(Value::as_u64)
                .filter(|p| (1..=65535).contains(p))
                .ok_or("missing or invalid 'port' (1-65535)")? as u16;
            let owners = watchers::check_port_owner(port)?;
            if owners.is_empty() {
                return Ok(ToolOutcome::Text(format!("Port {port} is not in use.")));
            }
            let mut out = format!("Port {port} is in use:\n");
            for o in owners {
                out.push_str(&format!("- {} pid={} name={}\n", o.protocol, o.pid, o.name));
            }
            Ok(ToolOutcome::Text(out))
        }
        "propose_fix" => {
            let action_type = str_arg(args, "action_type")?;
            let target = str_arg(args, "target")?;
            let reason = str_arg(args, "reason")?;
            let risk_level = str_arg(args, "risk_level")?;

            if !matches!(action_type.as_str(), "kill_process" | "restore_file") {
                return Err("action_type must be 'kill_process' or 'restore_file'".into());
            }
            if !matches!(risk_level.as_str(), "LOW" | "MEDIUM" | "HIGH") {
                return Err("risk_level must be LOW, MEDIUM or HIGH".into());
            }
            if action_type == "kill_process" && target.parse::<u32>().is_err() {
                return Err("for kill_process, target must be a numeric PID".into());
            }
            Ok(ToolOutcome::Proposal(ProposedFix {
                action_type,
                target,
                reason,
                risk_level,
            }))
        }
        other => Err(format!("unknown tool: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        store::init(&conn).unwrap();
        conn
    }

    #[test]
    fn propose_fix_returns_proposal_and_validates() {
        let conn = mem();
        let ok = json!({"action_type": "kill_process", "target": "4321", "reason": "port clash", "risk_level": "LOW"});
        match execute_tool("propose_fix", &ok, &conn).unwrap() {
            ToolOutcome::Proposal(p) => {
                assert_eq!(p.action_type, "kill_process");
                assert_eq!(p.target, "4321");
            }
            _ => panic!("expected a proposal"),
        }
        let bad = json!({"action_type": "rm_rf", "target": "/", "reason": "x", "risk_level": "LOW"});
        assert!(execute_tool("propose_fix", &bad, &conn).is_err());
        let bad_pid = json!({"action_type": "kill_process", "target": "node.exe", "reason": "x", "risk_level": "LOW"});
        assert!(execute_tool("propose_fix", &bad_pid, &conn).is_err());
    }

    fn temp_file(tag: &str, content: &str) -> (std::path::PathBuf, String) {
        let path = std::env::temp_dir().join(format!(
            "blackbox_diff_{tag}_{}.txt",
            std::process::id()
        ));
        std::fs::write(&path, content).unwrap();
        let path_str = path.to_string_lossy().into_owned();
        (path, path_str)
    }

    #[test]
    fn get_file_diff_skips_snapshots_equal_to_current_content() {
        let conn = mem();
        let (path, path_str) = temp_file("equal", "new");
        store::upsert_snapshot(&conn, &path_str, "new").unwrap();
        store::insert_event(&conn, "file", "modified a", Some(&path_str), Some("old")).unwrap();
        store::insert_event(&conn, "file", "modified a", Some(&path_str), Some("new")).unwrap();

        match execute_tool("get_file_diff", &json!({"path": path_str}), &conn).unwrap() {
            ToolOutcome::Text(t) => {
                assert!(t.contains("-old"), "{t}");
                assert!(t.contains("+new"), "{t}");
            }
            _ => panic!("expected text"),
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn get_file_diff_uses_stored_baseline_when_it_differs_from_disk() {
        let conn = mem();
        let (path, path_str) = temp_file("baseline", "current");
        store::upsert_snapshot(&conn, &path_str, "baseline").unwrap();

        match execute_tool("get_file_diff", &json!({"path": path_str}), &conn).unwrap() {
            ToolOutcome::Text(t) => {
                assert!(t.contains("-baseline"), "{t}");
                assert!(t.contains("+current"), "{t}");
            }
            _ => panic!("expected text"),
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn get_file_diff_reports_no_differences_when_snapshot_matches_disk() {
        let conn = mem();
        let (path, path_str) = temp_file("same", "same");
        store::upsert_snapshot(&conn, &path_str, "same").unwrap();

        match execute_tool("get_file_diff", &json!({"path": path_str}), &conn).unwrap() {
            ToolOutcome::Text(t) => assert!(t.contains("No differences"), "{t}"),
            _ => panic!("expected text"),
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn get_recent_events_tool_lists_events() {
        let conn = mem();
        store::insert_event(&conn, "file", "modified C:/a.txt", Some("C:/a.txt"), Some("old")).unwrap();
        let out = execute_tool("get_recent_events", &json!({"minutes": 10}), &conn).unwrap();
        match out {
            ToolOutcome::Text(t) => {
                assert!(t.contains("modified C:/a.txt"));
                assert!(t.contains("snapshot stored"));
            }
            _ => panic!("expected text"),
        }
    }
}
