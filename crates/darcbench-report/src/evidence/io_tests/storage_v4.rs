use super::*;

/// Synthetic Quick calibration for v4. The mixed ramp contributes 16
/// writes, probes contribute 6, 4, 4, then 5 warm-up and 21 measured.
pub(crate) fn storage_v4() -> ModuleResult {
    let mut m = bound_storage_at(100, "4.0.0");
    m.context["plan"]["calibration_policy"] = json!("median_of_three_v1");
    let mut spent = 512_u64 << 20;
    for (key, row) in m.context["io_counts"].as_object_mut().unwrap() {
        let tail = row["p99_rank"].is_number();
        let n = row["operations_per_repetition"].as_u64().unwrap();
        let batch = if tail { 16 } else { n };
        let time = if tail { 64_000_000 } else { 200_000_000 };
        let total = 64 + 3 * batch + 6 * n;
        let writes = if key.contains("mixed") {
            56
        } else if key.contains("read") {
            0
        } else {
            total
        };
        let bytes = writes
            * if key.starts_with("sequential") {
                1 << 20
            } else {
                4096
            };
        row["ramp_elapsed_ns"] = json!(1_000_000);
        row["probe_count"] = json!(3);
        row["probe_batches"] = json!([batch, batch, batch]);
        row["probe_elapsed_ns"] = json!([time, time, time]);
        row["repetition_selection"] = if tail {
            json!("tail_floor")
        } else {
            json!("target")
        };
        row["probe_operations"] = json!(3 * batch);
        row["operations_all_phases"] = json!(total);
        row["writes_all_phases"] = json!(writes);
        row["logical_write_bytes"] = json!(bytes);
        spent += bytes;
    }
    m.context["logical_write_bytes"] = json!(spent);
    m
}

#[test]
fn storage_v4_charges_every_clock_and_replays_the_selection() {
    let mut m = storage_v4();
    let key = "random_read_4k.qd1";
    assert_eq!(
        crate::evidence::calibration_floor_ms(&m, key, Profile::Quick),
        Some(193.0)
    );
    // 48 primary observations, eight ramps, six ordinary groups,
    // and two tail groups. The ten derived times cost no extra.
    m.duration_ms = 4800.0 + 8.0 + 6.0 * 600.0 + 2.0 * 192.0;
    inspect(&m).unwrap();
    m.context["io_counts"][key]["probe_elapsed_ns"][0] = json!(1_600_000_000);
    assert_eq!(inspect(&m).unwrap_err().field, "duration_ms");
    m.duration_ms += 1536.0;
    inspect(&m).unwrap();
    m.context["io_counts"][key]["probe_elapsed_ns"][1] = json!(1_600_000_000);
    m.duration_ms += 1536.0;
    assert_eq!(
        inspect(&m).unwrap_err().field,
        "context.io_counts.calibration"
    );
}

#[test]
fn storage_v4_rejects_inconsistent_clocks_steps_and_coverage_in_either_direction() {
    let source = storage_v4();
    for key in ["random_read_4k.qd1", "random_write_4k.qd1"] {
        for (path, value) in [
            ("/repetition_selection", json!("target")),
            ("/probe_elapsed_ns", Value::Null),
            ("/probe_elapsed_ns", json!([64_000_000, 64_000_000])),
            ("/probe_elapsed_ns", json!([1, 2, 3])),
            ("/probe_elapsed_ns/0", json!(0)),
            ("/probe_elapsed_ns/2", json!(u64::MAX)),
            ("/ramp_elapsed_ns", json!(0)),
            ("/ramp_elapsed_ns", json!(1.5)),
            ("/probe_count", json!(u64::MAX)),
            ("/probe_batches/2", json!(17)),
            ("/probe_operations", json!(u64::MAX)),
            ("/phase_operation_limit", json!(u64::MAX)),
            ("/budget_limited", json!(true)),
            ("/operations_all_phases", json!(u64::MAX)),
            ("/p99_rank", json!(100)),
        ] {
            let mut bad = source.clone();
            *bad.context["io_counts"][key].pointer_mut(path).unwrap() = value;
            assert!(inspect(&bad).is_err(), "{key} {path}");
        }
    }
    let mut wrong = source;
    wrong.context["plan"]["calibration_policy"] = json!("median_of_three_v2");
    assert_eq!(inspect(&wrong).unwrap_err().field, "context.plan");
}

#[test]
fn storage_v4_requires_the_exact_next_full_group() {
    let mut m = storage_v4();
    let key = "random_read_4k.qd1";
    let row = &mut m.context["io_counts"][key];
    row["probe_count"] = json!(6);
    row["probe_batches"] = json!([16, 16, 16, 32, 32, 32]);
    row["probe_elapsed_ns"] =
        json!([25_000_000, 25_000_000, 25_000_000, 64_000_000, 64_000_000, 64_000_000]);
    row["repetition_selection"] = json!("target");
    row["probe_operations"] = json!(144);
    row["operations_all_phases"] = json!(808);
    inspect(&m).unwrap();
    for times in [
        [50_000_000, 50_000_000, 25_000_000], // should already stop
        [20_000_000, 20_000_000, 25_000_000], // should grow to 40
    ] {
        let mut bad = m.clone();
        for (i, t) in times.iter().enumerate() {
            bad.context["io_counts"][key]["probe_elapsed_ns"][i] = json!(t);
        }
        assert_eq!(
            inspect(&bad).unwrap_err().field,
            "context.io_counts.calibration"
        );
    }
}
