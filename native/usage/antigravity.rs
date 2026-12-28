use super::{Counts, Event, Provider, check, is_link, timestamp};
use serde_json::Value;
use std::{
    env, fs, io,
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicBool},
};
use uuid::Uuid;

pub fn roots(home: &Path) -> [PathBuf; 2] {
    let gemini = env::var_os("GEMINI_HOME")
        .filter(|path| !path.is_empty())
        .map_or_else(|| home.join(".gemini"), PathBuf::from);
    ["antigravity-cli", "antigravity"].map(|app| gemini.join(app).join("brain"))
}

fn exists(path: &Path, kind: impl FnOnce(&fs::Metadata) -> bool) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(!is_link(&meta) && kind(&meta)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

pub(super) fn files(session: &Path, cancel: &AtomicBool) -> io::Result<Vec<PathBuf>> {
    let generated = session.join(".system_generated");
    let logs = generated.join("logs");
    for dir in [session, &generated, &logs] {
        if !exists(dir, fs::Metadata::is_dir)? {
            return Ok(Vec::new());
        }
    }

    // Flat and chunked exports, including the "full" form, can repeat the same steps.
    let chunks = logs.join("chunks");
    let has_chunks = exists(&chunks, fs::Metadata::is_dir)?;
    let nonempty_file = |meta: &fs::Metadata| meta.is_file() && meta.len() > 0;
    for name in ["transcript", "transcript_full"] {
        let flat = logs.join(name).with_extension("jsonl");
        if exists(&flat, nonempty_file)? {
            return Ok(vec![flat]);
        }
        let chunk_dir = chunks.join(name);
        if !has_chunks || !exists(&chunk_dir, fs::Metadata::is_dir)? {
            continue;
        }
        let mut parts = Vec::new();
        for part in fs::read_dir(chunk_dir)? {
            check(cancel)?;
            let path = part?.path();
            if path.extension().is_some_and(|ext| ext == "jsonl")
                && let Some(index) = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
                    .and_then(|s| s.parse::<u64>().ok())
                && exists(&path, nonempty_file)?
            {
                parts.push((index, path));
            }
        }
        if !parts.is_empty() {
            parts.sort_unstable();
            return Ok(parts.into_iter().map(|(_, path)| path).collect());
        }
    }
    Ok(Vec::new())
}

pub(super) fn session_id(path: &Path) -> Option<Uuid> {
    let dir = path
        .ancestors()
        .find(|part| part.file_name().is_some_and(|n| n == ".system_generated"))?
        .parent()?;
    Uuid::parse_str(dir.file_name()?.to_str()?).ok()
}

pub(super) fn event(row: &Value, session: Uuid, model: &mut Arc<str>) -> Option<Event> {
    if row["type"] != "PLANNER_RESPONSE" {
        return None;
    }
    let time = timestamp(&row["created_at"])?;
    let step = row["step_index"].as_u64()?;
    let counts = Counts::parse(row, Provider::Antigravity);
    if counts.total() == 0 {
        return None;
    }
    let name = row["model"]
        .as_str()
        .filter(|name| {
            !name.trim().is_empty() && name.len() <= 128 && !name.chars().any(char::is_control)
        })
        .unwrap_or("Unknown");
    if model.as_ref() != name {
        *model = name.into();
    }
    Some(Event {
        time,
        model: model.clone(),
        counts,
        cumulative: false,
        message: Some(format!("{session}:{step}").into()),
    })
}
