//! Robustness harness for relay's parsers, compactor and writers.
//!
//! fuzz mode   : mutate seed sessions (truncation, byte flips, invalid UTF-8, line edits, JSON type
//!               changes, huge lines, mixed formats, ...) and feed them to every parser. On each
//!               successful parse, compact with a random budget, check the invariants, write a random
//!               target format and read it back.
//! corpus mode : for every real session in a list, convert to all 7 output formats and read each back,
//!               then run a 6-hop chain (Claude -> Codex -> Pi -> OpenCode -> Antigravity -> Claude) and
//!               check that the facts from hop 0 survive every hop and every hop stays within budget.
//!
//!   cargo run --release --example fuzz -- fuzz <seed_dir> <cases> <rng_seed> <out.json>
//!   cargo run --release --example fuzz -- corpus <list.txt> <out.json>
use relay::compact::{CompactOptions, compact_bundle};
use relay::ir::{ExportTarget, Harness, RelayBundle};
use relay::parsers::{HarnessRoots, emit_session, parse_session_bytes, parse_session_file};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

static LAST_PANIC: Mutex<String> = Mutex::new(String::new());

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.next() % n as u64) as usize
        }
    }
}

const HARNESSES: [Harness; 5] = [
    Harness::ClaudeCode,
    Harness::Codex,
    Harness::Pi,
    Harness::OpenCode,
    Harness::Antigravity,
];

fn all_targets() -> Vec<ExportTarget> {
    let mut t: Vec<ExportTarget> = HARNESSES
        .iter()
        .map(|h| ExportTarget::Harness(*h))
        .collect();
    t.push(ExportTarget::Markdown);
    t.push(ExportTarget::Json);
    t
}

fn target_name(t: ExportTarget) -> String {
    match t {
        ExportTarget::Harness(h) => h.slug().to_string(),
        ExportTarget::Markdown => "markdown".into(),
        ExportTarget::Json => "json".into(),
    }
}

fn out_path(dir: &Path, t: ExportTarget, tag: &str) -> PathBuf {
    match t {
        ExportTarget::Harness(Harness::OpenCode) | ExportTarget::Json => {
            dir.join(format!("{tag}.json"))
        }
        ExportTarget::Markdown => dir.join(format!("{tag}.md")),
        ExportTarget::Harness(Harness::Antigravity) => dir.join(tag).join("transcript.jsonl"),
        _ => dir.join(format!("{tag}.jsonl")),
    }
}

// ------------------------------------------------------------------------------------------ mutation
fn split_lines(b: &[u8]) -> Vec<Vec<u8>> {
    b.split(|c| *c == b'\n').map(|l| l.to_vec()).collect()
}
fn join_lines(l: &[Vec<u8>]) -> Vec<u8> {
    l.join(&b'\n')
}

fn random_value(rng: &mut Rng) -> Value {
    match rng.below(10) {
        0 => Value::Null,
        1 => json!(true),
        2 => json!(-1),
        3 => json!(1e308),
        4 => json!(""),
        5 => json!("x".repeat(1 + rng.below(70_000))),
        6 => json!([]),
        7 => json!({}),
        8 => {
            let mut v = json!(1);
            for _ in 0..(10 + rng.below(110)) {
                v = json!([v]);
            }
            v
        }
        _ => json!({"type": "tool_use", "id": "", "name": null, "input": "not-an-object"}),
    }
}

fn pointers(v: &Value, prefix: String, out: &mut Vec<String>) {
    if out.len() > 4000 {
        return;
    }
    out.push(prefix.clone());
    match v {
        Value::Object(m) => {
            for (k, c) in m {
                pointers(
                    c,
                    format!("{}/{}", prefix, k.replace('~', "~0").replace('/', "~1")),
                    out,
                );
            }
        }
        Value::Array(a) => {
            for (i, c) in a.iter().enumerate() {
                pointers(c, format!("{}/{}", prefix, i), out);
            }
        }
        _ => {}
    }
}

fn json_mutate_line(line: &[u8], rng: &mut Rng) -> Option<Vec<u8>> {
    let mut v: Value = serde_json::from_slice(line).ok()?;
    let mut ps = Vec::new();
    pointers(&v, String::new(), &mut ps);
    let p = ps[rng.below(ps.len())].clone();
    if rng.below(3) == 0 {
        // delete a key
        if let Some((parent, key)) = p.rsplit_once('/')
            && let Some(Value::Object(m)) = v.pointer_mut(parent)
        {
            m.remove(&key.replace("~1", "/").replace("~0", "~"));
        }
    } else if let Some(slot) = v.pointer_mut(&p) {
        *slot = random_value(rng);
    }
    serde_json::to_vec(&v).ok()
}

const GARBAGE: &[&[u8]] = &[
    b"{",
    b"null",
    b"[]",
    b"\"just a string\"",
    b"{\"type\":null}",
    b"{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"toolCall\"}]}}",
    b"{\"type\":\"response_item\",\"payload\":{\"type\":\"function_call_output\"}}",
    b"{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"tool_result\"}]}}",
    b"{\"step_index\":\"NaN\",\"type\":\"PLANNER_RESPONSE\",\"tool_calls\":[{}]}",
    b"\xff\xfe\xfd",
    b"{\"info\":{},\"messages\":[{\"parts\":[{\"type\":\"tool\",\"state\":7}]}]}",
];

fn mutate(seed: &[u8], other: &[u8], rng: &mut Rng) -> Vec<u8> {
    let mut b = seed.to_vec();
    for _ in 0..(1 + rng.below(3)) {
        match rng.below(14) {
            0 => {
                let n = rng.below(b.len() + 1);
                b.truncate(n)
            }
            1 => {
                for _ in 0..(1 + rng.below(8)) {
                    if !b.is_empty() {
                        let i = rng.below(b.len());
                        b[i] = rng.next() as u8;
                    }
                }
            }
            2..=4 => {
                let mut l = split_lines(&b);
                if !l.is_empty() {
                    let i = rng.below(l.len());
                    let j = rng.below(l.len());
                    match rng.below(3) {
                        0 => {
                            l.remove(i);
                        }
                        1 => {
                            let d = l[i].clone();
                            l.insert(i, d)
                        }
                        _ => l.swap(i, j),
                    }
                }
                b = join_lines(&l);
            }
            5 => {
                let mut l = split_lines(&b);
                let g = if rng.below(3) == 0 {
                    (0..(1 + rng.below(200)))
                        .map(|_| rng.next() as u8)
                        .collect()
                } else {
                    GARBAGE[rng.below(GARBAGE.len())].to_vec()
                };
                let i = rng.below(l.len() + 1);
                l.insert(i, g);
                b = join_lines(&l);
            }
            6..=8 => {
                // JSON-aware: change a value's type or drop a key on a random JSON line (or the whole doc)
                let mut l = split_lines(&b);
                if l.len() <= 2 {
                    if let Some(m) = json_mutate_line(&b, rng) {
                        b = m;
                    }
                } else {
                    let i = rng.below(l.len());
                    if let Some(m) = json_mutate_line(&l[i], rng) {
                        l[i] = m;
                    }
                    b = join_lines(&l);
                }
            }
            9 => {
                let i = rng.below(b.len() + 1);
                b.splice(i..i, [0xC3u8, 0x28, 0xFF]);
            }
            10 => {
                let s: Vec<u8> = b
                    .iter()
                    .flat_map(|c| {
                        if *c == b'\n' {
                            vec![b'\r', b'\n']
                        } else {
                            vec![*c]
                        }
                    })
                    .collect();
                b = s;
            }
            11 => {
                let mut s = vec![0xEF, 0xBB, 0xBF];
                s.extend_from_slice(&b);
                b = s;
            }
            12 => {
                let n = rng.below(other.len() + 1);
                b.push(b'\n');
                b.extend_from_slice(&other[..n]);
            }
            _ => {
                let big = format!(
                    "{{\"type\":\"user\",\"message\":{{\"role\":\"user\",\"content\":\"{}\"}}}}",
                    "A".repeat(2_000_000)
                );
                let mut l = split_lines(&b);
                let i = rng.below(l.len() + 1);
                l.insert(i, big.into_bytes());
                b = join_lines(&l);
            }
        }
    }
    b
}

// ------------------------------------------------------------------------------------------ checks
#[derive(Default, serde::Serialize)]
struct Stats {
    cases: u64,
    parse_attempts: u64,
    parse_ok: u64,
    parse_err: u64,
    panics: BTreeMap<String, u64>,
    panic_examples: Vec<String>,
    over_budget: u64,
    max_over_budget_tokens: usize,
    orphan_results: u64,
    dangling_calls_not_last: u64,
    emit_err: u64,
    reparse_err: u64,
    reparse_ok: u64,
    nondeterministic: u64,
    determinism_checks: u64,
}

fn guard<T>(stats: &mut Stats, stage: &str, f: impl FnOnce() -> T) -> Option<T> {
    match panic::catch_unwind(AssertUnwindSafe(f)) {
        Ok(v) => Some(v),
        Err(_) => {
            *stats.panics.entry(stage.to_string()).or_default() += 1;
            if stats.panic_examples.len() < 12 {
                stats
                    .panic_examples
                    .push(format!("{stage}: {}", LAST_PANIC.lock().unwrap()));
            }
            None
        }
    }
}

fn pairing(b: &RelayBundle, stats: &mut Stats) {
    let calls: HashSet<&str> = b
        .turns
        .iter()
        .flat_map(|t| t.tool_calls.iter().map(|c| c.id.as_str()))
        .filter(|s| !s.is_empty())
        .collect();
    let results: HashSet<&str> = b
        .turns
        .iter()
        .flat_map(|t| t.tool_results.iter().map(|r| r.tool_call_id.as_str()))
        .filter(|s| !s.is_empty())
        .collect();
    if results.iter().any(|r| !calls.contains(r)) {
        stats.orphan_results += 1;
    }
    // a call without a result is only legitimate in the very last turns (session stopped mid-call)
    let last_idx = b.turns.len().saturating_sub(2);
    let dangling_early = b.turns.iter().take(last_idx).any(|t| {
        t.tool_calls
            .iter()
            .any(|c| !c.id.is_empty() && !results.contains(c.id.as_str()))
    });
    if dangling_early {
        stats.dangling_calls_not_last += 1;
    }
}

fn check_bundle(
    bundle: &RelayBundle,
    rng: &mut Rng,
    tmp: &Path,
    roots: &HarnessRoots,
    stats: &mut Stats,
) {
    let budget = 200 + rng.below(20_000);
    let opts = CompactOptions {
        budget_tokens: budget,
        attach_git_diff: false,
        ..Default::default()
    };
    let Some(c) = guard(stats, "compact", || compact_bundle(bundle, &opts)) else {
        return;
    };
    let tokens = c
        .compaction
        .as_ref()
        .map(|r| r.compacted_tokens)
        .unwrap_or(0);
    if tokens > budget {
        stats.over_budget += 1;
        stats.max_over_budget_tokens = stats.max_over_budget_tokens.max(tokens - budget);
        if stats.over_budget <= 8
            && let Ok(dir) = std::env::var("FUZZ_KEEP_DIR")
        {
            let _ = std::fs::create_dir_all(&dir);
            let _ = std::fs::write(
                format!("{dir}/overbudget-{}-{}.json", budget, stats.cases),
                serde_json::to_vec(bundle).unwrap_or_default(),
            );
        }
    }
    pairing(&c, stats);
    if rng.below(20) == 0 {
        stats.determinism_checks += 1;
        if let Some(c2) = guard(stats, "compact", || compact_bundle(bundle, &opts))
            && serde_json::to_string(&c.turns).ok() != serde_json::to_string(&c2.turns).ok()
        {
            stats.nondeterministic += 1;
        }
    }
    let targets = all_targets();
    let t = targets[rng.below(targets.len())];
    let p = out_path(tmp, t, &format!("case-{}", stats.cases));
    let Some(res) = guard(stats, "emit", || emit_session(&c, t, Some(&p), roots)) else {
        return;
    };
    let Ok(res) = res else {
        stats.emit_err += 1;
        return;
    };
    if t != ExportTarget::Markdown {
        match guard(stats, "reparse", || {
            parse_session_file(&res.output_path, None)
        }) {
            Some(Ok(_)) => stats.reparse_ok += 1,
            Some(Err(_)) => stats.reparse_err += 1,
            None => {}
        }
    }
    let _ = std::fs::remove_dir_all(tmp.join(format!("case-{}", stats.cases)));
    let _ = std::fs::remove_file(&res.output_path);
}

fn fuzz(seed_dir: &Path, cases: u64, rng_seed: u64, out: &Path) {
    let mut seeds: Vec<Vec<u8>> = Vec::new();
    for e in std::fs::read_dir(seed_dir).expect("seed dir") {
        let p = e.unwrap().path();
        if p.is_file() {
            seeds.push(std::fs::read(&p).unwrap());
        }
    }
    assert!(!seeds.is_empty(), "no seeds");
    let tmp = std::env::temp_dir().join(format!("relay-fuzz-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    let roots = HarnessRoots::from_env_and_home();
    let mut rng = Rng(rng_seed.max(1));
    let mut stats = Stats::default();
    let progress = out.with_extension("progress");
    let t0 = Instant::now();
    for case in 0..cases {
        stats.cases = case + 1;
        if case % 50 == 0 {
            let _ = std::fs::write(&progress, format!("{case}"));
        }
        let s = &seeds[rng.below(seeds.len())];
        let o = &seeds[rng.below(seeds.len())];
        let input = mutate(s, o, &mut rng);
        // auto-detect via a file path, plus every parser explicitly
        let mut harnesses: Vec<Option<Harness>> = vec![None];
        harnesses.extend(HARNESSES.iter().map(|h| Some(*h)));
        for h in harnesses {
            stats.parse_attempts += 1;
            let parsed = match h {
                Some(h) => guard(&mut stats, "parse", || parse_session_bytes(h, &input, None)),
                None => {
                    let p = tmp.join("auto.jsonl");
                    std::fs::write(&p, &input).unwrap();
                    guard(&mut stats, "parse", || parse_session_file(&p, None))
                }
            };
            match parsed {
                Some(Ok(b)) => {
                    stats.parse_ok += 1;
                    check_bundle(&b, &mut rng, &tmp, &roots, &mut stats);
                }
                Some(Err(_)) => stats.parse_err += 1,
                None => {}
            }
        }
    }
    let _ = std::fs::remove_dir_all(&tmp);
    let mut v = serde_json::to_value(&stats).unwrap();
    v["seconds"] = json!(t0.elapsed().as_secs_f64());
    v["seeds"] = json!(seeds.len());
    v["rng_seed"] = json!(rng_seed);
    std::fs::write(out, serde_json::to_string_pretty(&v).unwrap()).unwrap();
    println!("{}", serde_json::to_string_pretty(&v).unwrap());
}

// ------------------------------------------------------------------------------------------ corpus
fn flatten(b: &RelayBundle) -> String {
    let mut s = String::new();
    for t in &b.turns {
        s.push_str(&t.text);
        s.push('\n');
        for c in &t.tool_calls {
            s.push_str(&c.arguments.to_string());
            s.push('\n');
        }
        for r in &t.tool_results {
            s.push_str(&r.content);
            s.push('\n');
        }
    }
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn norm(s: &str, n: usize) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(n)
        .collect()
}

fn corpus(list: &Path, out: &Path) {
    let paths: Vec<PathBuf> = std::fs::read_to_string(list)
        .unwrap()
        .lines()
        .filter(|l| !l.is_empty())
        .map(PathBuf::from)
        .collect();
    let tmp = std::env::temp_dir().join(format!("relay-corpus-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    let roots = HarnessRoots::from_env_and_home();
    let mut stats = Stats::default();
    let budget = 12_000;
    let opts = CompactOptions {
        budget_tokens: budget,
        attach_git_diff: false,
        ..Default::default()
    };
    let chain = [
        Harness::ClaudeCode,
        Harness::Codex,
        Harness::Pi,
        Harness::OpenCode,
        Harness::Antigravity,
        Harness::ClaudeCode,
    ];
    let mut per_target_fail: BTreeMap<String, u64> = BTreeMap::new();
    let mut hop_over_budget = vec![0u64; chain.len()];
    let mut hop_goal_kept = vec![0u64; chain.len()];
    let mut hop_files_kept = vec![0u64; chain.len()];
    let mut hop_files_total = 0u64;
    let mut hop_err_kept = vec![0u64; chain.len()];
    let mut hop_err_total = 0u64;
    let mut hop_tokens: Vec<Vec<usize>> = vec![Vec::new(); chain.len()];
    let mut sessions_ok = 0u64;
    let mut goal_sessions = 0u64;
    let mut chain_failures: Vec<String> = Vec::new();
    let t0 = Instant::now();
    for (i, p) in paths.iter().enumerate() {
        stats.cases += 1;
        let Some(Ok(raw)) = guard(&mut stats, "parse", || parse_session_file(p, None)) else {
            stats.parse_err += 1;
            continue;
        };
        stats.parse_ok += 1;
        let Some(c0) = guard(&mut stats, "compact", || compact_bundle(&raw, &opts)) else {
            continue;
        };
        pairing(&c0, &mut stats);
        // single hop into every format
        for t in all_targets() {
            let op = out_path(&tmp, t, &format!("s{i}-{}", target_name(t)));
            let ok = match guard(&mut stats, "emit", || {
                emit_session(&c0, t, Some(&op), &roots)
            }) {
                Some(Ok(r)) => {
                    t == ExportTarget::Markdown
                        || matches!(
                            guard(&mut stats, "reparse", || parse_session_file(
                                &r.output_path,
                                None
                            )),
                            Some(Ok(_))
                        )
                }
                _ => false,
            };
            if !ok {
                *per_target_fail.entry(target_name(t)).or_default() += 1;
            }
        }
        // multi-hop chain
        let goal = norm(&c0.state.current_goal, 60);
        let files: Vec<String> = c0
            .state
            .files_edited
            .iter()
            .map(|f| f.path.clone())
            .collect();
        let errs: Vec<String> = c0
            .state
            .failing_commands
            .iter()
            .filter_map(|f| {
                f.error_output
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .map(|l| norm(l, 50))
            })
            .collect();
        if !goal.is_empty() {
            goal_sessions += 1;
        }
        hop_files_total += files.len() as u64;
        hop_err_total += errs.len() as u64;
        let mut cur = raw.clone();
        let mut chain_ok = true;
        for (h, target) in chain.iter().enumerate() {
            let Some(c) = guard(&mut stats, "compact", || compact_bundle(&cur, &opts)) else {
                chain_failures.push(format!("session {i} hop {h}: compact panic"));
                chain_ok = false;
                break;
            };
            let tok = c
                .compaction
                .as_ref()
                .map(|r| r.compacted_tokens)
                .unwrap_or(0);
            hop_tokens[h].push(tok);
            if tok > budget {
                hop_over_budget[h] += 1;
            }
            let t = ExportTarget::Harness(*target);
            let op = out_path(&tmp, t, &format!("s{i}-hop{h}"));
            let r = match guard(&mut stats, "emit", || {
                emit_session(&c, t, Some(&op), &roots)
            }) {
                Some(Ok(r)) => r,
                other => {
                    chain_failures.push(format!(
                        "session {i} hop {h} ({}): emit {:?}",
                        target.slug(),
                        other.map(|e| e.err().map(|x| x.to_string()))
                    ));
                    chain_ok = false;
                    break;
                }
            };
            let next = match guard(&mut stats, "reparse", || {
                parse_session_file(&r.output_path, None)
            }) {
                Some(Ok(b)) => b,
                other => {
                    chain_failures.push(format!(
                        "session {i} hop {h} ({}): reparse {:?}",
                        target.slug(),
                        other.map(|e| e.err().map(|x| x.to_string()))
                    ));
                    chain_ok = false;
                    break;
                }
            };
            let text = flatten(&next);
            if !goal.is_empty() && text.contains(&goal) {
                hop_goal_kept[h] += 1;
            }
            hop_files_kept[h] += files.iter().filter(|f| text.contains(f.as_str())).count() as u64;
            hop_err_kept[h] += errs.iter().filter(|e| text.contains(e.as_str())).count() as u64;
            cur = next;
        }
        if chain_ok {
            sessions_ok += 1;
        }
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
    }
    let med = |v: &Vec<usize>| {
        let mut v = v.clone();
        v.sort();
        v.get(v.len() / 2).copied().unwrap_or(0)
    };
    let report = json!({
        "sessions": paths.len(),
        "parsed": stats.parse_ok,
        "panics": stats.panics,
        "panic_examples": stats.panic_examples,
        "orphan_tool_results_after_compaction": stats.orphan_results,
        "dangling_tool_calls_not_at_end": stats.dangling_calls_not_last,
        "single_hop_failures_by_target": per_target_fail,
        "chain": chain.iter().map(|h| h.slug()).collect::<Vec<_>>(),
        "chain_completed": sessions_ok,
        "chain_failures": chain_failures,
        "hop_over_budget": hop_over_budget,
        "hop_median_tokens": hop_tokens.iter().map(med).collect::<Vec<_>>(),
        "goal_sessions": goal_sessions,
        "hop_goal_kept": hop_goal_kept,
        "edited_files_total": hop_files_total,
        "hop_edited_files_kept": hop_files_kept,
        "failing_error_lines_total": hop_err_total,
        "hop_error_lines_kept": hop_err_kept,
        "seconds": t0.elapsed().as_secs_f64(),
    });
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::write(out, serde_json::to_string_pretty(&report).unwrap()).unwrap();
    println!("{}", serde_json::to_string_pretty(&report).unwrap());
}

fn main() {
    panic::set_hook(Box::new(|info| {
        *LAST_PANIC.lock().unwrap() = info.to_string().chars().take(400).collect();
    }));
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("fuzz") => fuzz(
            Path::new(&args[2]),
            args[3].parse().unwrap(),
            args[4].parse().unwrap(),
            Path::new(&args[5]),
        ),
        Some("corpus") => corpus(Path::new(&args[2]), Path::new(&args[3])),
        _ => eprintln!(
            "usage: fuzz fuzz <seed_dir> <cases> <rng_seed> <out.json> | fuzz corpus <list.txt> <out.json>"
        ),
    }
}
