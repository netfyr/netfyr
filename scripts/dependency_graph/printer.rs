// cargo-modules uses display paths as DOT identifiers. Trait and inherent
// methods can share a path, so export the graph before that information is lost.
use crate::analyzer;
use crate::graph::{Edge, Graph, Node};
use petgraph::graph::NodeIndex;
use ra_ap_hir::{Crate, db::HirDatabase};
use ra_ap_ide::Edition;
use std::fmt::Write;

pub struct Printer<'a> {
    db: &'a dyn HirDatabase,
    edition: Edition,
}

impl<'a> Printer<'a> {
    pub fn new(
        _: &super::options::Options,
        _: Crate,
        db: &'a dyn HirDatabase,
        edition: Edition,
    ) -> Self {
        Self { db, edition }
    }

    pub fn fmt(
        &self,
        out: &mut dyn Write,
        graph: &Graph<Node, Edge>,
        _: NodeIndex,
    ) -> anyhow::Result<()> {
        let nodes: Vec<_> = graph
            .node_indices()
            .map(|id| {
                let node = &graph[id];
                let module = analyzer::module(node.hir, self.db)
                    .map(|m| analyzer::display_path(m.into(), self.db, self.edition))
                    .unwrap_or_else(|| "primitive".to_owned());
                json::object! {
                    id: id.index(),
                    label: node.display_path(self.db, self.edition),
                    module: module,
                }
            })
            .collect();
        let edges: Vec<_> = graph
            .edge_indices()
            .map(|id| {
                let (source, target) = graph.edge_endpoints(id).unwrap();
                json::object! {
                    source: source.index(),
                    target: target.index(),
                    kind: graph[id].display_name(),
                }
            })
            .collect();
        out.write_str(&json::object! { nodes: nodes, edges: edges }.dump())?;
        Ok(())
    }
}
