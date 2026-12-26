use crate::scene::{Bounds, Node, Scene};
use crate::text::Label;

#[derive(Default)]
pub struct SceneBuilder {
    nodes: Vec<Node>,
}

impl SceneBuilder {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn node(mut self, node: Node) -> Self {
        self.nodes.push(node);
        self
    }
    pub fn rect(self, bounds: Bounds, color: [f32; 4]) -> Self {
        self.node(Node::Rect { bounds, color })
    }
    pub fn text(self, label: Label) -> Self {
        self.node(Node::Text(label))
    }
    pub fn group(self, offset: [f32; 2], children: Self) -> Self {
        self.node(Node::Group {
            offset,
            children: children.nodes,
        })
    }
    pub fn clip(self, bounds: Bounds, children: Self) -> Self {
        self.node(Node::Clip {
            bounds,
            children: children.nodes,
        })
    }
    pub fn nodes(self) -> Vec<Node> {
        self.nodes
    }
    pub fn build(self) -> anyhow::Result<Scene> {
        Scene::new(self.nodes)
    }
}
