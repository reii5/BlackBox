mod agent;
mod gui;
mod store;
mod tools;
mod watchers;

use std::env;
use std::path::PathBuf;
use std::process;

use colored::Colorize;
use dialoguer::{theme::ColorfulTheme, Select};
use rusqlite::Connection;
use sysinfo::{Pid, System};

use crate::tools::ProposedFix;

#[tokio::main]
async fn main() {
    dotenvy::dotenv().ok();
    if let Err(e) = run().await {
        eprintln!("{} {e}", "error:".red().bold());
        process::exit(1);
    }
}

async fn run() -> Result<(), String> {
    let args: Vec<String> = env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None => gui::run_gui()?,
        Some("watch") => {
            let folder = args
                .get(1)
                .ok_or("usage: blackbox watch <folder>")?;
            let path = PathBuf::from(folder);
            if !path.is_dir() {
                return Err(format!("not a directory: {folder}"));
            }
            watchers::watch_directory(&path)
                .await
                .map_err(|e| e.to_string())?;
        }
        Some("diagnose") => {
            if args.len() < 2 {
                return Err("usage: blackbox diagnose \"<complaint/error>\"".to_string());
            }
            let complaint = args[1..].join(" ");
            let conn = store::open_db().map_err(|e| e.to_string())?;
            let recorded = store::get_recent_events(&conn, 60)
                .map_err(|e| e.to_string())?
                .len();
            println!(
                "{} {} event(s) recorded in the last 60 min (blackbox.db)",
                "[blackbox]".cyan().bold(),
                recorded
            );
            println!("{} asking AI agent to investigate...", "[blackbox]".cyan().bold());

            let fixes = agent::diagnose(&complaint, &conn).await?;
            if fixes.is_empty() {
                println!("{} no fix proposed.", "[blackbox]".cyan().bold());
                return Ok(());
            }
            for fix in fixes {
                if confirm(&fix)? {
                    apply_fix(&fix, &conn)?;
                } else {
                    println!("{} rejected.", "[blackbox]".yellow().bold());
                }
            }
        }
        Some("gui") => gui::run_gui()?,
        _ => print_help(),
    }
    Ok(())
}

fn print_help() {
    println!("{} - lightweight AI flight recorder & time-travel debugger", "blackbox".bold());
    println!();
    println!("USAGE:");
    println!("  blackbox                         open the native desktop dashboard (same as gui)");
    println!("  blackbox watch <folder>          record file events from <folder> into blackbox.db");
    println!("  blackbox diagnose \"<complaint>\"  let the AI agent analyze recent events and propose a fix");
    println!("  blackbox gui                     open the native desktop dashboard");
    println!();
    println!("GUI settings are stored in %APPDATA%\\Blackbox\\config.json (API_KEY, API_URL, MODEL).");
    println!("CLI env (.env): API_KEY, API_URL, MODEL");
}

fn confirm(fix: &ProposedFix) -> Result<bool, String> {
    let risk = match fix.risk_level.as_str() {
        "LOW" => fix.risk_level.green().bold(),
        "MEDIUM" => fix.risk_level.yellow().bold(),
        _ => fix.risk_level.red().bold(),
    };
    println!();
    println!("{}", "+-- PROPOSED FIX -----------------------------".bright_magenta().bold());
    println!("| action : {}", fix.action_type.bold());
    println!("| target : {}", fix.target.bold());
    println!("| risk   : {risk}");
    println!("| reason : {}", fix.reason);
    println!("{}", "+---------------------------------------------".bright_magenta().bold());

    let choice = Select::with_theme(&ColorfulTheme::default())
        .with_prompt("Execute this fix?")
        .items(&["[A]pprove", "[R]eject"])
        .default(1)
        .interact()
        .map_err(|e| e.to_string())?;
    Ok(choice == 0)
}

fn apply_fix(fix: &ProposedFix, conn: &Connection) -> Result<(), String> {
    let message = execute_fix(fix, conn)?;
    println!("{} {}", "[ok]".green().bold(), message);
    Ok(())
}

pub(crate) fn execute_fix(fix: &ProposedFix, conn: &Connection) -> Result<String, String> {
    match fix.action_type.as_str() {
        "kill_process" => {
            let pid: u32 = fix
                .target
                .trim()
                .parse()
                .map_err(|_| format!("invalid PID in target: {}", fix.target))?;
            let system = System::new_all().map_err(|e| format!("sysinfo: {e}"))?;
            let process = system
                .process(Pid::from_u32(pid))
                .ok_or_else(|| format!("process with PID {pid} not found"))?;
            let name = process.name().to_string_lossy().into_owned();
            if process.kill() {
                Ok(format!("killed {} (PID {pid})", name))
            } else {
                Err(format!(
                    "failed to kill {name} (PID {pid}); try running from an elevated terminal"
                ))
            }
        }
        "restore_file" => {
            let snapshot = store::get_latest_file_snapshot(conn, &fix.target)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("no stored snapshot to restore for {}", fix.target))?;
            std::fs::write(&fix.target, snapshot)
                .map_err(|e| format!("failed to write {}: {e}", fix.target))?;
            Ok(format!("restored {}", fix.target))
        }
        other => Err(format!("unsupported action_type: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fix(action_type: &str, target: &str) -> ProposedFix {
        ProposedFix {
            action_type: action_type.to_string(),
            target: target.to_string(),
            reason: "test".to_string(),
            risk_level: "LOW".to_string(),
        }
    }

    #[test]
    fn restore_file_writes_latest_snapshot() {
        let conn = Connection::open_in_memory().unwrap();
        store::init(&conn).unwrap();
        let path = std::env::temp_dir().join(format!("blackbox_restore_{}.txt", process::id()));
        let path_str = path.to_string_lossy().into_owned();
        std::fs::write(&path, "broken").unwrap();
        store::insert_event(&conn, "file", "modified", Some(&path_str), Some("good")).unwrap();

        apply_fix(&fix("restore_file", &path_str), &conn).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "good");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn kill_process_terminates_a_child() {
        let mut child = process::Command::new("ping")
            .args(["-n", "30", "127.0.0.1"])
            .stdout(process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id().to_string();
        let conn = Connection::open_in_memory().unwrap();
        store::init(&conn).unwrap();

        apply_fix(&fix("kill_process", &pid), &conn).unwrap();
        let status = child.wait().unwrap();
        assert!(!status.success());
    }
}
