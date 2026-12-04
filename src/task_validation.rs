//! Shared validation for personal plans and Team tasks.
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use uuid::Uuid;

pub(crate) fn nonempty_bounded(value: &str, max: usize) -> bool {
    !value.trim().is_empty() && value.len() <= max && !value.chars().any(|c| c == '\0')
}

/// Kahn's algorithm over "task depends on blocked_by" edges. Every node must be
/// present in `nodes`; missing or self edges are rejected as malformed.
pub fn acyclic(nodes: &BTreeSet<Uuid>, edges: &BTreeMap<Uuid, Vec<Uuid>>) -> bool {
    let mut indegree: BTreeMap<Uuid, usize> = nodes.iter().map(|id| (*id, 0)).collect();
    let mut outgoing: BTreeMap<Uuid, Vec<Uuid>> = BTreeMap::new();
    for (task, dependencies) in edges {
        let Some(task_degree) = indegree.get_mut(task) else {
            return false;
        };
        let mut seen = BTreeSet::new();
        for dependency in dependencies {
            if !nodes.contains(dependency) || dependency == task || !seen.insert(*dependency) {
                return false;
            }
            outgoing.entry(*dependency).or_default().push(*task);
            *task_degree += 1;
        }
    }
    let mut queue: VecDeque<Uuid> = indegree
        .iter()
        .filter(|(_, degree)| **degree == 0)
        .map(|(id, _)| *id)
        .collect();
    let mut visited = 0usize;
    while let Some(id) = queue.pop_front() {
        visited += 1;
        if let Some(next) = outgoing.get(&id) {
            for candidate in next {
                let degree = indegree.get_mut(candidate).expect("known node");
                *degree -= 1;
                if *degree == 0 {
                    queue.push_back(*candidate);
                }
            }
        }
    }
    visited == nodes.len()
}
