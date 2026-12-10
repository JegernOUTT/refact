use std::collections::HashMap;

#[derive(Clone, Debug, PartialEq)]
pub struct GraphNode {
    pub id: String,
    pub node_type: String,
    pub file_path: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GraphEdge {
    pub src: String,
    pub dst: String,
    pub edge_type: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CodeGraph {
    pub nodes: Vec<GraphNode>,
    pub edges: Vec<GraphEdge>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CallEntry {
    pub caller: String,
    pub callee: String,
    pub callee_file: String,
    pub caller_file: String,
    pub confidence: f64,
}

pub fn extract_call_graph(file_path: &str, graph: &CodeGraph) -> Vec<CallEntry> {
    let node_files = build_node_file_lookup(graph);
    let mut calls = Vec::new();
    let mut seen = HashMap::new();

    for node in graph
        .nodes
        .iter()
        .filter(|node| node.node_type == "symbol" && node.file_path == file_path)
    {
        for edge in graph
            .edges
            .iter()
            .filter(|edge| edge.edge_type == "calls" && edge.src == node.id)
        {
            let entry = CallEntry {
                caller: node.id.clone(),
                callee: edge.dst.clone(),
                callee_file: node_files.get(&edge.dst).cloned().unwrap_or_default(),
                caller_file: file_path.to_string(),
                confidence: 1.0,
            };
            push_unique_call(&mut calls, &mut seen, entry);
            if calls.len() >= 15 {
                return calls;
            }
        }

        for edge in graph
            .edges
            .iter()
            .filter(|edge| edge.edge_type == "calls" && edge.dst == node.id)
        {
            let entry = CallEntry {
                caller: edge.src.clone(),
                callee: node.id.clone(),
                callee_file: file_path.to_string(),
                caller_file: node_files.get(&edge.src).cloned().unwrap_or_default(),
                confidence: 1.0,
            };
            push_unique_call(&mut calls, &mut seen, entry);
            if calls.len() >= 15 {
                return calls;
            }
        }
    }

    calls
}

fn build_node_file_lookup(graph: &CodeGraph) -> HashMap<String, String> {
    let mut lookup = HashMap::new();

    for node in &graph.nodes {
        lookup
            .entry(node.id.clone())
            .or_insert(node.file_path.clone());
    }

    lookup
}

fn push_unique_call(calls: &mut Vec<CallEntry>, seen: &mut HashMap<String, ()>, entry: CallEntry) {
    let key = format!("{}->{}", entry.caller, entry.callee);
    if !seen.contains_key(&key) {
        seen.insert(key, ());
        calls.push(entry);
    }
}
