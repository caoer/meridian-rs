//! Lazy Starlark views over `@2` [`DocFacts`] and [`NodeFact`] values.
//!
//! Large records can hold tens of thousands of AST nodes (for example, dense
//! inline-code spans). Materializing every `before` and `after` node eagerly as
//! a Starlark struct before the rule's first instruction runs exhausts the
//! default 64 MiB eval heap even for a no-op rule (`if ctx.op != "create": return`).
//!
//! [`LazyDocFacts`] materializes `frontmatter`, `nodes`, and `edges` on first
//! attribute read and caches each materialized value on the Starlark heap. Each
//! element of `nodes` is a compact [`LazyNode`] backed by the shared
//! `Arc<[NodeFact]>` (O(1) clone, zero per-node string copies) that shares
//! heading-segment and node-kind Starlark strings through one per-evaluation
//! [`SegTable`] and allocates `text`, `span`, `node_rev`, and its own mutable
//! `hpath` list only when that attribute is read.

// `#[derive(ProvidesStaticType, StarlarkPagablePanic)]` expands to qualified paths.
#![allow(unused_qualifications)]

use std::cell::{Cell, OnceCell, RefCell};
use std::fmt::{self, Display};
use std::sync::Arc;

use allocative::Allocative;
use starlark::collections::SmallMap;
use starlark::values::dict::AllocDict;
use starlark::values::structs::AllocStruct;
use starlark::values::{
    Heap, NoSerialize, ProvidesStaticType, StarlarkPagablePanic, StarlarkValue, Trace, Value,
    ValueLike, ValueTyped, starlark_value,
};

use crate::change::{DocFacts, Edge, NodeFact};
use crate::check_eval::opt_str;

/// Per-evaluation interning table for shared heading-path segments and static
/// node-kind names, hosted on the Starlark temp heap so every lazy view can
/// reference it as a compact `ValueTyped`.
#[derive(
    Debug, Default, ProvidesStaticType, NoSerialize, StarlarkPagablePanic, Trace, Allocative,
)]
pub(crate) struct SegTable<'v> {
    inner: RefCell<SegTableInner<'v>>,
}

#[derive(Debug, Default, Trace, Allocative)]
struct SegTableInner<'v> {
    segs: SmallMap<usize, Value<'v>>,
    kinds: SmallMap<String, Value<'v>>,
}

impl Display for SegTable<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("seg_table")
    }
}

#[starlark_value(type = "seg_table")]
impl<'v> StarlarkValue<'v> for SegTable<'v> {}

impl<'v> SegTable<'v> {
    /// Allocate one shared interning table on `heap`.
    pub(crate) fn alloc(heap: Heap<'v>) -> ValueTyped<'v, Self> {
        let v = heap.alloc_complex_no_freeze(Self::default());
        ValueTyped::new(v).expect("SegTable allocates as SegTable")
    }

    /// Return the shared Starlark string for one `Arc<str>` heading segment.
    fn segment(&self, heap: Heap<'v>, seg: &Arc<str>) -> Value<'v> {
        let key = Arc::as_ptr(seg).cast::<u8>().addr();
        let mut inner = self.inner.borrow_mut();
        if let Some(&v) = inner.segs.get(&key) {
            return v;
        }
        let v = heap.alloc(&**seg);
        inner.segs.insert(key, v);
        v
    }

    /// Allocate a fresh mutable Starlark list holding the shared segment
    /// strings for `chain` (`[]` when `None`).
    pub(crate) fn list(&self, heap: Heap<'v>, chain: Option<&[Arc<str>]>) -> Value<'v> {
        let segs: Vec<Value<'v>> = chain
            .unwrap_or_default()
            .iter()
            .map(|seg| self.segment(heap, seg))
            .collect();
        heap.alloc(segs)
    }

    /// Return the shared Starlark string for one static node kind name.
    fn kind_str(&self, heap: Heap<'v>, kind: &'static str) -> Value<'v> {
        let mut inner = self.inner.borrow_mut();
        if let Some(&v) = inner.kinds.get(kind) {
            return v;
        }
        let v = heap.alloc(kind);
        inner.kinds.insert(kind.to_owned(), v);
        v
    }
}

/// Lazy Starlark view over [`DocFacts`]: `{path, nodes, frontmatter, edges}`.
#[derive(Debug, ProvidesStaticType, NoSerialize, StarlarkPagablePanic, Trace, Allocative)]
struct LazyDocFacts<'v> {
    path: Value<'v>,
    #[allocative(skip)]
    #[trace(unsafe_ignore)]
    frontmatter_src: Vec<(String, String)>,
    frontmatter_cache: OnceCell<Value<'v>>,
    #[allocative(skip)]
    #[trace(unsafe_ignore)]
    nodes_src: Arc<[NodeFact]>,
    nodes_cache: OnceCell<Value<'v>>,
    #[allocative(skip)]
    #[trace(unsafe_ignore)]
    edges_src: Vec<Edge>,
    edges_cache: OnceCell<Value<'v>>,
    segs: ValueTyped<'v, SegTable<'v>>,
}

impl Display for LazyDocFacts<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "doc_facts(path={:?})",
            self.path.unpack_str().unwrap_or_default()
        )
    }
}

impl<'v> LazyDocFacts<'v> {
    fn frontmatter_val(&self, heap: Heap<'v>) -> Value<'v> {
        *self.frontmatter_cache.get_or_init(|| {
            heap.alloc(AllocDict(
                self.frontmatter_src
                    .iter()
                    .map(|(k, v)| (heap.alloc(k.as_str()), heap.alloc(v.as_str()))),
            ))
        })
    }

    fn nodes_val(&self, heap: Heap<'v>) -> Value<'v> {
        *self.nodes_cache.get_or_init(|| {
            let nodes: Vec<Value<'v>> = (0..self.nodes_src.len())
                .map(|index| {
                    heap.alloc_complex_no_freeze(LazyNode {
                        nodes: Arc::clone(&self.nodes_src),
                        index,
                        segs: self.segs,
                        hpath: Cell::new(None),
                    })
                })
                .collect();
            heap.alloc(nodes)
        })
    }

    fn edges_val(&self, heap: Heap<'v>) -> Value<'v> {
        *self.edges_cache.get_or_init(|| {
            let edges: Vec<Value<'v>> = self
                .edges_src
                .iter()
                .map(|e| alloc_edge(heap, self.segs, e))
                .collect();
            heap.alloc(edges)
        })
    }
}

#[starlark_value(type = "doc_facts")]
impl<'v> StarlarkValue<'v> for LazyDocFacts<'v> {
    fn get_attr(&self, attribute: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        match attribute {
            "path" => Some(self.path),
            "frontmatter" => Some(self.frontmatter_val(heap)),
            "nodes" => Some(self.nodes_val(heap)),
            "edges" => Some(self.edges_val(heap)),
            _ => None,
        }
    }

    fn has_attr(&self, attribute: &str, _heap: Heap<'v>) -> bool {
        matches!(attribute, "path" | "frontmatter" | "nodes" | "edges")
    }

    fn dir_attr(&self) -> Vec<String> {
        vec![
            "edges".to_owned(),
            "frontmatter".to_owned(),
            "nodes".to_owned(),
            "path".to_owned(),
        ]
    }

    fn equals(&self, other: Value<'v>) -> starlark::Result<bool> {
        let Some(other) = other.downcast_ref::<Self>() else {
            return Ok(false);
        };
        if !self.path.equals(other.path)? {
            return Ok(false);
        }
        let fm_eq = match (self.frontmatter_cache.get(), other.frontmatter_cache.get()) {
            (Some(a), Some(b)) => a.equals(*b)?,
            (Some(a), None) => dict_eq_pairs(*a, &other.frontmatter_src),
            (None, Some(b)) => dict_eq_pairs(*b, &self.frontmatter_src),
            (None, None) => pairs_eq_pairs(&self.frontmatter_src, &other.frontmatter_src),
        };
        if !fm_eq {
            return Ok(false);
        }
        let nodes_eq = match (self.nodes_cache.get(), other.nodes_cache.get()) {
            (Some(a), Some(b)) => a.equals(*b)?,
            (Some(a), None) => list_eq_nodes(*a, &other.nodes_src),
            (None, Some(b)) => list_eq_nodes(*b, &self.nodes_src),
            (None, None) => nodes_rust_eq(&self.nodes_src, &other.nodes_src),
        };
        if !nodes_eq {
            return Ok(false);
        }
        let edges_eq = match (self.edges_cache.get(), other.edges_cache.get()) {
            (Some(a), Some(b)) => a.equals(*b)?,
            (Some(a), None) => list_eq_edges(*a, &other.edges_src),
            (None, Some(b)) => list_eq_edges(*b, &self.edges_src),
            (None, None) => edges_rust_eq(&self.edges_src, &other.edges_src),
        };
        Ok(edges_eq)
    }
}

/// Compact lazy Starlark view over one [`NodeFact`] inside `Arc<[NodeFact]>`.
#[derive(Debug, ProvidesStaticType, NoSerialize, StarlarkPagablePanic, Trace, Allocative)]
struct LazyNode<'v> {
    #[allocative(skip)]
    #[trace(unsafe_ignore)]
    nodes: Arc<[NodeFact]>,
    index: usize,
    segs: ValueTyped<'v, SegTable<'v>>,
    #[allocative(skip)]
    hpath: Cell<Option<Value<'v>>>,
}

impl<'v> LazyNode<'v> {
    fn fact(&self) -> &NodeFact {
        &self.nodes[self.index]
    }

    fn hpath_val(&self, heap: Heap<'v>) -> Value<'v> {
        if let Some(v) = self.hpath.get() {
            return v;
        }
        let v = self.segs.as_ref().list(heap, self.fact().hpath.as_deref());
        self.hpath.set(Some(v));
        v
    }
}

impl Display for LazyNode<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let n = self.fact();
        write!(
            f,
            "node(kind={:?}, level={}, span=({}, {}))",
            n.kind, n.level, n.span.0, n.span.1
        )
    }
}

#[starlark_value(type = "node_fact")]
impl<'v> StarlarkValue<'v> for LazyNode<'v> {
    fn get_attr(&self, attribute: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        let n = self.fact();
        match attribute {
            "kind" => Some(self.segs.as_ref().kind_str(heap, n.kind)),
            "level" => Some(heap.alloc(n.level)),
            "text" => Some(heap.alloc(n.text.as_str())),
            "span" => Some(heap.alloc((n.span.0, n.span.1))),
            "node_rev" => Some(heap.alloc(n.node_rev.as_str())),
            "hpath" => Some(self.hpath_val(heap)),
            _ => None,
        }
    }

    fn has_attr(&self, attribute: &str, _heap: Heap<'v>) -> bool {
        matches!(
            attribute,
            "kind" | "level" | "text" | "span" | "node_rev" | "hpath"
        )
    }

    fn dir_attr(&self) -> Vec<String> {
        vec![
            "hpath".to_owned(),
            "kind".to_owned(),
            "level".to_owned(),
            "node_rev".to_owned(),
            "span".to_owned(),
            "text".to_owned(),
        ]
    }

    fn equals(&self, other: Value<'v>) -> starlark::Result<bool> {
        let Some(other) = other.downcast_ref::<Self>() else {
            return Ok(false);
        };
        let (a, b) = (self.fact(), other.fact());
        if a.kind != b.kind
            || a.level != b.level
            || a.text != b.text
            || a.span != b.span
            || a.node_rev != b.node_rev
        {
            return Ok(false);
        }
        match (self.hpath.get(), other.hpath.get()) {
            (Some(ha), Some(hb)) => ha.equals(hb),
            (Some(ha), None) => Ok(list_eq_hpath(ha, b.hpath.as_deref())),
            (None, Some(hb)) => Ok(list_eq_hpath(hb, a.hpath.as_deref())),
            (None, None) => Ok(
                a.hpath.as_deref().unwrap_or_default() == b.hpath.as_deref().unwrap_or_default()
            ),
        }
    }
}

fn pairs_map(pairs: &[(String, String)]) -> std::collections::HashMap<&str, &str> {
    let mut map = std::collections::HashMap::with_capacity(pairs.len());
    for (k, v) in pairs {
        map.insert(k.as_str(), v.as_str());
    }
    map
}

fn pairs_eq_pairs(a: &[(String, String)], b: &[(String, String)]) -> bool {
    a == b || pairs_map(a) == pairs_map(b)
}

fn node_fact_eq(a: &NodeFact, b: &NodeFact) -> bool {
    a.kind == b.kind
        && a.level == b.level
        && a.text == b.text
        && a.span == b.span
        && a.node_rev == b.node_rev
        && a.hpath.as_deref().unwrap_or_default() == b.hpath.as_deref().unwrap_or_default()
}

fn nodes_rust_eq(a: &[NodeFact], b: &[NodeFact]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| node_fact_eq(x, y))
}

fn docfacts_rust_eq(a: &DocFacts, b: &DocFacts) -> bool {
    a.path == b.path
        && pairs_eq_pairs(&a.frontmatter, &b.frontmatter)
        && nodes_rust_eq(&a.nodes, &b.nodes)
        && edges_rust_eq(&a.edges, &b.edges)
}

fn edges_rust_eq(a: &[Edge], b: &[Edge]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(x, y)| {
            x.reference == y.reference
                && x.pinned_rev == y.pinned_rev
                && x.current_rev == y.current_rev
                && x.claim == y.claim
                && x.drifted == y.drifted
                && match (&x.target_facts, &y.target_facts) {
                    (Some(tx), Some(ty)) => docfacts_rust_eq(tx, ty),
                    (None, None) => true,
                    _ => false,
                }
        })
}

fn dict_eq_pairs(dict_val: Value<'_>, pairs: &[(String, String)]) -> bool {
    let Some(dict) = starlark::values::dict::DictRef::from_value(dict_val) else {
        return false;
    };
    // Match Starlark dict equality: duplicate source keys overwrite earlier entries.
    let mut expected = std::collections::HashMap::with_capacity(pairs.len());
    for (k, v) in pairs {
        expected.insert(k.as_str(), v.as_str());
    }
    dict.len() == expected.len()
        && dict.iter().all(|(k, v)| {
            k.unpack_str()
                .and_then(|ks| expected.get(ks).map(|&ev| v.unpack_str() == Some(ev)))
                .unwrap_or(false)
        })
}

fn list_eq_nodes(list_val: Value<'_>, expected: &[NodeFact]) -> bool {
    let Some(list) = starlark::values::list::ListRef::from_value(list_val) else {
        return false;
    };
    list.len() == expected.len()
        && list.iter().zip(expected).all(|(v, b)| {
            let Some(a_node) = v.downcast_ref::<LazyNode<'_>>() else {
                return false;
            };
            let a = a_node.fact();
            if a.kind != b.kind
                || a.level != b.level
                || a.text != b.text
                || a.span != b.span
                || a.node_rev != b.node_rev
            {
                return false;
            }
            match a_node.hpath.get() {
                Some(ha) => list_eq_hpath(ha, b.hpath.as_deref()),
                None => {
                    a.hpath.as_deref().unwrap_or_default() == b.hpath.as_deref().unwrap_or_default()
                }
            }
        })
}

fn list_eq_edges(list_val: Value<'_>, expected: &[Edge]) -> bool {
    let Some(list) = starlark::values::list::ListRef::from_value(list_val) else {
        return false;
    };
    if list.len() != expected.len() {
        return false;
    }
    list.iter().zip(expected).all(|(v, e)| {
        let Some(s) = starlark::values::structs::StructRef::from_value(v) else {
            return false;
        };
        if s.iter().count() != 6 {
            return false;
        }
        let field = |name: &str| s.iter().find(|(k, _)| k.as_str() == name).map(|(_, v)| v);
        let opt_eq = |val: Option<Value<'_>>, exp: Option<&str>| match (val, exp) {
            (Some(v), Some(es)) => v.unpack_str() == Some(es),
            (Some(v), None) => v.is_none(),
            _ => false,
        };
        field("reference").and_then(Value::unpack_str) == Some(e.reference.as_str())
            && field("pinned_rev").and_then(Value::unpack_str) == Some(e.pinned_rev.as_str())
            && opt_eq(field("current_rev"), e.current_rev.as_deref())
            && opt_eq(field("claim"), e.claim.as_deref())
            && field("drifted").and_then(Value::unpack_bool) == Some(e.drifted)
            && match (field("target_facts"), &e.target_facts) {
                (Some(tv), Some(tf)) => tv
                    .downcast_ref::<LazyDocFacts<'_>>()
                    .is_some_and(|lf| docfacts_eq_rust(lf, tf)),
                (Some(tv), None) => tv.is_none(),
                _ => false,
            }
    })
}

fn docfacts_eq_rust(lf: &LazyDocFacts<'_>, rf: &DocFacts) -> bool {
    if lf.path.unpack_str() != Some(rf.path.as_str()) {
        return false;
    }
    let fm_eq = match lf.frontmatter_cache.get() {
        Some(a) => dict_eq_pairs(*a, &rf.frontmatter),
        None => pairs_eq_pairs(&lf.frontmatter_src, &rf.frontmatter),
    };
    if !fm_eq {
        return false;
    }
    let nodes_eq = match lf.nodes_cache.get() {
        Some(a) => list_eq_nodes(*a, &rf.nodes),
        None => nodes_rust_eq(&lf.nodes_src, &rf.nodes),
    };
    if !nodes_eq {
        return false;
    }
    match lf.edges_cache.get() {
        Some(a) => list_eq_edges(*a, &rf.edges),
        None => edges_rust_eq(&lf.edges_src, &rf.edges),
    }
}

fn list_eq_hpath(list_val: Value<'_>, hpath: Option<&[Arc<str>]>) -> bool {
    let Some(list) = starlark::values::list::ListRef::from_value(list_val) else {
        return false;
    };
    let expected = hpath.unwrap_or_default();
    list.len() == expected.len()
        && list
            .iter()
            .zip(expected)
            .all(|(v, s)| v.unpack_str() == Some(&**s))
}

/// Allocate one lazy `DocFacts` view: `{path, nodes, frontmatter, edges}`.
pub(crate) fn alloc_docfacts<'v>(
    heap: Heap<'v>,
    segs: ValueTyped<'v, SegTable<'v>>,
    facts: &DocFacts,
) -> Value<'v> {
    heap.alloc_complex_no_freeze(LazyDocFacts {
        path: heap.alloc(facts.path.as_str()),
        frontmatter_src: facts.frontmatter.clone(),
        frontmatter_cache: OnceCell::new(),
        nodes_src: Arc::clone(&facts.nodes),
        nodes_cache: OnceCell::new(),
        edges_src: facts.edges.clone(),
        edges_cache: OnceCell::new(),
        segs,
    })
}

/// Allocate one edge `{reference, pinned_rev, current_rev, claim, drifted,
/// target_facts}`. A fresh edge carries its one hop of lazy `target_facts`; a
/// drifted or unresolved edge fails closed (`target_facts = None`).
fn alloc_edge<'v>(heap: Heap<'v>, segs: ValueTyped<'v, SegTable<'v>>, edge: &Edge) -> Value<'v> {
    let target_facts = match &edge.target_facts {
        Some(facts) => alloc_docfacts(heap, segs, facts),
        None => Value::new_none(),
    };
    heap.alloc(AllocStruct([
        ("reference", heap.alloc(edge.reference.as_str())),
        ("pinned_rev", heap.alloc(edge.pinned_rev.as_str())),
        ("current_rev", opt_str(heap, edge.current_rev.as_deref())),
        ("claim", opt_str(heap, edge.claim.as_deref())),
        ("drifted", heap.alloc(edge.drifted)),
        ("target_facts", target_facts),
    ]))
}
