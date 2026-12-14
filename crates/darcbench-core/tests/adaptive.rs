//! Run the two real kernels with a small synthetic topology. This checks
//! evidence and sample accounting only. The timings are not reference data.
#![allow(clippy::expect_used)]
use darcbench_core::{
    cpu_mixed::CpuMixed, memory_bandwidth::MemoryBandwidth, module::NullReporter, BenchmarkModule,
    MachineFacts, ModuleParams,
};
use darcbench_protocol::{stats::summarize, Profile};

#[test]
fn each_metric_keeps_the_exact_batch_that_triggered_extension() {
    let mut params = ModuleParams::for_profile(Profile::Standard);
    params.target_rep_ms = 25;
    params.threads = 2;
    params.facts = MachineFacts {
        last_level_cache_bytes: Some(512 << 10),
        l2_cache_bytes: Some(128 << 10),
        available_bytes: Some(128 << 20),
        ..Default::default()
    };

    let cpu = CpuMixed::new();
    let memory = MemoryBandwidth::new();
    let modules: [(&dyn BenchmarkModule, usize); 2] = [(&cpu, 10), (&memory, 13)];
    for (module, count) in modules {
        let output = module.run(&params, &NullReporter::default()).expect("run");
        assert_eq!(output.metrics.len(), count);
        let policy = &output.context["sampling"];
        assert_eq!(policy["base_reps"], 7);
        assert_eq!(policy["max_reps"], 14);
        let extensions = policy["extended"].as_object().expect("extension log");
        let bound = module.manifest().stability_cv_bound;
        let mut extended = 0;
        for metric in &output.metrics {
            let values: Vec<_> = metric
                .samples
                .iter()
                .filter(|s| !s.warmup)
                .map(|s| s.value)
                .collect();
            let initial = summarize(&values[..7]).expect("first batch");
            let expand = initial.is_unstable(bound);
            assert_eq!(extensions.contains_key(&metric.key), expand);
            assert_eq!(values.len(), if expand { 14 } else { 7 });
            assert_eq!(metric.samples.len(), 2 + values.len());
            assert_eq!(metric.summary, summarize(&values).expect("all samples"));
            assert_eq!(metric.value, metric.summary.median);
            if expand {
                extended += 1;
            }
        }
        assert_eq!(extended, extensions.len());
        println!(
            "{}: {count} metrics, {extended} extended",
            module.manifest().id
        );
    }
}
