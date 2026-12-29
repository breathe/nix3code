//! A bounded projection of project-controlled evidence. No free text, paths,
//! command output, resource identifiers or process identities cross this boundary.
use super::{Error, Result, run_id, step_name, step_state};
use serde_json::{Value, json};

fn name(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| step_name(s))
}

// Only observed wall time bounds coverage. Concurrent work across cores can
// consume more CPU seconds than the elapsed interval. Never sum across steps.
fn machine_activity(v: &Value) -> Option<Value> {
    let duration = v["step_seconds"].as_f64()?;
    let covered = v["covered_seconds"].as_f64()?;
    if covered <= 0. || covered > duration {
        return None;
    }
    let cpu = |key: &str| v["cpu_seconds"][key].as_f64().filter(|n| *n >= 0.);
    let mut activity = json!({
        "step_seconds":duration, "covered_seconds":covered,
        "cpu_seconds":{
            "step":cpu("step")?,
            "rest_of_run":cpu("rest_of_run")?,
            "outside_run":cpu("outside_run")?,
        }
    });
    // The reader may be on another machine. Never fill gaps from this host.
    if let Some(count) = v["processors"].as_u64().filter(|n| *n > 0) {
        activity["processors"] = json!(count);
    }
    // Build each group from numeric fields only. The same record can contain
    // a host-wide inventory of programs outside this thread's domain.
    let memory = &v["memory"];
    if let (Some(total), Some(peak), Some(moved), Some(returned)) = (
        memory["total_bytes"].as_u64(),
        memory["used_peak_bytes"].as_u64(),
        memory["moved_out_bytes"].as_u64(),
        memory["returned_bytes"].as_u64(),
    ) && total > 0
        && peak <= total
    {
        activity["memory"] = json!({"total_bytes":total,"used_peak_bytes":peak,
            "moved_out_bytes":moved,"returned_bytes":returned});
        if let Some(wait) = memory["waited_seconds"].as_f64().filter(|n| *n >= 0.) {
            activity["memory"]["waited_seconds"] = json!(wait);
        }
    }
    if let (Some(read), Some(written)) = (
        v["disk"]["read_bytes"].as_u64(),
        v["disk"]["written_bytes"].as_u64(),
    ) {
        activity["disk"] = json!({"read_bytes":read,"written_bytes":written});
    }
    if let (Some(busy), Some(readings)) = (v["gpu"]["busy"].as_f64(), v["gpu"]["readings"].as_u64())
        && (0.0..=1.0).contains(&busy)
        && readings > 0
    {
        activity["gpu"] = json!({"busy":busy,"readings":readings});
    }
    Some(activity)
}

fn step(v: &Value) -> Option<Value> {
    let mut row = json!({"step":name(&v["step"])?, "record":v["record"].as_str()?});
    match v["record"].as_str()? {
        "pending" | "unread" => return Some(row),
        "read" => (),
        _ => return None,
    }
    let state = step_state(&v["state"])?;
    row["state"] = json!(state);
    if matches!(state, "Blocked" | "NotStarted")
        && let Some(producer) = name(&v["producer"])
    {
        row["producer"] = json!(producer);
    }
    if let Some(code) = v["cause"].as_str().filter(|s| {
        !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
    }) {
        row["cause"] = json!(code);
    }
    let out = &v["output"];
    if state != "Reused"
        && let Some(activity) = machine_activity(&out["machine_activity"])
    {
        row["machine_activity"] = activity;
    }
    if state == "Reused"
        && let Some(id) = out["reuse"]["run"].as_str().filter(|s| run_id(s))
    {
        row["reused_from_run"] = json!(id);
    }
    if let Some(inputs) = out["consumes"].as_object() {
        let producers: Vec<_> = inputs
            .values()
            .filter_map(|i| name(&i["check"]))
            .take(8)
            .collect();
        row["inputs"] = json!(producers);
        row["inputs_incomplete"] = json!(inputs.len() != producers.len());
    }
    let schedule = &out["scheduled"];
    if let Some(seconds) = schedule["waited_seconds"].as_f64().filter(|n| *n >= 0.) {
        row["waited_seconds"] = json!(seconds);
    }
    if let Some(waits) = schedule["waited_for"].as_array() {
        let reasons: Vec<_> = waits
            .iter()
            .take(8)
            .map(|w| match w["for"].as_str() {
                Some("resource") => json!({"for":"resource","held_by":name(&w["held_by"])}),
                Some("step") => json!({"for":"step","step":name(&w["step"])}),
                Some("capacity" | "alone") => json!({"for":w["for"]}),
                _ => json!({"for":"unknown"}),
            })
            .collect();
        row["waited_for"] = json!(reasons);
        row["waits_truncated"] = json!(waits.len() > 8);
    }
    if let Some(loans) = out["borrows"]["not_returned"].as_array() {
        row["not_returned_at_handoff"] = json!(loans.len());
    }
    let usage = &out["usage"];
    if state != "Reused" && usage.is_object() {
        let seconds = |key: &str| usage[key].as_f64().filter(|n| *n >= 0.);
        row["tree_usage"] = json!({
            "user_seconds":seconds("user_seconds"), "system_seconds":seconds("system_seconds"),
            "memory_peak_bytes":usage["memory_peak_bytes"].as_u64(),
            "whole":usage["whole"].as_bool(),
            "covered":usage["covered"].as_f64().filter(|n| (0.0..=1.0).contains(n)),
        });
    }
    let s = &out["supervision"];
    if state != "Reused" && s.is_object() {
        row["supervision"] = json!({
            "reason":s["reason"].as_str().filter(|v| matches!(*v,"exited"|"timed_out"|"interrupted")),
            "containment": s["containment"].as_str().filter(|v| matches!(*v,"group"|"followed"|"service_manager")),
            "strays":s["strays"].as_bool(), "gone":s["gone"].as_bool(),
            "outside_count":s["outside"].as_array().map(Vec::len),
        });
    }
    Some(row)
}

#[test]
fn machine_counters_omit_unavailable_groups_and_program_identities() {
    let mut v = json!({"step_seconds":3,"covered_seconds":2,
        "cpu_seconds":{"step":0,"rest_of_run":1,"outside_run":2},
        "memory":{"total_bytes":100,"used_peak_bytes":80,"moved_out_bytes":0,
                  "returned_bytes":0,"waited_seconds":0.25,"label":"private"},
        "disk":{"read_bytes":0,"written_bytes":42,"path":"private"},
        "gpu":{"busy":0.25,"readings":3,"device":"private"},
        "other_programs":{"most":[{"name":"private"}]}});
    let projected = machine_activity(&v).unwrap();
    assert!(!projected.to_string().contains("private"));
    assert!(projected.get("other_programs").is_none());
    assert_eq!(projected["disk"]["read_bytes"], 0);
    assert_eq!(projected["memory"]["waited_seconds"], 0.25);
    assert_eq!(projected["gpu"]["readings"], 3);
    assert!(projected.get("processors").is_none());
    for invalid in [json!(0), json!(-1), json!(1.5), json!("16")] {
        v["processors"] = invalid;
        assert_eq!(machine_activity(&v).unwrap(), projected);
    }
    v["processors"] = json!(16);
    assert_eq!(machine_activity(&v).unwrap()["processors"], 16);
    v["memory"]["used_peak_bytes"] = json!(101);
    v["disk"]["read_bytes"] = Value::Null;
    v["gpu"]["busy"] = json!(1.1);
    let partial = machine_activity(&v).unwrap();
    for key in ["memory", "disk", "gpu"] {
        assert!(partial.get(key).is_none());
    }
}

#[test]
fn idle_step_can_overlap_other_work_without_covering_the_entire_step() {
    let activity = json!({"step_seconds":10,"covered_seconds":2,
        "cpu_seconds":{"step":0,"rest_of_run":1,"outside_run":6,"processes":["private"]}});
    let mut record = json!({"record":"read","step":"idle","state":"Succeeded",
        "output":{"machine_activity":activity,"machine":{"waited_seconds":1}}});
    let row = step(&record).unwrap();
    assert_eq!(row["machine_activity"]["cpu_seconds"]["outside_run"], 6.);
    assert_eq!(row["machine_activity"]["cpu_seconds"]["step"], 0.);
    assert_eq!(row["machine_activity"]["covered_seconds"], 2.);
    assert!(!row.to_string().contains("private"));
    for (path, bad) in [
        ("/covered_seconds", json!(0)),
        ("/covered_seconds", json!(11)),
        ("/cpu_seconds/outside_run", Value::Null),
        ("/cpu_seconds/step", json!(-1)),
    ] {
        let mut changed = activity.clone();
        *changed.pointer_mut(path).unwrap() = bad;
        assert!(machine_activity(&changed).is_none());
    }
    record["state"] = json!("Reused");
    assert!(step(&record).unwrap().get("machine_activity").is_none());
    record["state"] = json!("Succeeded");
    record["output"]["machine_activity"] = Value::Null;
    assert!(step(&record).unwrap().get("machine_activity").is_none());
}

pub(super) fn summary(v: &Value, run: &str, task: &str, target: &str) -> Result<Value> {
    let invalid = || Error::Invalid("unrecognized Provable run or mismatched admission".into());
    if v["schema"] != "provable.run_shown.v1"
        || v["run"] != run
        || v["attempt"]["name"] != task
        || v["attempt"]["target"] != target
        || !matches!(
            v["state"].as_str(),
            Some("beginning" | "running" | "ended" | "cut_short" | "stopped")
        )
    {
        return Err(invalid());
    }
    let steps = v["steps"].as_array().ok_or_else(invalid)?;
    // Keep failed and uncertain results visible even after a large successful family.
    let priority = |s: &&Value| matches!(s["state"].as_str(), Some("Failed" | "Uncertain"));
    let rows: Vec<_> = steps
        .iter()
        .filter(priority)
        .chain(steps.iter().filter(|s| !priority(s)))
        .take(64)
        .map(|s| step(s).ok_or_else(invalid))
        .collect::<Result<_>>()?;
    Ok(
        json!({"available":true,"run":run,"state":v["state"],"steps":rows,"omitted":steps.len()-rows.len()}),
    )
}
