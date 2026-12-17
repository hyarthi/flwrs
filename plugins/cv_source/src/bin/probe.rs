//! `flwrs-cv-source-probe`: the package's probe (`docs/probes.md`). Asks
//! ONNX Runtime which devices its execution providers offer on this machine
//! and prints them as accelerators (`ort-gpu`, `ort-npu`, `ort-<provider>`),
//! which the launch-args schema's `x-flwrs-requires` names: the server then
//! knows which `execution.device` and `provider` values can run here. Loads
//! no model; a build without ONNX Runtime reports nothing.

fn main() {
    let mut report = serde_json::json!({"version": 1, "capabilities": {}});
    match flwrs_cv_source::backend::ort_accelerators() {
        Ok(found) if !found.is_empty() => {
            report["capabilities"]["accelerators"] = serde_json::json!(found);
        }
        Ok(_) => {}
        Err(e) => report["warnings"] = serde_json::json!([format!("ONNX Runtime: {e}")]),
    }
    println!("{report}");
}
