use std::env;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Serialize, Deserialize, Clone)]
struct Percentiles {
    #[serde(deserialize_with = "nan_if_null")]
    avg: f64,
    #[serde(deserialize_with = "nan_if_null")]
    min: f64,
    #[serde(deserialize_with = "nan_if_null")]
    p50: f64,
    #[serde(deserialize_with = "nan_if_null")]
    p75: f64,
    #[serde(deserialize_with = "nan_if_null")]
    p90: f64,
    #[serde(deserialize_with = "nan_if_null")]
    p95: f64,
    #[serde(deserialize_with = "nan_if_null")]
    p99: f64,
    #[serde(deserialize_with = "nan_if_null")]
    p99_9: f64,
    #[serde(deserialize_with = "nan_if_null")]
    max: f64,
}

fn nan_if_null<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
    Ok(Option::<f64>::deserialize(deserializer)?.unwrap_or(f64::NAN))
}

fn fmt_f(value: f64, decimals: usize) -> String {
    if !value.is_finite() {
        "n/a".to_string()
    } else {
        format!("{:.*}", decimals, value)
    }
}

fn ms(value: f64) -> String {
    fmt_f(value, 3)
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
struct PlanShape {
    fetches: u64,
    subgraphs: u64,
    depth: u64,
}

#[derive(Serialize, Deserialize, Clone)]
struct PlanningTierStats {
    tier: String,
    overhead: Percentiles,
    cold: Percentiles,
    warm: Percentiles,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plan: Option<PlanShape>,
}

#[derive(Serialize, Deserialize, Clone)]
struct PlanningStats {
    success_rate: f64,
    tiers: Vec<PlanningTierStats>,
}

#[derive(Clone, Copy, PartialEq)]
enum PlanningScenario {
    Default,
    Large,
}

impl PlanningScenario {
    fn from_arg(arg: Option<&String>) -> Self {
        match arg.map(|s| s.as_str()) {
            Some("large") => PlanningScenario::Large,
            _ => PlanningScenario::Default,
        }
    }

    fn summary_file(self) -> &'static str {
        match self {
            PlanningScenario::Default => "k6_planning_summary.json",
            PlanningScenario::Large => "k6_planning_large_summary.json",
        }
    }

    fn stats_file(self) -> &'static str {
        match self {
            PlanningScenario::Default => "planning_stats.json",
            PlanningScenario::Large => "planning_large_stats.json",
        }
    }

    fn title(self) -> &'static str {
        match self {
            PlanningScenario::Default => "Query planning (4 subgraphs)",
            PlanningScenario::Large => "Query planning (80 subgraphs)",
        }
    }
}

struct SampleSummary {
    median: f64,
    stddev: f64,
}

fn main() {
    let args: Vec<String> = env::args().collect();
    match args.get(1).map(|s| s.as_str()) {
        Some("planning-report") if args.len() >= 3 => {
            planning_report(&args[2], PlanningScenario::from_arg(args.get(3)))
        }
        Some("planning-summary") if args.len() >= 3 => {
            planning_summary(&args[2], PlanningScenario::from_arg(args.get(3)))
        }
        Some("compare-planning") if args.len() >= 5 => compare_planning(
            &args[2],
            &args[3],
            &args[4],
            PlanningScenario::from_arg(args.get(5)),
        ),
        _ => {
            eprintln!("Usage:");
            eprintln!("  report planning-report <profile-dir> [default|large]");
            eprintln!("  report planning-summary <results-dir> [default|large]");
            eprintln!(
                "  report compare-planning <results-dir> <baseline-name> <candidate-name> [default|large]"
            );
            std::process::exit(1);
        }
    }
}

fn read_file(filepath: &str) -> String {
    std::fs::read_to_string(filepath).unwrap_or_else(|e| panic!("Unable to read {filepath}: {e}"))
}

fn metric_f64(metrics: &serde_json::Map<String, Value>, name: &str, stat: &str) -> f64 {
    metrics
        .get(name)
        .and_then(|m| m.get("values"))
        .and_then(|v| v.get(stat))
        .and_then(|v| v.as_f64())
        .unwrap_or(f64::NAN)
}

fn summarize_samples(samples: &[f64]) -> Option<SampleSummary> {
    let mut vals: Vec<f64> = samples.iter().copied().filter(|v| v.is_finite()).collect();
    if vals.is_empty() {
        return None;
    }
    vals.sort_by(|a, b| a.total_cmp(b));
    let n = vals.len();
    let median = if n % 2 == 1 {
        vals[n / 2]
    } else {
        (vals[n / 2 - 1] + vals[n / 2]) / 2.0
    };
    let mean = vals.iter().sum::<f64>() / (n as f64);
    let variance = if n > 1 {
        vals.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / ((n - 1) as f64)
    } else {
        0.0
    };
    Some(SampleSummary {
        median,
        stddev: variance.sqrt(),
    })
}

fn collect_round_dirs(dir: &str) -> Vec<(usize, PathBuf)> {
    let mut rounds = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(num_str) = name.strip_prefix("round-") {
                if let Ok(num) = num_str.parse::<usize>() {
                    if entry.metadata().map(|m| m.is_dir()).unwrap_or(false) {
                        rounds.push((num, entry.path()));
                    }
                }
            }
        }
    }
    rounds.sort_by_key(|(n, _)| *n);
    rounds
}

fn load_arm_planning_stats(
    dir: &str,
    arm_name: &str,
    scenario: PlanningScenario,
) -> Vec<(usize, PlanningStats)> {
    let rounds = collect_round_dirs(dir);
    let mut out = Vec::new();
    if !rounds.is_empty() {
        for (round_num, round_path) in rounds {
            let stats_path = round_path.join(arm_name).join(scenario.stats_file());
            if let Ok(raw) = std::fs::read_to_string(&stats_path) {
                if let Ok(s) = serde_json::from_str::<PlanningStats>(&raw) {
                    out.push((round_num, s));
                }
            }
        }
    } else {
        let stats_path = Path::new(dir).join(arm_name).join(scenario.stats_file());
        if let Ok(raw) = std::fs::read_to_string(&stats_path) {
            if let Ok(s) = serde_json::from_str::<PlanningStats>(&raw) {
                out.push((1, s));
            }
        }
    }
    out
}

fn best_plan_for_tier(runs: &[(usize, PlanningStats)], tier: &str) -> Option<PlanShape> {
    runs.iter()
        .filter_map(|(_, ps)| ps.tiers.iter().find(|t| t.tier == tier)?.plan)
        .min_by_key(|p| (p.depth, p.fetches, p.subgraphs))
}

fn compare_planning(
    dir: &str,
    baseline_name: &str,
    candidate_name: &str,
    scenario: PlanningScenario,
) {
    let base_runs = load_arm_planning_stats(dir, baseline_name, scenario);
    let cand_runs = load_arm_planning_stats(dir, candidate_name, scenario);

    if base_runs.is_empty() || cand_runs.is_empty() {
        eprintln!(
            "Unable to find {} for '{}' and '{}' under {}",
            scenario.stats_file(),
            baseline_name,
            candidate_name,
            dir
        );
        std::process::exit(1);
    }

    let rounds = base_runs.len().max(cand_runs.len());
    let tiers: Vec<String> = base_runs[0].1.tiers.iter().map(|t| t.tier.clone()).collect();

    println!(
        "### A/B Planning Comparison ({}): `{}` vs `{}` ({} round{})",
        scenario.title(),
        baseline_name,
        candidate_name,
        rounds,
        if rounds == 1 { "" } else { "s" }
    );
    println!();
    if rounds > 1 {
        println!(
            "| Tier | Metric | {} (ms, median ± sd) | {} (ms, median ± sd) | Delta | Verdict |",
            baseline_name, candidate_name
        );
    } else {
        println!(
            "| Tier | Metric | {} (ms) | {} (ms) | Delta | Verdict |",
            baseline_name, candidate_name
        );
    }
    println!("| --- | --- | ---: | ---: | ---: | --- |");

    for tier in &tiers {
        let metric_defs: &[(&str, fn(&PlanningTierStats) -> f64)] = &[
            ("overhead p50", |t| t.overhead.p50),
            ("overhead p90", |t| t.overhead.p90),
            ("overhead p95", |t| t.overhead.p95),
            ("overhead p99", |t| t.overhead.p99),
            ("warm p50", |t| t.warm.p50),
            ("cold p50", |t| t.cold.p50),
        ];

        for &(m_label, extract) in metric_defs {
            let b_vals: Vec<f64> = base_runs
                .iter()
                .filter_map(|(_, ps)| ps.tiers.iter().find(|t| &t.tier == tier).map(extract))
                .collect();
            let c_vals: Vec<f64> = cand_runs
                .iter()
                .filter_map(|(_, ps)| ps.tiers.iter().find(|t| &t.tier == tier).map(extract))
                .collect();
            let (Some(b_sum), Some(c_sum)) =
                (summarize_samples(&b_vals), summarize_samples(&c_vals))
            else {
                continue;
            };
            let delta_abs = c_sum.median - b_sum.median;
            let delta_pct = if b_sum.median.abs() > 1e-12 {
                (delta_abs / b_sum.median) * 100.0
            } else {
                0.0
            };
            let verdict = if delta_pct <= -0.5 {
                "better"
            } else if delta_pct >= 0.5 {
                "worse"
            } else {
                "~same"
            };
            let b_col = if rounds > 1 {
                format!("{} ± {}", ms(b_sum.median), ms(b_sum.stddev))
            } else {
                ms(b_sum.median)
            };
            let c_col = if rounds > 1 {
                format!("{} ± {}", ms(c_sum.median), ms(c_sum.stddev))
            } else {
                ms(c_sum.median)
            };
            println!(
                "| {} | {} | {} | {} | {:+.3} ({:+.2}%) | {} |",
                tier, m_label, b_col, c_col, delta_abs, delta_pct, verdict
            );
        }
    }

    let plan_rows: Vec<(&str, Option<PlanShape>, Option<PlanShape>)> = tiers
        .iter()
        .map(|tier| {
            (
                tier.as_str(),
                best_plan_for_tier(&base_runs, tier),
                best_plan_for_tier(&cand_runs, tier),
            )
        })
        .filter(|(_, b, c)| b.is_some() || c.is_some())
        .collect();

    if !plan_rows.is_empty() {
        println!();
        println!("#### Plan quality (observed from subgraphs)");
        println!();
        println!(
            "| Tier | {} (steps / fetches / subgraphs) | {} (steps / fetches / subgraphs) |",
            baseline_name, candidate_name
        );
        println!("| --- | ---: | ---: |");
        let fmt_plan = |p: Option<PlanShape>| match p {
            Some(s) => format!("{} / {} / {}", s.depth, s.fetches, s.subgraphs),
            None => "n/a".to_string(),
        };
        for (tier, b_plan, c_plan) in plan_rows {
            println!("| {} | {} | {} |", tier, fmt_plan(b_plan), fmt_plan(c_plan));
        }
    }
}

fn planning_report(dir: &str, scenario: PlanningScenario) {
    let raw = read_file(&format!("{dir}/{}", scenario.summary_file()));
    let summary: Value = serde_json::from_str(&raw)
        .unwrap_or_else(|e| panic!("Unable to parse {}: {e}", scenario.summary_file()));
    let metrics = summary
        .get("metrics")
        .and_then(|v| v.as_object())
        .expect("Missing metrics in planning summary");

    let percentiles = |name: &str| Percentiles {
        avg: metric_f64(metrics, name, "avg"),
        min: metric_f64(metrics, name, "min"),
        p50: metric_f64(metrics, name, "med"),
        p75: metric_f64(metrics, name, "p(75)"),
        p90: metric_f64(metrics, name, "p(90)"),
        p95: metric_f64(metrics, name, "p(95)"),
        p99: metric_f64(metrics, name, "p(99)"),
        p99_9: metric_f64(metrics, name, "p(99.9)"),
        max: metric_f64(metrics, name, "max"),
    };

    let plan = |tier: &str| -> Option<PlanShape> {
        let p = summary.get("plans")?.get(tier)?;
        Some(PlanShape {
            fetches: p.get("fetches")?.as_u64()?,
            subgraphs: p.get("subgraphs")?.as_u64()?,
            depth: p.get("depth")?.as_u64()?,
        })
    };

    let tiers = summary
        .get("tiers")
        .and_then(|v| v.as_array())
        .expect("Missing tiers in planning summary")
        .iter()
        .map(|t| {
            let tier = t.as_str().unwrap().to_string();
            PlanningTierStats {
                plan: plan(&tier),
                overhead: percentiles(&format!("planning_{tier}_overhead")),
                cold: percentiles(&format!("planning_{tier}_cold")),
                warm: percentiles(&format!("planning_{tier}_warm")),
                tier,
            }
        })
        .collect();

    let stats = PlanningStats {
        success_rate: metric_f64(metrics, "success_rate", "rate"),
        tiers,
    };

    std::fs::write(
        format!("{dir}/{}", scenario.stats_file()),
        serde_json::to_string_pretty(&stats).unwrap(),
    )
    .unwrap_or_else(|e| panic!("Unable to write {}: {e}", scenario.stats_file()));

    let name = Path::new(dir)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    print_planning_tables(vec![(name, stats)], scenario);
}

fn planning_summary(dir: &str, scenario: PlanningScenario) {
    let mut reports: Vec<(String, PlanningStats)> = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        if !entry.metadata().map(|m| m.is_dir()).unwrap_or(false) {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(entry.path().join(scenario.stats_file())) else {
            continue;
        };
        let stats: PlanningStats = serde_json::from_str(&raw).unwrap();
        let name = entry.file_name().to_string_lossy().into_owned();
        reports.push((name, stats));
    }

    print_planning_tables(reports, scenario);
}

fn print_planning_tables(reports: Vec<(String, PlanningStats)>, scenario: PlanningScenario) {
    let Some((_, first)) = reports.first() else {
        eprintln!("No {} found", scenario.stats_file());
        return;
    };
    let tiers: Vec<String> = first.tiers.iter().map(|t| t.tier.clone()).collect();

    for tier in tiers {
        let mut rows: Vec<(&str, &PlanningTierStats, f64)> = reports
            .iter()
            .filter_map(|(name, stats)| {
                stats
                    .tiers
                    .iter()
                    .find(|t| t.tier == tier)
                    .map(|t| (name.as_str(), t, stats.success_rate))
            })
            .collect();
        rows.sort_by(|a, b| a.1.overhead.p50.total_cmp(&b.1.overhead.p50));

        println!("### {}: `{}` query", scenario.title(), tier);
        println!();
        println!("Planning overhead (cold - warm), in ms:");
        println!();
        println!("| Profile | p50 | p75 | p90 | p95 | p99 | p99.9 | max | Cold p50 | Cold p99 | Warm p50 | Warm p99 | Success (%) |");
        println!("| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |");
        for (name, t, success_rate) in rows {
            let o = &t.overhead;
            println!(
                "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {:.2} |",
                name,
                ms(o.p50),
                ms(o.p75),
                ms(o.p90),
                ms(o.p95),
                ms(o.p99),
                ms(o.p99_9),
                ms(o.max),
                ms(t.cold.p50),
                ms(t.cold.p99),
                ms(t.warm.p50),
                ms(t.warm.p99),
                success_rate * 100.0
            );
        }
        println!();

        let mut plans: Vec<(&str, PlanShape, f64)> = reports
            .iter()
            .filter_map(|(name, stats)| {
                let t = stats.tiers.iter().find(|t| t.tier == tier)?;
                Some((name.as_str(), t.plan?, t.overhead.p50))
            })
            .collect();
        if plans.is_empty() {
            continue;
        }
        plans.sort_by(|a, b| {
            (a.1.depth, a.1.fetches)
                .cmp(&(b.1.depth, b.1.fetches))
                .then(a.2.total_cmp(&b.2))
        });

        println!("Plan quality (observed from subgraphs):");
        println!();
        println!("| Profile | Sequential steps | Subgraph fetches | Subgraphs | Planning overhead p50 (ms) |");
        println!("| --- | ---: | ---: | ---: | ---: |");
        for (name, plan, overhead) in plans {
            println!(
                "| {} | {} | {} | {} | {} |",
                name,
                plan.depth,
                plan.fetches,
                plan.subgraphs,
                ms(overhead)
            );
        }
        println!();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summarizes_samples_with_median_and_stddev() {
        let s = summarize_samples(&[3.0, 1.0, 2.0, f64::NAN]).unwrap();
        assert!((s.median - 2.0).abs() < 1e-9);
        assert!((s.stddev - 1.0).abs() < 1e-9);

        let even = summarize_samples(&[10.0, 20.0, 30.0, 40.0]).unwrap();
        assert!((even.median - 25.0).abs() < 1e-9);
    }

    #[test]
    fn selects_shallowest_plan_shape() {
        let mk_tier = |depth, fetches, subgraphs| PlanningTierStats {
            tier: "complex".to_string(),
            overhead: Percentiles {
                avg: 1.0,
                min: 0.5,
                p50: 1.0,
                p75: 1.1,
                p90: 1.2,
                p95: 1.3,
                p99: 1.5,
                p99_9: 1.8,
                max: 2.0,
            },
            cold: Percentiles {
                avg: 2.0,
                min: 1.5,
                p50: 2.0,
                p75: 2.1,
                p90: 2.2,
                p95: 2.3,
                p99: 2.5,
                p99_9: 2.8,
                max: 3.0,
            },
            warm: Percentiles {
                avg: 1.0,
                min: 0.9,
                p50: 1.0,
                p75: 1.0,
                p90: 1.0,
                p95: 1.0,
                p99: 1.0,
                p99_9: 1.0,
                max: 1.0,
            },
            plan: Some(PlanShape {
                fetches,
                subgraphs,
                depth,
            }),
        };

        let runs = vec![
            (
                1,
                PlanningStats {
                    success_rate: 1.0,
                    tiers: vec![mk_tier(5, 10, 4)],
                },
            ),
            (
                2,
                PlanningStats {
                    success_rate: 1.0,
                    tiers: vec![mk_tier(4, 9, 4)],
                },
            ),
        ];

        assert_eq!(
            best_plan_for_tier(&runs, "complex"),
            Some(PlanShape {
                fetches: 9,
                subgraphs: 4,
                depth: 4,
            })
        );
    }
}
