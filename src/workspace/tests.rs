use super::*;

#[test]
fn partial_clean_failure_reports_error_and_keeps_evidence() {
    let t = crate::race::common::TempRepo::new();
    t.write("a", "base");
    t.commit_all("base");
    let repo = Repo::open(t.path()).unwrap();
    let agents = ["mock:pass".to_string(), "mock:pass".to_string()];
    crate::race::execute(&repo, &agents, "", None, None, None, None).unwrap();
    arm_failpoint("workspace-remove");
    let report = clean(&repo, Duration::ZERO, true).unwrap();
    assert_eq!(report.items.len(), 2);
    let failed: Vec<_> = report.items.iter().filter(|i| i.error.is_some()).collect();
    assert_eq!(failed.len(), 1);
    assert_eq!(report.items.iter().filter(|i| i.removed).count(), 1);
    let f = failed[0];
    assert!(!f.removed);
    assert!(f.path.exists());
    let reg = registry(&repo)
        .unwrap()
        .join(file_name(&f.run_id, f.attempt).unwrap());
    assert!(reg.exists());
    assert_eq!(
        crate::commands::clean_exit(
            report.applied,
            report
                .items
                .iter()
                .map(|i| (i.error.is_some(), i.eligible, i.removed))
        ),
        1
    );
    let retry = clean(&repo, Duration::ZERO, true).unwrap();
    assert!(retry.items.iter().all(|i| i.removed && i.error.is_none()));
}

#[test]
fn parses_plain_and_suffixed_durations() {
    assert_eq!(parse_age("30").unwrap(), Duration::from_secs(30));
    assert_eq!(parse_age("30s").unwrap(), Duration::from_secs(30));
    assert_eq!(parse_age("10m").unwrap(), Duration::from_secs(600));
    assert_eq!(parse_age("2h").unwrap(), Duration::from_secs(7200));
    assert_eq!(parse_age("7d").unwrap(), Duration::from_secs(604800));
    assert!(parse_age("").is_err());
    assert!(parse_age("abc").is_err());
    assert!(parse_age("-1").is_err());
}
