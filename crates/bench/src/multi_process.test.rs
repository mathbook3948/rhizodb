use super::*;
use crate::scale::Scale;

#[test]
fn a_tiny_multi_process_run_measures_both_opens() {
    let dir =
        std::env::temp_dir().join(format!("rhizodb-multi-process-test-{}", std::process::id()));
    let data = Dataset::generate(7, Scale::Tiny.plan());
    let report = run_multi_process(&dir, &data, 2).unwrap();
    fs::remove_dir_all(&dir).unwrap();
    for figures in [&report.alone, &report.multi_process] {
        assert!(figures.commit_p99 >= figures.commit_p50);
        assert!(figures.commit_p50 > Duration::ZERO);
        assert!(figures.reads_per_second > 0.0);
    }
    let table = multi_process_table(&report);
    assert!(table.contains("multi-process"));
    let document = multi_process_json(&report, json!({"scale": "tiny"}));
    assert!(document["alone"]["reads_per_second"].as_f64().unwrap() > 0.0);
}
