use super::{Dashboard, SummaryOptions, print_summary};
use crate::config::{AuthMode, Job};
use crate::runner::{JobResult, JobStatus, RunEvent};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

fn report_results(directory: &Path) -> Vec<JobResult> {
    [
        ("missing", JobStatus::Failed, None, None),
        (
            "zero",
            JobStatus::Failed,
            Some(0),
            Some(directory.join("output.log")),
        ),
        (
            "unreadable",
            JobStatus::Failed,
            None,
            Some(directory.join("absent.log")),
        ),
        (
            "after",
            JobStatus::Failed,
            Some(4),
            Some(directory.join("output.log")),
        ),
        ("skip", JobStatus::Skipped, None, None),
        ("cancel", JobStatus::Cancelled, None, None),
    ]
    .into_iter()
    .map(|(name, status, exit_code, log_path)| JobResult {
        job: Job {
            name: name.to_owned(),
            label: format!("Label {name}"),
            phase: "core".to_owned(),
            command: vec!["/bin/true".to_owned()],
            required_commands: Vec::new(),
            required_paths: Vec::new(),
            required_env: Vec::new(),
            optional: false,
            log_name: format!("{name}.log"),
            auth: AuthMode::None,
        },
        status,
        exit_code,
        elapsed: Duration::ZERO,
        log_path,
        reason: format!("because {name}"),
    })
    .collect()
}

#[test]
fn completion_holds_pane_until_deadline_then_releases_history_and_focus() {
    let results = report_results(Path::new("unused"));
    let jobs: Vec<Job> = results[..2]
        .iter()
        .map(|result| result.job.clone())
        .collect();
    let mut dashboard = Dashboard::new(&jobs);
    for job in &jobs {
        dashboard.apply_event(RunEvent::Started(job.name.clone()));
        dashboard.apply_event(RunEvent::Output {
            job: job.name.clone(),
            text: "retained output\n".to_owned(),
        });
    }

    let before = Instant::now();
    dashboard.apply_event(RunEvent::Finished(Box::new(results[0].clone())));
    let after = Instant::now();
    let deadline = dashboard.panes[&jobs[0].name]
        .completion
        .as_ref()
        .unwrap()
        .expires_at;
    assert!(deadline >= before + Duration::from_millis(500));
    assert!(deadline <= after + Duration::from_millis(500));
    let bytes = dashboard.bytes;
    dashboard.expire_completed(deadline - Duration::from_millis(1));
    assert!(dashboard.pane(&jobs[0].name).is_some());
    assert_eq!(dashboard.bytes, bytes);
    assert_eq!(dashboard.focused_job(), Some(jobs[0].name.as_str()));
    assert_eq!(dashboard.statuses[&jobs[0].name], "failed");
    dashboard.expire_completed(deadline);
    assert!(dashboard.pane(&jobs[0].name).is_none());
    assert_eq!(dashboard.focused_job(), Some(jobs[1].name.as_str()));
    assert_eq!(dashboard.bytes, dashboard.panes[&jobs[1].name].bytes);
    assert_eq!(dashboard.records, 1);
}

#[test]
fn failure_report_handles_missing_zero_codes_and_unreadable_logs() {
    // A child test process captures the actual public stdout/stderr contract.
    if let Some(directory) = std::env::var_os("SUP_REPORT_FIXTURE") {
        let tail = std::env::var("SUP_REPORT_TAIL").unwrap().parse().unwrap();
        let options = SummaryOptions {
            home: PathBuf::new(),
            elapsed: Duration::ZERO,
            tail_lines: tail,
            copy_failure_report: false,
            color: false,
        };
        print_summary(&report_results(Path::new(&directory)), None, &options);
        return;
    }

    let directory = tempfile::tempdir().unwrap();
    let raw = format!(
        "{}\n\x1b[31mlast-one\x1b[0m\nlast-two\n",
        "early\n".repeat(20_000)
    );
    std::fs::write(directory.path().join("output.log"), &raw).unwrap();
    for tail in [2, 0] {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "display::tests::failure_report_handles_missing_zero_codes_and_unreadable_logs",
                "--nocapture",
            ])
            .env("SUP_REPORT_FIXTURE", directory.path())
            .env("SUP_REPORT_TAIL", tail.to_string())
            .output()
            .unwrap();
        assert!(output.status.success());
        let report = String::from_utf8_lossy(&output.stderr);
        assert!(
            report.contains("✗ Label missing (missing) · 0.0s\n   reason  because missing\n"),
            "{report}"
        );
        assert!(
            report.contains("✗ Label zero (zero) · exit 0 · 0.0s\n"),
            "{report}"
        );
        assert!(
            report.contains("✗ Label after (after) · exit 4 · 0.0s\n"),
            "{report}"
        );
        assert_eq!(report.contains("cannot read log"), tail == 2, "{report}");
        assert_eq!(
            report.matches("   │ last-one\n   │ last-two\n").count(),
            if tail == 2 { 2 } else { 0 }
        );
        assert!(!report.contains("early"));
        assert!(!report.contains('\x1b'));
        assert!(!report.contains("Label skip"));
        assert!(!report.contains("Label cancel"));
        assert_eq!(
            std::fs::read_to_string(directory.path().join("output.log")).unwrap(),
            raw
        );
    }
}
