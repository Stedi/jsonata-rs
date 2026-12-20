use std::iter::Iterator;
use std::ops::Range;

use super::Value;

#[derive(Debug)]
pub struct MemberIterator<'a> {
    value: &'a Value<'a>,
    indices: Range<usize>,
}

impl<'a> MemberIterator<'a> {
    pub fn new(value: &'a Value<'a>) -> Self {
        Self {
            value,
            indices: 0..value.len(),
        }
    }
}

impl<'a> Iterator for MemberIterator<'a> {
    type Item = &'a Value<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        let index = self.indices.next()?;
        match self.value {
            Value::Array(array, _) => array.get(index).copied(),
            Value::Range(range) => range.nth(index),
            _ => unreachable!(),
        }
    }
}

#[allow(clippy::needless_lifetimes)]
impl<'a> DoubleEndedIterator for MemberIterator<'a> {
    fn next_back(&mut self) -> Option<Self::Item> {
        let index = self.indices.next_back()?;
        match self.value {
            Value::Array(array, _) => array.get(index).copied(),
            Value::Range(range) => range.nth(index),
            _ => unreachable!(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bumpalo::Bump;

    #[test]
    fn forward() {
        let arena = Bump::new();
        let range = Value::range(&arena, 1, 5);
        let mut iter = MemberIterator::new(range);
        assert_eq!(*iter.next().unwrap(), 1_isize);
        assert_eq!(*iter.next().unwrap(), 2_isize);
        assert_eq!(*iter.next().unwrap(), 3_isize);
        assert_eq!(*iter.next().unwrap(), 4_isize);
        assert_eq!(*iter.next().unwrap(), 5_isize);
        assert!(iter.next().is_none());
    }

    #[test]
    fn backward() {
        let arena = Bump::new();
        let range = Value::range(&arena, 1, 5);
        let mut iter = MemberIterator::new(range);
        assert_eq!(*iter.next_back().unwrap(), 5_isize);
        assert_eq!(*iter.next_back().unwrap(), 4_isize);
        assert_eq!(*iter.next_back().unwrap(), 3_isize);
        assert_eq!(*iter.next_back().unwrap(), 2_isize);
        assert_eq!(*iter.next_back().unwrap(), 1_isize);
        assert!(iter.next_back().is_none());
    }

    #[test]
    fn reverse() {
        let arena = Bump::new();
        let range = Value::range(&arena, 1, 5);
        let mut iter = MemberIterator::new(range).rev();
        assert_eq!(*iter.next().unwrap(), 5_isize);
        assert_eq!(*iter.next().unwrap(), 4_isize);
        assert_eq!(*iter.next().unwrap(), 3_isize);
        assert_eq!(*iter.next().unwrap(), 2_isize);
        assert_eq!(*iter.next().unwrap(), 1_isize);
        assert!(iter.next().is_none());
    }

    #[test]
    fn alternating_front_and_back_stops_at_meeting_point() {
        let arena = Bump::new();
        let range = Value::range(&arena, 1, 5);
        let mut iter = MemberIterator::new(range);
        assert_eq!(*iter.next().unwrap(), 1_isize);
        assert_eq!(*iter.next_back().unwrap(), 5_isize);
        assert_eq!(*iter.next().unwrap(), 2_isize);
        assert_eq!(*iter.next_back().unwrap(), 4_isize);
        assert_eq!(*iter.next().unwrap(), 3_isize);
        assert!(iter.next_back().is_none());
        assert!(iter.next().is_none());
    }

    #[test]
    fn empty_and_single_element_arrays() {
        let arena = Bump::new();
        let empty = Value::array(&arena, crate::ArrayFlags::empty());
        let mut iter = MemberIterator::new(empty);
        assert!(iter.next().is_none());
        assert!(iter.next_back().is_none());

        let single = Value::array(&arena, crate::ArrayFlags::empty());
        single.push(Value::number(&arena, 7.0));
        let mut iter = MemberIterator::new(single);
        assert_eq!(*iter.next().unwrap(), 7_isize);
        assert!(iter.next_back().is_none());

        let mut iter = MemberIterator::new(single);
        assert_eq!(*iter.next_back().unwrap(), 7_isize);
        assert!(iter.next().is_none());
    }
}
