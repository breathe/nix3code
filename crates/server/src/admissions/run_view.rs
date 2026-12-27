//! A bounded projection of project-controlled evidence. No free text, paths,
//! command output, resource identifiers or process identities cross this boundary.
use super::{Error, Result, run_id, step_name, step_state};
use serde_json::{Value, json};

fn name(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| step_name(s))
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
    if let Some(code) = v["cause"].as_str().filter(|s| {
        !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
    }) {
        row["cause"] = json!(code);
    }
    let out = &v["output"];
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
