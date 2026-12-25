//! The keys that `genericClosure` has seen.
//!
//! Nix has them in a `std::map` and compares with `<`. If two keys have types that `<` does not take, or are not in one order,
//! the shape of its tree decides the message and the result. So such keys go to a tree with the same shape.

use std::collections::HashSet;

use crate::collect::Held;
use crate::error::Failed;
use crate::vm::Vm;
use crate::word::*;

const NOBODY: u32 = u32::MAX;

#[derive(Default)]
pub struct Keys {
    /// In the order in which they came.
    all: Vec<Word>,
    strings: HashSet<Vec<u8>>,
    ints: HashSet<i64>,
    /// It has all keys, or none if they are all strings or all integers.
    tree: Tree,
}

impl Keys {
    /// Whether the key is new.
    pub fn add(&mut self, vm: &mut Vm, key: Word) -> Result<bool, Failed> {
        let is_new = match vm.heap.as_int(key) {
            _ if !self.tree.nodes.is_empty() => self.tree.add(vm, key)?,
            Some(i) if self.strings.is_empty() => self.ints.insert(i),
            None if self.ints.is_empty() && vm.heap.is_string(key) => self.strings.insert(vm.text_of(key).to_vec()),
            _ => {
                for &known in &self.all {
                    self.tree.add(vm, known)?;
                }
                self.tree.add(vm, key)?
            }
        };
        if is_new {
            self.all.push(key);
        }
        Ok(is_new)
    }

    /// The number of the first key, in the order of the tree, that cannot be compared with `key`.
    pub fn first_bad(&self, vm: &mut Vm, key: Word) -> Option<usize> {
        self.tree.in_order().into_iter().find(|&i| vm.less(key, self.all[i as usize]).is_err()).map(|i| i as usize)
    }
}

impl Held for Keys {
    fn places(&mut self, add: &mut dyn FnMut(*mut Word)) {
        self.all.places(add);
        self.tree.nodes.iter_mut().for_each(|node| node.key.places(add));
    }
}

struct Node {
    key: Word,
    is_red: bool,
    parent: u32,
    /// Left and right.
    children: [u32; 2],
}

/// A red-black tree. `std::map` balances in the same way.
struct Tree {
    nodes: Vec<Node>,
    root: u32,
}

impl Default for Tree {
    fn default() -> Tree {
        Tree { nodes: Vec::new(), root: NOBODY }
    }
}

impl Tree {
    fn node(&mut self, i: u32) -> &mut Node {
        &mut self.nodes[i as usize]
    }

    fn add(&mut self, vm: &mut Vm, key: Word) -> Result<bool, Failed> {
        let (mut parent, mut side, mut next, mut below) = (NOBODY, 0, self.root, NOBODY);
        vm.go_on_ahead()?;
        while next != NOBODY {
            parent = next;
            side = !vm.less(key, self.nodes[next as usize].key)? as usize;
            if side == 1 {
                below = next;
            }
            next = self.nodes[next as usize].children[side];
        }
        if below != NOBODY && !vm.less(self.nodes[below as usize].key, key)? {
            return Ok(false);
        }
        let new = self.nodes.len() as u32;
        self.nodes.push(Node { key, is_red: true, parent, children: [NOBODY; 2] });
        match parent {
            NOBODY => self.root = new,
            _ => self.node(parent).children[side] = new,
        }
        self.balance(new);
        Ok(true)
    }

    fn is_red(&self, i: u32) -> bool {
        i != NOBODY && self.nodes[i as usize].is_red
    }

    fn balance(&mut self, new: u32) {
        let mut x = new;
        while self.is_red(self.nodes[x as usize].parent) {
            let mut parent = self.nodes[x as usize].parent;
            let above = self.nodes[parent as usize].parent;
            let side = (self.nodes[above as usize].children[1] == parent) as usize;
            let uncle = self.nodes[above as usize].children[1 - side];
            if self.is_red(uncle) {
                self.node(parent).is_red = false;
                self.node(uncle).is_red = false;
                self.node(above).is_red = true;
                x = above;
                continue;
            }
            if self.nodes[parent as usize].children[1 - side] == x {
                self.rotate(parent, side);
                std::mem::swap(&mut x, &mut parent);
            }
            self.node(parent).is_red = false;
            self.node(above).is_red = true;
            self.rotate(above, 1 - side);
        }
        let root = self.root;
        self.node(root).is_red = false;
    }

    /// Moves `x` down to `side`, and its other child up.
    fn rotate(&mut self, x: u32, side: usize) {
        let up = self.nodes[x as usize].children[1 - side];
        let middle = self.nodes[up as usize].children[side];
        let parent = self.nodes[x as usize].parent;
        self.node(x).children[1 - side] = middle;
        if middle != NOBODY {
            self.node(middle).parent = x;
        }
        self.node(up).parent = parent;
        match parent {
            NOBODY => self.root = up,
            _ => {
                let place = (self.nodes[parent as usize].children[1] == x) as usize;
                self.node(parent).children[place] = up;
            }
        }
        self.node(up).children[side] = x;
        self.node(x).parent = up;
    }

    fn in_order(&self) -> Vec<u32> {
        let (mut order, mut open, mut next) = (Vec::new(), Vec::new(), self.root);
        while next != NOBODY || !open.is_empty() {
            while next != NOBODY {
                open.push(next);
                next = self.nodes[next as usize].children[0];
            }
            let Some(node) = open.pop() else { break };
            order.push(node);
            next = self.nodes[node as usize].children[1];
        }
        order
    }
}
