// Local usage aggregation follows the native QuotaBar/AIUsage file formats. See NOTICE.
mod antigravity;
mod projection;
mod scanner;

pub use antigravity::roots as antigravity_roots;
use chrono::{DateTime, Datelike, Days, NaiveDate, Utc};
use projection::{Projection, Row};
pub use scanner::{Roots, Scanner};
use serde::Serialize;
use serde_json::Value;
use std::{
    fs::{File, Metadata},
    io::{self, BufReader, Read},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::SystemTime,
};

pub const ACTIVITY_WEEKS: u64 = 13;

pub fn activity_start(today: NaiveDate) -> NaiveDate {
    let days = (ACTIVITY_WEEKS - 1) * 7 + u64::from(today.weekday().num_days_from_monday());
    today
        .checked_sub_days(Days::new(days))
        .unwrap_or(NaiveDate::MIN)
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Ord, PartialOrd, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Claude,
    Codex,
    Antigravity,
}

#[derive(Clone, Copy, Debug, Default, Hash, PartialEq, Eq, Serialize)]
pub struct Counts {
    pub input: u64,
    pub cached: u64,
    pub output: u64,
}
impl Counts {
    pub fn total(self) -> u64 {
        self.input.saturating_add(self.output)
    }
    fn add(self, other: Self) -> Self {
        Self {
            input: self.input.saturating_add(other.input),
            cached: self.cached.saturating_add(other.cached),
            output: self.output.saturating_add(other.output),
        }
    }
    fn sub(self, other: Self) -> Self {
        Self {
            input: self.input.saturating_sub(other.input),
            cached: self.cached.saturating_sub(other.cached),
            output: self.output.saturating_sub(other.output),
        }
    }
    fn max(self, other: Self) -> Self {
        Self {
            input: self.input.max(other.input),
            cached: self.cached.max(other.cached),
            output: self.output.max(other.output),
        }
    }
    fn parse(value: &Value, provider: Provider) -> Self {
        let number = |key: &str| {
            if provider == Provider::Antigravity {
                return value[key].as_u64().unwrap_or(0).min(1_000_000_000);
            }
            let n = value[key].as_f64().unwrap_or(0.0);
            if cfg!(target_os = "macos") && n.fract() != 0.0 {
                0
            } else {
                n.clamp(0.0, 1_000_000_000.0) as u64
            }
        };
        let output = number("output_tokens");
        match provider {
            Provider::Codex => Self {
                input: number("input_tokens"),
                cached: number("cached_input_tokens"),
                output,
            },
            Provider::Claude => {
                let cached = number("cache_read_input_tokens");
                Self {
                    input: number("input_tokens") + cached + number("cache_creation_input_tokens"),
                    cached,
                    output,
                }
            }
            Provider::Antigravity => {
                let cached = number("cache_read_tokens");
                Self {
                    input: number("input_tokens") + cached,
                    cached,
                    output,
                }
            }
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
struct Event {
    time: DateTime<Utc>,
    model: Arc<str>,
    counts: Counts,
    cumulative: bool,
    message: Option<Arc<str>>,
}
#[derive(Default)]
struct Session {
    id: String,
    parent: Option<String>,
    fork: Option<DateTime<Utc>>,
    events: Vec<Event>,
    cumulative_indices: Vec<usize>,
    issue: bool,
}

fn timestamp(value: &Value) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value.as_str()?)
        .ok()
        .map(|d| d.to_utc())
}
fn check(cancelled: &AtomicBool) -> io::Result<()> {
    if cancelled.load(Ordering::Relaxed) {
        Err(io::ErrorKind::Interrupted.into())
    } else {
        Ok(())
    }
}

fn parse_file(
    file: &File,
    path: &Path,
    size: u64,
    provider: Provider,
    cancelled: &AtomicBool,
) -> io::Result<Session> {
    let mut result = Session {
        id: path.to_string_lossy().into_owned(),
        ..Session::default()
    };
    let mut reader = Projection::new(
        BufReader::with_capacity(64 * 1024, file.take(size)),
        cancelled,
        provider,
    );
    let conversation = if provider == Provider::Antigravity {
        Some(antigravity::session_id(path).ok_or(io::ErrorKind::InvalidData)?)
    } else {
        None
    };
    let mut model: Arc<str> = "Unknown".into();
    loop {
        let row = match reader.row()? {
            Row::Data(row) => row,
            Row::Invalid => {
                result.issue = true;
                continue;
            }
            Row::End => break,
        };
        let payload = &row["payload"];
        let ty = row["type"].as_str();
        match provider {
            Provider::Codex => match ty {
                Some("session_meta") => {
                    if let Some(id) = payload["id"].as_str() {
                        result.id = id.to_owned();
                    }
                    result.parent = payload["forked_from_id"]
                        .as_str()
                        .or_else(|| payload["forkedFromId"].as_str())
                        .map(str::to_owned);
                    if cfg!(windows) {
                        if let Some(time) = timestamp(
                            payload
                                .get("timestamp")
                                .filter(|v| v.is_string())
                                .unwrap_or(&row["timestamp"]),
                        ) {
                            result.fork = Some(time);
                        }
                    } else {
                        result.fork = timestamp(&payload["timestamp"])
                            .or_else(|| timestamp(&row["timestamp"]));
                    }
                }
                Some("turn_context") => {
                    if let Some(m) = payload["model"].as_str() {
                        model = m.into();
                    }
                }
                Some("event_msg") if payload["type"] == "token_count" => {
                    let info = &payload["info"];
                    let Some(time) = timestamp(&row["timestamp"]) else {
                        continue;
                    };
                    let total = &info["total_token_usage"];
                    let cumulative = if cfg!(windows) {
                        total.is_object()
                    } else {
                        info.get("total_token_usage").is_some()
                    };
                    let counts = if cumulative {
                        total
                    } else {
                        &info["last_token_usage"]
                    };
                    if !counts.is_object() {
                        continue;
                    }
                    if let Some(m) = info["model"]
                        .as_str()
                        .or_else(|| info["model_name"].as_str())
                        && model.as_ref() != m
                    {
                        model = m.into();
                    }
                    result.events.push(Event {
                        time,
                        model: model.clone(),
                        counts: Counts::parse(counts, provider),
                        cumulative,
                        message: None,
                    });
                }
                _ => {}
            },
            Provider::Claude if ty == Some("assistant") => {
                let msg = &row["message"];
                let (Some(time), Some(id), Some(name)) = (
                    timestamp(&row["timestamp"]),
                    msg["id"].as_str(),
                    msg["model"].as_str(),
                ) else {
                    continue;
                };
                if !msg["usage"].is_object()
                    || name == "<synthetic>"
                    || (cfg!(target_os = "macos") && id.is_empty())
                {
                    continue;
                }
                if model.as_ref() != name {
                    model = name.into();
                }
                result.events.push(Event {
                    time,
                    model: model.clone(),
                    counts: Counts::parse(&msg["usage"], provider),
                    cumulative: false,
                    message: Some(id.into()),
                });
            }
            Provider::Antigravity => {
                if let Some(event) =
                    conversation.and_then(|id| antigravity::event(&row, id, &mut model))
                {
                    result.events.push(event);
                }
            }
            _ => {}
        }
    }
    if provider == Provider::Codex {
        result.events.sort_by_key(|event| event.time);
        result.events.dedup();
        result.cumulative_indices = result
            .events
            .iter()
            .enumerate()
            .filter_map(|(index, event)| event.cumulative.then_some(index))
            .collect();
    }
    check(cancelled)?;
    Ok(result)
}

#[derive(PartialEq, Eq)]
struct Stamp {
    size: u64,
    modified: SystemTime,
    device: u64,
    inode: u64,
}
impl Stamp {
    fn new(file: &File) -> io::Result<Self> {
        let m = file.metadata()?;
        #[cfg(unix)]
        let identity = {
            use std::os::unix::fs::MetadataExt;
            (m.dev(), m.ino())
        };
        #[cfg(windows)]
        let identity = {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Storage::FileSystem::{
                BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
            };
            let mut info = BY_HANDLE_FILE_INFORMATION::default();
            if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
                return Err(io::Error::last_os_error());
            }
            (
                u64::from(info.dwVolumeSerialNumber),
                u64::from(info.nFileIndexHigh) << 32 | u64::from(info.nFileIndexLow),
            )
        };
        Ok(Self {
            size: m.len(),
            modified: m.modified()?,
            device: identity.0,
            inode: identity.1,
        })
    }
}

fn is_link(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(unix)]
    {
        meta.is_symlink()
    }
}
fn key_for(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from(path.to_string_lossy().to_uppercase())
    }
    #[cfg(unix)]
    {
        path.to_owned()
    }
}

#[derive(Debug, Serialize)]
pub struct DailyUsage {
    pub day: NaiveDate,
    pub provider: Provider,
    pub model: Arc<str>,
    pub counts: Counts,
}
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    pub days: Vec<DailyUsage>,
    pub scanned_files: usize,
    pub warnings: Vec<&'static str>,
    pub scanned_at: DateTime<Utc>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use uuid::Uuid;

    #[test]
    fn antigravity_counts_local_steps_once_across_transcript_exports() {
        let folder = std::env::temp_dir().join(format!("quotabar-activity-{}", Uuid::new_v4()));
        let roots = [
            folder.join("antigravity-cli/brain"),
            folder.join("antigravity/brain"),
        ];
        let first = Uuid::new_v4().to_string();
        let second = Uuid::new_v4().to_string();
        let write = |root: &Path, id: &str, file: &str, rows: &[Value]| {
            let file = root.join(id).join(".system_generated/logs").join(file);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            let data = rows
                .iter()
                .map(|row| format!("{row}\n"))
                .collect::<String>();
            fs::write(file, data).unwrap();
        };
        let step = |time, index, model, input, cache, output| {
            serde_json::json!({
                "type": "PLANNER_RESPONSE", "created_at": time, "step_index": index,
                "model": model, "input_tokens": input, "cache_read_tokens": cache,
                "output_tokens": output, "thinking_tokens": 10, "text": "transcript content"
            })
        };
        let gemini = step("2026-11-13T17:10:00Z", 7, "gemini", 100, 900, 60);
        let gpt = step("2026-11-12T16:00:00Z", 8, "gpt", 11, 70, 5);
        let old = step("2026-11-11T07:10:00Z", 10, "outside", 100, 0, 10);
        let future = step("2026-11-14T17:10:00Z", 11, "future", 100, 0, 10);
        let alternate = step("2026-11-13T17:10:00Z", 12, "alternative-export", 500, 0, 50);
        let mut tool = alternate.clone();
        tool["type"] = "RUN_COMMAND".into();
        write(
            &roots[0],
            &first,
            "transcript.jsonl",
            &[gemini.clone(), gemini.clone(), old, future, tool],
        );
        write(
            &roots[0],
            &first,
            "transcript_full.jsonl",
            std::slice::from_ref(&alternate),
        );
        write(
            &roots[0],
            &first,
            "chunks/transcript/0001.jsonl",
            std::slice::from_ref(&alternate),
        );
        write(
            &roots[1],
            &first,
            "transcript_full.jsonl",
            std::slice::from_ref(&gemini),
        );
        write(&roots[1], &second, "transcript.jsonl", &[]);
        write(
            &roots[1],
            &second,
            "chunks/transcript/0001.jsonl",
            &[gpt, gemini],
        );
        write(
            &roots[1],
            &second,
            "chunks/transcript/metadata.jsonl",
            std::slice::from_ref(&alternate),
        );
        write(
            &roots[1],
            "not-a-conversation",
            "transcript.jsonl",
            &[alternate],
        );

        let now = "2026-11-14T09:00:00Z".parse().unwrap();
        let zone = chrono::FixedOffset::east_opt(9 * 3600).unwrap();
        let cancel = AtomicBool::new(false);
        let mut scanner = Scanner::default();
        let mut scan = || {
            scanner.scan_roots(
                Roots {
                    codex: &[],
                    claude: &[],
                    antigravity: &roots,
                },
                now,
                &zone,
                2,
                &cancel,
            )
        };
        for _ in 0..2 {
            let report = scan().unwrap();
            assert_eq!(report.scanned_files, 3);
            assert!(report.warnings.is_empty());
            assert_eq!(report.days.len(), 2);
            assert!(
                report
                    .days
                    .iter()
                    .all(|r| r.provider == Provider::Antigravity)
            );
            assert_eq!(
                (
                    report.days[0].day.to_string().as_str(),
                    report.days[0].model.as_ref()
                ),
                ("2026-11-13", "gpt")
            );
            assert_eq!(
                report.days[0].counts,
                Counts {
                    input: 81,
                    cached: 70,
                    output: 5
                }
            );
            assert_eq!(
                (
                    report.days[1].day.to_string().as_str(),
                    report.days[1].model.as_ref()
                ),
                ("2026-11-14", "gemini")
            );
            assert_eq!(
                report.days[1].counts,
                Counts {
                    input: 2000,
                    cached: 1800,
                    output: 120
                }
            );
        }
        cancel.store(true, Ordering::Relaxed);
        assert_eq!(scan().unwrap_err().kind(), io::ErrorKind::Interrupted);
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn shared_token_contract_and_cancellation() {
        let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("shared/fixtures/local-usage");
        let expected: Value =
            serde_json::from_slice(&fs::read(folder.join("expected.json")).unwrap()).unwrap();
        let now = timestamp(&expected["now"]).unwrap();
        let mut scanner = Scanner::default();
        let cancel = AtomicBool::new(false);
        for _ in 0..2 {
            let result = scanner
                .scan(
                    &[folder.join("codex")],
                    &[folder.join("claude")],
                    now,
                    &Utc,
                    182,
                    &cancel,
                )
                .unwrap();
            assert_eq!(
                result.warnings.len() as u64,
                expected["warningCount"].as_u64().unwrap()
            );
            for (provider, key) in [(Provider::Codex, "codex"), (Provider::Claude, "claude")] {
                let sum = result.days.iter().filter(|r| r.provider == provider).fold(
                    Counts::default(),
                    |sum, row| {
                        assert_eq!(row.day.to_string(), expected["day"]);
                        sum.add(row.counts)
                    },
                );
                assert_eq!(sum.input, expected[key]["input"].as_u64().unwrap());
                assert_eq!(sum.cached, expected[key]["cached"].as_u64().unwrap());
                assert_eq!(sum.output, expected[key]["output"].as_u64().unwrap());
                assert_eq!(sum.total(), expected[key]["total"].as_u64().unwrap());
            }
        }
        cancel.store(true, Ordering::Relaxed);
        assert_eq!(
            scanner
                .scan(&[folder], &[], now, &Utc, 182, &cancel)
                .unwrap_err()
                .kind(),
            io::ErrorKind::Interrupted
        );
    }
}
