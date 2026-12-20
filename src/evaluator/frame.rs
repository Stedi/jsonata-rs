use std::cell::RefCell;

use bumpalo::collections::Vec as BumpVec;
use bumpalo::Bump;

use super::value::Value;

#[derive(Debug, Clone, Copy)]
pub struct Frame<'a>(&'a FrameData<'a>);

impl<'a> Frame<'a> {
    pub fn new_in(arena: &'a Bump) -> Frame<'a> {
        Frame(arena.alloc(FrameData {
            arena,
            parent: None,
            bindings: RefCell::new(BumpVec::new_in(arena)),
        }))
    }

    pub fn new_with_parent(parent: &Frame<'a>) -> Frame<'a> {
        let arena = parent.0.arena;
        Frame(arena.alloc(FrameData {
            arena,
            parent: Some(*parent),
            bindings: RefCell::new(BumpVec::new_in(arena)),
        }))
    }

    pub fn from_tuple(parent: &Frame<'a>, tuple: &'a Value<'a>) -> Frame<'a> {
        let arena = parent.0.arena;
        let bindings = if tuple.is_object() {
            let entries = tuple.entries();
            let mut vec = BumpVec::with_capacity_in(entries.len(), arena);
            for (key, value) in entries {
                vec.push((key.as_str(), *value));
            }
            vec
        } else {
            BumpVec::new_in(arena)
        };

        Frame(arena.alloc(FrameData {
            arena,
            parent: Some(*parent),
            bindings: RefCell::new(bindings),
        }))
    }

    pub fn bind(&self, name: &str, value: &'a Value<'a>) {
        let mut bindings = self.0.bindings.borrow_mut();
        for (k, v) in bindings.iter_mut() {
            if *k == name {
                *v = value;
                return;
            }
        }
        let key = self.0.arena.alloc_str(name);
        bindings.push((key, value));
    }

    pub fn lookup(&self, name: &str) -> Option<&'a Value<'a>> {
        let mut current = Some(*self);
        while let Some(frame) = current {
            let bindings = frame.0.bindings.borrow();
            for &(k, v) in bindings.iter() {
                if k == name {
                    return Some(v);
                }
            }
            drop(bindings);
            current = frame.0.parent;
        }
        None
    }
}

#[derive(Debug)]
struct FrameData<'a> {
    arena: &'a Bump,
    parent: Option<Frame<'a>>,
    bindings: RefCell<BumpVec<'a, (&'a str, &'a Value<'a>)>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bind_and_rebind() {
        let arena = Bump::new();
        let frame = Frame::new_in(&arena);
        frame.bind("a", Value::number(&arena, 1));
        assert_eq!(frame.lookup("a").unwrap().as_f64(), 1.0);

        frame.bind("a", Value::number(&arena, 2));
        assert_eq!(frame.lookup("a").unwrap().as_f64(), 2.0);
        assert_eq!(frame.0.bindings.borrow().len(), 1);
    }

    #[test]
    fn lookup_through_parent_and_override() {
        let arena = Bump::new();
        let parent = Frame::new_in(&arena);
        parent.bind("a", Value::number(&arena, 1));
        parent.bind("b", Value::number(&arena, 10));

        let child = Frame::new_with_parent(&parent);
        assert_eq!(child.lookup("a").unwrap().as_f64(), 1.0);
        assert_eq!(child.lookup("b").unwrap().as_f64(), 10.0);
        assert!(child.lookup("c").is_none());

        child.bind("a", Value::number(&arena, 2));
        assert_eq!(child.lookup("a").unwrap().as_f64(), 2.0);
        assert_eq!(parent.lookup("a").unwrap().as_f64(), 1.0);
    }

    #[test]
    fn from_tuple_binds_entries() {
        let arena = Bump::new();
        let parent = Frame::new_in(&arena);
        parent.bind("outer", Value::number(&arena, 99));

        let tuple = Value::object(&arena);
        tuple.insert("x", Value::number(&arena, 7));

        let child = Frame::from_tuple(&parent, tuple);
        assert_eq!(child.lookup("x").unwrap().as_f64(), 7.0);
        assert_eq!(child.lookup("outer").unwrap().as_f64(), 99.0);
    }
}
