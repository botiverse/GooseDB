// Diagnostic run copied into a disposable worktree of the reviewed PR revision.
use std::collections::BTreeMap;
use std::sync::Arc;

use goose_dataframe::SessionContext;
use goose_exec::metrics::shuffle::ShuffleMetric;
use goose_exec::{ExecutionConfig, ExecutionMode, PhysicalPlan};
use goose_io::write_parquet_file;
use goose_ir::{DataType, Field, JoinType, Partitioning, ScalarValue, Schema};
use goose_test_utils::fixtures::{concat_batches_to_rows, TestDir, TestWorkerCluster};
use goose_test_utils::sql_fixture::SqlFixture;
use goose_vector::{RowVector, Vector};
use serde_json::json;

#[test]
fn mark_resources() {
    const GROUPS: usize = 2048;
    const SPLITS: usize = 8;
    const REPS: usize = 16;
    let root = TestDir::new("mark-resources");
    let schema = Arc::new(Schema::new(vec![
        Field::new("g", DataType::Int64, false),
        Field::new("v", DataType::Int64, true),
    ]));
    // Each binding has both a match and a NULL witness in different files.
    // Probe patterns cover match, miss with NULL witness, NULL probe and empty domain.
    let files = |inner: bool, skew: bool, shape: &str| {
        (0..SPLITS)
            .map(|split| {
                let mut groups = Vec::new();
                let mut values = Vec::new();
                for key in 0..GROUPS {
                    for r in 0..REPS {
                        let key = if skew && r >= 2 { 0 } else { key };
                        let (g, v) = if inner {
                            (key, (split != 1).then_some(r as i64))
                        } else {
                            match r % 4 {
                                0 => (key, Some(1)),
                                1 => (key, Some(30)),
                                2 => (key, None),
                                _ => (key + GROUPS, None),
                            }
                        };
                        groups.push(ScalarValue::Int64(g as i64));
                        values
                            .push(v.map_or(ScalarValue::Null(DataType::Int64), ScalarValue::Int64));
                    }
                }
                let columns = [groups, values].map(|values| {
                    Arc::new(Vector::from_scalars(&DataType::Int64, &values).unwrap())
                });
                let batch = RowVector::new(schema.clone(), columns.into()).unwrap();
                let path = root.join(format!(
                    "{shape}-{}-{split}.parquet",
                    if inner { "members" } else { "probes" }
                ));
                write_parquet_file(&path, &schema, &[batch], 2048).unwrap();
                path
            })
            .collect::<Vec<_>>()
    };
    let sql="SELECT m, COUNT(*) AS n FROM (SELECT o.v IN (SELECT i.v FROM members i WHERE i.g=o.g) AS m FROM probes o) t GROUP BY m ORDER BY m NULLS LAST";
    let n = (SPLITS * GROUPS * REPS) as i64;
    let expected = vec![
        vec![ScalarValue::Boolean(false), ScalarValue::Int64(n / 4)],
        vec![ScalarValue::Boolean(true), ScalarValue::Int64(n / 4)],
        vec![
            ScalarValue::Null(DataType::Boolean),
            ScalarValue::Int64(n / 2),
        ],
    ];
    let mut records = Vec::new();
    for (shape, skew) in [("uniform", false), ("skewed", true)] {
        let probes = files(false, skew, shape);
        let members = files(true, skew, shape);
        let hot_build_rows = SPLITS * if skew { GROUPS * (REPS - 2) + 2 } else { REPS };
        for (trial, threshold) in [0, u64::MAX, u64::MAX, 0].into_iter().enumerate() {
            let config = ExecutionConfig {
                broadcast_threshold_bytes: threshold,
                aqe_broadcast_join_threshold_bytes: 0,
                ..ExecutionConfig::default().with_num_drivers(2)
            };
            let workers =
                TestWorkerCluster::with_storage(2, &config, &goose_io::io_storage_provider());
            let mut ctx = SessionContext::with_config(config.with_execution_mode(
                ExecutionMode::DistributedTcp {
                    worker_addrs: workers.addresses().to_vec(),
                },
            ));
            ctx.register_parquet("members", members.clone()).unwrap();
            ctx.register_parquet("probes", probes.clone()).unwrap();
            let q = ctx.fixture_query(sql).unwrap();
            let physical = q.physical_plan().unwrap();
            let mut mark_count = 0;
            physical.visit(&mut |node| {
            if let PhysicalPlan::HashJoin {join_type:JoinType::LeftMarkIn,left,right,on,..}=node {
                mark_count+=1;
                if threshold==0 {
                    for (child,domain) in [(left,&on[0].0),(right,&on[0].1)] {
                        assert!(matches!(child.as_ref(),PhysicalPlan::Exchange{partitioning:Partitioning::Hash(keys,2),..} if keys.as_slice()==std::slice::from_ref(domain)));
                    }
                } else {
                    assert!(matches!(right.as_ref(),PhysicalPlan::Exchange{partitioning:Partitioning::Broadcast,..}));
                }
            }
        });
            assert_eq!(mark_count, 1);
            let (batches, profile) = q.collect_with_profile().unwrap();
            assert_eq!(
                concat_batches_to_rows(Arc::new(q.schema()), &batches).unwrap(),
                expected
            );
            let shuffle = profile.shuffle.as_ref().unwrap();
            assert!(profile.missing_shuffle_workers.is_empty());
            assert!(shuffle.omitted.is_empty());
            let mut bytes = 0;
            let mut peers = 0;
            let mut traces = Vec::new();
            for (edge, counters) in &shuffle.edges {
                let sent = counters
                    .get(&ShuffleMetric::SentWireBytes)
                    .copied()
                    .unwrap_or(0);
                bytes += sent;
                if edge.sender.zip(edge.receiver).is_some_and(|(s, r)| s != r) {
                    peers += sent;
                }
                if sent > 0 {
                    traces.push(json!({"exchange":edge.exchange,"sender":edge.sender,"receiver":edge.receiver,"sent_wire_bytes":sent}));
                }
            }
            let mut peak = BTreeMap::new();
            let mut stage_samples = Vec::new();
            for stage in &profile.stage_telemetry {
                for w in &stage.worker_samples {
                    let v = peak.entry(w.worker_addr.clone()).or_insert(0u64);
                    *v = (*v).max(w.peak_memory_bytes);
                    stage_samples.push(json!({
                        "stage_id": stage.stage_id, "worker": w.worker_addr, "peak_bytes": w.peak_memory_bytes,
                        "rows_out": w.rows_out, "spilled_bytes": w.spilled_bytes
                    }));
                }
            }
            assert_eq!(peak.len(), 2);
            assert!(peak.values().all(|v| *v > 0));
            assert!(bytes > 0);
            let max_peak = *peak.values().max().unwrap();
            let min_peak = *peak.values().min().unwrap();
            let median_peak = (min_peak as f64 + max_peak as f64) / 2.0;
            records.push(json!({
            "shape": shape, "trial": trial,
            "mode": if threshold == 0 { "domain_hash" } else { "broadcast" },
            "rows_per_side": n, "files_per_side": SPLITS, "groups": GROUPS,
            "hot_build_rows": hot_build_rows, "worker_threads": 2,
            "wall_ns": profile.total_wall_ns, "all_sent_wire_bytes": bytes,
            "identified_cross_worker_sent_wire_bytes": peers,
            "peak_stage_memory_per_worker_bytes": peak, "stage_samples": stage_samples,
            "max_worker_peak_bytes": max_peak, "median_worker_peak_bytes": median_peak,
            "max_over_median_worker_peak": max_peak as f64 / median_peak,
            "exchanges": traces, "answer_counts": [n/4,n/4,n/2], "physical_plan": physical.display_tree()
        }));
        }
    }
    std::fs::write(
        std::env::var_os("GOOSE_MARK_RESOURCE_REPORT").unwrap(),
        serde_json::to_vec_pretty(&records).unwrap(),
    )
    .unwrap();
}
