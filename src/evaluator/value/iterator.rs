use std::iter::Iterator;
use std::slice;

use super::object::ObjectIter;
use super::{Range, Value, ValueRef};

#[derive(Debug)]
enum MemberIterKind<'a> {
    Slice(slice::Iter<'a, &'a Value<'a>>),
    Range {
        range: &'a Range<'a>,
        indices: std::ops::Range<usize>,
    },
}

#[derive(Debug)]
pub(crate) struct MemberIterator<'a> {
    kind: MemberIterKind<'a>,
}

impl<'a> MemberIterator<'a> {
    #[inline]
    pub fn new(value: &'a Value<'a>) -> Self {
        let kind = match value {
            Value::Array(array, _) => MemberIterKind::Slice(array.iter()),
            Value::Range(range) => MemberIterKind::Range {
                range,
                indices: 0..range.len(),
            },
            _ => unreachable!(),
        };
        Self { kind }
    }
}

impl<'a> Iterator for MemberIterator<'a> {
    type Item = &'a Value<'a>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match &mut self.kind {
            MemberIterKind::Slice(iter) => iter.next().copied(),
            MemberIterKind::Range { range, indices } => indices.next().and_then(|i| range.nth(i)),
        }
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        match &self.kind {
            MemberIterKind::Slice(iter) => iter.size_hint(),
            MemberIterKind::Range { indices, .. } => indices.size_hint(),
        }
    }
}

#[allow(clippy::needless_lifetimes)]
impl<'a> DoubleEndedIterator for MemberIterator<'a> {
    #[inline]
    fn next_back(&mut self) -> Option<Self::Item> {
        match &mut self.kind {
            MemberIterKind::Slice(iter) => iter.next_back().copied(),
            MemberIterKind::Range { range, indices } => {
                indices.next_back().and_then(|i| range.nth(i))
            }
        }
    }
}

impl ExactSizeIterator for MemberIterator<'_> {}

/// Iterator over the elements of a JSONata array or range [`ValueRef`].
///
/// For non-array values, this iterator is empty.
#[derive(Debug)]
pub struct ValueMembers<'a>(Option<MemberIterator<'a>>);

impl<'a> ValueMembers<'a> {
    pub(crate) fn new(value: &'a Value<'a>) -> Self {
        match value {
            Value::Array(..) | Value::Range(..) => Self(Some(MemberIterator::new(value))),
            _ => Self(None),
        }
    }
}

impl<'a> Iterator for ValueMembers<'a> {
    type Item = ValueRef<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        self.0.as_mut().and_then(Iterator::next).map(ValueRef)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.as_ref().map_or((0, Some(0)), Iterator::size_hint)
    }
}

impl DoubleEndedIterator for ValueMembers<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        self.0
            .as_mut()
            .and_then(DoubleEndedIterator::next_back)
            .map(ValueRef)
    }
}

impl ExactSizeIterator for ValueMembers<'_> {
    fn len(&self) -> usize {
        self.0.as_ref().map_or(0, ExactSizeIterator::len)
    }
}

/// Iterator over the key-value entries of a JSONata object [`ValueRef`] in insertion order.
///
/// For non-object values, this iterator is empty.
#[derive(Debug)]
pub struct ValueEntries<'a>(Option<ObjectIter<'a, 'a>>);

impl<'a> ValueEntries<'a> {
    pub(crate) fn new(value: &'a Value<'a>) -> Self {
        match value {
            Value::Object(map) => Self(Some(map.iter())),
            _ => Self(None),
        }
    }
}

impl<'a> Iterator for ValueEntries<'a> {
    type Item = (&'a str, ValueRef<'a>);

    fn next(&mut self) -> Option<Self::Item> {
        self.0
            .as_mut()
            .and_then(Iterator::next)
            .map(|(k, v)| (k.as_str(), ValueRef(v)))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.as_ref().map_or((0, Some(0)), Iterator::size_hint)
    }
}

impl DoubleEndedIterator for ValueEntries<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        self.0
            .as_mut()
            .and_then(DoubleEndedIterator::next_back)
            .map(|(k, v)| (k.as_str(), ValueRef(v)))
    }
}

impl ExactSizeIterator for ValueEntries<'_> {
    fn len(&self) -> usize {
        self.0.as_ref().map_or(0, ExactSizeIterator::len)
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
        let empty = Value::array(&arena, super::super::ArrayFlags::empty());
        let mut iter = MemberIterator::new(empty);
        assert!(iter.next().is_none());
        assert!(iter.next_back().is_none());

        let single = Value::array(&arena, super::super::ArrayFlags::empty());
        single.push(Value::number(&arena, 7.0));
        let mut iter = MemberIterator::new(single);
        assert_eq!(*iter.next().unwrap(), 7_isize);
        assert!(iter.next_back().is_none());

        let mut iter = MemberIterator::new(single);
        assert_eq!(*iter.next_back().unwrap(), 7_isize);
        assert!(iter.next().is_none());
    }

    #[cfg(not(target_arch = "wasm32"))]
    mod model_tests {
        use super::*;
        use crate::evaluator::value::ArrayFlags;
        use bumpalo::Bump;
        use stateright::{Checker, Model, Property};

        const MAX_LEN: usize = 4;

        #[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
        enum Source {
            Array(usize),
            Range(usize),
        }

        impl Source {
            fn len(self) -> usize {
                match self {
                    Source::Array(n) | Source::Range(n) => n,
                }
            }
        }

        #[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
        enum Step {
            Next,
            NextBack,
        }

        #[derive(Clone, Copy, Debug)]
        enum Mode {
            ForwardOnly,
            BackwardOnly,
            DoubleEnded,
        }

        #[derive(Clone, Debug, Hash, PartialEq, Eq)]
        struct IterState {
            source: Source,
            history: Vec<Step>,
            ref_lo: usize,
            ref_hi: usize,
            mismatch: Option<(Option<isize>, Option<isize>)>,
        }

        struct MemberIteratorModel {
            mode: Mode,
            source: Source,
        }

        fn all_sources() -> Vec<Source> {
            let mut sources = vec![Source::Array(0)];
            for len in 1..=MAX_LEN {
                sources.push(Source::Array(len));
                sources.push(Source::Range(len));
            }
            sources
        }

        fn replay_and_step(source: Source, history: &[Step], next_step: Step) -> Option<isize> {
            let arena = Bump::new();
            let value: &Value = match source {
                Source::Array(len) => {
                    let arr = Value::array_with_capacity(&arena, len, ArrayFlags::empty());
                    for i in 0..len {
                        arr.push(Value::number(&arena, i as f64));
                    }
                    arr
                }
                Source::Range(len) => Value::range(&arena, 0, (len - 1) as isize),
            };

            let mut iter = MemberIterator::new(value);
            for &step in history {
                match step {
                    Step::Next => {
                        let _ = iter.next();
                    }
                    Step::NextBack => {
                        let _ = iter.next_back();
                    }
                }
            }

            let got = match next_step {
                Step::Next => iter.next(),
                Step::NextBack => iter.next_back(),
            };
            got.map(|v| v.as_f64() as isize)
        }

        impl Model for MemberIteratorModel {
            type State = IterState;
            type Action = Step;

            fn init_states(&self) -> Vec<Self::State> {
                let len = self.source.len();
                vec![IterState {
                    source: self.source,
                    history: Vec::new(),
                    ref_lo: 0,
                    ref_hi: len,
                    mismatch: None,
                }]
            }

            fn actions(&self, state: &Self::State, actions: &mut Vec<Self::Action>) {
                if state.mismatch.is_some() || state.history.len() >= state.source.len() + 2 {
                    return;
                }
                match self.mode {
                    Mode::ForwardOnly => actions.push(Step::Next),
                    Mode::BackwardOnly => actions.push(Step::NextBack),
                    Mode::DoubleEnded => {
                        actions.push(Step::Next);
                        actions.push(Step::NextBack);
                    }
                }
            }

            fn next_state(
                &self,
                last_state: &Self::State,
                action: Self::Action,
            ) -> Option<Self::State> {
                let observed = replay_and_step(last_state.source, &last_state.history, action);
                let mut ref_lo = last_state.ref_lo;
                let mut ref_hi = last_state.ref_hi;
                let expected = match action {
                    Step::Next => {
                        if ref_lo < ref_hi {
                            let out = Some(ref_lo as isize);
                            ref_lo += 1;
                            out
                        } else {
                            None
                        }
                    }
                    Step::NextBack => {
                        if ref_lo < ref_hi {
                            ref_hi -= 1;
                            Some(ref_hi as isize)
                        } else {
                            None
                        }
                    }
                };

                let mut history = last_state.history.clone();
                history.push(action);
                let mismatch = (observed != expected).then_some((observed, expected));

                Some(IterState {
                    source: last_state.source,
                    history,
                    ref_lo,
                    ref_hi,
                    mismatch,
                })
            }

            fn properties(&self) -> Vec<Property<Self>> {
                vec![
                    Property::always("matches reference", |_, s: &IterState| s.mismatch.is_none()),
                    Property::sometimes("exhausts cleanly", |_, s: &IterState| {
                        s.mismatch.is_none()
                            && s.ref_lo == s.ref_hi
                            && s.history.len() > s.source.len()
                    }),
                ]
            }
        }

        fn check_mode(mode: Mode) {
            for source in all_sources() {
                MemberIteratorModel { mode, source }
                    .checker()
                    .threads(1)
                    .spawn_bfs()
                    .join()
                    .assert_properties();
            }
        }

        #[test]
        fn stateright_member_iterator_forward() {
            check_mode(Mode::ForwardOnly);
        }

        #[test]
        fn stateright_member_iterator_backward() {
            check_mode(Mode::BackwardOnly);
        }

        #[test]
        fn stateright_member_iterator_double_ended() {
            check_mode(Mode::DoubleEnded);
        }
    }

    #[test]
    fn mixed_ends_and_exact_size_hint() {
        let arena = Bump::new();
        let range = Value::range(&arena, 1, 5);
        let mut iter = MemberIterator::new(range);
        assert_eq!(iter.size_hint(), (5, Some(5)));
        assert_eq!(iter.len(), 5);

        assert_eq!(*iter.next().unwrap(), 1_isize);
        assert_eq!(iter.size_hint(), (4, Some(4)));
        assert_eq!(*iter.next_back().unwrap(), 5_isize);
        assert_eq!(iter.size_hint(), (3, Some(3)));
        assert_eq!(*iter.next().unwrap(), 2_isize);
        assert_eq!(*iter.next_back().unwrap(), 4_isize);
        assert_eq!(iter.size_hint(), (1, Some(1)));
        assert_eq!(*iter.next().unwrap(), 3_isize);
        assert_eq!(iter.size_hint(), (0, Some(0)));

        assert!(iter.next().is_none());
        assert!(iter.next().is_none());
        assert!(iter.next_back().is_none());
        assert_eq!(iter.size_hint(), (0, Some(0)));
        assert_eq!(iter.len(), 0);

        let arr = Value::array(&arena, super::super::ArrayFlags::empty());
        arr.push(Value::number(&arena, 10));
        arr.push(Value::number(&arena, 20));
        let mut arr_iter = MemberIterator::new(arr);
        assert_eq!(arr_iter.size_hint(), (2, Some(2)));
        assert_eq!(*arr_iter.next().unwrap(), 10_isize);
        assert_eq!(arr_iter.len(), 1);
    }
}
