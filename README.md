# nix-gitlab-dag

Generate a [GitLab CI child pipeline][child] from the output of
[nix-eval-jobs][] (or the faster `iets eval-jobs` from [iets][]), with
one job per derivation and `needs` derived from the Nix dependency
graph. Derivations whose outputs are already in a binary cache or in
the local store get no job.

[child]: https://docs.gitlab.com/ci/pipelines/downstream_pipelines/#dynamic-child-pipelines
[nix-eval-jobs]: https://github.com/nix-community/nix-eval-jobs
[iets]: https://github.com/numtide/iets

<img width="2291" height="927" alt="gitlab-pipeline" src="https://github.com/user-attachments/assets/4423eaad-a0c5-4012-a439-b3714f3346aa" />


## Features

- No job is generated for derivations whose outputs are already in
  the local store or in a binary cache (`--check-cache-status`).
- Evaluation errors become failing jobs that show the error message.
- `needs` are computed from the whole derivation graph, which is read
  from `.drv` files in the Nix store. Derivations whose outputs are
  available are not traversed.
- Several attributes evaluating to the same derivation produce one
  real build job; the other jobs just need it.

## Usage

```sh
nix-eval-jobs --flake .#checks --force-recurse --check-cache-status \
    --gc-roots-dir gcroots > jobs.jsonl
nix-gitlab-dag < jobs.jsonl > child-pipeline.yml
```

The output is JSON, which is valid YAML. A summary of what will be
built is printed to stderr.

```
Usage: nix-gitlab-dag [OPTIONS] [JOBS.jsonl]

Options:
  -o, --output FILE   Write the pipeline to FILE instead of stdout
      --extends NAME  Make build jobs extend job template NAME instead of
                      the built-in `.nix-build` template. NAME must be
                      defined in a file added with --include.
      --include FILE  Add `include: local: FILE` to the pipeline (repeatable)
```

Every build job sets the variables `DRV` (path of the `.drv` file) and
`NIX_ATTR` (attribute name). The built-in template runs:

```sh
nix build --print-build-logs --no-link --print-out-paths "$DRV^*"
```

To do something else, e.g. push the results to a binary cache, write
your own template in your repository:

```yaml
# ci/nix-build.yml
.my-nix-build:
  variables:
    GIT_STRATEGY: none
  script:
    - nix build --print-build-logs --no-link --print-out-paths "$DRV^*" | tee out-paths
    - attic push --stdin my-cache < out-paths
```

and generate the pipeline with
`nix-gitlab-dag --include ci/nix-build.yml --extends .my-nix-build`.

## Using iets

[iets][] `eval-jobs` is a faster drop-in replacement for
`nix-eval-jobs`:

```sh
iets eval-jobs --flake .#checks --force-recurse --check-cache-status \
    --gc-roots-dir gcroots | nix-gitlab-dag > child-pipeline.yml
```

## GitLab CI example

```yaml
"nix eval":
  script:
    - nix-eval-jobs --flake .#checks --force-recurse --check-cache-status
      --gc-roots-dir "$CI_BUILDS_DIR/gcroots/$CI_PIPELINE_ID" > jobs.jsonl || true
    - nix-gitlab-dag jobs.jsonl > child-pipeline.yml
  artifacts:
    paths: [child-pipeline.yml]

"nix build":
  needs: ["nix eval"]
  trigger:
    include:
      - artifact: child-pipeline.yml
        job: "nix eval"
    strategy: depend
```

## Requirements and limitations

- The generated jobs build the `.drv` files instantiated by
  `nix-eval-jobs`, so they must run on a runner that shares the Nix
  store with the evaluating job (e.g. a shell runner on the same
  machine or a shared `/nix` volume). Use `--gc-roots-dir` so that the
  `.drv` files are not garbage-collected before the jobs run.
- GitLab limits the number of `needs` per job (50 by default). A
  warning is printed when a job exceeds it.

## Comparison with [nix-fast-build][]

With both tools, `.gitlab-ci.yml` stays short (see the
[example](#gitlab-ci-example) above). The differences are:

- **CI jobs:** `nix-fast-build` also uses `nix-eval-jobs` internally,
  but it builds everything in a single CI job. `nix-gitlab-dag`
  generates one job per derivation that needs to be built.
- **Start of builds:** `nix-fast-build` starts building the first
  derivations while evaluation is still running. `nix-gitlab-dag`
  waits until evaluation finishes. With the faster `iets eval-jobs`,
  this delay is small.
- **Failing dependencies:** Without `--fail-fast`, `nix-fast-build`
  may try to build a failing derivation several times, once for each
  derivation that depends on it. This can make CI very slow and waste
  resources. With `--fail-fast`, it stops at the first failure, so
  derivations that would build fine are not built (and thus not pushed
  to a binary cache). `nix-gitlab-dag` gives GitLab the real
  dependency graph, so everything that can be built is built, and jobs
  that depend on a failed job fail without being tried.
- **Logs:** The single log of `nix-fast-build` can be very long and
  hard to navigate, and GitLab may refuse to show it if it is too
  long. `nix-fast-build` can write JUnit XML, which GitLab shows as
  test results including the build output of each failed derivation,
  but only after the whole pipeline finishes. With `nix-gitlab-dag`,
  each derivation has its own job, so the log of a failed build can be
  inspected in the GitLab UI right away, without waiting for the rest
  of the pipeline.

[nix-fast-build]: https://github.com/Mic92/nix-fast-build

## License

MIT, see [LICENSE](LICENSE).
