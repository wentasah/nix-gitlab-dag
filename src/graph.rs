//! Computation of minimal job dependencies from the derivation graph.
//!
//! Job A depends on job B if B's derivation is reachable from A's
//! derivation in the derivation graph, possibly through derivations
//! that are not jobs. The `needs` of a job is the transitive reduction
//! of this relation: B is omitted if it is reachable via another job C
//! that A depends on.

use std::collections::{HashMap, HashSet};

/// Fixed-size set of job indices.
#[derive(Clone)]
struct BitSet(Vec<u64>);

impl BitSet {
    fn new(n: usize) -> Self {
        BitSet(vec![0; n.div_ceil(64)])
    }
    fn insert(&mut self, i: usize) {
        self.0[i / 64] |= 1 << (i % 64);
    }
    fn contains(&self, i: usize) -> bool {
        self.0[i / 64] & (1 << (i % 64)) != 0
    }
    fn union_with(&mut self, other: &BitSet) {
        for (a, b) in self.0.iter_mut().zip(&other.0) {
            *a |= b;
        }
    }
    fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        self.0.iter().enumerate().flat_map(|(w, &bits)| {
            (0..64)
                .filter(move |b| bits & (1 << b) != 0)
                .map(move |b| w * 64 + b)
        })
    }
}

/// A derivation in the derivation graph.
///
/// Nodes and jobs are numbered independently: a node is identified by
/// its index in [`Graph::nodes`], a job by its index in the `jobs`
/// argument of [`reduced_needs`] (which is also the bit position in
/// [`BitSet`]s and the value returned in the `needs` lists).
///
/// Every job has exactly one node (its derivation), but most nodes are
/// not jobs: they are intermediate derivations (libraries, build tools,
/// sources, ...) that are not built by a separate CI job. They only
/// propagate dependencies between jobs. Several jobs never share a node,
/// because the caller deduplicates job derivations.
struct Node {
    /// Store path of the `.drv` file.
    path: String,
    /// Index of the job building this derivation, or `None` if this
    /// derivation is not a job.
    job: Option<usize>,
    /// Node indices of input derivations. Empty until the node is
    /// visited, and for derivations in [`Graph::skip`].
    inputs: Vec<usize>,
    /// The node was visited (its inputs are loaded); used to detect
    /// already scheduled nodes during the DFS.
    visiting: bool,
    /// Indices of jobs reachable from this node (excluding the node
    /// itself, even if it is a job). Set when the DFS finishes the node.
    reach: Option<BitSet>,
}

struct Graph<'a, L> {
    /// All derivations seen so far, indexed by node index.
    nodes: Vec<Node>,
    /// Maps a store path to its node index.
    index: HashMap<String, usize>,
    /// Derivations whose inputs are not examined.
    skip: &'a HashSet<String>,
    /// Returns input derivations of a derivation (see [`reduced_needs`]).
    load: L,
    njobs: usize,
}

impl<L: FnMut(&str) -> Result<Vec<String>, String>> Graph<'_, L> {
    fn intern(&mut self, path: &str) -> usize {
        if let Some(&n) = self.index.get(path) {
            return n;
        }
        let n = self.nodes.len();
        self.nodes.push(Node {
            path: path.to_owned(),
            job: None,
            inputs: Vec::new(),
            visiting: false,
            reach: None,
        });
        self.index.insert(path.to_owned(), n);
        n
    }

    /// Computes `reach` of `root` and all nodes below it (iterative
    /// post-order DFS, because derivation graphs can be very deep).
    fn compute_reach(&mut self, root: usize) -> Result<(), String> {
        let mut stack = vec![(root, false)];
        while let Some((n, post)) = stack.pop() {
            if post {
                let mut r = BitSet::new(self.njobs);
                for &c in &self.nodes[n].inputs {
                    let child = &self.nodes[c];
                    let Some(cr) = &child.reach else {
                        return Err(format!(
                            "dependency cycle between {} and {}",
                            self.nodes[n].path, child.path
                        ));
                    };
                    if let Some(j) = child.job {
                        r.insert(j);
                    }
                    r.union_with(cr);
                }
                self.nodes[n].reach = Some(r);
                continue;
            }
            if self.nodes[n].reach.is_some() || self.nodes[n].visiting {
                continue;
            }
            self.nodes[n].visiting = true;
            // Do not descend below derivations whose outputs are
            // already available: building them requires nothing.
            if !self.skip.contains(&self.nodes[n].path) {
                let inputs = (self.load)(&self.nodes[n].path)?;
                let inputs = inputs.iter().map(|p| self.intern(p)).collect();
                self.nodes[n].inputs = inputs;
            }
            stack.push((n, true));
            for &c in &self.nodes[n].inputs {
                if self.nodes[c].reach.is_none() && !self.nodes[c].visiting {
                    stack.push((c, false));
                }
            }
        }
        Ok(())
    }
}

/// For each job (given by its derivation path), returns the indices of
/// jobs it directly needs after transitive reduction.
///
/// `skip` contains derivations whose outputs are known to be available
/// (their inputs are not examined).
///
/// `load` is called with the store path of a derivation and returns the
/// store paths of its input derivations (the `inputDrvs` of the `.drv`
/// file). It is called lazily, at most once per derivation, and only
/// for derivations reachable from `jobs` without passing through `skip`.
/// An error returned by `load` aborts the computation and is returned.
pub fn reduced_needs<L>(
    jobs: &[String],
    skip: &HashSet<String>,
    load: L,
) -> Result<Vec<Vec<usize>>, String>
where
    L: FnMut(&str) -> Result<Vec<String>, String>,
{
    let mut g = Graph {
        nodes: Vec::new(),
        index: HashMap::new(),
        skip,
        load,
        njobs: jobs.len(),
    };
    // Mapping job index -> node index; the reverse mapping is Node::job.
    let roots: Vec<usize> = jobs.iter().map(|p| g.intern(p)).collect();
    for (j, &n) in roots.iter().enumerate() {
        g.nodes[n].job = Some(j);
    }
    for &n in &roots {
        g.compute_reach(n)?;
    }
    let reach = |j: usize| g.nodes[roots[j]].reach.as_ref().unwrap();
    Ok((0..jobs.len())
        .map(|j| {
            let deps = reach(j);
            let mut indirect = BitSet::new(jobs.len());
            for k in deps.iter() {
                indirect.union_with(reach(k));
            }
            deps.iter().filter(|&k| !indirect.contains(k)).collect()
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(edges: &[(&str, &[&str])], jobs: &[&str], skip: &[&str]) -> Vec<Vec<usize>> {
        let map: HashMap<&str, &[&str]> = edges.iter().copied().collect();
        let jobs: Vec<String> = jobs.iter().map(|s| s.to_string()).collect();
        let skip = skip.iter().map(|s| s.to_string()).collect();
        reduced_needs(&jobs, &skip, |p| {
            Ok(map
                .get(p)
                .ok_or(format!("unknown {p}"))?
                .iter()
                .map(|s| s.to_string())
                .collect())
        })
        .unwrap()
    }

    #[test]
    fn transitive_reduction() {
        // a -> b -> c, a -> c
        let g: &[(&str, &[&str])] = &[("a", &["b", "c"]), ("b", &["c"]), ("c", &[])];
        assert_eq!(run(g, &["a", "b", "c"], &[]), [vec![1], vec![2], vec![]]);
    }

    #[test]
    fn through_non_job_derivations() {
        // a -> x -> b -> y -> c; x, y are not jobs
        let g: &[(&str, &[&str])] = &[
            ("a", &["x"]),
            ("x", &["b"]),
            ("b", &["y"]),
            ("y", &["c"]),
            ("c", &[]),
        ];
        assert_eq!(run(g, &["a", "b", "c"], &[]), [vec![1], vec![2], vec![]]);
        assert_eq!(run(g, &["a", "c"], &[]), [vec![1], vec![]]);
    }

    #[test]
    fn diamond() {
        // a -> {b, c} -> d
        let g: &[(&str, &[&str])] = &[("a", &["b", "c"]), ("b", &["d"]), ("c", &["d"]), ("d", &[])];
        assert_eq!(
            run(g, &["a", "b", "c", "d"], &[]),
            [vec![1, 2], vec![3], vec![3], vec![]]
        );
    }

    #[test]
    fn skipped_derivations_are_not_traversed() {
        // a -> x -> c, but x is available, so a does not need c.
        let g: &[(&str, &[&str])] = &[("a", &["x"]), ("c", &[])];
        assert_eq!(run(g, &["a", "c"], &["x"]), [Vec::<usize>::new(), vec![]]);
    }

    #[test]
    fn many_jobs() {
        // Chain of 200 jobs (more than one bitset word).
        let names: Vec<String> = (0..200).map(|i| format!("j{i}")).collect();
        let jobs = names.clone();
        let res = reduced_needs(&jobs, &HashSet::new(), |p| {
            let i: usize = p[1..].parse().unwrap();
            // Each job depends on all lower ones.
            Ok(names[..i].to_vec())
        })
        .unwrap();
        assert!(res[0].is_empty());
        for (i, needs) in res.iter().enumerate().skip(1) {
            assert_eq!(needs, &[i - 1]);
        }
    }
}
