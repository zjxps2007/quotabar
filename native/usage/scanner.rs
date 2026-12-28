use super::{
    Counts, DailyUsage, Event, Provider, Report, Session, Stamp, activity_start, antigravity,
    check, is_link, key_for, parse_file,
};
use chrono::{DateTime, Days, NaiveDate, TimeZone, Utc};
use indexmap::{IndexMap, IndexSet};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicBool},
};
use uuid::Uuid;

const PARTIAL: &str = "읽지 못한 로그 파일이 있어 통계가 불완전할 수 있습니다.";
const DIRECTORY: &str = "일부 로그 폴더에 접근할 수 없습니다.";
const INVALID: &str = if cfg!(windows) {
    "손상되거나 제한을 초과한 사용량 기록은 제외했습니다."
} else {
    "일부 로그의 손상되거나 너무 큰 사용량 기록은 제외했습니다."
};
const ORPHAN: &str = if cfg!(windows) {
    "부모가 없는 분기 세션은 첫 누적 기록을 기준값으로 사용합니다."
} else {
    "원본이 없는 분기 세션은 첫 누적 기록을 기준값으로 사용합니다."
};

type FileCache = HashMap<PathBuf, (Stamp, Arc<Session>)>;

#[derive(Default)]
pub struct Scanner {
    codex: FileCache,
    claude: FileCache,
    antigravity: FileCache,
}

pub struct Roots<'a> {
    pub codex: &'a [PathBuf],
    pub claude: &'a [PathBuf],
    pub antigravity: &'a [PathBuf],
}

struct Window<'a, T> {
    now: DateTime<Utc>,
    zone: &'a T,
    start: NaiveDate,
}

impl<T: TimeZone> Window<'_, T> {
    fn day(&self, time: DateTime<Utc>) -> NaiveDate {
        time.with_timezone(self.zone).date_naive()
    }
}

impl Scanner {
    pub fn release_cache(&mut self) {
        *self = Self::default();
    }

    pub fn scan<T: TimeZone>(
        &mut self,
        codex: &[PathBuf],
        claude: &[PathBuf],
        now: DateTime<Utc>,
        zone: &T,
        history_days: u16,
        cancel: &AtomicBool,
    ) -> io::Result<Report> {
        self.scan_roots(
            Roots {
                codex,
                claude,
                antigravity: &[],
            },
            now,
            zone,
            history_days,
            cancel,
        )
    }

    pub fn scan_roots<T: TimeZone>(
        &mut self,
        roots: Roots<'_>,
        now: DateTime<Utc>,
        zone: &T,
        history_days: u16,
        cancel: &AtomicBool,
    ) -> io::Result<Report> {
        let start = now
            .with_timezone(zone)
            .date_naive()
            .checked_sub_days(Days::new(u64::from(history_days.clamp(1, 366) - 1)))
            .unwrap_or(NaiveDate::MIN);
        self.scan_window(roots, Window { now, zone, start }, cancel)
    }

    pub fn scan_activity<T: TimeZone>(
        &mut self,
        roots: Roots<'_>,
        now: DateTime<Utc>,
        zone: &T,
        cancel: &AtomicBool,
    ) -> io::Result<Report> {
        let start = activity_start(now.with_timezone(zone).date_naive());
        self.scan_window(roots, Window { now, zone, start }, cancel)
    }

    fn scan_window<T: TimeZone>(
        &mut self,
        roots: Roots<'_>,
        window: Window<'_, T>,
        cancel: &AtomicBool,
    ) -> io::Result<Report> {
        let mut days = Vec::new();
        let mut scanned_files = 0;
        let mut warnings = IndexSet::new();
        for (provider, roots, cache) in [
            (Provider::Codex, roots.codex, &mut self.codex),
            (Provider::Claude, roots.claude, &mut self.claude),
            (
                Provider::Antigravity,
                roots.antigravity,
                &mut self.antigravity,
            ),
        ] {
            let mut collected = collect(roots, provider, cache, &window, cancel)?;
            scanned_files += collected.logs.len();
            days.extend(collected.daily(provider, &window, cancel)?);
            warnings.extend(collected.warnings);
        }
        if cfg!(windows) {
            days.sort_by_key(|entry| entry.day);
        } else {
            days.sort_by(|a, b| {
                (&a.provider, &a.day, &a.model).cmp(&(&b.provider, &b.day, &b.model))
            });
            warnings.sort_unstable();
        }
        Ok(Report {
            days,
            scanned_files,
            warnings: warnings.into_iter().collect(),
            scanned_at: window.now,
        })
    }
}

#[derive(Default)]
struct Collected {
    logs: Vec<Arc<Session>>,
    warnings: IndexSet<&'static str>,
    visited: HashSet<PathBuf>,
}

fn collect<T: TimeZone>(
    roots: &[PathBuf],
    provider: Provider,
    cache: &mut FileCache,
    window: &Window<'_, T>,
    cancel: &AtomicBool,
) -> io::Result<Collected> {
    let mut found = Collected::default();
    let mut read = |found: &mut Collected, path: &Path| -> io::Result<()> {
        let path = match fs::canonicalize(path) {
            Ok(path) => path,
            Err(_) => {
                found.warnings.insert(PARTIAL);
                return Ok(());
            }
        };
        if !fs::metadata(&path).is_ok_and(|meta| meta.is_file()) {
            return Ok(());
        }
        let key = key_for(&path);
        if !found.visited.insert(key.clone()) {
            return Ok(());
        }
        let parsed: io::Result<Option<Arc<Session>>> = (|| {
            let file = File::open(&path)?;
            if !file.metadata()?.is_file() {
                return Ok(None);
            }
            let stamp = Stamp::new(&file)?;
            if cfg!(target_os = "macos")
                && provider == Provider::Claude
                && window.day(stamp.modified.into()) < window.start
            {
                cache.remove(&key);
                return Ok(None);
            }
            if let Some((previous, log)) = cache.get(&key)
                && *previous == stamp
            {
                return Ok(Some(log.clone()));
            }
            let log = Arc::new(parse_file(&file, &path, stamp.size, provider, cancel)?);
            if Stamp::new(&file)? == stamp {
                cache.insert(key, (stamp, log.clone()));
            }
            Ok(Some(log))
        })();
        match parsed {
            Ok(Some(log)) => {
                if log.issue {
                    found.warnings.insert(INVALID);
                }
                found.logs.push(log);
            }
            Ok(None) => {}
            Err(error) if error.kind() == io::ErrorKind::Interrupted => return Err(error),
            Err(_) => {
                found.warnings.insert(PARTIAL);
            }
        }
        Ok(())
    };
    for root in roots {
        check(cancel)?;
        let meta = match fs::symlink_metadata(root) {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => {
                found.warnings.insert(DIRECTORY);
                continue;
            }
        };
        if (cfg!(windows) || provider == Provider::Antigravity) && is_link(&meta) {
            found.warnings.insert("링크된 로그 폴더는 제외했습니다.");
            continue;
        }
        if !root.is_dir() {
            continue;
        }
        let mut dirs = VecDeque::from([root.clone()]);
        while let Some(dir) = dirs.pop_front() {
            check(cancel)?;
            let entries = match fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(_) => {
                    found.warnings.insert(DIRECTORY);
                    continue;
                }
            };
            for item in entries {
                check(cancel)?;
                let Ok(entry) = item else {
                    found.warnings.insert(DIRECTORY);
                    continue;
                };
                let path = entry.path();
                if provider == Provider::Antigravity {
                    if entry
                        .file_name()
                        .to_str()
                        .is_some_and(|name| Uuid::parse_str(name).is_ok())
                    {
                        match antigravity::files(&path, cancel) {
                            Ok(paths) => {
                                for transcript in paths {
                                    check(cancel)?;
                                    read(&mut found, &transcript)?;
                                }
                            }
                            Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                                return Err(error);
                            }
                            Err(_) => {
                                found.warnings.insert(PARTIAL);
                            }
                        }
                    }
                    continue;
                }
                if cfg!(target_os = "macos") && entry.file_name().to_string_lossy().starts_with('.')
                {
                    continue;
                }
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    found.warnings.insert(PARTIAL);
                    continue;
                };
                if is_link(&meta) && (cfg!(windows) || path.is_dir()) {
                    continue;
                }
                if meta.is_dir() {
                    dirs.push_back(path);
                } else if path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| {
                        if cfg!(windows) {
                            ext.eq_ignore_ascii_case("jsonl")
                        } else {
                            ext == "jsonl"
                        }
                    })
                {
                    read(&mut found, &path)?;
                }
            }
        }
    }
    cache.retain(|path, _| found.visited.contains(path));
    Ok(found)
}

impl Collected {
    fn daily<T: TimeZone>(
        &mut self,
        provider: Provider,
        window: &Window<'_, T>,
        cancel: &AtomicBool,
    ) -> io::Result<Vec<DailyUsage>> {
        let mut daily: IndexMap<(NaiveDate, Arc<str>), Counts> = IndexMap::new();
        let mut record = |event: &Event, counts: Counts| {
            if event.time > window.now || counts.total() == 0 {
                return;
            }
            let day = window.day(event.time);
            if day >= window.start {
                let bucket = daily.entry((day, event.model.clone())).or_default();
                *bucket = bucket.add(counts);
            }
        };
        match provider {
            Provider::Codex => codex(&self.logs, &mut record, &mut self.warnings, cancel)?,
            Provider::Claude | Provider::Antigravity => {
                let mut messages: IndexMap<&str, Event> = IndexMap::new();
                for log in &self.logs {
                    for item in &log.events {
                        check(cancel)?;
                        if item.time > window.now
                            || ((cfg!(target_os = "macos") || provider == Provider::Antigravity)
                                && window.day(item.time) < window.start)
                        {
                            continue;
                        }
                        if let Some(id) = &item.message {
                            messages
                                .entry(id)
                                .and_modify(|event| {
                                    if provider == Provider::Claude {
                                        event.counts = event.counts.max(item.counts);
                                        event.time = event.time.min(item.time);
                                        event.model = item.model.clone();
                                    } else if (item.counts.total(), item.time)
                                        > (event.counts.total(), event.time)
                                    {
                                        *event = item.clone();
                                    }
                                })
                                .or_insert_with(|| item.clone());
                        }
                    }
                }
                for event in messages.values() {
                    check(cancel)?;
                    record(event, event.counts);
                }
            }
        }
        Ok(daily
            .into_iter()
            .map(|((day, model), counts)| DailyUsage {
                day,
                provider,
                model,
                counts,
            })
            .collect())
    }
}

#[derive(Default)]
struct SessionParts<'a> {
    files: Vec<&'a Session>,
    parent: Option<&'a str>,
    fork: Option<DateTime<Utc>>,
}

impl SessionParts<'_> {
    fn cumulative_at(&self, fork: DateTime<Utc>) -> Option<Counts> {
        self.files
            .iter()
            .filter_map(|file| {
                let end = file
                    .cumulative_indices
                    .partition_point(|&index| file.events[index].time <= fork);
                let position = end.checked_sub(1)?;
                Some(&file.events[file.cumulative_indices[position]])
            })
            .max_by_key(|event| event.time)
            .map(|event| event.counts)
    }

    fn first_cumulative(&self) -> Counts {
        self.files
            .iter()
            .filter_map(|file| {
                file.cumulative_indices
                    .first()
                    .map(|&index| &file.events[index])
            })
            .min_by_key(|event| event.time)
            .map(|event| event.counts)
            .unwrap_or_default()
    }
}

fn codex(
    logs: &[Arc<Session>],
    record: &mut impl FnMut(&Event, Counts),
    warnings: &mut IndexSet<&'static str>,
    cancel: &AtomicBool,
) -> io::Result<()> {
    let mut sessions: IndexMap<&str, SessionParts<'_>> = IndexMap::new();
    for log in logs {
        check(cancel)?;
        let session = sessions.entry(&log.id).or_default();
        session.files.push(log);
        session.parent = session.parent.or(log.parent.as_deref());
        session.fork = session.fork.or(log.fork);
    }
    for session in sessions.values() {
        check(cancel)?;
        let mut inherited = Counts::default();
        if let Some(parent) = session.parent {
            inherited = session
                .fork
                .zip(sessions.get(parent))
                .and_then(|(fork, parent)| parent.cumulative_at(fork))
                .unwrap_or_else(|| {
                    warnings.insert(ORPHAN);
                    session.first_cumulative()
                });
        }
        if let [file] = session.files.as_slice() {
            codex_deltas(file.events.iter(), inherited, record, cancel)?;
        } else {
            // Copies of a session can be split between active and archived logs.
            // Keep the cached events in place while merging their order.
            let mut events: Vec<_> = session.files.iter().flat_map(|file| &file.events).collect();
            events.sort_by_key(|event| event.time);
            codex_deltas(events.into_iter(), inherited, record, cancel)?;
        }
    }
    Ok(())
}

fn codex_deltas<'a>(
    events: impl Iterator<Item = &'a Event>,
    mut inherited: Counts,
    record: &mut impl FnMut(&Event, Counts),
    cancel: &AtomicBool,
) -> io::Result<()> {
    let mut previous = inherited;
    let mut time = None;
    let mut seen = HashSet::new();
    for event in events {
        check(cancel)?;
        if time != Some(event.time) {
            time = Some(event.time);
            seen.clear();
        }
        if !seen.insert(event) {
            continue;
        }
        let delta = if event.cumulative {
            let delta = event.counts.sub(previous);
            previous = event.counts;
            inherited = Counts::default();
            delta
        } else {
            let delta = event.counts.sub(inherited);
            inherited = inherited.sub(event.counts);
            previous = previous.add(delta);
            delta
        };
        record(event, delta);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, TimeZone};
    use serde_json::json;
    use std::io::{BufWriter, Write};

    struct Logs(PathBuf);

    impl Logs {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("quotabar-scan-{}", Uuid::new_v4()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn file(&self, name: impl AsRef<Path>) -> PathBuf {
            let path = self.0.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            path
        }
    }

    impl Drop for Logs {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn total(report: &Report, provider: Provider) -> u64 {
        report
            .days
            .iter()
            .filter(|row| row.provider == provider)
            .map(|row| row.counts.total())
            .sum()
    }

    #[test]
    fn large_history_includes_each_provider_and_reuses_unchanged_logs() {
        let logs = Logs::new();
        let now = Utc.with_ymd_and_hms(2026, 12, 28, 12, 0, 0).unwrap();
        let codex_file = logs.file("codex/events.jsonl");
        let mut codex = BufWriter::new(File::create(&codex_file).unwrap());
        for second in 1..=250_001 {
            let time = (now - Duration::seconds(second)).to_rfc3339();
            writeln!(codex, r#"{{"type":"event_msg","timestamp":"{time}","payload":{{"type":"token_count","info":{{"last_token_usage":{{"input_tokens":1}}}}}}}}"#).unwrap();
        }
        codex.flush().unwrap();
        drop(codex);

        let claude = (0..129)
            .map(|id| {
                let path = logs.file(format!("claude/{id}.jsonl"));
                let mut file = File::create(&path).unwrap();
                writeln!(
                    file,
                    "{}",
                    json!({"type":"assistant","timestamp":now,
                "message":{"id":id.to_string(),"model":"claude","usage":{"input_tokens":2}}})
                )
                .unwrap();
                file.set_modified(now.into()).unwrap();
                path
            })
            .collect::<Vec<_>>();
        let transcript = logs.file(format!(
            "antigravity/{}/.system_generated/logs/transcript.jsonl",
            Uuid::new_v4()
        ));
        let turn = |index, date, tokens| {
            json!({"type":"PLANNER_RESPONSE","created_at":date,"step_index":index,
            "model":"gemini","input_tokens":tokens})
        };
        let before = turn(1, "2026-10-04T23:59:59Z", 999);
        let first = turn(2, "2026-10-05T00:00:00Z", 10);
        fs::write(&transcript, format!("{before}\n{first}\n")).unwrap();

        let cancel = AtomicBool::new(false);
        let scan = |scanner: &mut Scanner| {
            scanner
                .scan_activity(
                    Roots {
                        codex: &[logs.0.join("codex")],
                        claude: &[logs.0.join("claude")],
                        antigravity: &[logs.0.join("antigravity")],
                    },
                    now,
                    &Utc,
                    &cancel,
                )
                .unwrap()
        };
        let mut scanner = Scanner::default();
        let report = scan(&mut scanner);
        assert_eq!(report.scanned_files, 131);
        assert!(report.warnings.is_empty());
        assert_eq!(total(&report, Provider::Codex), 250_001);
        assert_eq!(total(&report, Provider::Claude), 258);
        assert_eq!(total(&report, Provider::Antigravity), 10);
        let codex_log = scanner.codex.values().next().unwrap().1.clone();
        let claude_logs = scanner
            .claude
            .iter()
            .map(|(path, (_, log))| (path.clone(), log.clone()))
            .collect::<Vec<_>>();
        let first_transcript = scanner.antigravity.values().next().unwrap().1.clone();

        let next = turn(3, "2026-12-28T00:00:00Z", 6);
        fs::write(&transcript, format!("{before}\n{first}\n{next}\n")).unwrap();
        let report = scan(&mut scanner);
        assert!(report.warnings.is_empty());
        assert_eq!(total(&report, Provider::Antigravity), 16);
        assert!(Arc::ptr_eq(
            &codex_log,
            &scanner.codex.values().next().unwrap().1
        ));
        assert_eq!(scanner.claude.len(), 129);
        for (path, log) in claude_logs {
            assert!(Arc::ptr_eq(&log, &scanner.claude[&path].1));
        }
        let current_transcript = scanner.antigravity.values().next().unwrap().1.clone();
        assert!(!Arc::ptr_eq(&first_transcript, &current_transcript));

        fs::remove_file(&claude[0]).unwrap();
        let report = scan(&mut scanner);
        assert_eq!(report.scanned_files, 130);
        assert_eq!(total(&report, Provider::Claude), 256);
        assert_eq!(scanner.claude.len(), 128);
        assert!(Arc::ptr_eq(
            &codex_log,
            &scanner.codex.values().next().unwrap().1
        ));
        assert!(Arc::ptr_eq(
            &current_transcript,
            &scanner.antigravity.values().next().unwrap().1
        ));
    }

    #[test]
    fn fork_inherits_tokens_spent_before_the_display_period() {
        let logs = Logs::new();
        let now = Utc.with_ymd_and_hms(2027, 1, 3, 12, 0, 0).unwrap();
        assert_eq!(activity_start(now.date_naive()).to_string(), "2026-10-05");
        let past = "2026-10-04T21:00:00Z";
        let recent = "2026-10-05T00:00:00Z";
        let token = |timestamp, input_tokens| {
            json!({"type":"event_msg","timestamp":timestamp,
            "payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":input_tokens}}}})
        };
        fs::write(
            logs.file("parent.jsonl"),
            format!(
                "{}\n{}\n",
                json!({"type":"session_meta","payload":{"id":"parent"}}),
                token(past, 50)
            ),
        )
        .unwrap();
        fs::write(logs.file("child.jsonl"), format!("{}\n{}\n",
            json!({"type":"session_meta","payload":{"id":"child","forked_from_id":"parent","timestamp":past}}),
            token(recent, 75))).unwrap();
        let report = Scanner::default()
            .scan_activity(
                Roots {
                    codex: &[logs.0.clone()],
                    claude: &[],
                    antigravity: &[],
                },
                now,
                &Utc,
                &AtomicBool::new(false),
            )
            .unwrap();
        assert!(report.warnings.is_empty());
        assert_eq!(report.days.len(), 1);
        assert_eq!(report.days[0].day.to_string(), "2026-10-05");
        assert_eq!(total(&report, Provider::Codex), 25);
    }
}
