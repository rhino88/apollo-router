use std::collections::HashMap;
use std::env;
use std::path::Path;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Serialize, Deserialize, Clone)]
struct ProcSnapshot {
    timestamp_ms: u128,
    cpu_secs: f64,
    rss_kb: i64,
    pids: Vec<u32>,
}

#[derive(Serialize, Deserialize, Clone, Default)]
struct AllocStats {
    alloc_kb_per_req: f64,
    fresh_alloc_kb_per_req: f64,
    realloc_kb_per_req: f64,
    dealloc_kb_per_req: f64,
    alloc_mb_per_sec: f64,
    tracked_requests: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    jemalloc_allocated_mb: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    jemalloc_active_mb: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    jemalloc_resident_mb: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    jemalloc_metadata_mb: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    jemalloc_efficiency_pct: Option<f64>,
}

#[derive(Serialize, Deserialize, Clone)]
struct Stats {
    mem_max: i64,
    cpu_max: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    wall_secs: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cpu_secs: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cpu_avg: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cpu_ms_per_req: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rps_per_core: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    alloc: Option<AllocStats>,
    min: f64,
    avg: f64,
    p50: f64,
    p90: f64,
    p95: f64,
    p99: f64,
    p99_9: f64,
    max: f64,
    count: i64,
    rps: f64,
    success_rate: f64,
}

fn fmt_f(value: f64, decimals: usize) -> String {
    if !value.is_finite() {
        "n/a".to_string()
    } else {
        format!("{:.*}", decimals, value)
    }
}

fn fmt_opt(value: Option<f64>, decimals: usize) -> String {
    match value {
        Some(v) if v.is_finite() => format!("{:.*}", decimals, v),
        _ => "n/a".to_string(),
    }
}

fn ms1(value: f64) -> String {
    fmt_f(value, 1)
}

fn main() {
    let args: Vec<String> = env::args().collect();
    match args.get(1).map(|s| s.as_str()) {
        Some("snapshot-proc") if args.len() >= 4 => snapshot_proc(&args[2], &args[3]),
        Some("report") if args.len() >= 3 => report(&args[2]),
        Some("summary") if args.len() >= 3 => summary(&args[2]),
        Some("compare") if args.len() >= 5 => compare(&args[2], &args[3], &args[4]),
        _ => {
            eprintln!("Usage:");
            eprintln!("  report snapshot-proc <pid:N|pgid:N> <output.json>");
            eprintln!("  report report <profile-dir>");
            eprintln!("  report summary <results-dir>");
            eprintln!("  report compare <results-dir> <baseline-name> <candidate-name>");
            std::process::exit(1);
        }
    }
}

fn read_file(filepath: &str) -> String {
    std::fs::read_to_string(filepath).unwrap_or_else(|e| panic!("Unable to read {filepath}: {e}"))
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

fn collect_target_pids(spec: &str) -> Vec<u32> {
    let mut pids = Vec::new();
    if let Some(pgid) = spec.strip_prefix("pgid:") {
        if let Ok(out) = Command::new("pgrep").args(["-g", pgid]).output() {
            if out.status.success() {
                for tok in String::from_utf8_lossy(&out.stdout).split_whitespace() {
                    if let Ok(pid) = tok.parse::<u32>() {
                        pids.push(pid);
                    }
                }
            }
        }
    } else {
        let pid_str = spec.strip_prefix("pid:").unwrap_or(spec);
        if let Ok(pid) = pid_str.parse::<u32>() {
            pids.push(pid);
            if let Ok(out) = Command::new("pgrep").args(["-P", pid_str]).output() {
                if out.status.success() {
                    for tok in String::from_utf8_lossy(&out.stdout).split_whitespace() {
                        if let Ok(child) = tok.parse::<u32>() {
                            if !pids.contains(&child) {
                                pids.push(child);
                            }
                        }
                    }
                }
            }
        }
    }
    pids.sort_unstable();
    pids.dedup();
    pids
}

fn parse_ps_time(raw: &str) -> Option<f64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let (days, rest) = if let Some((d, r)) = s.split_once('-') {
        (d.parse::<f64>().ok()?, r)
    } else {
        (0.0, s)
    };
    let parts: Vec<&str> = rest.split(':').collect();
    let secs = match parts.len() {
        3 => {
            let h = parts[0].parse::<f64>().ok()?;
            let m = parts[1].parse::<f64>().ok()?;
            let sec = parts[2].parse::<f64>().ok()?;
            h * 3600.0 + m * 60.0 + sec
        }
        2 => {
            let m = parts[0].parse::<f64>().ok()?;
            let sec = parts[1].parse::<f64>().ok()?;
            m * 60.0 + sec
        }
        1 => parts[0].parse::<f64>().ok()?,
        _ => return None,
    };
    Some(days * 86400.0 + secs)
}

#[cfg(target_os = "linux")]
fn linux_clk_tck() -> f64 {
    static CLK_TCK: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
    *CLK_TCK.get_or_init(|| {
        Command::new("getconf")
            .arg("CLK_TCK")
            .output()
            .ok()
            .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse::<f64>().ok())
            .filter(|v| *v > 0.0)
            .unwrap_or(100.0)
    })
}

#[cfg(target_os = "linux")]
fn read_linux_proc_cpu_secs(pid: u32) -> Option<f64> {
    let raw = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_comm = raw.rsplit_once(')')?.1;
    let fields: Vec<&str> = after_comm.split_whitespace().collect();
    // fields[0] is state (field 3), so utime (field 14) is index 11, stime (field 15) is index 12.
    let utime = fields.get(11)?.parse::<f64>().ok()?;
    let stime = fields.get(12)?.parse::<f64>().ok()?;
    Some((utime + stime) / linux_clk_tck())
}

fn read_pids_cpu_rss(pids: &[u32]) -> (f64, i64) {
    if pids.is_empty() {
        return (0.0, 0);
    }

    let mut total_cpu = 0.0;
    let mut total_rss = 0_i64;
    #[allow(unused_mut)]
    let mut need_ps_cpu = true;

    #[cfg(target_os = "linux")]
    {
        let mut linux_cpu = 0.0;
        let mut all_ok = true;
        for &pid in pids {
            if let Some(c) = read_linux_proc_cpu_secs(pid) {
                linux_cpu += c;
            } else {
                all_ok = false;
                break;
            }
        }
        if all_ok {
            total_cpu = linux_cpu;
            need_ps_cpu = false;
        }
    }

    let mut args = Vec::new();
    for pid in pids {
        args.push("-p".to_string());
        args.push(pid.to_string());
    }
    args.push("-o".to_string());
    args.push("time=,rss=".to_string());

    if let Ok(out) = Command::new("ps").args(&args).output() {
        if out.status.success() {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                let cols: Vec<&str> = line.split_whitespace().collect();
                if cols.len() >= 2 {
                    if need_ps_cpu {
                        if let Some(secs) = parse_ps_time(cols[0]) {
                            total_cpu += secs;
                        }
                    }
                    if let Ok(rss) = cols[1].parse::<i64>() {
                        total_rss += rss;
                    }
                }
            }
        }
    }

    (total_cpu, total_rss)
}

fn snapshot_proc(spec: &str, out_path: &str) {
    let pids = collect_target_pids(spec);
    let (cpu_secs, rss_kb) = read_pids_cpu_rss(&pids);
    let snap = ProcSnapshot {
        timestamp_ms: now_ms(),
        cpu_secs,
        rss_kb,
        pids,
    };
    std::fs::write(out_path, serde_json::to_string_pretty(&snap).unwrap())
        .unwrap_or_else(|e| panic!("Unable to write {out_path}: {e}"));
}

#[derive(Default)]
struct PromMetrics {
    request_mem_sum: HashMap<String, f64>,
    request_mem_count: HashMap<String, f64>,
    jemalloc: HashMap<String, f64>,
}

fn parse_prom_labels(labels_str: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let mut rest = labels_str.trim();
    while !rest.is_empty() {
        let Some((k, after_eq)) = rest.split_once('=') else {
            break;
        };
        let key = k.trim().trim_start_matches(',').trim();
        let after_quote = match after_eq.trim_start().strip_prefix('"') {
            Some(s) => s,
            None => break,
        };
        let mut val = String::new();
        let mut chars = after_quote.char_indices();
        let mut end_idx = after_quote.len();
        let mut escaped = false;
        while let Some((i, ch)) = chars.next() {
            if escaped {
                val.push(ch);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                end_idx = i + 1;
                break;
            } else {
                val.push(ch);
            }
        }
        map.insert(key.to_string(), val);
        rest = after_quote[end_idx..].trim_start().trim_start_matches(',');
    }
    map
}

fn parse_prometheus(text: &str) -> PromMetrics {
    let mut out = PromMetrics::default();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (metric, labels_str, val_part) = if let Some(brace_start) = line.find('{') {
            let Some(brace_end) = line[brace_start..].find('}') else {
                continue;
            };
            let abs_end = brace_start + brace_end;
            (
                &line[..brace_start],
                &line[brace_start + 1..abs_end],
                line[abs_end + 1..].trim(),
            )
        } else {
            let Some((m, v)) = line.split_once(char::is_whitespace) else {
                continue;
            };
            (m, "", v.trim())
        };

        let Some(val_tok) = val_part.split_whitespace().next() else {
            continue;
        };
        let Ok(val) = val_tok.parse::<f64>() else {
            continue;
        };

        if let Some(jstat) = metric.strip_prefix("apollo_router_jemalloc_") {
            out.jemalloc.insert(jstat.to_string(), val);
        } else if metric == "apollo_router_request_memory_bytes_sum"
            || metric == "apollo_router_request_memory_bytes_count"
        {
            let labels = parse_prom_labels(labels_str);
            if labels.get("context").map(|s| s.as_str()) != Some("router.request") {
                continue;
            }
            if let Some(alloc_type) = labels.get("allocation_type") {
                if metric.ends_with("_sum") {
                    out.request_mem_sum.insert(alloc_type.clone(), val);
                } else {
                    out.request_mem_count.insert(alloc_type.clone(), val);
                }
            }
        }
    }
    out
}

fn compute_alloc_stats(dir: &str, wall_secs: f64) -> Option<AllocStats> {
    let before_raw = std::fs::read_to_string(format!("{dir}/metrics_before.prom")).ok()?;
    let after_raw = std::fs::read_to_string(format!("{dir}/metrics_after.prom")).ok()?;
    let before = parse_prometheus(&before_raw);
    let after = parse_prometheus(&after_raw);

    let delta_sum = |ty: &str| -> f64 {
        let a = after.request_mem_sum.get(ty).copied().unwrap_or(0.0);
        let b = before.request_mem_sum.get(ty).copied().unwrap_or(0.0);
        (a - b).max(0.0)
    };
    let delta_count = {
        let a = after.request_mem_count.get("allocated").copied().unwrap_or(0.0);
        let b = before.request_mem_count.get("allocated").copied().unwrap_or(0.0);
        (a - b).max(0.0)
    };

    let alloc_bytes = delta_sum("allocated");
    let zeroed_bytes = delta_sum("zeroed");
    let realloc_bytes = delta_sum("reallocated");
    let dealloc_bytes = delta_sum("deallocated");
    let fresh_bytes = alloc_bytes + zeroed_bytes;
    let gross_bytes = fresh_bytes + realloc_bytes;

    let (alloc_kb_per_req, fresh_alloc_kb_per_req, realloc_kb_per_req, dealloc_kb_per_req) =
        if delta_count > 0.0 {
            (
                gross_bytes / delta_count / 1024.0,
                fresh_bytes / delta_count / 1024.0,
                realloc_bytes / delta_count / 1024.0,
                dealloc_bytes / delta_count / 1024.0,
            )
        } else {
            (f64::NAN, f64::NAN, f64::NAN, f64::NAN)
        };

    let alloc_mb_per_sec = if wall_secs > 0.0 {
        gross_bytes / wall_secs / (1024.0 * 1024.0)
    } else {
        f64::NAN
    };

    let j_mb = |key: &str| -> Option<f64> {
        after
            .jemalloc
            .get(key)
            .or_else(|| before.jemalloc.get(key))
            .map(|b| *b / (1024.0 * 1024.0))
    };

    let jemalloc_allocated_mb = j_mb("allocated");
    let jemalloc_active_mb = j_mb("active");
    let jemalloc_resident_mb = j_mb("resident");
    let jemalloc_metadata_mb = j_mb("metadata");
    let jemalloc_efficiency_pct = match (jemalloc_allocated_mb, jemalloc_resident_mb) {
        (Some(alloc), Some(res)) if res > 0.0 => Some((alloc / res) * 100.0),
        _ => None,
    };

    if delta_count == 0.0 && jemalloc_allocated_mb.is_none() {
        return None;
    }

    Some(AllocStats {
        alloc_kb_per_req,
        fresh_alloc_kb_per_req,
        realloc_kb_per_req,
        dealloc_kb_per_req,
        alloc_mb_per_sec,
        tracked_requests: delta_count.round() as u64,
        jemalloc_allocated_mb,
        jemalloc_active_mb,
        jemalloc_resident_mb,
        jemalloc_metadata_mb,
        jemalloc_efficiency_pct,
    })
}

fn metric_f64(metrics: &serde_json::Map<String, Value>, name: &str, stat: &str) -> f64 {
    metrics
        .get(name)
        .and_then(|m| m.get("values"))
        .and_then(|v| v.get(stat))
        .and_then(|v| v.as_f64())
        .unwrap_or(f64::NAN)
}

fn metric_i64(metrics: &serde_json::Map<String, Value>, name: &str, stat: &str) -> i64 {
    metrics
        .get(name)
        .and_then(|m| m.get("values"))
        .and_then(|v| v.get(stat))
        .and_then(|v| v.as_i64())
        .unwrap_or(0)
}

fn print_throughput_table(mut reports: Vec<(String, Stats)>) {
    reports.sort_by(|a, b| b.1.rps.total_cmp(&a.1.rps));

    println!("#### Throughput & Latency");
    println!();
    println!("| Profile | RPS | Avg (ms) | p50 | p90 | p95 | p99 | p99.9 | Success (%) |");
    println!("| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |");
    for (name, s) in &reports {
        println!(
            "| {} | {:.0} | {} | {} | {} | {} | {} | {} | {:.2} |",
            name,
            s.rps,
            ms1(s.avg),
            ms1(s.p50),
            ms1(s.p90),
            ms1(s.p95),
            ms1(s.p99),
            ms1(s.p99_9),
            s.success_rate * 100.0
        );
    }

    println!();
    println!("#### CPU Efficiency & Memory / Allocations");
    println!();
    println!(
        "| Profile | RPS/core | CPU ms/req | CPU avg (%) | CPU max (%) | Alloc KB/req | Fresh KB/req | Realloc KB/req | Alloc MB/s | Heap MB | RSS max (MB) |"
    );
    println!(
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"
    );
    for (name, s) in &reports {
        let alloc = s.alloc.as_ref();
        println!(
            "| {} | {} | {} | {} | {:.0} | {} | {} | {} | {} | {} | {} |",
            name,
            fmt_opt(s.rps_per_core, 0),
            fmt_opt(s.cpu_ms_per_req, 3),
            fmt_opt(s.cpu_avg, 1),
            s.cpu_max,
            fmt_opt(alloc.map(|a| a.alloc_kb_per_req), 1),
            fmt_opt(alloc.map(|a| a.fresh_alloc_kb_per_req), 1),
            fmt_opt(alloc.map(|a| a.realloc_kb_per_req), 1),
            fmt_opt(alloc.map(|a| a.alloc_mb_per_sec), 1),
            fmt_opt(alloc.and_then(|a| a.jemalloc_allocated_mb), 1),
            s.mem_max,
        );
    }
}

fn report(dir: &str) {
    let mut max_mem_kb: i64 = 0;
    let mut max_cpu: f64 = 0.0;
    let mut cpu_sum: f64 = 0.0;
    let mut cpu_samples: usize = 0;

    if let Ok(mem_cpu_raw) = std::fs::read_to_string(format!("{dir}/data.csv")) {
        for line in mem_cpu_raw.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with("Seconds") {
                continue;
            }
            let cols: Vec<&str> = line.split(',').collect();
            if cols.len() >= 3 {
                let cpu = cols[cols.len() - 2].parse::<f64>().unwrap_or(0.0);
                let mem = cols[cols.len() - 1].parse::<i64>().unwrap_or(0);
                max_cpu = max_cpu.max(cpu);
                max_mem_kb = max_mem_kb.max(mem);
                cpu_sum += cpu;
                cpu_samples += 1;
            }
        }
    }

    let k6_stats_raw = read_file(&format!("{dir}/k6_summary.json"));
    let k6_stats: Value =
        serde_json::from_str(&k6_stats_raw).expect("Unable to parse k6_summary.json");
    let metrics = k6_stats
        .get("metrics")
        .and_then(|v| v.as_object())
        .expect("Missing metrics in k6_summary.json");

    let count = metric_i64(metrics, "http_reqs", "count");
    let rps = metric_f64(metrics, "http_reqs", "rate");

    let proc_before: Option<ProcSnapshot> = std::fs::read_to_string(format!("{dir}/proc_before.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok());
    let proc_after: Option<ProcSnapshot> = std::fs::read_to_string(format!("{dir}/proc_after.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok());

    let (wall_secs, cpu_secs, cpu_avg, cpu_ms_per_req, rps_per_core) =
        match (proc_before, proc_after) {
            (Some(b), Some(a)) => {
                max_mem_kb = max_mem_kb.max(b.rss_kb).max(a.rss_kb);
                let w = ((a.timestamp_ms.saturating_sub(b.timestamp_ms)) as f64) / 1000.0;
                let wall = if w > 0.0 {
                    w
                } else if rps > 0.0 && count > 0 {
                    (count as f64) / rps
                } else {
                    0.0
                };
                let c = (a.cpu_secs - b.cpu_secs).max(0.0);
                let c_avg = if wall > 0.0 {
                    Some((c / wall) * 100.0)
                } else {
                    None
                };
                let c_ms_req = if count > 0 {
                    Some((c * 1000.0) / (count as f64))
                } else {
                    None
                };
                let r_core = if c > 0.0 && wall > 0.0 {
                    Some(rps / (c / wall))
                } else {
                    None
                };
                (Some(wall), Some(c), c_avg, c_ms_req, r_core)
            }
            _ => {
                let wall = if rps > 0.0 && count > 0 {
                    Some((count as f64) / rps)
                } else {
                    None
                };
                let c_avg = if cpu_samples > 0 {
                    Some(cpu_sum / (cpu_samples as f64))
                } else {
                    None
                };
                (wall, None, c_avg, None, None)
            }
        };

    let alloc = compute_alloc_stats(dir, wall_secs.unwrap_or(0.0));

    let stats = Stats {
        mem_max: max_mem_kb / 1024,
        cpu_max: max_cpu,
        wall_secs,
        cpu_secs,
        cpu_avg,
        cpu_ms_per_req,
        rps_per_core,
        alloc,
        min: metric_f64(metrics, "http_req_duration", "min"),
        avg: metric_f64(metrics, "http_req_duration", "avg"),
        p50: metric_f64(metrics, "http_req_duration", "med"),
        p90: metric_f64(metrics, "http_req_duration", "p(90)"),
        p95: metric_f64(metrics, "http_req_duration", "p(95)"),
        p99: metric_f64(metrics, "http_req_duration", "p(99)"),
        p99_9: metric_f64(metrics, "http_req_duration", "p(99.9)"),
        max: metric_f64(metrics, "http_req_duration", "max"),
        count,
        rps,
        success_rate: metric_f64(metrics, "success_rate", "rate"),
    };

    std::fs::write(
        format!("{dir}/stats.json"),
        serde_json::to_string_pretty(&stats).unwrap(),
    )
    .expect("Unable to write stats.json");

    let name = Path::new(dir)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    print_throughput_table(vec![(name, stats)]);
}

fn summary(dir: &str) {
    let mut reports: Vec<(String, Stats)> = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        if !entry.metadata().map(|m| m.is_dir()).unwrap_or(false) {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(entry.path().join("stats.json")) else {
            continue;
        };
        let stats: Stats = serde_json::from_str(&raw).unwrap();
        let name = entry.file_name().to_string_lossy().into_owned();
        reports.push((name, stats));
    }

    if reports.is_empty() {
        eprintln!("No stats.json files found under {dir}");
        return;
    }

    print_throughput_table(reports);
}

#[derive(Clone, Copy)]
enum Direction {
    HigherIsBetter,
    LowerIsBetter,
    Neutral,
}

#[derive(Serialize)]
struct MetricSummary {
    median: f64,
    mean: f64,
    stddev: f64,
    min: f64,
    max: f64,
    samples: Vec<f64>,
}

#[derive(Serialize)]
struct MetricComparison {
    metric: String,
    unit: String,
    baseline: MetricSummary,
    candidate: MetricSummary,
    delta_abs: f64,
    delta_pct: f64,
    verdict: String,
}

#[derive(Serialize)]
struct ComparisonReport {
    baseline_name: String,
    candidate_name: String,
    rounds: usize,
    metrics: Vec<MetricComparison>,
}

fn summarize_samples(samples: &[f64]) -> Option<MetricSummary> {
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
    Some(MetricSummary {
        median,
        mean,
        stddev: variance.sqrt(),
        min: vals[0],
        max: vals[n - 1],
        samples: samples.to_vec(),
    })
}

fn collect_round_dirs(dir: &str) -> Vec<(usize, std::path::PathBuf)> {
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

fn load_arm_stats(dir: &str, arm_name: &str) -> Vec<(usize, Stats)> {
    let rounds = collect_round_dirs(dir);
    let mut out = Vec::new();
    if !rounds.is_empty() {
        for (round_num, round_path) in rounds {
            let stats_path = round_path.join(arm_name).join("stats.json");
            if let Ok(raw) = std::fs::read_to_string(&stats_path) {
                if let Ok(s) = serde_json::from_str::<Stats>(&raw) {
                    out.push((round_num, s));
                }
            }
        }
    } else {
        let stats_path = Path::new(dir).join(arm_name).join("stats.json");
        if let Ok(raw) = std::fs::read_to_string(&stats_path) {
            if let Ok(s) = serde_json::from_str::<Stats>(&raw) {
                out.push((1, s));
            }
        }
    }
    out
}

fn compare(dir: &str, baseline_name: &str, candidate_name: &str) {
    let base_runs = load_arm_stats(dir, baseline_name);
    let cand_runs = load_arm_stats(dir, candidate_name);

    if base_runs.is_empty() || cand_runs.is_empty() {
        eprintln!(
            "Unable to find stats.json for '{}' ({} rounds) and '{}' ({} rounds) under {}",
            baseline_name,
            base_runs.len(),
            candidate_name,
            cand_runs.len(),
            dir
        );
        std::process::exit(1);
    }

    let base_stats: Vec<&Stats> = base_runs.iter().map(|(_, s)| s).collect();
    let cand_stats: Vec<&Stats> = cand_runs.iter().map(|(_, s)| s).collect();

    type Extractor = fn(&Stats) -> Option<f64>;
    let specs: &[(&str, &str, usize, Direction, Extractor)] = &[
        ("RPS", "req/s", 0, Direction::HigherIsBetter, |s| Some(s.rps)),
        ("RPS / core", "req/s/core", 0, Direction::HigherIsBetter, |s| {
            s.rps_per_core
        }),
        ("CPU ms / req", "ms", 3, Direction::LowerIsBetter, |s| {
            s.cpu_ms_per_req
        }),
        ("CPU avg", "%", 1, Direction::Neutral, |s| s.cpu_avg),
        ("CPU max", "%", 0, Direction::Neutral, |s| Some(s.cpu_max)),
        ("Latency avg", "ms", 2, Direction::LowerIsBetter, |s| Some(s.avg)),
        ("Latency p50", "ms", 2, Direction::LowerIsBetter, |s| Some(s.p50)),
        ("Latency p90", "ms", 2, Direction::LowerIsBetter, |s| Some(s.p90)),
        ("Latency p95", "ms", 2, Direction::LowerIsBetter, |s| Some(s.p95)),
        ("Latency p99", "ms", 2, Direction::LowerIsBetter, |s| Some(s.p99)),
        ("Latency p99.9", "ms", 2, Direction::LowerIsBetter, |s| {
            Some(s.p99_9)
        }),
        ("Alloc / req (gross)", "KB", 1, Direction::LowerIsBetter, |s| {
            s.alloc.as_ref().map(|a| a.alloc_kb_per_req)
        }),
        ("Alloc / req (fresh)", "KB", 1, Direction::LowerIsBetter, |s| {
            s.alloc.as_ref().map(|a| a.fresh_alloc_kb_per_req)
        }),
        ("Realloc / req", "KB", 1, Direction::LowerIsBetter, |s| {
            s.alloc.as_ref().map(|a| a.realloc_kb_per_req)
        }),
        ("Alloc rate", "MB/s", 1, Direction::Neutral, |s| {
            s.alloc.as_ref().map(|a| a.alloc_mb_per_sec)
        }),
        ("Jemalloc live heap", "MB", 1, Direction::LowerIsBetter, |s| {
            s.alloc.as_ref().and_then(|a| a.jemalloc_allocated_mb)
        }),
        ("Jemalloc resident", "MB", 1, Direction::LowerIsBetter, |s| {
            s.alloc.as_ref().and_then(|a| a.jemalloc_resident_mb)
        }),
        ("Peak RSS", "MB", 0, Direction::LowerIsBetter, |s| {
            Some(s.mem_max as f64)
        }),
        ("Success rate", "%", 2, Direction::HigherIsBetter, |s| {
            Some(s.success_rate * 100.0)
        }),
    ];

    let rounds = base_runs.len().max(cand_runs.len());
    let mut comparisons = Vec::new();

    println!(
        "### A/B Comparison: `{}` vs `{}` ({} round{})",
        baseline_name,
        candidate_name,
        rounds,
        if rounds == 1 { "" } else { "s" }
    );
    println!();
    if rounds > 1 {
        println!(
            "| Metric | {} (median ± sd) | {} (median ± sd) | Delta | Verdict |",
            baseline_name, candidate_name
        );
    } else {
        println!(
            "| Metric | {} | {} | Delta | Verdict |",
            baseline_name, candidate_name
        );
    }
    println!("| --- | ---: | ---: | ---: | --- |");

    for &(label, unit, decimals, dir, extract) in specs {
        let b_vals: Vec<f64> = base_stats.iter().filter_map(|s| extract(s)).collect();
        let c_vals: Vec<f64> = cand_stats.iter().filter_map(|s| extract(s)).collect();
        let (Some(b_sum), Some(c_sum)) = (summarize_samples(&b_vals), summarize_samples(&c_vals))
        else {
            continue;
        };

        let delta_abs = c_sum.median - b_sum.median;
        let delta_pct = if b_sum.median.abs() > 1e-12 {
            (delta_abs / b_sum.median) * 100.0
        } else {
            0.0
        };

        let combined_sd = (b_sum.stddev.powi(2) + c_sum.stddev.powi(2)).sqrt();
        let within_noise = rounds >= 2 && combined_sd > 0.0 && delta_abs.abs() < combined_sd;

        let verdict = match dir {
            Direction::Neutral => "info".to_string(),
            Direction::HigherIsBetter => {
                if delta_pct.abs() < 0.5 {
                    "~same".to_string()
                } else if within_noise {
                    "~noise".to_string()
                } else if delta_pct > 0.0 {
                    "better".to_string()
                } else {
                    "worse".to_string()
                }
            }
            Direction::LowerIsBetter => {
                if delta_pct.abs() < 0.5 {
                    "~same".to_string()
                } else if within_noise {
                    "~noise".to_string()
                } else if delta_pct < 0.0 {
                    "better".to_string()
                } else {
                    "worse".to_string()
                }
            }
        };

        let b_col = if rounds > 1 {
            format!(
                "{} ± {}",
                fmt_f(b_sum.median, decimals),
                fmt_f(b_sum.stddev, decimals)
            )
        } else {
            fmt_f(b_sum.median, decimals)
        };
        let c_col = if rounds > 1 {
            format!(
                "{} ± {}",
                fmt_f(c_sum.median, decimals),
                fmt_f(c_sum.stddev, decimals)
            )
        } else {
            fmt_f(c_sum.median, decimals)
        };

        let delta_str = format!(
            "{:+.*} ({:+.2}%)",
            decimals, delta_abs, delta_pct
        );

        println!(
            "| {} ({}) | {} | {} | {} | {} |",
            label, unit, b_col, c_col, delta_str, verdict
        );

        comparisons.push(MetricComparison {
            metric: label.to_string(),
            unit: unit.to_string(),
            baseline: b_sum,
            candidate: c_sum,
            delta_abs,
            delta_pct,
            verdict,
        });
    }

    if rounds > 1 {
        println!();
        println!("#### Per-round breakdown");
        println!();
        println!(
            "| Round | Arm | RPS | RPS/core | CPU ms/req | p50 (ms) | p99 (ms) | Alloc KB/req | RSS max (MB) |"
        );
        println!("| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |");
        for r in 1..=rounds {
            for (arm_name, runs) in [(baseline_name, &base_runs), (candidate_name, &cand_runs)] {
                if let Some((_, s)) = runs.iter().find(|(rn, _)| *rn == r) {
                    println!(
                        "| {} | {} | {:.0} | {} | {} | {} | {} | {} | {} |",
                        r,
                        arm_name,
                        s.rps,
                        fmt_opt(s.rps_per_core, 0),
                        fmt_opt(s.cpu_ms_per_req, 3),
                        ms1(s.p50),
                        ms1(s.p99),
                        fmt_opt(s.alloc.as_ref().map(|a| a.alloc_kb_per_req), 1),
                        s.mem_max
                    );
                }
            }
        }
    }

    let report_json = ComparisonReport {
        baseline_name: baseline_name.to_string(),
        candidate_name: candidate_name.to_string(),
        rounds,
        metrics: comparisons,
    };
    let _ = std::fs::write(
        format!("{dir}/comparison.json"),
        serde_json::to_string_pretty(&report_json).unwrap(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ps_time_formats() {
        assert!((parse_ps_time("0:12.34").unwrap() - 12.34).abs() < 1e-6);
        assert!((parse_ps_time("33:12.79").unwrap() - (33.0 * 60.0 + 12.79)).abs() < 1e-6);
        assert!((parse_ps_time("125:03.42").unwrap() - (125.0 * 60.0 + 3.42)).abs() < 1e-6);
        assert!((parse_ps_time("01:02:03").unwrap() - 3723.0).abs() < 1e-6);
        assert!((parse_ps_time("2-01:02:03").unwrap() - (2.0 * 86400.0 + 3723.0)).abs() < 1e-6);
    }

    #[test]
    fn parses_prometheus_allocation_and_jemalloc_metrics() {
        let sample = r#"
# HELP apollo_router_jemalloc_allocated Total bytes allocated by jemalloc
# TYPE apollo_router_jemalloc_allocated gauge
apollo_router_jemalloc_allocated{otel_scope_name="apollo/router"} 21215712
apollo_router_jemalloc_resident{otel_scope_name="apollo/router"} 46219264
apollo_router_request_memory_bytes_sum{allocation_type="allocated",context="router.request",otel_scope_name="apollo/router"} 1.834582e+06
apollo_router_request_memory_bytes_count{allocation_type="allocated",context="router.request",otel_scope_name="apollo/router"} 6
apollo_router_request_memory_bytes_sum{allocation_type="reallocated",context="router.request",otel_scope_name="apollo/router"} 97014
apollo_router_request_memory_bytes_sum{allocation_type="zeroed",context="router.request",otel_scope_name="apollo/router"} 10040
apollo_router_request_memory_bytes_sum{allocation_type="deallocated",context="router.request",otel_scope_name="apollo/router"} 470835
"#;
        let parsed = parse_prometheus(sample);
        assert_eq!(parsed.jemalloc.get("allocated"), Some(&21215712.0));
        assert_eq!(parsed.jemalloc.get("resident"), Some(&46219264.0));
        assert_eq!(parsed.request_mem_sum.get("allocated"), Some(&1834582.0));
        assert_eq!(parsed.request_mem_count.get("allocated"), Some(&6.0));
        assert_eq!(parsed.request_mem_sum.get("reallocated"), Some(&97014.0));
        assert_eq!(parsed.request_mem_sum.get("zeroed"), Some(&10040.0));
        assert_eq!(parsed.request_mem_sum.get("deallocated"), Some(&470835.0));
    }
}
