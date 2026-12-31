//! 测试报告解析：`tests/<id>.json`（javamgr 自己的测试运行记录）与
//! `target/surefire-reports/TEST-*.xml`（Maven Surefire 用例级结果）。
//!
//! 手写解析、零新依赖：只取 `<testsuite>` 的统计属性与每个 `<testcase>` 里的
//! `<failure>` / `<error>` 消息（XML 实体转义），足够给智能体定位"哪个用例挂了、为什么"。

use std::path::Path;

use serde::Serialize;
use serde_json::{Value, json};

/// 一个失败/出错的用例。
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FailedCase {
    pub suite: String,
    pub classname: String,
    pub name: String,
    /// `failure` 或 `error`。
    pub kind: String,
    /// 异常类型（`type` 属性）。
    pub case_type: String,
    /// 断言消息 / 异常消息（截断到 600 字符）。
    pub message: String,
    pub time_seconds: f64,
}

/// 一个测试套件（一个 TEST-*.xml）。
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Suite {
    pub file: String,
    pub name: String,
    pub tests: u32,
    pub failures: u32,
    pub errors: u32,
    pub skipped: u32,
    pub time_seconds: f64,
    pub failed_cases: Vec<FailedCase>,
}

/// 读项目的最近一次测试记录（按项目 id）。
pub fn load_record(base: &Path, project: &str) -> Option<crate::bridge::TestRecord> {
    crate::bridge::load_test_records(base)
        .into_iter()
        .find(|record| record.project == project)
}

/// 解析一个 surefire XML。宽容解析：属性缺失按 0/空处理，不因单个文件格式问题整体失败。
pub fn parse_surefire(xml: &str, file: &str) -> Suite {
    let mut suite = Suite {
        file: file.to_owned(),
        ..Suite::default()
    };
    let suite_start = xml.find("<testsuite").unwrap_or(0);
    let suite_tag_end = xml[suite_start..]
        .find('>')
        .map(|rel| suite_start + rel + 1)
        .unwrap_or(xml.len());
    let suite_tag = &xml[suite_start..suite_tag_end];
    let attrs = parse_attrs(suite_tag);
    suite.name = attr(&attrs, "name").unwrap_or_default();
    suite.tests = attr(&attrs, "tests")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    suite.failures = attr(&attrs, "failures")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    suite.errors = attr(&attrs, "errors")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    suite.skipped = attr(&attrs, "skipped")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    suite.time_seconds = attr(&attrs, "time")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0.0);

    let mut rest = &xml[suite_tag_end..];
    while let Some(start) = rest.find("<testcase") {
        let after = &rest[start..];
        let Some(tag_end_rel) = after.find('>') else {
            break;
        };
        let case_tag = &after[..=tag_end_rel];
        let self_closing = case_tag.trim_end().ends_with("/>");
        let (case_attrs, body, consumed) = if self_closing {
            (
                parse_attrs(&case_tag[..case_tag.len().saturating_sub(2)]),
                "",
                tag_end_rel + 1,
            )
        } else {
            let body_start = tag_end_rel + 1;
            let body_end = after[body_start..]
                .find("</testcase>")
                .map(|rel| body_start + rel)
                .unwrap_or(after.len());
            (
                parse_attrs(&case_tag[..case_tag.len() - 1]),
                &after[body_start..body_end],
                (body_end + "</testcase>".len()).min(after.len()),
            )
        };
        let classname = attr(&case_attrs, "classname").unwrap_or_default();
        let name = attr(&case_attrs, "name").unwrap_or_default();
        let time_seconds = attr(&case_attrs, "time")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0.0);

        // 用例体里可能同时有多个子元素：优先 failure，其次 error。
        for kind in ["failure", "error"] {
            let marker = format!("<{kind}");
            if let Some(pos) = body.find(&marker) {
                let tag = &body[pos..];
                let tag = match tag.find('>') {
                    Some(end) => &tag[..=end],
                    None => tag,
                };
                let attrs = parse_attrs(tag);
                let mut message = attr(&attrs, "message")
                    .or_else(|| attr(&attrs, "type"))
                    .unwrap_or_default();
                if message.is_empty() {
                    // 无 message 时取标签正文首个非空行。
                    let inner_start = tag.len();
                    message = body[pos + inner_start..]
                        .lines()
                        .map(str::trim)
                        .find(|line| !line.is_empty())
                        .unwrap_or_default()
                        .chars()
                        .take(600)
                        .collect();
                }
                suite.failed_cases.push(FailedCase {
                    suite: suite.name.clone(),
                    classname: classname.clone(),
                    name: name.clone(),
                    kind: kind.to_owned(),
                    case_type: attr(&attrs, "type").unwrap_or_default(),
                    message: truncate(&message, 600),
                    time_seconds,
                });
                break;
            }
        }
        rest = &after[consumed.min(after.len())..];
    }
    suite
}

/// 读取项目的 `target/surefire-reports/TEST-*.xml`（不存在返回空列表与 `None`）。
pub fn collect_surefire(work_dir: &Path) -> (Vec<Suite>, Option<String>) {
    let dir = work_dir.join("target").join("surefire-reports");
    if !dir.is_dir() {
        return (Vec::new(), None);
    }
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.starts_with("TEST-") && name.ends_with(".xml"))
                })
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    let mut suites = Vec::new();
    for path in files {
        let Ok(xml) = std::fs::read_to_string(&path) else {
            continue;
        };
        let file = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        suites.push(parse_surefire(&xml, &file));
    }
    (suites, Some(dir.display().to_string()))
}

/// 给 `get_test_report` 组装完整报告。
pub fn build_report(project: &crate::store::Project, base: &Path) -> Value {
    let record = load_record(base, &project.id);
    let (suites, dir) = collect_surefire(&project.work_dir());
    let summary = json!({
        "tests": suites.iter().map(|s| s.tests).sum::<u32>(),
        "failures": suites.iter().map(|s| s.failures).sum::<u32>(),
        "errors": suites.iter().map(|s| s.errors).sum::<u32>(),
        "skipped": suites.iter().map(|s| s.skipped).sum::<u32>(),
        "timeSeconds": (suites.iter().map(|s| s.time_seconds).sum::<f64>() * 1000.0).round() / 1000.0,
    });
    let mut failed_cases: Vec<FailedCase> = suites
        .iter()
        .flat_map(|suite| suite.failed_cases.iter().cloned())
        .collect();
    let total_failed_cases = failed_cases.len();
    failed_cases.truncate(100);

    let record_json = record.as_ref().map(|record| {
        json!({
            "runId": record.run_id,
            "args": record.args,
            "source": record.source,
            "status": record.status,
            "exitCode": record.exit_code,
            "startedAt": record.started_at,
            "finishedAt": record.finished_at,
            "durationMs": record.finished_at.map(|end| end.saturating_sub(record.started_at)),
        })
    });

    let mut note = String::new();
    if record
        .as_ref()
        .is_some_and(|record| record.status == "running")
    {
        note.push_str("测试仍在运行中：用 wait_project 或 read_logs(source=test) 跟进。");
    }
    if dir.is_none() {
        note.push_str("未找到 target/surefire-reports（可能不是 Maven 项目，或测试还没跑完）。");
    }
    if record.is_none() && suites.is_empty() {
        note.push_str("没有测试记录与 surefire 报告：先 run_tests。");
    }

    json!({
        "project": project.name,
        "record": record_json,
        "surefireDir": dir,
        "reportsFound": suites.len(),
        "summary": summary,
        "suites": suites,
        "failedCases": failed_cases,
        "failedCaseCount": total_failed_cases,
        "note": note
    })
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push('…');
    out
}

/// 解析标签里的所有 `name="value"` 属性（单双引号都支持，值做 XML 实体解码）。
fn parse_attrs(tag: &str) -> Vec<(String, String)> {
    let mut attrs = Vec::new();
    let bytes = tag.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        // 跳过标签名/空白/尖括号，找 `name=` 形式。
        let Some(eq_rel) = tag[i..].find('=') else {
            break;
        };
        let eq = i + eq_rel;
        // 属性名：从 eq 往前取到空白或 '<'。
        let mut name_start = eq;
        while name_start > 0 {
            let prev = bytes[name_start - 1] as char;
            if prev.is_whitespace() || prev == '<' {
                break;
            }
            name_start -= 1;
        }
        let name = tag[name_start..eq].trim().to_owned();
        let mut j = eq + 1;
        while j < bytes.len() && (bytes[j] as char).is_whitespace() {
            j += 1;
        }
        if j >= bytes.len() {
            break;
        }
        let quote = bytes[j] as char;
        if quote != '"' && quote != '\'' {
            i = eq + 1;
            continue;
        }
        let value_start = j + 1;
        let Some(end_rel) = tag[value_start..].find(quote) else {
            break;
        };
        let value = xml_unescape(&tag[value_start..value_start + end_rel]);
        if !name.is_empty() && !name.contains('<') && !name.contains('>') {
            attrs.push((name, value));
        }
        i = value_start + end_rel + 1;
    }
    attrs
}

fn attr(attrs: &[(String, String)], key: &str) -> Option<String> {
    attrs
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.clone())
}

/// XML 实体解码（常见五个 + 数字实体）。
pub fn xml_unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        let after = &rest[pos..];
        let Some(semi) = after.find(';') else {
            out.push_str(after);
            return out;
        };
        let entity = &after[1..semi];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            other if other.starts_with("#x") || other.starts_with("#X") => {
                u32::from_str_radix(&other[2..], 16)
                    .ok()
                    .and_then(char::from_u32)
            }
            other if other.starts_with('#') => {
                other[1..].parse::<u32>().ok().and_then(char::from_u32)
            }
            _ => None,
        };
        match decoded {
            Some(ch) => {
                out.push(ch);
                rest = &after[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &after[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuite name="com.demo.OwnerTest" time="1.234" tests="4" errors="1" skipped="1" failures="1" hostname="ci">
  <properties><property name="java.version" value="17.0.12"/></properties>
  <testcase name="addsPet" classname="com.demo.OwnerTest" time="0.012"/>
  <testcase name="rejectsDuplicate" classname="com.demo.OwnerTest" time="0.034">
    <failure message="expected: &lt;true&gt; but was: &lt;false&gt; &amp; more" type="org.opentest4j.AssertionFailedError"><![CDATA[java.lang.AssertionError: boom]]></failure>
  </testcase>
  <testcase name="breaks" classname="com.demo.OwnerTest" time="0.100">
    <error message="NPE" type="java.lang.NullPointerException">at com.demo.OwnerTest.breaks(OwnerTest.java:10)</error>
  </testcase>
  <testcase name="later" classname="com.demo.OwnerTest" time="0.001">
    <skipped/>
  </testcase>
</testsuite>
"#;

    #[test]
    fn parses_suite_attrs_and_failed_cases() {
        let suite = parse_surefire(XML, "TEST-com.demo.OwnerTest.xml");
        assert_eq!(suite.name, "com.demo.OwnerTest");
        assert_eq!(suite.tests, 4);
        assert_eq!(suite.failures, 1);
        assert_eq!(suite.errors, 1);
        assert_eq!(suite.skipped, 1);
        assert!((suite.time_seconds - 1.234).abs() < 1e-9);
        assert_eq!(suite.failed_cases.len(), 2);
        let first = &suite.failed_cases[0];
        assert_eq!(first.kind, "failure");
        assert_eq!(first.name, "rejectsDuplicate");
        assert_eq!(first.case_type, "org.opentest4j.AssertionFailedError");
        assert_eq!(first.message, "expected: <true> but was: <false> & more");
        let second = &suite.failed_cases[1];
        assert_eq!(second.kind, "error");
        assert_eq!(second.message, "NPE");
        assert_eq!(second.classname, "com.demo.OwnerTest");
    }

    #[test]
    fn unescapes_xml_entities_and_numeric_refs() {
        assert_eq!(
            xml_unescape("a &lt;b&gt; &amp; &#65; &#x4F60;"),
            "a <b> & A 你"
        );
        assert_eq!(
            xml_unescape("keep &unknown; and & loose"),
            "keep &unknown; and & loose"
        );
    }

    #[test]
    fn collects_and_aggregates_reports_from_disk() {
        let dir = std::env::temp_dir().join(format!(
            "javamgr-surefire-{}-{}",
            std::process::id(),
            crate::bridge::next_seq()
        ));
        let reports = dir.join("target/surefire-reports");
        std::fs::create_dir_all(&reports).unwrap();
        std::fs::write(reports.join("TEST-com.demo.OwnerTest.xml"), XML).unwrap();
        std::fs::write(reports.join("ignored.txt"), "x").unwrap();
        let (suites, found) = collect_surefire(&dir);
        assert_eq!(suites.len(), 1);
        assert!(found.unwrap().ends_with("surefire-reports"));

        let project = crate::store::Project {
            id: "p1".into(),
            name: "demo".into(),
            jar: dir.join("demo.jar"),
            jdk: String::new(),
            build_args: String::new(),
            jvm_args: String::new(),
            program_args: String::new(),
        };
        let report = build_report(&project, &dir);
        assert_eq!(report["reportsFound"], 1);
        assert_eq!(report["summary"]["tests"], 4);
        assert_eq!(report["summary"]["failures"], 1);
        assert_eq!(report["summary"]["errors"], 1);
        assert_eq!(report["failedCaseCount"], 2);
        assert_eq!(report["failedCases"][0]["name"], "rejectsDuplicate");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
