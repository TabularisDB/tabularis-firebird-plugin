//! Entry point: read JSON-RPC lines from stdin, dispatch, write responses.

use std::io::{self, BufRead, Write};
use std::{
    collections::HashMap,
    sync::{mpsc, Arc, Mutex},
};

mod client;
mod control;
mod error;
mod handlers;
mod limits;
mod models;
mod rpc;
mod sessions;
mod utils;

#[cfg(test)]
#[allow(dead_code)] // These structs validate deserialization, rather than consume fields.
mod host_contract_tests;

#[cfg(test)]
mod failure_tests;

fn main() {
    let active = Arc::new(Mutex::new(HashMap::<String, Arc<control::Control>>::new()));
    let (sender, worker) = spawn_worker(active.clone());
    // Dedicated worker for server-session monitoring so listing/cancelling/terminating
    // never queues behind a long-running query on the primary worker.
    let (session_sender, session_worker) = spawn_worker(active.clone());
    for line in io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let parsed = serde_json::from_str::<serde_json::Value>(&line);
        let mut is_server_session_rpc = false;
        if let Ok(request) = &parsed {
            let method = request.get("method").and_then(|v| v.as_str());
            if method == Some("cancel") {
                if let Some(id) = request.get("params").and_then(|p| p.get("id")) {
                    if let Some(control) = active.lock().unwrap().get(&id.to_string()) {
                        control.cancel();
                    }
                }
                continue;
            }
            if request.is_object() && request.get("id").is_none() {
                continue;
            }
            is_server_session_rpc = matches!(
                method,
                Some("list_server_sessions" | "cancel_server_session" | "terminate_server_session")
            );
        }
        let key = parsed
            .as_ref()
            .ok()
            .and_then(|r| r.get("id"))
            .map(|id| id.to_string());
        let control = Arc::new(control::Control::default());
        if let Some(key) = &key {
            let mut requests = active.lock().unwrap();
            if requests.contains_key(key) {
                write_response(&rpc::error_response(
                    parsed.as_ref().unwrap()["id"].clone(),
                    -32600,
                    "Request id is already in use",
                ));
                continue;
            }
            requests.insert(key.clone(), control.clone());
        }
        let target_sender = if is_server_session_rpc {
            &session_sender
        } else {
            &sender
        };
        if let Err(error) = target_sender.try_send((line, key, control)) {
            let (mpsc::TrySendError::Full((line, key, _))
            | mpsc::TrySendError::Disconnected((line, key, _))) = error;
            if let Some(key) = key {
                active.lock().unwrap().remove(&key);
            }
            let id = serde_json::from_str::<serde_json::Value>(&line)
                .ok()
                .and_then(|r| r.get("id").cloned())
                .unwrap_or_default();
            write_response(&rpc::error_response(
                id,
                -32000,
                "Plugin request queue is full",
            ));
        }
    }
    drop(sender);
    drop(session_sender);
    let _ = worker.join();
    let _ = session_worker.join();
}

type RpcJob = (String, Option<String>, Arc<control::Control>);

fn spawn_worker(
    worker_active: Arc<Mutex<HashMap<String, Arc<control::Control>>>>,
) -> (mpsc::SyncSender<RpcJob>, std::thread::JoinHandle<()>) {
    let (sender, receiver) = mpsc::sync_channel::<RpcJob>(32);
    let worker = std::thread::spawn(move || {
        for (line, key, control) in receiver {
            let response = control::run(control.clone(), || match control.check() {
                Ok(()) => rpc::handle_line(&line),
                Err(error) => rpc::error_response(
                    serde_json::from_str::<serde_json::Value>(&line).unwrap()["id"].clone(),
                    error.code,
                    &error.message,
                ),
            });
            if let Some(key) = key {
                worker_active.lock().unwrap().remove(&key);
            }
            write_response(&response);
        }
    });
    (sender, worker)
}

fn write_response(response: &serde_json::Value) {
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let _ = writeln!(out, "{response}");
    let _ = out.flush();
}
