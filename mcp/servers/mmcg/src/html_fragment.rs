//! Minimal html5ever sink that records top-level comments of a body-context
//! fragment. A workflow marker is live only when it is one of those comments.

use html5ever::interface::{ElemName, ElementFlags, NodeOrText, QuirksMode, TreeSink};
use html5ever::parse_fragment;
use html5ever::tendril::{StrTendril, TendrilSink};
use html5ever::{local_name, ns, Attribute, QualName};
use std::borrow::Cow;
use std::cell::{Cell, Ref, RefCell};

enum NodeKind {
    Document,
    Fragment,
    Element {
        name: QualName,
        mathml_annotation_xml_integration_point: bool,
        template_contents: Option<usize>,
    },
    Comment(String),
    Other,
}

struct Node {
    kind: NodeKind,
    parent: Option<usize>,
    children: Vec<usize>,
}

/// Records comments appended to the single fragment root under the document.
/// Any other document shape is rejected so this does not depend on the root
/// element having a particular name or tree layout.
struct TopLevelCommentSink {
    nodes: RefCell<Vec<Node>>,
    document: usize,
    failed: Cell<bool>,
}

impl TopLevelCommentSink {
    fn new() -> Self {
        Self {
            nodes: RefCell::new(vec![Node {
                kind: NodeKind::Document,
                parent: None,
                children: Vec::new(),
            }]),
            document: 0,
            failed: Cell::new(false),
        }
    }

    fn fail(&self) {
        self.failed.set(true);
    }

    fn alloc(&self, kind: NodeKind) -> usize {
        let mut nodes = self.nodes.borrow_mut();
        let id = nodes.len();
        nodes.push(Node {
            kind,
            parent: None,
            children: Vec::new(),
        });
        id
    }

    fn detach(&self, id: usize) {
        let mut nodes = self.nodes.borrow_mut();
        if let Some(parent) = nodes[id].parent.take() {
            nodes[parent].children.retain(|&child| child != id);
        }
    }

    fn append_node(&self, parent: usize, child: usize) {
        self.detach(child);
        let mut nodes = self.nodes.borrow_mut();
        nodes[child].parent = Some(parent);
        nodes[parent].children.push(child);
    }

    fn append_child(&self, parent: usize, child: NodeOrText<usize>) {
        if let NodeOrText::AppendNode(id) = child {
            self.append_node(parent, id);
        }
    }

    fn top_level_comments(self) -> Option<Vec<String>> {
        if self.failed.get() {
            return None;
        }
        let nodes = self.nodes.borrow();
        let root_children = &nodes[self.document].children;
        // A body-context fragment has exactly one element under the document.
        // That element is the parser's fragment root. Do not look it up by name.
        if root_children.len() != 1 {
            return None;
        }
        let root = root_children[0];
        if !matches!(nodes[root].kind, NodeKind::Element { .. }) {
            return None;
        }
        Some(
            nodes[root]
                .children
                .iter()
                .filter_map(|&id| match &nodes[id].kind {
                    NodeKind::Comment(data) => Some(data.clone()),
                    _ => None,
                })
                .collect(),
        )
    }
}

#[derive(Debug)]
struct BorrowedName<'a>(Ref<'a, QualName>);

impl ElemName for BorrowedName<'_> {
    fn ns(&self) -> &html5ever::Namespace {
        &self.0.ns
    }

    fn local_name(&self) -> &html5ever::LocalName {
        &self.0.local
    }
}

impl TreeSink for TopLevelCommentSink {
    type Handle = usize;
    type Output = Self;
    type ElemName<'a> = BorrowedName<'a>;

    fn finish(self) -> Self {
        self
    }

    fn parse_error(&self, _msg: Cow<'static, str>) {}

    fn get_document(&self) -> usize {
        self.document
    }

    fn elem_name<'a>(&'a self, target: &'a usize) -> BorrowedName<'a> {
        BorrowedName(Ref::map(self.nodes.borrow(), |nodes| {
            match &nodes[*target].kind {
                NodeKind::Element { name, .. } => name,
                _ => panic!("elem_name called on a non-element"),
            }
        }))
    }

    fn create_element(&self, name: QualName, _attrs: Vec<Attribute>, flags: ElementFlags) -> usize {
        let template_contents = if flags.template {
            Some(self.alloc(NodeKind::Fragment))
        } else {
            None
        };
        self.alloc(NodeKind::Element {
            name,
            mathml_annotation_xml_integration_point: flags.mathml_annotation_xml_integration_point,
            template_contents,
        })
    }

    fn create_comment(&self, text: StrTendril) -> usize {
        self.alloc(NodeKind::Comment(text.to_string()))
    }

    fn create_pi(&self, _target: StrTendril, _data: StrTendril) -> usize {
        self.alloc(NodeKind::Other)
    }

    fn append(&self, parent: &usize, child: NodeOrText<usize>) {
        self.append_child(*parent, child);
    }

    fn append_based_on_parent_node(
        &self,
        element: &usize,
        prev_element: &usize,
        child: NodeOrText<usize>,
    ) {
        if self.nodes.borrow()[*element].parent.is_some() {
            self.append_before_sibling(element, child);
        } else {
            self.append(prev_element, child);
        }
    }

    fn append_doctype_to_document(
        &self,
        _name: StrTendril,
        _public_id: StrTendril,
        _system_id: StrTendril,
    ) {
        // A doctype is unexpected in a body-context fragment. Record it so the
        // finished tree fails closed instead of being walked as a fragment root.
        let id = self.alloc(NodeKind::Other);
        self.append_node(self.document, id);
    }

    fn get_template_contents(&self, target: &usize) -> usize {
        match &self.nodes.borrow()[*target].kind {
            NodeKind::Element {
                template_contents: Some(contents),
                ..
            } => *contents,
            _ => {
                self.fail();
                self.document
            }
        }
    }

    fn same_node(&self, x: &usize, y: &usize) -> bool {
        x == y
    }

    fn set_quirks_mode(&self, _mode: QuirksMode) {}

    fn append_before_sibling(&self, sibling: &usize, new_node: NodeOrText<usize>) {
        let parent = self.nodes.borrow()[*sibling].parent;
        let Some(parent) = parent else {
            self.fail();
            return;
        };
        let NodeOrText::AppendNode(id) = new_node else {
            return;
        };
        self.detach(id);
        let mut nodes = self.nodes.borrow_mut();
        let Some(idx) = nodes[parent]
            .children
            .iter()
            .position(|&child| child == *sibling)
        else {
            self.fail();
            return;
        };
        nodes[id].parent = Some(parent);
        nodes[parent].children.insert(idx, id);
    }

    fn add_attrs_if_missing(&self, _target: &usize, _attrs: Vec<Attribute>) {}

    fn remove_from_parent(&self, target: &usize) {
        self.detach(*target);
    }

    fn reparent_children(&self, node: &usize, new_parent: &usize) {
        if node == new_parent {
            self.fail();
            return;
        }
        let children = self.nodes.borrow()[*node].children.clone();
        for child in children {
            self.append_node(*new_parent, child);
        }
    }

    fn is_mathml_annotation_xml_integration_point(&self, handle: &usize) -> bool {
        match self.nodes.borrow()[*handle].kind {
            NodeKind::Element {
                mathml_annotation_xml_integration_point,
                ..
            } => mathml_annotation_xml_integration_point,
            _ => false,
        }
    }
}

/// Comment data of each top-level comment in a body-context fragment, in order.
/// Returns `None` when the parse produced an unexpected tree, so the caller
/// can fail closed instead of guessing which nodes are top-level.
pub(crate) fn top_level_comment_data(fragment: &str) -> Option<Vec<String>> {
    let context = QualName::new(None, ns!(html), local_name!("body"));
    let sink = parse_fragment(
        TopLevelCommentSink::new(),
        Default::default(),
        context,
        Vec::new(),
        false,
    )
    .one(StrTendril::from(fragment));
    sink.top_level_comments()
}
