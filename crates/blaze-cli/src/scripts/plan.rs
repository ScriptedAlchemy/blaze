//! Script runs reachable from checked crates. Build dependencies can have producer scripts
//! without a crate in the check world. The merged tree is native-only; `Consumer` remains a
//! planner distinction between a checked run and a standalone host-dependency producer.

use blaze_ids::{ContentId, Hasher};
use blaze_manifest::lock::{Checksum, Lock};
use blaze_own::{AVec, Alloc};
use blaze_unit_graph::{UnitGraph, UnitId};
use blaze_world::{CheckoutPath, PathKind, Side};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Consumer {
    Checked,
    HostDependency,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RunId {
    pub(crate) unit: UnitId,
    pub(crate) side: Side,
    pub(crate) consumer: Consumer,
}

impl RunId {
    fn dependency(unit: UnitId, side: Side) -> Self {
        Self { unit, side, consumer: Consumer::HostDependency }
    }

    pub(crate) fn slot(self) -> usize {
        match (self.consumer, self.side) {
            (Consumer::Checked, Side::Target) => 0,
            (Consumer::Checked, Side::Macro) => 1,
            (Consumer::HostDependency, _) => 2,
        }
    }
}

pub(crate) struct RunPlan<'a> {
    pub(crate) id: RunId,
    pub(crate) inputs: AVec<'a, RunId>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PlanError {
    MissingHostServedLibrary { unit: UnitId },
}

impl core::fmt::Display for PlanError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::MissingHostServedLibrary { unit } => write!(
                f,
                "build-script unit {} has no `for_host` library to serve a standalone host run",
                unit.0
            ),
        }
    }
}

/// Select the unit whose cfg and dependency edges a script sees. Only checked packages
/// can be binary-only. A standalone host dependency requires a host library or proc macro.
pub(crate) fn served_for(graph: &UnitGraph<'_>, script: UnitId, consumer: Consumer) -> Option<UnitId> {
    let mut first = None;
    for (at, unit) in graph.units.iter().enumerate() {
        if unit.build_script != Some(script) {
            continue;
        }
        if consumer == Consumer::HostDependency && !unit.for_host {
            continue;
        }
        let id = UnitId(at as u32);
        if matches!(unit.kind, blaze_unit_graph::UnitKind::Lib | blaze_unit_graph::UnitKind::ProcMacro) {
            return Some(id);
        }
        if consumer == Consumer::Checked {
            first.get_or_insert(id);
        }
    }
    first
}

pub(crate) fn host_served(graph: &UnitGraph<'_>, script: UnitId) -> Result<UnitId, PlanError> {
    served_for(graph, script, Consumer::HostDependency).ok_or(PlanError::MissingHostServedLibrary { unit: script })
}

fn links_inputs_for<'g>(
    graph: &'g UnitGraph<'_>,
    script: UnitId,
    consumer: Consumer,
) -> Vec<(UnitId, &'g str)> {
    let Some(serves) = served_for(graph, script, consumer) else { return Vec::new() };
    let mut inputs: Vec<(UnitId, &str)> = graph.units[serves.index()]
        .deps
        .iter()
        .filter_map(|dep| {
            let unit = &graph.units[dep.unit.index()];
            Some((unit.build_script?, unit.links.as_ref()?.as_str()))
        })
        .collect();
    inputs.sort_unstable();
    inputs.dedup();
    inputs
}

/// The direct/transitive `links` edges a run of `script` reads, for its planner consumer: the one
/// projection both the planner's input edges and the drive's `DEP_*` producers use.
pub(crate) fn links_closure_for<'g>(
    graph: &'g UnitGraph<'_>,
    script: UnitId,
    consumer: Consumer,
) -> Vec<(UnitId, &'g str, bool)> {
    links_edges_for(graph, script, consumer)
        .into_iter()
        .fold(Vec::new(), |mut found, (_, unit, links, direct)| {
            match found.iter_mut().find(|(seen, _, _)| *seen == unit) {
                Some(seen) => seen.2 |= direct,
                None => found.push((unit, links, direct)),
            }
            found
        })
}

/// Exact parent/child `links` edges for one consumer projection. Unlike the flattened closure,
/// this preserves which script reads each upstream producer, which metadata mounting needs.
pub(crate) fn links_edges_for<'g>(
    graph: &'g UnitGraph<'_>,
    script: UnitId,
    consumer: Consumer,
) -> Vec<(UnitId, UnitId, &'g str, bool)> {
    let mut edges: Vec<(UnitId, UnitId, &'g str, bool)> = Vec::new();
    let mut stack: Vec<(UnitId, UnitId, &'g str, bool)> = links_inputs_for(graph, script, consumer)
        .into_iter()
        .map(|(unit, links)| (script, unit, links, true))
        .collect();
    let mut seen_edges = std::collections::HashSet::new();
    let mut seen_children = std::collections::HashSet::new();
    while let Some((parent, child, links, direct)) = stack.pop() {
        let key = (parent, child, links);
        if !seen_edges.insert(key) {
            continue;
        }
        edges.push((parent, child, links, direct));
        if seen_children.insert(child) {
            stack.extend(links_inputs_for(graph, child, consumer).into_iter().map(|(up, links)| (child, up, links, false)));
        }
    }
    edges.sort_unstable_by_key(|(parent, child, _, _)| (*parent, *child));
    edges
}

/// The build-script units of a graph topologically ordered by one consumer's `links` edges.
/// Each comes after every script it reads through that exact projection (Kahn's; ties by unit
/// id; a cycle is refused). Wave-0 and wave-1 call this; the planner's own walk is the same
/// projection so they agree (finding 5).
pub(crate) fn links_order_for<'g>(
    graph: &'g UnitGraph<'_>,
    consumer: Consumer,
) -> Result<Vec<UnitId>, blaze_proc_macro::script_unit::UnitScriptError> {
    // Walk every script of the graph once and collect its edges under this consumer
    // projection, then hand that exact adjacency to the shared topological sorter. This
    // mirrors what wave-0 calls now and what wave-1 passes to metadata mounting: all three
    // walks agree (finding 5).
    let mut adjacency: Vec<(UnitId, UnitId)> = Vec::new();
    for (at, unit) in graph.units.iter().enumerate() {
        if unit.kind != blaze_unit_graph::UnitKind::BuildScript {
            continue;
        }
        let script = UnitId(at as u32);
        let edges = links_edges_for(graph, script, consumer);
        for (parent, child, _, _) in edges {
            adjacency.push((parent, child));
        }
    }
    blaze_proc_macro::script_unit::links_order_adjacency(graph, &adjacency)
}

/// Each root and its reachable host producers. A run's inputs include its `links` reads and
/// the scripts of the libraries compiled into it. Reading a build-dependency output does not
/// make it `DEP_*` metadata. That still follows the separate `links` projection.
pub(crate) fn runs<'a>(
    graph: &UnitGraph<'_>,
    roots: impl Iterator<Item = RunId>,
    alloc: Alloc<'a>,
) -> Result<AVec<'a, RunPlan<'a>>, PlanError> {
    let mut plans = AVec::new_in(alloc);
    let mut pending = AVec::new_in(alloc);
    pending.extend(roots);
    let mut seen = AVec::new_in(alloc);
    seen.resize(graph.units.len(), 0u8);
    let mut libraries = AVec::new_in(alloc);
    let mut reached = AVec::new_in(alloc);
    reached.resize(graph.units.len(), 0usize);
    let mut walk = 0usize;
    while let Some(id) = pending.pop() {
        let mark = &mut seen[id.unit.index()];
        let bit = 1 << id.slot();
        if *mark & bit != 0 {
            continue;
        }
        *mark |= bit;
        let mut inputs = AVec::new_in(alloc);
        if id.consumer == Consumer::HostDependency {
            host_served(graph, id.unit)?;
        }
        let closure = links_closure_for(graph, id.unit, id.consumer);
        for (unit, _, _) in closure {
            // A links producer is consumed with the same placement as the reader's projection.
            // Build-dependency walks below separately create host-only producer slots.
            let consumer = id.consumer;
            inputs.push(RunId { unit, side: id.side, consumer });
        }
        // On a script unit the resolver leaves only build-dependency edges. On the libraries
        // reached from it there are only normal dependency edges. Follow each library once.
        walk += 1;
        libraries.extend(graph.units[id.unit.index()].deps.iter().map(|dep| dep.unit));
        while let Some(lib) = libraries.pop() {
            let mark = &mut reached[lib.index()];
            if *mark == walk {
                continue;
            }
            *mark = walk;
            let lib = &graph.units[lib.index()];
            if let Some(unit) = lib.build_script {
                // Build-dependency producers execute on the host, regardless of the consumer
                // side that requested the checked crate's run.
                inputs.push(RunId::dependency(unit, Side::Target));
            }
            libraries.extend(lib.deps.iter().map(|dep| dep.unit));
        }
        inputs.sort_unstable_by_key(|input| (input.unit, input.slot()));
        inputs.dedup();
        for input in inputs.iter().copied() {
            pending.push(input);
        }
        plans.push(RunPlan { id, inputs });
    }
    Ok(plans)
}

/// A standalone producer has no crate key. Its source covers the pinned package, the script
/// and its host configuration. Module bytes and the outputs of other scripts are task reads.
pub(crate) fn dependency_source(
    graph: &UnitGraph<'_>,
    lock: &Lock<'_>,
    paths: &[CheckoutPath<'_>],
    unit: UnitId,
    side: Side,
) -> Option<ContentId> {
    let script = &graph.units[unit.index()];
    let consumer = &graph.units[served_for(graph, unit, Consumer::HostDependency)?.index()];
    let package = lock.package(script.package);
    let mut hash = Hasher::new("blaze build-dependency script source 3");
    hash.part(match side {
        Side::Target => b"host",
        Side::Macro => b"macro",
    });
    hash.part(crate::graph::TRIPLE.as_bytes()).part(script.name.as_bytes()).part(script.version.as_bytes())
        .part(package.source_text.as_bytes()).part(script.root.as_bytes())
        .opt_part(script.links.as_ref().map(|links| links.as_str()));
    hash.opt_part(match &package.checksum {
        Checksum::Absent => None,
        Checksum::Sha256(sum) => Some(sum.as_bytes()),
    });
    if let Some(path) = paths.iter().find(|path| path.id == script.package) {
        hash.part(match path.kind {
            PathKind::Member => b"member",
            PathKind::External => b"external",
        })
        .part(path.dir.as_bytes());
    }
    hash.part(b"features");
    for feature in &script.features {
        hash.part(feature.as_bytes());
    }
    hash.part(b"host cfg");
    for atom in &consumer.cfg {
        hash.part(atom.name.as_bytes()).opt_part(atom.value.as_ref().map(|value| value.as_bytes()));
    }
    if let Some(meta) = graph.meta_of(script.package) {
        hash.part(b"package metadata");
        for (name, value) in meta.vars().pairs() {
            hash.part(name.as_bytes()).part(value.as_bytes());
        }
    }
    Some(hash.finish())
}

/// A distinct host run even if a checked crate's script has the same name and features.
pub(crate) fn dependency_name(source: ContentId) -> blaze_drive::Name {
    let subject = Hasher::new("blaze build-dependency script subject 3").id(&source).finish();
    blaze_drive::Name::new(blaze_drive::Kind::Script, subject)
}
