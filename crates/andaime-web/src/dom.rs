//! A small document tree, built by html5ever's parser (the same HTML5 parsing rules browsers
//! follow, so broken markup nests as a browser would nest it).
//!
//! Nodes live in one vector and refer to each other by index; nothing is ever freed before the
//! whole tree is. Every walk over it is iterative, so a deeply nested page cannot overflow the
//! stack.
//!
//! The HTML5 tree builder does work proportional to the nesting depth for each element (scope
//! checks walk the stack of open elements), so a page of a million nested `<div>`s would take
//! hours. The page is fed in chunks and the work is estimated as it goes (each node added costs
//! its depth); past [`MAX_WORK`] the rest of the page is not read and the tree says so.

use html5ever::interface::tree_builder::{ElementFlags, NodeOrText, QuirksMode, TreeSink};
use html5ever::interface::{ElemName, QualName};
use html5ever::tendril::{StrTendril, TendrilSink as _};
use html5ever::{Attribute, LocalName, Namespace, ParseOpts, parse_document};
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

/// The most work a parse may do: far above any real page (50 000 elements 400 deep).
pub(crate) const MAX_WORK: u64 = 20_000_000;
/// How much of the page is fed to the parser between two checks of the work done.
const CHUNK: usize = 4096;

/// A node's index in [`Dom::nodes`]. The document is 0.
pub(crate) type Id = usize;

/// What a node is.
#[derive(Debug)]
pub(crate) enum Data {
    Document,
    Element {
        name: QualName,
        attrs: Vec<(String, String)>,
        template: Option<Id>,
    },
    Text(String),
    /// A comment, doctype or processing instruction: never shown.
    Other,
}

#[derive(Debug)]
pub(crate) struct Node {
    parent: Option<Id>,
    children: Vec<Id>,
    data: Data,
    /// Its depth when it was put in the tree (not updated if it moves): for the work estimate.
    depth: u32,
}

impl Node {
    fn new(data: Data) -> Self {
        Self { parent: None, children: Vec::new(), data, depth: 0 }
    }
}

/// A parsed page.
#[derive(Debug)]
pub(crate) struct Dom {
    nodes: Vec<Node>,
    /// The page was too deeply nested to read whole: only its start is in the tree.
    pub(crate) partial: bool,
}

impl Dom {
    /// Parses `html` as a whole document, or as much of it as [`MAX_WORK`] allows.
    pub(crate) fn parse(html: &str) -> Self {
        let work = Rc::new(Cell::new(0));
        let sink = Sink { nodes: RefCell::new(vec![Node::new(Data::Document)]), work: Rc::clone(&work) };
        let mut parser = parse_document(sink, ParseOpts::default());
        let mut rest = html;
        let mut partial = false;
        while !rest.is_empty() {
            if work.get() > MAX_WORK {
                partial = true;
                break;
            }
            let mut at = rest.len().min(CHUNK);
            while !rest.is_char_boundary(at) {
                at += 1;
            }
            let (chunk, tail) = rest.split_at_checked(at).unwrap_or((rest, ""));
            parser.process(StrTendril::from_slice(chunk));
            rest = tail;
        }
        let mut dom = parser.finish();
        dom.partial = partial;
        dom
    }

    pub(crate) const ROOT: Id = 0;

    pub(crate) fn data(&self, id: Id) -> Option<&Data> {
        self.nodes.get(id).map(|n| &n.data)
    }

    pub(crate) fn children(&self, id: Id) -> &[Id] {
        self.nodes.get(id).map_or(&[], |n| n.children.as_slice())
    }

    /// The local name of an element, lowercase (`div`, `svg`); `None` for any other node.
    pub(crate) fn tag(&self, id: Id) -> Option<&str> {
        match self.data(id)? {
            Data::Element { name, .. } => Some(&name.local),
            _ => None,
        }
    }

    /// An attribute's value.
    pub(crate) fn attr(&self, id: Id, name: &str) -> Option<&str> {
        match self.data(id)? {
            Data::Element { attrs, .. } => attrs.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str()),
            _ => None,
        }
    }

    /// Whether the element's `class` holds `class`.
    pub(crate) fn has_class(&self, id: Id, class: &str) -> bool {
        self.attr(id, "class").is_some_and(|c| c.split_ascii_whitespace().any(|c| c == class))
    }

    /// Every node below `id` (not `id` itself), in document order.
    pub(crate) fn descendants(&self, id: Id) -> Vec<Id> {
        let mut out = Vec::new();
        let mut stack: Vec<Id> = self.children(id).iter().rev().copied().collect();
        while let Some(next) = stack.pop() {
            out.push(next);
            stack.extend(self.children(next).iter().rev().copied());
        }
        out
    }

    /// The first element below `id` (or `id` itself) for which `pick` holds.
    pub(crate) fn find(&self, id: Id, pick: impl Fn(&Self, Id) -> bool) -> Option<Id> {
        if self.tag(id).is_some() && pick(self, id) {
            return Some(id);
        }
        self.descendants(id).into_iter().find(|&n| self.tag(n).is_some() && pick(self, n))
    }

    /// Every element below `id` for which `pick` holds, in document order.
    pub(crate) fn find_all(&self, id: Id, pick: impl Fn(&Self, Id) -> bool) -> Vec<Id> {
        self.descendants(id).into_iter().filter(|&n| self.tag(n).is_some() && pick(self, n)).collect()
    }

    /// All the text below `id`, as it stands in the source (scripts and styles left out).
    pub(crate) fn text(&self, id: Id) -> String {
        let mut out = String::new();
        let mut stack = vec![id];
        while let Some(next) = stack.pop() {
            match self.data(next) {
                Some(Data::Text(t)) => out.push_str(t),
                Some(Data::Element { .. }) if matches!(self.tag(next), Some("script" | "style" | "template")) => {}
                _ => stack.extend(self.children(next).iter().rev().copied()),
            }
        }
        out
    }
}

/// An element name, owned: html5ever asks for names while it changes the tree, so a borrow of
/// the tree cannot be handed out.
#[derive(Debug)]
pub(crate) struct Name(QualName);

impl ElemName for Name {
    fn ns(&self) -> &Namespace {
        &self.0.ns
    }

    fn local_name(&self) -> &LocalName {
        &self.0.local
    }
}

/// Builds a [`Dom`] as the parser asks.
struct Sink {
    nodes: RefCell<Vec<Node>>,
    /// The work estimate: the depths of the nodes put in the tree, summed.
    work: Rc<Cell<u64>>,
}

impl Sink {
    fn add(&self, data: Data) -> Id {
        let mut nodes = self.nodes.borrow_mut();
        nodes.push(Node::new(data));
        nodes.len() - 1
    }

    /// Takes `id` out of its parent's children.
    fn detach(nodes: &mut [Node], id: Id) {
        let Some(parent) = nodes.get_mut(id).and_then(|n| n.parent.take()) else { return };
        if let Some(p) = nodes.get_mut(parent) {
            p.children.retain(|&c| c != id);
        }
    }
}

impl TreeSink for Sink {
    type Handle = Id;
    type Output = Dom;
    type ElemName<'a> = Name;

    fn finish(self) -> Dom {
        Dom { nodes: self.nodes.into_inner(), partial: false }
    }

    fn parse_error(&self, _msg: Cow<'static, str>) {}

    fn get_document(&self) -> Id {
        Dom::ROOT
    }

    fn elem_name<'a>(&'a self, target: &'a Id) -> Name {
        match self.nodes.borrow().get(*target).map(|n| &n.data) {
            Some(Data::Element { name, .. }) => Name(name.clone()),
            _ => Name(QualName::new(None, Namespace::from(""), LocalName::from(""))),
        }
    }

    fn create_element(&self, name: QualName, attrs: Vec<Attribute>, flags: ElementFlags) -> Id {
        let template = flags.template.then(|| self.add(Data::Document));
        let attrs = attrs.into_iter().map(|a| (a.name.local.to_string(), a.value.to_string())).collect();
        self.add(Data::Element { name, attrs, template })
    }

    fn create_comment(&self, _text: StrTendril) -> Id {
        self.add(Data::Other)
    }

    fn create_pi(&self, _target: StrTendril, _data: StrTendril) -> Id {
        self.add(Data::Other)
    }

    fn append(&self, parent: &Id, child: NodeOrText<Id>) {
        self.put(*parent, child, None);
    }

    fn append_based_on_parent_node(&self, element: &Id, prev_element: &Id, child: NodeOrText<Id>) {
        let has_parent = self.nodes.borrow().get(*element).is_some_and(|n| n.parent.is_some());
        if has_parent {
            self.append_before_sibling(element, child);
        } else {
            self.append(prev_element, child);
        }
    }

    fn append_doctype_to_document(&self, _name: StrTendril, _public_id: StrTendril, _system_id: StrTendril) {
        let id = self.add(Data::Other);
        self.put(Dom::ROOT, NodeOrText::AppendNode(id), None);
    }

    fn get_template_contents(&self, target: &Id) -> Id {
        match self.nodes.borrow().get(*target).map(|n| &n.data) {
            Some(Data::Element { template: Some(contents), .. }) => *contents,
            _ => *target,
        }
    }

    fn same_node(&self, x: &Id, y: &Id) -> bool {
        x == y
    }

    fn set_quirks_mode(&self, _mode: QuirksMode) {}

    fn append_before_sibling(&self, sibling: &Id, new_node: NodeOrText<Id>) {
        let place = {
            let nodes = self.nodes.borrow();
            nodes.get(*sibling).and_then(|s| s.parent).and_then(|parent| {
                let at = nodes.get(parent)?.children.iter().position(|c| c == sibling)?;
                Some((parent, at))
            })
        };
        if let Some((parent, at)) = place {
            // A node moved from before the sibling in the same parent shifts it by one.
            if let NodeOrText::AppendNode(node) = &new_node {
                let nodes = self.nodes.borrow();
                let earlier = nodes.get(*node).is_some_and(|n| n.parent == Some(parent))
                    && nodes
                        .get(parent)
                        .and_then(|p| p.children.iter().position(|c| c == node))
                        .is_some_and(|i| i < at);
                drop(nodes);
                if earlier {
                    self.put(parent, new_node, Some(at - 1));
                    return;
                }
            }
            self.put(parent, new_node, Some(at));
        }
    }

    fn add_attrs_if_missing(&self, target: &Id, attrs: Vec<Attribute>) {
        let mut nodes = self.nodes.borrow_mut();
        if let Some(Node { data: Data::Element { attrs: existing, .. }, .. }) = nodes.get_mut(*target) {
            for a in attrs {
                let name = a.name.local.to_string();
                if !existing.iter().any(|(n, _)| *n == name) {
                    existing.push((name, a.value.to_string()));
                }
            }
        }
    }

    fn remove_from_parent(&self, target: &Id) {
        Self::detach(&mut self.nodes.borrow_mut(), *target);
    }

    fn reparent_children(&self, node: &Id, new_parent: &Id) {
        let mut nodes = self.nodes.borrow_mut();
        let moved = nodes.get_mut(*node).map(|n| std::mem::take(&mut n.children)).unwrap_or_default();
        for child in &moved {
            if let Some(c) = nodes.get_mut(*child) {
                c.parent = Some(*new_parent);
            }
        }
        if let Some(p) = nodes.get_mut(*new_parent) {
            p.children.extend(moved);
        }
    }
}

impl Sink {
    /// Puts `child` under `parent` at `at` (or last): text joins the text before it, a node
    /// leaves its old place first.
    fn put(&self, parent: Id, child: NodeOrText<Id>, at: Option<usize>) {
        let mut nodes = self.nodes.borrow_mut();
        let child = match child {
            NodeOrText::AppendNode(node) => node,
            NodeOrText::AppendText(text) => {
                let before = nodes.get(parent).and_then(|p| match at {
                    Some(0) => None,
                    Some(i) => p.children.get(i - 1).copied(),
                    None => p.children.last().copied(),
                });
                if let Some(Node { data: Data::Text(t), .. }) = before.and_then(|b| nodes.get_mut(b)) {
                    t.push_str(&text);
                    return;
                }
                nodes.push(Node::new(Data::Text(text.to_string())));
                nodes.len() - 1
            }
        };
        Self::detach(&mut nodes, child);
        let Some(p) = nodes.get_mut(parent) else { return };
        match at {
            Some(i) if i <= p.children.len() => p.children.insert(i, child),
            _ => p.children.push(child),
        }
        let depth = p.depth.saturating_add(1);
        self.work.set(self.work.get().saturating_add(u64::from(depth)));
        if let Some(c) = nodes.get_mut(child) {
            c.parent = Some(parent);
            c.depth = depth;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broken_markup_nests_as_in_a_browser() {
        let dom = Dom::parse("<p>one<p>two<table><tr><td>cell</table><b>bold<i>both</b>italic</i>");
        let ps = dom.find_all(Dom::ROOT, |d, n| d.tag(n) == Some("p"));
        assert_eq!(ps.len(), 2);
        assert_eq!(dom.text(ps[0]), "one");
        assert!(dom.text(Dom::ROOT).contains("cell"));
        assert!(dom.text(Dom::ROOT).contains("bolditalic") || dom.text(Dom::ROOT).contains("bothitalic"));
    }

    #[test]
    fn foster_parented_text_lands_before_the_table() {
        // Text inside a table but outside a cell is moved before the table.
        let dom = Dom::parse("<div><table>stray<tr><td>x</td></tr></table></div>");
        let div = dom.find(Dom::ROOT, |d, n| d.tag(n) == Some("div")).unwrap();
        assert_eq!(dom.text(div), "strayx");
    }

    #[test]
    fn attributes_classes_and_scripts() {
        let dom = Dom::parse(r#"<a class="x result__a" href="/a">A</a><script>var x = "<b>";</script>"#);
        let a = dom.find(Dom::ROOT, |d, n| d.has_class(n, "result__a")).unwrap();
        assert_eq!(dom.attr(a, "href"), Some("/a"));
        assert_eq!(dom.text(Dom::ROOT), "A");
    }

    #[test]
    fn a_deep_tree_is_read_in_part_without_overflowing_the_stack_or_taking_hours() {
        let html = "<div>a".repeat(3000) + "deep";
        let dom = Dom::parse(&html);
        assert!(!dom.partial);
        assert!(dom.text(Dom::ROOT).ends_with("deep"));
        let html = "<div>".repeat(500_000) + "deep";
        let dom = Dom::parse(&html);
        assert!(dom.partial);
        assert!(!dom.text(Dom::ROOT).ends_with("deep"));
        let depth = std::iter::successors(dom.find(Dom::ROOT, |d, n| d.tag(n) == Some("body")), |&n| {
            dom.children(n).first().copied()
        })
        .count();
        assert!(depth > 5000, "{depth}");
    }
}
