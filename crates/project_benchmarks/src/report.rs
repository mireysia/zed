//! Measures of a scenario: their JSON form, the merge of several passes, the table, and the
//! comparison with a baseline.

use std::{
    collections::BTreeMap,
    fmt::Write as _,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result};
use clap::Args;
use serde::{Deserialize, Serialize};

/// A p50 regresses when it is both this much slower, relatively, and ...
const REGRESSION_RATIO: f64 = 1.10;
/// ... this many milliseconds slower: small values vary by more than 10 % from noise alone.
const REGRESSION_MIN_MS: f64 = 5.0;

#[derive(Args)]
pub struct ReportArgs {
    /// Results of one or more passes, as written by `scenario --output`, or merged reports.
    #[clap(required = true)]
    results: Vec<PathBuf>,
    /// Fails if a p50 regressed from this report.
    #[clap(long)]
    baseline: Option<PathBuf>,
    /// Writes the merged report to this file.
    #[clap(long)]
    output: Option<PathBuf>,
    /// `key=value` added to the merged report.
    #[clap(long = "meta", value_parser = parse_key_value)]
    meta: Vec<(String, String)>,
}

/// The measures of one pass, or the merge of several.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Results {
    pub scenario: String,
    pub profile: String,
    /// `first-start`, `restarted`… as given to the scenario.
    pub server_state: String,
    pub passes: usize,
    pub meta: BTreeMap<String, String>,
    pub measures: Vec<Measure>,
    /// Sizes that the measures depend on: entries of the worktree, matches of a search…
    pub counts: BTreeMap<String, u64>,
    /// Peak and steady memory of the server's processes, by kind of process, in MiB.
    pub memory: BTreeMap<String, MemoryUse>,
    /// Work that the language server reported, in order, for the first pass.
    pub progress: Vec<ProgressSpan>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Measure {
    pub name: String,
    pub profile: String,
    pub unit: String,
    pub samples: Vec<f64>,
    pub p50: f64,
    pub p95: f64,
    pub min: f64,
    pub max: f64,
    /// The p50 of each pass, which shows how much passes differ.
    pub pass_p50s: Vec<f64>,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct MemoryUse {
    pub peak_mib: f64,
    /// Median once the language server is ready, while the warm requests run. Merged passes
    /// keep the highest.
    pub steady_mib: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProgressSpan {
    pub title: String,
    /// Milliseconds since the connection started.
    pub start_ms: f64,
    pub end_ms: Option<f64>,
}

impl Measure {
    pub fn milliseconds(name: &str, profile: &str, samples: Vec<f64>) -> Self {
        let p50 = percentile(&samples, 0.50);
        Self {
            name: name.to_string(),
            profile: profile.to_string(),
            unit: "ms".to_string(),
            p50,
            p95: percentile(&samples, 0.95),
            min: samples.iter().copied().fold(f64::INFINITY, f64::min),
            max: samples.iter().copied().fold(f64::NEG_INFINITY, f64::max),
            pass_p50s: vec![p50],
            samples,
        }
    }

    fn merge(&mut self, other: &Measure) {
        let mut samples = std::mem::take(&mut self.samples);
        samples.extend_from_slice(&other.samples);
        let mut pass_p50s = std::mem::take(&mut self.pass_p50s);
        pass_p50s.extend_from_slice(&other.pass_p50s);
        *self = Measure::milliseconds(&self.name, &self.profile, samples);
        self.pass_p50s = pass_p50s;
    }
}

/// Nearest-rank percentile: always one of the samples.
pub fn percentile(samples: &[f64], fraction: f64) -> f64 {
    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);
    if sorted.is_empty() {
        return f64::NAN;
    }
    let rank = (fraction * sorted.len() as f64).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

pub fn parse_key_value(argument: &str) -> Result<(String, String)> {
    let (key, value) = argument
        .split_once('=')
        .with_context(|| format!("expected key=value, got {argument:?}"))?;
    Ok((key.to_string(), value.to_string()))
}

impl Results {
    pub fn read(path: &Path) -> Result<Self> {
        let json = std::fs::read_to_string(path)
            .with_context(|| format!("reading {}", path.display()))?;
        serde_json::from_str(&json).with_context(|| format!("parsing {}", path.display()))
    }

    pub fn write(&self, path: &Path) -> Result<()> {
        if let Some(directory) = path.parent() {
            std::fs::create_dir_all(directory)?;
        }
        std::fs::write(path, serde_json::to_string_pretty(self)?)
            .with_context(|| format!("writing {}", path.display()))
    }

    fn merge(&mut self, other: &Results) {
        if self.passes == 0 {
            *self = other.clone();
            return;
        }
        append_distinct(&mut self.profile, &other.profile);
        append_distinct(&mut self.server_state, &other.server_state);
        self.passes += other.passes;
        for (key, value) in &other.meta {
            self.meta.entry(key.clone()).or_insert_with(|| value.clone());
        }
        for measure in &other.measures {
            match self
                .measures
                .iter_mut()
                .find(|existing| existing.name == measure.name)
            {
                Some(existing) => existing.merge(measure),
                None => self.measures.push(measure.clone()),
            }
        }
        for (name, count) in &other.counts {
            if let Some(existing) = self.counts.get(name)
                && existing != count
            {
                log::warn!("{name}: {existing} in one pass, {count} in another");
            }
            self.counts.insert(name.clone(), *count);
        }
        for (kind, usage) in &other.memory {
            let merged = self.memory.entry(kind.clone()).or_default();
            merged.peak_mib = merged.peak_mib.max(usage.peak_mib);
            merged.steady_mib = merged.steady_mib.max(usage.steady_mib);
        }
    }

    pub fn table(&self) -> String {
        let mut table = String::new();
        writeln!(
            table,
            "{} — profile {} — server {} — {} pass(es)",
            self.scenario, self.profile, self.server_state, self.passes
        )
        .ok();
        for (key, value) in &self.meta {
            writeln!(table, "  {key}: {value}").ok();
        }
        writeln!(
            table,
            "\n{:<36} {:>4} {:>10} {:>10} {:>10} {:>10}  p50 per pass (ms)",
            "measure (ms)", "n", "p50", "p95", "min", "max"
        )
        .ok();
        for measure in &self.measures {
            let passes = measure
                .pass_p50s
                .iter()
                .map(|p50| format!("{p50:.1}"))
                .collect::<Vec<_>>()
                .join(" / ");
            writeln!(
                table,
                "{:<36} {:>4} {:>10.1} {:>10.1} {:>10.1} {:>10.1}  {passes}",
                measure.name,
                measure.samples.len(),
                measure.p50,
                measure.p95,
                measure.min,
                measure.max
            )
            .ok();
        }
        if !self.counts.is_empty() {
            writeln!(table, "\ncounts").ok();
            for (name, count) in &self.counts {
                writeln!(table, "  {name:<34} {count}").ok();
            }
        }
        if !self.memory.is_empty() {
            writeln!(
                table,
                "\n{:<36} {:>10} {:>10}",
                "memory (MiB)", "peak", "steady"
            )
            .ok();
            for (kind, usage) in &self.memory {
                writeln!(
                    table,
                    "  {kind:<34} {:>10.0} {:>10.0}",
                    usage.peak_mib, usage.steady_mib
                )
                .ok();
            }
        }
        table
    }

    /// The measures whose p50 regressed from `baseline`, with a line for each compared measure.
    fn compare(&self, baseline: &Results) -> (String, Vec<String>) {
        let mut lines = String::new();
        let mut regressions = Vec::new();
        if baseline.profile != self.profile {
            writeln!(
                lines,
                "note: baseline measured under profile {}, these under {}",
                baseline.profile, self.profile
            )
            .ok();
        }
        if baseline.server_state != self.server_state {
            writeln!(
                lines,
                "note: baseline measured with a {} server, these with a {} one",
                baseline.server_state, self.server_state
            )
            .ok();
        }
        writeln!(
            lines,
            "{:<36} {:>12} {:>12} {:>8}",
            "p50 (ms)", "baseline", "now", "change"
        )
        .ok();
        for measure in &self.measures {
            let Some(reference) = baseline
                .measures
                .iter()
                .find(|reference| reference.name == measure.name)
            else {
                continue;
            };
            let regressed = measure.p50 > reference.p50 * REGRESSION_RATIO
                && measure.p50 - reference.p50 > REGRESSION_MIN_MS;
            let change = if reference.p50 > 0.0 {
                format!("{:+.0} %", (measure.p50 / reference.p50 - 1.0) * 100.0)
            } else {
                "—".to_string()
            };
            writeln!(
                lines,
                "{:<36} {:>12.1} {:>12.1} {:>8}{}",
                measure.name,
                reference.p50,
                measure.p50,
                change,
                if regressed { "  REGRESSION" } else { "" }
            )
            .ok();
            if regressed {
                regressions.push(measure.name.clone());
            }
        }
        (lines, regressions)
    }
}

pub fn run(args: ReportArgs) -> Result<()> {
    let mut merged = Results::default();
    for path in &args.results {
        merged.merge(&Results::read(path)?);
    }
    merged.meta.extend(args.meta);
    print!("{}", merged.table());
    if let Some(output) = &args.output {
        merged.write(output)?;
    }
    let Some(baseline_path) = &args.baseline else {
        return Ok(());
    };
    let baseline = Results::read(baseline_path)?;
    let (comparison, regressions) = merged.compare(&baseline);
    println!("\nCompared with {}:\n{comparison}", baseline_path.display());
    anyhow::ensure!(
        regressions.is_empty(),
        "{} measure(s) regressed by more than {:.0} % and {REGRESSION_MIN_MS} ms: {}",
        regressions.len(),
        (REGRESSION_RATIO - 1.0) * 100.0,
        regressions.join(", ")
    );
    println!(
        "No p50 regressed by more than {:.0} % and {REGRESSION_MIN_MS} ms",
        (REGRESSION_RATIO - 1.0) * 100.0
    );
    Ok(())
}

/// Lists the profiles or server states of merged passes, each once: `local,proche`.
fn append_distinct(list: &mut String, value: &str) {
    if !list.split(',').any(|part| part == value) {
        list.push(',');
        list.push_str(value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn results(profile: &str, measures: &[(&str, &[f64])]) -> Results {
        Results {
            scenario: "test".to_string(),
            profile: profile.to_string(),
            server_state: "restarted".to_string(),
            passes: 1,
            measures: measures
                .iter()
                .map(|(name, samples)| Measure::milliseconds(name, profile, samples.to_vec()))
                .collect(),
            ..Results::default()
        }
    }

    #[test]
    fn percentiles_are_samples() {
        let samples = [5.0, 1.0, 4.0, 2.0, 3.0];
        assert_eq!(percentile(&samples, 0.5), 3.0);
        assert_eq!(percentile(&samples, 0.95), 5.0);
        assert_eq!(percentile(&[7.0], 0.95), 7.0);
        assert!(percentile(&[], 0.5).is_nan());
    }

    #[test]
    fn passes_merge_their_samples() {
        let mut merged = Results::default();
        merged.merge(&results("local", &[("open", &[10.0, 12.0])]));
        merged.merge(&results("local", &[("open", &[20.0])]));
        assert_eq!(merged.passes, 2);
        let open = &merged.measures[0];
        assert_eq!(open.samples, vec![10.0, 12.0, 20.0]);
        assert_eq!(open.pass_p50s, vec![10.0, 20.0]);
        assert_eq!(open.p50, 12.0);
    }

    #[test]
    fn regressions_need_both_thresholds() {
        let baseline = results("local", &[("small", &[1.0]), ("large", &[100.0])]);
        // +100 % but only 1 ms: noise.
        let (_, regressions) = results("local", &[("small", &[2.0])]).compare(&baseline);
        assert!(regressions.is_empty());
        // +8 %: within 10 %.
        let (_, regressions) = results("local", &[("large", &[108.0])]).compare(&baseline);
        assert!(regressions.is_empty());
        // +20 % and 20 ms.
        let (_, regressions) = results("proche", &[("large", &[120.0])]).compare(&baseline);
        assert_eq!(regressions, vec!["large".to_string()]);
    }
}
