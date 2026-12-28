//! Quota for the current Antigravity CLI sign-in, with no imported credentials.
#[cfg(any(windows, target_os = "macos"))]
mod runner;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
#[cfg(any(windows, test))]
use serde_json::json;
use std::collections::HashSet;

#[cfg(any(windows, target_os = "macos"))]
pub use runner::{approved_path, fetch};

pub(crate) const SESSION: &str = "antigravity:current-cli-session";
pub(crate) const LABEL: &str = "현재 CLI 세션";
pub(crate) const RETIRED_GEMINI: &str =
    "Gemini 조회가 종료되었습니다. Antigravity CLI를 연결하세요.";
pub(crate) const MIN_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);
pub const QUOTA_HIDDEN: &str = "quotaHidden";
pub const HIDDEN_QUOTA_MESSAGE: &str = "표시할 사용량 한도가 없습니다";

pub const fn accent_rgb(dark: bool) -> [u8; 3] {
    if dark { [105, 213, 183] } else { [20, 116, 102] }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ClaudeGptDisplay {
    Both,
    Dashboard,
    Tray,
    Hidden,
}

impl ClaudeGptDisplay {
    pub fn from_legacy(hidden: bool) -> Self {
        if hidden { Self::Hidden } else { Self::Both }
    }

    pub(crate) fn shows_in_dashboard(self) -> bool {
        matches!(self, Self::Both | Self::Dashboard)
    }

    pub(crate) fn shows_in_tray(self) -> bool {
        matches!(self, Self::Both | Self::Tray)
    }
}

pub(crate) fn is_claude_gpt_window(id: &str, title: &str) -> bool {
    // The CLI publishes 3p-* bucket IDs for the shared Claude/GPT group.
    let group = title.split_once(" · ").map_or(title, |(group, _)| group);
    id.starts_with("3p-") || group.eq_ignore_ascii_case("Claude and GPT models")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Executable,
    Version,
    Launch,
    Timeout,
    Cancelled,
    OutputLimit,
    Command,
    Json,
    Schema,
    Empty,
}

impl Error {
    pub fn message(self) -> &'static str {
        match self {
            Self::Executable => "설치된 Antigravity CLI 실행 파일(agy)을 선택하세요.",
            Self::Version => "Antigravity CLI 1.5.22 이상이 필요합니다. CLI를 업데이트하세요.",
            Self::Launch => "Antigravity CLI를 실행하지 못했습니다. 설치와 파일 권한을 확인하세요.",
            Self::Timeout => "Antigravity 사용량 조회 시간이 초과되었습니다.",
            Self::Cancelled => "Antigravity 조회를 취소했습니다.",
            Self::OutputLimit => "Antigravity CLI 응답이 출력 한도를 초과했습니다.",
            Self::Command => {
                "Antigravity 사용량을 조회하지 못했습니다. CLI의 Google 계정 로그인을 확인하세요."
            }
            Self::Json | Self::Schema => "지원하는 Antigravity CLI 사용량 응답을 받지 못했습니다.",
            Self::Empty => "Antigravity CLI가 표시할 사용량 한도를 보내지 않았습니다.",
        }
    }
}

pub struct QuotaWindow {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) remaining: Option<f64>,
    pub(crate) remaining_amount: Option<f64>,
    pub(crate) reset_at: Option<DateTime<Utc>>,
    pub(crate) reset_description: Option<String>,
}

fn field(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 256 && !s.chars().any(char::is_control))
}

pub fn parse(bytes: &[u8]) -> Result<Vec<QuotaWindow>, Error> {
    let report: Value = serde_json::from_slice(bytes).map_err(|_| Error::Json)?;
    if report["status"] != "SUCCESS" {
        return Err(Error::Command);
    }
    let command = &report["command"];
    if command["name"] != "usage" {
        return Err(Error::Schema);
    }
    let groups = command["data"]["groups"].as_array().ok_or(Error::Schema)?;
    let mut windows = Vec::new();
    let mut seen = HashSet::new();
    for group in groups {
        let name = field(&group["name"]).ok_or(Error::Schema)?;
        for bucket in group["buckets"].as_array().ok_or(Error::Schema)? {
            let id = field(&bucket["id"]).ok_or(Error::Schema)?;
            let cadence = field(&bucket["window"]).or_else(|| field(&bucket["name"]));
            let title = match cadence {
                Some("5h") => format!("{name} · 5시간"),
                Some("weekly") => format!("{name} · 주간"),
                Some(other) => format!("{name} · {other}"),
                None => name.to_owned(),
            };
            if !seen.insert(id) || windows.len() == 128 {
                return Err(Error::Schema);
            }
            let active = bucket["disabled"] != true;
            let remaining = bucket["remaining_fraction"]
                .as_f64()
                .filter(|fraction| active && (0.0..=1.0).contains(fraction))
                .map(|fraction| fraction * 100.);
            let remaining_amount = bucket["remaining_amount"]
                .as_f64()
                .filter(|amount| active && amount.is_finite() && *amount >= 0.);
            let reported_reset = field(&bucket["reset_time"]);
            let reset_at = reported_reset
                .and_then(|time| DateTime::parse_from_rfc3339(time).ok())
                .map(|time| time.to_utc());
            windows.push(QuotaWindow {
                id: id.into(),
                title,
                remaining,
                remaining_amount,
                reset_at,
                reset_description: reported_reset
                    .filter(|_| reset_at.is_none())
                    .map(str::to_owned),
            });
        }
    }
    if windows.is_empty() {
        return Err(Error::Empty);
    }
    Ok(windows)
}

#[cfg(windows)]
pub(crate) fn windows_view(windows: Vec<QuotaWindow>) -> Value {
    let time = Utc::now();
    let windows = windows
        .into_iter()
        .map(|window| {
            json!({
                "id":window.id, "title":window.title, "remaining":window.remaining,
                "remainingAmount":window.remaining_amount, "resetAt":window.reset_at,
                "resetDescription":window.reset_description,
            })
        })
        .collect::<Vec<_>>();
    json!({"fetchedAt":time, "windows":windows})
}

// Split out the new provider at the disk boundary. Version 0.2.5 can still read
// the existing accounts during a rollback, and current frames use one list.
pub(crate) fn stored_settings(settings: &impl serde::Serialize) -> serde_json::Result<Vec<u8>> {
    let mut value = serde_json::to_value(settings)?;
    if let Some(accounts) = value["accounts"].as_array_mut()
        && let Some(index) = accounts.iter().position(|a| a["provider"] == "antigravity")
    {
        let cli = accounts.remove(index);
        value["antigravityCliAccount"] = cli;
    }
    serde_json::to_vec(&value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(groups: Value) -> Vec<u8> {
        serde_json::to_vec(
            &json!({"status":"SUCCESS","command":{"name":"usage","data":{"groups":groups}}}),
        )
        .unwrap()
    }

    #[test]
    fn usage_preserves_each_bucket_zero_and_unknown() {
        // Shape reported by agy 1.5.31/1.5.32. Values and names are synthetic.
        let data = report(json!([
            {"name":"Gemini Models","buckets":[
                {"id":"gemini-5h","window":"5h","remaining_fraction":0.0,"reset_time":"2026-12-20T09:00:00+09:00"},
                {"id":"gemini-weekly","window":"weekly","remaining_fraction":1.0}
            ]},
            {"name":"Other Models","buckets":[
                {"id":"other-5h","window":"5h","remaining_amount":12.5,"reset_time":"in 2 hours"},
                {"id":"other-daily","window":"daily","remaining_fraction":1.25},
                {"id":"other-weekly","window":"weekly","remaining_fraction":0.72},
                {"id":"other-disabled","window":"test","remaining_fraction":0.0,"disabled":true}
            ]}
        ]));
        let windows = parse(&data).unwrap();
        assert_eq!(
            windows.iter().map(|w| w.remaining).collect::<Vec<_>>(),
            [Some(0.), Some(100.), None, None, Some(72.), None]
        );
        assert_eq!(
            windows[0].reset_at.unwrap().to_rfc3339(),
            "2026-12-20T00:00:00+00:00"
        );
        assert_eq!(windows[2].remaining_amount, Some(12.5));
        assert_eq!(windows[2].reset_description.as_deref(), Some("in 2 hours"));
        assert_eq!(windows[3].title, "Other Models · daily");
        assert_eq!(windows[4].id, "other-weekly");
    }

    #[test]
    fn invalid_shape_and_duplicate_ids_do_not_publish_quota() {
        assert_eq!(parse(b"{}").err(), Some(Error::Command));
        assert_eq!(parse(&report(json!([]))).err(), Some(Error::Empty));
        assert_eq!(
            parse(&report(
                json!([{"name":"group","buckets":[{"id":"same"},{"id":"same"}]}])
            ))
            .err(),
            Some(Error::Schema)
        );
    }

    #[test]
    fn only_claude_gpt_windows_match_the_display_filter() {
        let data = report(json!([
            {"name":"Gemini Models","buckets":[{"id":"gemini-5h","window":"5h"}]},
            {"name":"Claude and GPT models","buckets":[{"id":"new-weekly","window":"weekly"}]},
            {"name":"Third-party models","buckets":[{"id":"3p-5h","window":"5h"}]}
        ]));
        let windows = parse(&data).unwrap();
        let hidden: Vec<_> = windows.iter()
            .filter(|window| is_claude_gpt_window(&window.id, &window.title))
            .map(|window| window.id.as_str())
            .collect();
        assert_eq!(hidden, ["new-weekly", "3p-5h"]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn native_macos_cli_returns_usage_for_the_current_session() {
        use std::{fs, path::Path, process::Command, sync::atomic::AtomicBool};

        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("antigravity-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&fixture).unwrap();
        let source = fixture.join("mock.c");
        let cli = fixture.join("agy");
        let json = String::from_utf8(report(json!([
            {"name":"Fixture","buckets":[{"id":"short","window":"5h","remaining_fraction":0.72}]}
        ])))
        .unwrap();
        let output = serde_json::to_string(&json).unwrap();
        let program = format!(
            r#"
#include <stdio.h>
#include <string.h>
int main(int argc, char **argv) {{
    if (argc == 2 && strcmp(argv[1], "--version") == 0) return puts("1.5.22") < 0;
    if (argc == 3 && strcmp(argv[1], "usage") == 0 && strcmp(argv[2], "--json") == 0)
        return puts({output}) < 0;
    return 2;
}}
"#,
        );
        fs::write(&source, program).unwrap();
        let built = Command::new("/usr/bin/cc")
            .arg(&source)
            .arg("-o")
            .arg(&cli)
            .output()
            .unwrap();
        assert!(
            built.status.success(),
            "{}",
            String::from_utf8_lossy(&built.stderr)
        );
        let result = fetch(&cli, &AtomicBool::new(false));
        fs::remove_file(cli).unwrap();
        fs::remove_file(source).unwrap();
        fs::remove_dir(fixture).unwrap();
        let windows = result.unwrap();
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].id, "short");
        assert_eq!(windows[0].remaining, Some(72.));
    }
}
