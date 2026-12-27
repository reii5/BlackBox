use std::env;

use colored::Colorize;
use rusqlite::Connection;
use serde_json::{json, Value};

use crate::tools::{self, ProposedFix, ToolOutcome};

const MAX_ROUNDS: usize = 10;
const DEFAULT_API_URL: &str = "https://openrouter.ai/api/v1/chat/completions";
const DEFAULT_MODEL: &str = "openai/gpt-4o-mini";

#[derive(Clone)]
pub struct AgentSettings {
    pub api_key: String,
    pub api_url: String,
    pub model: String,
}

fn pick(provided: Option<&str>, env_key: &str, default: &str) -> String {
    provided
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| env::var(env_key).ok().filter(|s| !s.trim().is_empty()))
        .unwrap_or_else(|| default.to_string())
}

impl AgentSettings {
    // Priority: provided (GUI Settings) -> environment (includes .env) -> built-in default.
    pub fn from_parts(
        api_key: Option<&str>,
        api_url: Option<&str>,
        model: Option<&str>,
    ) -> Result<Self, String> {
        let api_key = pick(api_key, "API_KEY", "");
        if api_key.is_empty() {
            return Err(
                "API_KEY is not set. Open Settings, or copy .env.example to .env and fill it in."
                    .to_string(),
            );
        }
        Ok(Self {
            api_key,
            api_url: pick(api_url, "API_URL", DEFAULT_API_URL),
            model: pick(model, "MODEL", DEFAULT_MODEL),
        })
    }

    pub fn from_env() -> Result<Self, String> {
        Self::from_parts(None, None, None)
    }
}

const SYSTEM_PROMPT: &str = "You are Blackbox, a lightweight AI flight recorder and time-travel debugger for Windows. \
You receive a complaint from the user and have access to events recorded locally on this machine shortly before the issue. \
Work like an investigator: first call get_recent_events to read the timeline, inspect suspicious files with get_file_diff and suspicious ports with check_port, then explain the root cause in 2-4 short sentences in chronological order. \
If a concrete repair is warranted, finish by calling propose_fix exactly once with the single best fix. \
propose_fix only requests human approval; it never executes anything, so never claim a fix has been applied. \
If no fix is justified, say so instead. Keep prose short and factual.

If you recommend a fix (killing a process or restoring a file), you MUST call the propose_fix tool instead of asking for approval in plain text. Never ask the user to approve a fix in your message without calling propose_fix.";

pub enum AgentTrace {
    Assistant(String),
    ToolCall { name: String, args: String },
}

fn print_assistant(text: &str) {
    let text = text.trim();
    if !text.is_empty() {
        println!("{}\n{}\n", "Blackbox:".cyan().bold(), text);
    }
}

fn print_trace(event: AgentTrace) {
    match event {
        AgentTrace::Assistant(text) => print_assistant(&text),
        AgentTrace::ToolCall { name, args } => {
            println!("{} {}({})", "[tool]".dimmed(), name, args)
        }
    }
}

pub async fn diagnose(complaint: &str, conn: &Connection) -> Result<Vec<ProposedFix>, String> {
    let settings = AgentSettings::from_env()?;
    diagnose_with_settings(complaint, conn, &settings, print_trace).await
}

pub async fn diagnose_with_settings(
    complaint: &str,
    conn: &Connection,
    settings: &AgentSettings,
    mut on_trace: impl FnMut(AgentTrace),
) -> Result<Vec<ProposedFix>, String> {
    let client = reqwest::Client::new();
    let cwd = env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let user_prompt = format!(
        "Complaint: {complaint}\nCurrent local time: {}\nWorking directory: {cwd}",
        chrono::Local::now().to_rfc3339()
    );
    let mut messages: Vec<Value> = vec![
        json!({"role": "system", "content": SYSTEM_PROMPT}),
        json!({"role": "user", "content": user_prompt}),
    ];
    let mut proposals: Vec<ProposedFix> = Vec::new();

    for _ in 0..MAX_ROUNDS {
        let body = json!({
            "model": settings.model,
            "messages": &messages,
            "tools": tools::tool_definitions(),
            "tool_choice": "auto",
            "temperature": 0.2
        });
        let resp = client
            .post(&settings.api_url)
            .bearer_auth(&settings.api_key)
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("LLM request failed: {e}"))?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            let snippet: String = text.chars().take(500).collect();
            return Err(format!("LLM API returned {status}: {snippet}"));
        }
        let data: Value = resp
            .json()
            .await
            .map_err(|e| format!("invalid JSON from LLM: {e}"))?;
        let message = data["choices"][0]["message"].clone();
        if !message.is_object() {
            let snippet: String = data.to_string().chars().take(500).collect();
            return Err(format!("unexpected LLM response: {snippet}"));
        }

        if let Some(content) = message.get("content").and_then(Value::as_str) {
            on_trace(AgentTrace::Assistant(content.to_string()));
        }

        let tool_calls = message
            .get("tool_calls")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        messages.push(message);
        if tool_calls.is_empty() {
            break;
        }

        for call in tool_calls {
            let id = call["id"].as_str().unwrap_or("call_0").to_string();
            let name = call["function"]["name"].as_str().unwrap_or("");
            let raw_args = match &call["function"]["arguments"] {
                Value::String(s) => s.clone(),
                Value::Null => "{}".to_string(),
                other => other.to_string(),
            };
            let args: Value = serde_json::from_str(&raw_args).unwrap_or_else(|_| json!({}));

            on_trace(AgentTrace::ToolCall {
                name: name.to_string(),
                args: raw_args.clone(),
            });

            let (content, proposal) = match tools::execute_tool(name, &args, conn) {
                Ok(ToolOutcome::Text(text)) => (text, None),
                Ok(ToolOutcome::Proposal(p)) => (
                    format!(
                        "Fix queued for human approval: action={} target={} risk={}. It has NOT been executed; wait for the human decision.",
                        p.action_type, p.target, p.risk_level
                    ),
                    Some(p),
                ),
                Err(e) => (format!("Tool error: {e}"), None),
            };
            if let Some(p) = proposal {
                let duplicate = proposals
                    .iter()
                    .any(|q| q.action_type == p.action_type && q.target == p.target);
                if !duplicate {
                    proposals.push(p);
                }
            }
            messages.push(json!({
                "role": "tool",
                "tool_call_id": id,
                "content": content
            }));
        }
    }

    Ok(proposals)
}
