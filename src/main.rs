//! Generate a GitLab CI child pipeline from the output of
//! `nix-eval-jobs --check-cache-status`.
//!
//! One job is generated for each derivation whose outputs are neither
//! in the local store nor in a binary cache, and for each evaluation
//! error. The `needs` of each job list the minimal set of other jobs
//! that must finish first (see [graph]).

mod drv;
mod graph;

use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::process::ExitCode;

const BUILTIN_TEMPLATE: &str = ".nix-build";

/// Default value of GitLab's `ci_max_needs` setting.
const GITLAB_MAX_NEEDS: usize = 50;

/// Top-level keys that cannot be used as job names.
const RESERVED: &[&str] = &[
    "after_script",
    "before_script",
    "cache",
    "default",
    "image",
    "include",
    "pages",
    "services",
    "stages",
    "types",
    "variables",
    "workflow",
];

const USAGE: &str = "\
Usage: nix-gitlab-dag [OPTIONS] [JOBS.jsonl]

Read the output of `nix-eval-jobs --check-cache-status` (from JOBS.jsonl
or stdin) and write a GitLab CI child pipeline (JSON, which is valid
YAML) with one job for each derivation that is not yet built nor cached
and for each evaluation error. Jobs have minimal `needs` derived from
the derivation graph, which is read from .drv files in the Nix store.

Generated build jobs set variables DRV (the .drv path) and NIX_ATTR.

Options:
  -o, --output FILE   Write the pipeline to FILE instead of stdout
      --extends NAME  Make build jobs extend job template NAME instead of
                      the built-in `.nix-build` template. NAME must be
                      defined in a file added with --include.
      --include FILE  Add `include: local: FILE` to the pipeline (repeatable)
  -h, --help          Print this help
  -V, --version       Print version
";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EvalJob {
    attr: String,
    drv_path: Option<String>,
    error: Option<String>,
    /// "local", "cached" or "notBuilt" (nix-eval-jobs >= 2.24)
    cache_status: Option<String>,
    /// Older nix-eval-jobs versions
    is_cached: Option<bool>,
}

enum Status<'a> {
    Error(&'a str),
    Cached,
    Local,
    Build(&'a str),
}

impl EvalJob {
    fn status(&self) -> Status<'_> {
        if let Some(e) = &self.error {
            return Status::Error(e);
        }
        let Some(drv) = &self.drv_path else {
            return Status::Error("nix-eval-jobs output contains no drvPath");
        };
        match (self.cache_status.as_deref(), self.is_cached) {
            (Some("cached"), _) => Status::Cached,
            (Some("local"), _) => Status::Local,
            (None, Some(true)) => Status::Cached,
            _ => Status::Build(drv),
        }
    }
}

struct Options {
    input: Option<String>,
    output: Option<String>,
    extends: Option<String>,
    includes: Vec<String>,
}

fn parse_args() -> Result<Options, String> {
    let mut opts = Options {
        input: None,
        output: None,
        extends: None,
        includes: Vec::new(),
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} requires an argument"));
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            "-V" | "--version" => {
                println!("nix-gitlab-dag {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            "-o" | "--output" => opts.output = Some(value()?),
            "--extends" => opts.extends = Some(value()?),
            "--include" => opts.includes.push(value()?),
            a if a.starts_with('-') && a != "-" => return Err(format!("unknown option {a}")),
            _ if opts.input.is_some() => return Err("too many arguments".into()),
            _ => opts.input = Some(arg),
        }
    }
    Ok(opts)
}

fn read_jobs(input: &mut dyn BufRead) -> Result<Vec<EvalJob>, String> {
    let mut jobs = Vec::new();
    for (i, line) in input.lines().enumerate() {
        let line = line.map_err(|e| e.to_string())?;
        if line.trim().is_empty() {
            continue;
        }
        jobs.push(serde_json::from_str(&line).map_err(|e| format!("line {}: {e}", i + 1))?);
    }
    Ok(jobs)
}

fn job_name(attr: &str) -> String {
    if RESERVED.contains(&attr) || attr.starts_with('.') {
        format!("nix:{attr}")
    } else {
        attr.to_owned()
    }
}

fn job(variables: Value, script: Value) -> Map<String, Value> {
    let mut job = Map::new();
    // Without rules, jobs default to `only: [branches, tags]`, which
    // excludes child pipelines of merge request pipelines.
    job.insert("rules".into(), json!([{ "when": "on_success" }]));
    job.insert("variables".into(), variables);
    if !script.is_null() {
        job.insert("script".into(), script);
    }
    job
}

/// Generates the pipeline. Returns the pipeline and warnings.
///
/// `load` is called with the store path of a `.drv` file and returns
/// the store paths of its input derivations (see [`load_drv`]). It is
/// called at most once per derivation reachable from the derivations to
/// build, except below derivations whose outputs are available. Making
/// it a parameter allows testing without a Nix store.
fn generate<L>(jobs: &[EvalJob], opts: &Options, load: L) -> Result<(Value, Vec<String>), String>
where
    L: FnMut(&str) -> Result<Vec<String>, String>,
{
    let mut warnings = Vec::new();

    // Unique derivations to build; the first attribute building a
    // derivation gives the name of its job.
    let mut build_drvs: Vec<String> = Vec::new();
    let mut build_job_of: HashMap<&str, usize> = HashMap::new();
    let mut available: HashSet<String> = HashSet::new();
    for j in jobs {
        match j.status() {
            Status::Build(drv) => {
                build_job_of.entry(drv).or_insert_with(|| {
                    build_drvs.push(drv.to_owned());
                    build_drvs.len() - 1
                });
            }
            Status::Cached | Status::Local => {
                available.insert(j.drv_path.clone().unwrap());
            }
            Status::Error(_) => {}
        }
    }
    let needs = graph::reduced_needs(&build_drvs, &available, load)?;
    let mut build_job_name: Vec<Option<String>> = vec![None; build_drvs.len()];

    let mut pipeline = Map::new();
    pipeline.insert(
        "workflow".into(),
        json!({ "rules": [{ "when": "always" }] }),
    );
    if !opts.includes.is_empty() {
        let inc: Vec<Value> = opts
            .includes
            .iter()
            .map(|f| json!({ "local": f }))
            .collect();
        pipeline.insert("include".into(), inc.into());
    }
    let template = match &opts.extends {
        Some(name) => name.as_str(),
        None => {
            pipeline.insert(
                BUILTIN_TEMPLATE.into(),
                json!({
                    "variables": { "GIT_STRATEGY": "none" },
                    "script": [
                        "if [ ! -e \"$DRV\" ]; then echo \"$DRV is not in the Nix store of this runner. Jobs must run on a runner sharing the store with nix-eval-jobs.\"; exit 1; fi",
                        "nix build --print-build-logs --no-link --print-out-paths \"$DRV^*\""
                    ]
                }),
            );
            BUILTIN_TEMPLATE
        }
    };

    let mut sorted: Vec<&EvalJob> = jobs.iter().collect();
    sorted.sort_by(|a, b| a.attr.cmp(&b.attr));
    // Assign names to build jobs first, so that `needs` can refer to them.
    for j in &sorted {
        if let Status::Build(drv) = j.status() {
            let name = &mut build_job_name[build_job_of[drv]];
            if name.is_none() {
                *name = Some(job_name(&j.attr));
            }
        }
    }
    let mut seen_names = HashSet::new();
    for j in &sorted {
        let name = job_name(&j.attr);
        if !seen_names.insert(name.clone()) {
            return Err(format!("duplicate job name {name}"));
        }
        let job = match j.status() {
            Status::Cached | Status::Local => continue,
            Status::Error(e) => job(
                json!({ "GIT_STRATEGY": "none", "EVAL_ERROR": e }),
                json!([
                    "printf \"Evaluation failed:\\n%s\\n\" \"$EVAL_ERROR\"",
                    "exit 1"
                ]),
            ),
            Status::Build(drv) => {
                let idx = build_job_of[drv];
                let canonical = build_job_name[idx].as_ref().unwrap();
                let job_needs: Vec<&String> = if *canonical != name {
                    // Another attribute evaluating to the same derivation.
                    vec![canonical]
                } else {
                    let mut n: Vec<&String> = needs[idx]
                        .iter()
                        .map(|&k| build_job_name[k].as_ref().unwrap())
                        .collect();
                    n.sort();
                    n
                };
                if job_needs.len() > GITLAB_MAX_NEEDS {
                    warnings.push(format!(
                        "job {name} needs {} jobs; GitLab's default limit is {GITLAB_MAX_NEEDS}",
                        job_needs.len()
                    ));
                }
                let mut job = job(json!({ "DRV": drv, "NIX_ATTR": j.attr }), Value::Null);
                job.insert("extends".into(), template.into());
                job.insert("needs".into(), json!(job_needs));
                job
            }
        };
        pipeline.insert(name, job.into());
    }
    if sorted
        .iter()
        .all(|j| matches!(j.status(), Status::Cached | Status::Local))
    {
        pipeline.insert(
            "all cached".into(),
            job(
                json!({ "GIT_STRATEGY": "none" }),
                json!(["echo All derivations are already built or cached"]),
            )
            .into(),
        );
    }
    Ok((pipeline.into(), warnings))
}

fn print_summary(jobs: &[EvalJob]) {
    let mut sorted: Vec<&EvalJob> = jobs.iter().collect();
    sorted.sort_by(|a, b| a.attr.cmp(&b.attr));
    let section = |title: &str, pred: &dyn Fn(&Status) -> bool| {
        eprintln!("{title}:");
        for j in &sorted {
            let st = j.status();
            if pred(&st) {
                let suffix = if matches!(st, Status::Error(_)) {
                    " (evaluation error)"
                } else {
                    ""
                };
                eprintln!("  {}{suffix}", j.attr);
            }
        }
    };
    section("In binary cache (no job generated)", &|s| {
        matches!(s, Status::Cached)
    });
    section("In local store (no job generated)", &|s| {
        matches!(s, Status::Local)
    });
    section("To build", &|s| {
        matches!(s, Status::Build(_) | Status::Error(_))
    });
}

/// Returns the input derivations of the derivation at `path` by
/// reading and parsing the `.drv` file from the Nix store.
fn load_drv(path: &str) -> Result<Vec<String>, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    drv::input_drvs(&text).map_err(|e| format!("{path}: {e}"))
}

fn run() -> Result<(), String> {
    let opts = parse_args()?;
    let jobs = match opts.input.as_deref() {
        None | Some("-") => read_jobs(&mut io::stdin().lock())?,
        Some(f) => read_jobs(&mut BufReader::new(
            fs::File::open(f).map_err(|e| format!("{f}: {e}"))?,
        ))?,
    };
    if jobs.is_empty() {
        return Err("no jobs in input".into());
    }
    print_summary(&jobs);
    let (pipeline, warnings) = generate(&jobs, &opts, load_drv)?;
    for w in warnings {
        eprintln!("warning: {w}");
    }
    let mut text = serde_json::to_string_pretty(&pipeline).unwrap();
    text.push('\n');
    match &opts.output {
        Some(f) => fs::write(f, text).map_err(|e| format!("{f}: {e}")),
        None => io::stdout()
            .write_all(text.as_bytes())
            .map_err(|e| e.to_string()),
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("nix-gitlab-dag: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts() -> Options {
        Options {
            input: None,
            output: None,
            extends: None,
            includes: vec![],
        }
    }

    fn pipeline_for(input: &str, graph: &[(&str, &[&str])]) -> Value {
        let jobs = read_jobs(&mut input.as_bytes()).unwrap();
        let map: HashMap<&str, &[&str]> = graph.iter().copied().collect();
        generate(&jobs, &opts(), |p| {
            Ok(map[p].iter().map(|s| s.to_string()).collect())
        })
        .unwrap()
        .0
    }

    #[test]
    fn pipeline() {
        let input = r#"
{"attr":"x86_64-linux.a","drvPath":"/a.drv","cacheStatus":"notBuilt"}
{"attr":"x86_64-linux.b","drvPath":"/b.drv","cacheStatus":"notBuilt"}
{"attr":"x86_64-linux.c","drvPath":"/c.drv","cacheStatus":"notBuilt"}
{"attr":"x86_64-linux.cached","drvPath":"/d.drv","cacheStatus":"cached"}
{"attr":"x86_64-linux.alias","drvPath":"/a.drv","cacheStatus":"notBuilt"}
{"attr":"x86_64-linux.broken","error":"oops"}
"#;
        let g: &[(&str, &[&str])] = &[
            ("/a.drv", &["/b.drv", "/c.drv", "/d.drv"]),
            ("/b.drv", &["/c.drv"]),
            ("/c.drv", &[]),
        ];
        let p = pipeline_for(input, g);
        assert_eq!(p["x86_64-linux.a"]["needs"], json!(["x86_64-linux.b"]));
        assert_eq!(p["x86_64-linux.a"]["extends"], json!(".nix-build"));
        assert_eq!(p["x86_64-linux.a"]["variables"]["DRV"], json!("/a.drv"));
        assert_eq!(p["x86_64-linux.b"]["needs"], json!(["x86_64-linux.c"]));
        assert_eq!(p["x86_64-linux.c"]["needs"], json!([]));
        assert_eq!(p["x86_64-linux.alias"]["needs"], json!(["x86_64-linux.a"]));
        assert_eq!(
            p["x86_64-linux.broken"]["variables"]["EVAL_ERROR"],
            json!("oops")
        );
        assert!(p.get("x86_64-linux.cached").is_none());
        assert!(p.get("all cached").is_none());
        assert!(p.get(".nix-build").is_some());
    }

    #[test]
    fn all_cached() {
        let input = r#"{"attr":"a","drvPath":"/a.drv","cacheStatus":"local"}
{"attr":"b","drvPath":"/b.drv","isCached":true}"#;
        let p = pipeline_for(input, &[]);
        assert!(p.get("all cached").is_some());
        assert!(p.get("a").is_none());
    }

    #[test]
    fn custom_template() {
        let jobs = read_jobs(
            &mut r#"{"attr":"default","drvPath":"/a.drv","cacheStatus":"notBuilt"}"#.as_bytes(),
        )
        .unwrap();
        let o = Options {
            extends: Some(".my-build".into()),
            includes: vec!["ci/build.yml".into()],
            ..opts()
        };
        let (p, _) = generate(&jobs, &o, |_| Ok(vec![])).unwrap();
        assert!(p.get(".nix-build").is_none());
        assert_eq!(p["include"], json!([{ "local": "ci/build.yml" }]));
        assert_eq!(p["nix:default"]["extends"], json!(".my-build"));
    }
}
