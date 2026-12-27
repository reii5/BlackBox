use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use colored::Colorize;
use netstat2::{AddressFamilyFlags, ProtocolFlags, ProtocolSocketInfo};
use notify::{EventKind, RecursiveMode, Watcher};
use rusqlite::Connection;
use sysinfo::{Pid, System};
use tokio::sync::mpsc;

use crate::store;

const MAX_SNAPSHOT_BYTES: u64 = 1024 * 1024;
const IGNORED_DIRS: [&str; 3] = [".git", "target", "node_modules"];
const IGNORED_FILES: [&str; 3] = ["blackbox.db", "blackbox.db-wal", "blackbox.db-shm"];
const STOP_POLL: Duration = Duration::from_millis(150);
const DEBOUNCE_WINDOW: Duration = Duration::from_millis(500);

pub struct PortOwner {
    pub pid: u32,
    pub name: String,
    pub protocol: String,
}

fn is_ignored(path: &Path) -> bool {
    let in_ignored_dir = path.components().any(|c| {
        c.as_os_str()
            .to_str()
            .is_some_and(|s| IGNORED_DIRS.contains(&s))
    });
    // Never record our own database writes, otherwise watching cwd is a feedback loop.
    let is_db = path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| IGNORED_FILES.contains(&n));
    in_ignored_dir || is_db
}

// canonicalize() yields \\?\C:\... on Windows; store clean paths so tools and the LLM see normal paths.
fn clean_path(path: &Path) -> String {
    let s = path.to_string_lossy();
    s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
}

fn read_snapshot(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_SNAPSHOT_BYTES {
        return None;
    }
    fs::read_to_string(path).ok()
}

// Snapshot existing files up front so the first edit has a "before" content to diff against.
fn seed_snapshots(root: &Path, conn: &Connection) -> Result<(), String> {
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if is_ignored(&path) {
                continue;
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                stack.push(path);
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            let Some(content) = read_snapshot(&path) else {
                continue;
            };
            store::upsert_snapshot(&tx, &clean_path(&path), &content)
                .map_err(|e| e.to_string())?;
        }
    }
    tx.commit().map_err(|e| e.to_string())
}

// Returns true when this modified event falls inside the debounce window of the previous one.
fn is_duplicate_modified(
    last_modified: &mut HashMap<PathBuf, Instant>,
    path: &Path,
    now: Instant,
) -> bool {
    if let Some(last) = last_modified.get(path) {
        if now.duration_since(*last) < DEBOUNCE_WINDOW {
            return true;
        }
    }
    last_modified.insert(path.to_path_buf(), now);
    false
}

pub async fn watch_directory(root: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let conn = store::open_db()?;
    watch_directory_until(root, &conn, None).await
}

pub async fn watch_directory_until(
    root: &Path,
    conn: &Connection,
    stop: Option<&AtomicBool>,
) -> Result<(), Box<dyn std::error::Error>> {
    let root = fs::canonicalize(root)?;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        let _ = tx.send(res);
    })?;
    watcher.watch(&root, RecursiveMode::Recursive)?;
    if let Err(e) = seed_snapshots(&root, conn) {
        eprintln!(
            "{} failed to seed baseline snapshots: {e}",
            "[blackbox]".yellow()
        );
    }

    println!(
        "{} watching {} (events auto-pruned after {} min, Ctrl+C to stop)",
        "[blackbox]".cyan().bold(),
        clean_path(&root).bold(),
        store::MAX_EVENT_AGE_MINUTES
    );

    let mut last_modified: HashMap<PathBuf, Instant> = HashMap::new();

    loop {
        if stop.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
            break;
        }
        let res = match tokio::time::timeout(STOP_POLL, rx.recv()).await {
            Ok(Some(res)) => res,
            Ok(None) => break,
            Err(_) => continue,
        };
        let event = match res {
            Ok(e) => e,
            Err(e) => {
                eprintln!("{} {e}", "watch error:".yellow());
                continue;
            }
        };
        for path in event.paths {
            if is_ignored(&path) {
                continue;
            }
            let action = match event.kind {
                EventKind::Create(_) => "created",
                EventKind::Modify(_) => "modified",
                EventKind::Remove(_) => "removed",
                _ => continue,
            };
            if action != "removed" && !path.is_file() {
                continue;
            }
            let path_str = clean_path(&path);

            // Editors fire several modified events per save; keep only the first in each window,
            // but still advance the stored snapshot so the next real edit diffs from the latest content.
            if action == "modified"
                && is_duplicate_modified(&mut last_modified, &path, Instant::now())
            {
                if let Some(content) = read_snapshot(&path) {
                    if let Err(e) = store::upsert_snapshot(conn, &path_str, &content) {
                        eprintln!(
                            "{} failed to update snapshot: {e}",
                            "[blackbox]".yellow()
                        );
                    }
                }
                continue;
            }

            let current = if action == "removed" {
                None
            } else {
                read_snapshot(&path)
            };
            let prev = if action == "created" {
                None
            } else {
                match store::get_stored_snapshot(conn, &path_str) {
                    Ok(snapshot) => snapshot,
                    Err(e) => {
                        eprintln!(
                            "{} failed to read snapshot: {e}",
                            "[blackbox]".yellow()
                        );
                        None
                    }
                }
            };
            match &current {
                Some(content) => {
                    if let Err(e) = store::upsert_snapshot(conn, &path_str, content) {
                        eprintln!(
                            "{} failed to update snapshot: {e}",
                            "[blackbox]".yellow()
                        );
                    }
                }
                None => {
                    if let Err(e) = store::delete_snapshot(conn, &path_str) {
                        eprintln!(
                            "{} failed to delete snapshot: {e}",
                            "[blackbox]".yellow()
                        );
                    }
                }
            }
            if action == "removed" {
                last_modified.remove(&path);
            }

            let detail = format!("{action} {path_str}");
            if let Err(e) =
                store::insert_event(conn, "file", &detail, Some(&path_str), prev.as_deref())
            {
                eprintln!("{} failed to store event: {e}", "[blackbox]".yellow());
            }

            let label = match action {
                "created" => action.green(),
                "removed" => action.red(),
                _ => action.yellow(),
            };
            println!("{} {} {}", "[event]".dimmed(), label.bold(), path_str);
        }
    }
    Ok(())
}

pub fn check_port_owner(port: u16) -> Result<Vec<PortOwner>, String> {
    let sockets = netstat2::get_sockets_info(
        AddressFamilyFlags::IPV4 | AddressFamilyFlags::IPV6,
        ProtocolFlags::TCP | ProtocolFlags::UDP,
    )
    .map_err(|e| format!("failed to read socket table: {e}"))?;

    let mut owners: Vec<PortOwner> = Vec::new();
    let mut system: Option<System> = None;

    for socket in sockets {
        let (local_port, protocol) = match &socket.protocol_socket_info {
            ProtocolSocketInfo::Tcp(tcp) => (tcp.local_port, "TCP"),
            ProtocolSocketInfo::Udp(udp) => (udp.local_port, "UDP"),
        };
        if local_port != port {
            continue;
        }
        if socket.associated_pids.is_empty() {
            if !owners.iter().any(|o| o.pid == 0) {
                owners.push(PortOwner {
                    pid: 0,
                    name: "unknown".to_string(),
                    protocol: protocol.to_string(),
                });
            }
            continue;
        }
        for &pid in &socket.associated_pids {
            if owners.iter().any(|o| o.pid == pid) {
                continue;
            }
            if system.is_none() {
                system = Some(System::new_all().map_err(|e| format!("sysinfo: {e}"))?);
            }
            let name = system
                .as_ref()
                .and_then(|s| s.process(Pid::from_u32(pid)))
                .map(|p| p.name().to_string_lossy().into_owned())
                .unwrap_or_else(|| "unknown".to_string());
            owners.push(PortOwner {
                pid,
                name,
                protocol: protocol.to_string(),
            });
        }
    }
    Ok(owners)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_owner_of_listening_port() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let owners = check_port_owner(port).unwrap();
        assert!(
            owners.iter().any(|o| o.pid == std::process::id()),
            "owners for port {port}: {:?}",
            owners.iter().map(|o| (o.pid, &o.name)).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn watch_stops_when_flag_is_set() {
        let dir = std::env::temp_dir().join(format!("blackbox_watch_stop_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let conn = Connection::open_in_memory().unwrap();
        store::init(&conn).unwrap();
        let stop = AtomicBool::new(false);

        let watch = watch_directory_until(&dir, &conn, Some(&stop));
        tokio::pin!(watch);
        let result = tokio::select! {
            r = &mut watch => r,
            _ = tokio::time::sleep(Duration::from_millis(400)) => {
                stop.store(true, Ordering::SeqCst);
                (&mut watch).await
            }
        };
        assert!(result.is_ok(), "watch returned: {:?}", result.err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn duplicate_modified_events_are_debounced_per_path() {
        let mut last = HashMap::new();
        let a = Path::new("C:/proj/a.txt");
        let b = Path::new("C:/proj/b.txt");
        let t0 = Instant::now();
        assert!(!is_duplicate_modified(&mut last, a, t0));
        assert!(is_duplicate_modified(&mut last, a, t0 + Duration::from_millis(100)));
        assert!(is_duplicate_modified(&mut last, a, t0 + Duration::from_millis(400)));
        assert!(!is_duplicate_modified(&mut last, a, t0 + Duration::from_millis(700)));
        assert!(!is_duplicate_modified(&mut last, b, t0 + Duration::from_millis(100)));
    }

    #[test]
    fn seed_snapshots_stores_existing_files_and_skips_ignored_dirs() {
        let dir = std::env::temp_dir().join(format!("blackbox_watch_seed_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::create_dir_all(dir.join("target")).unwrap();
        fs::create_dir_all(dir.join("node_modules")).unwrap();
        fs::create_dir_all(dir.join(".git")).unwrap();
        fs::write(dir.join("a.txt"), "hello").unwrap();
        fs::write(dir.join("src/b.txt"), "world").unwrap();
        fs::write(dir.join("target/c.txt"), "skip").unwrap();
        fs::write(dir.join("node_modules/d.txt"), "skip").unwrap();
        fs::write(dir.join(".git/e.txt"), "skip").unwrap();
        let conn = Connection::open_in_memory().unwrap();
        store::init(&conn).unwrap();

        seed_snapshots(&dir, &conn).unwrap();

        let get = |rel: &str| {
            let full = rel.split('/').fold(dir.clone(), |p, part| p.join(part));
            store::get_stored_snapshot(&conn, &clean_path(&full)).unwrap()
        };
        assert_eq!(get("a.txt").as_deref(), Some("hello"));
        assert_eq!(get("src/b.txt").as_deref(), Some("world"));
        assert_eq!(get("target/c.txt"), None);
        assert_eq!(get("node_modules/d.txt"), None);
        assert_eq!(get(".git/e.txt"), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn watch_records_one_event_per_save_burst_with_baseline_snapshot() {
        let dir = std::env::temp_dir().join(format!("blackbox_watch_burst_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.txt");
        fs::write(&file, "v1").unwrap();
        let file_str = clean_path(&file);
        let conn = Connection::open_in_memory().unwrap();
        store::init(&conn).unwrap();
        let stop = AtomicBool::new(false);

        let watch = watch_directory_until(&dir, &conn, Some(&stop));
        tokio::pin!(watch);

        let mut seeded = false;
        for _ in 0..30 {
            tokio::select! {
                r = &mut watch => panic!("watcher exited early: {:?}", r.err()),
                _ = tokio::time::sleep(Duration::from_millis(100)) => {}
            }
            if store::get_stored_snapshot(&conn, &file_str).unwrap().as_deref() == Some("v1") {
                seeded = true;
                break;
            }
        }
        assert!(seeded, "baseline snapshot was not seeded");

        fs::write(&file, "v2").unwrap();
        fs::write(&file, "v3").unwrap();

        for _ in 0..50 {
            tokio::select! {
                r = &mut watch => panic!("watcher exited early: {:?}", r.err()),
                _ = tokio::time::sleep(Duration::from_millis(100)) => {}
            }
            let count = store::get_recent_events(&conn, 60)
                .unwrap()
                .iter()
                .filter(|e| e.detail.starts_with("modified"))
                .count();
            if count > 0 {
                break;
            }
        }
        // Let any trailing duplicate events of the burst arrive.
        tokio::select! {
            r = &mut watch => panic!("watcher exited early: {:?}", r.err()),
            _ = tokio::time::sleep(Duration::from_millis(700)) => {}
        }
        stop.store(true, Ordering::SeqCst);
        let result = tokio::select! {
            r = &mut watch => r,
            _ = tokio::time::sleep(Duration::from_millis(2000)) => {
                stop.store(true, Ordering::SeqCst);
                (&mut watch).await
            }
        };
        assert!(result.is_ok(), "watch returned: {:?}", result.err());

        let events = store::get_recent_events(&conn, 60).unwrap();
        let modified: Vec<_> = events
            .iter()
            .filter(|e| e.detail.starts_with("modified"))
            .collect();
        assert_eq!(
            modified.len(),
            1,
            "expected one coalesced event, got {:?}",
            modified.iter().map(|e| &e.detail).collect::<Vec<_>>()
        );
        assert_eq!(modified[0].prev_snapshot.as_deref(), Some("v1"));
        assert_eq!(
            store::get_stored_snapshot(&conn, &file_str).unwrap().as_deref(),
            Some("v3")
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
